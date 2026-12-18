use klaw_spec::bill_patch::PartialAmendOp;
use klaw_spec::UnitCoord;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A single row from a bill's 신·구조문대비표 (side-by-side comparison table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonRow {
    pub target: UnitCoord,
    pub current_text: String,
    pub amended_text: String,
}

/// Cross-check classification per `docs/design/assembly-bills.md` §5.
///
/// Mismatches are never silently overwritten: they are surfaced explicitly as
/// `BaselineMismatch` or `NeedsReview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CrossCheckStatus {
    Verified,
    BaselineMismatch {
        expected_baseline: String,
        table_current: String,
    },
    NeedsReview {
        patched_text: String,
        table_amended: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossCheckOutcome {
    pub target: UnitCoord,
    pub status: CrossCheckStatus,
}

/// Canonicalizes statutory unit text for equivalence checks by collapsing whitespace.
pub fn normalize_text(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Canonical lookup key for a `UnitCoord` within a baseline snapshot map.
pub fn unit_coord_key(coord: &UnitCoord) -> String {
    let para = coord
        .2
        .map(|p| format!("제{p}항"))
        .unwrap_or_default();
    let item = coord
        .3
        .as_deref()
        .map(|i| format!("제{i}호"))
        .unwrap_or_default();
    let sub = coord
        .4
        .as_deref()
        .map(|s| format!("{s}목"))
        .unwrap_or_default();
    format!("{}{para}{item}{sub}", coord.1)
}

/// Applies matching `PartialAmendOp`s for `target` to `baseline` without mutating the source.
pub fn apply_ops_to_text(baseline: &str, target: &UnitCoord, ops: &[PartialAmendOp]) -> String {
    let mut current = baseline.to_string();
    for op in ops {
        match op {
            PartialAmendOp::ReplaceSpan {
                target: op_target,
                old_span,
                new_span,
            } if op_target == target => {
                if current.contains(old_span.as_str()) {
                    current = current.replacen(old_span.as_str(), new_span.as_str(), 1);
                }
            }
            PartialAmendOp::DeleteUnit { target: op_target } if op_target == target => {
                current.clear();
            }
            PartialAmendOp::InsertUnit {
                target: op_target,
                text,
            } if op_target == target => {
                current = text.clone();
            }
            _ => {}
        }
    }
    current
}

/// Cross-checks parsed amendment operations against a baseline snapshot and a 신·구조문대비표.
///
/// 1. Compares each table row's `current_text` against `baseline_units`. Any divergence emits
///    `CrossCheckStatus::BaselineMismatch`.
/// 2. Applies `ops` to the baseline text and compares the normalized result against
///    `row.amended_text`. Exact equivalence emits `CrossCheckStatus::Verified`; any divergence
///    emits `CrossCheckStatus::NeedsReview`.
pub fn cross_check_against_table(
    baseline_units: &BTreeMap<String, String>,
    ops: &[PartialAmendOp],
    table_rows: &[ComparisonRow],
) -> Vec<CrossCheckOutcome> {
    let mut outcomes = Vec::with_capacity(table_rows.len());

    for row in table_rows {
        let key = unit_coord_key(&row.target);
        let expected_baseline = baseline_units
            .get(&key)
            .cloned()
            .unwrap_or_default();

        if normalize_text(&expected_baseline) != normalize_text(&row.current_text) {
            outcomes.push(CrossCheckOutcome {
                target: row.target.clone(),
                status: CrossCheckStatus::BaselineMismatch {
                    expected_baseline,
                    table_current: row.current_text.clone(),
                },
            });
            continue;
        }

        let patched_text = apply_ops_to_text(&expected_baseline, &row.target, ops);
        if normalize_text(&patched_text) == normalize_text(&row.amended_text) {
            outcomes.push(CrossCheckOutcome {
                target: row.target.clone(),
                status: CrossCheckStatus::Verified,
            });
        } else {
            outcomes.push(CrossCheckOutcome {
                target: row.target.clone(),
                status: CrossCheckStatus::NeedsReview {
                    patched_text,
                    table_amended: row.amended_text.clone(),
                },
            });
        }
    }

    outcomes
}
