use crate::nodes::variable_json::VariableJson;
use ahash::HashMap;
use anyhow::Context;
use jsonschema::Validator;
use serde_json::Value;
use std::sync::{Arc, RwLock};

#[derive(Clone, Default, Debug)]
pub struct ValidatorCache {
    inner: Arc<RwLock<HashMap<u64, Arc<Validator<VariableJson>>>>>,
}

impl PartialEq for ValidatorCache {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl ValidatorCache {
    pub(crate) fn key(id: &str, name: &str, salt: u64) -> u64 {
        use std::hash::Hasher;
        let mut hasher = ahash::AHasher::default();
        hasher.write(id.as_bytes());
        hasher.write(name.as_bytes());
        hasher.write_u64(salt);
        hasher.finish()
    }
    pub(crate) fn compile(schema: &Value) -> anyhow::Result<Validator<VariableJson>> {
        Ok(jsonschema::options_for::<VariableJson>()
            .with_draft(jsonschema::Draft::Draft7)
            .with_format("date", zen_expression::DateValue::is_text)
            .with_format("date-time", zen_expression::DateValue::is_text)
            .build(schema)?)
    }

    pub fn get(&self, key: u64) -> Option<Arc<Validator<VariableJson>>> {
        let read = self.inner.read().ok()?;
        read.get(&key).cloned()
    }

    pub fn get_or_insert(
        &self,
        key: u64,
        schema: &Value,
    ) -> anyhow::Result<Arc<Validator<VariableJson>>> {
        if let Some(v) = self.get(key) {
            return Ok(v);
        }

        let mut w_shared = self
            .inner
            .write()
            .ok()
            .context("Failed to acquire lock on validator cache")?;
        let validator = Arc::new(Self::compile(schema)?);
        w_shared.insert(key, validator.clone());

        Ok(validator)
    }
}
