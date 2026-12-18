//! `cargo noalloc` reports every line that can allocate on the heap in the
//! code reachable from functions marked `// noalloc:root`.

mod allowlist;
mod analysis;
mod baseline;
mod build;
mod cfg;
mod cli;
mod directives;
mod hash;
mod ir;
mod names;
mod objects;
mod paths;
mod program;
mod report;
mod wrapper;

use std::ffi::OsString;
use std::fmt::Display;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::analysis::{Input, Line};
use crate::build::Workspace;
use crate::cli::{Args, Baseline, Command};
use crate::hash::{FxHashMap, FxHashSet};
use crate::paths::Locality;
use crate::program::{NodeId, Program};

const BUILTIN_ALLOWLIST: &str = include_str!("../allow.txt");

/// Exit codes.
const PASSED: i32 = 0;
const FOUND: i32 = 1;
const FAILED_TO_RUN: i32 = 2;

pub fn main() -> i32 {
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if std::env::var_os(wrapper::WRAPPER_ENV).is_some() {
        return wrapper::wrap(args);
    }
    if args.first().is_some_and(|a| a == "noalloc") {
        args.remove(0);
    }
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    run(args, &mut stdout.lock(), &mut stderr.lock())
}

fn run(args: Vec<OsString>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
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
            tell(err, report::write_failed(e));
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

/// Builds, checks, and prints the findings. Returns whether the check
/// failed.
fn check(args: &Args, out: &mut dyn Write, err: &mut dyn Write) -> Result<bool, String> {
    // Inputs are checked before the build, which can take minutes.
    let listed = read_baseline(&args.baseline)?;
    let allow = load_allowlist(&args.allow)?;
    let ws = build::workspace(&args.build)?;
    let mut program = compile(&args.build, &ws, &allow)?;
    let locality = Locality::new(&ws);
    let local_files = local_files(&program, &locality);
    program.index_inlined(&local_files);
    let marked = read_directives(&mut program, &locality, &local_files)?;
    let allowed = |name: &str| allow.allows(name);
    let outcome = analysis::check(&Input {
        program: &program,
        roots: &marked.roots,
        local_files: &local_files,
        exempt: &marked.exempt,
        allowed: &allowed,
    });
    let current = report::describe(&outcome.findings, &locality, args.report);
    let failed = match &args.baseline {
        Baseline::None => report::print_findings(&current, out).map_err(report::write_failed)?,
        Baseline::Start(path) => {
            create_file(path, &report::start_baseline(&current))?;
            tell(
                err,
                format_args!("wrote {} allocations to {}", current.len(), path.display()),
            );
            false
        }
        Baseline::Prune(path) => {
            if read_baseline(&args.baseline)? != listed {
                return Err(format!(
                    "{} changed during the check; run it again",
                    path.display()
                ));
            }
            let pruned =
                report::prune_baseline(&listed, &current, out).map_err(report::write_failed)?;
            if let Some((text, count)) = pruned.rewrite {
                replace_file(path, &text)?;
                tell(
                    err,
                    format_args!("pruned {count} lines from {}", path.display()),
                );
            }
            pruned.failed
        }
        Baseline::Check(path) => {
            report::check_baseline(path, &listed, &current, out).map_err(report::write_failed)?
        }
    };
    let stale = report::print_exemptions(&outcome, &marked.comments, &locality, args.report, out)
        .map_err(report::write_failed)?;
    #[expect(
        clippy::mem_forget,
        reason = "freeing the program takes longer than the analysis, and `main`, the only way here, ends the process next"
    )]
    std::mem::forget(program);
    Ok(failed || stale)
}

/// The baseline's entries, none unless checking or pruning, read before
/// the build so that a bad baseline stops the check early.
fn read_baseline(mode: &Baseline) -> Result<Vec<baseline::Entry>, String> {
    match mode {
        Baseline::None => Ok(Vec::new()),
        Baseline::Start(path) if path.exists() => Err(format!(
            "{} exists; delete it to start over",
            path.display()
        )),
        Baseline::Start(_) => Ok(Vec::new()),
        Baseline::Check(path) | Baseline::Prune(path) => {
            let text =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            baseline::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
        }
    }
}

fn load_allowlist(files: &[PathBuf]) -> Result<allowlist::Allowlist, String> {
    let mut allow = allowlist::Allowlist::default();
    allow
        .add(BUILTIN_ALLOWLIST)
        .map_err(|(line, e)| format!("allow.txt:{line}: {e}"))?;
    for file in files {
        let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
        allow
            .add(&text)
            .map_err(|(line, e)| format!("{}:{line}: {e}", file.display()))?;
    }
    Ok(allow)
}

/// Builds the workspace and links its IR with the standard library's
/// object code into one program.
fn compile(
    options: &build::Options,
    ws: &Workspace,
    allow: &allowlist::Allowlist,
) -> Result<Program, String> {
    std::thread::scope(|s| {
        // Reading std takes as long as the build of a warm cache, so it
        // starts on the target asked for, which is almost always the one
        // built, while cargo runs.
        let asked = options.target.as_deref();
        let early_std = s.spawn(move || read_std(asked, None));
        let built = build::build(options, ws)?;
        if built.ir_files.is_empty() {
            return Err("the build wrote no LLVM IR".into());
        }
        let modules = parse_ir(&built.ir_files)?;
        let early_std = early_std
            .join()
            .map_err(|_| "a thread reading the standard library panicked".to_string())?;
        let (early_std, early_dir) = early_std?;
        // The build may have run another rustc, as a `build.rustc` setting
        // can make it, whose standard library is its own: a rustc's sits
        // under its sysroot, the directory above its `bin`.
        let same_std = built.rustc.as_deref().is_none_or(|r| {
            paths::canonical(r)
                .parent()
                .and_then(Path::parent)
                .is_some_and(|sysroot| paths::canonical(&early_dir).starts_with(sysroot))
        });
        let compiled = if built.target.as_deref() == asked && same_std {
            early_std
        } else {
            read_std(built.target.as_deref(), built.rustc.as_deref())?.0
        };
        let mut program = program::link(modules, compiled);
        program.classify(&|name| allow.allows(name));
        // The standard library always calls rustc's allocator shims. Finding
        // none means this toolchain names them in a way the check does not
        // know, and every allocation would go unreported.
        if !program.nodes.iter().any(|n| n.class.rust_allocator) {
            return Err("found no call to the allocator in the build; this Rust toolchain may be too new or too old for cargo-noalloc".into());
        }
        Ok(program)
    })
}

/// The object code of the standard library, with the directory it is in.
fn read_std(
    target: Option<&str>,
    rustc: Option<&Path>,
) -> Result<(objects::ObjectCode, PathBuf), String> {
    use std::io::Read;
    let mut compiled = objects::ObjectCode::default();
    let mut data = Vec::new();
    let (dir, rlibs) = build::std_rlibs(target, rustc)?;
    for rlib in rlibs {
        data.clear();
        File::open(&rlib)
            .and_then(|mut f| f.read_to_end(&mut data))
            .map_err(|e| format!("{}: {e}", rlib.display()))?;
        compiled
            .add_archive(&data)
            .map_err(|e| format!("{}: {e}", rlib.display()))?;
    }
    Ok((compiled, dir))
}

/// Parses the IR files on every core. Each thread takes the largest file
/// left, so one large crate does not leave the others idle at the end.
/// The modules come back in the order of `files`, which linking depends
/// on.
fn parse_ir(files: &[PathBuf]) -> Result<Vec<ir::Module>, String> {
    let mut order: Vec<(u64, usize)> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (std::fs::metadata(f).map_or(0, |m| m.len()), i))
        .collect();
    order.sort_unstable_by(|a, b| b.cmp(a));
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism()
        .map_or(4, NonZero::get)
        .min(files.len());
    let mut parsed: Vec<(usize, ir::Module)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    // One buffer for every file, largest first, so that the
                    // memory is faulted in once.
                    let mut text = String::new();
                    while let Some(&(_, i)) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                        done.push((i, parse_file(&files[i], &mut text)?));
                    }
                    Ok::<_, String>(done)
                })
            })
            .collect();
        let mut parsed = Vec::with_capacity(files.len());
        for w in workers {
            parsed.extend(
                w.join()
                    .map_err(|_| "a thread reading IR panicked".to_string())??,
            );
        }
        Ok::<_, String>(parsed)
    })?;
    parsed.sort_unstable_by_key(|(i, _)| *i);
    debug_assert!(
        parsed.iter().enumerate().all(|(k, (i, _))| k == *i),
        "every file parsed once, in order"
    );
    Ok(parsed.into_iter().map(|(_, m)| m).collect())
}

fn parse_file(file: &Path, text: &mut String) -> Result<ir::Module, String> {
    use std::io::Read;
    text.clear();
    File::open(file)
        .and_then(|mut f| f.read_to_string(text))
        .map_err(|e| format!("{}: {e}", file.display()))?;
    // An empty or truncated file would parse as a module without code.
    if !text.starts_with("; ModuleID") {
        return Err(format!("{}: not LLVM IR", file.display()));
    }
    ir::parse(text).map_err(|e| format!("{}: {e}", file.display()))
}

/// The source files of the compiled code that belong to the workspace,
/// each looked up once.
fn local_files(program: &Program, locality: &Locality) -> FxHashSet<Arc<str>> {
    let mut seen: FxHashSet<&Arc<str>> = FxHashSet::default();
    for node in &program.nodes {
        if let Some(sp) = &node.subprogram {
            seen.insert(&sp.file);
        }
    }
    // A module shares one string per file among its frames, so most
    // frames repeat a string already seen, which takes no hashing to tell.
    let mut module_files: FxHashSet<*const u8> = FxHashSet::default();
    for frames in &program.frames {
        module_files.clear();
        for f in frames {
            if module_files.insert(f.file.as_ptr()) {
                seen.insert(&f.file);
            }
        }
    }
    seen.into_iter()
        .filter(|f| locality.is_local(f))
        .cloned()
        .collect()
}

/// The roots and exempt lines the workspace's `// noalloc:` comments mark.
struct Marked {
    roots: Vec<NodeId>,
    exempt: FxHashSet<Line>,
    /// The comment line of each exemption.
    comments: FxHashMap<Line, u32>,
}

fn read_directives(
    program: &mut Program,
    locality: &Locality,
    local_files: &FxHashSet<Arc<str>>,
) -> Result<Marked, String> {
    let mut marked = Marked {
        roots: Vec::new(),
        exempt: FxHashSet::default(),
        comments: FxHashMap::default(),
    };
    let mut problems = Vec::new();
    for file in source_files(local_files, locality)? {
        let source = std::fs::read_to_string(&*file).map_err(|e| format!("{file}: {e}"))?;
        let d = directives::parse(&source);
        let shown = locality.show(&file);
        for (line, msg) in d.errors {
            problems.push(format!("{shown}:{line}: {msg}"));
        }
        for e in d.exemptions {
            let line = (file.clone(), e.line);
            marked.exempt.insert(line.clone());
            marked.comments.insert(line, e.comment);
        }
        for root in d.roots {
            match program.root_at(&file, &root) {
                Some(found) => marked.roots.extend(found),
                None => problems.push(format!(
                    "{shown}:{}: this root has no compiled code; call it from the workspace, or make it a pub fn with #[inline(never)]",
                    root.line
                )),
            }
        }
    }
    if marked.roots.is_empty() && problems.is_empty() {
        problems.push("no `// noalloc:root` functions found".into());
    }
    if problems.is_empty() {
        Ok(marked)
    } else {
        Err(problems.join("\n"))
    }
}

/// The workspace's source files, each named as the compiled code names it
/// when it has code, so that directives match the code's lines.
fn source_files(
    local_files: &FxHashSet<Arc<str>>,
    locality: &Locality,
) -> Result<Vec<Arc<str>>, String> {
    let compiled: FxHashSet<PathBuf> = local_files
        .iter()
        .map(|f| paths::canonical(Path::new(&**f)))
        .collect();
    let mut files: Vec<Arc<str>> = local_files.iter().cloned().collect();
    files.extend(
        locality
            .sources()?
            .into_iter()
            .filter(|f| !compiled.contains(&paths::canonical(f)))
            .map(|f| Arc::<str>::from(f.to_string_lossy()))
            .filter(|f| locality.is_local(f)),
    );
    files.sort();
    Ok(files)
}

/// Writes a new file, failing if one appeared since the check began.
fn create_file(path: &Path, text: &str) -> Result<(), String> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Replaces a file's text by writing a new file beside it and renaming it
/// over, which replaces a link rather than writing through it.
fn replace_file(path: &Path, text: &str) -> Result<(), String> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".noalloc-new");
    let temporary = PathBuf::from(temporary);
    if let Err(e) = std::fs::remove_file(&temporary)
        && e.kind() != ErrorKind::NotFound
    {
        return Err(format!("{}: {e}", temporary.display()));
    }
    create_file(&temporary, text)?;
    std::fs::rename(&temporary, path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Broken;

    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn parsed_modules_keep_the_order_of_their_files() {
        let dir = std::env::temp_dir().join(format!("cargo-noalloc-order-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Larger files are parsed first; linking needs the files' order.
        let files: Vec<PathBuf> = [("small", 1), ("large", 200), ("medium", 20)]
            .iter()
            .map(|&(name, padding)| {
                let path = dir.join(format!("{name}.ll"));
                let globals: String = (0..padding)
                    .map(|i| format!("@{name}{i} = global i8 0\n"))
                    .collect();
                std::fs::write(&path, format!("; ModuleID = '{name}'\n{globals}")).unwrap();
                path
            })
            .collect();
        let modules = parse_ir(&files).unwrap();
        let first: Vec<&str> = modules
            .iter()
            .map(|m| &*m.names[m.globals[0].name as usize])
            .collect();
        assert_eq!(first, vec!["small0", "large0", "medium0"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_is_not_ir_cannot_run() {
        let dir = std::env::temp_dir().join(format!("cargo-noalloc-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("empty.ll");
        std::fs::write(&file, "").unwrap();
        assert!(parse_ir(&[file]).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_new_baseline_never_writes_through_a_link_or_over_a_file() {
        let dir = std::env::temp_dir().join(format!("cargo-noalloc-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("noalloc.txt");
        create_file(&path, "first").unwrap();
        assert!(create_file(&path, "second").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let elsewhere = dir.join("elsewhere.txt");
            std::fs::write(&elsewhere, "kept").unwrap();
            let link = dir.join("link.txt");
            symlink(&elsewhere, &link).unwrap();
            replace_file(&link, "pruned").unwrap();
            assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "kept");
            assert_eq!(std::fs::read_to_string(&link).unwrap(), "pruned");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn output_that_cannot_be_written_fails_the_run() {
        let mut err = Vec::new();
        let code = run(vec!["--version".into()], &mut Broken, &mut err);
        assert_eq!(code, FAILED_TO_RUN);
        assert!(String::from_utf8_lossy(&err).contains("writing the output"));
    }
}
