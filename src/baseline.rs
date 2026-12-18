//! A baseline: the allocations a workspace has and has not fixed yet, so
//! that a check against it fails only on new ones.
//!
//! Each line is `file | function | reasons | source`, where source is the
//! line's code with its spacing collapsed. Line numbers are left out so
//! that editing code above a listed line does not unlist it.

use std::collections::HashMap;

pub const HEADER: &str = "\
# Allocations cargo noalloc reports that are not fixed yet, as
# file | function | reasons | the line's code.
# Delete the lines you fix, or run cargo noalloc --prune. Never add one.
";

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Entry {
    pub file: String,
    pub function: String,
    pub reasons: String,
    pub source: String,
}

impl std::fmt::Display for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} | {} | {} | {}",
            self.file, self.function, self.reasons, self.source
        )
    }
}

/// Collapses a line of code's whitespace, so reindenting it keeps it listed.
pub fn normalize_source(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn parse(text: &str) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.splitn(4, " | ").collect();
        let [file, function, reasons, source] = parts[..] else {
            return Err(format!(
                "line {}: want `file | function | reasons | source`",
                i + 1
            ));
        };
        entries.push(Entry {
            file: file.to_string(),
            function: function.to_string(),
            reasons: reasons.to_string(),
            source: source.to_string(),
        });
    }
    Ok(entries)
}

pub fn render(entries: &[Entry]) -> String {
    let mut sorted = entries.to_vec();
    sorted.sort();
    let mut out = HEADER.to_string();
    for e in sorted {
        out.push_str(&e.to_string());
        out.push('\n');
    }
    out
}

pub struct Diff<T> {
    /// Current findings the baseline does not list.
    pub new: Vec<T>,
    /// Baseline entries no current finding matches.
    pub stale: Vec<Entry>,
}

/// Matches current findings against a baseline, each entry matching at
/// most one finding, as a list can hold the same line twice.
pub fn compare<'a, T>(baseline: &[Entry], current: &'a [(Entry, T)]) -> Diff<&'a T> {
    let mut remaining: HashMap<&Entry, usize> = HashMap::new();
    for e in baseline {
        *remaining.entry(e).or_default() += 1;
    }
    let mut new = Vec::new();
    for (entry, item) in current {
        match remaining.get_mut(entry) {
            Some(n) if *n > 0 => *n -= 1,
            _ => new.push(item),
        }
    }
    let mut stale = Vec::new();
    for e in baseline {
        if let Some(n) = remaining.get_mut(e)
            && *n > 0
        {
            *n -= 1;
            stale.push(e.clone());
        }
    }
    Diff { new, stale }
}

/// The baseline with each of `stale` taken out once.
pub fn without(baseline: &[Entry], stale: &[Entry]) -> Vec<Entry> {
    let mut kept = baseline.to_vec();
    for e in stale {
        if let Some(i) = kept.iter().position(|k| k == e) {
            kept.remove(i);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(source: &str) -> Entry {
        Entry {
            file: "src/lib.rs".into(),
            function: "demo::f".into(),
            reasons: "calls alloc::fmt::format".into(),
            source: source.into(),
        }
    }

    #[test]
    fn round_trips_through_text() {
        let entries = vec![entry("let s = format!(\"{a} | {b}\");")];
        assert_eq!(parse(&render(&entries)).unwrap(), entries);
    }

    #[test]
    fn reports_new_findings_and_stale_entries() {
        let baseline = vec![entry("a();"), entry("a();"), entry("gone();")];
        let current = vec![
            (entry("a();"), 1),
            (entry("a();"), 2),
            (entry("a();"), 3),
            (entry("new();"), 4),
        ];
        let diff = compare(&baseline, &current);
        assert_eq!(diff.new, vec![&3, &4]);
        assert_eq!(diff.stale, vec![entry("gone();")]);
    }

    #[test]
    fn prunes_one_copy_per_stale_entry() {
        let baseline = vec![entry("a();"), entry("a();"), entry("b();")];
        assert_eq!(
            without(&baseline, &[entry("a();"), entry("b();")]),
            vec![entry("a();")]
        );
    }

    #[test]
    fn rejects_malformed_lines() {
        assert!(parse("# header\nsrc/lib.rs | f | r\n").is_err());
    }

    #[test]
    fn ignores_indentation() {
        assert_eq!(
            normalize_source("    let x =   vec![1];  "),
            "let x = vec![1];"
        );
    }

    fn field() -> impl proptest::strategy::Strategy<Value = String> {
        "[a-z:<>;_ ]{1,12}".prop_filter("no separator", |f| !f.contains(" | "))
    }

    fn any_entry() -> impl proptest::strategy::Strategy<Value = Entry> {
        (field(), field(), field(), "[a-z|(){}; ]{0,20}").prop_map(
            |(file, function, reasons, source)| Entry {
                file,
                function,
                reasons,
                source: normalize_source(&source),
            },
        )
    }

    use proptest::strategy::Strategy as _;

    proptest::proptest! {
        #[test]
        fn any_baseline_round_trips(entries in proptest::collection::vec(any_entry(), 0..8)) {
            let mut sorted = entries.clone();
            sorted.sort();
            proptest::prop_assert_eq!(parse(&render(&entries)).unwrap(), sorted);
        }

        #[test]
        fn every_finding_and_entry_is_matched_once(
            listed in proptest::collection::vec(0u8..4, 0..8),
            found in proptest::collection::vec(0u8..4, 0..8),
        ) {
            let entry_for = |n: u8| entry(&n.to_string());
            let baseline: Vec<Entry> = listed.iter().map(|&n| entry_for(n)).collect();
            let current: Vec<(Entry, u8)> = found.iter().map(|&n| (entry_for(n), n)).collect();
            let diff = compare(&baseline, &current);
            let kept = without(&baseline, &diff.stale);
            let sorted = |mut v: Vec<Entry>| {
                v.sort();
                v
            };
            // The baseline is what still matches plus what is stale.
            let mut whole = kept.clone();
            whole.extend(diff.stale.iter().cloned());
            proptest::prop_assert_eq!(sorted(whole), sorted(baseline.clone()));
            // The findings are what matches plus what is new.
            let mut found_again: Vec<Entry> = kept.clone();
            found_again.extend(diff.new.iter().map(|&&n| entry_for(n)));
            let current_entries: Vec<Entry> = current.iter().map(|(e, _)| e.clone()).collect();
            proptest::prop_assert_eq!(sorted(found_again), sorted(current_entries));
            // After pruning, nothing is stale.
            proptest::prop_assert!(compare(&kept, &current).stale.is_empty());
        }
    }
}
