//! A reader for the textual LLVM IR rustc writes with `--emit=llvm-ir`.
//!
//! It keeps only what the check needs: each function's calls and the
//! symbols it references, the inlined source frames of each, whether a
//! call sits on a path that can only end in a panic or abort, and the
//! symbols global constants such as vtables point to.

mod lex;
mod metadata;

use std::sync::Arc;

use crate::cfg::{self, Cfg, Ending, Gate};
use crate::hash::{FxHashMap, FxHashSet};
use lex::{
    after_params, attribute_groups, block_label, contains, find_callee, first_global_name,
    global_refs, labels, metadata_ref, opcode, strip_assignment,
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
    /// Symbols the module declares `noreturn` and does not define.
    pub noreturn_declarations: Vec<Sym>,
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

pub fn parse(text: &str) -> Result<Module, String> {
    let mut p = Parser {
        meta: Metadata::default(),
        noreturn_groups: FxHashSet::default(),
        names: Vec::new(),
        ids: FxHashMap::default(),
        body: Body::default(),
        pending: Vec::new(),
        sites: Vec::new(),
        pending_locations: Vec::new(),
        declarations: Vec::new(),
    };
    let mut globals = Vec::new();
    // One pass over the text. Metadata and attribute groups come after the
    // code that refers to them, so frames and `noreturn` are resolved at
    // the end.
    let mut lines: Lines = text.lines().enumerate().peekable();
    while let Some((i, line)) = lines.next() {
        if line.starts_with('!') {
            // Each node takes a line, so no id exceeds the text's length.
            p.meta
                .add(line, text.len())
                .map_err(|e| format!("line {}: {e}", i + 1))?;
        } else if line.starts_with("define ") {
            p.function(i + 1, line, &mut lines)?;
        } else if line.starts_with("declare ") {
            if let Some(name) = first_global_name(line) {
                let sym = p.sym(name);
                p.declarations.push((sym, after_params(line)));
            }
        } else if line.starts_with('@') {
            globals.extend(p.global(line));
        } else if let Some(group) = line.strip_prefix("attributes #")
            && let Some((number, body)) = group.split_once('{')
            && body.split_ascii_whitespace().any(|w| w == "noreturn")
        {
            p.noreturn_groups.extend(lex::leading_number(number));
        }
    }
    Ok(p.finish(globals))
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
    noreturn_groups: FxHashSet<u32>,
    names: Vec<Arc<str>>,
    ids: FxHashMap<&'a str, Sym>,
    /// Scratch space for the function being read, reused for each.
    body: Body<'a>,
    pending: Vec<Pending<'a>>,
    sites: Vec<RawSite>,
    pending_locations: Vec<u32>,
    /// Each declaration, with what follows its parameter list.
    declarations: Vec<(Sym, &'a str)>,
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
    ) -> Result<(), String> {
        let name = first_global_name(header)
            .ok_or_else(|| format!("line {line_number}: a define without a name"))?;
        let before_name = &header[..header.find('@').unwrap_or(0)];
        self.body.clear();
        let sites_start = self.sites.len();
        let mut inst = std::mem::take(&mut self.body.inst);
        let mut closed = false;
        while let Some((_, line)) = lines.next() {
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
            return Err(format!("line {line_number}: @{name} has no closing `}}`"));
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
        let noreturn_declarations = self
            .declarations
            .iter()
            .filter(|(_, attributes)| self.is_noreturn(attributes))
            .map(|&(sym, _)| sym)
            .collect();
        Module {
            names: self.names,
            frames: self.meta.into_frames(),
            functions,
            globals,
            noreturn_declarations,
        }
    }

    /// Whether attributes, inline or by group, say a declared function
    /// never returns.
    fn is_noreturn(&self, attributes: &str) -> bool {
        contains(attributes, " noreturn ")
            || attribute_groups(attributes).any(|g| self.noreturn_groups.contains(&g))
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
    /// with whether it is doomed when the functions the module declares
    /// `noreturn` diverge.
    fn sites(m: &Module, f: usize) -> Vec<(String, bool)> {
        let function = &m.functions[f];
        let doomed = function
            .cfg
            .doomed(|sym| m.noreturn_declarations.contains(&sym));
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
    fn reads_globals_and_noreturn_declarations() {
        let m = module();
        let vtable = &m.globals[0];
        assert!(vtable.local);
        let refs: Vec<&str> = vtable.refs.iter().map(|&r| &*m.names[r as usize]).collect();
        assert_eq!(refs, vec!["drop", "write_str"]);
        let noreturn: Vec<&str> = m
            .noreturn_declarations
            .iter()
            .map(|&n| &*m.names[n as usize])
            .collect();
        assert_eq!(noreturn, vec!["panic"]);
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
        fn parsing_any_text_never_panics(lines in proptest::collection::vec(ir_line(), 0..40)) {
            let _parsed = parse(&lines.join("\n"));
        }
    }
}
