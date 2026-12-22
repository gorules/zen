pub mod api;
mod iterations;
mod patch;
pub(crate) mod series;
pub(crate) use series::Series;
pub(crate) mod frontier;
pub(crate) mod graph;
pub(crate) mod policy;

pub(crate) use graph::{Event, GraphEvents};
pub(crate) use policy::PolicyEvents;
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
pub(crate) struct Pointer;
impl Pointer {
    pub(crate) fn encode(path: &str) -> String {
        let mut out = String::new();
        for part in path.split('.') {
            out.push('/');
            out.push_str(&part.replace('~', "~0").replace('/', "~1"));
        }
        out
    }
}
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum Hit {
    Named { index: usize, id: Arc<str> },
    Index(usize),
}
impl Hit {
    pub fn new(index: usize, id: Option<Arc<str>>) -> Self {
        if let Some(id) = id {
            Self::Named { index, id }
        } else {
            Self::Index(index)
        }
    }
}
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ResultField {
    pub id: Arc<str>,
    pub key: Arc<str>,
    pub value: Value,
}

#[derive(Default, Debug, Clone)]
pub(crate) enum Facts {
    #[default]
    None,
    Branches(Vec<Arc<str>>),
    Hits(Vec<Hit>),
    Results {
        fields: Vec<ResultField>,
        repeated: bool,
    },
    Call(api::TraceDocument),
    Data(Value),
    Log(Value),
    Parts {
        selected: Value,
        parts: Vec<Facts>,
        failed: Option<usize>,
        merge: bool,
    },
}
