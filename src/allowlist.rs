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

use std::path::PathBuf;

const KINDS: &[&str] = &["amortized", "measured", "debug", "profiling", "error"];

#[derive(Debug, Default)]
pub struct Allowlist {
    exact: std::collections::HashSet<String>,
    prefixes: Vec<String>,
}

impl Allowlist {
    pub fn load(&mut self, files: &[PathBuf]) -> Result<(), String> {
        for file in files {
            let text =
                std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
            self.add(&text)
                .map_err(|(line, e)| format!("{}:{line}: {e}", file.display()))?;
        }
        Ok(())
    }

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
    fn rejects_unknown_kinds_and_bare_names() {
        assert_eq!(Allowlist::default().add("trusted: f").unwrap_err().0, 1);
        assert_eq!(Allowlist::default().add("\n<a as b>::c").unwrap_err().0, 2);
    }
}
