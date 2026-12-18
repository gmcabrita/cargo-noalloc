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
use crate::wrapper::{Record, TARGET_BUILD_ENV, WRAPPER_ENV};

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
    /// The program cargo ran as rustc, whose standard library the build
    /// linked against.
    pub rustc: Option<PathBuf>,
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

    let records = stems
        .iter()
        .map(|(crate_name, stem)| {
            Record::read(stem)
                .map(|r| (crate_name, stem, r))
                .ok_or_else(|| missing_ir(crate_name, &target_dir))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let target = build_target(records.iter().map(|(_, _, r)| r.target.as_deref()))?;
    let mut ir_files = Vec::new();
    let mut rustc = None;
    for (crate_name, stem, record) in records.iter().filter(|(_, _, r)| r.target == target) {
        match record.ir_files(stem) {
            Some(files) if !files.is_empty() => ir_files.extend(files),
            _ => return Err(missing_ir(crate_name, &target_dir)),
        }
        rustc.get_or_insert_with(|| record.rustc.clone());
    }
    ir_files.sort();
    ir_files.dedup();
    Ok(Output {
        ir_files,
        target: target.or_else(|| options.target.clone()),
        rustc,
    })
}

/// The target a build compiled the program for, from the target of each
/// crate. A build for a target also compiles the dependencies of build
/// scripts and proc macros, for the host, which run inside the build and
/// are left out. None for a build for the host.
fn build_target<'a>(
    targets: impl Iterator<Item = Option<&'a str>>,
) -> Result<Option<String>, String> {
    let mut found: Vec<&str> = targets.flatten().collect();
    found.sort_unstable();
    found.dedup();
    match found.as_slice() {
        [] => Ok(None),
        [t] => Ok(Some((*t).to_string())),
        _ => Err(format!(
            "the build compiled for more than one target ({}); check one at a time with --target",
            found.join(", ")
        )),
    }
}

fn missing_ir(crate_name: &str, target_dir: &Path) -> String {
    format!(
        "found no complete LLVM IR for crate `{crate_name}`; a build cache may have restored it without running rustc, or another version of cargo-noalloc built it. Delete {} and run again",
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
        cmd.arg("--target").arg(t).env(TARGET_BUILD_ENV, "1");
    }
    cmd.args(&options.cargo_args)
        .env("RUSTC_WRAPPER", &exe)
        .env(WRAPPER_ENV, "1")
        .env_remove(TARGET_BUILD_ENV)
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
    if ma.len() != mb.len() {
        return false;
    }
    match (std::fs::read(a), std::fs::read(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The rustc cargo runs, unless a setting names another: `RUSTC`, or the
/// one next to cargo, as in a rustup toolchain.
pub fn default_rustc() -> PathBuf {
    if let Some(rustc) = std::env::var_os("RUSTC") {
        return PathBuf::from(rustc);
    }
    let sibling =
        PathBuf::from(cargo()).with_file_name(format!("rustc{}", std::env::consts::EXE_SUFFIX));
    if sibling.is_absolute() && sibling.exists() {
        return sibling;
    }
    PathBuf::from("rustc")
}

/// The standard library's rlibs for a target, or the host, of `rustc`,
/// with the directory they are in.
pub fn std_rlibs(
    target: Option<&str>,
    rustc: Option<&Path>,
) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let rustc = rustc.map_or_else(default_rustc, Path::to_path_buf);
    let mut cmd = Command::new(&rustc);
    cmd.args(["--print", "target-libdir"]);
    if let Some(t) = target {
        cmd.args(["--target", t]);
    }
    let out = cmd.output().map_err(|e| format!("running rustc: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "rustc --print target-libdir failed for {}: {}",
            target.unwrap_or("the host"),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let entries = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut rlibs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "rlib"))
        .collect();
    rlibs.sort();
    Ok((dir, rlibs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_build_leaves_out_what_runs_on_the_host() {
        let host = |targets: &[Option<&str>]| build_target(targets.iter().copied());
        assert_eq!(host(&[None, None]), Ok(None));
        assert_eq!(
            host(&[
                None,
                Some("x86_64-pc-windows-msvc"),
                Some("x86_64-pc-windows-msvc")
            ]),
            Ok(Some("x86_64-pc-windows-msvc".into()))
        );
        assert!(host(&[Some("a"), Some("b")]).is_err());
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
