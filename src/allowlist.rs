//! Functions outside the workspace to take as allocating nothing, though
//! their code shows a way to the allocator.
//!
//! Each line is `kind: function`, where the function is a demangled path
//! without its hash, such as `std::sync::Mutex::lock`, or a prefix of one
//! ending in `*`. The kind says why the function can be trusted:
//!
//! - `amortized`: it allocates only to grow memory that is kept and reused.
//! - `measured`: a test that calls it counts no allocation.
//! - `debug` or `profiling`: it allocates only on a path that runs to debug
//!   or profile.
//! - `error`: it allocates only to build an error, which ends the request.
//!   The check cannot see whether a caller drops the error and goes on.

use crate::hash::FxHashSet;

const KINDS: &[&str] = &["amortized", "measured", "debug", "profiling", "error"];

#[derive(Debug, Default)]
pub struct Allowlist {
    exact: FxHashSet<String>,
    prefixes: Vec<String>,
}

impl Allowlist {
    pub fn add(&mut self, text: &str) -> Result<(), (usize, String)> {
        for (i, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((kind, name)) = line.split_once(':').filter(|(k, _)| !k.contains('<')) else {
                return Err((i + 1, "want `kind: function`".into()));
            };
            if !KINDS.contains(&kind.trim()) {
                return Err((
                    i + 1,
                    format!(
                        "unknown kind {:?}; want one of {}",
                        kind.trim(),
                        KINDS.join(", ")
                    ),
                ));
            }
            let name = name.trim();
            match name.strip_suffix('*') {
                Some(prefix) => self.prefixes.push(prefix.to_string()),
                None => {
                    self.exact.insert(name.to_string());
                }
            }
        }
        Ok(())
    }

    pub fn allows(&self, name: &str) -> bool {
        self.exact.contains(name) || self.prefixes.iter().any(|p| name.starts_with(p.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_exact_names_and_prefixes() {
        let mut list = Allowlist::default();
        list.add("# comment\nmeasured: core::fmt::write\namortized: <std::sync::Mutex<*\n")
            .unwrap();
        assert!(list.allows("core::fmt::write"));
        assert!(!list.allows("core::fmt::write_str"));
        assert!(list.allows("<std::sync::Mutex<u8>>::lock"));
    }

    #[test]
    fn accepts_every_kind_and_skips_blank_lines() {
        let mut list = Allowlist::default();
        list.add("\n  amortized: a\nmeasured: b\n\ndebug: c\nprofiling: d\n  error: e::*  \n")
            .unwrap();
        for name in ["a", "b", "c", "d", "e::f"] {
            assert!(list.allows(name), "{name}");
        }
        assert!(!list.allows("e"));
    }

    #[test]
    fn tells_an_unknown_kind_from_a_line_without_one() {
        let unknown = Allowlist::default().add("trusted: f").unwrap_err();
        assert_eq!(unknown.0, 1);
        assert!(
            unknown.1.contains("unknown kind \"trusted\""),
            "{}",
            unknown.1
        );
        // A demangled path holds `:`s, but never before its first `<`.
        let bare = Allowlist::default().add("\n<a as b>::c").unwrap_err();
        assert_eq!(bare.0, 2);
        assert!(bare.1.contains("want `kind: function`"), "{}", bare.1);
    }

    #[test]
    fn the_built_in_list_parses() {
        let mut list = Allowlist::default();
        list.add(include_str!("../allow.txt")).unwrap();
        assert!(list.allows("<std::sys::sync::once_box::OnceBox<std::sys::pal::unix::sync::mutex::Mutex>>::initialize"));
        assert!(list.allows("std::sys::sync::once_box::OnceBox<T>::get_or_init"));
    }
}
