use super::*;
use crate::nodes::function::v2::strip::TypeStripper;
use rquickjs::context::intrinsic;
use std::sync::atomic::{AtomicU32, Ordering};
use swc_common::{input::StringInput, source_map::SmallPos, BytePos};
use swc_ecma_ast as ast;
use swc_ecma_parser::{lexer::Lexer, Parser, Syntax};

static MODULES: AtomicU32 = AtomicU32::new(0);

pub(super) struct Script {
    pub source: Name,
    pub code: Option<Arc<Bytecode>>,
    pub handler: Option<Handler>,
    pub stateless: Option<u32>,
}
#[derive(Clone)]
pub(in crate::compiled) struct Handler {
    pub name: String,
    pub fields: Vec<Name>,
    pub inputs: Vec<Slot>,
}
impl Compiler {
    pub(super) fn script(&mut self, id: &str, source: &Name) -> &Script {
        let next = self.scripts.len();
        self.scripts.entry(source.clone()).or_insert_with(|| {
            let source = TypeStripper::strip(source);
            let code = (|| {
                if self.js_compiler.is_none() {
                    let rt = rquickjs::Runtime::new().ok()?;
                    let loader = crate::nodes::function::v2::module::ModuleLoader::new();
                    rt.set_loader(loader.clone(), loader);
                    self.js_compiler = rquickjs::Context::custom::<(
                        intrinsic::Eval,
                        intrinsic::RegExpCompiler,
                    )>(&rt)
                    .ok();
                }
                Bytecode::compile(self.js_compiler.as_ref()?, id, &source)
            })();
            let module = code.as_ref().and_then(|_| Self::parse(&source));
            let export = module
                .as_ref()
                .and_then(|module| match module.body.as_slice() {
                    [ast::ModuleItem::ModuleDecl(ast::ModuleDecl::ExportDecl(e))] => Some(&e.decl),
                    _ => None,
                });
            Script {
                stateless: export
                    .filter(|decl| Self::stateless(decl, &source))
                    .map(|_| MODULES.fetch_add(1, Ordering::Relaxed)),
                handler: export.and_then(|decl| Handler::admit(decl, next)),
                source,
                code,
            }
        })
    }

    fn parse(source: &str) -> Option<ast::Module> {
        let lexer = Lexer::new(
            Syntax::Es(Default::default()),
            Default::default(),
            StringInput::new(source, BytePos(0), BytePos::from_usize(source.len())),
            None,
        );
        let mut parser = Parser::new_from(lexer);
        let module = parser.parse_module().ok()?;
        parser.take_errors().is_empty().then_some(module)
    }

    fn stateless(decl: &ast::Decl, source: &str) -> bool {
        use ast::*;
        match decl {
            Decl::Fn(_) => source.matches("handler").count() == 1 && !source.contains("\\u"),
            Decl::Var(v) if v.kind == VarDeclKind::Const => {
                let [var] = v.decls.as_slice() else {
                    return false;
                };
                matches!(var.name, Pat::Ident(_))
                    && matches!(var.init.as_deref(), Some(Expr::Arrow(_) | Expr::Fn(_)))
            }
            _ => false,
        }
    }
}
impl Handler {
    fn admit(decl: &ast::Decl, index: usize) -> Option<Self> {
        use ast::*;
        let mut handler = Self {
            name: format!("lane{index}"),
            fields: vec![],
            inputs: vec![],
        };
        let mut scope = Scope {
            input: "",
            locals: vec![],
            fields: &mut handler.fields,
        };
        let ok = match decl {
            Decl::Fn(f) if f.ident.sym == "handler" && !f.function.is_generator => {
                let [p] = f.function.params.as_slice() else {
                    return None;
                };
                scope.input = Scope::param(&p.pat)?;
                scope.statements(&f.function.body.as_ref()?.stmts)
            }
            Decl::Var(v) if v.kind == VarDeclKind::Const => {
                let [var] = v.decls.as_slice() else {
                    return None;
                };
                if !matches!(&var.name,Pat::Ident(id) if id.sym=="handler") {
                    return None;
                }
                let ast::Expr::Arrow(f) = var.init.as_deref()? else {
                    return None;
                };
                let [p] = f.params.as_slice() else {
                    return None;
                };
                scope.input = Scope::param(p)?;
                match f.body.as_ref() {
                    BlockStmtOrExpr::BlockStmt(b) => scope.statements(&b.stmts),
                    BlockStmtOrExpr::Expr(e) => scope.check(e),
                }
            }
            _ => return None,
        };
        ok.then_some(handler)
    }
}

// Whitelist the entire module, not just its result expression. Bindings
// cannot escape, and only own primitive input fields reach this realm.
struct Scope<'a> {
    input: &'a str,
    locals: Vec<&'a str>,
    fields: &'a mut Vec<Name>,
}
impl<'a> Scope<'a> {
    fn param(p: &'a ast::Pat) -> Option<&'a str> {
        match p {
            ast::Pat::Ident(i) => Some(i.sym.as_ref()),
            _ => None,
        }
    }
    fn statements(&mut self, stmts: &'a [ast::Stmt]) -> bool {
        use ast::{Decl, Stmt, VarDeclKind};
        for (i, s) in stmts.iter().enumerate() {
            match s {
                Stmt::Decl(Decl::Var(v))
                    if matches!(v.kind, VarDeclKind::Const | VarDeclKind::Let) =>
                {
                    for d in &v.decls {
                        let Some(name) = Self::param(&d.name) else {
                            return false;
                        };
                        if name == self.input || !d.init.as_ref().is_some_and(|e| self.check(e)) {
                            return false;
                        }
                        self.locals.push(name);
                    }
                }
                Stmt::Return(r) => {
                    return i + 1 == stmts.len() && r.arg.as_ref().is_some_and(|e| self.check(e))
                }
                Stmt::If(stmt) => {
                    if !self.check(&stmt.test) || !self.returns(&stmt.cons) {
                        return false;
                    }
                    if let Some(alt) = &stmt.alt {
                        return i + 1 == stmts.len() && self.returns(alt);
                    }
                }
                _ => return false,
            }
        }
        false
    }
    fn returns(&mut self, s: &'a ast::Stmt) -> bool {
        let len = self.locals.len();
        let ok = match s {
            ast::Stmt::Block(b) => self.statements(&b.stmts),
            _ => self.statements(std::slice::from_ref(s)),
        };
        self.locals.truncate(len);
        ok
    }
    fn check(&mut self, e: &ast::Expr) -> bool {
        use ast::{BinaryOp::*, Expr as E, Lit, MemberProp, Prop, PropName, PropOrSpread, UnaryOp};
        match e{
            E::Ident(id)=>self.locals.contains(&id.sym.as_ref()),
            E::Paren(p)=>self.check(&p.expr),
            E::Await(a)=>self.check(&a.arg),
            E::Cond(c)=>self.check(&c.test)&&self.check(&c.cons)&&self.check(&c.alt),
            E::Unary(u) if matches!(u.op,UnaryOp::Plus|UnaryOp::Minus|UnaryOp::Bang|UnaryOp::TypeOf)=>self.check(&u.arg),
            E::Object(obj)=>obj.props.iter().all(|p|{
                let PropOrSpread::Prop(p)=p else{return false};
                match p.as_ref(){
                    Prop::Shorthand(k)=>self.locals.contains(&k.sym.as_ref()) && !matches!(k.sym.as_ref(),"then"|"__proto__"),
                    Prop::KeyValue(kv)=>matches!(&kv.key,PropName::Ident(key) if !matches!(key.sym.as_ref(),"then"|"__proto__")) && self.check(&kv.value),
                    _=>false,
                }
            }),
            E::Lit(Lit::Num(_)|Lit::Bool(_)|Lit::Null(_)|Lit::Str(_))=>true,
            E::Bin(b) if matches!(b.op,Add|Sub|Mul|Div|Mod|Lt|LtEq|Gt|GtEq|EqEqEq|NotEqEq|EqEq|NotEq|LogicalAnd|LogicalOr|NullishCoalescing)=>{
                self.check(&b.left) && self.check(&b.right)
            }
            E::Member(m) if matches!(m.obj.as_ref(),E::Ident(id) if id.sym==self.input)=>{
                let MemberProp::Ident(field)=&m.prop else{return false};
                let key:&str=field.sym.as_ref();
                if matches!(key,"$nodes"|"__proto__"|"constructor"|"prototype"){return false}
                if !self.fields.iter().any(|k|k.as_ref()==key){self.fields.push(key.into())}
                true
            }
            _=>false
        }
    }
}
