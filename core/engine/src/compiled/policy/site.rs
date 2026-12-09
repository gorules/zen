use std::sync::Arc;


use crate::compiled::policy::blocks::{MatchSelection, TableSelection};
use crate::policy::blocks::BlockReadPlan;

pub(crate) enum Pick {
    Match(MatchSelection),
    Table(TableSelection),
}

impl Pick {
    pub(crate) fn collect_reads(&self, plan: &BlockReadPlan, out: &mut Vec<Arc<str>>) {
        match self {
            Pick::Match(selection) => {
                if let Some(arm_id) = &selection.matched_arm {
                    if let Some(reads) = plan.match_arm_reads(arm_id) {
                        out.extend(reads.iter().cloned());
                    }
                }
            }
            Pick::Table(selection) => {
                for (row_idx, col_id) in &selection.used_cells {
                    out.extend(plan.cell_reads(*row_idx, col_id));
                }
            }
        }
    }
}
