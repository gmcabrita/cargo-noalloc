//! `cargo noalloc` reports every line that can allocate on the heap in the
//! code reachable from functions marked `// noalloc:root`.

pub mod allowlist;
pub mod analysis;
pub mod baseline;
pub mod build;
pub mod directives;
pub mod ir;
pub mod names;
pub mod objects;
pub mod program;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::{Input, Reason};
use crate::build::{Options, Workspace};
use crate::program::Program;

const USAGE: &str = "\
Usage: cargo noalloc [options] [-- <cargo build args>]

Reports each line that can allocate on the heap in the code reachable from
functions marked `// noalloc:root`. Exits 1 when it finds one, and 2 when it
cannot run.

Options:
  --manifest-path <path>  The Cargo.toml of the workspace to check
  --profile <name>        The cargo profile to build with [default: release]
  --target <triple>       The target to build for [default: the host]
  -p, --package <spec>    A package to build (repeatable)
  --features <list>       Features to enable
  --all-features          Enable every feature
  --no-default-features   Disable the default features
  --allow <file>          A file of functions outside the workspace to take as
                          allocating nothing, each as `kind: function` (repeatable)
  --report                Print the call path behind each finding, what each
                          exemption lets through, and the allowlist lines used
  --baseline <file>       Fail only on allocations the file does not list, and
                          on listed ones that are gone
  --start                 Write the baseline from what is found now
  --prune                 Delete the baseline lines that no longer allocate
  -h, --help              Print this help
";

const BUILTIN_ALLOWLIST: &str = include_str!("../allow.txt");

struct Args {
    build: Options,
    allow: Vec<PathBuf>,
    report: bool,
    baseline: Option<PathBuf>,
    start: bool,
    prune: bool,
}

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
    let args = match parse_args(args) {
        Ok(Some(a)) => a,
        Ok(None) => {
            let _ = write!(out, "{USAGE}");
            return 0;
        }
        Err(e) => {
            let _ = writeln!(err, "cargo-noalloc: {e}\n\n{USAGE}");
            return 2;
        }
    };
    match check(&args, out, err) {
        Ok(found) => i32::from(found),
        Err(e) => {
            let _ = writeln!(err, "cargo-noalloc: {e}");
            2
        }
    }
}

fn parse_args(args: Vec<OsString>) -> Result<Option<Args>, String> {
    let mut a = Args {
        build: Options {
            manifest_path: None,
            profile: "release".into(),
            target: None,
            cargo_args: Vec::new(),
        },
        allow: Vec::new(),
        report: false,
        baseline: None,
        start: false,
        prune: false,
    };
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let s = arg.to_string_lossy().to_string();
        let (flag, inline) = match s.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (s.clone(), None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match &inline {
                Some(v) => Ok(v.clone()),
                None => it
                    .next()
                    .map(|v| v.to_string_lossy().to_string())
                    .ok_or(format!("{name} needs a value")),
            }
        };
        match flag.as_str() {
            "-h" | "--help" => return Ok(None),
            "--manifest-path" => a.build.manifest_path = Some(value(&flag)?.into()),
            "--profile" => a.build.profile = value(&flag)?,
            "--release" => a.build.profile = "release".into(),
            "--target" => a.build.target = Some(value(&flag)?),
            "--allow" => a.allow.push(value(&flag)?.into()),
            "--report" => a.report = true,
            "--baseline" => a.baseline = Some(value(&flag)?.into()),
            "--start" => a.start = true,
            "--prune" => a.prune = true,
            "-p" | "--package" | "--features" | "-F" => {
                let v = value(&flag)?;
                a.build.cargo_args.extend([flag.into(), v.into()]);
            }
            "--all-features"
            | "--no-default-features"
            | "--workspace"
            | "--locked"
            | "--offline"
            | "--frozen" => a.build.cargo_args.push(flag.into()),
            "--" => a.build.cargo_args.extend(it.by_ref()),
            _ => return Err(format!("unknown option {s}")),
        }
    }
    if (a.start || a.prune) && a.baseline.is_none() {
        return Err("--start and --prune need --baseline".into());
    }
    if a.start && a.prune {
        return Err("use one of --start and --prune".into());
    }
    Ok(Some(a))
}

/// Builds, checks, and prints the findings. Returns whether there were any.
fn check(args: &Args, out: &mut dyn Write, err: &mut dyn Write) -> Result<bool, String> {
    let ws = build::workspace(&args.build)?;
    let mut allow = allowlist::Allowlist::default();
    allow
        .add(BUILTIN_ALLOWLIST)
        .map_err(|(line, e)| format!("allow.txt:{line}: {e}"))?;
    allow.load(&args.allow)?;
    let built = build::build(&args.build, &ws)?;
    if built.ir_files.is_empty() {
        return Err("the build wrote no LLVM IR; is a wrapper around cargo or rustc replaying cached builds?".into());
    }
    let modules = parse_ir(&built.ir_files)?;
    let mut compiled = objects::ObjectCode::default();
    for rlib in build::std_rlibs(args.build.target.as_deref())? {
        compiled.add_archive(&rlib)?;
    }
    let mut program = program::link(modules, compiled);

    let locality = Locality::new(&ws);
    let local_file = |f: &str| locality.is_local(f);
    let mut files = local_files(&program, &local_file);
    files.extend(workspace_sources(&ws).into_iter().filter(|f| local_file(f)));
    files.sort();
    files.dedup();
    let mut roots = Vec::new();
    let mut exempt = HashSet::new();
    let mut problems = Vec::new();
    for file in &files {
        let source = std::fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
        let d = directives::parse(&source);
        for (line, msg) in d.errors {
            problems.push(format!("{}:{line}: {msg}", locality.show(file)));
        }
        for e in d.exemptions {
            exempt.insert((file.clone(), e.line));
        }
        for root in d.roots {
            let mut found = program.functions_at(file, root.line);
            if found.is_empty() {
                found.extend(program.add_inlined_copies(file, root.line));
            }
            // rustc leaves out the code of a small function that calls
            // nothing, to inline it where it is used, so a plain function
            // without code allocates nothing.
            if found.is_empty() && root.generic {
                problems.push(format!(
                    "{}:{}: no instance of this generic root is compiled; call it with concrete types in the workspace",
                    locality.show(file),
                    root.line
                ));
            }
            roots.extend(found);
        }
    }
    if !problems.is_empty() {
        return Err(problems.join("\n"));
    }
    if roots.is_empty() {
        let _ = writeln!(err, "cargo-noalloc: no `// noalloc:root` functions found");
    }

    let allowed = |name: &str| allow.allows(name);
    let outcome = analysis::check(&Input {
        program: &program,
        roots: &roots,
        local_file: &local_file,
        exempt: &exempt,
        allowed: &allowed,
    });

    let mut sources = Sources::default();
    let mut current = Vec::new();
    for f in &outcome.findings {
        let reasons: Vec<String> = f.reasons.iter().map(|r| r.to_string()).collect();
        let file = locality.show(&f.file);
        let entry = baseline::Entry {
            file: file.clone(),
            function: f.function.clone(),
            reasons: reasons.join("; "),
            source: baseline::normalize_source(&sources.line(&f.file, f.line)),
        };
        let mut text = format!("{file}:{}: {}: {}\n", f.line, f.function, entry.reasons);
        if args.report {
            for r in &f.reasons {
                if let Reason::Calls { path, .. } = r {
                    text.push_str(&format!("    because {}\n", path.join(" > ")));
                }
            }
        }
        current.push((entry, text));
    }

    let mut failed = false;
    match &args.baseline {
        Some(path) if args.start => {
            if path.exists() {
                return Err(format!(
                    "{} exists; delete it to start over",
                    path.display()
                ));
            }
            let entries: Vec<_> = current.into_iter().map(|(e, _)| e).collect();
            write_file(path, &baseline::render(&entries))?;
            let _ = writeln!(
                err,
                "cargo-noalloc: wrote {} allocations to {}",
                entries.len(),
                path.display()
            );
        }
        Some(path) => {
            let text =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let listed = baseline::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            let diff = baseline::compare(
                &listed,
                current
                    .iter()
                    .map(|(e, t)| (e.clone(), t.clone()))
                    .collect(),
            );
            for text in &diff.new {
                let _ = write!(out, "{text}");
            }
            failed |= !diff.new.is_empty();
            if args.prune && !diff.stale.is_empty() {
                let mut kept = listed.clone();
                for e in &diff.stale {
                    if let Some(i) = kept.iter().position(|k| k == e) {
                        kept.remove(i);
                    }
                }
                write_file(path, &baseline::render(&kept))?;
                let _ = writeln!(
                    err,
                    "cargo-noalloc: pruned {} lines from {}",
                    diff.stale.len(),
                    path.display()
                );
            } else {
                for e in &diff.stale {
                    let _ = writeln!(
                        out,
                        "{}: no longer allocates, so delete it from the baseline or run --prune: {e}",
                        path.display()
                    );
                }
                failed |= !diff.stale.is_empty();
            }
        }
        None => {
            for (_, text) in &current {
                let _ = write!(out, "{text}");
            }
            failed |= !current.is_empty();
        }
    }

    for ((file, line), covered) in &outcome.exemptions {
        if covered.is_empty() {
            let _ = writeln!(
                out,
                "{}:{line}: exemption lets nothing through; delete it",
                locality.show(file)
            );
            failed = true;
        } else if args.report {
            let _ = writeln!(
                out,
                "{}:{line}: exemption lets through:",
                locality.show(file)
            );
            for r in covered {
                let _ = writeln!(out, "    {r}");
            }
        }
    }
    if args.report {
        for name in &outcome.allowed_used {
            let _ = writeln!(out, "allowlist used: {name}");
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
    fn line(&mut self, file: &str, line: u32) -> String {
        let lines = self.files.entry(file.to_string()).or_insert_with(|| {
            std::fs::read_to_string(file)
                .map(|t| t.lines().map(String::from).collect())
                .unwrap_or_default()
        });
        lines.get(line as usize - 1).cloned().unwrap_or_default()
    }
}

fn parse_ir(files: &[PathBuf]) -> Result<Vec<ir::Module>, String> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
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

/// The workspace source files the compiled code came from.
fn local_files(program: &Program, local_file: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut seen: HashSet<Arc<str>> = HashSet::new();
    for node in &program.nodes {
        if let Some(sp) = &node.subprogram {
            seen.insert(sp.file.clone());
        }
        for site in &node.sites {
            for f in site.frames.iter() {
                if !seen.contains(&f.file) {
                    seen.insert(f.file.clone());
                }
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
        for e in entries.filter_map(|e| e.ok()) {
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

    /// A file's path relative to the workspace root, when it is under it.
    fn show(&self, file: &str) -> String {
        let path = build::canonical(Path::new(file));
        path.strip_prefix(&self.root)
            .map_or_else(|_| file.to_string(), |p| p.display().to_string())
    }
}
