//! The `// noalloc:` comments in a source file.
//!
//! - `// noalloc:root` before a function checks it and everything it calls.
//! - `// noalloc:exempt <reason>` exempts the line it ends, and everything
//!   that line calls. On a line by itself it applies to the next line.

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Directives {
    pub roots: Vec<Root>,
    pub exemptions: Vec<Exemption>,
    pub errors: Vec<(u32, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Root {
    /// The line of the function's signature.
    pub line: u32,
    /// The function has type parameters of its own, or of an enclosing
    /// `impl` or trait, so only its instances have code.
    pub generic: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exemption {
    /// The line exempted.
    pub line: u32,
    /// The line of the comment.
    pub comment: u32,
    pub reason: String,
}

pub fn parse(source: &str) -> Directives {
    let lines: Vec<&str> = source.lines().collect();
    let mut d = Directives::default();
    for (i, line) in lines.iter().enumerate() {
        let number = line_number(i);
        let Some((code, directive)) = directive(line) else {
            continue;
        };
        let standalone = code.trim().is_empty();
        let (word, rest) = directive
            .split_once(char::is_whitespace)
            .unwrap_or((directive, ""));
        match word {
            "root" => {
                if !standalone {
                    d.errors.push((
                        number,
                        "noalloc:root must be on its own line before a function".into(),
                    ));
                    continue;
                }
                match item_line(&lines, i + 1) {
                    Some(j) if is_fn(lines[j]) => d.roots.push(Root {
                        line: line_number(j),
                        generic: is_generic(&lines, j),
                    }),
                    _ => d
                        .errors
                        .push((number, "noalloc:root must come before a function".into())),
                }
            }
            "exempt" => {
                let reason = rest.trim();
                if reason.is_empty() {
                    d.errors
                        .push((number, "noalloc:exempt needs a reason".into()));
                    continue;
                }
                let line = if standalone {
                    match item_line(&lines, i + 1) {
                        Some(j) => line_number(j),
                        None => {
                            d.errors.push((
                                number,
                                "noalloc:exempt on its own line must come before code".into(),
                            ));
                            continue;
                        }
                    }
                } else {
                    number
                };
                d.exemptions.push(Exemption {
                    line,
                    comment: number,
                    reason: reason.to_string(),
                });
            }
            _ => d
                .errors
                .push((number, format!("unknown directive noalloc:{word}"))),
        }
    }
    d
}

/// The 1-based number of the line at `index`.
fn line_number(index: usize) -> u32 {
    u32::try_from(index + 1).unwrap_or(u32::MAX)
}

/// Splits a line into its code and the text of a `// noalloc:` comment.
fn directive(line: &str) -> Option<(&str, &str)> {
    let comment = comment_start(line)?;
    let text = line[comment + 2..].trim_start();
    let rest = text.strip_prefix("noalloc:")?;
    Some((&line[..comment], rest.trim_end()))
}

/// Where a `//` comment starts, outside string and char literals.
fn comment_start(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut in_string = false;
    let mut i = 0;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'\\' if in_string => i += 1,
            b'"' => in_string = !in_string,
            b'/' if !in_string && bytes[i + 1] == b'/' => {
                // `///` and `//!` are documentation, not directives.
                return match bytes.get(i + 2) {
                    Some(b'/') | Some(b'!') => None,
                    _ => Some(i),
                };
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// The next line from `from` holding code, past blank lines, comments,
/// and attributes.
fn item_line(lines: &[&str], from: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (j, line) in lines.iter().enumerate().skip(from) {
        let t = line.trim();
        if depth > 0 {
            depth += bracket_balance(t);
            continue;
        }
        if t.is_empty() || t.starts_with("//") {
            continue;
        }
        if t.starts_with("#[") {
            depth = bracket_balance(t);
            continue;
        }
        return Some(j);
    }
    None
}

fn bracket_balance(s: &str) -> i32 {
    s.chars()
        .map(|c| match c {
            '[' => 1,
            ']' => -1,
            _ => 0,
        })
        .sum()
}

/// Whether the function whose signature starts on `lines[at]` is generic:
/// it has a type parameter list, or sits in a generic `impl` or a trait.
/// Lifetime parameters alone count too, which only costs a message.
fn is_generic(lines: &[&str], at: usize) -> bool {
    let sig = lines[at];
    if let Some(i) = sig.find("fn ") {
        let after = sig[i + 3..].trim_start();
        let name_end = after
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(after.len());
        if after[name_end..].trim_start().starts_with('<') {
            return true;
        }
    }
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut depth = indent(sig);
    for line in lines[..at].iter().rev() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with('#') || indent(line) >= depth {
            continue;
        }
        depth = indent(line);
        let t = t.strip_prefix("pub ").unwrap_or(t);
        let t = t.strip_prefix("unsafe ").unwrap_or(t);
        if t.starts_with("impl<") || t.starts_with("trait ") || t.contains(" trait ") {
            return true;
        }
        if t.starts_with("impl ") || depth == 0 {
            return false;
        }
    }
    false
}

fn is_fn(line: &str) -> bool {
    line.split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|w| w == "fn")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_roots_past_attributes_and_docs() {
        let d = parse(
            "// noalloc:root\n\
             /// Adds.\n\
             #[inline]\n\
             #[cfg(any(\n\
                 unix,\n\
             ))]\n\
             pub fn add() {}\n\
             //noalloc:root\n\
             fn other() {}\n",
        );
        assert_eq!(
            d.roots.iter().map(|r| r.line).collect::<Vec<_>>(),
            vec![7, 9]
        );
        assert!(d.errors.is_empty());
    }

    #[test]
    fn tells_generic_roots_apart() {
        let d = parse(
            "// noalloc:root\n\
             pub fn plain(x: u8) {}\n\
             // noalloc:root\n\
             pub fn with_param<T: Copy>(x: T) {}\n\
             impl<T> Wrapper<T> {\n    \
                 // noalloc:root\n    \
                 pub fn method(&self) {}\n\
             }\n\
             impl Plain {\n    \
                 // noalloc:root\n    \
                 pub fn method(&self) {}\n\
             }\n\
             pub trait Shape {\n    \
                 // noalloc:root\n    \
                 fn area(&self) -> u64 { 0 }\n\
             }\n",
        );
        let generic: Vec<(u32, bool)> = d.roots.iter().map(|r| (r.line, r.generic)).collect();
        assert_eq!(
            generic,
            vec![(2, false), (4, true), (7, true), (11, false), (15, true)]
        );
    }

    #[test]
    fn exempts_its_own_line_or_the_next() {
        let d = parse(
            "fn f() {\n\
                 let v = vec![1]; // noalloc:exempt startup: once\n\
                 // noalloc:exempt response: the page\n\
                 render();\n\
             }\n",
        );
        let lines: Vec<(u32, u32, &str)> = d
            .exemptions
            .iter()
            .map(|e| (e.line, e.comment, e.reason.as_str()))
            .collect();
        assert_eq!(
            lines,
            vec![(2, 2, "startup: once"), (4, 3, "response: the page")]
        );
    }

    #[test]
    fn rejects_misplaced_or_incomplete_directives() {
        let d =
            parse("// noalloc:root\nstruct S;\nfn f() {} // noalloc:exempt\n// noalloc:rooot\n");
        let lines: Vec<u32> = d.errors.iter().map(|(l, _)| *l).collect();
        assert_eq!(lines, vec![1, 3, 4]);
    }

    #[test]
    fn ignores_directives_in_strings_and_docs() {
        let d = parse("let s = \"// noalloc:root\";\n/// noalloc:root\nfn f() {}\n");
        assert_eq!(d, Directives::default());
    }
}
