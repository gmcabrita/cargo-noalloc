# AGENTS.md

## Checks

`mise run ci` runs what CI runs: `cargo fmt --check`, clippy with `-D warnings`,
the ast-grep rules in `.config/ast-grep`, the tests under nextest, a check on the `rust-version` in `Cargo.toml`, and
`cargo package`. CI runs the tests on Linux (x86-64 and arm64), macOS, and
Windows.

## Releases

A pull request that changes what users see adds its entry under
`## Unreleased` at the top of `CHANGELOG.md`, and adds that heading when
the last release took it.

`mise run release [patch|minor|major]` releases from a clean `main` that
matches `origin/main`. It dates the `## Unreleased` heading, bumps the
version, runs `mise run ci`, then commits, tags `vX.Y.Z`, and pushes both.
The tag starts `.github/workflows/release.yml`, which runs CI on the tagged
commit, publishes to crates.io through trusted publishing, and creates the
GitHub release from the changelog entry.

## Rules

Clippy enforces most rules: see the `[lints]` table in `Cargo.toml` and
`clippy.toml`. ast-grep enforces a few more, in `.config/ast-grep/rules`,
each with tests in `.config/ast-grep/rule-tests`. Do not silence a lint with `#[allow]`; use
`#[expect(lint, reason = "...")]` and state why the rule does not apply.
To suppress an ast-grep finding, put `// ast-grep-ignore: <rule-id>` on the
line before it, under a comment that says why. Rules that skip test code
recognize it with `.config/ast-grep/utils/in-test-code.yml`.

These rules need judgment, so no lint checks them.

- **Never pass silently.** A missing allocation report is worse than a
  false one. When the build, the IR, or the standard library's object code
  is not what the check expects, stop with exit code 2 and a message that
  names what was missing, as `compile` in `src/lib.rs` does when it finds
  no allocator and `build::build` does for a crate without IR. When code
  cannot be read, take it to allocate, as a missing Rust function does.
- **Keep the functional core pure.** `ir`, `cfg`, `objects`, `program`,
  `analysis`, `directives`, `allowlist`, `baseline`, `cli`, `names`, and
  `hash` take data and return data. Only `build`, `wrapper`, `paths`,
  `report`, and `lib.rs` run processes, read files, or write output.
- **Bound every loop that follows data.** A walk along metadata or a call
  path stops at a named limit, such as `INLINE_DEPTH_MAX` in
  `src/ir/metadata.rs` and `PATH_STEPS_MAX` in `src/analysis.rs`, so
  malformed input cannot hang the check. A fixpoint loop must mark one more
  item on each pass.
- **Assert invariants with `debug_assert!`.** Assert what a function
  relies on and what it promises when the check is cheap: that ranges fit
  the lists they index, that results come back in the order given. Prefer
  a type that cannot hold the invalid state, such as `program::Target` over
  an optional node and a flag.
- **Avoid allocations on the paths that scale with the IR.** The IR of a
  workspace runs to hundreds of megabytes. Borrow from the text, reuse
  scratch buffers across functions and files, intern names once per module,
  and keep symbols mangled until they are shown. Measure with
  `samply record` on a workspace with real dependencies before and after a
  change to parsing, linking, or analysis.
- **Never print from worker threads.** `main` holds the stderr lock for the
  whole run, so `eprintln!` on another thread blocks forever. Return errors
  instead.
- **Print paths with `/`.** Output and baselines must read the same on every
  platform, so a baseline written on macOS still matches on Windows.
- **Keep branching in the parent function.** When a function nears 70
  lines, split it so the parent holds the control flow and leaf functions
  compute values.
- **State properties where they hold.** A parser takes any input without
  panicking, a fast path agrees with a slow one, a write reads back: say
  so with a `proptest!` next to the example tests.
- **Test through the command line for behavior a user sees.** The fixture
  crates in `tests/fixtures` and the scratch crates in `tests/cli.rs` pin
  what `cargo noalloc` prints for real compiler output. Unit tests on
  hand-written IR and object files pin the parser, the linker, and the
  analysis.
- **Names depend on the toolchain.** Symbol names, and so allowlists and
  baselines, follow the symbol mangling of the toolchain's standard
  library. When adding a built-in allowlist line, add the legacy-mangling
  form too.
