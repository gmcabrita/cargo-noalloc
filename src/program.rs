//! One graph of all the code a build links: functions and data from the
//! IR of every crate cargo compiled, and from the object code of the
//! precompiled standard library, with each reference resolved to the node
//! that defines it.

use std::sync::Arc;

use crate::hash::FxHashMap;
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
    /// Never returns: a panic or abort entry point.
    pub noreturn: bool,
    pub sites: Vec<Site>,
    /// The source frames of every instruction of a function with IR.
    pub locations: Vec<Frames>,
}

/// What a node's name says about it, found by [`Program::classify`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Class {
    /// An entry point of the allocator.
    pub allocator: bool,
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
        if !local && self.globals.contains_key(name) {
            return None;
        }
        let id = self.p.add(name.clone(), kind);
        if !local {
            self.globals.insert(name.clone(), id);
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
                self.p.nodes[id].noreturn = f.noreturn;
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
                    doomed: s.doomed,
                })
                .collect();
            self.p.nodes[id].sites = sites;
            self.p.nodes[id].locations = f.locations.into_iter().map(frames).collect();
        }
        for (g, id) in m.globals.iter().zip(&d.globals) {
            let Some(id) = *id else { continue };
            let sites = g
                .refs
                .iter()
                .map(|&r| Site {
                    target: Target::Ref(self.resolve(&m.names, &mut d.ids, r)),
                    frames: Frames::default(),
                    doomed: false,
                })
                .collect();
            self.p.nodes[id].sites = sites;
        }
        for &sym in &m.noreturn_declarations {
            let id = self.resolve(&m.names, &mut d.ids, sym);
            let node = &self.p.nodes[id];
            if matches!(node.kind, Kind::Compiled | Kind::Missing) {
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
                    doomed: false,
                });
            }
            self.p.nodes[id].sites = sites;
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
    /// The functions to check for a root whose source starts on `line` of
    /// `file`: its instances, or the copies the compiler inlined. None
    /// when the compiler left no code for it.
    pub fn root_at(&mut self, file: &str, line: u32) -> Option<Vec<NodeId>> {
        let found = self.functions_at(file, line);
        if !found.is_empty() {
            return Some(found);
        }
        self.add_inlined_copies(file, line).map(|id| vec![id])
    }

    /// The compiled functions whose source starts on `line` of `file`: one
    /// for a plain function, one per instance for a generic one.
    pub fn functions_at(&self, file: &str, line: u32) -> Vec<NodeId> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.kind == Kind::Function)
            .filter(|(_, n)| {
                n.subprogram
                    .as_ref()
                    .is_some_and(|s| s.line == line && &*s.file == file)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// The frames of a run.
    pub fn frames(&self, frames: Frames) -> &[Frame] {
        if frames.run.len == 0 {
            return &[];
        }
        &self.frames[frames.module as usize][frames.run.range()]
    }

    /// A function for the code of every copy of the function starting on
    /// `line` of `file` that the compiler inlined into another, for a
    /// function it never emitted on its own. None when there is no copy.
    pub fn add_inlined_copies(&mut self, file: &str, line: u32) -> Option<NodeId> {
        let starts_here = |f: &Frame| f.function_line == line && &*f.file == file;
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
        let mut function = None;
        for node in &self.nodes {
            for &loc in &node.locations {
                if let Some(k) = self.frames(loc).iter().position(starts_here) {
                    locations.push(up_to(loc, k));
                }
            }
            for site in &node.sites {
                let frames = self.frames(site.frames);
                let Some(k) = frames.iter().position(starts_here) else {
                    continue;
                };
                function.get_or_insert_with(|| frames[k].function.clone());
                sites.push(Site {
                    frames: up_to(site.frames, k),
                    ..site.clone()
                });
            }
        }
        let function = function?;
        let id = self.add(function.clone(), Kind::Function);
        let node = &mut self.nodes[id];
        node.subprogram = Some(Subprogram {
            file: file.into(),
            line,
            function,
        });
        node.sites = sites;
        node.locations = locations;
        Some(id)
    }

    /// Reads what each node's name says about it, and which nodes without
    /// IR never return. Demangling tens of thousands of names takes long
    /// enough to spread over every core, each with one buffer.
    pub fn classify(&mut self, allowed: &(dyn Fn(&str) -> bool + Sync)) {
        let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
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
    fn local_symbols_stay_in_their_module_and_the_first_global_wins() {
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
        assert_eq!(calls(&p, node(&p, "shared")), vec!["first"]);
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
    fn a_declaration_makes_only_code_without_ir_divergent() {
        let ir = module(
            "define void @f() {\nstart:\n  call void @stop()\n  call void @__rust_alloc()\n  call void @g()\n  ret void\n}\ndefine void @g() {\nstart:\n  ret void\n}\ndeclare void @stop() #1\ndeclare void @__rust_alloc() #1\ndeclare void @g() #1\nattributes #1 = { noreturn }\n",
        );
        let mut p = link(vec![ir], ObjectCode::default());
        p.classify(&|_| false);
        let noreturn: Vec<bool> = ["stop", "__rust_alloc", "g"]
            .iter()
            .map(|s| p.nodes[node(&p, s)].noreturn)
            .collect();
        assert_eq!(noreturn, vec![true, false, false]);
    }

    #[test]
    fn a_root_without_code_of_its_own_is_its_inlined_copies() {
        let ir = module(
            "define void @caller() !dbg !10 {\nstart:\n  call void @push(), !dbg !21\n  call void @other(), !dbg !20\n  ret void\n}\n!1 = !DIFile(filename: \"/ws/lib.rs\", directory: \"\")\n!10 = distinct !DISubprogram(name: \"caller\", file: !1, line: 1, unit: !9)\n!11 = distinct !DISubprogram(name: \"root\", file: !1, line: 5, unit: !9)\n!20 = !DILocation(line: 2, scope: !10)\n!21 = !DILocation(line: 6, scope: !11, inlinedAt: !20)\n",
        );
        let mut p = link(vec![ir], ObjectCode::default());
        let roots = p.root_at("/ws/lib.rs", 5).unwrap();
        assert_eq!(roots.len(), 1);
        let root = &p.nodes[roots[0]];
        let frames: Vec<u32> = p
            .frames(root.sites[0].frames)
            .iter()
            .map(|f| f.line)
            .collect();
        assert_eq!(frames, vec![6], "frames stop at the root");
        assert_eq!(calls(&p, roots[0]), vec!["push"]);
        assert!(p.root_at("/ws/lib.rs", 9).is_none());
    }
}
