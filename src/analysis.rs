//! Finds the lines reachable from the roots that can allocate.
//!
//! Code in the workspace is checked line by line, using the source frames
//! the compiler recorded for each call, so a call inlined from the
//! standard library is reported on the workspace line it was inlined
//! into. Code outside the workspace is judged as a whole: a call to it is
//! reported when anything it can reach calls the allocator. Anything that
//! only runs on the way to a panic or abort is skipped.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use crate::ir::Frame;
use crate::names;
use crate::program::{Kind, Node, NodeId, Program, Site};

pub struct Input<'a> {
    pub program: &'a Program,
    pub roots: &'a [NodeId],
    /// Whether a source file belongs to the workspace.
    pub local_file: &'a dyn Fn(&str) -> bool,
    /// Lines whose allocations, and whatever they call, are allowed.
    pub exempt: &'a HashSet<(String, u32)>,
    /// Functions outside the workspace to take as allocating nothing.
    pub allowed: &'a dyn Fn(&str) -> bool,
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub findings: Vec<Finding>,
    /// Each exempt line the check reached, with what it let through.
    pub exemptions: BTreeMap<(String, u32), BTreeSet<Reason>>,
    /// Allowlisted functions the check relied on.
    pub allowed_used: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub file: String,
    pub line: u32,
    pub function: String,
    pub reasons: BTreeSet<Reason>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    /// Calls the allocator directly.
    Allocates,
    /// Calls, or passes along, a function that can reach the allocator.
    /// `path` runs from that function to the allocator.
    Calls {
        callee: String,
        by_reference: bool,
        path: Vec<String>,
    },
    /// Calls a function through a pointer the check cannot follow.
    Indirect,
    /// Calls a workspace function an exemption keeps from being checked.
    Unchecked { callee: String },
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reason::Allocates => write!(f, "allocates"),
            Reason::Calls {
                callee,
                by_reference: false,
                ..
            } => write!(f, "calls {callee}"),
            Reason::Calls {
                callee,
                by_reference: true,
                ..
            } => write!(f, "passes {callee}, which allocates"),
            Reason::Indirect => write!(f, "call with no known callee"),
            Reason::Unchecked { callee } => write!(f, "calls {callee}, which is not checked"),
        }
    }
}

#[derive(Clone, Copy)]
enum Why {
    Allocator,
    Missing,
    Via(NodeId),
}

pub fn check(input: &Input) -> Outcome {
    let p = input.program;
    let local_node: Vec<bool> = p
        .nodes
        .iter()
        .map(|n| {
            n.kind == Kind::Function
                && n.subprogram
                    .as_ref()
                    .is_some_and(|s| (input.local_file)(&s.file))
        })
        .collect();
    let allowed: Vec<bool> = p.nodes.iter().map(|n| (input.allowed)(&n.name)).collect();
    let why = allocating(input, &local_node, &allowed);

    let mut outcome = Outcome::default();
    let mut findings: BTreeMap<(String, u32), Finding> = BTreeMap::new();
    let mut seen = vec![false; p.nodes.len()];
    let mut queue: VecDeque<NodeId> = VecDeque::new();
    for &r in input.roots {
        if !seen[r] {
            seen[r] = true;
            queue.push_back(r);
        }
    }
    let mut push = |queue: &mut VecDeque<NodeId>, t: NodeId| {
        if !seen[t] {
            seen[t] = true;
            queue.push_back(t);
        }
    };

    let mut reached: HashSet<(String, u32)> = HashSet::new();
    while let Some(n) = queue.pop_front() {
        let node = &p.nodes[n];
        for loc in &node.locations {
            for f in loc.iter().filter(|f| (input.local_file)(&f.file)) {
                let key = (f.file.to_string(), f.line);
                if input.exempt.contains(&key) {
                    reached.insert(key);
                }
            }
        }
        for site in &node.sites {
            if site.doomed {
                continue;
            }
            let target = site.target.map(|t| (t, &p.nodes[t]));
            if target.is_some_and(|(_, t)| t.noreturn) {
                continue;
            }
            if let Some((t, _)) = target
                && allowed[t]
            {
                outcome.allowed_used.insert(p.nodes[t].name.clone());
                continue;
            }
            let Some((frames, local)) = local_frame(site, node, local_node[n], input.local_file)
            else {
                if let Some((t, _)) = target {
                    push(&mut queue, t);
                }
                continue;
            };
            // An allowed function the compiler inlined into this line.
            if let Some(f) = frames[..local]
                .iter()
                .find(|f| (input.allowed)(&f.function))
            {
                outcome.allowed_used.insert(f.function.to_string());
                continue;
            }
            let reason = match target {
                None => Some(Reason::Indirect),
                Some((t, _)) if local_node[t] => None,
                Some((_, tn)) if names::is_allocator(&tn.name) && local == 0 => {
                    Some(Reason::Allocates)
                }
                Some((t, _)) => why[t].map(|_| {
                    let mut path: Vec<String> = frames[..local]
                        .iter()
                        .rev()
                        .map(|f| f.function.to_string())
                        .collect();
                    path.extend(explain(p, &why, t));
                    Reason::Calls {
                        callee: path.first().cloned().unwrap_or_default(),
                        by_reference: !site.call,
                        path,
                    }
                }),
            };
            if let Some(line) = exempt_line(&frames, input) {
                let covered = outcome.exemptions.entry(line).or_default();
                match (reason, target) {
                    (Some(r), _) => insert(covered, r),
                    (None, Some((t, tn))) if local_node[t] => insert(
                        covered,
                        Reason::Unchecked {
                            callee: tn.name.clone(),
                        },
                    ),
                    _ => {}
                }
                continue;
            }
            if let Some((t, _)) = target {
                push(&mut queue, t);
            }
            if let Some(reason) = reason {
                record(&mut findings, &frames[local], reason);
            }
        }
    }
    for line in reached {
        outcome.exemptions.entry(line).or_default();
    }
    outcome.findings = findings.into_values().collect();
    outcome
}

/// The frames of a site and the index of the innermost one in the
/// workspace, or None when the site is in code outside it.
fn local_frame(
    site: &Site,
    node: &Node,
    node_is_local: bool,
    local_file: &dyn Fn(&str) -> bool,
) -> Option<(Vec<Frame>, usize)> {
    if let Some(i) = site.frames.iter().position(|f| local_file(&f.file)) {
        return Some((site.frames.to_vec(), i));
    }
    if !node_is_local {
        return None;
    }
    // A workspace function's code without a source line: blame its header.
    let sp = node.subprogram.as_ref()?;
    let mut frames = site.frames.to_vec();
    frames.push(Frame {
        file: sp.file.clone(),
        line: sp.line,
        function: sp.function.clone(),
        function_line: sp.line,
    });
    let i = frames.len() - 1;
    Some((frames, i))
}

fn exempt_line(frames: &[Frame], input: &Input) -> Option<(String, u32)> {
    frames
        .iter()
        .map(|f| (f.file.to_string(), f.line))
        .find(|key| input.exempt.contains(key))
}

fn record(findings: &mut BTreeMap<(String, u32), Finding>, frame: &Frame, reason: Reason) {
    let finding = findings
        .entry((frame.file.to_string(), frame.line))
        .or_insert_with(|| Finding {
            file: frame.file.to_string(),
            line: frame.line,
            function: frame.function.to_string(),
            reasons: BTreeSet::new(),
        });
    insert(&mut finding.reasons, reason);
}

/// Adds a reason unless one that reads the same is there: two ways to the
/// allocator through the same call are one reason.
fn insert(reasons: &mut BTreeSet<Reason>, reason: Reason) {
    let text = reason.to_string();
    if !reasons.iter().any(|r| r.to_string() == text) {
        reasons.insert(reason);
    }
}

/// For each node outside the workspace, whether it can reach the
/// allocator, and the next step on one way there. A workspace function
/// does not count: its own lines are checked where it is reached.
fn allocating(input: &Input, local_node: &[bool], allowed: &[bool]) -> Vec<Option<Why>> {
    let p = input.program;
    let mut why: Vec<Option<Why>> = vec![None; p.nodes.len()];
    let mut callers: Vec<Vec<NodeId>> = vec![Vec::new(); p.nodes.len()];
    let mut queue = VecDeque::new();
    for (n, node) in p.nodes.iter().enumerate() {
        if allowed[n] || local_node[n] || node.noreturn {
            continue;
        }
        if names::is_allocator(&node.name) {
            why[n] = Some(Why::Allocator);
            queue.push_back(n);
            continue;
        }
        if node.kind == Kind::Missing
            && names::is_rust(&node.symbol)
            && !names::is_inert_shim(&node.name)
        {
            why[n] = Some(Why::Missing);
            queue.push_back(n);
            continue;
        }
        for site in &node.sites {
            let Some(t) = site.target else { continue };
            if site.doomed || site.frames.iter().any(|f| (input.local_file)(&f.file)) {
                continue;
            }
            callers[t].push(n);
        }
    }
    while let Some(t) = queue.pop_front() {
        for &n in &callers[t] {
            if why[n].is_none() && !p.nodes[t].noreturn {
                why[n] = Some(Why::Via(t));
                queue.push_back(n);
            }
        }
    }
    why
}

/// The way from `start` to the allocator, as function names, skipping
/// data such as vtables.
fn explain(p: &Program, why: &[Option<Why>], start: NodeId) -> Vec<String> {
    let mut path = Vec::new();
    let mut n = start;
    for _ in 0..64 {
        let node = &p.nodes[n];
        if node.kind != Kind::Data {
            path.push(node.name.clone());
        }
        match why[n] {
            Some(Why::Via(next)) => n = next,
            Some(Why::Missing) => {
                path.push("(no code found)".to_string());
                break;
            }
            _ => break,
        }
    }
    path
}
