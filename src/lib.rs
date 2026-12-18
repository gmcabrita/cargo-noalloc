//! `cargo noalloc` reports every line that can allocate on the heap in the
//! code reachable from functions marked `// noalloc:root`.

pub mod allowlist;
pub mod analysis;
pub mod baseline;
pub mod build;
pub mod cli;
pub mod directives;
pub mod ir;
pub mod names;
pub mod objects;
pub mod program;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Display;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::{Finding, Input, Outcome, Reason};
use crate::build::Workspace;
use crate::cli::{Args, Baseline, Command};
use crate::program::{NodeId, Program};

const BUILTIN_ALLOWLIST: &str = include_str!("../allow.txt");

/// Exit codes.
const PASSED: i32 = 0;
const FOUND: i32 = 1;
const FAILED_TO_RUN: i32 = 2;

pub fn main() -> i32 {
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if std::env::var_os(build::WRAPPER_ENV).is_some() {
        return build::wrap(args);
    }
    if args.first().is_some_and(|a| a == "noalloc") {
        args.remove(0);
    }
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    run(args, &mut stdout.lock(), &mut stderr.lock())
}

pub fn run(args: Vec<OsString>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let args = match cli::parse(args) {
        Ok(Command::Check(a)) => a,
        Ok(Command::Help) => return print_or_fail(out, err, cli::USAGE),
        Ok(Command::Version) => {
            let version = concat!("cargo-noalloc ", env!("CARGO_PKG_VERSION"), "\n");
            return print_or_fail(out, err, version);
        }
        Err(e) => {
            tell(err, format_args!("{e}\n\n{}", cli::USAGE));
            return FAILED_TO_RUN;
        }
    };
    match check(&args, out, err) {
        Ok(true) => FOUND,
        Ok(false) => PASSED,
        Err(e) => {
            tell(err, e);
            FAILED_TO_RUN
        }
    }
}

fn print_or_fail(out: &mut dyn Write, err: &mut dyn Write, text: &str) -> i32 {
    match out.write_all(text.as_bytes()) {
        Ok(()) => PASSED,
        Err(e) => {
            tell(err, write_failed(e));
            FAILED_TO_RUN
        }
    }
}

/// Prints a message for the person running the check. When stderr cannot
/// be written there is no one left to tell, and the exit code still says
/// what happened.
fn tell(err: &mut dyn Write, message: impl Display) {
    writeln!(err, "cargo-noalloc: {message}").unwrap_or_default();
}

fn write_failed(e: std::io::Error) -> String {
    format!("writing the output: {e}")
}

/// Builds, checks, and prints the findings. Returns whether the check
/// failed.
fn check(args: &Args, out: &mut dyn Write, err: &mut dyn Write) -> Result<bool, String> {
    let ws = build::workspace(&args.build)?;
    let allow = load_allowlist(&args.allow)?;
    let mut program = compile(&args.build, &ws)?;
    let locality = Locality::new(&ws);
    let marked = read_directives(&mut program, &ws, &locality)?;
    if marked.roots.is_empty() {
        tell(err, "no `// noalloc:root` functions found");
    }
    let local_file = |f: &str| locality.is_local(f);
    let allowed = |name: &str| allow.allows(name);
    let outcome = analysis::check(&Input {
        program: &program,
        roots: &marked.roots,
        local_file: &local_file,
        exempt: &marked.exempt,
        allowed: &allowed,
    });
    let current = describe(&outcome.findings, &locality, args.report);
    let mut failed = match &args.baseline {
        Baseline::None => print_findings(&current, out).map_err(write_failed)?,
        Baseline::Start(path) => start_baseline(path, &current, err)?,
        Baseline::Check(path) => check_baseline(path, &current, false, out, err)?,
        Baseline::Prune(path) => check_baseline(path, &current, true, out, err)?,
    };
    failed |= print_exemptions(&outcome, &locality, args.report, out).map_err(write_failed)?;
    Ok(failed)
}

fn load_allowlist(files: &[PathBuf]) -> Result<allowlist::Allowlist, String> {
    let mut allow = allowlist::Allowlist::default();
    allow
        .add(BUILTIN_ALLOWLIST)
        .map_err(|(line, e)| format!("allow.txt:{line}: {e}"))?;
    allow.load(files)?;
    Ok(allow)
}

/// Builds the workspace and links its IR with the standard library's
/// object code into one program.
fn compile(options: &build::Options, ws: &Workspace) -> Result<Program, String> {
    let built = build::build(options, ws)?;
    if built.ir_files.is_empty() {
        return Err("the build wrote no LLVM IR; is a wrapper around cargo or rustc replaying cached builds?".into());
    }
    let modules = parse_ir(&built.ir_files)?;
    let mut compiled = objects::ObjectCode::default();
    for rlib in build::std_rlibs(options.target.as_deref())? {
        compiled.add_archive(&rlib)?;
    }
    let program = program::link(modules, compiled);
    // The standard library always calls the allocator. Finding no call
    // means this toolchain names it in a way the check does not know, and
    // every allocation would go unreported.
    if !program.nodes.iter().any(|n| names::is_allocator(&n.name)) {
        return Err("found no call to the allocator in the build; this Rust toolchain may be too new or too old for cargo-noalloc".into());
    }
    Ok(program)
}

/// The roots and exempt lines the workspace's `// noalloc:` comments mark.
struct Marked {
    roots: Vec<NodeId>,
    exempt: HashSet<(String, u32)>,
}

fn read_directives(
    program: &mut Program,
    ws: &Workspace,
    locality: &Locality,
) -> Result<Marked, String> {
    let mut marked = Marked {
        roots: Vec::new(),
        exempt: HashSet::new(),
    };
    let mut problems = Vec::new();
    for file in source_files(program, ws, locality) {
        let source = std::fs::read_to_string(&file).map_err(|e| format!("{file}: {e}"))?;
        let d = directives::parse(&source);
        for (line, msg) in d.errors {
            problems.push(format!("{}:{line}: {msg}", locality.show(&file)));
        }
        for e in d.exemptions {
            marked.exempt.insert((file.clone(), e.line));
        }
        for root in d.roots {
            let mut found = program.functions_at(&file, root.line);
            if found.is_empty() {
                found.extend(program.add_inlined_copies(&file, root.line));
            }
            // rustc leaves out the code of a small function that calls
            // nothing, to inline it where it is used, so a plain function
            // without code allocates nothing.
            if found.is_empty() && root.generic {
                problems.push(format!(
                    "{}:{}: no instance of this generic root is compiled; call it with concrete types in the workspace",
                    locality.show(&file),
                    root.line
                ));
            }
            marked.roots.extend(found);
        }
    }
    if problems.is_empty() {
        Ok(marked)
    } else {
        Err(problems.join("\n"))
    }
}

/// The workspace's source files, each named as the compiled code names it
/// when it has code, so that directives match the code's lines.
fn source_files(program: &Program, ws: &Workspace, locality: &Locality) -> Vec<String> {
    let mut files = compiled_files(program, &|f| locality.is_local(f));
    let compiled: HashSet<PathBuf> = files.iter().map(|f| build::canonical(f.as_ref())).collect();
    files.extend(
        workspace_sources(ws)
            .into_iter()
            .filter(|f| locality.is_local(f) && !compiled.contains(&build::canonical(f.as_ref()))),
    );
    files.sort();
    files.dedup();
    files
}

/// Each finding as a baseline entry, and as the text to print for it.
fn describe(
    findings: &[Finding],
    locality: &Locality,
    report: bool,
) -> Vec<(baseline::Entry, String)> {
    let mut sources = Sources::default();
    findings
        .iter()
        .map(|f| {
            let reasons: Vec<String> = f.reasons.iter().map(ToString::to_string).collect();
            let file = locality.show(&f.file);
            let entry = baseline::Entry {
                file: file.clone(),
                function: f.function.clone(),
                reasons: reasons.join("; "),
                source: baseline::normalize_source(&sources.line(&f.file, f.line)),
            };
            let mut text = format!("{file}:{}: {}: {}\n", f.line, f.function, entry.reasons);
            if report {
                for r in &f.reasons {
                    if let Reason::Calls { path, .. } = r {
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

fn print_findings(
    current: &[(baseline::Entry, String)],
    out: &mut dyn Write,
) -> std::io::Result<bool> {
    for (_, text) in current {
        out.write_all(text.as_bytes())?;
    }
    Ok(!current.is_empty())
}

fn start_baseline(
    path: &Path,
    current: &[(baseline::Entry, String)],
    err: &mut dyn Write,
) -> Result<bool, String> {
    if path.exists() {
        return Err(format!(
            "{} exists; delete it to start over",
            path.display()
        ));
    }
    let entries: Vec<baseline::Entry> = current.iter().map(|(e, _)| e.clone()).collect();
    write_file(path, &baseline::render(&entries))?;
    tell(
        err,
        format_args!("wrote {} allocations to {}", entries.len(), path.display()),
    );
    Ok(false)
}

fn check_baseline(
    path: &Path,
    current: &[(baseline::Entry, String)],
    prune: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<bool, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let listed = baseline::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let diff = baseline::compare(&listed, current.to_vec());
    for text in &diff.new {
        out.write_all(text.as_bytes()).map_err(write_failed)?;
    }
    if prune {
        if !diff.stale.is_empty() {
            write_file(
                path,
                &baseline::render(&baseline::without(&listed, &diff.stale)),
            )?;
            tell(
                err,
                format_args!("pruned {} lines from {}", diff.stale.len(), path.display()),
            );
        }
        return Ok(!diff.new.is_empty());
    }
    for e in &diff.stale {
        writeln!(
            out,
            "{}: no longer allocates, so delete it from the baseline or run --prune: {e}",
            path.display()
        )
        .map_err(write_failed)?;
    }
    Ok(!diff.new.is_empty() || !diff.stale.is_empty())
}

/// Prints the exemptions that let nothing through, which fail the check,
/// and with `report`, what the others let through and the allowlist
/// lines used.
fn print_exemptions(
    outcome: &Outcome,
    locality: &Locality,
    report: bool,
    out: &mut dyn Write,
) -> std::io::Result<bool> {
    let mut failed = false;
    for ((file, line), covered) in &outcome.exemptions {
        let file = locality.show(file);
        if covered.is_empty() {
            writeln!(
                out,
                "{file}:{line}: exemption lets nothing through; delete it"
            )?;
            failed = true;
        } else if report {
            writeln!(out, "{file}:{line}: exemption lets through:")?;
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

fn write_file(path: &Path, text: &str) -> Result<(), String> {
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}

/// Source lines, read once per file.
#[derive(Default)]
struct Sources {
    files: HashMap<String, Vec<String>>,
}

impl Sources {
    /// The text of a line, or nothing for a line that is not in the file.
    fn line(&mut self, file: &str, line: u32) -> String {
        let lines = self.files.entry(file.to_string()).or_insert_with(|| {
            std::fs::read_to_string(file)
                .map(|t| t.lines().map(String::from).collect())
                .unwrap_or_default()
        });
        let index = usize::try_from(line).ok().and_then(|l| l.checked_sub(1));
        index
            .and_then(|i| lines.get(i))
            .cloned()
            .unwrap_or_default()
    }
}

fn parse_ir(files: &[PathBuf]) -> Result<Vec<ir::Module>, String> {
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    let chunk = files.len().div_ceil(threads).max(1);
    std::thread::scope(|s| {
        let handles: Vec<_> = files
            .chunks(chunk)
            .map(|chunk| {
                s.spawn(move || {
                    chunk
                        .iter()
                        .map(|f| {
                            let text = std::fs::read_to_string(f)
                                .map_err(|e| format!("{}: {e}", f.display()))?;
                            Ok(ir::parse(&text))
                        })
                        .collect::<Result<Vec<_>, String>>()
                })
            })
            .collect();
        let mut modules = Vec::new();
        for h in handles {
            modules.extend(
                h.join()
                    .map_err(|_| "a thread reading IR panicked".to_string())??,
            );
        }
        Ok(modules)
    })
}

/// The workspace source files the compiled code came from, as it names
/// them.
fn compiled_files(program: &Program, local_file: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut seen: HashSet<Arc<str>> = HashSet::new();
    for node in &program.nodes {
        if let Some(sp) = &node.subprogram {
            seen.insert(sp.file.clone());
        }
        for site in &node.sites {
            for f in site.frames.iter() {
                seen.insert(f.file.clone());
            }
        }
    }
    let mut files: Vec<String> = seen
        .into_iter()
        .filter(|f| local_file(f))
        .map(|f| f.to_string())
        .collect();
    files.sort();
    files
}

/// Every Rust source file under the workspace members' directories, apart
/// from target directories, so that a directive in a file with no compiled
/// code is still read.
fn workspace_sources(ws: &Workspace) -> Vec<String> {
    let target_dir = build::canonical(&ws.target_dir);
    let mut files = Vec::new();
    let mut dirs: Vec<PathBuf> = ws.members.clone();
    let mut seen = HashSet::new();
    while let Some(dir) = dirs.pop() {
        if !seen.insert(dir.clone()) || dir.starts_with(&target_dir) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.filter_map(Result::ok) {
            let path = e.path();
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "target" {
                continue;
            }
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(path);
            } else if name.ends_with(".rs") {
                files.push(path.to_string_lossy().into_owned());
            }
        }
    }
    files
}

/// Which source files belong to the workspace: those whose nearest
/// enclosing package is a workspace member, outside the target directory.
struct Locality {
    root: PathBuf,
    members: HashSet<PathBuf>,
    target_dir: PathBuf,
    cache: RefCell<HashMap<String, bool>>,
}

impl Locality {
    fn new(ws: &Workspace) -> Locality {
        Locality {
            root: ws.root.clone(),
            members: ws.members.iter().cloned().collect(),
            target_dir: build::canonical(&ws.target_dir),
            cache: RefCell::default(),
        }
    }

    fn is_local(&self, file: &str) -> bool {
        if let Some(&known) = self.cache.borrow().get(file) {
            return known;
        }
        let local = self.compute(Path::new(file));
        self.cache.borrow_mut().insert(file.to_string(), local);
        local
    }

    fn compute(&self, file: &Path) -> bool {
        if !file.is_absolute() || !file.exists() {
            return false;
        }
        let file = build::canonical(file);
        if file.starts_with(&self.target_dir) {
            return false;
        }
        let mut dir = file.parent();
        while let Some(d) = dir {
            if d.join("Cargo.toml").exists() {
                return self.members.contains(d);
            }
            dir = d.parent();
        }
        false
    }

    /// A file's path relative to the workspace root when it is under it,
    /// with `/` between components on every platform so that output and
    /// baselines read the same everywhere.
    fn show(&self, file: &str) -> String {
        let path = build::canonical(Path::new(file));
        match path.strip_prefix(&self.root) {
            Ok(relative) => relative
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
            Err(_) => file.to_string(),
        }
    }
}
