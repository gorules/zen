use super::transform::Item;
use crate::compiled::{
    compiler::graph::{GraphPlan as Program, Stage as Step},
    engine::Caches,
};
use crate::{
    compiled::program::{Instruction, Port},
    decision_graph::schema_dict,
    loader::DynamicLoader,
    model::{CustomNodeContent, FunctionNodeContent, InputNodeContent, OutputNodeContent},
    nodes::{
        custom::{CustomNodeHandler, DynamicCustomNode},
        function::http_handler::DynamicHttpHandler,
        input::InputNodeHandler,
        output::OutputNodeHandler,
        NodeContext, NodeContextBase, NodeContextConfig, NodeHandler, NodeHandlerExtensions,
    },
    EvaluationOptions,
};
use serde_json::Value;
use std::{cell::OnceCell, sync::Arc};
use zen_expression::{context::EvaluationContext, Variable};
#[path = "javascript.rs"]
mod javascript;
pub(crate) enum HostCall {
    Custom(CustomNodeContent),
    JavaScript(FunctionNodeContent),
}
pub(super) struct Schema {
    value: Arc<Value>,
    salt: u64,
    path_order: bool,
}
#[derive(Clone)]
pub(crate) struct Host {
    pub loader: DynamicLoader,
    pub adapter: DynamicCustomNode,
    pub http: DynamicHttpHandler,
    pub cache: Arc<Caches>,
}
impl Host {
    pub(super) async fn schema(
        &self,
        p: &Program,
        step: &Step,
        schema: Option<&Arc<Value>>,
        physical: bool,
    ) -> Result<Option<Schema>, String> {
        let bind = |value: Arc<Value>, salt| Schema {
            path_order: !physical || Self::converts_dates(&value),
            value,
            salt,
        };
        let Some(schema) = schema else {
            return Ok(None);
        };
        if let Some(resolved) = &p.content.resolved_schemas {
            if let Some(entry) = resolved.get(&step.binding.id) {
                return Ok(Some(bind(entry.0.clone(), entry.1)));
            }
        }
        if !schema_dict::schema_references_dictionary(schema) {
            return Ok(Some(bind(schema.clone(), 0)));
        }
        let dicts = schema_dict::load_import_dictionaries(&self.loader, &p.content.imports).await?;
        let (value, salt) = schema_dict::resolve_schema(schema, &dicts)?;
        Ok(Some(bind(Arc::new(value), salt)))
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn invoke(
        &self,
        p: &Program,
        step: &Step,
        input: Variable,
        nodes: Option<Variable>,
        cx: &EvaluationContext,
        options: EvaluationOptions,
        depth: u8,
        schema: Option<&Schema>,
    ) -> Item {
        let node = &step.binding;
        let extensions = NodeHandlerExtensions {
            loader: self.loader.clone(),
            custom_node: self.adapter.clone(),
            http_handler: self.http.clone(),
            validator_cache: Arc::new(OnceCell::from(p.content.validator_cache.clone())),
            stripped_functions: p.content.stripped_functions.clone(),
            ..Default::default()
        };
        let config = NodeContextConfig {
            trace: options.trace,
            max_depth: options.max_depth,
            validation_salt: schema.map_or(0, |p| p.salt),
            ..Default::default()
        };
        let base = NodeContextBase {
            id: node.id.clone(),
            name: node.name.clone(),
            input,
            nodes,
            iteration: depth,
            extensions,
            config,
            trace: None,
        };
        let result = match &step.op {
            Instruction::Bind(Port::Input) => {
                InputNodeHandler
                    .handle(NodeContext::from_base(
                        base.clone(),
                        InputNodeContent {
                            schema: schema.map(|v| v.value.clone()),
                        },
                    ))
                    .await
            }
            Instruction::Bind(Port::Output) => {
                OutputNodeHandler
                    .handle(NodeContext::from_base(
                        base.clone(),
                        OutputNodeContent {
                            schema: schema.map(|v| v.value.clone()),
                        },
                    ))
                    .await
            }
            Instruction::Host(HostCall::Custom(content)) => {
                CustomNodeHandler
                    .handle(NodeContext::from_base(base.clone(), content.clone()))
                    .await
            }
            Instruction::Host(HostCall::JavaScript(content)) => {
                return Box::pin(javascript::JavaScript::invoke(self, base, content, cx)).await
            }
            _ => unreachable!(),
        };
        match result {
            Ok(r) => {
                let mut item = Item::new(if matches!(step.op, Instruction::Bind(Port::Input)) {
                    crate::compiled::access::Isolation::zoned(&r.output, cx).unwrap_or(r.output)
                } else {
                    r.output
                });
                if options.trace {
                    if let Some(data) = r.trace_data.filter(|v| !matches!(v, Variable::Null)) {
                        item.facts = crate::compiled::trace::Facts::Data(data.to_value());
                    }
                }
                item
            }
            Err(e) => {
                // Native batches have a field order. For a record request
                // or a schema with date conversion, resolve competing
                // failures in path order before any conversion takes place.
                if let Some(schema) = schema.filter(|s| s.path_order) {
                    let schema = &schema.value;
                    let context = NodeContext::<InputNodeContent, Variable>::from_base(
                        base.clone(),
                        InputNodeContent {
                            schema: Some(schema.clone()),
                        },
                    );
                    if let Err(sorted) = context.validate(schema, &Self::ordered(&base.input)) {
                        return Item::fail(sorted);
                    }
                }
                Item::fail(e)
            }
        }
    }
    fn converts_dates(schema: &Value) -> bool {
        use crate::nodes::input::dates::DeclaredDates;
        match schema {
            Value::Object(fields) => {
                DeclaredDates::declared_map(fields)
                    || fields
                        .get("properties")
                        .and_then(Value::as_object)
                        .is_some_and(|props| props.values().any(Self::converts_dates))
                    || ["items", "anyOf", "oneOf", "allOf"]
                        .iter()
                        .any(|key| fields.get(*key).is_some_and(Self::converts_dates))
            }
            Value::Array(variants) => variants.iter().any(Self::converts_dates),
            _ => false,
        }
    }
    fn ordered(input: &Variable) -> Variable {
        match input {
            Variable::Object(o) => {
                let o = o.borrow();
                let mut entries: Vec<_> = o.iter().collect();
                entries.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
                let mut sorted = zen_types::variable::VariableMap::with_capacity(entries.len());
                for (k, v) in entries {
                    sorted.insert(k.clone(), Self::ordered(v));
                }
                Variable::from_object(sorted)
            }
            Variable::Array(a) => {
                Variable::from_array(a.borrow().iter().map(Self::ordered).collect())
            }
            _ => input.clone(),
        }
    }
}
