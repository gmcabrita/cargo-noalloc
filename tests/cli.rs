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
        // CI's Rust setup action exports `deny`, which fails scratch crates
        // that warn on purpose, such as an unused parameter.
        .env_remove("CARGO_BUILD_WARNINGS")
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
            "src/lib.rs:124: patterns::generic::<&str>: passes <alloc::string::String as core::fmt::Write>::write_fmt, which allocates",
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

fn write(dir: &Path, file: &str, text: &str) {
    let path = dir.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

#[test]
fn checks_a_cdylib() {
    let dir = scratch("cdylib");
    write(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"small\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\ncrate-type = [\"cdylib\"]\n\n[workspace]\n",
    );
    write(
        &dir,
        "src/lib.rs",
        "// noalloc:root\n#[unsafe(no_mangle)]\npub extern \"C\" fn grow(n: u64) -> usize {\n    let mut v = Vec::new();\n    v.push(n);\n    std::hint::black_box(&mut v).len()\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "src/lib.rs:5: grow: calls <alloc::vec::Vec<u64>>::push\n"
    );
}

#[test]
fn a_root_without_compiled_code_cannot_run() {
    let dir = scratch("uncompiled");
    write(
        &dir,
        "src/lib.rs",
        "// noalloc:root\npub fn generic<T: Clone>(v: &mut Vec<T>, x: T) {\n    v.push(x);\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(
        run.stderr
            .contains("src/lib.rs:2: this root has no compiled code"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_workspace_without_roots_cannot_run() {
    let dir = scratch("rootless");
    write(
        &dir,
        "src/lib.rs",
        "pub fn f(v: &mut Vec<u64>) {\n    v.push(1);\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(
        run.stderr.contains("no `// noalloc:root` functions found"),
        "{}",
        run.stderr
    );
}

#[test]
fn bad_inputs_stop_the_check_before_the_build() {
    let dir = scratch("inputs");
    write(&dir, "noalloc.txt", "# nothing yet\n");
    let run = noalloc(&dir, &["--baseline", "noalloc.txt", "--start"]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(run.stderr.contains("noalloc.txt exists"), "{}", run.stderr);

    write(&dir, "noalloc.txt", "src/lib.rs | f\n");
    let run = noalloc(&dir, &["--baseline", "noalloc.txt"]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(run.stderr.contains("noalloc.txt: line 1"), "{}", run.stderr);

    let run = noalloc(&dir, &["--allow", "missing.txt"]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(run.stderr.contains("missing.txt"), "{}", run.stderr);
    assert!(!dir.join("target").exists(), "built before checking inputs");
}

#[test]
fn a_dependency_outside_the_workspace_is_judged_as_a_whole() {
    let dir = scratch("external");
    let lib = dir.with_file_name("external-lib");
    if let Err(e) = std::fs::remove_dir_all(&lib) {
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
    }
    write(
        &lib,
        "Cargo.toml",
        "[package]\nname = \"lib\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write(
        &lib,
        "src/lib.rs",
        "#[inline(never)]\npub fn render(n: u64) -> String {\n    n.to_string()\n}\n",
    );
    write(
        &dir,
        "Cargo.toml",
        "[package]\nname = \"small\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nlib = { path = \"../external-lib\" }\n\n[workspace]\n",
    );
    write(
        &dir,
        "src/lib.rs",
        "// noalloc:root\npub fn handle(n: u64) -> usize {\n    lib::render(n).len()\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "src/lib.rs:3: small::handle: calls lib::render\n"
    );
}

#[test]
fn prune_keeps_the_allocations_that_remain() {
    let dir = scratch("prune");
    write(
        &dir,
        "src/lib.rs",
        "// noalloc:root\npub fn handle(v: &mut Vec<u64>, s: &mut String, x: u64) -> u64 {\n    v.push(x);\n    s.push('a');\n    v.iter().sum()\n}\n",
    );
    let run = noalloc(&dir, &["--baseline", "noalloc.txt", "--start"]);
    assert_eq!(run.code, 0, "{}", run.stderr);

    // One allocation fixed, one left, one new.
    write(
        &dir,
        "src/lib.rs",
        "// noalloc:root\npub fn handle(v: &mut Vec<u64>, s: &mut String, x: u64) -> u64 {\n    v.push(x);\n    v.reserve(4);\n    v.iter().sum()\n}\n",
    );
    let run = noalloc(&dir, &["--baseline", "noalloc.txt", "--prune"]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "src/lib.rs:4: small::handle: calls <alloc::vec::Vec<u64>>::reserve\n"
    );
    let baseline = std::fs::read_to_string(dir.join("noalloc.txt")).unwrap();
    assert!(baseline.contains("| v.push(x);"), "{baseline}");
    assert!(!baseline.contains("s.push('a')"), "{baseline}");
}

#[test]
fn report_lists_the_allowlist_lines_used() {
    let dir = scratch("allow-report");
    write(
        &dir,
        "allow.txt",
        "amortized: <alloc::vec::Vec<u64>>::push\n",
    );
    let run = noalloc(&dir, &["--allow", "allow.txt", "--report"]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert_eq!(run.stdout, "allowlist used: <alloc::vec::Vec<u64>>::push\n");
}

#[test]
fn a_stale_exemption_is_reported_on_its_comment() {
    let dir = scratch("stale-exemption");
    write(
        &dir,
        "src/lib.rs",
        "// noalloc:root\npub fn handle(v: &[u64]) -> u64 {\n    // noalloc:exempt startup: nothing here allocates\n    v.iter().sum()\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "src/lib.rs:3: exemption lets nothing through; delete it\n"
    );
}

/// A scratch crate whose `src/lib.rs` is `lib`.
fn scratch_lib(name: &str, lib: &str) -> PathBuf {
    let dir = scratch(name);
    write(&dir, "src/lib.rs", lib);
    dir
}

#[test]
fn a_function_that_loops_forever_is_checked_but_a_panic_is_not() {
    let dir = scratch_lib(
        "diverges",
        "// noalloc:root\npub fn serve(v: &mut Vec<u64>, bad: bool) {\n    if bad {\n        panic!(\"{}\", format!(\"bad {}\", v.len()));\n    }\n    run(v)\n}\n\n#[inline(never)]\nfn run(v: &mut Vec<u64>) -> ! {\n    loop {\n        v.push(1);\n        std::hint::black_box(&v);\n    }\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "src/lib.rs:12: small::run: calls <alloc::vec::Vec<u64>>::push\n"
    );
}

#[test]
fn a_workspace_global_allocator_still_counts_as_allocating() {
    let dir = scratch("global-allocator");
    std::fs::remove_file(dir.join("src/lib.rs")).unwrap();
    write(
        &dir,
        "src/main.rs",
        "use std::alloc::{GlobalAlloc, Layout, System};\n\nstruct Counting;\n\nunsafe impl GlobalAlloc for Counting {\n    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {\n        unsafe { System.alloc(layout) }\n    }\n    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {\n        unsafe { System.dealloc(ptr, layout) }\n    }\n}\n\n#[global_allocator]\nstatic A: Counting = Counting;\n\nfn main() {\n    let mut v = Vec::with_capacity(4);\n    println!(\"{}\", handle(&mut v, 3));\n}\n\n// noalloc:root\n#[inline(never)]\nfn handle(v: &mut Vec<u64>, x: u64) -> u64 {\n    v.push(x);\n    v.len() as u64\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "src/main.rs:25: small::handle: calls <alloc::vec::Vec<u64>>::push\n"
    );
}

#[test]
fn a_static_declared_in_one_crate_keeps_its_definition_in_another() {
    // The dependency's name decides which crate's IR is read first.
    for dep in ["aaa", "zzz"] {
        let dir = scratch(&format!("static-{dep}"));
        let lib = dir.with_file_name(format!("static-dep-{dep}"));
        if let Err(e) = std::fs::remove_dir_all(&lib) {
            assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
        }
        write(
            &lib,
            "Cargo.toml",
            &format!("[package]\nname = \"{dep}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        );
        write(
            &lib,
            "src/lib.rs",
            "#[inline(never)]\npub fn grow(v: &mut Vec<u64>) {\n    v.push(1);\n}\npub static TABLE: [fn(&mut Vec<u64>); 1] = [grow];\n#[inline(never)]\npub fn run(t: &[fn(&mut Vec<u64>); 1], v: &mut Vec<u64>) {\n    (t[0])(v)\n}\n",
        );
        write(
            &dir,
            "Cargo.toml",
            &format!(
                "[package]\nname = \"small\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n{dep} = {{ path = \"../static-dep-{dep}\" }}\n\n[workspace]\n"
            ),
        );
        write(
            &dir,
            "src/lib.rs",
            &format!(
                "// noalloc:root\npub fn handle(v: &mut Vec<u64>) {{\n    {dep}::run(&{dep}::TABLE, v);\n}}\n"
            ),
        );
        let run = noalloc(&dir, &[]);
        assert_eq!(run.code, 1, "{dep}: {}", run.stderr);
        assert_eq!(
            run.stdout,
            format!("src/lib.rs:3: small::handle: passes {dep}::grow, which allocates\n")
        );
    }
}

#[test]
fn an_async_root_checks_its_body() {
    let lib = |attribute: &str| {
        format!(
            "use std::future::Future;\nuse std::pin::pin;\nuse std::task::{{Context, Poll, Waker}};\n\n// noalloc:root\n{attribute}pub async fn handle(\n    v: &mut Vec<u64>,\n    x: u64,\n) -> u64 {{\n    v.push(x);\n    v.len() as u64\n}}\n\n#[inline(never)]\npub fn drive(v: &mut Vec<u64>) -> u64 {{\n    let mut cx = Context::from_waker(Waker::noop());\n    let mut fut = pin!(handle(v, 3));\n    loop {{\n        if let Poll::Ready(n) = fut.as_mut().poll(&mut cx) {{\n            return n;\n        }}\n    }}\n}}\n"
        )
    };
    for (name, attribute, line) in [("async", "", 10), ("async-never", "#[inline(never)]\n", 11)] {
        let dir = scratch_lib(name, &lib(attribute));
        let run = noalloc(&dir, &[]);
        assert_eq!(run.code, 1, "{name}: {}", run.stderr);
        assert!(
            run.stdout
                .starts_with(&format!("src/lib.rs:{line}: small::handle::")),
            "{name}: {}",
            run.stdout
        );
        assert!(
            run.stdout.contains("calls <alloc::vec::Vec<u64>>::push"),
            "{}",
            run.stdout
        );
    }
}

#[test]
fn a_generic_root_checks_its_inlined_instances_too() {
    let dir = scratch_lib(
        "generic-inlined",
        "pub trait Sink {\n    fn put(&self, v: &mut Vec<u64>);\n}\npub struct Grows;\npub struct Quiet;\nimpl Sink for Grows {\n    #[inline(always)]\n    fn put(&self, v: &mut Vec<u64>) {\n        v.push(1)\n    }\n}\nimpl Sink for Quiet {\n    #[inline(always)]\n    fn put(&self, v: &mut Vec<u64>) {\n        v[0] = 1\n    }\n}\n\n// noalloc:root\npub fn feed<S: Sink>(s: &S, v: &mut Vec<u64>) {\n    s.put(v);\n}\n\npub fn quiet_ptr() -> fn(&Quiet, &mut Vec<u64>) {\n    feed::<Quiet>\n}\n\npub fn uses_grows(v: &mut Vec<u64>) {\n    feed(&Grows, v)\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "src/lib.rs:9: <small::Grows as small::Sink>::put: calls <alloc::vec::Vec<u64>>::push\n"
    );
}

#[test]
fn a_plain_root_without_compiled_code_cannot_run() {
    let dir = scratch_lib(
        "cfg-out",
        "// noalloc:root\n#[cfg(any())]\npub fn gone(v: &mut Vec<u64>) {\n    v.push(1);\n}\n\n// noalloc:root\npub fn kept(v: &[u64]) -> u64 {\n    v.iter().sum()\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(
        run.stderr
            .contains("src/lib.rs:3: this root has no compiled code"),
        "{}",
        run.stderr
    );
}

#[test]
fn the_allowlist_never_hides_workspace_code() {
    let dir = scratch_lib(
        "allow-workspace",
        "#[inline(never)]\npub fn helper(v: &mut Vec<u64>) {\n    v.push(1);\n}\n\n// noalloc:root\npub fn handle(v: &mut Vec<u64>) {\n    helper(v);\n}\n",
    );
    write(&dir, "allow.txt", "measured: small::helper\n");
    let run = noalloc(&dir, &["--allow", "allow.txt"]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "src/lib.rs:3: small::helper: calls <alloc::vec::Vec<u64>>::push\n"
    );
}

/// The host's target triple.
fn host() -> String {
    let out = Command::new("rustc").arg("-vV").output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    text.lines()
        .find_map(|l| l.strip_prefix("host: "))
        .unwrap()
        .to_string()
}

#[test]
fn a_target_build_leaves_out_proc_macros_and_their_dependencies() {
    let dir = scratch("proc-macro");
    write(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\"]\nresolver = \"3\"\n",
    );
    std::fs::remove_dir_all(dir.join("src")).unwrap();
    write(
        &dir,
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\nmac = { path = \"../mac\" }\nhelper = { path = \"../helper\" }\n",
    );
    write(
        &dir,
        "app/src/lib.rs",
        "mac::nothing!();\n\n// noalloc:root\npub fn handle(v: &mut Vec<u64>) {\n    v.push(helper::one());\n}\n",
    );
    write(
        &dir,
        "mac/Cargo.toml",
        "[package]\nname = \"mac\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[lib]\nproc-macro = true\n[dependencies]\nhelper = { path = \"../helper\" }\n",
    );
    write(
        &dir,
        "mac/src/lib.rs",
        "use proc_macro::TokenStream;\n#[proc_macro]\npub fn nothing(_: TokenStream) -> TokenStream {\n    helper::text().parse().unwrap()\n}\n",
    );
    write(
        &dir,
        "helper/Cargo.toml",
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    );
    write(
        &dir,
        "helper/src/lib.rs",
        "pub fn text() -> String {\n    String::new()\n}\n\n#[inline(never)]\npub fn one() -> u64 {\n    1\n}\n",
    );
    let run = noalloc(&dir, &["--target", &host()]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "app/src/lib.rs:5: app::handle: calls <alloc::vec::Vec<u64>>::push\n"
    );
}

/// The files under `dir` whose names end with `suffix`.
fn files_ending(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.to_string_lossy().ends_with(suffix) {
                found.push(path);
            }
        }
    }
    found
}

#[test]
fn ir_that_a_build_did_not_write_stops_the_check() {
    let dir = scratch("tampered");
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    let build = target_dir(&dir).join("noalloc");
    let record = files_ending(&build, "small.noalloc")
        .into_iter()
        .chain(files_ending(&build, ".noalloc").into_iter().filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("small-"))
        }))
        .next()
        .unwrap();

    // A target the toolchain has no standard library for: std is read for
    // the target the build recorded.
    let text = std::fs::read_to_string(&record).unwrap();
    let rest = text.split_once('\n').unwrap().1;
    std::fs::write(&record, format!("target no-such-target\n{rest}")).unwrap();
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(run.stderr.contains("no-such-target"), "{}", run.stderr);

    std::fs::write(&record, text).unwrap();
    for ir in files_ending(&build, ".ll") {
        std::fs::remove_file(ir).unwrap();
    }
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(
        run.stderr
            .contains("found no complete LLVM IR for crate `small`"),
        "{}",
        run.stderr
    );

    std::fs::remove_file(&record).unwrap();
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 2, "{}", run.stdout);
}

#[test]
fn a_root_inlined_before_an_exit_is_checked_as_it_returns() {
    let dir = scratch("inlined-exit");
    std::fs::remove_file(dir.join("src/lib.rs")).unwrap();
    write(
        &dir,
        "src/main.rs",
        "struct State {\n    items: Vec<u64>,\n}\n\n// noalloc:root\nfn run(state: &mut State, n: u64) {\n    state.items.push(n);\n    state.items.push(n + 1);\n}\n\nfn main() {\n    let mut state = State { items: Vec::new() };\n    let n = std::env::args().count() as u64;\n    run(&mut state, n);\n    std::process::exit(state.items.len() as i32);\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "src/main.rs:7: small::run: calls <alloc::vec::Vec<u64>>::push\nsrc/main.rs:8: small::run: calls <alloc::vec::Vec<u64>>::push\n"
    );
}

#[test]
fn a_workspace_function_that_returns_into_a_panic_is_checked() {
    let dir = scratch_lib(
        "serve-then-panic",
        "use std::convert::Infallible;\n\n#[inline(never)]\nfn serve(queue: &mut Vec<u64>, next: &mut dyn FnMut() -> Option<u64>) -> Result<Infallible, u32> {\n    loop {\n        let Some(job) = next() else { return Err(7) };\n        queue.push(job);\n    }\n}\n\n// noalloc:root\npub fn run(queue: &mut Vec<u64>, next: &mut dyn FnMut() -> Option<u64>) {\n    let Err(code) = serve(queue, next);\n    panic!(\"server stopped: {code}\");\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert!(
        run.stdout
            .contains("src/lib.rs:7: small::serve: calls <alloc::vec::Vec<u64>>::push"),
        "{}",
        run.stdout
    );
}

#[test]
fn an_async_root_finds_its_body_through_any_signature() {
    let lib = |signature: &str, call: &str| {
        format!(
            "use std::future::Future;\nuse std::pin::pin;\nuse std::task::{{Context, Poll, Waker}};\n\npub struct Wrap<const N: usize>(pub [u64; N]);\n\n// noalloc:root\n#[inline(never)]\n{signature} {{\n    v.push(1);\n    1\n}}\n\n#[inline(never)]\npub fn drive(v: &mut Vec<u64>) -> u64 {{\n    let mut cx = Context::from_waker(Waker::noop());\n    let mut fut = pin!({call});\n    loop {{\n        if let Poll::Ready(n) = fut.as_mut().poll(&mut cx) {{\n            return n;\n        }}\n    }}\n}}\n"
        )
    };
    let cases = [
        (
            "async-generic",
            "pub async fn handle<T>(\n    v: &mut Vec<u64>,\n    _t: T,\n) -> u64",
            "handle(v, 3u8)",
        ),
        (
            "async-braces",
            "pub async fn handle(\n    v: &mut Vec<u64>,\n    _w: Wrap<{ 2 + 2 }>,\n) -> u64",
            "handle(v, Wrap([0; 4]))",
        ),
        (
            "async-raw",
            "pub async fn r#try(\n    v: &mut Vec<u64>,\n) -> u64",
            "r#try(v)",
        ),
    ];
    for (name, signature, call) in cases {
        let dir = scratch_lib(name, &lib(signature, call));
        let run = noalloc(&dir, &[]);
        assert_eq!(run.code, 1, "{name}: {}", run.stderr);
        assert!(
            run.stdout.contains("calls <alloc::vec::Vec<u64>>::push"),
            "{name}: {}",
            run.stdout
        );
    }
}

#[test]
fn an_async_root_that_is_never_polled_cannot_run() {
    let dir = scratch_lib(
        "async-unpolled",
        "// noalloc:root\n#[inline(never)]\npub async fn handle(v: &mut Vec<u64>) -> u64 {\n    v.push(1);\n    1\n}\n",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 2, "{}", run.stdout);
    assert!(
        run.stderr
            .contains("src/lib.rs:3: this root has no compiled code"),
        "{}",
        run.stderr
    );
}

#[test]
fn a_truncated_ir_file_or_record_stops_the_check() {
    let dir = scratch("truncated");
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    let build = target_dir(&dir).join("noalloc");
    let ir = files_ending(&build, ".ll")
        .into_iter()
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("small"))
        })
        .unwrap();
    let text = std::fs::read_to_string(&ir).unwrap();
    std::fs::write(&ir, &text[..text.len() / 2]).unwrap();
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 2, "{}", run.stdout);

    std::fs::write(&ir, &text).unwrap();
    let record = files_ending(&build, ".noalloc")
        .into_iter()
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("small"))
        })
        .unwrap();
    let listed = std::fs::read_to_string(&record).unwrap();
    let without_last: String = listed
        .lines()
        .take(listed.lines().count() - 1)
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(&record, without_last).unwrap();
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 2, "{}", run.stdout);
}

/// A binary with `allocator` as its global allocator and `handle` as its
/// root.
fn allocator_binary(name: &str, allocator: &str, handle: &str) -> PathBuf {
    let dir = scratch(name);
    std::fs::remove_file(dir.join("src/lib.rs")).unwrap();
    write(
        &dir,
        "src/main.rs",
        &format!(
            "{allocator}\n\nfn main() {{\n    println!(\"{{}}\", handle(std::env::args().count() as u64));\n}}\n\n// noalloc:root\n#[inline(never)]\n{handle}\n"
        ),
    );
    dir
}

#[test]
fn an_allocator_inlined_without_calls_still_allocates() {
    let dir = allocator_binary(
        "bump-allocator",
        "use std::alloc::{GlobalAlloc, Layout};\nuse std::sync::atomic::{AtomicUsize, Ordering};\n\nstruct Bump;\nstatic NEXT: AtomicUsize = AtomicUsize::new(0);\nstatic mut HEAP: [u8; 4096] = [0; 4096];\n\nunsafe impl GlobalAlloc for Bump {\n    #[inline]\n    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {\n        let at = NEXT.fetch_add(layout.size().next_multiple_of(16), Ordering::Relaxed);\n        unsafe { (&raw mut HEAP).cast::<u8>().add(at) }\n    }\n    unsafe fn dealloc(&self, _: *mut u8, _: Layout) {}\n}\n\n#[global_allocator]\nstatic A: Bump = Bump;",
        "fn handle(n: u64) -> u64 {\n    let b = std::hint::black_box(Box::new(n));\n    *b\n}",
    );
    let run = noalloc(&dir, &[]);
    assert_eq!(run.code, 1, "{}", run.stderr);
    assert!(
        run.stdout.starts_with("src/main.rs:27: small::handle:"),
        "{}",
        run.stdout
    );
}

#[test]
fn the_allowlist_works_with_an_inlined_allocator() {
    let dir = allocator_binary(
        "allow-with-allocator",
        "#[global_allocator]\nstatic A: std::alloc::System = std::alloc::System;",
        "fn handle(n: u64) -> u64 {\n    let b = std::hint::black_box(Box::new(n));\n    *b\n}",
    );
    write(
        &dir,
        "allow.txt",
        "measured: <alloc::boxed::Box<u64>>::new\n",
    );
    let run = noalloc(&dir, &["--allow", "allow.txt"]);
    assert_eq!((run.code, run.stdout.as_str()), (0, ""), "{}", run.stderr);
}
