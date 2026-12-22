use super::*;

/// One actual Lane invocation. Versions are per logical domain and
/// conservative for overlapping paths. Readiness follows submission order.
#[derive(Debug, Clone)]
pub struct Submission {
    pub execution: lane::RunStats,
    pub id: ExprId,
    pub site: usize,
    pub sites: Vec<usize>,
    pub domain: usize,
    pub ready: usize,
    pub width: usize,
    pub reads: Vec<(Slot, usize)>,
    pub ordered: bool,
}

/// Optional per-run counters. Lane widths count submitted logical rows.
#[derive(Default, Debug, Clone)]
pub struct Diagnostics {
    pub widths: Vec<usize>,
    pub dependency_widths: Vec<usize>,
    pub validated: usize,
    pub validation_fallbacks: usize,
    pub child_loads: usize,
    pub child_preparations: usize,
    pub dynamic_widths: Vec<usize>,
    pub grouped_sites: usize,
    pub independent_widths: Vec<usize>,
    pub submissions: Vec<Submission>,
    pub domains: usize,
    pub reused_tests: usize,
    pub skipped_rules: usize,
    pub candidates: usize,
    pub lookups: usize,
    pub exceptional: usize,
    pub trace_cells: usize,
    pub rule_checks: usize,
    pub gathered: usize,
    pub copied: usize,
    pub records: usize,
    pub lazy_nodes: usize,
    pub snapshot_nodes: usize,
    pub joined_exceptions: usize,
    pub forwarded: usize,
    /// Owned whole-history records, including nested parent views.
    pub histories: usize,
    pub history_fields: usize,
    pub history_keys: usize,
    pub hosts: usize,
    pub runtimes: usize,
    pub contexts: usize,
    pub modules: usize,
    pub bytecode_loads: usize,
    pub isolated_rows: usize,
    pub handlers: usize,
    pub wrappers: usize,
    pub joined_fields: usize,
    pub list_domains: usize,
    pub member_reuses: usize,
    pub member_items: usize,
    pub parent_bindings: usize,
    pub member_fallbacks: usize,
    pub exceptional_parents: usize,
    pub shared_items: usize,
    pub typed_reads: usize,
    pub linked_calls: usize,
    pub reused_frames: usize,
}

impl Context<'_> {
    #[inline]
    pub(super) fn observe(&mut self, record: impl FnOnce(&mut Diagnostics)) {
        if let Some(d) = self.metrics.as_deref_mut() {
            record(d)
        }
    }
}
impl Frame<'_> {
    pub(super) fn submission(
        &self,
        cx: &mut Context,
        e: &Expr,
        map: &Mapping,
        code: &lane::Program,
        width: usize,
    ) {
        cx.observe(|d| {
            let reads: Vec<_> = code
                .reads()
                .filter_map(|dep| match dep.access {
                    lane::Access::Read(s) => {
                        let addr = map[s];
                        Some((addr, self.versions[addr.index()]))
                    }
                    _ => None,
                })
                .collect();
            d.typed_reads += reads
                .iter()
                .filter(|(slot, _)| {
                    matches!(
                        self.data.column(*slot),
                        Some(Column::I64(_) | Column::Decimal(_) | Column::Bool(_))
                    )
                })
                .count();
            d.widths.push(width);
            d.submissions.push(Submission {
                execution: self.vm.diagnostics().expect("enabled diagnostics"),
                id: e.id,
                site: e.site,
                sites: vec![e.site],
                domain: self.domain,
                ready: self.clock,
                width,
                ordered: e.ordered,
                reads,
            });
        })
    }
}
