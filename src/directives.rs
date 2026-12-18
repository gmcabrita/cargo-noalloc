//! The `// noalloc:` comments in a source file.
//!
//! - `// noalloc:root` before a function checks it and everything it calls.
//! - `// noalloc:exempt <reason>` exempts the line it ends, and everything
//!   that line calls. On a line by itself it applies to the next line.

/// Lines past a root's signature to look for the `{` that opens its body.
const SIGNATURE_LINES_MAX: usize = 64;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Directives {
    pub roots: Vec<Root>,
    pub exemptions: Vec<Exemption>,
    pub errors: Vec<(u32, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    /// The function's name, without its path.
    pub name: String,
    /// The line the function's signature starts on.
    pub line: u32,
    /// The line of the `{` that opens its body, where the compiler starts
    /// the code it splits off, such as an `async fn`'s state machine.
    pub body: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exemption {
    /// The line exempted.
    pub line: u32,
    /// The line of the comment, which is the one to delete.
    pub comment: u32,
}

pub fn parse(source: &str) -> Directives {
    let lines: Vec<&str> = source.lines().collect();
    let info = lex(&lines);
    let mut d = Directives::default();
    for (i, (line, li)) in lines.iter().zip(&info).enumerate() {
        let Some(directive) = li.comment.and_then(|at| directive(&line[at..])) else {
            continue;
        };
        let number = line_number(i);
        let (word, reason) = directive
            .split_once(char::is_whitespace)
            .unwrap_or((directive, ""));
        let next_item = || item_line(&lines, &info, i + 1);
        match (word, li.has_code) {
            ("root", true) => d.errors.push((
                number,
                "noalloc:root must be on its own line before a function".into(),
            )),
            ("root", false) => match next_item() {
                Some(j) if is_fn(lines[j]) => d.roots.push(Root {
                    name: fn_name(lines[j]).to_string(),
                    line: line_number(j),
                    body: line_number(body_line(&info, j)),
                }),
                _ => d
                    .errors
                    .push((number, "noalloc:root must come before a function".into())),
            },
            ("exempt", _) if reason.trim().is_empty() => {
                d.errors
                    .push((number, "noalloc:exempt needs a reason".into()));
            }
            ("exempt", true) => d.exemptions.push(Exemption {
                line: number,
                comment: number,
            }),
            ("exempt", false) => match next_item() {
                Some(j) => d.exemptions.push(Exemption {
                    line: line_number(j),
                    comment: number,
                }),
                None => d.errors.push((
                    number,
                    "noalloc:exempt on its own line must come before code".into(),
                )),
            },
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

/// The text of a `// noalloc:` comment, given the comment from its `//`.
fn directive(comment: &str) -> Option<&str> {
    let rest = comment
        .trim_start_matches('/')
        .trim_start()
        .strip_prefix("noalloc:")?;
    Some(rest.trim_end())
}

/// What the lexer found on a line.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct LineInfo {
    /// Where a plain `//` comment starts: not a doc comment, and not
    /// inside a string or block comment.
    comment: Option<usize>,
    /// The line holds code outside comments, including string contents.
    has_code: bool,
    /// The line holds a `{` in code.
    opens: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Code,
    /// Inside block comments nested this deep.
    Block(u32),
    Str,
    /// Inside a raw string closed by `"` and this many `#`.
    RawStr(usize),
}

/// Reads the source as Rust tokens closely enough to tell comments from
/// strings, char literals, and lifetimes, across lines.
fn lex(lines: &[&str]) -> Vec<LineInfo> {
    let mut state = State::Code;
    lines
        .iter()
        .map(|line| {
            let mut info = LineInfo::default();
            state = lex_line(line.as_bytes(), state, &mut info);
            info
        })
        .collect()
}

fn lex_line(b: &[u8], mut state: State, info: &mut LineInfo) -> State {
    let mut i = 0;
    while i < b.len() {
        match state {
            State::Block(depth) => {
                if b[i..].starts_with(b"*/") {
                    state = if depth == 1 {
                        State::Code
                    } else {
                        State::Block(depth - 1)
                    };
                    i += 2;
                } else if b[i..].starts_with(b"/*") {
                    state = State::Block(depth + 1);
                    i += 2;
                } else {
                    i += 1;
                }
            }
            State::Str => {
                info.has_code = true;
                match b[i] {
                    b'\\' => i += 2,
                    b'"' => {
                        state = State::Code;
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            State::RawStr(hashes) => {
                info.has_code = true;
                if b[i] == b'"'
                    && b[i + 1..]
                        .iter()
                        .take(hashes)
                        .filter(|&&c| c == b'#')
                        .count()
                        == hashes
                {
                    state = State::Code;
                    i += 1 + hashes;
                } else {
                    i += 1;
                }
            }
            State::Code => {
                let (next, advance) = lex_code(b, i, info);
                state = next;
                if advance == 0 {
                    return state;
                }
                i += advance;
            }
        }
    }
    state
}

/// Reads one token in code at `b[i]`: returns the state after it and how
/// far it reaches, or 0 when a line comment takes the rest of the line.
fn lex_code(b: &[u8], i: usize, info: &mut LineInfo) -> (State, usize) {
    let c = b[i];
    if c.is_ascii_whitespace() {
        return (State::Code, 1);
    }
    if b[i..].starts_with(b"//") {
        // `///` and `//!` are documentation, but `////` is not.
        let doc = match b.get(i + 2) {
            Some(b'!') => true,
            Some(b'/') => b.get(i + 3) != Some(&b'/'),
            _ => false,
        };
        if !doc {
            info.comment = Some(i);
        }
        return (State::Code, 0);
    }
    if b[i..].starts_with(b"/*") {
        return (State::Block(1), 2);
    }
    info.has_code = true;
    info.opens |= c == b'{';
    if c == b'"' {
        return (State::Str, 1);
    }
    if c == b'\'' {
        return (State::Code, char_or_lifetime(b, i));
    }
    let starts_word = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
    if starts_word && let Some((hashes, len)) = raw_string_start(&b[i..]) {
        return (State::RawStr(hashes), len);
    }
    (State::Code, 1)
}

/// How far a char literal at `b[i]` reaches, or 1 for a lifetime's `'`.
fn char_or_lifetime(b: &[u8], i: usize) -> usize {
    if b.get(i + 1) == Some(&b'\\') {
        let close = b[i + 2..].iter().skip(1).position(|&c| c == b'\'');
        return close.map_or(1, |p| p + 4);
    }
    let Some(rest) = b.get(i + 1..) else { return 1 };
    let width = match rest.first() {
        Some(&c) if c < 0x80 => 1,
        Some(&c) if 0xf0 <= c => 4,
        Some(&c) if 0xe0 <= c => 3,
        Some(_) => 2,
        None => return 1,
    };
    if rest.get(width) == Some(&b'\'') {
        width + 2
    } else {
        1
    }
}

/// For a raw string's opening `r#"`, `br#"`, or `cr#"`, its number of `#`
/// and its length.
fn raw_string_start(b: &[u8]) -> Option<(usize, usize)> {
    let after_prefix = match b {
        [b'r', ..] => 1,
        [b'b' | b'c', b'r', ..] => 2,
        _ => return None,
    };
    let hashes = b[after_prefix..].iter().take_while(|&&c| c == b'#').count();
    (b.get(after_prefix + hashes) == Some(&b'"')).then_some((hashes, after_prefix + hashes + 1))
}

/// The next line from `from` holding code, past blank lines, comments,
/// and attributes, including a line whose code follows an attribute.
fn item_line(lines: &[&str], info: &[LineInfo], from: usize) -> Option<usize> {
    let mut depth = 0u32;
    for (j, (line, li)) in lines.iter().zip(info).enumerate().skip(from) {
        if !li.has_code {
            continue;
        }
        if after_attributes(line, &mut depth) {
            return Some(j);
        }
    }
    None
}

/// Reads a line inside or after attributes, with `depth` the brackets
/// left open by earlier lines. Returns whether code follows them on it.
fn after_attributes(line: &str, depth: &mut u32) -> bool {
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if *depth == 0 {
            let rest = line[i..].trim_start();
            if rest.is_empty() || rest.starts_with("//") {
                return false;
            }
            if !rest.starts_with("#[") && !rest.starts_with("#![") {
                return true;
            }
            i = b.len() - rest.len() + rest.find('[').unwrap_or(0);
        }
        match b[i] {
            b'[' => *depth += 1,
            b']' => *depth = depth.saturating_sub(1),
            b'"' => i = skip_string(b, i),
            _ => {}
        }
        i += 1;
    }
    false
}

/// The index of a string literal's closing quote.
fn skip_string(b: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < b.len() && b[i] != b'"' {
        i += if b[i] == b'\\' { 2 } else { 1 };
    }
    i
}

/// The line of the `{` that opens the body of the function whose
/// signature starts on `fn_line`, or that line when none is near.
fn body_line(info: &[LineInfo], fn_line: usize) -> usize {
    info.iter()
        .enumerate()
        .skip(fn_line)
        .take(SIGNATURE_LINES_MAX)
        .find(|(_, li)| li.opens)
        .map_or(fn_line, |(k, _)| k)
}

/// The name after `fn` on a signature's line.
fn fn_name(line: &str) -> &str {
    let mut words = line.split(|c: char| !c.is_alphanumeric() && c != '_');
    words.find(|w| *w == "fn");
    words.find(|w| !w.is_empty()).unwrap_or("")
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
             /* note */\n\
             pub fn add() {}\n\
             //noalloc:root\n\
             fn other() {}\n",
        );
        let lines: Vec<u32> = d.roots.iter().map(|r| r.line).collect();
        assert_eq!(lines, vec![8, 10]);
        assert!(d.errors.is_empty());
    }

    #[test]
    fn a_root_can_share_its_line_with_an_attribute() {
        let d = parse(
            "// noalloc:root\n#[inline(never)] #[doc = \"]\"] pub fn handle() { v.push(1) }\npub fn other() {}\n",
        );
        assert_eq!(
            d.roots,
            vec![Root {
                name: "handle".into(),
                line: 2,
                body: 2
            }]
        );
    }

    #[test]
    fn finds_where_a_wrapped_signatures_body_opens() {
        let d = parse(
            "// noalloc:root\npub async fn handle(\n    v: &mut Vec<u64>,\n) -> u64 {\n    0\n}\n",
        );
        assert_eq!(
            d.roots,
            vec![Root {
                name: "handle".into(),
                line: 2,
                body: 4
            }]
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
        assert_eq!(
            d.exemptions,
            vec![
                Exemption {
                    line: 2,
                    comment: 2
                },
                Exemption {
                    line: 4,
                    comment: 3
                }
            ]
        );
    }

    #[test]
    fn rejects_misplaced_or_incomplete_directives() {
        let d = parse(
            "// noalloc:root\nstruct S;\nfn f() {} // noalloc:exempt\n// noalloc:rooot\nfn g() {} // noalloc:root\n// noalloc:exempt at the end\n",
        );
        let lines: Vec<u32> = d.errors.iter().map(|(l, _)| *l).collect();
        assert_eq!(lines, vec![1, 3, 4, 5, 6]);
    }

    #[test]
    fn ignores_directives_in_strings_comments_and_docs() {
        let d = parse(
            "let s = \"// noalloc:root\";\n\
             /// noalloc:root\n\
             //! noalloc:root\n\
             /* // noalloc:root */\n\
             let r = r#\"\n\
             // noalloc:exempt inside a raw string\n\
             \"#;\n\
             let m = \"two\n\
             // noalloc:exempt inside a string\n\
             lines\";\n\
             fn f() {}\n",
        );
        assert_eq!(d, Directives::default());
    }

    #[test]
    fn reads_code_again_after_each_string_and_comment() {
        let constructs = [
            "let s = \"a // noalloc:root \\\" b\";",
            "/* /* nested */ // noalloc:root */",
            "/* one\n // noalloc:root\n two */",
            "let r = r##\" \"# // noalloc:root \"##;",
            "let b = br#\" // noalloc:root \"#;",
            "let c = cr\" // noalloc:root \";",
            "let r = r\" // noalloc:root \";",
            "let q = '\"';",
        ];
        for construct in constructs {
            let d = parse(&format!("{construct}\n// noalloc:root\nfn f() {{}}\n"));
            let lines: Vec<u32> = d.roots.iter().map(|r| r.line).collect();
            let fn_line = u32::try_from(construct.lines().count() + 2).unwrap();
            assert_eq!(lines, vec![fn_line], "{construct}");
            assert!(d.errors.is_empty(), "{construct}: {:?}", d.errors);
        }
    }

    #[test]
    fn four_slashes_start_a_plain_comment() {
        let d = parse("//// noalloc:root\nfn f() {}\n");
        assert_eq!(d.roots.len(), 1);
    }

    #[test]
    fn reads_directives_after_char_literals_and_lifetimes() {
        let d = parse(
            "fn f<'a>(c: char, s: &'a str) {\n\
                 if c != '\"' { g(s); } // noalloc:exempt error: quotes\n\
                 let q = '\\''; h(); // noalloc:exempt error: escaped\n\
                 let e = 'é'; k(); // noalloc:exempt error: wide\n\
             }\n",
        );
        let lines: Vec<u32> = d.exemptions.iter().map(|e| e.line).collect();
        assert_eq!(lines, vec![2, 3, 4]);
    }

    proptest::proptest! {
        #[test]
        fn parsing_any_source_never_panics(source in "\\PC{0,200}") {
            let _parsed = parse(&source);
        }

        #[test]
        fn a_directive_inside_a_string_is_never_read(
            before in "[a-z ]{0,10}",
            after in "[a-z ]{0,10}",
            raw in proptest::bool::ANY,
        ) {
            let literal = if raw {
                format!("r#\"{before}// noalloc:root{after}\"#")
            } else {
                format!("\"{before}// noalloc:root{after}\"")
            };
            let d = parse(&format!("let s = {literal};\nfn f() {{}}\n"));
            proptest::prop_assert_eq!(d, Directives::default());
        }
    }
}
