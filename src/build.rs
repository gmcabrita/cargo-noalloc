//! Builds the workspace so that rustc writes each crate's LLVM IR, and
//! finds the IR files of the build.
//!
//! cargo runs this executable as its `RUSTC_WRAPPER`, which adds
//! `--emit=llvm-ir` to each compile and deletes the IR of the crate's last
//! compile first, so a crate's IR files are always from one compile. The
//! build goes to its own target directory, so it never invalidates the
//! normal build's cache.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

/// Set in the environment of the wrapper so it knows to act as one.
pub const WRAPPER_ENV: &str = "CARGO_NOALLOC_WRAPPER";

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
    let path = |v: &Value| PathBuf::from(v.as_str().unwrap_or_default());
    let members = meta["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some(path(&p["manifest_path"]).parent()?.to_path_buf()))
        .map(|p| canonical(&p))
        .collect();
    Ok(Workspace {
        root: canonical(&path(&meta["workspace_root"])),
        members,
        target_dir: path(&meta["target_directory"]),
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

    let mut ir_files = Vec::new();
    let mut executables = Vec::new();
    for artifact in out.stdout.split(|&b| b == b'\n').filter_map(artifact) {
        match artifact {
            Artifact::Library { stem } => ir_files.extend(ir_files_for(&stem)),
            Artifact::Executable { crate_name, path } => executables.push((crate_name, path)),
        }
    }
    if !executables.is_empty() {
        let index = ir_index(&target_dir);
        for (crate_name, exe) in executables {
            if let Some(stem) = executable_stem(&index, &crate_name, &exe) {
                ir_files.extend(ir_files_for(&stem));
            }
        }
    }
    ir_files.sort();
    ir_files.dedup();
    Ok(Output { ir_files })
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
    Library { stem: PathBuf },
    /// An executable, whose IR files have to be found by its contents.
    Executable { crate_name: String, path: PathBuf },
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
    let stem = msg["filenames"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find_map(|f| hashed_library_stem(Path::new(f), &crate_name));
    match stem {
        Some(stem) => Some(Artifact::Library { stem }),
        None => Some(Artifact::Executable {
            crate_name,
            path: PathBuf::from(msg["executable"].as_str()?),
        }),
    }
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

/// The IR files of one compile: `name-hash.ll`, or one per codegen unit.
fn ir_files_for(stem: &Path) -> Vec<PathBuf> {
    let Some(dir) = stem.parent() else {
        return Vec::new();
    };
    let Some(prefix) = stem.file_name().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            name.strip_prefix(prefix)
                .is_some_and(|rest| rest == ".ll" || rest.starts_with('.') && rest.ends_with(".ll"))
        })
        .collect()
}

/// Every directory under the target directory that holds IR files, by
/// the crate names of the files.
fn ir_index(target_dir: &Path) -> HashMap<String, Vec<PathBuf>> {
    let mut index: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut dirs = vec![target_dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.filter_map(|e| e.ok()) {
            let path = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                if !matches!(
                    path.file_name().and_then(|n| n.to_str()),
                    Some("incremental" | ".fingerprint" | "fingerprint")
                ) {
                    dirs.push(path);
                }
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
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

/// The stem of the compile that produced an executable cargo copied or
/// linked out of its build directory: the one whose output is the same
/// file, or a file with the same bytes.
fn executable_stem(
    index: &HashMap<String, Vec<PathBuf>>,
    crate_name: &str,
    exe: &Path,
) -> Option<PathBuf> {
    index
        .get(crate_name)?
        .iter()
        .find(|stem| {
            let candidate = match exe.extension() {
                Some(ext) => stem.with_extension(ext),
                None => stem.to_path_buf(),
            };
            same_file(&candidate, exe)
        })
        .cloned()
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

pub fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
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
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "rlib"))
        .collect();
    rlibs.sort();
    Ok(rlibs)
}

/// Runs rustc for cargo, adding `--emit=llvm-ir` to each compile of a
/// crate that ends up in the program.
pub fn wrap(args: Vec<OsString>) -> i32 {
    let Some((rustc, args)) = args.split_first() else {
        eprintln!("cargo-noalloc: wrapper run without rustc");
        return 2;
    };
    let mut cmd = Command::new(rustc);
    cmd.args(args);
    if let Some(stem) = compile_stem(args) {
        for old in ir_files_for(&stem) {
            // IR left from an earlier compile would mix with this one's.
            if let Err(e) = std::fs::remove_file(&old)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cargo-noalloc: removing {}: {e}", old.display());
                return 2;
            }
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

/// For a compile that produces code for the program, where rustc writes
/// its outputs: `out-dir/crate-name` plus cargo's extra filename.
fn compile_stem(args: &[OsString]) -> Option<PathBuf> {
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
    if crate_name.starts_with("build_script_") || value("--crate-type") == Some("proc-macro") {
        return None;
    }
    if !args.iter().any(|a| a.starts_with("--emit")) {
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
    Some(Path::new(out_dir).join(format!("{crate_name}{extra}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_a_compiles_outputs() {
        let args: Vec<OsString> = [
            "--crate-name",
            "demo",
            "--edition=2024",
            "--emit=dep-info,metadata,link",
            "-C",
            "extra-filename=-0a1b",
            "--out-dir",
            "/t/out",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        assert_eq!(compile_stem(&args), Some(PathBuf::from("/t/out/demo-0a1b")));
    }

    #[test]
    fn leaves_build_scripts_and_queries_alone() {
        let script: Vec<OsString> = [
            "--crate-name",
            "build_script_build",
            "--emit=link",
            "--out-dir",
            "/t",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        assert_eq!(compile_stem(&script), None);
        let query: Vec<OsString> = ["-vV"].iter().map(OsString::from).collect();
        assert_eq!(compile_stem(&query), None);
    }

    #[test]
    fn reads_cargos_artifact_messages() {
        let lib = br#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"my-crate"},"filenames":["/t/deps/libmy_crate-0a1b.rlib","/t/deps/libmy_crate-0a1b.rmeta"],"executable":null}"#;
        assert_eq!(
            artifact(lib),
            Some(Artifact::Library {
                stem: PathBuf::from("/t/deps/my_crate-0a1b")
            })
        );
        let bin = br#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"app"},"filenames":["/t/app"],"executable":"/t/app"}"#;
        assert_eq!(
            artifact(bin),
            Some(Artifact::Executable {
                crate_name: "app".into(),
                path: PathBuf::from("/t/app")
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
    fn finds_a_librarys_stem() {
        assert_eq!(
            hashed_library_stem(Path::new("/t/out/libmy_crate-0a1b.rmeta"), "my_crate"),
            Some(PathBuf::from("/t/out/my_crate-0a1b"))
        );
        assert_eq!(
            hashed_library_stem(Path::new("/t/libmy_crate.rlib"), "my_crate"),
            None
        );
    }
}
