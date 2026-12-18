//! A reader for the textual LLVM IR rustc writes with `--emit=llvm-ir`.
//!
//! It keeps only what the check needs: each function's calls and the
//! symbols it references, the inlined source frames of each, whether a
//! call sits on a path that can only end in a panic or abort, and the
//! symbols global constants such as vtables point to.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Default)]
pub struct Module {
    pub functions: Vec<Function>,
    pub globals: Vec<Global>,
    pub declarations: Vec<Declaration>,
}

/// A symbol as one module names it. A local symbol (`internal` or
/// `private` linkage) is visible only inside the module that defines it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Symbol {
    pub name: String,
    pub local: bool,
}

#[derive(Debug)]
pub struct Function {
    pub symbol: Symbol,
    pub noreturn: bool,
    pub subprogram: Option<Subprogram>,
    pub sites: Vec<Site>,
    /// The source frames of every instruction, once each.
    pub locations: Vec<Arc<[Frame]>>,
}

#[derive(Debug)]
pub struct Declaration {
    pub name: String,
    pub noreturn: bool,
}

/// A global constant or variable, or an alias, with the symbols its
/// initializer points to.
#[derive(Debug)]
pub struct Global {
    pub symbol: Symbol,
    pub refs: Vec<Symbol>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Call(Symbol),
    Ref(Symbol),
    Indirect,
}

#[derive(Debug, Clone)]
pub struct Site {
    pub target: Target,
    /// Source frames, innermost (most deeply inlined) first.
    pub frames: Arc<[Frame]>,
    /// Every path from this site ends in `unreachable` or unwinding, so
    /// it only runs on the way to a panic or abort.
    pub doomed: bool,
    /// The call site itself is marked `noreturn`.
    pub noreturn: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Frame {
    pub file: Arc<str>,
    pub line: u32,
    pub function: Arc<str>,
    /// The line the function starts on.
    pub function_line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subprogram {
    pub file: Arc<str>,
    pub line: u32,
    pub function: Arc<str>,
}

pub fn parse(text: &str) -> Module {
    let lines: Vec<&str> = text.lines().collect();
    let meta = Metadata::parse(&lines);
    let noreturn_groups = noreturn_attribute_groups(&lines);
    let raw = scan(&lines, &noreturn_groups);
    let symbol = |name: &str| Symbol {
        name: name.to_string(),
        local: raw.locals.contains(name),
    };
    let mut frames = FrameCache {
        meta: &meta,
        cache: HashMap::new(),
        empty: Arc::from(Vec::new()),
    };
    let functions = raw
        .functions
        .into_iter()
        .map(|f| finish_function(f, &mut frames, &noreturn_groups, &symbol))
        .collect();
    let globals = raw
        .globals
        .into_iter()
        .map(|g| Global {
            refs: g.refs.iter().map(|r| symbol(r)).collect(),
            symbol: Symbol {
                name: g.name,
                local: g.local,
            },
        })
        .collect();
    Module {
        functions,
        globals,
        declarations: raw.declarations,
    }
}

/// A module's definitions and declarations before their symbols are
/// resolved.
#[derive(Default)]
struct RawModule {
    functions: Vec<RawFunction>,
    globals: Vec<RawGlobal>,
    declarations: Vec<Declaration>,
    /// The names the module defines with local linkage.
    locals: HashSet<String>,
}

fn scan(lines: &[&str], noreturn_groups: &HashSet<u32>) -> RawModule {
    let mut m = RawModule::default();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with("define ") {
            let (function, next) = parse_function(lines, i, noreturn_groups);
            if function.local {
                m.locals.insert(function.name.clone());
            }
            m.functions.push(function);
            i = next;
            continue;
        }
        if line.starts_with("declare ") {
            if let Some(name) = first_global_name(line) {
                let noreturn = trailing_groups(after_params(line))
                    .any(|g| noreturn_groups.contains(&g))
                    || line.contains(" noreturn ");
                m.declarations.push(Declaration {
                    name: name.to_string(),
                    noreturn,
                });
            }
        } else if line.starts_with('@')
            && let Some(global) = parse_global(line)
        {
            if global.local {
                m.locals.insert(global.name.clone());
            }
            m.globals.push(global);
        }
        i += 1;
    }
    m
}

/// The source frames of each `!DILocation`, built once each.
struct FrameCache<'a> {
    meta: &'a Metadata,
    cache: HashMap<u32, Arc<[Frame]>>,
    empty: Arc<[Frame]>,
}

impl FrameCache<'_> {
    fn get(&mut self, location: Option<u32>) -> Arc<[Frame]> {
        let Some(id) = location else {
            return self.empty.clone();
        };
        self.cache
            .entry(id)
            .or_insert_with(|| Arc::from(self.meta.frames(id)))
            .clone()
    }
}

fn finish_function(
    f: RawFunction,
    frames: &mut FrameCache,
    noreturn_groups: &HashSet<u32>,
    symbol: &dyn Fn(&str) -> Symbol,
) -> Function {
    let doomed = doomed_blocks(&f.blocks);
    let mut sites = Vec::new();
    for raw in &f.sites {
        let site = Site {
            target: Target::Indirect,
            frames: frames.get(raw.dbg),
            doomed: doomed[raw.block],
            noreturn: raw.groups.iter().any(|g| noreturn_groups.contains(g)),
        };
        match &raw.callee {
            Callee::Direct(name) => sites.push(Site {
                target: Target::Call(symbol(name)),
                ..site.clone()
            }),
            Callee::Indirect => sites.push(site.clone()),
            Callee::None => {}
        }
        sites.extend(raw.refs.iter().map(|r| Site {
            target: Target::Ref(symbol(r)),
            ..site.clone()
        }));
    }
    let mut locations: Vec<u32> = f.locations.iter().copied().collect();
    locations.sort_unstable();
    Function {
        symbol: Symbol {
            name: f.name,
            local: f.local,
        },
        noreturn: f.noreturn,
        subprogram: f.dbg.and_then(|id| frames.meta.subprogram(id)),
        sites,
        locations: locations
            .into_iter()
            .map(|id| frames.get(Some(id)))
            .collect(),
    }
}

struct RawFunction {
    name: String,
    local: bool,
    noreturn: bool,
    dbg: Option<u32>,
    blocks: Vec<Block>,
    sites: Vec<RawSite>,
    locations: HashSet<u32>,
}

struct RawSite {
    block: usize,
    callee: Callee,
    refs: Vec<String>,
    dbg: Option<u32>,
    groups: Vec<u32>,
}

enum Callee {
    Direct(String),
    Indirect,
    None,
}

#[derive(Default)]
struct Block {
    name: String,
    ends: Ending,
    successors: Vec<String>,
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
enum Ending {
    #[default]
    Open,
    /// `unreachable`, `resume`, or a cleanup that unwinds to the caller.
    Dead,
    Branch,
    Return,
}

struct RawGlobal {
    name: String,
    local: bool,
    refs: Vec<String>,
}

fn parse_function(
    lines: &[&str],
    start: usize,
    noreturn_groups: &HashSet<u32>,
) -> (RawFunction, usize) {
    let mut f = RawFunction::from_header(lines[start], noreturn_groups);
    let mut i = start + 1;
    let mut first = true;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if line.starts_with('}') {
            break;
        }
        if line.is_empty() || line.starts_with(';') {
            continue;
        }
        let line = join_continuations(line, lines, &mut i);
        if line.starts_with(' ') {
            f.add_instruction(strip_assignment(line.trim_start()));
        } else if let Some(label) = block_label(&line) {
            if first {
                f.blocks[0].name = label;
            } else {
                f.blocks.push(Block {
                    name: label,
                    ..Block::default()
                });
            }
        }
        first = false;
    }
    (f, i)
}

/// An instruction can continue on lines indented further, such as an
/// invoke's `to label` and a switch's cases and closing `]`. Joins them
/// onto `line` and moves `next` past them.
fn join_continuations<'a>(line: &'a str, lines: &[&str], next: &mut usize) -> Cow<'a, str> {
    if !lines.get(*next).is_some_and(|l| is_continuation(l)) {
        return Cow::Borrowed(line);
    }
    let mut joined = line.to_string();
    while let Some(l) = lines.get(*next).filter(|l| is_continuation(l)) {
        joined.push(' ');
        joined.push_str(l.trim_start());
        *next += 1;
    }
    Cow::Owned(joined)
}

impl RawFunction {
    fn from_header(header: &str, noreturn_groups: &HashSet<u32>) -> RawFunction {
        let before_name = &header[..header.find('@').unwrap_or(0)];
        let tail = after_params(header);
        RawFunction {
            name: first_global_name(header).unwrap_or_default().to_string(),
            local: before_name.contains(" internal ") || before_name.contains(" private "),
            noreturn: trailing_groups(tail).any(|g| noreturn_groups.contains(&g))
                || tail.contains(" noreturn "),
            dbg: metadata_ref(tail, "!dbg !"),
            blocks: vec![Block::default()],
            sites: Vec::new(),
            locations: HashSet::new(),
        }
    }

    /// Adds an instruction, without any `%x = `, to the last block.
    fn add_instruction(&mut self, inst: &str) {
        let block = self.blocks.len() - 1;
        self.locations.extend(metadata_ref(inst, "!dbg !"));
        let opcode = opcode(inst);
        let b = &mut self.blocks[block];
        match opcode {
            "call" | "invoke" | "callbr" => {
                self.sites.push(call_site(block, inst));
                if opcode != "call" {
                    b.ends = Ending::Branch;
                    b.successors.extend(labels(inst));
                }
            }
            "br" | "switch" | "indirectbr" | "catchswitch" | "catchret" => {
                b.ends = Ending::Branch;
                b.successors.extend(labels(inst));
            }
            "cleanupret" if inst.contains("unwind to caller") => b.ends = Ending::Dead,
            "cleanupret" => {
                b.ends = Ending::Branch;
                b.successors.extend(labels(inst));
            }
            "unreachable" | "resume" => b.ends = Ending::Dead,
            "ret" => b.ends = Ending::Return,
            _ => {
                let refs = global_refs(inst, None);
                if !refs.is_empty() {
                    self.sites.push(RawSite {
                        block,
                        callee: Callee::None,
                        refs,
                        dbg: metadata_ref(inst, "!dbg !"),
                        groups: Vec::new(),
                    });
                }
            }
        }
    }
}

fn is_continuation(line: &str) -> bool {
    line.starts_with("   ") || line.trim_start().starts_with(']')
}

fn call_site(block: usize, inst: &str) -> RawSite {
    let dbg = metadata_ref(inst, "!dbg !");
    let groups = trailing_groups(inst).collect();
    let (callee, callee_span) = match find_callee(inst) {
        Some(('@', name, span)) => (Callee::Direct(name.to_string()), Some(span)),
        Some((_, _, span)) => (Callee::Indirect, Some(span)),
        None if inst.contains(" asm ") => (Callee::None, None),
        None => (Callee::Indirect, None),
    };
    let callee = match &callee {
        Callee::Direct(name) if name.starts_with("llvm.") => Callee::None,
        Callee::Direct(_) | Callee::Indirect | Callee::None => callee,
    };
    RawSite {
        block,
        callee,
        refs: global_refs(inst, callee_span),
        dbg,
        groups,
    }
}

/// Finds the callee of a `call` or `invoke`: the first `@name(` or
/// `%name(` in the instruction. Types and attributes before it never
/// contain either.
fn find_callee(inst: &str) -> Option<(char, &str, (usize, usize))> {
    if let Some(asm) = inst.find(" asm ") {
        let first_sigil = inst.find(['@', '%']).unwrap_or(usize::MAX);
        if asm < first_sigil {
            return None;
        }
    }
    let bytes = inst.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'"' {
            i = skip_string(bytes, i);
            continue;
        }
        if c == b'@' || c == b'%' {
            let (name, end) = read_name(inst, i + 1);
            if end < bytes.len() && bytes[end] == b'(' && !name.is_empty() {
                return Some((c as char, name, (i, end)));
            }
            i = end.max(i + 1);
            continue;
        }
        i += 1;
    }
    None
}

/// The global symbols an instruction or initializer mentions, apart from
/// LLVM intrinsics and the span `skip` (the callee).
fn global_refs(text: &str, skip: Option<(usize, usize)>) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut refs = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'"' {
            i = skip_string(bytes, i);
            continue;
        }
        if c == b'!' {
            // Metadata such as `!dbg !12` and `!{...}` carries no symbols
            // the code uses; stop at the first attachment.
            if text[i..].starts_with("!dbg")
                || i > 0
                    && bytes[i - 1] == b' '
                    && i + 1 < bytes.len()
                    && bytes[i + 1].is_ascii_alphabetic()
            {
                break;
            }
        }
        if c == b'@' {
            let (name, end) = read_name(text, i + 1);
            let skipped = skip.is_some_and(|(s, _)| s == i);
            if !skipped && !name.is_empty() && !name.starts_with("llvm.") {
                refs.push(name.to_string());
            }
            i = end.max(i + 1);
            continue;
        }
        i += 1;
    }
    refs.sort();
    refs.dedup();
    refs
}

fn skip_string(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() && bytes[i] != b'"' {
        i += 1;
    }
    i + 1
}

/// Reads an LLVM identifier after its sigil, quoted or bare.
fn read_name(text: &str, start: usize) -> (&str, usize) {
    let bytes = text.as_bytes();
    if start < bytes.len() && bytes[start] == b'"' {
        let end = skip_string(bytes, start);
        let inner = &text[start + 1..end.saturating_sub(1).max(start + 1)];
        return (inner, end.min(bytes.len()));
    }
    let mut end = start;
    while end < bytes.len() {
        let c = bytes[end];
        if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'$' | b'-') {
            end += 1;
        } else {
            break;
        }
    }
    (&text[start..end], end)
}

fn first_global_name(line: &str) -> Option<&str> {
    let at = line.find('@')?;
    let (name, _) = read_name(line, at + 1);
    Some(name)
}

/// The part of a `define` or `declare` line after its parameter list.
fn after_params(line: &str) -> &str {
    let Some(at) = line.find('@') else { return "" };
    let Some(open) = line[at..].find('(').map(|p| p + at) else {
        return "";
    };
    let bytes = line.as_bytes();
    let mut depth = 0;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                i = skip_string(bytes, i);
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return &line[i + 1..];
                }
            }
            _ => {}
        }
        i += 1;
    }
    ""
}

/// The attribute group numbers (`#12`) in some text.
fn trailing_groups(text: &str) -> impl Iterator<Item = u32> + '_ {
    text.match_indices(" #").filter_map(|(i, _)| {
        let digits: String = text[i + 2..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse().ok()
    })
}

fn metadata_ref(text: &str, key: &str) -> Option<u32> {
    let i = text.find(key)? + key.len();
    let digits: String = text[i..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn block_label(line: &str) -> Option<String> {
    if let Some(quoted) = line.strip_prefix('"') {
        return Some(quoted[..quoted.find('"')?].to_string());
    }
    Some(line[..line.find(':')?].to_string())
}

fn strip_assignment(inst: &str) -> &str {
    if inst.starts_with('%')
        && let Some(eq) = inst.find(" = ")
    {
        return &inst[eq + 3..];
    }
    inst
}

fn opcode(inst: &str) -> &str {
    let mut words = inst.split_whitespace();
    let first = words.next().unwrap_or("");
    match first {
        "tail" | "musttail" | "notail" => words.next().unwrap_or(""),
        _ => first,
    }
}

fn labels(inst: &str) -> impl Iterator<Item = String> + '_ {
    inst.match_indices("label %").map(move |(i, m)| {
        let (name, _) = read_name(inst, i + m.len());
        name.to_string()
    })
}

/// Marks the blocks from which every path ends in `unreachable` or in
/// unwinding out of the function.
fn doomed_blocks(blocks: &[Block]) -> Vec<bool> {
    let index: HashMap<&str, usize> = blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.name.as_str(), i))
        .collect();
    let succs: Vec<Vec<usize>> = blocks
        .iter()
        .map(|b| {
            b.successors
                .iter()
                .filter_map(|s| index.get(s.as_str()).copied())
                .collect()
        })
        .collect();
    let mut doomed: Vec<bool> = blocks.iter().map(|b| b.ends == Ending::Dead).collect();
    let mut changed = true;
    while changed {
        changed = false;
        for (i, b) in blocks.iter().enumerate() {
            if doomed[i] || b.ends != Ending::Branch || succs[i].is_empty() {
                continue;
            }
            if succs[i].iter().all(|&s| doomed[s]) {
                doomed[i] = true;
                changed = true;
            }
        }
    }
    doomed
}

fn noreturn_attribute_groups(lines: &[&str]) -> HashSet<u32> {
    lines
        .iter()
        .filter_map(|l| l.strip_prefix("attributes #"))
        .filter(|rest| {
            let body = rest.split_once('{').map_or("", |(_, b)| b);
            body.split_whitespace().any(|w| w == "noreturn")
        })
        .filter_map(|rest| rest.split_whitespace().next()?.parse().ok())
        .collect()
}

fn parse_global(line: &str) -> Option<RawGlobal> {
    let (name, end) = read_name(line, 1);
    let rest = line[end..].strip_prefix(" = ")?;
    let words: Vec<&str> = rest.split_whitespace().take(4).collect();
    let local = words.iter().any(|w| *w == "internal" || *w == "private");
    let mut refs = global_refs(rest, None);
    refs.retain(|r| r != name);
    Some(RawGlobal {
        name: name.to_string(),
        local,
        refs,
    })
}

enum Md {
    Location {
        line: u32,
        scope: u32,
        inlined_at: Option<u32>,
    },
    Subprogram {
        name: String,
        linkage: Option<String>,
        file: Option<u32>,
        line: u32,
    },
    Block {
        scope: u32,
        file: Option<u32>,
    },
    File(String),
}

struct Metadata {
    nodes: HashMap<u32, Md>,
    strings: std::cell::RefCell<HashSet<Arc<str>>>,
}

impl Metadata {
    fn parse(lines: &[&str]) -> Metadata {
        let mut nodes = HashMap::new();
        for line in lines {
            let Some(rest) = line.strip_prefix('!') else {
                continue;
            };
            let Some((id, body)) = rest.split_once(" = ") else {
                continue;
            };
            let Ok(id) = id.parse::<u32>() else { continue };
            let body = body.strip_prefix("distinct ").unwrap_or(body);
            let md = if body.starts_with("!DILocation(") {
                Md::Location {
                    line: field_u32(body, "line").unwrap_or(0),
                    scope: field_ref(body, "scope").unwrap_or(0),
                    inlined_at: field_ref(body, "inlinedAt"),
                }
            } else if body.starts_with("!DISubprogram(") {
                Md::Subprogram {
                    name: field_str(body, "name").unwrap_or_default(),
                    linkage: field_str(body, "linkageName"),
                    file: field_ref(body, "file"),
                    line: field_u32(body, "line").unwrap_or(0),
                }
            } else if body.starts_with("!DILexicalBlock") {
                Md::Block {
                    scope: field_ref(body, "scope").unwrap_or(0),
                    file: field_ref(body, "file"),
                }
            } else if body.starts_with("!DIFile(") {
                let name = field_str(body, "filename").unwrap_or_default();
                let dir = field_str(body, "directory").unwrap_or_default();
                // `/rustc/<hash>/library/...` is absolute for the toolchain
                // that wrote it, though not to Windows.
                let path = if name.starts_with('/') || dir.is_empty() {
                    name
                } else {
                    Path::new(&dir).join(&name).to_string_lossy().into_owned()
                };
                Md::File(path)
            } else {
                continue;
            };
            nodes.insert(id, md);
        }
        Metadata {
            nodes,
            strings: Default::default(),
        }
    }

    fn frames(&self, location: u32) -> Vec<Frame> {
        let mut frames = Vec::new();
        let mut next = Some(location);
        while let Some(id) = next {
            let Some(Md::Location {
                line,
                scope,
                inlined_at,
            }) = self.nodes.get(&id)
            else {
                break;
            };
            let (file, function, function_line) = self.scope_file_and_function(*scope);
            frames.push(Frame {
                file: self.intern(file),
                line: *line,
                function: self.intern(function),
                function_line,
            });
            next = *inlined_at;
            if frames.len() > 256 {
                break;
            }
        }
        frames
    }

    fn subprogram(&self, id: u32) -> Option<Subprogram> {
        let Md::Subprogram { line, file, .. } = self.nodes.get(&id)? else {
            return None;
        };
        Some(Subprogram {
            file: self.intern(self.file(*file)),
            line: *line,
            function: self.intern(self.subprogram_name(id)),
        })
    }

    fn intern(&self, s: String) -> Arc<str> {
        let mut strings = self.strings.borrow_mut();
        if let Some(a) = strings.get(s.as_str()) {
            return a.clone();
        }
        let a: Arc<str> = s.into();
        strings.insert(a.clone());
        a
    }

    fn scope_file_and_function(&self, scope: u32) -> (String, String, u32) {
        let mut file = None;
        let mut id = scope;
        for _ in 0..1024 {
            match self.nodes.get(&id) {
                Some(Md::Block { scope, file: f }) => {
                    file = file.or(*f);
                    id = *scope;
                }
                Some(Md::Subprogram { file: f, line, .. }) => {
                    return (self.file(file.or(*f)), self.subprogram_name(id), *line);
                }
                _ => break,
            }
        }
        (self.file(file), String::new(), 0)
    }

    fn subprogram_name(&self, id: u32) -> String {
        match self.nodes.get(&id) {
            Some(Md::Subprogram {
                linkage: Some(linkage),
                ..
            }) => crate::names::display(linkage),
            Some(Md::Subprogram { name, .. }) => name.clone(),
            _ => String::new(),
        }
    }

    fn file(&self, id: Option<u32>) -> String {
        match id.and_then(|id| self.nodes.get(&id)) {
            Some(Md::File(path)) => path.clone(),
            _ => String::new(),
        }
    }
}

/// Finds `key: value` in a metadata body, where the key starts a field.
fn field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(pos) = body[from..].find(key).map(|p| p + from) {
        let starts_field = pos > 0 && matches!(body.as_bytes()[pos - 1], b'(' | b' ');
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
    field(body, key)?.strip_prefix('!')?.parse().ok()
}

fn field_str(body: &str, key: &str) -> Option<String> {
    let raw = field(body, key)?.strip_prefix('"')?.strip_suffix('"')?;
    Some(unescape(raw))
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

    const SAMPLE: &str = r#"
@vtable.0 = private unnamed_addr constant <{ ptr, ptr }> <{ ptr @drop, ptr @write_str }>, align 8

define void @root(ptr %self, i64 %n) unnamed_addr #4 personality ptr @rust_eh_personality !dbg !10 {
start:
  %c = icmp eq i64 %n, 0, !dbg !20
  br i1 %c, label %grow, label %done, !dbg !20

grow:                                             ; preds = %start
; call grow_one
  tail call void @grow_one(ptr %self), !dbg !21
  %1 = call noundef zeroext i1 @fmt_write(ptr %self, ptr @vtable.0, ptr %x), !dbg !20
  br label %done

done:
  switch i64 %n, label %ok [
    i64 7, label %bad
  ]

bad:
  call void @format(ptr %s), !dbg !20
  call void @panic(ptr %s) #9, !dbg !20
  unreachable

ok:
  call void %fp(i64 1), !dbg !20
  call void @llvm.lifetime.end.p0(ptr %x)
  ret void
}

define void @invokes(i1 %c) personality ptr @rust_eh_personality {
start:
  br i1 %c, label %bb3, label %ok

bb3:
  call void @format(ptr %s)
  invoke void @panic(ptr %s) #9
          to label %unreachable unwind label %cleanup

ok:
  call void @fine()
  ret void

unreachable:
  unreachable

cleanup:
  %6 = landingpad { ptr, i32 }
          cleanup
  call void @drop(ptr %s)
  resume { ptr, i32 } %6
}

declare void @panic(ptr) unnamed_addr #9
declare void @grow_one(ptr)

attributes #9 = { cold noreturn nounwind }

!10 = distinct !DISubprogram(name: "root", linkageName: "_ZN4demo4root17h0123456789abcdefE", scope: !11, file: !12, line: 9, type: !13, scopeLine: 9, unit: !14)
!12 = !DIFile(filename: "src/lib.rs", directory: "/work/demo")
!20 = !DILocation(line: 11, column: 5, scope: !10)
!21 = !DILocation(line: 1000, column: 22, scope: !22, inlinedAt: !20)
!22 = distinct !DISubprogram(name: "push", linkageName: "_ZN5alloc3vec4push17h0123456789abcdefE", scope: !11, file: !23, line: 990, type: !13, scopeLine: 990, unit: !14)
!23 = !DIFile(filename: "/rust/library/alloc/src/vec/mod.rs", directory: "")
"#;

    fn module() -> Module {
        parse(SAMPLE)
    }

    #[test]
    fn reads_a_functions_subprogram() {
        let m = module();
        let sp = m.functions[0].subprogram.clone().unwrap();
        assert_eq!(&*sp.file, "/work/demo/src/lib.rs");
        assert_eq!(sp.line, 9);
        assert_eq!(&*sp.function, "demo::root");
    }

    #[test]
    fn records_inlined_frames_innermost_first() {
        let m = module();
        let grow = m.functions[0]
            .sites
            .iter()
            .find(|s| {
                s.target
                    == Target::Call(Symbol {
                        name: "grow_one".into(),
                        local: false,
                    })
            })
            .unwrap();
        let frames: Vec<(&str, u32, &str)> = grow
            .frames
            .iter()
            .map(|f| (&*f.file, f.line, &*f.function))
            .collect();
        assert_eq!(
            frames,
            vec![
                (
                    "/rust/library/alloc/src/vec/mod.rs",
                    1000,
                    "alloc::vec::push"
                ),
                ("/work/demo/src/lib.rs", 11, "demo::root"),
            ]
        );
        assert!(!grow.doomed);
    }

    #[test]
    fn marks_calls_that_lead_only_to_a_panic() {
        let m = module();
        let doomed: Vec<(String, bool)> = m.functions[0]
            .sites
            .iter()
            .filter_map(|s| match &s.target {
                Target::Call(sym) => Some((sym.name.clone(), s.doomed)),
                Target::Ref(_) | Target::Indirect => None,
            })
            .collect();
        assert_eq!(
            doomed,
            vec![
                ("grow_one".into(), false),
                ("fmt_write".into(), false),
                ("format".into(), true),
                ("panic".into(), true),
            ]
        );
    }

    #[test]
    fn follows_an_invoke_split_over_lines() {
        let m = module();
        let doomed: Vec<(String, bool)> = m.functions[1]
            .sites
            .iter()
            .filter_map(|s| match &s.target {
                Target::Call(sym) => Some((sym.name.clone(), s.doomed)),
                Target::Ref(_) | Target::Indirect => None,
            })
            .collect();
        assert_eq!(
            doomed,
            vec![
                ("format".into(), true),
                ("panic".into(), true),
                ("fine".into(), false),
                ("drop".into(), true)
            ]
        );
    }

    #[test]
    fn keeps_references_vtables_and_indirect_calls() {
        let m = module();
        let sites = &m.functions[0].sites;
        assert!(sites.iter().any(|s| s.target
            == Target::Ref(Symbol {
                name: "vtable.0".into(),
                local: true
            })));
        assert!(sites.iter().any(|s| s.target == Target::Indirect));
        assert!(!sites.iter().any(|s| matches!(&s.target, Target::Call(sym) | Target::Ref(sym) if sym.name.starts_with("llvm."))));
        let vtable = &m.globals[0];
        let refs: Vec<&str> = vtable.refs.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(refs, vec!["drop", "write_str"]);
    }

    #[test]
    fn reads_noreturn_declarations() {
        let m = module();
        let noreturn: Vec<(&str, bool)> = m
            .declarations
            .iter()
            .map(|d| (d.name.as_str(), d.noreturn))
            .collect();
        assert_eq!(noreturn, vec![("panic", true), ("grow_one", false)]);
    }
}
