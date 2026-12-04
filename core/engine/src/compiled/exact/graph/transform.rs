use super::Row;
use crate::compiled::host::{NodeResponse, NodeResult};
use crate::compiled::pinning::Located;
use crate::compiled::trace::collect::Fact;
use std::future::Future;
use std::ops::Deref;
use zen_expression::context::EvaluationContext;
use zen_expression::Variable;
use zen_types::decision::{TransformAttributes, TransformExecutionMode};

impl Row<'_> {
    pub(crate) fn source(
        &self,
        attributes: &TransformAttributes,
    ) -> Result<Variable, crate::compiled::host::NodeError> {
        match &attributes.input_field {
            None => Ok(self.input.clone()),
            Some(input_field) => {
                let mut session = self.session();
                session.locate(Located::input(self.id));
                session
                    .run_standard(input_field.deref())
                    .map_err(|err| self.error(crate::compiled::exact::Failure::input(err)))
            }
        }
    }

    pub(crate) async fn transform<F, Fut>(
        &self,
        attributes: &TransformAttributes,
        evaluate: F,
    ) -> NodeResult
    where
        F: Fn(Variable, bool, EvaluationContext) -> Fut,
        Fut: Future<Output = NodeResult>,
    {
        let input = self.source(attributes)?;

        let output = match attributes.execution_mode {
            TransformExecutionMode::Single => {
                let response = evaluate(input, false, self.context.clone()).await?;
                if let Some(td) = response.trace_data {
                    self.record(|recorder| recorder.data(td));
                }

                response.output
            }
            TransformExecutionMode::Loop => {
                let input_array_ref = input
                    .as_array()
                    .ok_or_else(|| self.error("Expected an array".to_string()))?;
                let input_array = input_array_ref.borrow().clone();
                let mut items: Option<Vec<Fact>> =
                    self.traced().then(|| Vec::with_capacity(input_array.len()));

                let mut output_array = Vec::with_capacity(input_array.len());
                for (index, input) in input_array.iter().enumerate() {
                    let has_more = index < input_array.len() - 1;
                    let response =
                        Box::pin(evaluate(input.clone(), has_more, self.context.item(index)))
                            .await?;
                    if let Some(items) = items.as_mut() {
                        if let Some(recorder) = self.recorder {
                            items.push(recorder.item(response.trace_data));
                        }
                    }

                    output_array.push(crate::compiled::exact::Attributes::item(
                        attributes.pass_through,
                        input,
                        response.output,
                    ));
                }

                if let Some(items) = items {
                    self.record(|recorder| recorder.items(items));
                }
                Variable::from_array(output_array)
            }
        };

        let output = crate::compiled::exact::Attributes::finish(
            attributes.output_path.as_deref(),
            attributes.pass_through,
            &self.input,
            output,
        );

        Ok(NodeResponse {
            output,
            trace_data: None,
        })
    }
}
