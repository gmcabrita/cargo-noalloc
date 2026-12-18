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
    let mut walk = Walk {
        input,
        local_node: &local_node,
        allowed: &allowed,
        why: &why,
        outcome: Outcome::default(),
        findings: BTreeMap::new(),
        seen: vec![false; p.nodes.len()],
        queue: VecDeque::new(),
        reached: HashSet::new(),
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
    for line in walk.reached {
        walk.outcome.exemptions.entry(line).or_default();
    }
    walk.outcome.findings = walk.findings.into_values().collect();
    walk.outcome
}

/// The walk from the roots through the code they reach.
struct Walk<'a> {
    input: &'a Input<'a>,
    local_node: &'a [bool],
    allowed: &'a [bool],
    why: &'a [Option<Why>],
    outcome: Outcome,
    findings: BTreeMap<(String, u32), Finding>,
    seen: Vec<bool>,
    queue: VecDeque<NodeId>,
    /// Exempt lines the walk reached, whether or not they let anything
    /// through.
    reached: HashSet<(String, u32)>,
}

impl Walk<'_> {
    fn push(&mut self, n: NodeId) {
        if !self.seen[n] {
            self.seen[n] = true;
            self.queue.push_back(n);
        }
    }

    fn note_exempt_lines(&mut self, node: &Node) {
        for loc in &node.locations {
            for f in loc.iter().filter(|f| (self.input.local_file)(&f.file)) {
                let key = (f.file.to_string(), f.line);
                if self.input.exempt.contains(&key) {
                    self.reached.insert(key);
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
        let target = site.target.map(|t| (t, &p.nodes[t]));
        if target.is_some_and(|(_, t)| t.noreturn) {
            return;
        }
        if let Some((t, tn)) = target
            && self.allowed[t]
        {
            self.outcome.allowed_used.insert(tn.name.clone());
            return;
        }
        let Some((frames, local)) =
            local_frame(site, &p.nodes[n], self.local_node[n], self.input.local_file)
        else {
            if let Some((t, _)) = target {
                self.push(t);
            }
            return;
        };
        // An allowed function the compiler inlined into this line.
        if let Some(f) = frames[..local]
            .iter()
            .find(|f| (self.input.allowed)(&f.function))
        {
            self.outcome.allowed_used.insert(f.function.to_string());
            return;
        }
        let reason = self.reason(site, target, &frames[..local]);
        if let Some(line) = exempt_line(&frames, self.input) {
            let covered = self.outcome.exemptions.entry(line).or_default();
            match (reason, target) {
                (Some(r), _) => insert(covered, r),
                (None, Some((t, tn))) if self.local_node[t] => insert(
                    covered,
                    Reason::Unchecked {
                        callee: tn.name.clone(),
                    },
                ),
                _ => {}
            }
            return;
        }
        if let Some((t, _)) = target {
            self.push(t);
        }
        if let Some(reason) = reason {
            record(&mut self.findings, &frames[local], reason);
        }
    }

    /// Why a site on a workspace line can allocate, if it can. `inlined`
    /// are the library frames inlined into the line, innermost first.
    fn reason(
        &self,
        site: &Site,
        target: Option<(NodeId, &Node)>,
        inlined: &[Frame],
    ) -> Option<Reason> {
        let Some((t, tn)) = target else {
            return Some(Reason::Indirect);
        };
        if self.local_node[t] {
            return None;
        }
        if names::is_allocator(&tn.name) && inlined.is_empty() {
            return Some(Reason::Allocates);
        }
        self.why[t]?;
        let mut path: Vec<String> = inlined
            .iter()
            .rev()
            .map(|f| f.function.to_string())
            .collect();
        path.extend(explain(self.input.program, self.why, t));
        Some(Reason::Calls {
            callee: path.first().cloned().unwrap_or_default(),
            by_reference: !site.call,
            path,
        })
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::ObjectCode;
    use crate::{ir, program};

    /// Metadata shared by the test modules: a workspace file `/ws/lib.rs`
    /// with functions `root` (line 1), `helper` (line 10), and a closure
    /// (line 20), and a library file with `Vec::push` (line 100).
    const META: &str = r#"
!1 = !DIFile(filename: "lib.rs", directory: "/ws")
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
        let text = format!("{body}\n{LIBRARY}\n{DECLARATIONS}\n{META}");
        let module = ir::parse(&text);
        let program = program::link(vec![module], ObjectCode::default());
        let roots = program.functions_at("/ws/lib.rs", 1);
        assert!(!roots.is_empty(), "no root in the test IR");
        let exempt: HashSet<(String, u32)> = exempt
            .iter()
            .map(|&l| ("/ws/lib.rs".to_string(), l))
            .collect();
        let local_file = |f: &str| f.starts_with("/ws/");
        let allowed = |name: &str| allow.contains(&name);
        let outcome = check(&Input {
            program: &program,
            roots: &roots,
            local_file: &local_file,
            exempt: &exempt,
            allowed: &allowed,
        });
        let show = |rs: &BTreeSet<Reason>| {
            rs.iter()
                .map(|r| r.to_string())
                .collect::<Vec<_>>()
                .join("; ")
        };
        Checked {
            findings: outcome
                .findings
                .iter()
                .map(|f| format!("{}: {}: {}", f.line, f.function, show(&f.reasons)))
                .collect(),
            exemptions: outcome
                .exemptions
                .iter()
                .map(|((_, l), rs)| format!("{l}: {}", show(rs)))
                .collect(),
            allowed: outcome.allowed_used.into_iter().collect(),
        }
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
}
