# Changelog

## 0.1.0 (unreleased)

The first release: a port to Rust of the checker of
[noalloc](https://github.com/theconsensuslabs/noalloc).

- `// noalloc:root` and `// noalloc:exempt <reason>` directives.
- Checks the LLVM IR of the workspace and its dependencies and the object
  code of the standard library, after inlining and optimization.
- `--report`, `--allow` allowlists, and `--baseline` with `--start` and
  `--prune`.
- Exit codes: 0 when nothing allocates, 1 when something does, and 2 when
  the check cannot run.
