//! Split only at complete wire records. Explicit portions (including custom
//! values) are written once on the originating thread. Deferred portions
//! contain immutable cells, wire fragments and source coordinates only. No receiver,
//! borrowed column, VM state or local handle escapes the invocation.
use super::chain::Series;
use super::rows::RowWriter;
use crate::compiled::census::Census;

pub(super) enum Part {
    Root(std::sync::Arc<Series>),
    Children {
        calls: Vec<Series>,
        looped: bool,
        reused: bool,
    },
}

#[derive(Default)]
pub(super) struct Pending(Vec<(usize, Part)>);

impl Pending {
    pub fn push(&mut self, at: usize, part: Part) {
        if cfg!(test) || Census::on() {
            let count = match &part {
                Part::Root(series) => series.children(),
                Part::Children { calls, .. } => {
                    calls.len() + calls.iter().map(Series::children).sum::<usize>()
                }
            };
            if count > 0 {
                Census::domain("trace deferred children", count, size_of::<Series>());
            }
        }
        self.0.push((at, part));
    }

    pub fn finish(self, text: String) -> Result<Frozen, String> {
        if self.0.is_empty() {
            return Err(text);
        }
        Census::domain("trace deferred documents", 1, size_of::<Frozen>());
        Census::domain("trace explicit bytes", text.len(), 1);
        Ok(Frozen {
            text,
            parts: self.0,
        })
    }
}

pub(super) struct Frozen {
    text: String,
    parts: Vec<(usize, Part)>,
}

impl Frozen {
    pub fn encode(&self) -> String {
        Census::domain("trace deferred encodings", 1, 0);
        let mut out = String::with_capacity(self.text.len() + 256);
        let mut start = 0;
        for &(at, ref part) in &self.parts {
            out.push_str(&self.text[start..at]);
            start = at;
            match part {
                Part::Root(series) => {
                    RowWriter::new(&series.template).series(series, &mut out);
                }
                Part::Children {
                    calls,
                    looped,
                    reused,
                } => {
                    RowWriter::new(&calls[0].template).children(calls, *looped, *reused, &mut out);
                }
            }
        }
        out.push_str(&self.text[start..]);
        out
    }
}
