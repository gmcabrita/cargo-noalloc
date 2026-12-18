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
    /// Nodes without IR that a declaration says never return, applied by
    /// [`Program::classify`] unless they are the allocator.
    declared_noreturn: Vec<NodeId>,
    /// The allocator shims with IR, which a workspace `#[global_allocator]`
    /// makes rustc define, and whose code it can inline anywhere.
    allocator_functions: FxHashSet<Arc<str>>,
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
    /// The control flow of a function with IR, until
    /// [`Program::classify`] has used it to find the doomed sites.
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
    for (first, other) in std::mem::take(&mut l.duplicates) {
        l.p.nodes[first].sites.push(Site {
            target: Target::Call(other),
            frames: Frames::default(),
            block: crate::cfg::UNKNOWN,
            doomed: false,
        });
    }
    l.p.declared_noreturn = defined
        .iter()
        .flat_map(|d| d.noreturn.iter().copied())
        .collect();
    l.p
}

#[derive(Default)]
struct Linker {
    p: Program,
    globals: FxHashMap<Arc<str>, NodeId>,
    /// Each later definition of a global, after the first one.
    duplicates: Vec<(NodeId, NodeId)>,
}

/// A module's symbols, by [`Sym`], once resolved to nodes.
struct Defined {
    ids: Vec<Option<NodeId>>,
    /// The node of each function, or None for a global symbol an earlier
    /// module defined.
    functions: Vec<Option<NodeId>>,
    globals: Vec<Option<NodeId>>,
    /// Nodes without IR that a declaration says never return.
    noreturn: Vec<NodeId>,
}

impl Linker {
    fn define(
        &mut self,
        names: &[Arc<str>],
        ids: &mut [Option<NodeId>],
        sym: Sym,
        local: bool,
        kind: Kind,
    ) -> Option<NodeId> {
        let name = &names[sym as usize];
        let id = self.p.add(name.clone(), kind);
        if !local {
            // Two modules can define one global: two binaries or cdylibs
            // with the same exported name, or the instances of an inline
            // function. Each module keeps its own; a call from elsewhere
            // reaches the first, which then reaches the others.
            match self.globals.get(name) {
                Some(&first) => self.duplicates.push((first, id)),
                None => {
                    self.globals.insert(name.clone(), id);
                }
            }
        }
        ids[sym as usize] = Some(id);
        Some(id)
    }

    fn define_module(&mut self, m: &ir::Module) -> Defined {
        let mut ids = vec![None; m.names.len()];
        let mut functions = Vec::with_capacity(m.functions.len());
        for f in &m.functions {
            let id = self.define(&m.names, &mut ids, f.name, f.local, Kind::Function);
            if let Some(id) = id {
                self.p.nodes[id].subprogram = f.subprogram.clone();
            }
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
            noreturn: Vec::new(),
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
        for (f, id) in m.functions.into_iter().zip(&d.functions) {
            let Some(id) = *id else { continue };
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
        for (g, id) in m.globals.iter().zip(&d.globals) {
            let Some(id) = *id else { continue };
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
        for &sym in &m.noreturn_declarations {
            let id = self.resolve(&m.names, &mut d.ids, sym);
            // Only for code nowhere to be found: a declaration must not
            // change what code with IR or object code does.
            if self.p.nodes[id].kind == Kind::Missing {
                d.noreturn.push(id);
            }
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
        let (line, body) = (root.line, root.body);
        let mut found = self.functions_at(file, |f| f == line);
        let own = |f: &Frame| f.function_line == line && &*f.file == file;
        let copies = self.add_inlined_copies(&own, &found);
        if line < body {
            let split = self.split_off(file, root);
            found.extend(
                self.functions_at(file, |f| line < f && f <= body)
                    .into_iter()
                    .filter(|&n| split.contains(&self.nodes[n].symbol)),
            );
            let in_split = |f: &Frame| &*f.file == file && split.contains(&f.function);
            found.extend(self.add_inlined_copies(&in_split, &found));
        }
        found.extend(copies);
        (!found.is_empty()).then_some(found)
    }

    /// The compiled functions of `file` whose source starts on a line
    /// that `at` accepts.
    fn functions_at(&self, file: &str, at: impl Fn(u32) -> bool) -> Vec<NodeId> {
        self.nodes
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

    /// The symbols of the functions the compiler split off a root's body:
    /// named as one of its closures, and starting after the signature's
    /// first line, up to the body's `{`.
    fn split_off(&self, file: &str, root: &Root) -> FxHashSet<Arc<str>> {
        let in_signature = |line: u32, f: &str| line > root.line && line <= root.body && f == file;
        let mut candidates: FxHashSet<&Arc<str>> = FxHashSet::default();
        candidates.extend(
            self.frames
                .iter()
                .flatten()
                .filter(|f| in_signature(f.function_line, &f.file))
                .map(|f| &f.function),
        );
        candidates.extend(
            self.nodes
                .iter()
                .filter_map(|n| n.subprogram.as_ref())
                .filter(|s| in_signature(s.line, &s.file))
                .map(|s| &s.function),
        );
        let closure_of = format!("{}::{{", root.name);
        candidates
            .into_iter()
            .filter(|c| {
                let name = names::display(c);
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
    fn add_inlined_copies(
        &mut self,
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
        for (n, node) in self.nodes.iter().enumerate() {
            if instances.contains(&n) {
                continue;
            }
            for &loc in &node.locations {
                let frames = self.frames(loc);
                if let Some(k) = frames.iter().position(starts_here) {
                    // A copy without calls still has code, and needs a name.
                    first.get_or_insert_with(|| frames[k].clone());
                    locations.push(up_to(loc, k));
                }
            }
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
        // A declaration never makes the allocator divergent.
        for &id in &self.declared_noreturn {
            let node = &mut self.nodes[id];
            node.noreturn |= !node.class.allocator;
        }
        self.allocator_functions = self
            .nodes
            .iter()
            .filter(|n| n.kind == Kind::Function && n.class.allocator)
            .map(|n| n.symbol.clone())
            .collect();
        self.settle_divergence();
    }

    /// Where in a site's frames the allocator's inlined code ends: the
    /// index of the frame of an allocator shim, if any.
    pub fn allocator_frame(&self, frames: &[Frame]) -> Option<usize> {
        if self.allocator_functions.is_empty() {
            return None;
        }
        frames
            .iter()
            .position(|f| self.allocator_functions.contains(&f.function))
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
            let Some(cfg) = node.cfg.take() else { continue };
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
        assert_eq!(calls(&p, shared[0]), vec!["first", "shared"]);
        assert_eq!(calls(&p, shared[1]), vec!["second"]);
        let b_calls = p.nodes[node(&p, "b")].sites[1].target.node();
        assert_eq!(
            b_calls,
            Some(shared[1]),
            "a module calls its own definition"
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
    fn a_declaration_makes_only_missing_code_divergent() {
        let declares = module(
            "define void @f() {\nstart:\n  call void @stop()\n  call void @__rust_alloc()\n  call void @g()\n  call void @compiled()\n  ret void\n}\ndeclare void @stop() #1\ndeclare void @__rust_alloc() #1\ndeclare void @g() #1\ndeclare void @compiled() #1\nattributes #1 = { noreturn }\n",
        );
        let defines = module("define void @g() {\nstart:\n  ret void\n}\n");
        let mut compiled = ObjectCode::default();
        compiled.nodes = vec![objects::Node {
            name: Arc::from("compiled"),
            global: true,
            aliases: Vec::new(),
            refs: Vec::new(),
        }];
        let mut p = link(vec![declares, defines], compiled);
        p.classify(&|_| false);
        let noreturn: Vec<bool> = ["stop", "__rust_alloc", "g", "compiled"]
            .iter()
            .map(|s| p.nodes[node(&p, s)].noreturn)
            .collect();
        assert_eq!(noreturn, vec![true, false, false, false]);
    }

    #[test]
    fn a_function_diverges_only_if_every_path_panics() {
        let ir = module(
            "define void @fails() {\nstart:\n  call void @panic()\n  unreachable\n}\ndefine void @serves(i1 %c) {\nstart:\n  br label %loop\nloop:\n  call void @work()\n  br i1 %c, label %loop, label %out\nout:\n  call void @fails()\n  unreachable\n}\ndefine void @root(i1 %c) {\nstart:\n  br i1 %c, label %a, label %b\na:\n  call void @fails()\n  unreachable\nb:\n  call void @serves(i1 %c)\n  unreachable\n}\ndeclare void @panic() #1\ndeclare void @work()\nattributes #1 = { noreturn }\n",
        );
        let mut p = link(vec![ir], ObjectCode::default());
        p.classify(&|_| false);
        let diverges: Vec<bool> = ["fails", "serves", "root"]
            .iter()
            .map(|s| p.nodes[node(&p, s)].noreturn)
            .collect();
        assert_eq!(diverges, vec![true, false, false]);
        let doomed: Vec<(&str, bool)> = p.nodes[node(&p, "root")]
            .sites
            .iter()
            .map(|s| (&*p.nodes[s.target.node().unwrap()].symbol, s.doomed))
            .collect();
        assert_eq!(doomed, vec![("fails", true), ("serves", false)]);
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
        };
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
