//! The command line: what `cargo noalloc` was asked to do.

use std::ffi::OsString;
use std::path::PathBuf;

use crate::build;

pub const USAGE: &str = "\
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
  -V, --version           Print the version
";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Version,
    Check(Args),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub build: build::Options,
    pub allow: Vec<PathBuf>,
    pub report: bool,
    pub baseline: Baseline,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Baseline {
    None,
    Check(PathBuf),
    Start(PathBuf),
    Prune(PathBuf),
}

/// Parses the arguments after `cargo noalloc`.
pub fn parse(args: Vec<OsString>) -> Result<Command, String> {
    let mut a = Args {
        build: build::Options {
            manifest_path: None,
            profile: "release".into(),
            target: None,
            cargo_args: Vec::new(),
        },
        allow: Vec::new(),
        report: false,
        baseline: Baseline::None,
    };
    let mut baseline = None;
    let (mut start, mut prune) = (false, false);
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let s = arg.to_string_lossy().into_owned();
        let (flag, inline) = match s.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (s.clone(), None),
        };
        let mut value = |name: &str| -> Result<String, String> {
            match &inline {
                Some(v) => Ok(v.clone()),
                None => it
                    .next()
                    .map(|v| v.to_string_lossy().into_owned())
                    .ok_or(format!("{name} needs a value")),
            }
        };
        match flag.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--manifest-path" => a.build.manifest_path = Some(value(&flag)?.into()),
            "--profile" => a.build.profile = value(&flag)?,
            "--release" => a.build.profile = "release".into(),
            "--target" => a.build.target = Some(value(&flag)?),
            "--allow" => a.allow.push(value(&flag)?.into()),
            "--report" => a.report = true,
            "--baseline" => baseline = Some(PathBuf::from(value(&flag)?)),
            "--start" => start = true,
            "--prune" => prune = true,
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
    a.baseline = match (baseline, start, prune) {
        (None, false, false) => Baseline::None,
        (None, _, _) => return Err("--start and --prune need --baseline".into()),
        (Some(_), true, true) => return Err("use one of --start and --prune".into()),
        (Some(path), true, false) => Baseline::Start(path),
        (Some(path), false, true) => Baseline::Prune(path),
        (Some(path), false, false) => Baseline::Check(path),
    };
    Ok(Command::Check(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_strs(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(OsString::from).collect())
    }

    fn check_args(args: &[&str]) -> Args {
        match parse_strs(args) {
            Ok(Command::Check(a)) => a,
            other => panic!("want a check, got {other:?}"),
        }
    }

    #[test]
    fn passes_package_and_feature_selection_to_cargo() {
        let a = check_args(&["-p", "app", "--features=simd", "--locked", "--", "-j2"]);
        let cargo: Vec<&str> = a
            .build
            .cargo_args
            .iter()
            .map(|s| s.to_str().unwrap())
            .collect();
        assert_eq!(
            cargo,
            vec!["-p", "app", "--features", "simd", "--locked", "-j2"]
        );
    }

    #[test]
    fn reads_flag_values_inline_or_separate() {
        let a = check_args(&["--target=x86_64-pc-windows-msvc", "--profile", "bench"]);
        assert_eq!(a.build.target.as_deref(), Some("x86_64-pc-windows-msvc"));
        assert_eq!(a.build.profile, "bench");
    }

    #[test]
    fn needs_one_baseline_mode_with_a_file() {
        assert_eq!(
            check_args(&["--baseline", "b.txt", "--prune"]).baseline,
            Baseline::Prune("b.txt".into())
        );
        assert!(parse_strs(&["--start"]).is_err());
        assert!(parse_strs(&["--baseline", "b.txt", "--start", "--prune"]).is_err());
    }

    #[test]
    fn rejects_unknown_options_and_missing_values() {
        assert!(parse_strs(&["--frobnicate"]).is_err());
        assert!(parse_strs(&["--allow"]).is_err());
    }

    #[test]
    fn help_and_version_win_over_other_options() {
        assert_eq!(parse_strs(&["--report", "-V"]), Ok(Command::Version));
        assert_eq!(parse_strs(&["--report", "--help"]), Ok(Command::Help));
    }
}
