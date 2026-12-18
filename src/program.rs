//! One graph of all the code a build links: functions and data from the
//! IR of every crate cargo compiled, and from the object code of the
//! precompiled standard library, with each reference resolved to the node
//! that defines it.

use std::collections::HashMap;
use std::sync::Arc;

use crate::ir::{self, Frame, Subprogram, Target};
use crate::names;
use crate::objects::{self, ObjectCode};

pub type NodeId = usize;

#[derive(Debug, Default)]
pub struct Program {
    pub nodes: Vec<Node>,
}

#[derive(Debug)]
pub struct Node {
    pub symbol: String,
    pub name: String,
    pub kind: Kind,
    pub subprogram: Option<Subprogram>,
    /// Never returns: a panic or abort entry point.
    pub noreturn: bool,
    pub sites: Vec<Site>,
    /// The source frames of every instruction of a function with IR.
    pub locations: Vec<Arc<[Frame]>>,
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

#[derive(Debug, Clone)]
pub struct Site {
    /// None for a call through a pointer.
    pub target: Option<NodeId>,
    pub call: bool,
    pub frames: Arc<[Frame]>,
    pub doomed: bool,
}

pub fn link(modules: Vec<ir::Module>, compiled: ObjectCode) -> Program {
    let mut l = Linker::default();
    // Definitions first, so every reference resolves to one.
    let defined = l.define_modules(&modules);
    let compiled_ids = l.define_compiled(&compiled);
    l.connect_modules(modules, defined.functions, defined.globals);
    l.connect_compiled(compiled, &compiled_ids);
    for name in defined.noreturn {
        if let Some(&id) = l.globals.get(&name) {
            l.p.nodes[id].noreturn = true;
        }
    }
    // Code with IR says whether it returns; precompiled code does not.
    for node in &mut l.p.nodes {
        if matches!(node.kind, Kind::Compiled | Kind::Missing) && names::is_divergent(&node.name) {
            node.noreturn = true;
        }
    }
    l.p
}

#[derive(Default)]
struct Linker {
    p: Program,
    globals: HashMap<String, NodeId>,
    /// Local symbols by module index and name.
    locals: HashMap<(usize, String), NodeId>,
}

/// The nodes for the modules' definitions, in the modules' order: None for
/// a global symbol an earlier module defined.
struct Defined {
    functions: Vec<Option<NodeId>>,
    globals: Vec<Option<NodeId>>,
    /// Declarations that never return.
    noreturn: Vec<String>,
}

impl Linker {
    fn define(&mut self, module: usize, sym: &ir::Symbol, kind: Kind) -> Option<NodeId> {
        if !sym.local && self.globals.contains_key(&sym.name) {
            return None;
        }
        let id = self.p.add(&sym.name, kind);
        if sym.local {
            self.locals.insert((module, sym.name.clone()), id);
        } else {
            self.globals.insert(sym.name.clone(), id);
        }
        Some(id)
    }

    /// The node a module's reference names, or a missing node for a name
    /// nothing defines. Precompiled code has no module.
    fn resolve(&mut self, module: Option<usize>, name: &str, local: bool) -> NodeId {
        if local
            && let Some(m) = module
            && let Some(&id) = self.locals.get(&(m, name.to_string()))
        {
            return id;
        }
        if let Some(&id) = self.globals.get(name) {
            return id;
        }
        let id = self.p.add(name, Kind::Missing);
        self.globals.insert(name.to_string(), id);
        id
    }

    fn define_modules(&mut self, modules: &[ir::Module]) -> Defined {
        let mut defined = Defined {
            functions: Vec::new(),
            globals: Vec::new(),
            noreturn: Vec::new(),
        };
        for (m, module) in modules.iter().enumerate() {
            for f in &module.functions {
                let id = self.define(m, &f.symbol, Kind::Function);
                if let Some(id) = id {
                    self.p.nodes[id].subprogram = f.subprogram.clone();
                    self.p.nodes[id].noreturn = f.noreturn;
                }
                defined.functions.push(id);
            }
            for g in &module.globals {
                defined.globals.push(self.define(m, &g.symbol, Kind::Data));
            }
            defined.noreturn.extend(
                module
                    .declarations
                    .iter()
                    .filter(|d| d.noreturn)
                    .map(|d| d.name.clone()),
            );
        }
        defined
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
                        let id = self.p.add(&node.name, Kind::Compiled);
                        self.globals.insert(node.name.clone(), id);
                        id
                    }
                }
            } else {
                self.p.add(&node.name, Kind::Compiled)
            };
            for alias in &node.aliases {
                self.globals.entry(alias.clone()).or_insert(id);
            }
            ids.push(id);
        }
        ids
    }

    fn connect_modules(
        &mut self,
        modules: Vec<ir::Module>,
        function_ids: Vec<Option<NodeId>>,
        global_ids: Vec<Option<NodeId>>,
    ) {
        let mut fi = function_ids.into_iter();
        let mut gi = global_ids.into_iter();
        for (m, module) in modules.into_iter().enumerate() {
            for f in module.functions {
                let Some(id) = fi.next().flatten() else {
                    continue;
                };
                let sites = f.sites.into_iter().map(|s| self.site(m, s)).collect();
                self.p.nodes[id].sites = sites;
                self.p.nodes[id].locations = f.locations;
            }
            for g in module.globals {
                let Some(id) = gi.next().flatten() else {
                    continue;
                };
                let sites = g
                    .refs
                    .iter()
                    .map(|r| Site {
                        target: Some(self.resolve(Some(m), &r.name, r.local)),
                        call: false,
                        frames: Arc::from(Vec::new()),
                        doomed: false,
                    })
                    .collect();
                self.p.nodes[id].sites = sites;
            }
        }
    }

    fn site(&mut self, module: usize, s: ir::Site) -> Site {
        let (target, call) = match &s.target {
            Target::Call(sym) => (Some(self.resolve(Some(module), &sym.name, sym.local)), true),
            Target::Ref(sym) => (
                Some(self.resolve(Some(module), &sym.name, sym.local)),
                false,
            ),
            Target::Indirect => (None, true),
        };
        Site {
            target,
            call,
            frames: s.frames,
            doomed: s.doomed || s.noreturn,
        }
    }

    /// Adds the references of object code that IR does not define.
    fn connect_compiled(&mut self, compiled: ObjectCode, ids: &[NodeId]) {
        let empty: Arc<[Frame]> = Arc::from(Vec::new());
        for (node, &id) in compiled.nodes.into_iter().zip(ids) {
            if self.p.nodes[id].kind != Kind::Compiled {
                continue;
            }
            let sites = node
                .refs
                .into_iter()
                .map(|r| Site {
                    target: Some(match r {
                        objects::Ref::Node(k) => ids[k],
                        objects::Ref::Name(name) => self.resolve(None, &name, false),
                    }),
                    call: true,
                    frames: empty.clone(),
                    doomed: false,
                })
                .collect();
            self.p.nodes[id].sites = sites;
        }
    }
}

impl Program {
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

    /// A function for the code of every copy of the function starting on
    /// `line` of `file` that the compiler inlined into another, for a
    /// function it never emitted on its own. None when there is no copy.
    pub fn add_inlined_copies(&mut self, file: &str, line: u32) -> Option<NodeId> {
        let mut sites = Vec::new();
        let mut locations = Vec::new();
        let mut function = None;
        let starts_here = |f: &Frame| f.function_line == line && &*f.file == file;
        for node in &self.nodes {
            for loc in &node.locations {
                if let Some(k) = loc.iter().position(starts_here) {
                    locations.push(Arc::from(&loc[..=k]));
                }
            }
            for site in &node.sites {
                let Some(k) = site
                    .frames
                    .iter()
                    .position(|f| f.function_line == line && &*f.file == file)
                else {
                    continue;
                };
                function.get_or_insert_with(|| site.frames[k].function.clone());
                sites.push(Site {
                    frames: Arc::from(&site.frames[..=k]),
                    ..site.clone()
                });
            }
        }
        let function = function?;
        let id = self.add(&function, Kind::Function);
        let node = &mut self.nodes[id];
        node.name = function.to_string();
        node.subprogram = Some(Subprogram {
            file: file.into(),
            line,
            function,
        });
        node.sites = sites;
        node.locations = locations;
        Some(id)
    }

    fn add(&mut self, symbol: &str, kind: Kind) -> NodeId {
        self.nodes.push(Node {
            symbol: symbol.to_string(),
            name: names::display(symbol),
            kind,
            subprogram: None,
            noreturn: false,
            sites: Vec::new(),
            locations: Vec::new(),
        });
        self.nodes.len() - 1
    }
}
