//! One graph of all the code a build links: functions and data from the
//! IR of every crate cargo compiled, and from the object code of the
//! precompiled standard library, with each reference resolved to the node
//! that defines it.

use std::num::NonZero;
use std::sync::Arc;

use crate::cfg::{Cfg, Gate};
use crate::directives::Root;
use crate::hash::{FxHashMap, FxHashSet};
use crate::ir::{self, Frame, Subprogram, Sym};
use crate::names;
use crate::objects::{self, ObjectCode};

pub type NodeId = usize;

#[derive(Debug, Default)]
pub struct Program {
    pub nodes: Vec<Node>,
    /// The source frames of each module's locations.
    pub frames: Vec<Vec<Frame>>,
    /// How many nodes linking made; nodes after them are roots' copies.
    linked: usize,
    /// For each workspace function, by file and the line it starts on, the
    /// functions its code was inlined into.
    inlined_into: FxHashMap<(Arc<str>, u32), Vec<NodeId>>,
}

/// A location's source frames, innermost first: a run of one module's
/// frames. Code without IR has none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Frames {
    module: u32,
    run: ir::Frames,
}

#[derive(Debug)]
pub struct Node {
    /// Mangled; `names::display` shows it.
    pub symbol: Arc<str>,
    pub class: Class,
    pub kind: Kind,
    pub subprogram: Option<Subprogram>,
    /// Never returns: a panic or abort entry point, or a function whose
    /// every path ends in one.
    pub noreturn: bool,
    pub sites: Vec<Site>,
    /// The source frames of every instruction of a function with IR.
    pub locations: Vec<Frames>,
    /// The control flow of a function with IR, which tells the doomed
    /// sites of the code inlined into it.
    pub cfg: Option<Cfg<NodeId>>,
}

/// What a node's name says about it, found by [`Program::classify`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Class {
    /// An entry point of the allocator.
    pub allocator: bool,
    /// One of the shims rustc generates for the global allocator.
    pub rust_allocator: bool,
    /// An allocator shim that never allocates.
    pub inert_shim: bool,
    /// On the allowlist.
    pub allowed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A function with IR.
    Function,
    /// A global with IR, such as a vtable.
    Data,
    /// Object code without IR.
    Compiled,
    /// A symbol nothing defines.
    Missing,
    /// A global symbol more than one module defines, which reaches each
    /// definition.
    Ambiguous,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Call(NodeId),
    /// Takes the address of code or data, which can then be called.
    Ref(NodeId),
    /// A call through a pointer the check cannot follow.
    Indirect,
}

impl Target {
    pub fn node(self) -> Option<NodeId> {
        match self {
            Target::Call(n) | Target::Ref(n) => Some(n),
            Target::Indirect => None,
        }
    }
}

impl Site {
    /// A call outside any function's control flow.
    fn call(target: NodeId) -> Site {
        Site {
            target: Target::Call(target),
            frames: Frames::default(),
            block: crate::cfg::UNKNOWN,
            doomed: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Site {
    pub target: Target,
    pub frames: Frames,
    /// The block of the function's control flow the site is in.
    pub block: u32,
    /// Only runs on the way to a panic or abort, found by
    /// [`Program::classify`].
    pub doomed: bool,
}

pub fn link(modules: Vec<ir::Module>, compiled: ObjectCode) -> Program {
    let mut l = Linker::default();
    // Definitions first, so every reference resolves to one.
    let mut defined: Vec<Defined> = modules.iter().map(|m| l.define_module(m)).collect();
    l.p.frames = Vec::with_capacity(modules.len());
    let compiled_ids = l.define_compiled(&compiled);
    debug_assert_eq!(compiled_ids.len(), compiled.nodes.len());
    for (module, defined) in modules.into_iter().zip(&mut defined) {
        let index = u32::try_from(l.p.frames.len()).unwrap_or(u32::MAX);
        l.connect_module(index, module, defined);
    }
    l.connect_compiled(compiled, &compiled_ids);
    l.p.linked = l.p.nodes.len();
    l.p
}

#[derive(Default)]
struct Linker {
    p: Program,
    globals: FxHashMap<Arc<str>, NodeId>,
}

/// A module's symbols, by [`Sym`], once resolved to nodes.
struct Defined {
    ids: Vec<Option<NodeId>>,
    /// The node of each function and global the module defines.
    functions: Vec<NodeId>,
    globals: Vec<NodeId>,
}

impl Linker {
    fn define(
        &mut self,
        names: &[Arc<str>],
        ids: &mut [Option<NodeId>],
        sym: Sym,
        local: bool,
        kind: Kind,
    ) -> NodeId {
        let name = &names[sym as usize];
        let id = self.p.add(name.clone(), kind);
        if !local {
            // Two modules can define one global: two binaries or cdylibs
            // with the same exported name, or the instances of an inline
            // function. Each module keeps its own; a reference from
            // elsewhere could mean any, so it reaches a node that calls all.
            match self.globals.get(name).copied() {
                Some(any) if self.p.nodes[any].kind == Kind::Ambiguous => {
                    self.p.nodes[any].sites.push(Site::call(id));
                }
                Some(first) => {
                    let any = self.p.add(name.clone(), Kind::Ambiguous);
                    self.p.nodes[any].sites = vec![Site::call(first), Site::call(id)];
                    self.globals.insert(name.clone(), any);
                }
                None => {
                    self.globals.insert(name.clone(), id);
                }
            }
        }
        ids[sym as usize] = Some(id);
        id
    }

    fn define_module(&mut self, m: &ir::Module) -> Defined {
        let mut ids = vec![None; m.names.len()];
        let mut functions = Vec::with_capacity(m.functions.len());
        for f in &m.functions {
            let id = self.define(&m.names, &mut ids, f.name, f.local, Kind::Function);
            self.p.nodes[id].subprogram = f.subprogram.clone();
            functions.push(id);
        }
        let globals = m
            .globals
            .iter()
            .map(|g| self.define(&m.names, &mut ids, g.name, g.local, Kind::Data))
            .collect();
        Defined {
            ids,
            functions,
            globals,
        }
    }

    /// The node a module's name refers to: its own definition when it has
    /// one, as a module's local names shadow nothing, then the global
    /// definition, else a missing node.
    fn resolve(&mut self, names: &[Arc<str>], ids: &mut [Option<NodeId>], sym: Sym) -> NodeId {
        if let Some(id) = ids[sym as usize] {
            return id;
        }
        let name = &names[sym as usize];
        let id = match self.globals.get(name) {
            Some(&id) => id,
            None => {
                let id = self.p.add(name.clone(), Kind::Missing);
                self.globals.insert(name.clone(), id);
                id
            }
        };
        ids[sym as usize] = Some(id);
        id
    }

    /// Defines the object code's nodes, apart from global symbols that IR
    /// defines already. Returns the node of each.
    fn define_compiled(&mut self, compiled: &ObjectCode) -> Vec<NodeId> {
        let mut ids = Vec::with_capacity(compiled.nodes.len());
        for node in &compiled.nodes {
            let id = if node.global {
                match self.globals.get(&node.name) {
                    Some(&id) => id,
                    None => {
                        let id = self.p.add(node.name.clone(), Kind::Compiled);
                        self.globals.insert(node.name.clone(), id);
                        id
                    }
                }
            } else {
                self.p.add(node.name.clone(), Kind::Compiled)
            };
            for alias in &node.aliases {
                self.globals.entry(alias.clone()).or_insert(id);
            }
            ids.push(id);
        }
        ids
    }

    fn connect_module(&mut self, index: u32, mut m: ir::Module, d: &mut Defined) {
        let frames = |run: ir::Frames| Frames { module: index, run };
        self.p.frames.push(std::mem::take(&mut m.frames));
        debug_assert_eq!(m.functions.len(), d.functions.len());
        debug_assert_eq!(m.globals.len(), d.globals.len());
        for (f, &id) in m.functions.into_iter().zip(&d.functions) {
            let sites = f
                .sites
                .into_iter()
                .map(|s| Site {
                    target: match s.target {
                        ir::Target::Call(sym) => {
                            Target::Call(self.resolve(&m.names, &mut d.ids, sym))
                        }
                        ir::Target::Ref(sym) => {
                            Target::Ref(self.resolve(&m.names, &mut d.ids, sym))
                        }
                        ir::Target::Indirect => Target::Indirect,
                    },
                    frames: frames(s.frames),
                    block: s.block,
                    doomed: false,
                })
                .collect();
            let cfg = f.cfg.map(|sym| self.resolve(&m.names, &mut d.ids, sym));
            let node = &mut self.p.nodes[id];
            node.sites = sites;
            node.locations = f.locations.into_iter().map(frames).collect();
            node.cfg = Some(cfg);
        }
        for (g, &id) in m.globals.iter().zip(&d.globals) {
            let sites = g
                .refs
                .iter()
                .map(|&r| Site {
                    target: Target::Ref(self.resolve(&m.names, &mut d.ids, r)),
                    frames: Frames::default(),
                    block: 0,
                    doomed: false,
                })
                .collect();
            self.p.nodes[id].sites = sites;
        }
    }

    /// Adds the references of object code that IR does not define.
    fn connect_compiled(&mut self, compiled: ObjectCode, ids: &[NodeId]) {
        let mut named: Vec<Option<NodeId>> = vec![None; compiled.names.len()];
        for (node, &id) in compiled.nodes.into_iter().zip(ids) {
            if self.p.nodes[id].kind != Kind::Compiled {
                continue;
            }
            let mut sites = Vec::with_capacity(node.refs.len());
            for r in node.refs {
                let target = match r {
                    objects::Ref::Node(k) => ids[k],
                    objects::Ref::Name(k) => {
                        *named[k].get_or_insert_with(|| self.resolve_name(&compiled.names[k]))
                    }
                };
                sites.push(Site {
                    target: Target::Call(target),
                    frames: Frames::default(),
                    block: 0,
                    doomed: false,
                });
            }
            // Two object files can define one global; keep what both
            // reference.
            self.p.nodes[id].sites.extend(sites);
        }
    }

    fn resolve_name(&mut self, name: &Arc<str>) -> NodeId {
        if let Some(&id) = self.globals.get(name) {
            return id;
        }
        let id = self.p.add(name.clone(), Kind::Missing);
        self.globals.insert(name.clone(), id);
        id
    }
}

impl Program {
    /// The functions to check for a root whose signature starts on `line`
    /// of `file` and whose body opens on `body`: each instance the
    /// compiler emitted, the copies it inlined into other functions, and
    /// the same for the bodies it split off, such as an `async fn`'s state
    /// machine. None when the compiler left no code.
    pub fn root_at(&mut self, file: &str, root: &Root) -> Option<Vec<NodeId>> {
        let line = root.line;
        let mut found = self.functions_at(file, |f| f == line);
        let own = |f: &Frame| f.function_line == line && &*f.file == file;
        let copies = self.add_inlined_copies(file, line..=line, &own, &found);
        if root.is_async {
            // An `async fn`'s code is its state machine; the function of
            // its name only builds one. Without the state machine there is
            // nothing to check.
            let body = self.async_body(file, root);
            if body.is_empty() {
                return None;
            }
            found.extend(
                self.functions_at(file, |f| line <= f && f <= root.body)
                    .into_iter()
                    .filter(|&n| body.contains(&self.nodes[n].symbol)),
            );
            let in_body = |f: &Frame| &*f.file == file && body.contains(&f.function);
            found.extend(self.add_inlined_copies(file, line..=root.body, &in_body, &found));
        }
        found.extend(copies);
        found.sort_unstable();
        found.dedup();
        (!found.is_empty()).then_some(found)
    }

    /// The compiled functions of `file` whose source starts on a line
    /// that `at` accepts.
    fn functions_at(&self, file: &str, at: impl Fn(u32) -> bool) -> Vec<NodeId> {
        self.nodes[..self.linked]
            .iter()
            .enumerate()
            .filter(|(_, n)| n.kind == Kind::Function)
            .filter(|(_, n)| {
                n.subprogram
                    .as_ref()
                    .is_some_and(|s| at(s.line) && &*s.file == file)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// The symbols of an `async fn` root's state machine: named as a
    /// closure of the root, generic arguments aside, and starting from
    /// the signature's first line through the body's `{`.
    fn async_body(&self, file: &str, root: &Root) -> FxHashSet<Arc<str>> {
        let in_signature = |line: u32, f: &str| root.line <= line && line <= root.body && f == file;
        let mut candidates: FxHashSet<&Arc<str>> = FxHashSet::default();
        for host in self.hosts(file, root.line..=root.body) {
            for &loc in &self.nodes[host].locations {
                candidates.extend(
                    self.frames(loc)
                        .iter()
                        .filter(|f| in_signature(f.function_line, &f.file))
                        .map(|f| &f.function),
                );
            }
        }
        candidates.extend(
            self.nodes[..self.linked]
                .iter()
                .filter_map(|n| n.subprogram.as_ref())
                .filter(|s| in_signature(s.line, &s.file))
                .map(|s| &s.function),
        );
        let closure_of = format!("{}::{{", root.name);
        candidates
            .into_iter()
            .filter(|c| {
                let name = without_generic_arguments(&names::display(c));
                name.starts_with(&closure_of) || name.contains(&format!("::{closure_of}"))
            })
            .cloned()
            .collect()
    }

    /// The frames of a run.
    pub fn frames(&self, frames: Frames) -> &[Frame] {
        if frames.run.len == 0 {
            return &[];
        }
        &self.frames[frames.module as usize][frames.run.range()]
    }

    /// A function for the code that the compiler inlined into other
    /// functions from the function whose frames `starts_here` picks, up to
    /// that frame. None when there is no such code. `instances` are the
    /// function's own compiled copies, whose code is checked as it is.
    /// `lines` are the lines of `file` where the functions `starts_here`
    /// picks can start.
    fn add_inlined_copies(
        &mut self,
        file: &str,
        lines: std::ops::RangeInclusive<u32>,
        starts_here: &dyn Fn(&Frame) -> bool,
        instances: &[NodeId],
    ) -> Option<NodeId> {
        // Frames run innermost first, so the frames up to the root are a
        // shorter run from the same start.
        let up_to = |frames: Frames, k: usize| Frames {
            run: ir::Frames {
                len: u32::try_from(k + 1).unwrap_or(u32::MAX),
                ..frames.run
            },
            ..frames
        };
        let mut sites = Vec::new();
        let mut locations = Vec::new();
        let mut first: Option<Frame> = None;
        // The functions linked, not the copies made for earlier roots, which
        // would copy their copies.
        for n in self.hosts(file, lines) {
            if instances.contains(&n) {
                continue;
            }
            let node = &self.nodes[n];
            for &loc in &node.locations {
                let frames = self.frames(loc);
                if let Some(k) = frames.iter().position(starts_here) {
                    // A copy without calls still has code, and needs a name.
                    first.get_or_insert_with(|| frames[k].clone());
                    locations.push(up_to(loc, k));
                }
            }
            let copied = sites.len();
            for site in &node.sites {
                let frames = self.frames(site.frames);
                let Some(k) = frames.iter().position(starts_here) else {
                    continue;
                };
                first.get_or_insert_with(|| frames[k].clone());
                sites.push(Site {
                    frames: up_to(site.frames, k),
                    ..site.clone()
                });
            }
            self.doom_copy(node, &mut sites[copied..], starts_here);
        }
        let first = first?;
        let id = self.add(first.function.clone(), Kind::Function);
        let node = &mut self.nodes[id];
        node.subprogram = Some(Subprogram {
            file: first.file,
            line: first.function_line,
            function: first.function,
        });
        node.sites = sites;
        node.locations = locations;
        Some(id)
    }

    /// Indexes where the code of each function in a workspace file was
    /// inlined, for finding roots' copies without reading every frame of
    /// the program for each root.
    pub fn index_inlined(&mut self, local_files: &FxHashSet<Arc<str>>) {
        let mut index: FxHashMap<(Arc<str>, u32), Vec<NodeId>> = FxHashMap::default();
        // A module shares one string per file, so a frame's file is told
        // local by its pointer, without hashing the string.
        let mut local: FxHashMap<*const u8, bool> = FxHashMap::default();
        for (n, node) in self.nodes[..self.linked].iter().enumerate() {
            for &loc in &node.locations {
                for f in self.frames(loc) {
                    let is_local = *local
                        .entry(f.file.as_ptr())
                        .or_insert_with(|| local_files.contains(&f.file));
                    if is_local {
                        let hosts = index.entry((f.file.clone(), f.function_line)).or_default();
                        if hosts.last() != Some(&n) {
                            hosts.push(n);
                        }
                    }
                }
            }
        }
        self.inlined_into = index;
    }

    /// The functions that code of a function of `file` starting on one of
    /// `lines` was inlined into, in order.
    fn hosts(&self, file: &str, lines: std::ops::RangeInclusive<u32>) -> Vec<NodeId> {
        let mut hosts: Vec<NodeId> = lines
            .filter_map(|l| self.inlined_into.get(&(Arc::from(file), l)))
            .flatten()
            .copied()
            .collect();
        hosts.sort_unstable();
        hosts.dedup();
        hosts
    }

    /// Finds which sites of a root's copy inlined into `host` only lead to
    /// a panic or abort. The host's own panic paths are not the root's: a
    /// block where the host's code runs again is where the root returned.
    fn doom_copy(&self, host: &Node, copy: &mut [Site], starts_here: &dyn Fn(&Frame) -> bool) {
        let Some(cfg) = &host.cfg else { return };
        let mut returns = vec![false; cfg.blocks.len()];
        for site in &host.sites {
            if !self.frames(site.frames).iter().any(starts_here)
                && let Some(r) = returns.get_mut(site.block as usize)
            {
                *r = true;
            }
        }
        let doomed = cfg.doomed_except(|t| self.nodes[t].noreturn, |b| returns[b]);
        for site in copy {
            site.doomed = doomed.get(site.block as usize).copied().unwrap_or(false);
        }
    }

    /// Reads what each node's name says about it, and which nodes without
    /// IR never return. Demangling tens of thousands of names takes long
    /// enough to spread over every core, each with one buffer.
    pub fn classify(&mut self, allowed: &(dyn Fn(&str) -> bool + Sync)) {
        let threads = std::thread::available_parallelism().map_or(4, NonZero::get);
        let chunk = self.nodes.len().div_ceil(threads).max(1);
        std::thread::scope(|s| {
            for nodes in self.nodes.chunks_mut(chunk) {
                s.spawn(move || {
                    let mut name = String::new();
                    for node in nodes {
                        name.clear();
                        names::display_into(&mut name, &node.symbol);
                        node.class = Class {
                            allocator: names::is_allocator(&name),
                            rust_allocator: names::is_rust_allocator(&name),
                            inert_shim: names::is_inert_shim(&name),
                            allowed: allowed(&name),
                        };
                        // Code with IR says whether it returns; precompiled
                        // code does not, so it goes by name.
                        if matches!(node.kind, Kind::Compiled | Kind::Missing)
                            && names::is_divergent(&name)
                        {
                            node.noreturn = true;
                        }
                    }
                });
            }
        });
        self.call_inlined_allocators();
        self.settle_divergence();
    }

    /// Turns the allocator's code that the compiler inlined elsewhere into
    /// calls to it. A workspace `#[global_allocator]` makes rustc define
    /// the allocator shims with IR, which LLVM can inline anywhere; what
    /// the shim's code calls is the allocator's business, and the code
    /// around it allocates. A shim inlined without a call left in it, as
    /// a bump allocator's, is a call at each place its code is.
    fn call_inlined_allocators(&mut self) {
        let shims: FxHashMap<Arc<str>, NodeId> = self.nodes[..self.linked]
            .iter()
            .enumerate()
            .filter(|(_, n)| n.kind == Kind::Function && n.class.allocator)
            .map(|(i, n)| (n.symbol.clone(), i))
            .collect();
        if shims.is_empty() {
            return;
        }
        let shim_in = |p: &Program, frames: Frames| {
            let frames_of = p.frames(frames);
            let k = frames_of
                .iter()
                .position(|f| shims.contains_key(&f.function))?;
            let outside = Frames {
                run: ir::Frames {
                    start: frames.run.start + u32::try_from(k + 1).ok()?,
                    len: frames.run.len - u32::try_from(k + 1).ok()?,
                },
                ..frames
            };
            Some((shims[&frames_of[k].function], outside))
        };
        for n in 0..self.linked {
            let mut sites = std::mem::take(&mut self.nodes[n].sites);
            for site in &mut sites {
                if let Some((shim, outside)) = shim_in(self, site.frames) {
                    site.target = Target::Call(shim);
                    site.frames = outside;
                }
            }
            let mut calls: Vec<(NodeId, Frames)> = self.nodes[n]
                .locations
                .iter()
                .filter_map(|&loc| shim_in(self, loc))
                .collect();
            calls.sort_unstable_by_key(|&(shim, f)| (shim, f.module, f.run.start, f.run.len));
            calls.dedup();
            sites.extend(calls.into_iter().map(|(shim, frames)| Site {
                frames,
                ..Site::call(shim)
            }));
            self.nodes[n].sites = sites;
        }
    }

    /// Finds which functions with IR never return because every path ends
    /// in a panic or abort, and which sites only run on the way to one.
    /// A function diverges when its entry block is doomed, which depends
    /// on the functions it calls, so this runs to a fixpoint: each pass
    /// adds a function to the divergent ones or ends.
    fn settle_divergence(&mut self) {
        let mut gated_by: Vec<(NodeId, NodeId)> = Vec::new();
        for (f, node) in self.nodes.iter().enumerate() {
            for b in node.cfg.iter().flat_map(|c| &c.blocks) {
                if let Gate::Callee(t) = b.gate {
                    gated_by.push((t, f));
                }
            }
        }
        gated_by.sort_unstable();
        gated_by.dedup();
        let mut divergent: Vec<bool> = self.nodes.iter().map(|n| n.noreturn).collect();
        let mut queue: Vec<NodeId> = (0..self.nodes.len())
            .filter(|&f| self.nodes[f].cfg.is_some())
            .collect();
        while let Some(f) = queue.pop() {
            if divergent[f] {
                continue;
            }
            let Some(cfg) = &self.nodes[f].cfg else {
                continue;
            };
            let entry_doomed = cfg.doomed(|t| divergent[t]).first() == Some(&true);
            if entry_doomed {
                divergent[f] = true;
                let start = gated_by.partition_point(|&(t, _)| t < f);
                queue.extend(
                    gated_by[start..]
                        .iter()
                        .take_while(|&&(t, _)| t == f)
                        .map(|&(_, g)| g),
                );
            }
        }
        for (node, diverges) in self.nodes.iter_mut().zip(&divergent) {
            node.noreturn = *diverges;
            let Some(cfg) = &node.cfg else { continue };
            let doomed = cfg.doomed(|t| divergent[t]);
            for site in &mut node.sites {
                site.doomed = doomed.get(site.block as usize).copied().unwrap_or(false);
            }
        }
    }

    fn add(&mut self, symbol: Arc<str>, kind: Kind) -> NodeId {
        self.nodes.push(Node {
            symbol,
            class: Class::default(),
            kind,
            subprogram: None,
            noreturn: false,
            sites: Vec::new(),
            locations: Vec::new(),
            cfg: None,
        });
        self.nodes.len() - 1
    }
}

/// A demangled path without its generic arguments: `a::f::<u8>::{closure#0}`
/// as `a::f::{closure#0}`.
fn without_generic_arguments(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut depth = 0u32;
    let mut rest = name;
    while !rest.is_empty() {
        if depth == 0 && rest.starts_with("::<") {
            depth = 1;
            rest = &rest[3..];
            continue;
        }
        let Some(c) = rest.chars().next() else { break };
        rest = &rest[c.len_utf8()..];
        match c {
            '<' if 0 < depth => depth += 1,
            '>' if 0 < depth => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects;

    fn module(text: &str) -> ir::Module {
        ir::parse(text).unwrap()
    }

    fn node(p: &Program, symbol: &str) -> NodeId {
        let found: Vec<NodeId> = (0..p.nodes.len())
            .filter(|&i| &*p.nodes[i].symbol == symbol)
            .collect();
        assert_eq!(found.len(), 1, "{symbol}: {found:?}");
        found[0]
    }

    fn calls(p: &Program, id: NodeId) -> Vec<&str> {
        p.nodes[id]
            .sites
            .iter()
            .filter_map(|s| s.target.node())
            .map(|t| &*p.nodes[t].symbol)
            .collect()
    }

    #[test]
    fn local_symbols_stay_in_their_module_and_every_global_definition_counts() {
        let a = module(
            "define void @a() {\nstart:\n  call void @helper()\n  call void @shared()\n  ret void\n}\ndefine internal void @helper() {\nstart:\n  call void @from_a()\n  ret void\n}\ndefine void @shared() {\nstart:\n  call void @first()\n  ret void\n}\n",
        );
        let b = module(
            "define void @b() {\nstart:\n  call void @helper()\n  call void @shared()\n  ret void\n}\ndefine internal void @helper() {\nstart:\n  call void @from_b()\n  ret void\n}\ndefine void @shared() {\nstart:\n  call void @second()\n  ret void\n}\n",
        );
        let p = link(vec![a, b], ObjectCode::default());
        let helpers: Vec<Vec<&str>> = [node(&p, "a"), node(&p, "b")]
            .iter()
            .map(|&f| calls(&p, p.nodes[f].sites[0].target.node().unwrap()))
            .collect();
        assert_eq!(helpers, vec![vec!["from_a"], vec!["from_b"]]);
        let shared: Vec<NodeId> = (0..p.nodes.len())
            .filter(|&i| &*p.nodes[i].symbol == "shared")
            .collect();
        let [a_shared, b_shared, any] = shared[..] else {
            panic!("want two definitions and a node for either: {shared:?}");
        };
        assert_eq!(calls(&p, a_shared), vec!["first"]);
        assert_eq!(calls(&p, b_shared), vec!["second"]);
        assert_eq!(p.nodes[any].kind, Kind::Ambiguous);
        let either: Vec<NodeId> = p.nodes[any]
            .sites
            .iter()
            .filter_map(|s| s.target.node())
            .collect();
        assert_eq!(either, vec![a_shared, b_shared]);
        let b_calls = p.nodes[node(&p, "b")].sites[1].target.node();
        assert_eq!(b_calls, Some(b_shared), "a module calls its own definition");
    }

    #[test]
    fn a_panicking_definition_does_not_hide_another_one() {
        let panics = module(
            "define void @shared() {\nstart:\n  call void @_ZN4core9panicking5panic17h0000000000000000E()\n  unreachable\n}\n",
        );
        let grows = module("define void @shared() {\nstart:\n  call void @grow()\n  ret void\n}\n");
        let caller =
            module("define void @caller() {\nstart:\n  call void @shared()\n  ret void\n}\n");
        let mut p = link(vec![panics, grows, caller], ObjectCode::default());
        p.classify(&|_| false);
        let target = p.nodes[node(&p, "caller")].sites[0].target.node().unwrap();
        assert_eq!(p.nodes[target].kind, Kind::Ambiguous);
        assert!(!p.nodes[target].noreturn);
        let reached: Vec<Vec<&str>> = p.nodes[target]
            .sites
            .iter()
            .map(|s| calls(&p, s.target.node().unwrap()))
            .collect();
        assert_eq!(reached[1], vec!["grow"]);
    }

    #[test]
    fn two_object_files_defining_a_global_keep_what_both_reference() {
        let mut compiled = ObjectCode::default();
        let global = |refs| objects::Node {
            name: Arc::from("dup"),
            global: true,
            aliases: Vec::new(),
            refs,
        };
        compiled.names = vec![Arc::from("one"), Arc::from("two")];
        compiled.nodes = vec![
            global(vec![objects::Ref::Name(0)]),
            global(vec![objects::Ref::Name(1)]),
        ];
        let caller = module("define void @caller() {\nstart:\n  call void @dup()\n  ret void\n}\n");
        let p = link(vec![caller], compiled);
        assert_eq!(calls(&p, node(&p, "dup")), vec!["one", "two"]);
    }

    #[test]
    fn a_root_inlined_without_calls_is_still_code() {
        let ir = module(
            "define i64 @caller(i64 %x) !dbg !10 {\nstart:\n  %y = add i64 %x, 1, !dbg !21\n  ret i64 %y\n}\n!1 = !DIFile(filename: \"/ws/lib.rs\", directory: \"\")\n!10 = distinct !DISubprogram(name: \"caller\", file: !1, line: 1, unit: !9)\n!11 = distinct !DISubprogram(name: \"root\", file: !1, line: 5, unit: !9)\n!20 = !DILocation(line: 2, scope: !10)\n!21 = !DILocation(line: 6, scope: !11, inlinedAt: !20)\n",
        );
        let mut p = link(vec![ir], ObjectCode::default());
        p.classify(&|_| false);
        let root = Root {
            name: "root".into(),
            line: 5,
            body: 5,
            is_async: false,
        };
        p.index_inlined(&[Arc::from("/ws/lib.rs")].into_iter().collect());
        let found = p.root_at("/ws/lib.rs", &root).unwrap();
        assert!(p.nodes[found[0]].sites.is_empty());
        assert_eq!(p.nodes[found[0]].locations.len(), 1);
    }

    #[test]
    fn an_async_body_is_found_by_name_and_place_alone() {
        // `handle`'s state machine, a generic instance's, starts on the
        // body's line; `other`'s closure there is not handle's.
        let ir = module(
            "define void @_RNCINvCsib5HXeAUJB_5small6handlehE0B4_() !dbg !11 {\nstart:\n  ret void\n}\ndefine void @_ZN5small5other28_$u7b$$u7b$closure$u7d$$u7d$17h0000000000000000E() !dbg !12 {\nstart:\n  ret void\n}\n!1 = !DIFile(filename: \"/ws/lib.rs\", directory: \"\")\n!11 = distinct !DISubprogram(name: \"{async_fn#0}\", linkageName: \"_RNCINvCsib5HXeAUJB_5small6handlehE0B4_\", file: !1, line: 4, unit: !9)\n!12 = distinct !DISubprogram(name: \"{closure#0}\", linkageName: \"_ZN5small5other28_$u7b$$u7b$closure$u7d$$u7d$17h0000000000000000E\", file: !1, line: 4, unit: !9)\n",
        );
        let mut p = link(vec![ir], ObjectCode::default());
        p.classify(&|_| false);
        let root = Root {
            name: "handle".into(),
            line: 2,
            body: 4,
            is_async: true,
        };
        p.index_inlined(&[Arc::from("/ws/lib.rs")].into_iter().collect());
        let found = p.root_at("/ws/lib.rs", &root).unwrap();
        let names: Vec<String> = found
            .iter()
            .map(|&n| names::display(&p.nodes[n].symbol))
            .collect();
        assert_eq!(names, vec!["small::handle::<u8>::{closure#0}"]);
        assert!(
            p.root_at(
                "/ws/lib.rs",
                &Root {
                    name: "missing".into(),
                    ..root
                }
            )
            .is_none()
        );
    }

    #[test]
    fn ir_wins_over_object_code_and_aliases_resolve() {
        let ir = module(
            "define void @f() {\nstart:\n  call void @g()\n  call void @alias()\n  ret void\n}\ndefine void @g() {\nstart:\n  ret void\n}\n",
        );
        let mut compiled = ObjectCode::default();
        compiled.nodes = vec![
            objects::Node {
                name: Arc::from("g"),
                global: true,
                aliases: Vec::new(),
                refs: vec![objects::Ref::Node(1)],
            },
            objects::Node {
                name: Arc::from("real"),
                global: true,
                aliases: vec![Arc::from("alias")],
                refs: Vec::new(),
            },
        ];
        let p = link(vec![ir], compiled);
        let g = node(&p, "g");
        assert_eq!(p.nodes[g].kind, Kind::Function);
        assert!(p.nodes[g].sites.is_empty());
        assert_eq!(calls(&p, node(&p, "f")), vec!["g", "real"]);
    }

    #[test]
    fn a_noreturn_declaration_proves_nothing() {
        // An `extern "C" fn enter_loop() -> !` is declared `noreturn`, but
        // may run forever rather than panic.
        let ir = module(
            "define void @f() {\nstart:\n  call void @enter_loop()\n  unreachable\n}\ndeclare void @enter_loop() #1\nattributes #1 = { noreturn }\n",
        );
        let mut p = link(vec![ir], ObjectCode::default());
        p.classify(&|_| false);
        assert!(!p.nodes[node(&p, "enter_loop")].noreturn);
        assert!(!p.nodes[node(&p, "f")].noreturn);
        assert!(!p.nodes[node(&p, "f")].sites[0].doomed);
    }

    #[test]
    fn a_function_diverges_only_if_every_path_panics() {
        // `fails` panics; `outer` only calls it, two calls from the panic;
        // `serves` loops; `root` may panic or serve.
        let ir = module(
            "define void @root(i1 %c) {\nstart:\n  br i1 %c, label %a, label %b\na:\n  call void @outer()\n  unreachable\nb:\n  call void @serves(i1 %c)\n  unreachable\n}\ndefine void @outer() {\nstart:\n  call void @fails()\n  unreachable\n}\ndefine void @fails() {\nstart:\n  call void @_ZN4core9panicking5panic17h0000000000000000E()\n  unreachable, !dbg !1\n}\ndefine void @serves(i1 %c) {\nstart:\n  br label %loop\nloop:\n  call void @work()\n  br i1 %c, label %loop, label %out\nout:\n  call void @fails()\n  unreachable\n}\n",
        );
        let mut p = link(vec![ir], ObjectCode::default());
        p.classify(&|_| false);
        let diverges: Vec<bool> = ["fails", "outer", "serves", "root"]
            .iter()
            .map(|s| p.nodes[node(&p, s)].noreturn)
            .collect();
        assert_eq!(diverges, vec![true, true, false, false]);
        let doomed: Vec<(&str, bool)> = p.nodes[node(&p, "root")]
            .sites
            .iter()
            .map(|s| (&*p.nodes[s.target.node().unwrap()].symbol, s.doomed))
            .collect();
        assert_eq!(doomed, vec![("outer", true), ("serves", false)]);
    }

    #[test]
    fn a_root_without_code_of_its_own_is_its_inlined_copies() {
        // `push`, line 9, is inlined into `root`, line 5, inlined into
        // `caller`, line 1.
        let ir = module(
            "define void @caller() !dbg !10 {\nstart:\n  call void @grow(), !dbg !22\n  call void @other(), !dbg !20\n  %x = add i64 1, 2, !dbg !21\n  ret void\n}\n!1 = !DIFile(filename: \"/ws/lib.rs\", directory: \"\")\n!10 = distinct !DISubprogram(name: \"caller\", file: !1, line: 1, unit: !9)\n!11 = distinct !DISubprogram(name: \"root\", file: !1, line: 5, unit: !9)\n!12 = distinct !DISubprogram(name: \"push\", file: !1, line: 9, unit: !9)\n!20 = !DILocation(line: 2, scope: !10)\n!21 = !DILocation(line: 6, scope: !11, inlinedAt: !20)\n!22 = !DILocation(line: 10, scope: !12, inlinedAt: !21)\n",
        );
        let mut p = link(vec![ir], ObjectCode::default());
        let directive = |line| Root {
            name: "root".into(),
            line,
            body: line,
            is_async: false,
        };
        p.index_inlined(&[Arc::from("/ws/lib.rs")].into_iter().collect());
        let roots = p.root_at("/ws/lib.rs", &directive(5)).unwrap();
        assert_eq!(roots.len(), 1);
        let root = &p.nodes[roots[0]];
        let lines = |frames| {
            p.frames(frames)
                .iter()
                .map(|f| f.line)
                .collect::<Vec<u32>>()
        };
        assert_eq!(
            lines(root.sites[0].frames),
            vec![10, 6],
            "frames stop at the root"
        );
        assert_eq!(calls(&p, roots[0]), vec!["grow"]);
        let locations: Vec<Vec<u32>> = root.locations.iter().map(|&l| lines(l)).collect();
        assert_eq!(locations, vec![vec![6], vec![10, 6]]);
        assert!(p.root_at("/ws/lib.rs", &directive(13)).is_none());
    }
}
