use super::*;
use crate::nodes::function::v2::strip::TypeStripper;
use rquickjs::context::intrinsic;
use std::collections::HashSet;
use swc_common::{Mark, SyntaxContext, GLOBALS};
use swc_ecma_ast as ast;
use swc_ecma_transforms_base::resolver;
use swc_ecma_visit::{Visit, VisitMutWith, VisitWith};

const LIBRARIES: [&str; 2] = ["dayjs", "big.js"];

impl Compiler {
    pub(super) fn script(&mut self, id: &Name, source: &Name) -> Script {
        let key = (id.clone(), source.clone());
        if let Some(script) = self.scripts.get(&key) {
            return script.clone();
        }
        let source = TypeStripper::strip(source);
        let mut script = TypeStripper::parse(&source).map_or_else(Script::default, Facts::read);
        let parts = script.parts.join(", ");
        let code = match script.sharing {
            Sharing::Module => &format!("{source}\nexport const $parts = () => [{parts}];"),
            _ => source.as_ref(),
        };
        script.code = self.bytecode(id, code);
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
}
impl Facts {
    fn read(mut module: ast::Module) -> Script {
        GLOBALS.set(&Default::default(), || {
            let unresolved = Mark::new();
            module.visit_mut_with(&mut resolver(unresolved, Mark::new(), false));
            let mut facts = Self {
                globals: SyntaxContext::empty().apply_mark(unresolved),
                input: module.body.iter().find_map(Self::input),
                ..Self::default()
            };
            module.visit_with(&mut facts);
            let state = facts.state || !facts.written.is_subset(&facts.locals);
            Script {
                sharing: match (facts.open, state) {
                    (true, _) => Sharing::Nothing,
                    (_, true) => Sharing::Realm,
                    _ => Sharing::Module,
                },
                fields: (facts.input.is_some() && !facts.whole).then_some(facts.fields),
                ..facts.script
            }
        })
    }

    /// The name of the first parameter of the handler.
    fn input(item: &ast::ModuleItem) -> Option<ast::Id> {
        let decl = &item.as_module_decl()?.as_export_decl()?.decl;
        let pat = match decl {
            ast::Decl::Fn(f) if f.ident.sym == "handler" => &f.function.params.first()?.pat,
            ast::Decl::Var(v) => {
                let var = v.decls.first()?;
                var.name.as_ident().filter(|name| name.sym == "handler")?;
                match var.init.as_deref()? {
                    ast::Expr::Arrow(f) => f.params.first()?,
                    ast::Expr::Fn(f) => &f.function.params.first()?.pat,
                    _ => return None,
                }
            }
            _ => return None,
        };
        pat.as_ident().map(|name| name.to_id())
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
        self.script.console |= global && own;
        self.whole |= self.input.as_ref() == Some(&id) || global && name.sym == "arguments";
        self.open |= global && hidden;
        if self.writing {
            self.open |= global && !own || self.imported.contains(&id);
            self.written.insert(id);
        }
    }
    fn visit_ident_name(&mut self, name: &ast::IdentName) {
        self.script.draws |= name.sym == "random"
    }
    fn visit_str(&mut self, text: &ast::Str) {
        self.script.draws |= text.value == *"random"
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
        self.open |= library.is_none();
        self.script.libraries.extend(library);
        let names = import.specifiers.iter().map(|s| s.local().to_id());
        self.imported.extend(names)
    }
    fn visit_named_export(&mut self, export: &ast::NamedExport) {
        self.open |= export.src.is_some()
    }
    fn visit_await_expr(&mut self, e: &ast::AwaitExpr) {
        self.open |= self.functions == 0;
        e.visit_children_with(self)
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
