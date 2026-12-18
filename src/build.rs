//! Builds the workspace so that rustc writes each crate's LLVM IR, and
//! finds the IR files of the build.
//!
//! cargo runs this executable as its `RUSTC_WRAPPER`, which adds
//! `--emit=llvm-ir` to each compile, and records the target the compile
//! is for next to its IR. It deletes both from the crate's last compile
//! first, so a crate's IR files are always from one compile. The build
//! goes to its own target directory, so it never invalidates the normal
//! build's cache.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::hash::FxHashMap;
use crate::paths::canonical;

/// Set in the environment of the wrapper so it knows to act as one.
pub const WRAPPER_ENV: &str = "CARGO_NOALLOC_WRAPPER";

/// Added to a compile's stem for the file that records its target.
const TARGET_SUFFIX: &str = ".noalloc-target";

pub struct Workspace {
    pub root: PathBuf,
    pub members: Vec<PathBuf>,
    pub target_dir: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Options {
    pub manifest_path: Option<PathBuf>,
    pub profile: String,
    pub target: Option<String>,
    /// Passed to `cargo build` as they are: package and feature selection.
    pub cargo_args: Vec<OsString>,
}

pub struct Output {
    pub ir_files: Vec<PathBuf>,
    /// The target every crate was compiled for; None for the host.
    pub target: Option<String>,
}

fn cargo() -> OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

pub fn workspace(options: &Options) -> Result<Workspace, String> {
    let mut cmd = Command::new(cargo());
    cmd.args(["metadata", "--format-version", "1", "--no-deps"]);
    if let Some(m) = &options.manifest_path {
        cmd.arg("--manifest-path").arg(m);
    }
    let out = cmd
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("running cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err("cargo metadata failed".into());
    }
    let meta: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("reading cargo metadata: {e}"))?;
    let path = |v: &Value| v.as_str().map(PathBuf::from);
    let members = meta["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some(path(&p["manifest_path"])?.parent()?.to_path_buf()))
        .map(|p| canonical(&p))
        .collect();
    Ok(Workspace {
        root: canonical(
            &path(&meta["workspace_root"]).ok_or("cargo metadata has no workspace_root")?,
        ),
        members,
        target_dir: path(&meta["target_directory"])
            .ok_or("cargo metadata has no target_directory")?,
    })
}

pub fn build(options: &Options, ws: &Workspace) -> Result<Output, String> {
    let target_dir = ws.target_dir.join("noalloc");
    let out = build_command(options, &target_dir)?
        .output()
        .map_err(|e| format!("running cargo build: {e}"))?;
    if !out.status.success() {
        return Err("cargo build failed".into());
    }

    let mut stems = Vec::new();
    let mut linked = Vec::new();
    for artifact in out.stdout.split(|&b| b == b'\n').filter_map(artifact) {
        match artifact {
            Artifact::Library { crate_name, stem } => stems.push((crate_name, stem)),
            Artifact::Linked { crate_name, files } => linked.push((crate_name, files)),
        }
    }
    if !linked.is_empty() {
        let index = ir_index(&target_dir);
        for (crate_name, files) in linked {
            let stem = linked_stem(&index, &crate_name, &files)
                .ok_or_else(|| missing_ir(&crate_name, &target_dir))?;
            stems.push((crate_name, stem));
        }
    }

    let mut ir_files = Vec::new();
    let mut targets = Vec::new();
    for (crate_name, stem) in &stems {
        let files = ir_files_for(stem);
        if files.is_empty() {
            return Err(missing_ir(crate_name, &target_dir));
        }
        ir_files.extend(files);
        let target = std::fs::read_to_string(target_file(stem)).map_err(|_| {
            format!(
                "crate `{crate_name}` was built by another version of cargo-noalloc; delete {} and run again",
                target_dir.display()
            )
        })?;
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    ir_files.sort();
    ir_files.dedup();
    let target = match targets.as_slice() {
        [] => options.target.clone(),
        [t] if t.is_empty() => None,
        [t] => Some(t.clone()),
        _ => {
            return Err(format!(
                "the build compiled for more than one target ({}); check one at a time with --target",
                targets.join(", ")
            ));
        }
    };
    Ok(Output { ir_files, target })
}

fn missing_ir(crate_name: &str, target_dir: &Path) -> String {
    format!(
        "found no LLVM IR for crate `{crate_name}`; a build cache may have restored it without running rustc. Delete {} and run again",
        target_dir.display()
    )
}

fn build_command(options: &Options, target_dir: &Path) -> Result<Command, String> {
    let profile_env = options.profile.to_uppercase().replace('-', "_");
    let exe =
        std::env::current_exe().map_err(|e| format!("finding cargo-noalloc's executable: {e}"))?;
    let mut cmd = Command::new(cargo());
    cmd.arg("build")
        .arg("--message-format=json-render-diagnostics")
        .arg("--profile")
        .arg(&options.profile)
        .arg("--target-dir")
        .arg(target_dir);
    if let Some(m) = &options.manifest_path {
        cmd.arg("--manifest-path").arg(m);
    }
    if let Some(t) = &options.target {
        cmd.arg("--target").arg(t);
    }
    cmd.args(&options.cargo_args)
        .env("RUSTC_WRAPPER", &exe)
        .env(WRAPPER_ENV, "1")
        // Line tables give each call its inlined source frames.
        .env(
            format!("CARGO_PROFILE_{profile_env}_DEBUG"),
            "line-tables-only",
        )
        // With LTO, rustc's IR would not be what runs.
        .env(format!("CARGO_PROFILE_{profile_env}_LTO"), "false")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    Ok(cmd)
}

/// A compiled crate whose code ends up in the program.
#[derive(Debug, PartialEq, Eq)]
enum Artifact {
    /// A library, by the stem its IR files are named after.
    Library { crate_name: String, stem: PathBuf },
    /// An executable, or a `cdylib` or `staticlib`: cargo reports only
    /// the files it copied out of the build, so its IR files have to be
    /// found by their contents.
    Linked {
        crate_name: String,
        files: Vec<PathBuf>,
    },
}

/// Reads one line of cargo's JSON messages.
fn artifact(line: &[u8]) -> Option<Artifact> {
    let msg = serde_json::from_slice::<Value>(line).ok()?;
    if msg["reason"] != "compiler-artifact" {
        return None;
    }
    let kinds = msg["target"]["kind"].as_array()?;
    if kinds
        .iter()
        .any(|k| k == "custom-build" || k == "proc-macro")
    {
        return None;
    }
    let crate_name = msg["target"]["name"].as_str()?.replace('-', "_");
    let files: Vec<PathBuf> = msg["filenames"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(PathBuf::from)
        .collect();
    let stem = files
        .iter()
        .find_map(|f| hashed_library_stem(f, &crate_name));
    Some(match stem {
        Some(stem) => Artifact::Library { crate_name, stem },
        None => Artifact::Linked { crate_name, files },
    })
}

/// For `.../libname-hash.rmeta` or `.rlib`, the path `.../name-hash`
/// rustc names the crate's other outputs after.
fn hashed_library_stem(path: &Path, crate_name: &str) -> Option<PathBuf> {
    let file = path.file_name()?.to_str()?;
    let stem = file
        .strip_suffix(".rmeta")
        .or_else(|| file.strip_suffix(".rlib"))?;
    let stem = stem.strip_prefix("lib")?;
    stem.strip_prefix(crate_name)?.strip_prefix('-')?;
    Some(path.with_file_name(stem))
}

fn target_file(stem: &Path) -> PathBuf {
    let mut path = stem.as_os_str().to_owned();
    path.push(TARGET_SUFFIX);
    PathBuf::from(path)
}

/// The IR files of one compile: `name-hash.ll`, or one per codegen unit.
fn ir_files_for(stem: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(prefix)) = (stem.parent(), stem.file_name().and_then(OsStr::to_str))
    else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            let Some(name) = p.file_name().and_then(OsStr::to_str) else {
                return false;
            };
            name.strip_prefix(prefix)
                .is_some_and(|rest| rest == ".ll" || rest.starts_with('.') && rest.ends_with(".ll"))
        })
        .collect()
}

/// Every compile under the target directory that wrote IR, by crate name.
fn ir_index(target_dir: &Path) -> FxHashMap<String, Vec<PathBuf>> {
    let mut index: FxHashMap<String, Vec<PathBuf>> = FxHashMap::default();
    let mut dirs = vec![target_dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.filter_map(Result::ok) {
            let path = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                if !matches!(
                    path.file_name().and_then(OsStr::to_str),
                    Some("incremental" | ".fingerprint" | "fingerprint")
                ) {
                    dirs.push(path);
                }
                continue;
            }
            let Some(name) = path.file_name().and_then(OsStr::to_str) else {
                continue;
            };
            // `name-hash.ll`, `name.ll` in a directory of its own, or either
            // with a codegen unit's suffix before `.ll`.
            if let Some(stem) = name.strip_suffix(".ll") {
                let stem = stem.split('.').next().unwrap_or(stem);
                let crate_name = stem.split('-').next().unwrap_or(stem);
                let stems = index.entry(crate_name.to_string()).or_default();
                let stem = path.with_file_name(stem);
                if !stems.contains(&stem) {
                    stems.push(stem);
                }
            }
        }
    }
    index
}

/// The stem of the compile that produced a file cargo copied or linked out
/// of its build directory: the one whose output is the same file, or a
/// file with the same bytes.
fn linked_stem(
    index: &FxHashMap<String, Vec<PathBuf>>,
    crate_name: &str,
    files: &[PathBuf],
) -> Option<PathBuf> {
    let stems = index.get(crate_name)?;
    files.iter().find_map(|file| {
        stems
            .iter()
            .find(|stem| outputs(stem, file).iter().any(|c| same_file(c, file)))
            .cloned()
    })
}

/// Where a compile with this stem writes the kind of file `like` is:
/// `name-hash.ext`, or `libname-hash.ext` for a library.
fn outputs(stem: &Path, like: &Path) -> [PathBuf; 2] {
    let plain = match like.extension() {
        Some(ext) => stem.with_extension(ext),
        None => stem.to_path_buf(),
    };
    let mut lib = OsString::from("lib");
    lib.push(plain.file_name().unwrap_or_default());
    let lib = plain.with_file_name(lib);
    [plain, lib]
}

fn same_file(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (ma.dev(), ma.ino()) == (mb.dev(), mb.ino()) {
            return true;
        }
    }
    ma.len() == mb.len() && std::fs::read(a).ok() == std::fs::read(b).ok()
}

/// The standard library's rlibs for a target.
pub fn std_rlibs(target: Option<&str>) -> Result<Vec<PathBuf>, String> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let run = |args: &[&str]| -> Result<String, String> {
        let out = Command::new(&rustc)
            .args(args)
            .output()
            .map_err(|e| format!("running rustc: {e}"))?;
        if !out.status.success() {
            return Err(format!("rustc {} failed", args.join(" ")));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let sysroot = run(&["--print", "sysroot"])?;
    let target = match target {
        Some(t) => t.to_string(),
        None => run(&["-vV"])?
            .lines()
            .find_map(|l| l.strip_prefix("host: "))
            .ok_or("rustc -vV printed no host")?
            .to_string(),
    };
    let dir = Path::new(&sysroot)
        .join("lib/rustlib")
        .join(&target)
        .join("lib");
    let entries = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut rlibs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "rlib"))
        .collect();
    rlibs.sort();
    Ok(rlibs)
}

/// Runs rustc for cargo, adding `--emit=llvm-ir` to each compile of a
/// crate that ends up in the program, and recording its target.
pub fn wrap(args: Vec<OsString>) -> i32 {
    let Some((rustc, args)) = args.split_first() else {
        eprintln!("cargo-noalloc: wrapper run without rustc");
        return 2;
    };
    let mut cmd = Command::new(rustc);
    cmd.args(args);
    if let Some(compile) = compile(args) {
        if let Err(e) = prepare(&compile) {
            eprintln!("cargo-noalloc: {e}");
            return 2;
        }
        cmd.arg("--emit=llvm-ir");
    }
    match cmd.status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("cargo-noalloc: running {}: {e}", rustc.to_string_lossy());
            2
        }
    }
}

/// Deletes the IR of the crate's last compile, which would otherwise mix
/// with this one's, and records the target of this one.
fn prepare(compile: &Compile) -> Result<(), String> {
    for old in ir_files_for(&compile.stem) {
        if let Err(e) = std::fs::remove_file(&old)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("removing {}: {e}", old.display()));
        }
    }
    let file = target_file(&compile.stem);
    std::fs::write(&file, compile.target.as_deref().unwrap_or(""))
        .map_err(|e| format!("writing {}: {e}", file.display()))
}

#[derive(Debug, PartialEq, Eq)]
struct Compile {
    /// Where rustc writes its outputs: `out-dir/crate-name` plus cargo's
    /// extra filename.
    stem: PathBuf,
    target: Option<String>,
}

/// A compile that produces code, as opposed to a query such as `-vV` or
/// a proc macro, which runs inside the compiler.
fn compile(args: &[OsString]) -> Option<Compile> {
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
    if value("--crate-type") == Some("proc-macro") || !args.iter().any(|a| a.starts_with("--emit"))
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
    Some(Compile {
        stem: Path::new(out_dir).join(format!("{crate_name}{extra}")),
        target: value("--target").map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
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
            compile(&args),
            Some(Compile {
                stem: PathBuf::from("/t/out/demo-0a1b"),
                target: Some("x86_64-pc-windows-msvc".into()),
            })
        );
    }

    /// A fresh directory for one test.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("cargo-noalloc-{}", std::process::id()))
            .join(name);
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_compile_replaces_its_last_ir_and_records_its_target() {
        let dir = scratch("prepare");
        for old in ["demo-0a1b.ll", "demo-0a1b.demo.abc-cgu.0.ll"] {
            std::fs::write(dir.join(old), "old").unwrap();
        }
        let other = dir.join("demo-0a1b2.ll");
        std::fs::write(&other, "another compile").unwrap();
        let stem = dir.join("demo-0a1b");
        prepare(&Compile {
            stem: stem.clone(),
            target: Some("x86_64-pc-windows-msvc".into()),
        })
        .unwrap();
        assert!(ir_files_for(&stem).is_empty());
        assert!(other.exists());
        let target = std::fs::read_to_string(target_file(&stem)).unwrap();
        assert_eq!(target, "x86_64-pc-windows-msvc");
    }

    /// Runs the wrapper around a stand-in for rustc that records its
    /// arguments and exits with `code`.
    #[cfg(unix)]
    fn wrap_fake_rustc(dir: &Path, args: &[&str], code: i32) -> (i32, String) {
        use std::os::unix::fs::PermissionsExt;
        let rustc = dir.join("rustc");
        let log = dir.join("args");
        std::fs::write(
            &rustc,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\nexit {code}\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&rustc, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut all = vec![rustc.into_os_string()];
        all.extend(args.iter().map(OsString::from));
        let status = wrap(all);
        (status, std::fs::read_to_string(log).unwrap_or_default())
    }

    #[cfg(unix)]
    #[test]
    fn the_wrapper_asks_rustc_for_ir_and_passes_its_exit_code_on() {
        let dir = scratch("wrap");
        let out = dir.display().to_string();
        let (code, args) = wrap_fake_rustc(
            &dir,
            &["--crate-name", "demo", "--emit=link", "--out-dir", &out],
            3,
        );
        assert_eq!(code, 3);
        assert!(args.trim_end().ends_with("--emit=llvm-ir"), "{args}");
        assert_eq!(
            std::fs::read_to_string(dir.join("demo.noalloc-target")).unwrap(),
            ""
        );

        let (code, args) = wrap_fake_rustc(&dir, &["-vV"], 0);
        assert_eq!(code, 0);
        assert_eq!(args.trim_end(), "-vV");
    }

    #[test]
    fn the_wrapper_needs_rustc() {
        assert_eq!(wrap(Vec::new()), 2);
    }

    #[test]
    fn leaves_proc_macros_and_queries_alone() {
        let proc_macro = os(&[
            "--crate-name",
            "derive",
            "--crate-type",
            "proc-macro",
            "--emit=link",
            "--out-dir",
            "/t",
        ]);
        assert_eq!(compile(&proc_macro), None);
        assert_eq!(compile(&os(&["-vV"])), None);
    }

    #[test]
    fn reads_cargos_artifact_messages() {
        let lib = br#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"my-crate"},"filenames":["/t/deps/libmy_crate-0a1b.rlib","/t/deps/libmy_crate-0a1b.rmeta"],"executable":null}"#;
        assert_eq!(
            artifact(lib),
            Some(Artifact::Library {
                crate_name: "my_crate".into(),
                stem: PathBuf::from("/t/deps/my_crate-0a1b")
            })
        );
        let cdylib = br#"{"reason":"compiler-artifact","target":{"kind":["cdylib"],"name":"c"},"filenames":["/t/libc.dylib"],"executable":null}"#;
        assert_eq!(
            artifact(cdylib),
            Some(Artifact::Linked {
                crate_name: "c".into(),
                files: vec![PathBuf::from("/t/libc.dylib")]
            })
        );
        let script = br#"{"reason":"compiler-artifact","target":{"kind":["custom-build"],"name":"build-script-build"},"filenames":["/t/build-script-build"],"executable":"/t/build-script-build"}"#;
        assert_eq!(artifact(script), None);
        assert_eq!(
            artifact(br#"{"reason":"build-finished","success":true}"#),
            None
        );
    }

    #[test]
    fn a_linked_file_has_plain_and_library_names() {
        let [plain, lib] = outputs(Path::new("/t/deps/c-0a1b"), Path::new("/t/libc.dylib"));
        assert_eq!(plain, PathBuf::from("/t/deps/c-0a1b.dylib"));
        assert_eq!(lib, PathBuf::from("/t/deps/libc-0a1b.dylib"));
    }
}
