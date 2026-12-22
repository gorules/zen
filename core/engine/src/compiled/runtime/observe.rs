use super::*;

/// One Lane invocation over `width` logical rows.
#[derive(Debug, Clone)]
pub struct Submission {
    pub execution: lane::RunStats,
    pub id: ExprId,
    pub width: usize,
}

/// Optional per-run counters.
#[derive(Default, Debug, Clone)]
pub struct Diagnostics {
    pub submissions: Vec<Submission>,
    /// Rows assembled into owned records.
    pub records: usize,
    /// Owned whole-history records, including nested parent views.
    pub histories: usize,
    pub lookups: usize,
    pub validation_fallbacks: usize,
    pub child_preparations: usize,
    pub member_fallbacks: usize,
    pub runtimes: usize,
    pub wrappers: usize,
    pub bytecode_loads: usize,
}
impl Diagnostics {
    pub fn widths(&self) -> Vec<usize> {
        self.submissions.iter().map(|s| s.width).collect()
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
