# AGENTS.md

## Checks

`mise run ci` runs what CI runs: `cargo fmt --check`, clippy with `-D warnings`,
the tests under nextest, a check on the `rust-version` in `Cargo.toml`, and
`cargo package`. CI runs the tests on Linux (x86-64 and arm64), macOS, and
Windows.

## Rules

Clippy enforces most rules: see the `[lints]` table in `Cargo.toml` and
`clippy.toml`. Do not silence a lint with `#[allow]`; use
`#[expect(lint, reason = "...")]` and state why the rule does not apply.

These rules need judgment, so no lint checks them.

- **Never pass silently.** A missing allocation report is worse than a
  false one. When the build, the IR, or the standard library's object code
  is not what the check expects, stop with exit code 2 and a message that
  names what was missing, as `compile` in `src/lib.rs` does when it finds
  no allocator.
- **Keep the functional core pure.** `ir`, `objects`, `program`,
  `analysis`, `directives`, `allowlist`, `baseline`, `cli`, and `names`
  take data and return data. Only `build` and `lib.rs` run processes and
  touch the file system.
- **Print paths with `/`.** Output and baselines must read the same on every
  platform, so a baseline written on macOS still matches on Windows.
- **Keep branching in the parent function.** When a function nears 70
  lines, split it so the parent holds the control flow and leaf functions
  compute values.
- **Test through the command line for behavior a user sees.** The fixture
  crates in `tests/fixtures` pin what `cargo noalloc` prints for real
  compiler output. Unit tests on hand-written IR pin the parser and the
  analysis.
- **Names depend on the toolchain.** Symbol names, and so allowlists and
  baselines, follow the symbol mangling of the toolchain's standard
  library. When adding a built-in allowlist line, add the legacy-mangling
  form too.
