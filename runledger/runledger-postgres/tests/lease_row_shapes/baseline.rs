//! Known-violations baseline. A passing run means "no new findings"; it does
//! not mean "no findings".

use std::collections::BTreeSet;

const BASELINE: &str = include_str!("known_violations.txt");

/// Result of comparing the run's violating cells with the checked-in list.
#[derive(Debug)]
pub enum BaselineComparison {
    Matches {
        known: usize,
    },
    Differs {
        new: Vec<String>,
        fixed: Vec<String>,
    },
}

impl BaselineComparison {
    pub fn print(&self) {
        match self {
            Self::Matches { known } => {
                println!(
                    "\n==== BASELINE: matches {known} known violations (no new findings) ===="
                );
            }
            Self::Differs { new, fixed } => {
                println!(
                    "\n==== BASELINE NEW: violations not in the baseline ({}) ====",
                    new.len()
                );
                for line in new {
                    println!("{line}");
                }
                println!(
                    "\n==== BASELINE FIXED: baseline entries that no longer violate ({}); remove them in the same change ====",
                    fixed.len()
                );
                for line in fixed {
                    println!("{line}");
                }
            }
        }
    }
}

/// Baseline entries in file order; comments and blank lines are skipped.
fn known_lines() -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut lines = Vec::new();
    for line in BASELINE
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        assert!(seen.insert(line), "duplicate baseline line: {line}");
        lines.push(line.to_owned());
    }
    lines
}

/// Compares the run's violating cells (in cell order) with the baseline.
pub fn compare(current: &[String]) -> BaselineComparison {
    let known = known_lines();
    let known_set: BTreeSet<&str> = known.iter().map(String::as_str).collect();
    let mut current_set = BTreeSet::new();
    for line in current {
        assert!(
            current_set.insert(line.as_str()),
            "two cells share one baseline key: {line}"
        );
    }
    let new: Vec<String> = current
        .iter()
        .filter(|line| !known_set.contains(line.as_str()))
        .cloned()
        .collect();
    let fixed: Vec<String> = known
        .iter()
        .filter(|line| !current_set.contains(line.as_str()))
        .cloned()
        .collect();
    match (new.is_empty(), fixed.is_empty()) {
        (true, true) => BaselineComparison::Matches { known: known.len() },
        (_, _) => BaselineComparison::Differs { new, fixed },
    }
}
