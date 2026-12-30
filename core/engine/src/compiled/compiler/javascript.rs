use super::{Arc, Bytecode, Compiler, Name, Script, Sharing, Slot};
use crate::nodes::function::v2::strip::TypeStripper;
use rquickjs::context::intrinsic;
use std::collections::HashSet;
use std::ops::Range;
use swc_common::{Mark, SyntaxContext, GLOBALS};
use swc_ecma_ast as ast;
use swc_ecma_transforms_base::resolver;
use swc_ecma_visit::{Visit, VisitMutWith, VisitWith};

const LIBRARIES: [&str; 2] = ["dayjs", "big.js"];
const OLD_LIBRARIES: [&str; 3] = ["v1/dayjs", "big.js", "v1/script"];

impl Compiler {
    pub(super) fn script(&mut self, id: &Name, source: &Name, old: bool) -> Script {
        let key = (id.clone(), source.clone(), old);
        if let Some(script) = self.scripts.get(&key) {
            return script.clone();
        }
        let comment = ["#!", "<!--"]
            .iter()
            .find(|mark| source.starts_with(**mark));
        let mut source = match old {
            true => comment.map_or(source.clone(), |mark| source.replacen(mark, "//", 1).into()),
            false => TypeStripper::strip(source),
        };
        let mut code = source.to_string();
        let mut script = Script::default();
        if let Some(module) = TypeStripper::parse(&source) {
            let facts = Facts::read(module, old);
            if let Some(at) = facts
                .idle()
                .filter(|at| code.get(at.clone()) == Some("async"))
            {
                code.replace_range(at, "     ")
            }
            script = facts.script
        }
        let parts = script.parts.join(", ");
        if old {
            script.old = true;
            script.libraries = OLD_LIBRARIES.to_vec();
            // Names mean what the script says before what it is given. What
            // follows is on its last line, which may be a comment.
            source = format!("import dayjs from 'v1/dayjs'; import Big from 'big.js'; import {{ console, realm as $realm, run as $run }} from 'v1/script'; const [main, $parts] = (function () {{ {source};return [(input) => $run(input, (input) => handler(input, {{ moment: dayjs, dayjs: dayjs, Big: Big, env: {{}} }})), () => [{parts}]];\n}}).call($realm({{ dayjs, Big }})); export {{ main as handler, $parts }};").into();
            code = source.to_string()
        } else if script.sharing == Sharing::Module {
            code += &format!("\nexport const $parts = () => [{parts}];")
        }
        script.code = self.bytecode(id, &code);
        if script.code.is_none() {
            script.sharing = Sharing::Nothing
        }
        script.source = source;
        self.scripts.insert(key, script.clone());
        script
    }

    fn bytecode(&mut self, id: &str, source: &str) -> Option<Arc<Bytecode>> {
        if self.js_compiler.is_none() {
            let rt = rquickjs::Runtime::new().ok()?;
            let loader = crate::nodes::function::v2::module::ModuleLoader::new();
            rt.set_loader(loader.clone(), loader);
            type Parsing = (intrinsic::Eval, intrinsic::RegExpCompiler);
            self.js_compiler = rquickjs::Context::custom::<Parsing>(&rt).ok();
        }
        Bytecode::compile(self.js_compiler.as_ref()?, id, source)
    }
}

/// What the syntax of a module tells about the state its rows could share.
/// A doubt costs only speed, as the seal of a realm has the last word.
#[derive(Default)]
struct Facts {
    old: bool,
    script: Script,
    /// The context of names which the module does not declare.
    globals: SyntaxContext,
    input: Option<ast::Id>,
    fields: Vec<(Name, Slot)>,
    /// It uses its input other than by reading fields.
    whole: bool,
    imported: HashSet<ast::Id>,
    locals: HashSet<ast::Id>,
    written: HashSet<ast::Id>,
    writing: bool,
    functions: usize,
    /// It can reach around the seal of a shared realm.
    open: bool,
    /// Its top level holds more than values which can be frozen.
    state: bool,
    /// Where the handler is said to be async.
    handler: Option<Range<usize>>,
    /// The handler could need its promise.
    waits: bool,
    /// It can wait for a request or a timer.
    pauses: bool,
}
impl Facts {
    fn read(mut module: ast::Module, old: bool) -> Self {
        GLOBALS.set(&Default::default(), || {
            let unresolved = Mark::new();
            module.visit_mut_with(&mut resolver(unresolved, Mark::new(), false));
            let mut declared = module.body.iter().filter_map(|item| match item {
                ast::ModuleItem::Stmt(ast::Stmt::Decl(decl)) if old => Some(decl),
                item => Some(&item.as_module_decl()?.as_export_decl()?.decl),
            });
            let handler = declared.find_map(Self::handler);
            let (input, handler) = handler.unwrap_or_default();
            let mut facts = Self {
                old,
                waits: old,
                globals: SyntaxContext::empty().apply_mark(unresolved),
                input: input.and_then(|p| p.as_ident()).map(|name| name.to_id()),
                handler,
                ..Self::default()
            };
            module.visit_with(&mut facts);
            let state = facts.state || !facts.written.is_subset(&facts.locals);
            facts.script.sharing = match (facts.open || facts.pauses, state) {
                (true, _) => Sharing::Nothing,
                (_, true) => Sharing::Realm,
                _ => Sharing::Module,
            };
            facts.script.free = !facts.open;
            let read = facts.input.is_some() && !facts.whole;
            // A record can get fields from this one.
            facts.fields.push(("__proto__".into(), Slot::ROOT));
            facts.script.fields = read.then(|| std::mem::take(&mut facts.fields));
            facts
        })
    }

    /// The async keyword of a handler which never waits, so that its rows
    /// need no promise.
    fn idle(&self) -> Option<Range<usize>> {
        self.handler.clone().filter(|_| !self.waits && !self.open)
    }

    /// The first parameter of the handler, and its place if it is async.
    fn handler(decl: &ast::Decl) -> Option<(Option<&ast::Pat>, Option<Range<usize>>)> {
        let plain = |f: &ast::Function| (f.is_async && !f.is_generator, f.span);
        let (input, (is_async, span)) = match decl {
            ast::Decl::Fn(f) if f.ident.sym == "handler" => {
                let f = &f.function;
                (f.params.first().map(|p| &p.pat), plain(f))
            }
            ast::Decl::Var(v) => {
                let var = v.decls.first()?;
                var.name.as_ident().filter(|name| name.sym == "handler")?;
                match var.init.as_deref()? {
                    ast::Expr::Arrow(f) => (f.params.first(), (f.is_async, f.span)),
                    ast::Expr::Fn(named) => {
                        let (is_async, span) = plain(&named.function);
                        let input = named.function.params.first().map(|p| &p.pat);
                        (input, (is_async && named.ident.is_none(), span))
                    }
                    _ => return None,
                }
            }
            _ => return None,
        };
        let start = span.lo.0 as usize;
        Some((input, is_async.then_some(start..start + "async".len())))
    }

    fn is_global(&self, name: &ast::Ident) -> bool {
        name.ctxt == self.globals
    }
    fn declare(&mut self, name: &ast::Ident) {
        match self.functions {
            0 => self.script.parts.push(name.sym.to_string()),
            _ => _ = self.locals.insert(name.to_id()),
        }
    }
    fn write(&mut self, writing: bool, visit: impl FnOnce(&mut Self)) {
        let outer = std::mem::replace(&mut self.writing, writing);
        visit(self);
        self.writing = outer
    }
    fn nested(&mut self, visit: impl FnOnce(&mut Self)) {
        self.functions += 1;
        self.write(false, visit);
        self.functions -= 1
    }
    /// Only a function may do this without leaving state in the module.
    fn acts(&mut self, visit: impl FnOnce(&mut Self)) {
        self.state |= self.functions == 0;
        visit(self)
    }
    fn opens(&mut self, _: impl FnOnce(&mut Self)) {
        self.open = true
    }
}

macro_rules! visits {
    ($($visit:ident($node:ident) => $how:ident,)*) => {
        $(fn $visit(&mut self, n: &ast::$node) {
            self.$how(|this| n.visit_children_with(this))
        })*
    };
}

impl Visit for Facts {
    visits! {
        visit_function(Function) => nested,
        visit_constructor(Constructor) => nested,
        visit_arrow_expr(ArrowExpr) => nested,
        visit_opt_call(OptCall) => acts,
        visit_new_expr(NewExpr) => acts,
        visit_tagged_tpl(TaggedTpl) => acts,
        visit_computed_prop_name(ComputedPropName) => acts,
        visit_export_default_decl(ExportDefaultDecl) => acts,
        visit_export_all(ExportAll) => opens,
        visit_import(Import) => opens,
        visit_meta_prop_expr(MetaPropExpr) => opens,
        visit_static_block(StaticBlock) => opens,
    }
    fn visit_ident(&mut self, name: &ast::Ident) {
        #[rustfmt::skip]
        let hidden = name.sym.starts_with("__") || matches!(
            &*name.sym, "globalThis" | "eval" | "Function" | "Reflect" | "Proxy" | "WeakRef"
                | "FinalizationRegistry" | "performance"
        );
        let own = matches!(&*name.sym, "config" | "console");
        let (id, global) = (name.to_id(), self.is_global(name));
        self.script.console |= global && own && !self.old;
        self.waits |= matches!(&*name.sym, "handler" | "then");
        self.whole |= self.input.as_ref() == Some(&id) || global && name.sym == "arguments";
        self.open |=
            global && (hidden || self.old && matches!(&*name.sym, "config" | "log" | "now"));
        if self.writing {
            self.open |= global && !own || self.imported.contains(&id);
            self.written.insert(id);
        }
    }
    fn visit_ident_name(&mut self, name: &ast::IdentName) {
        self.script.draws |= name.sym == "random";
        self.pauses |= name.sym == "sleep";
        self.waits |= name.sym == "then"
    }
    fn visit_str(&mut self, text: &ast::Str) {
        self.script.draws |= text.value == *"random";
        self.pauses |= text.value == *"sleep";
        self.waits |= text.value == *"then"
    }
    fn visit_binding_ident(&mut self, name: &ast::BindingIdent) {
        self.script.draws |= name.sym == "random";
        match self.writing {
            true => self.visit_ident(name),
            false => self.declare(name),
        }
    }
    fn visit_member_expr(&mut self, e: &ast::MemberExpr) {
        let name = e.prop.as_ident().map_or("", |name| name.sym.as_ref());
        #[rustfmt::skip]
        let writing = self.writing || matches!(
            name, "extend" | "fill" | "locale" | "pop" | "push" | "reverse" | "shift" | "sort"
                | "splice" | "unshift"
        );
        self.open |= writing && name == "prototype";
        self.script.edits |= writing
            || matches!(
                name,
                "assign" | "copyWithin" | "defineProperties" | "defineProperty"
            );
        let input = (e.obj.as_ident()).is_some_and(|o| self.input == Some(o.to_id()));
        #[rustfmt::skip]
        let own = !name.starts_with("__") && !matches!(
            name, "" | "$nodes" | "hasOwnProperty" | "isPrototypeOf" | "propertyIsEnumerable"
                | "toLocaleString" | "toString" | "valueOf"
        );
        if input && own {
            if !self.fields.iter().any(|(field, _)| **field == *name) {
                self.fields.push((name.into(), Slot::ROOT))
            }
            return;
        }
        self.write(writing, |this| e.obj.visit_with(this));
        self.write(false, |this| e.prop.visit_with(this))
    }
    fn visit_assign_target(&mut self, target: &ast::AssignTarget) {
        self.acts(|this| this.write(true, |this| target.visit_children_with(this)))
    }
    fn visit_update_expr(&mut self, e: &ast::UpdateExpr) {
        self.acts(|this| this.write(true, |this| e.visit_children_with(this)))
    }
    fn visit_unary_expr(&mut self, e: &ast::UnaryExpr) {
        let delete = e.op == ast::UnaryOp::Delete;
        self.write(delete, |this| e.visit_children_with(this))
    }
    fn visit_for_head(&mut self, head: &ast::ForHead) {
        self.write(head.is_pat(), |this| head.visit_children_with(this))
    }

    fn visit_import_decl(&mut self, import: &ast::ImportDecl) {
        let library = LIBRARIES.iter().find(|name| import.src.value == **name);
        let requests = import.src.value == *"http";
        self.pauses |= requests;
        self.open |= library.is_none() && !requests;
        self.script.libraries.extend(library);
        let names = import.specifiers.iter().map(|s| s.local().to_id());
        self.imported.extend(names)
    }
    fn visit_named_export(&mut self, export: &ast::NamedExport) {
        self.open |= export.src.is_some()
    }
    fn visit_await_expr(&mut self, e: &ast::AwaitExpr) {
        self.open |= self.functions == 0;
        self.waits = true;
        e.visit_children_with(self)
    }
    fn visit_for_of_stmt(&mut self, s: &ast::ForOfStmt) {
        self.waits |= s.is_await;
        s.visit_children_with(self)
    }

    fn visit_fn_decl(&mut self, f: &ast::FnDecl) {
        self.declare(&f.ident);
        f.function.visit_with(self)
    }
    fn visit_class_decl(&mut self, c: &ast::ClassDecl) {
        self.declare(&c.ident);
        c.class.visit_with(self)
    }

    fn visit_stmt(&mut self, s: &ast::Stmt) {
        self.state |= self.functions == 0 && !s.is_decl() && !s.is_empty();
        s.visit_children_with(self)
    }
    fn visit_regex(&mut self, r: &ast::Regex) {
        self.state |= self.functions == 0 && r.flags.contains(['g', 'y'])
    }
    fn visit_call_expr(&mut self, e: &ast::CallExpr) {
        let freeze = |callee: &ast::Expr| {
            let member = callee.as_member()?;
            let names = (member.obj.as_ident()?, member.prop.as_ident()?);
            Some(names.0.sym == "Object" && self.is_global(names.0) && names.1.sym == "freeze")
        };
        let frozen = e.callee.as_expr().and_then(|callee| freeze(callee));
        self.state |= self.functions == 0 && frozen != Some(true);
        self.write(false, |this| e.visit_children_with(this))
    }
    fn visit_class_method(&mut self, m: &ast::ClassMethod) {
        self.state |= m.is_static && m.kind == ast::MethodKind::Getter;
        m.visit_children_with(self)
    }
    fn visit_class_prop(&mut self, p: &ast::ClassProp) {
        self.state |= p.is_static;
        p.visit_children_with(self)
    }
    fn visit_private_prop(&mut self, p: &ast::PrivateProp) {
        self.state |= p.is_static;
        p.visit_children_with(self)
    }
}
