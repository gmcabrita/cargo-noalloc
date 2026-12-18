//! What the check prints, and the baseline it keeps.

use std::io::{self, Write};
use std::path::Path;

use crate::analysis::{Finding, Line, Outcome, Reason};
use crate::baseline::{self, Entry};
use crate::hash::FxHashMap;
use crate::names;
use crate::paths::Locality;

/// Each finding as a baseline entry, and as the text to print for it.
pub type Described = Vec<(Entry, String)>;

pub fn write_failed(e: io::Error) -> String {
    format!("writing the output: {e}")
}

pub fn describe(findings: &[Finding], locality: &Locality, report: bool) -> Described {
    let mut sources = Sources::default();
    findings
        .iter()
        .map(|f| {
            let reasons: Vec<String> = f.reasons.keys().map(ToString::to_string).collect();
            let file = locality.show(&f.file);
            let function = names::display(&f.function);
            let entry = Entry {
                file: file.clone(),
                function: function.clone(),
                reasons: reasons.join("; "),
                source: baseline::normalize_source(sources.line(&f.file, f.line)),
            };
            let mut text = format!("{file}:{}: {function}: {}\n", f.line, entry.reasons);
            if report {
                for (reason, path) in &f.reasons {
                    if let Reason::Calls { .. } = reason {
                        text.push_str("    because ");
                        text.push_str(&path.join(" > "));
                        text.push('\n');
                    }
                }
            }
            (entry, text)
        })
        .collect()
}

pub fn print_findings(current: &Described, out: &mut dyn Write) -> io::Result<bool> {
    for (_, text) in current {
        out.write_all(text.as_bytes())?;
    }
    Ok(!current.is_empty())
}

pub fn start_baseline(current: &Described) -> String {
    let entries: Vec<Entry> = current.iter().map(|(e, _)| e.clone()).collect();
    baseline::render(&entries)
}

/// Prints the findings the baseline does not list, and the listed ones
/// that are gone. Returns whether there were any.
pub fn check_baseline(
    path: &Path,
    listed: &[Entry],
    current: &Described,
    out: &mut dyn Write,
) -> io::Result<bool> {
    let diff = baseline::compare(listed, current);
    for text in &diff.new {
        out.write_all(text.as_bytes())?;
    }
    for e in &diff.stale {
        writeln!(
            out,
            "{}: no longer allocates, so delete it from the baseline or run --prune: {e}",
            path.display()
        )?;
    }
    Ok(!diff.new.is_empty() || !diff.stale.is_empty())
}

pub struct Pruned {
    /// The baseline's new text and the number of lines taken out, when
    /// any were.
    pub rewrite: Option<(String, usize)>,
    /// There are findings the baseline does not list.
    pub failed: bool,
}

/// Prints the findings the baseline does not list, and takes out the
/// listed ones that are gone.
pub fn prune_baseline(
    listed: &[Entry],
    current: &Described,
    out: &mut dyn Write,
) -> io::Result<Pruned> {
    let diff = baseline::compare(listed, current);
    for text in &diff.new {
        out.write_all(text.as_bytes())?;
    }
    let rewrite = (!diff.stale.is_empty()).then(|| {
        let kept = baseline::without(listed, &diff.stale);
        (baseline::render(&kept), diff.stale.len())
    });
    Ok(Pruned {
        rewrite,
        failed: !diff.new.is_empty(),
    })
}

/// Prints the exemptions that let nothing through, which fail the check,
/// on the line of their comment; and with `report`, what the others let
/// through and the allowlist lines used.
pub fn print_exemptions(
    outcome: &Outcome,
    comments: &FxHashMap<Line, u32>,
    locality: &Locality,
    report: bool,
    out: &mut dyn Write,
) -> io::Result<bool> {
    let mut failed = false;
    for (line, covered) in &outcome.exemptions {
        let file = locality.show(&line.0);
        let comment = comments.get(line).copied().unwrap_or(line.1);
        if covered.is_empty() {
            writeln!(
                out,
                "{file}:{comment}: exemption lets nothing through; delete it"
            )?;
            failed = true;
        } else if report {
            writeln!(out, "{file}:{comment}: exemption lets through:")?;
            for r in covered {
                writeln!(out, "    {r}")?;
            }
        }
    }
    if report {
        for name in &outcome.allowed_used {
            writeln!(out, "allowlist used: {name}")?;
        }
    }
    Ok(failed)
}

/// Source files, each read and split into lines once.
#[derive(Default)]
struct Sources {
    files: FxHashMap<String, Vec<String>>,
}

impl Sources {
    /// The text of a line, or nothing for a line that is not in the file.
    fn line(&mut self, file: &str, line: u32) -> &str {
        let lines = self.files.entry(file.to_string()).or_insert_with(|| {
            std::fs::read_to_string(file)
                .map(|t| t.lines().map(String::from).collect())
                .unwrap_or_default()
        });
        let index = usize::try_from(line).ok().and_then(|l| l.checked_sub(1));
        index.and_then(|i| lines.get(i)).map_or("", String::as_str)
    }
}
