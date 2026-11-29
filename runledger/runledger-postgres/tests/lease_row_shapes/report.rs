//! Per-cell lines and the final violation, gap and unrepresentable tables.

use std::collections::BTreeMap;

use super::cells::{EntryPoint, Factor};
use super::oracle::{Clause, Verdict};

/// Whether a cell's materialized row equals its entry point's base row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellRole {
    Control,
    Probe,
}

#[derive(Clone, Debug)]
pub enum CellOutcome {
    Unrepresentable {
        sqlstate: String,
        constraint: String,
    },
    Evaluated {
        verdict: Verdict,
        observed: String,
    },
}

#[derive(Clone, Debug)]
pub struct CellRecord {
    pub entry: EntryPoint,
    pub factor: Factor,
    pub role: CellRole,
    pub outcome: CellOutcome,
}

impl CellRecord {
    fn verdict_text(&self) -> String {
        match &self.outcome {
            CellOutcome::Unrepresentable {
                sqlstate,
                constraint,
            } => format!("UNREPRESENTABLE in schema ({sqlstate} {constraint})"),
            CellOutcome::Evaluated {
                verdict: Verdict::Pass(pass),
                ..
            } => pass.describe(),
            CellOutcome::Evaluated {
                verdict: Verdict::Violation(clauses),
                ..
            } => {
                let clauses: Vec<&str> = clauses.iter().map(|clause| clause.describe()).collect();
                format!("VIOLATION: {}", clauses.join(" + "))
            }
        }
    }

    pub fn line(&self) -> String {
        let role = match self.role {
            CellRole::Control => " [control]",
            CellRole::Probe => "",
        };
        let observed = match &self.outcome {
            CellOutcome::Unrepresentable { .. } => String::new(),
            CellOutcome::Evaluated { observed, .. } => format!(" || {observed}"),
        };
        format!(
            "{:<30} | {:<34} | {:<38} | {}{role}{observed}",
            self.entry.label(),
            self.factor.factor_label(),
            self.factor.value_label(),
            self.verdict_text(),
        )
    }
}

/// The stable baseline key of one violating cell: entry point (with its
/// variant and limit), factor, value class and the failed clause keys.
fn baseline_line(entry: EntryPoint, factor: Factor, clauses: &[Clause]) -> String {
    let clauses: Vec<&str> = clauses.iter().map(|clause| clause.key()).collect();
    format!(
        "{} | {} | {} | {}",
        entry.label(),
        factor.factor_label(),
        factor.value_label(),
        clauses.join("+")
    )
}

#[derive(Default)]
pub struct Summary {
    pub pass_counts: BTreeMap<&'static str, usize>,
    pub violation_clause_counts: BTreeMap<&'static str, usize>,
    pub violations: Vec<CellRecord>,
    pub violation_lines: Vec<String>,
    pub unrepresentable: Vec<CellRecord>,
    pub failed_controls: Vec<CellRecord>,
}

impl Summary {
    pub fn record(&mut self, cell: CellRecord) {
        match (&cell.outcome, cell.role) {
            (
                CellOutcome::Evaluated {
                    verdict: Verdict::Violation(_),
                    ..
                },
                CellRole::Control,
            ) => {
                self.failed_controls.push(cell.clone());
            }
            (_, CellRole::Control | CellRole::Probe) => {}
        }
        match &cell.outcome {
            CellOutcome::Unrepresentable { .. } => self.unrepresentable.push(cell),
            CellOutcome::Evaluated {
                verdict: Verdict::Pass(pass),
                ..
            } => *self.pass_counts.entry(pass.key()).or_default() += 1,
            CellOutcome::Evaluated {
                verdict: Verdict::Violation(clauses),
                ..
            } => {
                for clause in clauses {
                    *self
                        .violation_clause_counts
                        .entry(clause.key())
                        .or_default() += 1;
                }
                self.violation_lines
                    .push(baseline_line(cell.entry, cell.factor, clauses));
                self.violations.push(cell);
            }
        }
    }

    fn passes(&self) -> usize {
        self.pass_counts.values().sum()
    }

    pub fn print(&self) {
        println!("\n==== VIOLATIONS ({}) ====", self.violations.len());
        for cell in &self.violations {
            println!("{}", cell.line());
        }
        println!("\n==== GAP: no observable report (0) ====");
        println!("(claim skip warnings are captured with a test subscriber, so no cell is a gap)");
        println!(
            "\n==== UNREPRESENTABLE IN SCHEMA ({}) ====",
            self.unrepresentable.len()
        );
        for cell in &self.unrepresentable {
            println!("{}", cell.line());
        }
        println!(
            "\n==== FAILED CONTROLS ({}) ====",
            self.failed_controls.len()
        );
        for cell in &self.failed_controls {
            println!("{}", cell.line());
        }
        println!(
            "\n==== SUMMARY: {} cells: {} pass, {} violations, {} unrepresentable, {} failed controls ====",
            self.passes() + self.violations.len() + self.unrepresentable.len(),
            self.passes(),
            self.violations.len(),
            self.unrepresentable.len(),
            self.failed_controls.len(),
        );
        for (clause, count) in &self.pass_counts {
            println!("  {clause:<34} {count:>4} cells");
        }
        for (clause, count) in &self.violation_clause_counts {
            println!("  {clause:<34} {count:>4} cells (violation clause)");
        }
    }
}
