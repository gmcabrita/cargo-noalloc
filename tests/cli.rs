use std::path::{Path, PathBuf};
use std::process::Command;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

fn noalloc(dir: &Path, args: &[&str]) -> Run {
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-noalloc"))
        .arg("noalloc")
        .args(args)
        .current_dir(dir)
        .env("CARGO", env!("CARGO"))
        .env("CARGO_TARGET_DIR", target_dir(dir))
        .env_remove("RUSTC_WRAPPER")
        .output()
        .expect("running cargo-noalloc");
    Run {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// A fixture's own target directory. A scratch copy's lives inside it, so
/// that it starts empty: copying keeps the files' times, which would make
/// cargo take an earlier build of the same paths for fresh.
fn target_dir(dir: &Path) -> PathBuf {
    if dir.starts_with(env!("CARGO_TARGET_TMPDIR")) {
        dir.join("target")
    } else {
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(dir.file_name().unwrap())
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &dest);
        } else {
            std::fs::copy(e.path(), dest).unwrap();
        }
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("scratch")
        .join(name);
    if let Err(e) = std::fs::remove_dir_all(&dir) {
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
    }
    copy_dir(&fixture("small"), &dir);
    dir
}

#[test]
fn reports_each_allocating_line_reachable_from_a_root() {
    let run = noalloc(&fixture("patterns"), &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    let lines: Vec<&str> = run.stdout.lines().collect();
    assert_eq!(
        lines,
        vec![
            "dep/src/lib.rs:7: dep::render: calls <u64 as alloc::string::ToString>::to_string",
            "src/lib.rs:25: patterns::grows: calls <alloc::vec::Vec<u64>>::push",
            "src/lib.rs:42: patterns::closure_allocates::{closure#0}: calls <alloc::vec::Vec<u64>>::push",
            "src/lib.rs:47: patterns::dynamic: call with no known callee",
            "src/lib.rs:63: patterns::insert: calls <std::collections::hash::map::HashMap<u64, usize>>::insert",
            "src/lib.rs:76: patterns::fails: calls alloc::fmt::format",
            "src/lib.rs:98: patterns::writes_to_string: passes <alloc::string::String as core::fmt::Write>::write_fmt, which allocates",
            "src/lib.rs:118: patterns::helper: calls alloc::vec::from_elem::<u64>",
            "src/lib.rs:124: patterns::generic::<u8>: passes <alloc::string::String as core::fmt::Write>::write_fmt, which allocates",
            "src/lib.rs:140: patterns::boxes_escaping: calls <alloc::boxed::Box<u64>>::new",
            "src/lib.rs:150: exemption lets nothing through; delete it",
        ]
    );
}

#[test]
fn report_explains_findings_and_exemptions() {
    let run = noalloc(&fixture("patterns"), &["--report"]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    let grows = run
        .stdout
        .lines()
        .skip_while(|l| !l.starts_with("src/lib.rs:25:"))
        .nth(1)
        .unwrap();
    assert!(
        grows.starts_with("    because <alloc::vec::Vec<u64>>::push > "),
        "{grows}"
    );
    assert!(
        grows.ends_with("__rustc::__rust_alloc") || grows.ends_with("__rustc::__rust_realloc"),
        "{grows}"
    );
    assert!(
        run.stdout.contains(
            "src/lib.rs:83: exemption lets through:\n    calls <alloc::vec::Vec<u64>>::push\n"
        ),
        "{}",
        run.stdout
    );
}

#[test]
fn passes_when_nothing_allocates() {
    let dir = scratch("clean");
    std::fs::write(
        dir.join("src/lib.rs"),
        "// noalloc:root\npub fn sum(v: &[u64]) -> u64 {\n    v.iter().sum()\n}\n",
    )
    .unwrap();
    let run = noalloc(&dir, &[]);
    assert_eq!((run.code, run.stdout.as_str()), (0, ""), "{}", run.stderr);
}

#[test]
fn a_baseline_fails_only_on_new_and_fixed_allocations() {
    let dir = scratch("baseline");
    let run = noalloc(&dir, &["--baseline", "noalloc.txt", "--start"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let run = noalloc(&dir, &["--baseline", "noalloc.txt"]);
    assert_eq!((run.code, run.stdout.as_str()), (0, ""), "{}", run.stderr);

    // Moving the listed line keeps it listed; a new allocation fails.
    std::fs::write(
        dir.join("src/lib.rs"),
        "// noalloc:root\npub fn handle(v: &mut Vec<u64>, x: u64) -> u64 {\n    v.reserve(8);\n    v.push(x);\n    v.iter().sum()\n}\n",
    )
    .unwrap();
    let run = noalloc(&dir, &["--baseline", "noalloc.txt"]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "src/lib.rs:3: small::handle: calls <alloc::vec::Vec<u64>>::reserve\n"
    );

    // A fixed allocation fails until it is pruned.
    std::fs::write(dir.join("src/lib.rs"), "// noalloc:root\npub fn handle(v: &mut Vec<u64>, _x: u64) -> u64 {\n    v.iter().sum()\n}\n").unwrap();
    let run = noalloc(&dir, &["--baseline", "noalloc.txt"]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert!(run.stdout.contains("no longer allocates"), "{}", run.stdout);
    let run = noalloc(&dir, &["--baseline", "noalloc.txt", "--prune"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    let run = noalloc(&dir, &["--baseline", "noalloc.txt"]);
    assert_eq!((run.code, run.stdout.as_str()), (0, ""), "{}", run.stderr);
}

#[test]
fn an_allowlist_file_allows_a_function() {
    let dir = scratch("allow");
    std::fs::write(
        dir.join("allow.txt"),
        "amortized: <alloc::vec::Vec<u64>>::push\n",
    )
    .unwrap();
    let run = noalloc(&dir, &["--allow", "allow.txt"]);
    assert_eq!((run.code, run.stdout.as_str()), (0, ""), "{}", run.stderr);
}

#[test]
fn a_root_that_is_not_a_function_cannot_run() {
    let dir = scratch("misplaced");
    std::fs::write(
        dir.join("src/lib.rs"),
        "// noalloc:root\npub struct S;\n\npub fn f() {}\n",
    )
    .unwrap();
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(
        run.stderr
            .contains("src/lib.rs:1: noalloc:root must come before a function"),
        "{}",
        run.stderr
    );
}

#[test]
fn checks_a_binary() {
    let dir = scratch("binary");
    std::fs::remove_file(dir.join("src/lib.rs")).unwrap();
    std::fs::write(
        dir.join("src/main.rs"),
        "fn main() {\n    let mut v = Vec::with_capacity(4);\n    println!(\"{}\", handle(&mut v, 3));\n}\n\n// noalloc:root\n#[inline(never)]\nfn handle(v: &mut Vec<u64>, x: u64) -> u64 {\n    v.push(x);\n    v.len() as u64\n}\n",
    )
    .unwrap();
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "src/main.rs:9: small::handle: calls <alloc::vec::Vec<u64>>::push\n"
    );
}

#[test]
fn prints_its_version() {
    let run = noalloc(&fixture("small"), &["--version"]);
    assert_eq!(
        (run.code, run.stdout.as_str()),
        (
            0,
            concat!("cargo-noalloc ", env!("CARGO_PKG_VERSION"), "\n")
        ),
        "{}",
        run.stderr
    );
}

#[test]
fn an_unknown_option_cannot_run() {
    let run = noalloc(&fixture("small"), &["--frobnicate"]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(
        run.stderr.contains("unknown option --frobnicate"),
        "{}",
        run.stderr
    );
}
