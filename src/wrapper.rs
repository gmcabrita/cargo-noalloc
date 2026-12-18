//! The `RUSTC_WRAPPER` cargo runs for the check's build: it adds
//! `--emit=llvm-ir` to each compile of code, and records what the compile
//! produced so that the check can tell IR it can trust.
//!
//! Before a compile it deletes the IR and record of the crate's last one,
//! which would otherwise mix with this one's. After rustc succeeds it
//! writes a record next to the IR: the target, and every IR file. A crate
//! whose record is missing, or names a file that is gone, was not compiled
//! through the wrapper, and the check stops.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Set in the environment of the wrapper so it knows to act as one.
pub const WRAPPER_ENV: &str = "CARGO_NOALLOC_WRAPPER";

/// Set when the build is for a target given with `--target`: a compile
/// without one is then for the host, of code that runs inside the build,
/// and needs no IR.
pub const TARGET_BUILD_ENV: &str = "CARGO_NOALLOC_TARGET_BUILD";

/// Added to a compile's stem for the file that records it.
const RECORD_SUFFIX: &str = ".noalloc";

/// What one compile produced.
#[derive(Debug, PartialEq, Eq)]
pub struct Record {
    /// The target rustc compiled for; None for the host.
    pub target: Option<String>,
    /// The program cargo ran as rustc.
    pub rustc: PathBuf,
    /// The IR files, by name in the stem's directory, with their lengths.
    pub ir: Vec<(String, u64)>,
}

impl Record {
    fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut text = format!(
            "target {}\nrustc {}\nfiles {}\n",
            self.target.as_deref().unwrap_or(""),
            self.rustc.display(),
            self.ir.len()
        );
        for (file, len) in &self.ir {
            // Writing to a String cannot fail.
            writeln!(text, "ir {len} {file}").unwrap_or_default();
        }
        text
    }

    /// Reads a record, which must list as many files as it says it has.
    fn parse(text: &str) -> Option<Record> {
        let mut lines = text.lines();
        let target = lines.next()?.strip_prefix("target ")?;
        let rustc = lines.next()?.strip_prefix("rustc ")?;
        let count: usize = lines.next()?.strip_prefix("files ")?.parse().ok()?;
        let ir = lines
            .map(|l| {
                let (len, name) = l.strip_prefix("ir ")?.split_once(' ')?;
                Some((name.to_string(), len.parse().ok()?))
            })
            .collect::<Option<Vec<_>>>()?;
        (ir.len() == count).then(|| Record {
            target: (!target.is_empty()).then(|| target.to_string()),
            rustc: PathBuf::from(rustc),
            ir,
        })
    }

    /// The record of the compile with this stem, if it finished through
    /// the wrapper.
    pub fn read(stem: &Path) -> Option<Record> {
        Record::parse(&std::fs::read_to_string(record_file(stem)).ok()?)
    }

    /// The paths of the IR files, if each is there whole: as long as when
    /// rustc wrote it.
    pub fn ir_files(&self, stem: &Path) -> Option<Vec<PathBuf>> {
        let dir = stem.parent().unwrap_or(Path::new(""));
        self.ir
            .iter()
            .map(|(name, len)| {
                let path = dir.join(name);
                let whole = std::fs::metadata(&path).is_ok_and(|m| m.len() == *len);
                whole.then_some(path)
            })
            .collect()
    }
}

fn record_file(stem: &Path) -> PathBuf {
    let mut path = stem.as_os_str().to_owned();
    path.push(RECORD_SUFFIX);
    PathBuf::from(path)
}

/// Runs rustc for cargo, adding `--emit=llvm-ir` to each compile of a
/// crate that ends up in the program, and recording what it produced.
pub fn wrap(args: Vec<OsString>) -> i32 {
    let Some((rustc, args)) = args.split_first() else {
        eprintln!("cargo-noalloc: wrapper run without rustc");
        return 2;
    };
    let mut cmd = Command::new(rustc);
    cmd.args(args);
    let compile = compile(args);
    if let Some(compile) = &compile {
        if let Err(e) = forget_last(&compile.stem) {
            eprintln!("cargo-noalloc: {e}");
            return 2;
        }
        if compile.wants_ir {
            cmd.arg("--emit=llvm-ir");
        }
    }
    let code = match cmd.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("cargo-noalloc: running {}: {e}", rustc.to_string_lossy());
            return 2;
        }
    };
    if code == 0
        && let Some(compile) = &compile
        && let Err(e) = record(compile, rustc)
    {
        eprintln!("cargo-noalloc: {e}");
        return 2;
    }
    code
}

/// Deletes the IR and record of the crate's last compile.
fn forget_last(stem: &Path) -> Result<(), String> {
    for old in ir_files_for(stem)?.into_iter().chain([record_file(stem)]) {
        if let Err(e) = std::fs::remove_file(&old)
            && e.kind() != ErrorKind::NotFound
        {
            return Err(format!("removing {}: {e}", old.display()));
        }
    }
    Ok(())
}

/// Records the target and IR files of a compile that succeeded. The file
/// is created anew, so it never writes through a file or link left in
/// its place.
fn record(compile: &Compile, rustc: &OsString) -> Result<(), String> {
    let mut ir = Vec::new();
    if compile.wants_ir {
        for path in ir_files_for(&compile.stem)? {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| format!("{}: not a UTF-8 name", path.display()))?;
            let len = std::fs::metadata(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .len();
            ir.push((name.to_string(), len));
        }
    }
    let record = Record {
        target: compile.target.clone(),
        rustc: PathBuf::from(rustc),
        ir,
    };
    let path = record_file(&compile.stem);
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .and_then(|mut f| f.write_all(record.render().as_bytes()))
        .map_err(|e| format!("writing {}: {e}", path.display()))
}

/// The IR files of one compile: `name-hash.ll`, or one per codegen unit.
/// A directory that cannot be read is an error, not an empty list.
fn ir_files_for(stem: &Path) -> Result<Vec<PathBuf>, String> {
    let (Some(dir), Some(prefix)) = (stem.parent(), stem.file_name().and_then(|n| n.to_str()))
    else {
        return Err(format!("{}: not a compile's stem", stem.display()));
    };
    let mut files = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(files),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    for e in entries {
        let path = e.map_err(|e| format!("{}: {e}", dir.display()))?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name
            .strip_prefix(prefix)
            .is_some_and(|rest| rest == ".ll" || rest.starts_with('.') && rest.ends_with(".ll"))
        {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

#[derive(Debug, PartialEq, Eq)]
struct Compile {
    /// Where rustc writes its outputs: `out-dir/crate-name` plus cargo's
    /// extra filename.
    stem: PathBuf,
    target: Option<String>,
    /// Compiles code that ends up in the program, and so needs IR.
    wants_ir: bool,
}

/// A compile that produces code, as opposed to a query such as `-vV`, a
/// proc macro, or a build script, which run inside the build.
fn compile(args: &[OsString]) -> Option<Compile> {
    compile_for(args, std::env::var_os(TARGET_BUILD_ENV).is_some())
}

/// [`compile`], for a build for a target given with `--target` or not.
fn compile_for(args: &[OsString], target_build: bool) -> Option<Compile> {
    let args: Vec<&str> = args.iter().map(|a| a.to_str().unwrap_or("")).collect();
    let value = |flag: &str| -> Option<&str> {
        args.iter().enumerate().find_map(|(i, a)| {
            if *a == flag {
                args.get(i + 1).copied()
            } else {
                a.strip_prefix(flag).and_then(|r| r.strip_prefix('='))
            }
        })
    };
    let crate_name = value("--crate-name")?;
    let crate_type = value("--crate-type");
    let build_script = crate_name.starts_with("build_script_") && crate_type == Some("bin");
    if crate_type == Some("proc-macro")
        || build_script
        || !args.iter().any(|a| a.starts_with("--emit"))
    {
        return None;
    }
    let out_dir = value("--out-dir")?;
    let extra = args
        .iter()
        .enumerate()
        .find_map(|(i, a)| {
            let c = if *a == "-C" {
                args.get(i + 1).copied()?
            } else {
                a.strip_prefix("-C")?
            };
            c.strip_prefix("extra-filename=")
        })
        .unwrap_or("");
    let target = value("--target").map(str::to_string);
    Some(Compile {
        stem: Path::new(out_dir).join(format!("{crate_name}{extra}")),
        wants_ir: target.is_some() || !target_build,
        target,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    /// A fresh directory for one test.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("cargo-noalloc-{}", std::process::id()))
            .join(name);
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            assert_eq!(e.kind(), ErrorKind::NotFound, "{e}");
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn names_a_compiles_outputs_and_target() {
        let args = os(&[
            "--crate-name",
            "demo",
            "--edition=2024",
            "--emit=dep-info,metadata,link",
            "-C",
            "extra-filename=-0a1b",
            "--out-dir",
            "/t/out",
            "--target",
            "x86_64-pc-windows-msvc",
        ]);
        assert_eq!(
            compile_for(&args, true),
            Some(Compile {
                stem: PathBuf::from("/t/out/demo-0a1b"),
                target: Some("x86_64-pc-windows-msvc".into()),
                wants_ir: true,
            })
        );
        let host = &args[..args.len() - 2];
        assert!(
            !compile_for(host, true).unwrap().wants_ir,
            "a host compile in a target build"
        );
        assert!(compile_for(host, false).unwrap().wants_ir);
    }

    #[test]
    fn leaves_build_scripts_proc_macros_and_queries_alone() {
        let script = os(&[
            "--crate-name",
            "build_script_build",
            "--crate-type",
            "bin",
            "--emit=link",
            "--out-dir",
            "/t",
        ]);
        assert_eq!(compile_for(&script, false), None);
        let proc_macro = os(&[
            "--crate-name",
            "derive",
            "--crate-type",
            "proc-macro",
            "--emit=link",
            "--out-dir",
            "/t",
        ]);
        assert_eq!(compile_for(&proc_macro, false), None);
        assert_eq!(compile_for(&os(&["-vV"]), false), None);
    }

    #[test]
    fn a_record_round_trips() {
        let record = Record {
            target: Some("aarch64-unknown-linux-gnu".into()),
            rustc: PathBuf::from("/r/rustc"),
            ir: vec![("a-0a1b.ll".into(), 10), ("a-0a1b.a x-cgu.0.ll".into(), 0)],
        };
        let text = record.render();
        assert_eq!(Record::parse(&text), Some(record));
        let host = Record {
            target: None,
            rustc: PathBuf::from("rustc"),
            ir: Vec::new(),
        };
        assert_eq!(Record::parse(&host.render()), Some(host));
        let short: String = text.lines().take(4).map(|l| format!("{l}\n")).collect();
        assert_eq!(Record::parse(&short), None, "a record missing a file line");
        assert_eq!(
            Record::parse("target x\nrustc r\nfiles 0\nnot a file line\n"),
            None
        );
    }

    proptest::proptest! {
        #[test]
        fn any_record_round_trips(
            target in proptest::option::of("[a-z0-9_-]{1,20}"),
            rustc in "[a-zA-Z0-9/_. -]{1,30}",
            ir in proptest::collection::vec(("[a-zA-Z0-9_. -]{1,20}", 0u64..1 << 40), 0..6),
        ) {
            let record = Record { target, rustc: PathBuf::from(rustc.trim()), ir };
            proptest::prop_assume!(!record.rustc.as_os_str().is_empty());
            proptest::prop_assert_eq!(Record::parse(&record.render()), Some(record));
        }
    }

    #[test]
    fn a_compile_forgets_its_last_ir_and_record() {
        let dir = scratch("forget");
        let stem = dir.join("demo-0a1b");
        for old in [
            "demo-0a1b.ll",
            "demo-0a1b.demo.abc-cgu.0.ll",
            "demo-0a1b.noalloc",
        ] {
            std::fs::write(dir.join(old), "old").unwrap();
        }
        let other = dir.join("demo-0a1b2.ll");
        std::fs::write(&other, "another compile").unwrap();
        forget_last(&stem).unwrap();
        assert!(ir_files_for(&stem).unwrap().is_empty());
        assert_eq!(Record::read(&stem), None);
        assert!(other.exists());
    }

    /// Runs the wrapper around a stand-in for rustc that records its
    /// arguments, writes `ir` into the out dir, and exits with `code`.
    #[cfg(unix)]
    fn wrap_fake_rustc(dir: &Path, args: &[&str], ir: &str, code: i32) -> (i32, String) {
        use std::fs::Permissions;
        use std::os::unix::fs::PermissionsExt;
        let rustc = dir.join("rustc");
        let log = dir.join("args");
        std::fs::write(
            &rustc,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\n[ -n '{ir}' ] && echo x > '{}/{ir}'\nexit {code}\n",
                log.display(),
                dir.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&rustc, Permissions::from_mode(0o755)).unwrap();
        let mut all = vec![rustc.into_os_string()];
        all.extend(args.iter().map(OsString::from));
        let status = wrap(all);
        (status, std::fs::read_to_string(log).unwrap_or_default())
    }

    #[cfg(unix)]
    #[test]
    fn the_wrapper_asks_for_ir_and_records_it_when_rustc_succeeds() {
        let dir = scratch("wrap");
        let out = dir.display().to_string();
        let compile = [
            "--crate-name",
            "demo",
            "--emit=link",
            "--out-dir",
            &out,
            "--target",
            "x86_64-unknown-linux-gnu",
        ];
        let (code, args) = wrap_fake_rustc(&dir, &compile, "demo.ll", 0);
        assert_eq!(code, 0);
        assert!(
            args.split_whitespace().any(|a| a == "--emit=llvm-ir"),
            "{args}"
        );
        let record = Record::read(&dir.join("demo")).unwrap();
        assert_eq!(record.target.as_deref(), Some("x86_64-unknown-linux-gnu"));
        assert_eq!(record.ir, vec![("demo.ll".to_string(), 2)]);
        assert_eq!(
            record.ir_files(&dir.join("demo")),
            Some(vec![dir.join("demo.ll")])
        );
        std::fs::write(dir.join("demo.ll"), "a longer file").unwrap();
        assert_eq!(record.ir_files(&dir.join("demo")), None, "a changed file");

        let (code, _) = wrap_fake_rustc(&dir, &compile, "", 3);
        assert_eq!(code, 3);
        assert_eq!(
            Record::read(&dir.join("demo")),
            None,
            "a failed compile leaves no record"
        );

        let (code, args) = wrap_fake_rustc(&dir, &["-vV"], "", 0);
        assert_eq!(code, 0);
        assert_eq!(args.trim_end(), "-vV");
    }

    #[test]
    fn the_wrapper_needs_rustc() {
        assert_eq!(wrap(Vec::new()), 2);
    }
}
