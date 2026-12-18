//! Finds the lines reachable from the roots that can allocate.
//!
//! Code in the workspace is checked line by line, using the source frames
//! the compiler recorded for each call, so a call inlined from the
//! standard library is reported on the workspace line it was inlined
//! into. Code outside the workspace is judged as a whole: a call to it is
//! reported when anything it can reach calls the allocator. Anything that
//! only runs on the way to a panic or abort is skipped.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use crate::hash::{FxHashMap, FxHashSet};
use crate::ir::Frame;
use crate::names;
use crate::program::{Frames, Kind, Node, NodeId, Program, Site, Target};

/// Steps of a call path to print before cutting it short.
const PATH_STEPS_MAX: usize = 64;

/// A line of a source file.
pub type Line = (Arc<str>, u32);

pub struct Input<'a> {
    pub program: &'a Program,
    pub roots: &'a [NodeId],
    /// The source files that belong to the workspace.
    pub local_files: &'a FxHashSet<Arc<str>>,
    /// Lines whose allocations, and whatever they call, are allowed.
    pub exempt: &'a FxHashSet<Line>,
    /// Functions outside the workspace to take as allocating nothing,
    /// for frames the compiler inlined. The same predicate classified the
    /// program's nodes as allowed.
    pub allowed: &'a dyn Fn(&str) -> bool,
}

impl Input<'_> {
    fn is_local(&self, file: &str) -> bool {
        self.local_files.contains(file)
    }
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub findings: Vec<Finding>,
    /// Each exempt line the check reached, with what it let through.
    pub exemptions: BTreeMap<Line, BTreeSet<Reason>>,
    /// Allowlisted functions the check relied on.
    pub allowed_used: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub file: Arc<str>,
    pub line: u32,
    /// The symbol of the function the line belongs to. Of a generic
    /// function's instances, the first by symbol, so the output does not
    /// depend on the order the check meets them in.
    pub function: Arc<str>,
    /// Each reason, with the call path from its callee to the allocator
    /// for a call.
    pub reasons: BTreeMap<Reason, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    /// Calls the allocator directly.
    Allocates,
    /// Calls, or passes along, a function that can reach the allocator.
    Calls { callee: String, by_reference: bool },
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
            } => write!(f, "calls {callee}"),
            Reason::Calls {
                callee,
                by_reference: true,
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
            // A workspace `#[global_allocator]` makes rustc define the
            // allocator shims in the workspace; they stay the allocator.
            n.kind == Kind::Function
                && !n.class.allocator
                && n.subprogram
                    .as_ref()
                    .is_some_and(|s| input.is_local(&s.file))
        })
        .collect();
    let why = allocating(input, &local_node);
    let mut walk = Walk {
        input,
        local_node: &local_node,
        why: &why,
        outcome: Outcome::default(),
        findings: BTreeMap::new(),
        seen: vec![false; p.nodes.len()],
        queue: VecDeque::new(),
        allowed_symbols: FxHashMap::default(),
    };
    for &r in input.roots {
        walk.push(r);
    }
    while let Some(n) = walk.queue.pop_front() {
        walk.note_exempt_lines(&p.nodes[n]);
        for site in &p.nodes[n].sites {
            walk.visit(n, site);
        }
    }
    walk.outcome.findings = walk.findings.into_values().collect();
    walk.outcome
}

/// The walk from the roots through the code they reach.
struct Walk<'a> {
    input: &'a Input<'a>,
    local_node: &'a [bool],
    why: &'a [Option<Why>],
    outcome: Outcome,
    findings: BTreeMap<Line, Finding>,
    seen: Vec<bool>,
    queue: VecDeque<NodeId>,
    allowed_symbols: FxHashMap<Arc<str>, bool>,
}

impl Walk<'_> {
    /// Whether the allowlist allows a function by its symbol. Each symbol
    /// is demangled once.
    fn is_allowed(&mut self, symbol: &Arc<str>) -> bool {
        if let Some(&known) = self.allowed_symbols.get(symbol) {
            return known;
        }
        let allowed = (self.input.allowed)(&names::display(symbol));
        self.allowed_symbols.insert(symbol.clone(), allowed);
        allowed
    }

    /// Queues a node to walk. The allocator's own code is not the
    /// workspace's to check, even when the workspace defines it.
    fn push(&mut self, n: NodeId) {
        if !self.seen[n] && !self.input.program.nodes[n].class.allocator {
            self.seen[n] = true;
            self.queue.push_back(n);
        }
    }

    /// Records each exempt line the code of a node has, so that one that
    /// lets nothing through is still reported.
    fn note_exempt_lines(&mut self, node: &Node) {
        for &loc in &node.locations {
            for f in self.input.program.frames(loc) {
                let line = (f.file.clone(), f.line);
                if self.input.exempt.contains(&line) {
                    self.outcome.exemptions.entry(line).or_default();
                }
            }
        }
    }

    /// Checks one call or reference of node `n`, and queues what it leads
    /// to unless an exemption or the allowlist stops it.
    fn visit(&mut self, n: NodeId, site: &Site) {
        let p = self.input.program;
        if site.doomed {
            return;
        }
        let target = site.target.node().map(|t| (t, &p.nodes[t]));
        if target.is_some_and(|(_, t)| t.noreturn) {
            return;
        }
        if let Some(shim) = p.allocator_frame(p.frames(site.frames)) {
            self.visit_allocator(n, site, shim);
            return;
        }
        // The allowlist names code outside the workspace only.
        if let Some((t, tn)) = target
            && tn.class.allowed
            && !self.local_node[t]
        {
            self.outcome.allowed_used.insert(names::display(&tn.symbol));
            return;
        }
        let Some((frames, local)) = local_frame(site, &p.nodes[n], self.local_node[n], self.input)
        else {
            if let Some((t, _)) = target {
                self.push(t);
            }
            return;
        };
        // An allowed function the compiler inlined into this line.
        if let Some(f) = frames[..local]
            .iter()
            .find(|f| self.is_allowed(&f.function))
        {
            self.outcome
                .allowed_used
                .insert(names::display(&f.function));
            return;
        }
        let reason = self.reason(site, &frames[..local]);
        if let Some(line) = exempt_line(&frames, self.input) {
            let covered = self.outcome.exemptions.entry(line).or_default();
            match (reason, target) {
                (Some((r, _)), _) => {
                    covered.insert(r);
                }
                (None, Some((t, tn))) if self.local_node[t] => {
                    covered.insert(Reason::Unchecked {
                        callee: names::display(&tn.symbol),
                    });
                }
                _ => {}
            }
            return;
        }
        if let Some((t, _)) = target {
            self.push(t);
        }
        if let Some((reason, path)) = reason {
            record(&mut self.findings, &frames[local], reason, path);
        }
    }

    /// Reports a site in the allocator's inlined code, whose frames up to
    /// `shim` are the allocator's, as an allocation on the workspace line
    /// that called it.
    fn visit_allocator(&mut self, n: NodeId, site: &Site, shim: usize) {
        let p = self.input.program;
        let frames = &p.frames(site.frames)[shim + 1..];
        let (frames, local) = match frames.iter().position(|f| self.input.is_local(&f.file)) {
            Some(i) => (frames.to_vec(), i),
            None => {
                let outer = Site {
                    frames: Frames::default(),
                    ..site.clone()
                };
                match local_frame(&outer, &p.nodes[n], self.local_node[n], self.input) {
                    Some((frames, i)) => (frames.into_owned(), i),
                    None => return,
                }
            }
        };
        if let Some(line) = exempt_line(&frames, self.input) {
            self.outcome
                .exemptions
                .entry(line)
                .or_default()
                .insert(Reason::Allocates);
            return;
        }
        record(
            &mut self.findings,
            &frames[local],
            Reason::Allocates,
            Vec::new(),
        );
    }

    /// Why a site on a workspace line can allocate, if it can, with the
    /// call path behind it. `inlined` are the library frames inlined into
    /// the line, innermost first.
    fn reason(&self, site: &Site, inlined: &[Frame]) -> Option<(Reason, Vec<String>)> {
        let p = self.input.program;
        let Some(t) = site.target.node() else {
            return Some((Reason::Indirect, Vec::new()));
        };
        if self.local_node[t] {
            return None;
        }
        if p.nodes[t].class.allocator && inlined.is_empty() {
            return Some((Reason::Allocates, Vec::new()));
        }
        self.why[t]?;
        let mut path: Vec<String> = inlined
            .iter()
            .rev()
            .map(|f| names::display(&f.function))
            .collect();
        path.extend(explain(p, self.why, t));
        let reason = Reason::Calls {
            callee: path.first().cloned().unwrap_or_default(),
            by_reference: matches!(site.target, Target::Ref(_)),
        };
        Some((reason, path))
    }
}

/// The frames of a site and the index of the innermost one in the
/// workspace, or None when the site is in code outside it.
fn local_frame<'s>(
    site: &Site,
    node: &Node,
    node_is_local: bool,
    input: &'s Input,
) -> Option<(Cow<'s, [Frame]>, usize)> {
    let own = input.program.frames(site.frames);
    if let Some(i) = own.iter().position(|f| input.is_local(&f.file)) {
        return Some((Cow::Borrowed(own), i));
    }
    if !node_is_local {
        return None;
    }
    // A workspace function's code without a source line: blame its header.
    let sp = node.subprogram.as_ref()?;
    let mut frames = own.to_vec();
    frames.push(Frame {
        file: sp.file.clone(),
        line: sp.line,
        function: sp.function.clone(),
        function_line: sp.line,
    });
    let i = frames.len() - 1;
    Some((Cow::Owned(frames), i))
}

fn exempt_line(frames: &[Frame], input: &Input) -> Option<Line> {
    frames
        .iter()
        .map(|f| (f.file.clone(), f.line))
        .find(|line| input.exempt.contains(line))
}

fn record(
    findings: &mut BTreeMap<Line, Finding>,
    frame: &Frame,
    reason: Reason,
    path: Vec<String>,
) {
    let finding = findings
        .entry((frame.file.clone(), frame.line))
        .or_insert_with(|| Finding {
            file: frame.file.clone(),
            line: frame.line,
            function: frame.function.clone(),
            reasons: BTreeMap::new(),
        });
    if frame.function < finding.function {
        finding.function = frame.function.clone();
    }
    finding.reasons.entry(reason).or_insert(path);
}

/// For each node outside the workspace, whether it can reach the
/// allocator, and the next step on one way there. A workspace function
/// does not count: its own lines are checked where it is reached.
fn allocating(input: &Input, local_node: &[bool]) -> Vec<Option<Why>> {
    let p = input.program;
    let mut why: Vec<Option<Why>> = vec![None; p.nodes.len()];
    let mut queue = VecDeque::new();
    let mut edges = Vec::new();
    for (n, node) in p.nodes.iter().enumerate() {
        if node.class.allowed || local_node[n] || node.noreturn {
            continue;
        }
        if node.class.allocator {
            why[n] = Some(Why::Allocator);
            queue.push_back(n);
            continue;
        }
        if node.kind == Kind::Missing && names::is_rust(&node.symbol) && !node.class.inert_shim {
            why[n] = Some(Why::Missing);
            queue.push_back(n);
            continue;
        }
        for site in &node.sites {
            let frames = p.frames(site.frames);
            if site.doomed {
                continue;
            }
            if p.allocator_frame(frames).is_some() {
                why[n] = Some(Why::Allocator);
                queue.push_back(n);
                break;
            }
            let Some(t) = site.target.node() else {
                continue;
            };
            if frames.iter().any(|f| input.is_local(&f.file)) {
                continue;
            }
            edges.push((t, n));
        }
    }
    let callers = Callers::new(p.nodes.len(), edges);
    while let Some(t) = queue.pop_front() {
        for &n in callers.of(t) {
            if why[n].is_none() && !p.nodes[t].noreturn {
                why[n] = Some(Why::Via(t));
                queue.push_back(n);
            }
        }
    }
    why
}

/// Each node's callers, in one array: those of node `t` are
/// `callers[starts[t]..starts[t + 1]]`.
struct Callers {
    starts: Vec<usize>,
    callers: Vec<NodeId>,
}

impl Callers {
    /// From `(callee, caller)` pairs, placed by a counting sort.
    fn new(nodes: usize, edges: Vec<(NodeId, NodeId)>) -> Callers {
        let mut starts = vec![0; nodes + 1];
        for &(t, _) in &edges {
            starts[t + 1] += 1;
        }
        for t in 0..nodes {
            starts[t + 1] += starts[t];
        }
        debug_assert_eq!(starts[nodes], edges.len());
        let mut next = starts.clone();
        let mut callers = vec![0; edges.len()];
        for (t, n) in edges {
            callers[next[t]] = n;
            next[t] += 1;
        }
        Callers { starts, callers }
    }

    fn of(&self, t: NodeId) -> &[NodeId] {
        &self.callers[self.starts[t]..self.starts[t + 1]]
    }
}

/// The way from `start` to the allocator, as function names, skipping
/// data such as vtables.
fn explain(p: &Program, why: &[Option<Why>], start: NodeId) -> Vec<String> {
    let mut path = Vec::new();
    let mut n = start;
    for _ in 0..PATH_STEPS_MAX {
        let node = &p.nodes[n];
        if node.kind != Kind::Data {
            path.push(names::display(&node.symbol));
        }
        match why[n] {
            Some(Why::Via(next)) => n = next,
            Some(Why::Missing) => {
                path.push("(no code found)".to_string());
                return path;
            }
            Some(Why::Allocator) | None => return path,
        }
    }
    path.push("…".to_string());
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::ObjectCode;
    use crate::{ir, program};

    /// Metadata shared by the test modules: a workspace file `/ws/lib.rs`
    /// with functions `root` (line 1), `helper` (line 10), and a closure
    /// (line 20), and a library file with `Vec::push` (line 100).
    const META: &str = r#"
!1 = !DIFile(filename: "/ws/lib.rs", directory: "")
!2 = !DIFile(filename: "/rust/alloc/vec.rs", directory: "")
!10 = distinct !DISubprogram(name: "root", linkageName: "_ZN2ws4root17h0000000000000000E", file: !1, line: 1, unit: !9)
!11 = distinct !DISubprogram(name: "helper", linkageName: "_ZN2ws6helper17h0000000000000000E", file: !1, line: 10, unit: !9)
!12 = distinct !DISubprogram(name: "push", linkageName: "_ZN5alloc3vec4push17h0000000000000000E", file: !2, line: 100, unit: !9)
!13 = distinct !DISubprogram(name: "{closure#0}", linkageName: "_ZN2ws4root28_$u7b$$u7b$closure$u7d$$u7d$17h0000000000000000E", file: !1, line: 20, unit: !9)
!14 = distinct !DISubprogram(name: "fold", linkageName: "_ZN4core4iter4fold17h0000000000000000E", file: !2, line: 200, unit: !9)
!20 = !DILocation(line: 2, scope: !10)
!21 = !DILocation(line: 3, scope: !10)
!22 = !DILocation(line: 4, scope: !10)
!23 = !DILocation(line: 101, scope: !12, inlinedAt: !21)
!24 = !DILocation(line: 11, scope: !11)
!25 = !DILocation(line: 21, scope: !13, inlinedAt: !26)
!26 = !DILocation(line: 201, scope: !14)
"#;

    const DECLARATIONS: &str = r#"
declare void @_ZN5alloc7raw_vec8grow_one17h0000000000000000E(ptr)
declare ptr @__rust_alloc(i64, i64)
declare void @_ZN4core9panicking5panic17h0000000000000000E() #1
declare void @_ZN4core3fmt5write17h0000000000000000E(ptr, ptr)
attributes #1 = { noreturn }
"#;

    /// `grow_one` reaches the allocator; `fmt::write` does not.
    const LIBRARY: &str = r#"
define void @_ZN5alloc7raw_vec8grow_one17h0000000000000000E(ptr %v) {
start:
  %p = call ptr @__rust_alloc(i64 8, i64 8)
  ret void
}

define void @_ZN4core3fmt5write17h0000000000000000E(ptr %w, ptr %vt) {
start:
  ret void
}
"#;

    struct Checked {
        findings: Vec<String>,
        exemptions: Vec<String>,
        allowed: Vec<String>,
    }

    fn check_ir(body: &str, exempt: &[u32], allow: &[&str]) -> Checked {
        let outcome = check_ir_outcome(body, exempt, allow);
        let show = |rs: &mut dyn Iterator<Item = &Reason>| {
            rs.map(ToString::to_string).collect::<Vec<_>>().join("; ")
        };
        Checked {
            findings: outcome
                .findings
                .iter()
                .map(|f| {
                    format!(
                        "{}: {}: {}",
                        f.line,
                        names::display(&f.function),
                        show(&mut f.reasons.keys())
                    )
                })
                .collect(),
            exemptions: outcome
                .exemptions
                .iter()
                .map(|((_, l), rs)| format!("{l}: {}", show(&mut rs.iter())))
                .collect(),
            allowed: outcome.allowed_used.into_iter().collect(),
        }
    }

    fn check_ir_outcome(body: &str, exempt: &[u32], allow: &[&str]) -> Outcome {
        let text = format!("{body}\n{LIBRARY}\n{DECLARATIONS}\n{META}");
        let module = ir::parse(&text).unwrap();
        let mut program = program::link(vec![module], ObjectCode::default());
        let allowed = |name: &str| allow.contains(&name);
        program.classify(&allowed);
        let file: Arc<str> = Arc::from("/ws/lib.rs");
        let root = crate::directives::Root {
            name: "root".into(),
            line: 1,
            body: 1,
        };
        let roots = program.root_at(&file, &root).unwrap_or_default();
        assert!(!roots.is_empty(), "no root in the test IR");
        let exempt: FxHashSet<Line> = exempt.iter().map(|&l| (file.clone(), l)).collect();
        let local_files: FxHashSet<Arc<str>> = [file].into_iter().collect();
        check(&Input {
            program: &program,
            roots: &roots,
            local_files: &local_files,
            exempt: &exempt,
            allowed: &allowed,
        })
    }

    const ROOT_CALLS_INLINED_PUSH: &str = r#"
define void @_ZN2ws4root17h0000000000000000E(ptr %v) !dbg !10 {
start:
  call void @_ZN5alloc7raw_vec8grow_one17h0000000000000000E(ptr %v), !dbg !23
  ret void, !dbg !22
}
"#;

    #[test]
    fn reports_an_inlined_library_call_on_the_workspace_line() {
        let c = check_ir(ROOT_CALLS_INLINED_PUSH, &[], &[]);
        assert_eq!(c.findings, vec!["3: ws::root: calls alloc::vec::push"]);
    }

    #[test]
    fn allows_a_function_inlined_into_the_line() {
        let c = check_ir(ROOT_CALLS_INLINED_PUSH, &[], &["alloc::vec::push"]);
        assert_eq!(c.findings, Vec::<String>::new());
        assert_eq!(c.allowed, vec!["alloc::vec::push"]);
    }

    #[test]
    fn allows_a_called_function() {
        let c = check_ir(ROOT_CALLS_INLINED_PUSH, &[], &["alloc::raw_vec::grow_one"]);
        assert_eq!(c.findings, Vec::<String>::new());
        assert_eq!(c.allowed, vec!["alloc::raw_vec::grow_one"]);
    }

    #[test]
    fn skips_code_that_only_leads_to_a_panic() {
        let c = check_ir(
            r#"
define void @_ZN2ws4root17h0000000000000000E(ptr %v, i1 %bad) !dbg !10 {
start:
  br i1 %bad, label %fail, label %ok, !dbg !20
fail:
  call void @_ZN5alloc7raw_vec8grow_one17h0000000000000000E(ptr %v), !dbg !21
  call void @_ZN4core9panicking5panic17h0000000000000000E(), !dbg !21
  unreachable
ok:
  ret void, !dbg !22
}
"#,
            &[],
            &[],
        );
        assert_eq!(c.findings, Vec::<String>::new());
    }

    #[test]
    fn checks_a_workspace_callee_on_its_own_lines() {
        let c = check_ir(
            r#"
define void @_ZN2ws4root17h0000000000000000E(ptr %v) !dbg !10 {
start:
  call void @_ZN2ws6helper17h0000000000000000E(ptr %v), !dbg !20
  ret void, !dbg !22
}

define internal void @_ZN2ws6helper17h0000000000000000E(ptr %v) !dbg !11 {
start:
  %p = call ptr @__rust_alloc(i64 8, i64 8), !dbg !24
  ret void
}
"#,
            &[],
            &[],
        );
        assert_eq!(c.findings, vec!["11: ws::helper: allocates"]);
    }

    #[test]
    fn an_exemption_covers_its_line_and_what_the_line_calls() {
        let c = check_ir(
            r#"
define void @_ZN2ws4root17h0000000000000000E(ptr %v) !dbg !10 {
start:
  call void @_ZN2ws6helper17h0000000000000000E(ptr %v), !dbg !20
  call void @_ZN5alloc7raw_vec8grow_one17h0000000000000000E(ptr %v), !dbg !23
  ret void, !dbg !22
}

define internal void @_ZN2ws6helper17h0000000000000000E(ptr %v) !dbg !11 {
start:
  %p = call ptr @__rust_alloc(i64 8, i64 8), !dbg !24
  ret void
}
"#,
            &[2, 3, 4],
            &[],
        );
        assert_eq!(c.findings, Vec::<String>::new());
        assert_eq!(
            c.exemptions,
            vec![
                "2: calls ws::helper, which is not checked",
                "3: calls alloc::vec::push",
                "4: "
            ]
        );
    }

    #[test]
    fn a_rust_function_without_code_counts_as_allocating_but_c_does_not() {
        let outcome = check_ir_outcome(
            r#"
define void @_ZN2ws4root17h0000000000000000E(ptr %v) !dbg !10 {
start:
  call void @_ZN7missing4code17h0000000000000000E(), !dbg !20
  call void @memcpy(ptr %v), !dbg !21
  call void @__rust_dealloc(ptr %v), !dbg !22
  ret void
}
"#,
            &[],
            &[],
        );
        let reported: Vec<(u32, Vec<String>)> = outcome
            .findings
            .iter()
            .map(|f| (f.line, f.reasons.values().flatten().cloned().collect()))
            .collect();
        assert_eq!(
            reported,
            vec![(
                2,
                vec!["missing::code".to_string(), "(no code found)".to_string()]
            )]
        );
    }

    #[test]
    fn cuts_a_long_call_path_short() {
        use std::fmt::Write as _;
        let steps = PATH_STEPS_MAX + 5;
        let mut body = String::from(
            "define void @_ZN2ws4root17h0000000000000000E() !dbg !10 {\nstart:\n  call void @step0(), !dbg !20\n  ret void\n}\n",
        );
        for i in 0..steps {
            let next = if i + 1 == steps {
                "__rust_alloc".to_string()
            } else {
                format!("step{}", i + 1)
            };
            write!(
                body,
                "define void @step{i}() {{\nstart:\n  call void @{next}()\n  ret void\n}}\n"
            )
            .unwrap_or_default();
        }
        let outcome = check_ir_outcome(&body, &[], &[]);
        let path = outcome.findings[0].reasons.values().next().unwrap();
        assert_eq!(path.len(), PATH_STEPS_MAX + 1);
        assert_eq!(path.last().map(String::as_str), Some("…"));
    }

    #[test]
    fn a_line_is_named_after_its_first_instance_whatever_the_order() {
        // Two instances of a generic function both allocate on line 2.
        let ir = |first: &str, second: &str| {
            format!(
                "define void @{first}(ptr %v) !dbg !30 {{\nstart:\n  call void @_ZN5alloc7raw_vec8grow_one17h0000000000000000E(ptr %v), !dbg !40\n  ret void\n}}\ndefine void @{second}(ptr %v) !dbg !31 {{\nstart:\n  call void @_ZN5alloc7raw_vec8grow_one17h0000000000000000E(ptr %v), !dbg !41\n  ret void\n}}\n!30 = distinct !DISubprogram(name: \"a\", linkageName: \"{first}\", file: !1, line: 1, unit: !9)\n!31 = distinct !DISubprogram(name: \"b\", linkageName: \"{second}\", file: !1, line: 1, unit: !9)\n!40 = !DILocation(line: 2, scope: !30)\n!41 = !DILocation(line: 2, scope: !31)\n"
            )
        };
        let (a, b) = (
            "_ZN2ws1g17h000000000000000aE",
            "_ZN2ws1g17h000000000000000bE",
        );
        for (first, second) in [(a, b), (b, a)] {
            let outcome = check_ir_outcome(&ir(first, second), &[], &[]);
            let named: Vec<&str> = outcome.findings.iter().map(|f| &*f.function).collect();
            assert_eq!(named, vec![a], "{first} first");
        }
    }

    #[test]
    fn reports_a_call_through_a_pointer() {
        let c = check_ir(
            r#"
define void @_ZN2ws4root17h0000000000000000E(ptr %f) !dbg !10 {
start:
  call void %f(), !dbg !20
  ret void, !dbg !22
}
"#,
            &[],
            &[],
        );
        assert_eq!(c.findings, vec!["2: ws::root: call with no known callee"]);
    }

    #[test]
    fn follows_a_vtable_the_line_passes() {
        let c = check_ir(
            r#"
@vtable.0 = private constant <{ ptr }> <{ ptr @_ZN5alloc7raw_vec8grow_one17h0000000000000000E }>

define void @_ZN2ws4root17h0000000000000000E(ptr %w) !dbg !10 {
start:
  call void @_ZN4core3fmt5write17h0000000000000000E(ptr %w, ptr @vtable.0), !dbg !20
  ret void, !dbg !22
}
"#,
            &[],
            &[],
        );
        assert_eq!(
            c.findings,
            vec!["2: ws::root: passes alloc::raw_vec::grow_one, which allocates"]
        );
    }

    #[test]
    fn reports_workspace_code_inlined_into_library_code_on_its_own_line() {
        let c = check_ir(
            r#"
define void @_ZN2ws4root17h0000000000000000E(ptr %v) !dbg !10 {
start:
  call void @_ZN4core4iter4fold17h0000000000000000E(ptr %v), !dbg !20
  ret void, !dbg !22
}

define internal void @_ZN4core4iter4fold17h0000000000000000E(ptr %v) !dbg !14 {
start:
  call void @_ZN5alloc7raw_vec8grow_one17h0000000000000000E(ptr %v), !dbg !25
  ret void, !dbg !26
}
"#,
            &[],
            &[],
        );
        assert_eq!(
            c.findings,
            vec!["21: ws::root::{{closure}}: calls alloc::raw_vec::grow_one"]
        );
    }

    proptest::proptest! {
        #[test]
        fn callers_group_every_edge_by_callee(
            edges in proptest::collection::vec((0usize..6, 0usize..6), 0..20),
        ) {
            let callers = Callers::new(6, edges.clone());
            for t in 0..6 {
                let mut ours = callers.of(t).to_vec();
                ours.sort_unstable();
                let mut naive: Vec<usize> = edges.iter().filter(|e| e.0 == t).map(|e| e.1).collect();
                naive.sort_unstable();
                proptest::prop_assert_eq!(ours, naive);
            }
        }
    }
}
