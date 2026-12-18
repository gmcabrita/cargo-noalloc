//! Symbol names: how they read to a person, and what kind of code they name.

/// The demangled path of a Rust symbol without its hash; other symbols as
/// they are.
pub fn display(symbol: &str) -> String {
    let mut out = String::new();
    display_into(&mut out, symbol);
    out
}

/// Writes [`display`]'s name to `out`, after what it holds.
pub fn display_into(out: &mut String, symbol: &str) {
    use std::fmt::Write;
    match rustc_demangle::try_demangle(symbol) {
        // Writing to a String cannot fail.
        Ok(d) => write!(out, "{d:#}").unwrap_or_default(),
        Err(_) => out.push_str(symbol),
    }
}

pub fn is_rust(symbol: &str) -> bool {
    rustc_demangle::try_demangle(symbol).is_ok()
}

/// The allocator entry points every heap allocation goes through: the
/// shims rustc generates for the global allocator, and C's allocator for
/// code that calls it directly.
pub fn is_allocator(display: &str) -> bool {
    let last = display.rsplit("::").next().unwrap_or(display);
    matches!(
        last,
        "__rust_alloc"
            | "__rust_alloc_zeroed"
            | "__rust_realloc"
            | "malloc"
            | "calloc"
            | "realloc"
            | "reallocf"
            | "posix_memalign"
            | "aligned_alloc"
            | "memalign"
            | "valloc"
            | "strdup"
            | "strndup"
    ) && (display == last || display.starts_with("__rustc::"))
}

/// The shims rustc generates for the global allocator. Every build's
/// standard library calls them, unlike C's allocator, which it also calls.
pub fn is_rust_allocator(display: &str) -> bool {
    is_allocator(display)
        && display
            .rsplit("::")
            .next()
            .is_some_and(|l| l.starts_with("__rust_"))
}

/// Allocator shims rustc generates at link time that never allocate, so
/// that their missing code is not taken for code noalloc failed to find.
pub fn is_inert_shim(display: &str) -> bool {
    let last = display.rsplit("::").next().unwrap_or(display);
    matches!(
        last,
        "__rust_dealloc"
            | "__rust_no_alloc_shim_is_unstable_v2"
            | "__rust_no_alloc_shim_is_unstable"
    )
}

/// Functions of the standard library that never return because they start
/// a panic or abort. Code that only runs on the way to one is not checked:
/// a panic ends the request whatever it allocates. Precompiled code has no
/// `noreturn` attribute to show this, so it goes by name.
pub fn is_divergent(display: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "core::panicking::",
        "std::panicking::begin_panic",
        "std::panicking::rust_panic",
        "std::panicking::panic_",
        "std::panicking::default_hook",
        "std::panic::resume_unwind",
        "std::process::abort",
        "std::process::exit",
        "std::sys::abort_internal",
        "alloc::alloc::handle_alloc_error",
        "alloc::raw_vec::handle_error",
        "alloc::raw_vec::capacity_overflow",
        "core::option::expect_failed",
        "core::option::unwrap_failed",
        "core::result::unwrap_failed",
        "core::cell::panic_",
        "core::str::slice_error_fail",
        "core::slice::index::",
        "core::intrinsics::abort",
        "core::hint::unreachable_unchecked",
    ];
    const EXACT: &[&str] = &[
        "rust_begin_unwind",
        "rust_panic",
        "__rust_start_panic",
        "__rust_alloc_error_handler",
        "_Unwind_Resume",
        "abort",
        "__rustc::rust_begin_unwind",
        "__rustc::__rust_start_panic",
        "__rustc::__rust_alloc_error_handler",
        "__rustc::rust_panic",
    ];
    let display = display.trim_start_matches('<');
    if EXACT.contains(&display) || PREFIXES.iter().any(|p| display.starts_with(p)) {
        return true;
    }
    // The naming patterns of the standard library's panic helpers. Code
    // outside it that fits them may well return.
    let in_std = ["core::", "alloc::", "std::"]
        .iter()
        .any(|p| display.starts_with(p));
    let last = display.rsplit("::").next().unwrap_or(display);
    in_std
        && (last.ends_with("_fail")
            || last.ends_with("_failed")
            || (last == "fail" && display.starts_with("std::sys::"))
            || display.contains("::abort_internal"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_v0_and_legacy_names_without_hashes() {
        assert_eq!(display("_RNvCsaN7OEAsc0jW_4demo5clean"), "demo::clean");
        assert_eq!(display("_ZN4demo4root17h0123456789abcdefE"), "demo::root");
        assert_eq!(display("malloc"), "malloc");
    }

    #[test]
    fn knows_the_allocator_shims() {
        assert!(is_allocator(&display(
            "_RNvCs6dWlJzLIJ2Z_7___rustc12___rust_alloc"
        )));
        assert!(is_allocator(&display(
            "_RNvCs6dWlJzLIJ2Z_7___rustc14___rust_realloc"
        )));
        assert!(is_allocator("malloc"));
        assert!(!is_rust_allocator("malloc"));
        assert!(is_rust_allocator(&display(
            "_RNvCs6dWlJzLIJ2Z_7___rustc12___rust_alloc"
        )));
        assert!(!is_allocator(&display(
            "_RNvCs6dWlJzLIJ2Z_7___rustc14___rust_dealloc"
        )));
        assert!(!is_allocator("my_crate::malloc"));
        assert!(is_inert_shim(&display(
            "_RNvCs6dWlJzLIJ2Z_7___rustc14___rust_dealloc"
        )));
    }

    #[test]
    fn knows_panic_entry_points() {
        assert!(is_divergent("core::panicking::panic_fmt"));
        assert!(is_divergent("core::result::unwrap_failed"));
        assert!(is_divergent("core::slice::index::slice_end_index_len_fail"));
        assert!(is_divergent(
            "std::sys::pal::unix::sync::mutex::Mutex::lock::fail"
        ));
        assert!(!is_divergent("core::fmt::write"));
        assert!(!is_divergent("my_crate::fail"));
        assert!(!is_divergent("my_crate::parse_failed"));
        assert!(!is_divergent("c_function_failed"));
        assert!(is_divergent("<core::cell::BorrowError>::borrow_fail"));
        assert!(!is_divergent("std::panicking::set_hook"));
    }
}
