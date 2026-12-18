# cargo-noalloc

A port to Rust of [noalloc](https://github.com/theconsensuslabs/noalloc),
which checks that Go functions do not allocate on the heap.

It's one thing to write code that doesn't allocate on the heap. It's
another to keep it that way as the code changes. With `cargo noalloc`
you mark functions that should not allocate, and it checks the whole call
tree of each one, through your dependencies and the standard library,
down to the allocator.

```
cargo install --locked --git https://github.com/gmcabrita/cargo-noalloc
```

It builds with Rust 1.88 or later and runs on stable Rust. CI runs its
tests on Linux (x86-64 and arm64), macOS, and Windows.

Mark a function with `// noalloc:root` and run `cargo noalloc` in its
workspace:

```rust
use std::fmt::Write;
// noalloc:root
pub fn add(counts: &mut Vec<u64>, label: &mut String, n: u64) -> u64 {
    counts.push(n);
    write!(label, "{n}").unwrap();
    counts.iter().sum()
}
```

```
$ cargo noalloc
src/lib.rs:4: demo::add: calls <alloc::vec::Vec<u64>>::push
src/lib.rs:5: demo::add: passes <alloc::string::String as core::fmt::Write>::write_fmt, which allocates
```

`cargo noalloc` exits 1 when it finds an allocation and 2 when it can't
run. It allows allocations on a path that can only end in a panic or an
abort.

## Directives

- `// noalloc:root` before a function checks it and everything it calls.
  Attributes and doc comments may sit between the two.
- `// noalloc:exempt <reason>` exempts the line it ends, and everything
  that line calls. On a line by itself it applies to the next line of
  code.

An exemption that the check reaches but that lets nothing through fails the
check, so stale exemptions get deleted. `--report` lists what each exemption
lets through.

## How it works

`cargo noalloc` checks the code the compiler produces, not the source. It
builds the workspace in release mode, in its own directory under `target`,
and has rustc write each crate's LLVM IR as well. That is the code after
inlining and optimization, so an allocation LLVM removes, such as a
`Box` that never escapes, is not reported. And an allocation hidden inside
an inlined call still is, on the line that made the call.

```mermaid
flowchart LR
    cargo["cargo build<br/>(rustc wrapper adds<br/>--emit=llvm-ir)"] --> ir["LLVM IR of every crate:<br/>calls, references,<br/>inlined source frames"]
    sysroot["std rlibs<br/>(precompiled)"] --> obj["object files:<br/>relocations"]
    ir --> graph["one call graph"]
    obj --> graph
    src["// noalloc: comments"] --> roots["roots and<br/>exemptions"]
    graph --> check["walk from each root;<br/>skip panic-only paths"]
    roots --> check
    check --> out["file:line: function: reason"]
```

- Code in the workspace is checked line by line. Each call carries the
  source frames it was inlined through, so a call is reported on the
  innermost workspace line, under the function that line belongs to,
  including closures inlined into iterator adapters.
- Code outside the workspace is judged as a whole: a call to it is
  reported when anything it can reach calls `__rust_alloc`,
  `__rust_alloc_zeroed`, `__rust_realloc`, or C's `malloc` family. Your
  dependencies are read from their IR. The standard library comes
  precompiled, so it is read from the relocations of its object files.
- A call is skipped when every path from it ends in a panic or abort:
  in unwinding, or in a call to a function that diverges, which is one
  whose every path does the same. The standard library's panic and abort
  functions diverge; a `-> !` that only a declaration states, or a
  function that loops forever, such as an event loop, does not. So
  `assert!(x, "{}", format!(..))`, `expect`, and index checks pass. A
  workspace function called on the way to a panic is still checked unless
  it always panics itself: it may run for long before it returns, as a
  server loop that returns only to fail does. Library code on that path,
  such as formatting the message, is taken to be part of the panic.
- Passing a function or vtable counts as calling it. Writing into a
  `String` through `write!` passes `String`'s `fmt::Write` vtable, whose
  methods grow the string, so it is reported.
- A root is checked through each instance the workspace compiles and
  each copy rustc inlined into other functions, so a generic root is
  checked for every type it is used with. An `async fn` root is checked
  through its state machine, which rustc compiles only where the future is
  polled; without one, the check stops with an error.
- A `#[global_allocator]` in the workspace is the allocator: what reaches
  it is reported where it was called, not inside the allocator, even where
  LLVM inlined it. An allocator whose code LLVM folds away entirely, as one
  that only computes an address, leaves nothing to see.

`--report` prints the call path behind each finding:

```
src/lib.rs:4: demo::add: calls <alloc::vec::Vec<u64>>::push
    because <alloc::vec::Vec<u64>>::push > <alloc::vec::Vec<u64>>::push_mut > <alloc::raw_vec::RawVec<u64>>::grow_one > <alloc::raw_vec::RawVecInner>::finish_grow > __rustc::__rust_realloc
```

## Allowlists

An allowlist names functions outside your workspace to take as allocating
nothing, though their code shows a way to the allocator. Pass one with
`--allow <file>`. Each line is `kind: function`, with the function as
`--report` prints it. A trailing `*` matches any name that starts with the
rest:

```
error: <serde_json::error::Error>::syntax
error: <serde_json::error::Error as serde_core::de::Error>::*
measured: <regex::regex::string::Regex>::is_match
```

The kind says why the function can be trusted:

- `amortized`: it allocates only to grow memory that is kept and reused.
- `measured`: a test that calls it counts no allocation.
- `debug` or `profiling`: it allocates only on a path that runs to debug or
  profile.
- `error`: it allocates only to build an error that ends the request.

The built-in list, [allow.txt](allow.txt), allows the box that std puts a
pthread mutex, condition variable, or reader-writer lock in the first time
one is used on macOS and the BSDs. An allowed function also covers calls the
compiler inlined it into. `--report` lists the allowlist lines a check relied
on.

## Code that already allocates

To add `cargo noalloc` to code that already allocates, start a baseline and
check against it:

```
cargo noalloc --baseline noalloc.txt --start
cargo noalloc --baseline noalloc.txt
```

The second command fails on any allocation the baseline doesn't list, and on
a listed allocation you've since removed, until you run `--prune`. A
baseline line holds the file, the function, the reasons, and the line's
code, but not its line number. So editing code above a listed line keeps it
listed, while editing the line itself makes it a new allocation.

## Options

```
cargo noalloc [options] [-- <cargo build args>]

  --manifest-path <path>  The Cargo.toml of the workspace to check
  --profile <name>        The cargo profile to build with [default: release]
  --target <triple>       The target to build for [default: the host]
  -p, --package <spec>    A package to build (repeatable)
  --features <list>       Features to enable
  --all-features          Enable every feature
  --no-default-features   Disable the default features
  --allow <file>          An allowlist file (repeatable)
  --report                Print the call path behind each finding, what each
                          exemption lets through, and the allowlist lines used
  --baseline <file>       Fail only on allocations the file does not list, and
                          on listed ones that are gone
  --start                 Write the baseline from what is found now
  --prune                 Delete the baseline lines that no longer allocate
  -h, --help              Print the help
  -V, --version           Print the version
```

File paths in the output and in baselines are relative to the workspace
root and use `/` on every platform.

## Caveats

### What it builds

The check builds with the profile's optimization level, line tables for debug
info, and no LTO, since rustc's IR is not what runs after LTO. Asking rustc
for IR makes it use one codegen unit unless the profile sets
`codegen-units`, so inlining can differ from the normal build's. The check
only sees that one build: your target, features, and the inlining LLVM
chose for it. Cross-crate inlining with LTO can remove allocations the check
still reports.

It builds through its own `RUSTC_WRAPPER`, so a wrapper you set, such as
`sccache`, is not used for this build. The wrapper records each compile's
IR files, so a tool that restores a crate from a cache without running
rustc, or a file that goes missing, stops the check with an error that
names the crate. The standard library is read for the
target the build compiled for, including one set by `build.target` in
`.cargo/config.toml`; a build for more than one target stops with an error.

Every root must have compiled code: a function rustc never emitted, such as
one behind a disabled `cfg`, a generic function nothing in the workspace
calls, or an `#[inline]` function, stops the check with an error rather
than pass unchecked. A workspace with no roots stops it too.

### Calls it cannot follow

A call through a function pointer or a `dyn Trait` is reported as a `call
with no known callee` when it's in your workspace. Exempt the line, or call
a concrete type. In code outside your workspace such calls cannot be seen:

- The standard library is read from object code, where a call through a
  pointer leaves no relocation.
- In a dependency's IR, an indirect call is not followed.

This leaves a gap: a `dyn Trait` value made outside the call tree of a root,
and called from library code, is not checked. One made inside it is, since
making it passes its vtable.

Code without Rust symbols, such as a C library, is taken to allocate only
through `malloc` and its family. A Rust function whose code the check cannot
find is taken to allocate, and the call path ends in `(no code found)`.
Inline assembly is not followed, apart from the symbols it names.

### Error paths

The Go version allows allocations on a path that returns an error up to the
root. Rust's IR doesn't show which variant of a `Result` a function returns,
so this port does not. Allow a library's error constructors with the
`error` kind, and exempt your own error lines with a reason:

```rust
return Err(Error::new(kind)); // noalloc:exempt error: ends the request
```

### Code no root reaches

Only code that a root reaches is checked, so mark every entry point with
`// noalloc:root`.

### First-use setup

The Go version allows a branch that finds a field nil and sets it. This port
reports lazy initialization, such as a `OnceLock` filled on first use,
unless you exempt or allowlist it.

### Names follow the toolchain

Function names in the output, in allowlists, and in baselines are those of
the toolchain's symbols. A standard library built with legacy symbol
mangling names generic functions without their type arguments, such as
`alloc::vec::Vec<T,A>::push` for `<alloc::vec::Vec<u64>>::push`. And the
standard library's internals change between releases. So check allowlists
and baselines again when you change toolchains.

## Differences from the Go version

This port ships the checker. It does not include the Go version's
`bounded` containers, JSON encoder and decoder, `fmt`, or escapers. Rust
has crates for most of them, such as `heapless`, `arrayvec`, and
`serde-json-core`.

The Go version reads the compiler's escape analysis and builds SSA from
source. Rust gives the IR after optimization, which every allocation goes
through as a call to an allocator shim, so this port reads that. These Go
features have no counterpart here:

- `//noalloc:fixed`, `//noalloc:append`, and `//noalloc:bounded`, and
  `-scratch`. Their job is judging whether an `append` can grow a slice. In
  Rust's IR a growth is a call that LLVM removes when it proves the capacity
  suffices.
- Allowing error paths and first-use setup, covered above.
- `-source`, `-equivalents`, `-restate`, `-exemptions`, `-kinds`, and
  `-line-only`.
- The cross-check against compiled code. Reading the IR is already a check
  of the compiled code.

## License

BSD 3-Clause. See [LICENSE](LICENSE).
