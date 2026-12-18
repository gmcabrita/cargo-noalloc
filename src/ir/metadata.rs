//! The debug metadata of a module: where each instruction's code came
//! from, through every function it was inlined from.
//!
//! Each file, scope, and location is resolved once and shared, since a
//! module has far more locations than functions.

use std::path::Path;
use std::sync::Arc;

use super::lex::{find, leading_number, metadata_ref};
use super::{Frame, Frames, Subprogram};
use crate::hash::FxHashMap;

/// Inlining deeper than this is taken to be a cycle in malformed metadata.
const INLINE_DEPTH_MAX: usize = 256;
/// Lexical block nesting deeper than this is taken to be a cycle.
const SCOPE_DEPTH_MAX: usize = 1024;

enum Node<'a> {
    Location {
        line: u32,
        scope: u32,
        inlined_at: Option<u32>,
    },
    Subprogram {
        name: &'a str,
        linkage: Option<&'a str>,
        file: Option<u32>,
        line: u32,
    },
    Block {
        scope: u32,
        file: Option<u32>,
    },
    File {
        name: &'a str,
        directory: &'a str,
    },
}

/// A scope with the function it belongs to.
#[derive(Clone)]
struct Scope {
    file: Arc<str>,
    function: Arc<str>,
    function_line: u32,
}

#[derive(Default)]
pub struct Metadata<'a> {
    /// By id, which rustc numbers densely from 0.
    nodes: Vec<Option<Node<'a>>>,
    files: FxHashMap<u32, Arc<str>>,
    symbols: FxHashMap<&'a str, Arc<str>>,
    scopes: FxHashMap<u32, Option<Scope>>,
    /// Each location's run of `arena`.
    frames: FxHashMap<u32, Frames>,
    arena: Vec<Frame>,
    unknown: Arc<str>,
}

impl<'a> Metadata<'a> {
    /// Reads a `!N = ...` line. Ids count up from 0, so one beyond
    /// `ids_max` is malformed, and would size the node table.
    pub fn add(&mut self, line: &'a str, ids_max: usize) -> Result<(), String> {
        if let Some((id, node)) = node(line) {
            let at = id as usize;
            if ids_max < at {
                return Err(format!("metadata id !{id} is out of range"));
            }
            if at >= self.nodes.len() {
                self.nodes.resize_with(at + 1, || None);
            }
            self.nodes[at] = Some(node);
        }
        Ok(())
    }

    /// Takes in the nodes another part of the module's text read, before
    /// anything is resolved.
    pub fn absorb(&mut self, other: Metadata<'a>) {
        debug_assert!(self.frames.is_empty() && other.frames.is_empty());
        if self.nodes.len() < other.nodes.len() {
            self.nodes.resize_with(other.nodes.len(), || None);
        }
        for (at, node) in other.nodes.into_iter().enumerate() {
            if node.is_some() {
                self.nodes[at] = node;
            }
        }
    }

    fn node(&self, id: u32) -> Option<&Node<'a>> {
        self.nodes.get(id as usize)?.as_ref()
    }

    /// The source frames of a `!DILocation`, innermost first.
    pub fn frames(&mut self, location: Option<u32>) -> Frames {
        let Some(id) = location else {
            return Frames::default();
        };
        if let Some(&frames) = self.frames.get(&id) {
            return frames;
        }
        let start = self.arena.len();
        let mut next = Some(id);
        while let Some(at) = next
            && self.arena.len() - start < INLINE_DEPTH_MAX
        {
            let Some(&Node::Location {
                line,
                scope,
                inlined_at,
            }) = self.node(at)
            else {
                break;
            };
            let scope = self.scope(scope).unwrap_or_else(|| Scope {
                file: self.unknown.clone(),
                function: self.unknown.clone(),
                function_line: 0,
            });
            self.arena.push(Frame {
                file: scope.file,
                line,
                function: scope.function,
                function_line: scope.function_line,
            });
            next = inlined_at;
        }
        // An arena of 4 G frames would not fit in memory.
        let frames = Frames {
            start: u32::try_from(start).unwrap_or(u32::MAX),
            len: u32::try_from(self.arena.len() - start).unwrap_or(0),
        };
        debug_assert!(frames.len as usize <= INLINE_DEPTH_MAX);
        self.frames.insert(id, frames);
        frames
    }

    /// The frames of a run.
    #[cfg(test)]
    pub fn slice(&self, frames: Frames) -> &[Frame] {
        &self.arena[frames.range()]
    }

    pub fn into_frames(self) -> Vec<Frame> {
        self.arena
    }

    pub fn subprogram(&mut self, id: u32) -> Option<Subprogram> {
        let &Node::Subprogram { line, .. } = self.node(id)? else {
            return None;
        };
        let scope = self.scope(id)?;
        Some(Subprogram {
            file: scope.file,
            line,
            function: scope.function,
        })
    }

    /// The file and function of a scope: a subprogram, or a lexical block
    /// inside one, whose own file wins over the subprogram's.
    fn scope(&mut self, id: u32) -> Option<Scope> {
        if let Some(scope) = self.scopes.get(&id) {
            return scope.clone();
        }
        let mut file = None;
        let mut at = id;
        let mut found = None;
        for _ in 0..SCOPE_DEPTH_MAX {
            match self.node(at) {
                Some(&Node::Block { scope, file: f }) => {
                    file = file.or(f);
                    at = scope;
                }
                Some(&Node::Subprogram {
                    name,
                    linkage,
                    file: f,
                    line,
                }) => {
                    found = Some(Scope {
                        file: self.file(file.or(f)),
                        function: self.symbol(linkage.unwrap_or(name)),
                        function_line: line,
                    });
                    break;
                }
                _ => break,
            }
        }
        self.scopes.insert(id, found.clone());
        found
    }

    /// A function's symbol, shared by every scope of the function.
    fn symbol(&mut self, symbol: &'a str) -> Arc<str> {
        self.symbols
            .entry(symbol)
            .or_insert_with(|| Arc::from(symbol))
            .clone()
    }

    fn file(&mut self, id: Option<u32>) -> Arc<str> {
        let Some(id) = id else {
            return self.unknown.clone();
        };
        if let Some(file) = self.files.get(&id) {
            return file.clone();
        }
        let file: Arc<str> = match self.node(id) {
            Some(&Node::File { name, directory }) => Arc::from(join(name, directory)),
            _ => self.unknown.clone(),
        };
        self.files.insert(id, file.clone());
        file
    }
}

/// A `DIFile`'s path. `/rustc/<hash>/library/...` is absolute for the
/// toolchain that wrote it, though not to Windows.
fn join(name: &str, directory: &str) -> String {
    let name = unescape(name);
    if name.starts_with('/') || directory.is_empty() {
        return name;
    }
    Path::new(&unescape(directory))
        .join(&name)
        .to_string_lossy()
        .into_owned()
}

/// Reads a `!N = ...` line, if it is a node the check uses.
fn node<'a>(line: &'a str) -> Option<(u32, Node<'a>)> {
    let rest = line.strip_prefix('!')?;
    let id = leading_number(rest)?;
    let body = &rest[find(rest, " = ")? + 3..];
    let body = body.strip_prefix("distinct ").unwrap_or(body);
    let node = if let Some(fields) = body.strip_prefix("!DILocation(") {
        location(fields)?
    } else if body.starts_with("!DISubprogram(") {
        Node::Subprogram {
            name: field_str(body, "name").unwrap_or(""),
            linkage: field_str(body, "linkageName"),
            file: field_ref(body, "file"),
            line: field_u32(body, "line").unwrap_or(0),
        }
    } else if body.starts_with("!DILexicalBlock") {
        Node::Block {
            scope: field_ref(body, "scope")?,
            file: field_ref(body, "file"),
        }
    } else if body.starts_with("!DIFile(") {
        Node::File {
            name: field_str(body, "filename").unwrap_or(""),
            directory: field_str(body, "directory").unwrap_or(""),
        }
    } else {
        return None;
    };
    Some((id, node))
}

/// Reads a `DILocation`'s fields, the most common node, in one pass: they
/// hold no strings, so each ends at `,` or `)`.
fn location(fields: &str) -> Option<Node<'_>> {
    let (mut line, mut scope, mut inlined_at) = (0, None, None);
    for field in fields.split([',', ')']) {
        let field = field.trim_start();
        let Some(colon) = find(field, ": ") else {
            continue;
        };
        let (key, value) = (&field[..colon], &field[colon + 2..]);
        match key {
            "line" => line = leading_number(value).unwrap_or(0),
            "scope" => scope = value.strip_prefix('!').and_then(leading_number),
            "inlinedAt" => inlined_at = value.strip_prefix('!').and_then(leading_number),
            _ => {}
        }
    }
    Some(Node::Location {
        line,
        scope: scope?,
        inlined_at,
    })
}

/// Finds `key: value` in a metadata body, where the key starts a field.
fn field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let bytes = body.as_bytes();
    let mut from = 0;
    while let Some(pos) = find(&body[from..], key).map(|p| p + from) {
        let starts_field = 0 < pos && matches!(bytes[pos - 1], b'(' | b' ');
        let rest = &body[pos + key.len()..];
        if starts_field && let Some(value) = rest.strip_prefix(": ") {
            if let Some(quoted) = value.strip_prefix('"') {
                let end = quoted.find('"').map_or(value.len(), |e| e + 2);
                return Some(&value[..end]);
            }
            let end = value.find([',', ')']).unwrap_or(value.len());
            return Some(&value[..end]);
        }
        from = pos + key.len();
    }
    None
}

fn field_u32(body: &str, key: &str) -> Option<u32> {
    field(body, key)?.parse().ok()
}

fn field_ref(body: &str, key: &str) -> Option<u32> {
    metadata_ref(field(body, key)?, "!")
}

/// A quoted field's text, still escaped.
fn field_str<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    field(body, key)?.strip_prefix('"')?.strip_suffix('"')
}

/// Decodes LLVM's `\XX` escapes.
fn unescape(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if bytes.get(i + 1) == Some(&b'\\') {
                out.push(b'\\');
                i += 2;
                continue;
            }
            if let Some(Ok(b)) = s.get(i + 1..i + 3).map(|h| u8::from_str_radix(h, 16)) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_escapes() {
        assert_eq!(unescape("C:\\5CUsers\\5Cme"), "C:\\Users\\me");
        assert_eq!(unescape("a\\\\b"), "a\\b");
        assert_eq!(unescape("plain"), "plain");
    }

    #[test]
    fn joins_a_relative_file_to_its_directory() {
        assert_eq!(join("/abs/lib.rs", "/ws"), "/abs/lib.rs");
        assert_eq!(join("/abs/lib.rs", ""), "/abs/lib.rs");
        assert_eq!(
            join("src/lib.rs", "/ws"),
            Path::new("/ws").join("src/lib.rs").to_string_lossy()
        );
    }

    #[test]
    fn a_lexical_blocks_file_wins_over_its_functions() {
        let lines = [
            "!1 = !DIFile(filename: \"/a.rs\", directory: \"\")",
            "!2 = !DIFile(filename: \"/b.rs\", directory: \"\")",
            "!3 = distinct !DISubprogram(name: \"f\", file: !1, line: 4, unit: !9)",
            "!4 = distinct !DILexicalBlock(scope: !3, file: !2, line: 5)",
            "!5 = !DILocation(line: 6, scope: !4)",
        ];
        let mut meta = Metadata::default();
        lines.into_iter().for_each(|l| meta.add(l, 100).unwrap());
        let frames = meta.frames(Some(5));
        let frame = &meta.slice(frames)[0];
        assert_eq!(
            (
                &*frame.file,
                frame.line,
                &*frame.function,
                frame.function_line
            ),
            ("/b.rs", 6, "f", 4)
        );
    }

    #[test]
    fn rejects_an_id_beyond_the_input() {
        let file = |id: u32| format!("!{id} = !DIFile(filename: \"/a.rs\", directory: \"\")");
        let (last, beyond, far) = (file(100), file(101), file(u32::MAX));
        let mut meta = Metadata::default();
        assert!(meta.add(&last, 100).is_ok());
        assert!(meta.add(&beyond, 100).is_err());
        assert!(meta.add(&far, 100).is_err());
    }

    #[test]
    fn stops_at_a_cycle_of_inlined_locations() {
        let lines = [
            "!1 = !DIFile(filename: \"/a.rs\", directory: \"\")",
            "!3 = distinct !DISubprogram(name: \"f\", file: !1, line: 4, unit: !9)",
            "!5 = !DILocation(line: 6, scope: !3, inlinedAt: !5)",
        ];
        let mut meta = Metadata::default();
        lines.into_iter().for_each(|l| meta.add(l, 100).unwrap());
        assert_eq!(meta.frames(Some(5)).len as usize, INLINE_DEPTH_MAX);
    }
}
