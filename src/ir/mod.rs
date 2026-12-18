//! A reader for the textual LLVM IR rustc writes with `--emit=llvm-ir`.
//!
//! It keeps only what the check needs: each function's calls and the
//! symbols it references, the inlined source frames of each, the control
//! flow that tells which calls sit on a path that can only end in a panic
//! or abort, and the symbols global constants such as vtables point to.

mod lex;
mod metadata;

use std::num::NonZero;
use std::sync::Arc;

use crate::cfg::{self, Cfg, Ending, Gate};
use crate::hash::FxHashMap;
use lex::{
    after_params, block_label, contains, find_callee, first_global_name, global_refs, labels,
    metadata_ref, opcode, strip_assignment,
};
use metadata::Metadata;

/// A symbol name, as an index into [`Module::names`].
pub type Sym = u32;

#[derive(Debug, Default)]
pub struct Module {
    /// Every symbol the module defines or mentions, once each.
    pub names: Vec<Arc<str>>,
    /// The source frames of every location, each location's in one run.
    pub frames: Vec<Frame>,
    pub functions: Vec<Function>,
    pub globals: Vec<Global>,
}

#[derive(Debug)]
pub struct Function {
    pub name: Sym,
    /// `internal` or `private` linkage: visible only inside the module.
    pub local: bool,
    pub subprogram: Option<Subprogram>,
    pub sites: Vec<Site>,
    /// The source frames of every instruction, once each.
    pub locations: Vec<Frames>,
    pub cfg: Cfg<Sym>,
}

/// A location's source frames, innermost (most deeply inlined) first, as
/// a run of [`Module::frames`]. Sharing one list keeps a module's
/// hundreds of thousands of locations from each costing an allocation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Frames {
    pub start: u32,
    pub len: u32,
}

impl Frames {
    pub fn range(self) -> std::ops::Range<usize> {
        self.start as usize..(self.start + self.len) as usize
    }
}

/// A global constant or variable, or an alias, with the symbols its
/// initializer points to.
#[derive(Debug)]
pub struct Global {
    pub name: Sym,
    pub local: bool,
    pub refs: Vec<Sym>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Call(Sym),
    Ref(Sym),
    Indirect,
}

#[derive(Debug, Clone)]
pub struct Site {
    pub target: Target,
    pub frames: Frames,
    /// The block of [`Function::cfg`] the site is in.
    pub block: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Frame {
    pub file: Arc<str>,
    pub line: u32,
    /// The function's symbol, still mangled: demangling every function
    /// would take longer than reading the IR. `names::display` shows it.
    pub function: Arc<str>,
    /// The line the function starts on.
    pub function_line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subprogram {
    pub file: Arc<str>,
    pub line: u32,
    /// The function's symbol, still mangled, as in [`Frame::function`].
    pub function: Arc<str>,
}

/// Text longer than this is read in parts, one per thread.
const PART_BYTES_MIN: usize = 4 << 20;

/// A parse error, with the line it is on, counted from the start of the
/// text read.
type LineError = (usize, String);

pub fn parse(text: &str) -> Result<Module, String> {
    let threads = std::thread::available_parallelism().map_or(1, NonZero::get);
    parse_in_parts(text, (text.len() / PART_BYTES_MIN).clamp(1, threads))
}

/// Reads a module in up to `parts` parts, one per thread.
fn parse_in_parts(text: &str, parts: usize) -> Result<Module, String> {
    let parts = split(text, parts);
    let read: Vec<Result<(Parser, Vec<Global>), LineError>> = if parts.len() == 1 {
        vec![scan(text, text.len())]
    } else {
        std::thread::scope(|s| {
            let workers: Vec<_> = parts
                .iter()
                .map(|&(_, part)| s.spawn(move || scan(part, text.len())))
                .collect();
            workers
                .into_iter()
                .map(|w| {
                    w.join()
                        .unwrap_or_else(|_| Err((0, "a thread reading IR panicked".into())))
                })
                .collect()
        })
    };
    let mut merged: Option<(Parser, Vec<Global>)> = None;
    for ((start, _), part) in parts.iter().zip(read) {
        // Lines are counted only for an error, which is rare.
        let (p, globals) = part.map_err(|(line, e)| {
            let before = text[..*start].bytes().filter(|&b| b == b'\n').count();
            format!("line {}: {e}", before + line)
        })?;
        match &mut merged {
            None => merged = Some((p, globals)),
            Some((into, all)) => into.absorb(p, globals, all),
        }
    }
    let (p, globals) = merged.unwrap_or_else(|| (Parser::new(), Vec::new()));
    Ok(p.finish(globals))
}

/// Splits text into up to `parts` parts of about the same length, each
/// starting at a line that starts a function or a metadata node: neither
/// can be inside a function's body. Each part with where it starts.
fn split(text: &str, parts: usize) -> Vec<(usize, &str)> {
    let mut starts = vec![0];
    for k in 1..parts {
        let from = (text.len() * k / parts).max(starts[starts.len() - 1]);
        let mut at = from;
        let boundary = loop {
            // Bytes, since `from` can fall inside a character; the byte
            // after a newline cannot.
            let Some(newline) = text.as_bytes()[at..].iter().position(|&b| b == b'\n') else {
                break None;
            };
            at += newline + 1;
            let line = &text[at..];
            if line.starts_with("define ") || line.starts_with('!') {
                break Some(at);
            }
        };
        match boundary {
            Some(b) if starts.last() != Some(&b) => starts.push(b),
            Some(_) => {}
            None => break,
        }
    }
    let ends = starts.iter().skip(1).copied().chain([text.len()]);
    starts
        .iter()
        .zip(ends)
        .map(|(&a, b)| (a, &text[a..b]))
        .collect()
}

/// Reads a part of a module's text, each metadata id at most `ids_max`.
fn scan(text: &str, ids_max: usize) -> Result<(Parser<'_>, Vec<Global>), LineError> {
    let mut p = Parser::new();
    let mut globals = Vec::new();
    // One pass over the text. Metadata comes after the code that refers
    // to it, so frames are resolved at the end.
    let mut lines: Lines = text.lines().enumerate().peekable();
    while let Some((i, line)) = lines.next() {
        if line.starts_with('!') {
            // Each node takes a line, so no id exceeds the text's length.
            p.meta.add(line, ids_max).map_err(|e| (i + 1, e))?;
        } else if line.starts_with("define ") {
            p.function(i + 1, line, &mut lines)?;
        } else if line.starts_with('@') {
            globals.extend(p.global(line));
        }
    }
    Ok((p, globals))
}

type Lines<'a> = std::iter::Peekable<std::iter::Enumerate<std::str::Lines<'a>>>;

/// A function read before the metadata it refers to. Its sites and
/// locations are ranges of the parser's lists.
struct Pending<'a> {
    name: Sym,
    local: bool,
    /// What follows the parameter list: attributes and `!dbg`.
    attributes: &'a str,
    sites: std::ops::Range<usize>,
    locations: std::ops::Range<usize>,
    cfg: Cfg<Sym>,
}

/// A site before its frames are resolved.
struct RawSite {
    target: Target,
    dbg: Option<u32>,
    block: u32,
}

struct Parser<'a> {
    meta: Metadata<'a>,
    names: Vec<Arc<str>>,
    ids: FxHashMap<&'a str, Sym>,
    /// Scratch space for the function being read, reused for each.
    body: Body<'a>,
    pending: Vec<Pending<'a>>,
    sites: Vec<RawSite>,
    pending_locations: Vec<u32>,
}

/// The function being read. Its lists are reused for each function.
#[derive(Default)]
struct Body<'a> {
    blocks: Vec<Block<'a>>,
    /// Every block's successors by label, each block's in one run.
    successors: Vec<&'a str>,
    locations: Vec<u32>,
    refs: Vec<&'a str>,
    /// The lines of the instruction being read.
    inst: Vec<&'a str>,
    /// The last call of the block being read.
    last_call: Gate<Sym>,
    /// Blocks by label, to number the successors.
    index: FxHashMap<&'a str, u32>,
}

struct Block<'a> {
    name: &'a str,
    ends: Ending,
    successors: std::ops::Range<usize>,
    gate: Gate<Sym>,
    instructions: u32,
}

impl<'a> Parser<'a> {
    fn new() -> Parser<'a> {
        Parser {
            meta: Metadata::default(),
            names: Vec::new(),
            ids: FxHashMap::default(),
            body: Body::default(),
            pending: Vec::new(),
            sites: Vec::new(),
            pending_locations: Vec::new(),
        }
    }

    /// Takes in what another part of the module's text read: its names
    /// numbered as this one's, its functions, globals, and metadata.
    fn absorb(&mut self, other: Parser<'a>, globals: Vec<Global>, all: &mut Vec<Global>) {
        // In the order the other part first met each name, which is the
        // order reading the whole text in one part would number them.
        let mut in_order = vec![""; other.names.len()];
        for (&name, &sym) in &other.ids {
            in_order[sym as usize] = name;
        }
        let mut renumber = vec![0; other.names.len()];
        for (sym, name) in in_order.into_iter().enumerate() {
            let shared = &other.names[sym];
            renumber[sym] = match self.ids.get(name) {
                Some(&id) => id,
                None => {
                    let id = Sym::try_from(self.names.len()).unwrap_or(Sym::MAX);
                    self.names.push(shared.clone());
                    self.ids.insert(name, id);
                    id
                }
            };
        }
        let renumbered = |sym: Sym| renumber[sym as usize];
        let target = |t: Target| match t {
            Target::Call(sym) => Target::Call(renumbered(sym)),
            Target::Ref(sym) => Target::Ref(renumbered(sym)),
            Target::Indirect => Target::Indirect,
        };
        let (sites, locations) = (self.sites.len(), self.pending_locations.len());
        self.sites.extend(other.sites.into_iter().map(|s| RawSite {
            target: target(s.target),
            ..s
        }));
        self.pending_locations.extend(other.pending_locations);
        self.pending
            .extend(other.pending.into_iter().map(|f| Pending {
                name: renumbered(f.name),
                sites: f.sites.start + sites..f.sites.end + sites,
                locations: f.locations.start + locations..f.locations.end + locations,
                cfg: f.cfg.map(renumbered),
                ..f
            }));
        all.extend(globals.into_iter().map(|g| Global {
            name: renumbered(g.name),
            refs: g.refs.into_iter().map(renumbered).collect(),
            ..g
        }));
        self.meta.absorb(other.meta);
    }

    fn sym(&mut self, name: &'a str) -> Sym {
        if let Some(&id) = self.ids.get(name) {
            return id;
        }
        // A module would need 4 GiB of distinct names to overflow.
        let id = Sym::try_from(self.names.len()).unwrap_or(Sym::MAX);
        debug_assert!(id < Sym::MAX);
        self.names.push(Arc::from(name));
        self.ids.insert(name, id);
        id
    }

    /// Reads the function whose `define` is `header`, on line
    /// `line_number`, through its closing `}`.
    fn function(
        &mut self,
        line_number: usize,
        header: &'a str,
        lines: &mut Lines<'a>,
    ) -> Result<(), LineError> {
        let name = first_global_name(header)
            .ok_or_else(|| (line_number, "a define without a name".to_string()))?;
        let before_name = &header[..header.find('@').unwrap_or(0)];
        self.body.clear();
        let sites_start = self.sites.len();
        let mut inst = std::mem::take(&mut self.body.inst);
        let mut closed = false;
        // A function or a metadata node cannot start inside a body, which
        // reading in parts relies on: one there means this body never ends.
        while let Some((_, line)) =
            lines.next_if(|(_, l)| !l.starts_with("define ") && !l.starts_with('!'))
        {
            if line.starts_with('}') {
                closed = true;
                break;
            }
            if line.is_empty() || line.starts_with(';') {
                continue;
            }
            // An instruction can continue on lines indented further, such
            // as an invoke's `to label` and a switch's cases and `]`.
            inst.clear();
            inst.push(line);
            while let Some((_, next)) = lines.next_if(|(_, l)| is_continuation(l)) {
                inst.push(next);
            }
            if line.starts_with(' ') {
                self.instruction(&inst);
            } else if let Some(label) = block_label(line) {
                self.body.start_block(label);
            }
        }
        self.body.inst = inst;
        if !closed {
            return Err((line_number, format!("@{name} has no closing `}}`")));
        }

        let locations_start = self.pending_locations.len();
        self.body.locations.sort_unstable();
        self.body.locations.dedup();
        self.pending_locations.extend(&self.body.locations);
        let pending = Pending {
            name: self.sym(name),
            local: contains(before_name, " internal ") || contains(before_name, " private "),
            attributes: after_params(header),
            sites: sites_start..self.sites.len(),
            locations: locations_start..self.pending_locations.len(),
            cfg: self.body.cfg(),
        };
        self.pending.push(pending);
        Ok(())
    }

    /// Resolves what the module's code refers to, now that its metadata
    /// and attribute groups have been read.
    fn finish(mut self, globals: Vec<Global>) -> Module {
        let pending = std::mem::take(&mut self.pending);
        let mut functions = Vec::with_capacity(pending.len());
        for f in pending {
            debug_assert!(f.sites.end <= self.sites.len());
            debug_assert!(f.locations.end <= self.pending_locations.len());
            let mut sites = Vec::with_capacity(f.sites.len());
            for s in &self.sites[f.sites] {
                sites.push(Site {
                    target: s.target,
                    frames: self.meta.frames(s.dbg),
                    block: s.block,
                });
            }
            let locations = self.pending_locations[f.locations]
                .iter()
                .map(|&id| self.meta.frames(Some(id)))
                .collect();
            functions.push(Function {
                name: f.name,
                local: f.local,
                subprogram: metadata_ref(f.attributes, "!dbg !")
                    .and_then(|id| self.meta.subprogram(id)),
                sites,
                locations,
                cfg: f.cfg,
            });
        }
        Module {
            names: self.names,
            frames: self.meta.into_frames(),
            functions,
            globals,
        }
    }

    /// Adds an instruction, given as its lines, to the last block.
    fn instruction(&mut self, lines: &[&'a str]) {
        if self.body.blocks.is_empty() {
            self.body.start_block("");
        }
        let block = u32::try_from(self.body.blocks.len() - 1).unwrap_or(u32::MAX);
        let head = strip_assignment(lines[0].trim_start());
        let tail = || lines[1..].iter().map(|l| l.trim_start());
        let dbg = std::iter::once(head)
            .chain(tail())
            .find_map(|l| metadata_ref(l, "!dbg !"));
        self.body.locations.extend(dbg);
        let opcode = opcode(head);
        let callee = if matches!(opcode, "call" | "invoke" | "callbr") {
            self.call(block, head, dbg)
        } else {
            None
        };
        self.refs(block, head, callee, dbg);
        for line in tail() {
            self.refs(block, line, None, dbg);
        }
        if let Some(b) = self.body.blocks.last_mut() {
            b.instructions += 1;
        }
        let successors = || std::iter::once(head).chain(tail()).flat_map(labels);
        let gate = std::mem::take(&mut self.body.last_call);
        match opcode {
            "invoke" | "callbr" => self.body.end_block(Ending::Branch, gate, successors()),
            "br" | "switch" | "indirectbr" | "catchswitch" | "catchret" => {
                self.body
                    .end_block(Ending::Branch, Gate::None, successors());
            }
            "cleanupret"
                if std::iter::once(head)
                    .chain(tail())
                    .any(|l| contains(l, "unwind to caller")) =>
            {
                self.body
                    .end_block(Ending::Unwind, Gate::None, std::iter::empty());
            }
            "cleanupret" => self
                .body
                .end_block(Ending::Branch, Gate::None, successors()),
            "resume" => self
                .body
                .end_block(Ending::Unwind, Gate::None, std::iter::empty()),
            "unreachable" => self
                .body
                .end_block(Ending::Unreachable, gate, std::iter::empty()),
            "ret" => self
                .body
                .end_block(Ending::Return, Gate::None, std::iter::empty()),
            _ => self.body.last_call = gate,
        }
    }

    /// Adds a call's callee, and returns where it starts in `inst`. Records
    /// the call as the block's last.
    fn call(&mut self, block: u32, inst: &'a str, dbg: Option<u32>) -> Option<usize> {
        let callee = find_callee(inst);
        let target = match callee {
            Some((b'@', name, _)) if name.starts_with("llvm.") => None,
            Some((b'@', name, _)) => Some(Target::Call(self.sym(name))),
            Some(_) => Some(Target::Indirect),
            // Inline assembly: what it calls through `sym` operands is
            // among its references.
            None if contains(inst, " asm ") => None,
            None => Some(Target::Indirect),
        };
        self.body.last_call = match target {
            Some(Target::Call(sym)) => Gate::Callee(sym),
            Some(Target::Indirect) => Gate::Unknown,
            // An intrinsic such as `llvm.trap` aborts; whether inline
            // assembly returns cannot be told.
            Some(Target::Ref(_)) | None if callee.is_some() => Gate::None,
            Some(Target::Ref(_)) | None => Gate::Unknown,
        };
        if let Some(target) = target {
            self.sites.push(RawSite { target, dbg, block });
        }
        callee.map(|(_, _, at)| at)
    }

    fn refs(&mut self, block: u32, inst: &'a str, skip: Option<usize>, dbg: Option<u32>) {
        let mut refs = std::mem::take(&mut self.body.refs);
        refs.clear();
        global_refs(inst, skip, |r| refs.push(r));
        refs.sort_unstable();
        refs.dedup();
        for &r in &refs {
            let target = Target::Ref(self.sym(r));
            self.sites.push(RawSite { target, dbg, block });
        }
        self.body.refs = refs;
    }

    /// Reads a global's definition. None for a declaration of one that
    /// another module defines, which must not stand in for it.
    fn global(&mut self, line: &'a str) -> Option<Global> {
        let (name, end) = lex::read_name(line, 1);
        let rest = line[end..].strip_prefix(" = ")?;
        let linkage = || rest.split_ascii_whitespace().take(4);
        if linkage().any(|w| w == "external" || w == "extern_weak") {
            return None;
        }
        let local = linkage().any(|w| w == "internal" || w == "private");
        let mut refs = std::mem::take(&mut self.body.refs);
        refs.clear();
        global_refs(rest, None, |r| {
            if r != name {
                refs.push(r);
            }
        });
        refs.sort_unstable();
        refs.dedup();
        let global = Global {
            name: self.sym(name),
            local,
            refs: refs.iter().map(|&r| self.sym(r)).collect(),
        };
        self.body.refs = refs;
        Some(global)
    }
}

impl<'a> Body<'a> {
    fn clear(&mut self) {
        self.blocks.clear();
        self.successors.clear();
        self.locations.clear();
        self.last_call = Gate::None;
    }

    fn start_block(&mut self, name: &'a str) {
        let at = self.successors.len();
        self.last_call = Gate::None;
        self.blocks.push(Block {
            name,
            ends: Ending::Open,
            successors: at..at,
            gate: Gate::None,
            instructions: 0,
        });
    }

    fn end_block(
        &mut self,
        ends: Ending,
        gate: Gate<Sym>,
        successors: impl Iterator<Item = &'a str>,
    ) {
        let start = self.successors.len();
        self.successors.extend(successors);
        let end = self.successors.len();
        if let Some(block) = self.blocks.last_mut() {
            block.ends = ends;
            block.successors = start..end;
            block.gate = gate;
        }
    }

    /// The function's control flow, with successors by block number.
    fn cfg(&mut self) -> Cfg<Sym> {
        self.index.clear();
        for (i, b) in self.blocks.iter().enumerate() {
            self.index
                .insert(b.name, u32::try_from(i).unwrap_or(cfg::UNKNOWN));
        }
        let successors = self
            .successors
            .iter()
            .map(|s| self.index.get(s).copied().unwrap_or(cfg::UNKNOWN))
            .collect();
        let blocks = self
            .blocks
            .iter()
            .map(|b| cfg::Block {
                ends: b.ends,
                successors_start: u32::try_from(b.successors.start).unwrap_or(0),
                successors_len: u32::try_from(b.successors.len()).unwrap_or(0),
                gate: b.gate,
                bare: b.ends == Ending::Unreachable && b.instructions == 1,
            })
            .collect();
        Cfg { blocks, successors }
    }
}

fn is_continuation(line: &str) -> bool {
    line.starts_with("   ") || line.trim_start().starts_with(']')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names;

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
!12 = !DIFile(filename: "/work/demo/src/lib.rs", directory: "")
!20 = !DILocation(line: 11, column: 5, scope: !10)
!21 = !DILocation(line: 1000, column: 22, scope: !22, inlinedAt: !20)
!22 = distinct !DISubprogram(name: "push", linkageName: "_ZN5alloc3vec4push17h0123456789abcdefE", scope: !11, file: !23, line: 990, type: !13, scopeLine: 990, unit: !14)
!23 = !DIFile(filename: "/rust/library/alloc/src/vec/mod.rs", directory: "")
"#;

    fn module() -> Module {
        parse(SAMPLE).unwrap()
    }

    /// Each site of a function as `call name`, `ref name`, or `indirect`,
    /// with whether it is doomed when the functions named `panic` diverge.
    fn sites(m: &Module, f: usize) -> Vec<(String, bool)> {
        let function = &m.functions[f];
        let doomed = function
            .cfg
            .doomed(|sym| &*m.names[sym as usize] == "panic");
        function
            .sites
            .iter()
            .map(|s| {
                let target = match s.target {
                    Target::Call(n) => format!("call {}", m.names[n as usize]),
                    Target::Ref(n) => format!("ref {}", m.names[n as usize]),
                    Target::Indirect => "indirect".to_string(),
                };
                (target, doomed[s.block as usize])
            })
            .collect()
    }

    fn strs(sites: &[(&str, bool)]) -> Vec<(String, bool)> {
        sites.iter().map(|&(s, d)| (s.to_string(), d)).collect()
    }

    #[test]
    fn reads_a_functions_subprogram() {
        let m = module();
        let sp = m.functions[0].subprogram.clone().unwrap();
        assert_eq!(&*sp.file, "/work/demo/src/lib.rs");
        assert_eq!(sp.line, 9);
        assert_eq!(&*sp.function, "_ZN4demo4root17h0123456789abcdefE");
    }

    #[test]
    fn records_inlined_frames_innermost_first() {
        let m = module();
        let frames: Vec<(&str, u32, String)> = m.frames[m.functions[0].sites[0].frames.range()]
            .iter()
            .map(|f| (&*f.file, f.line, names::display(&f.function)))
            .collect();
        assert_eq!(
            frames,
            vec![
                (
                    "/rust/library/alloc/src/vec/mod.rs",
                    1000,
                    "alloc::vec::push".to_string()
                ),
                ("/work/demo/src/lib.rs", 11, "demo::root".to_string()),
            ]
        );
    }

    #[test]
    fn marks_calls_that_lead_only_to_a_panic_and_keeps_references() {
        assert_eq!(
            sites(&module(), 0),
            strs(&[
                ("call grow_one", false),
                ("call fmt_write", false),
                ("ref vtable.0", false),
                ("call format", true),
                ("call panic", true),
                ("indirect", false),
            ])
        );
    }

    #[test]
    fn follows_an_invoke_split_over_lines() {
        assert_eq!(
            sites(&module(), 1),
            strs(&[
                ("call format", true),
                ("call panic", true),
                ("call fine", false),
                ("call drop", true),
            ])
        );
    }

    #[test]
    fn reads_globals() {
        let m = module();
        let vtable = &m.globals[0];
        assert!(vtable.local);
        let refs: Vec<&str> = vtable.refs.iter().map(|&r| &*m.names[r as usize]).collect();
        assert_eq!(refs, vec!["drop", "write_str"]);
    }

    #[test]
    fn an_unreachable_after_a_call_is_decided_by_the_callee() {
        let m = parse(
            "define void @f(i1 %c) {\nstart:\n  br i1 %c, label %a, label %b\na:\n  call void @panic() #9\n  unreachable\nb:\n  call void @serve()\n  unreachable\n}\ndeclare void @panic() #9\ndeclare void @serve()\nattributes #9 = { noreturn }\n",
        )
        .unwrap();
        assert_eq!(
            sites(&m, 0),
            strs(&[("call panic", true), ("call serve", false)])
        );
    }

    #[test]
    fn keeps_what_a_return_and_other_instructions_reference() {
        let m = parse(
            "define { ptr, ptr } @f() {\nstart:\n  store ptr @g, ptr %p\n  ret { ptr, ptr } { ptr @buf, ptr @vtable.0 }\n}\n",
        )
        .unwrap();
        assert_eq!(
            sites(&m, 0),
            strs(&[
                ("ref g", false),
                ("ref buf", false),
                ("ref vtable.0", false)
            ])
        );
    }

    #[test]
    fn a_branch_to_an_unknown_block_is_not_taken_for_a_panic() {
        let m = parse(
            "define void @f(i1 %c) {\nstart:\n  call void @alloc()\n  br i1 %c, label %dead, label %nowhere\ndead:\n  unreachable\n}\n",
        )
        .unwrap();
        assert_eq!(sites(&m, 0), strs(&[("call alloc", false)]));
    }

    #[test]
    fn reads_quoted_names_cleanup_returns_and_inline_assembly() {
        let m = parse(
            "define void @\"q.f\"() personality ptr @p {\n\"bb.0\":\n  call void asm sideeffect \"\", \"\"()\n  call void @\"a b\"()\n  br label %\"bb.1\"\n\"bb.1\":\n  %t = cleanuppad within none []\n  call void @drop()\n  cleanupret from %t unwind to caller\n}\n",
        )
        .unwrap();
        assert_eq!(&*m.names[m.functions[0].name as usize], "q.f");
        assert_eq!(
            sites(&m, 0),
            strs(&[("call a b", true), ("call drop", true)])
        );
    }

    #[test]
    fn follows_what_inline_assembly_names_and_cleanups_that_continue() {
        let m = parse(
            "define void @f() personality ptr @p {\nstart:\n  call void asm sideeffect \"call ${0:c}\", \"s\"(ptr @target)\n  br label %cleanup\ncleanup:\n  %t = cleanuppad within none []\n  cleanupret from %t unwind label %live\nlive:\n  call void @after()\n  ret void\n}\n",
        )
        .unwrap();
        assert_eq!(
            sites(&m, 0),
            strs(&[("ref target", false), ("call after", false)])
        );
    }

    #[test]
    fn a_cycle_of_lexical_blocks_ends() {
        let m = parse(
            "define void @f() !dbg !3 {\nstart:\n  call void @g(), !dbg !6\n  ret void\n}\n!1 = !DIFile(filename: \"/a.rs\", directory: \"\")\n!3 = distinct !DISubprogram(name: \"f\", file: !1, line: 1, unit: !9)\n!4 = distinct !DILexicalBlock(scope: !5, file: !1, line: 2)\n!5 = distinct !DILexicalBlock(scope: !4, file: !1, line: 3)\n!6 = !DILocation(line: 4, scope: !4)\n",
        )
        .unwrap();
        let frames = &m.frames[m.functions[0].sites[0].frames.range()];
        assert_eq!(frames.len(), 1);
        assert_eq!(
            &*frames[0].function, "",
            "a scope that never reaches a function has none"
        );
    }

    #[test]
    fn an_unreachable_is_a_panic_after_a_trap_but_not_after_a_call_it_cannot_follow() {
        let m = parse(
            "define void @f(i1 %c, ptr %p) {\nstart:\n  switch i1 %c, label %trap [\n    i1 0, label %asm\n    i1 1, label %pointer\n  ]\ntrap:\n  call void @g()\n  call void @llvm.trap()\n  unreachable, !dbg !1\nasm:\n  call void @h()\n  call void asm sideeffect \"ud2\", \"\"()\n  unreachable\npointer:\n  call void @i()\n  call void %p()\n  unreachable\n}\n",
        )
        .unwrap();
        assert_eq!(
            sites(&m, 0),
            strs(&[
                ("call g", true),
                ("call h", false),
                ("call i", false),
                ("indirect", false)
            ])
        );
    }

    #[test]
    fn a_declared_global_is_not_a_definition() {
        let m =
            parse("@a = external global ptr\n@b = extern_weak global ptr\n@c = global ptr @a\n")
                .unwrap();
        let defined: Vec<&str> = m
            .globals
            .iter()
            .map(|g| &*m.names[g.name as usize])
            .collect();
        assert_eq!(defined, vec!["c"]);
    }

    #[test]
    fn rejects_a_metadata_id_beyond_the_text() {
        assert!(parse("!999999 = !DIFile(filename: \"/a.rs\", directory: \"\")\n").is_err());
    }

    #[test]
    fn reading_in_parts_reads_the_same_module() {
        let whole = format!("{SAMPLE}\n{SAMPLE}").replace("@root(", "@root2(");
        let one = format!("{:?}", parse_in_parts(&whole, 1).unwrap());
        for parts in 2..6 {
            assert_eq!(
                format!("{:?}", parse_in_parts(&whole, parts).unwrap()),
                one,
                "{parts} parts"
            );
        }
        assert!(split(&whole, 4).len() > 1, "the sample splits");
    }

    #[test]
    fn an_error_in_a_later_part_names_its_line_in_the_whole_text() {
        let text = format!("{SAMPLE}define void @broken() {{\nstart:\n");
        let line = SAMPLE.lines().count() + 1;
        for parts in [1, 4] {
            let e = parse_in_parts(&text, parts).unwrap_err();
            assert!(e.starts_with(&format!("line {line}:")), "{parts}: {e}");
        }
    }

    #[test]
    fn rejects_a_function_without_an_end() {
        assert!(parse("define void @f() {\nstart:\n  ret void\n").is_err());
    }

    /// Lines that look like IR, so that generated text reaches the parser's
    /// branches rather than stopping at its first check.
    fn ir_line() -> impl proptest::strategy::Strategy<Value = String> {
        proptest::prop_oneof![
            proptest::strategy::Just("define void @f() !dbg !1 {".to_string()),
            proptest::strategy::Just("start:".to_string()),
            proptest::strategy::Just("}".to_string()),
            "  (call|invoke|br|ret|unreachable|resume|cleanupret|switch) [a-z@%!#0-9 ,.]{0,30}",
            "          to label %[a-z]{1,3} unwind label %[a-z]{1,3}",
            "@[a-z]{1,3} = (private|external|internal)? ?constant ptr @[a-z]{1,3}",
            "declare void @[a-z]{1,3}\\(\\) #[0-9]",
            "attributes #[0-9] = \\{ noreturn \\}",
            "![0-9]{1,3} = (distinct )?!DI(Location|Subprogram|File|LexicalBlock)\\([a-zA-Z0-9:!\" ,]{0,60}\\)",
            "\\PC{0,40}",
        ]
    }

    proptest::proptest! {
        #[test]
        fn reading_in_parts_never_changes_the_module(
            lines in proptest::collection::vec(ir_line(), 0..60),
            parts in 2usize..6,
        ) {
            let text = lines.join("\n");
            let whole = parse_in_parts(&text, 1).map(|m| format!("{m:?}"));
            let split = parse_in_parts(&text, parts).map(|m| format!("{m:?}"));
            proptest::prop_assert_eq!(split, whole);
        }

        fn parsing_any_text_never_panics(lines in proptest::collection::vec(ir_line(), 0..40)) {
            let _parsed = parse(&lines.join("\n"));
        }
    }
}
