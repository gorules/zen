//! Batch-local reuse only after projection has proved the actual publication.
//! The key describes the writer's operands. Never hash requests, receivers,
//! or entire observation trees, and never trust a hash without byte equality.
use super::chain::{Edit, Scalar, Series};
use super::publication::Publication;
use super::value::FastMap;
use crate::compiled::census::Census;
use crate::compiled::leaf::BorrowedScalar;
use crate::compiled::runtime::Site;
use std::cell::RefCell;
use std::sync::Arc;
use zen_expression::Variable;

const KEY_LIMIT: usize = 4096;
const ENTRY_LIMIT: usize = 64;
const BYTE_LIMIT: usize = 128 * 1024;

#[derive(Default)]
pub(super) struct Reuse {
    // A unique result elsewhere in a row need not defeat fragment reuse.
    fragments: RefCell<Cache>,
    rows: RefCell<Cache>,
}

// Codes are assigned once within this batch. A cache that releases its
// entries stays disabled. Frozen documents retain just the immutable text.
#[derive(Clone)]
pub(super) struct Shared {
    code: u8,
    text: Arc<str>,
}

pub(super) enum Fragment {
    Local(String),
    Shared(Shared),
}

impl Fragment {
    pub fn text(&self) -> &str {
        match self {
            Self::Local(text) => text,
            Self::Shared(shared) => &shared.text,
        }
    }
}

#[derive(Default)]
struct Key(Vec<u8>);

impl Key {
    fn scalar(&mut self, value: BorrowedScalar<'_>) -> Option<()> {
        match value {
            BorrowedScalar::Null => self.0.push(0),
            BorrowedScalar::Bool(v) => self.0.push(1 + u8::from(v)),
            BorrowedScalar::Number(v) => {
                self.0.push(3);
                self.0.extend_from_slice(&v.serialize());
            }
            BorrowedScalar::Text(v) => {
                if v.len() > KEY_LIMIT.saturating_sub(self.0.len()) {
                    return None;
                }
                self.0.push(4);
                self.0.extend_from_slice(&(v.len() as u16).to_ne_bytes());
                self.0.extend_from_slice(v.as_bytes());
            }
        }
        (self.0.len() <= KEY_LIMIT).then_some(())
    }

    fn results(&mut self, site: Site, columns: &[Vec<Variable>], items: bool) -> Option<()> {
        // The linked site fixes column count, names, paths and wire order.
        self.0.extend_from_slice(&site.0.to_ne_bytes());
        self.0.push(u8::from(items));
        for column in columns {
            self.0.extend_from_slice(&column.len().to_ne_bytes());
            if self.0.len() > KEY_LIMIT {
                return None;
            }
            for v in column {
                self.scalar(match v {
                    Variable::Null => BorrowedScalar::Null,
                    Variable::Number(v) => BorrowedScalar::Number(*v),
                    Variable::Bool(v) => BorrowedScalar::Bool(*v),
                    Variable::String(v) => BorrowedScalar::Text(v.as_str()),
                    _ => return None,
                })?;
            }
        }
        Some(())
    }

    fn row(&mut self, series: &Series) -> Option<()> {
        // Only complete root series. Their input was checked against this
        // request, the seed precedes this body and timings are in place.
        if series.entry.is_some() {
            return None;
        }
        self.0.extend_from_slice(&series.slot.to_ne_bytes());
        self.0.extend_from_slice(&series.ns.to_ne_bytes());
        for step in series.tail.iter() {
            self.0.extend_from_slice(&step.slot.to_ne_bytes());
            self.0.extend_from_slice(&step.ns.to_ne_bytes());
            self.0.push(u8::from(step.empty_input));
            match &step.edit {
                Edit::Output => self.0.push(0),
                Edit::Results(values) => {
                    self.0.push(1);
                    self.0.extend_from_slice(&values.len().to_ne_bytes());
                    for v in values {
                        self.scalar(match v {
                            Scalar::Number(v) => BorrowedScalar::Number(*v),
                            Scalar::Bool(v) => BorrowedScalar::Bool(*v),
                            Scalar::String(v) => BorrowedScalar::Text(v),
                        })?;
                    }
                }
                Edit::Published(publication) => {
                    let Publication::Results(Fragment::Shared(shared)) = &**publication else {
                        return None;
                    };
                    self.0.extend_from_slice(&[2, shared.code]);
                }
                Edit::Branches(arms) => {
                    self.0.push(3);
                    self.0.extend_from_slice(&arms.len().to_ne_bytes());
                    if arms.len() > KEY_LIMIT.saturating_sub(self.0.len()) / size_of::<u32>() {
                        return None;
                    }
                    for arm in arms {
                        self.0.extend_from_slice(&arm.to_ne_bytes());
                    }
                }
                Edit::Bound(_) => return None,
            }
            if self.0.len() > KEY_LIMIT {
                return None;
            }
        }
        Some(())
    }
}

#[derive(Default)]
struct Cache {
    entries: FastMap<Box<[u8]>, Shared>,
    scratch: Key,
    bytes: usize,
    hits: usize,
    misses: usize,
    disabled: bool,
}

enum Probe<'a> {
    Hit(Shared),
    Miss(&'a mut Cache),
    Skip,
}

impl Cache {
    fn disable(&mut self) {
        Census::domain("trace reuse disabled", 1, self.bytes);
        *self = Self {
            disabled: true,
            ..Default::default()
        };
    }

    fn probe(&mut self, build: impl FnOnce(&mut Key) -> Option<()>) -> Probe<'_> {
        if self.disabled {
            return Probe::Skip;
        }
        self.scratch.0.clear();
        let eligible = build(&mut self.scratch).is_some();
        if eligible {
            if let Some(entry) = self.entries.get(self.scratch.0.as_slice()) {
                self.hits += 1;
                return Probe::Hit(entry.clone());
            }
        }
        self.misses += 1;
        // Stop once at least sixteen misses yielded fewer than one hit
        // per three misses. Rejecting an unsupported edit also costs a probe.
        if self.misses >= 16 && self.hits < self.misses.div_ceil(3) {
            self.disable();
            Probe::Skip
        } else if eligible {
            Probe::Miss(self)
        } else {
            Probe::Skip
        }
    }

    fn save(&mut self, text: &str) -> Option<Shared> {
        let key = self.scratch.0.as_slice();
        let bytes = self.bytes + key.len() + text.len();
        if self.entries.len() == ENTRY_LIMIT || bytes > BYTE_LIMIT {
            self.disable();
            return None;
        }
        let shared = Shared {
            code: self.entries.len() as u8,
            text: text.into(),
        };
        self.bytes = bytes;
        self.entries.insert(key.into(), shared.clone());
        Some(shared)
    }
}

impl Reuse {
    pub fn fragment(
        &self,
        site: Site,
        columns: &[Vec<Variable>],
        items: bool,
        encode: impl FnOnce() -> String,
    ) -> Fragment {
        let mut cache = self.fragments.borrow_mut();
        match cache.probe(|key| key.results(site, columns, items)) {
            Probe::Hit(shared) => {
                Census::domain("trace fragments reused", 1, shared.text.len());
                Fragment::Shared(shared)
            }
            Probe::Miss(cache) => {
                let text = encode();
                if let Some(shared) = cache.save(&text) {
                    Census::domain("trace fragments cached", 1, text.len());
                    return Fragment::Shared(shared);
                }
                Fragment::Local(text)
            }
            Probe::Skip => Fragment::Local(encode()),
        }
    }

    pub fn row(&self, series: &Series, out: &mut String, encode: impl FnOnce(&mut String)) {
        let mut cache = self.rows.borrow_mut();
        match cache.probe(|key| key.row(series)) {
            Probe::Hit(shared) => {
                Census::domain("trace rows reused", 1, shared.text.len());
                Census::domain("trace reused edits", series.tail.len(), 0);
                out.push_str(&shared.text);
            }
            Probe::Miss(cache) => {
                let start = out.len();
                encode(out);
                if cache.save(&out[start..]).is_some() {
                    Census::domain("trace rows cached", 1, out.len() - start);
                }
            }
            Probe::Skip => encode(out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::trace::{chain::Step, collect::Template};

    #[test]
    fn fragment_codes_distinguish_sites_item_tags_and_exact_column_boundaries() {
        let cache = Reuse::default();
        let text = |s: &str| Variable::String(s.into());
        let values = [vec![text("a"), text("bc")]];
        let other = [vec![text("ab"), text("c")]];
        let split = [vec![text("a")], vec![text("bc")]];
        let numeric = [vec![Variable::Number(1.into())]];
        let scaled = [vec![Variable::Number(rust_decimal::Decimal::new(10, 1))]];
        for (site, items, columns, expected) in [
            (0, false, values.as_slice(), "base"),
            (1, false, values.as_slice(), "site"),
            (0, true, values.as_slice(), "items"),
            (0, false, other.as_slice(), "text"),
            (0, false, split.as_slice(), "columns"),
            (0, false, numeric.as_slice(), "integer"),
            (0, false, scaled.as_slice(), "scaled"),
        ] {
            let first = cache.fragment(Site(site), columns, items, || expected.into());
            assert_eq!(first.text(), expected);
            let repeated = cache.fragment(Site(site), columns, items, || panic!("cache miss"));
            assert_eq!(repeated.text(), expected);
        }
    }

    #[test]
    fn root_series_compare_step_order_timings_and_selected_arms() {
        let reuse = Reuse::default();
        let template = Arc::new(Template::new([]));
        let mut out = String::new();
        for (ns, step_ns, arms, text) in [
            (1, 2, [0, 1], "first"),
            (1, 2, [1, 0], "other"),
            (1, 3, [0, 1], "third"),
            (2, 2, [0, 1], "last"),
        ] {
            let series = Series {
                template: template.clone(),
                slot: 0,
                ns,
                tail: Arc::from([Step {
                    slot: 1,
                    ns: step_ns,
                    empty_input: false,
                    edit: Edit::Branches(smallvec::SmallVec::from_buf(arms)),
                }]),
                entry: None,
            };
            out.clear();
            reuse.row(&series, &mut out, |out| out.push_str(text));
            assert_eq!(out, text);
            out.clear();
            reuse.row(&series, &mut out, |_| panic!("cache miss"));
            assert_eq!(out, text);
        }
    }

    #[test]
    fn oversized_and_unproductive_probes_release_index_without_invalidating_text() {
        let reuse = Reuse::default();
        let columns = [vec![Variable::Bool(false)]];
        let saved = reuse.fragment(Site(0), &columns, false, || "saved".into());
        for site in 1..20 {
            reuse.fragment(Site(site), &columns, false, || "unique".into());
        }
        assert!(reuse.fragments.borrow().disabled);
        assert!(reuse.fragments.borrow().entries.is_empty());
        assert_eq!(saved.text(), "saved");

        let reuse = Reuse::default();
        let large = [vec![Variable::String("x".repeat(KEY_LIMIT).into())]];
        let skipped = reuse.fragment(Site(0), &large, false, || "oversize".into());
        assert!(matches!(skipped, Fragment::Local(_)));
        let text = reuse.fragment(Site(0), &columns, false, || "x".repeat(BYTE_LIMIT));
        assert_eq!(text.text().len(), BYTE_LIMIT);
        assert!(reuse.fragments.borrow().disabled);
        assert_eq!(reuse.fragments.borrow().bytes, 0);
    }
}
