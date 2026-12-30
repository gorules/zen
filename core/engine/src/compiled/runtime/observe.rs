use super::{lane, Context, ExprId, Frame, Name};

#[derive(Debug, Clone)]
pub struct Submission {
    pub execution: lane::RunStats,
    pub id: ExprId,
    pub width: usize,
}

#[derive(Default, Debug, Clone)]
pub struct Diagnostics {
    pub submissions: Vec<Submission>,
    pub records: usize,
    /// Whether a write shows under every name of a record. Such a decision
    /// has no typed columns.
    pub references: bool,
    /// Owned whole-history records, including nested parent views.
    pub histories: usize,
    pub lookups: usize,
    pub validation_fallbacks: usize,
    pub child_preparations: usize,
    /// Realms made for a single request.
    pub runtimes: usize,
    /// Realms made for all rows of the run.
    pub shared: usize,
}
impl Diagnostics {
    pub fn widths(&self) -> Vec<usize> {
        self.submissions.iter().map(|s| s.width).collect()
    }
}

/// One node or policy block, over all rows of a run.
#[derive(Debug, Clone, Default)]
pub struct Entry {
    /// The entry of the node which called this decision.
    pub caller: Option<usize>,
    pub policy: Option<Name>,
    pub id: Name,
    /// Rows which reached it. Inside a loop, once for each item.
    pub rows: Vec<usize>,
    /// Rows with a matched rule or branch, next to its index in rules.
    pub matched: Vec<usize>,
    pub rules: Vec<usize>,
    /// Rows which failed in this node or in a decision it called. A policy
    /// block only names its own failures, not those of a block it needs.
    pub failed: Vec<usize>,
}

/// What ran and what matched, without the values of a full trace.
#[derive(Default, Debug, Clone)]
pub struct Journal {
    entries: Vec<Entry>,
    index: ahash::HashMap<(Option<usize>, Option<Name>, Name), usize>,
    current: Option<usize>,
}
impl Journal {
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
    pub(super) fn enter(
        &mut self,
        policy: Option<&Name>,
        id: &Name,
        rows: impl Iterator<Item = usize>,
    ) -> Option<usize> {
        let caller = self.current.filter(|_| policy.is_none());
        let key = (caller, policy.cloned(), id.clone());
        let at = *self.index.entry(key).or_insert_with_key(|(_, policy, id)| {
            self.entries.push(Entry {
                caller,
                policy: policy.clone(),
                id: id.clone(),
                ..Default::default()
            });
            self.entries.len() - 1
        });
        self.entries[at].rows.extend(rows);
        self.current.replace(at)
    }
    pub(super) fn leave(&mut self, caller: Option<usize>, failed: impl Iterator<Item = usize>) {
        self.failed(failed);
        self.current = caller
    }
    fn failed(&mut self, rows: impl Iterator<Item = usize>) {
        if let Some(at) = self.current {
            self.entries[at].failed.extend(rows)
        }
    }
    pub(super) fn matched(&mut self, row: usize, rules: impl IntoIterator<Item = usize>) {
        let entry = &mut self.entries[self.current.expect("entered")];
        for rule in rules {
            entry.matched.push(row);
            entry.rules.push(rule)
        }
    }
}

impl Frame<'_> {
    pub(super) fn report(&self, rows: &[usize], cx: &mut Context) {
        if let Some(journal) = cx.journal.as_deref_mut().filter(|_| self.failed > 0) {
            journal.failed(rows.iter().copied().filter(|&r| !self.live(r)))
        }
    }
}

impl Context<'_> {
    #[inline]
    pub(super) fn observe(&mut self, record: impl FnOnce(&mut Diagnostics)) {
        if let Some(d) = self.metrics.as_deref_mut() {
            record(d)
        }
    }
}
