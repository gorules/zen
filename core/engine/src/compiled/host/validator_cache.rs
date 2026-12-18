pub(crate) use crate::nodes::validator_cache::ValidatorCache;
use ahash::AHasher;
use std::hash::Hasher;

pub(crate) struct Validators;

impl Validators {
    pub(crate) fn key(id: &str, name: &str, salt: u64) -> u64 {
        let mut hasher = AHasher::default();
        hasher.write(id.as_bytes());
        hasher.write(name.as_bytes());
        hasher.write_u64(salt);
        hasher.finish()
    }
}
