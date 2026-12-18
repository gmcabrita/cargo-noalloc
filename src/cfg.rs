//! A function's control flow, as much as it takes to tell which code only
//! runs on the way to a panic or abort.
//!
//! An `unreachable` after a call means only that the call does not
//! return. The callee may panic, or it may loop forever, as an event loop
//! does. So whether such a path is doomed depends on the callee, which is
//! known only once the whole program is linked: each block records the
//! call that decides it, its gate.

/// A successor whose label could not be found. A branch to it counts as
/// a way out, so a parse error never hides code.
pub const UNKNOWN: u32 = u32::MAX;

/// Gates name callees by `T`: a module's symbols while reading IR, the
/// program's nodes once linked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cfg<T> {
    pub blocks: Vec<Block<T>>,
    /// Every block's successors, each block's in one run.
    pub successors: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Block<T> {
    pub ends: Ending,
    pub successors_start: u32,
    pub successors_len: u32,
    /// For a block ending in `unreachable`, the last call before it; for
    /// one ending in an invoke, its callee.
    pub gate: Gate<T>,
    /// Holds nothing but `unreachable`: an invoke's normal destination
    /// when the callee does not return.
    pub bare: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    /// Ends without a terminator the reader knows.
    Open,
    Unreachable,
    /// `resume`, or a cleanup that unwinds to the caller.
    Unwind,
    Branch,
    Return,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Gate<T> {
    /// No call decides the block: an `unreachable` is a panic or abort
    /// path, as after an intrinsic such as `llvm.trap`.
    #[default]
    None,
    Callee(T),
    /// A call through a pointer or inline assembly, which may return.
    Unknown,
}

impl<T: Copy> Cfg<T> {
    pub fn map<U>(self, mut f: impl FnMut(T) -> U) -> Cfg<U> {
        let blocks = self
            .blocks
            .into_iter()
            .map(|b| Block {
                ends: b.ends,
                successors_start: b.successors_start,
                successors_len: b.successors_len,
                gate: match b.gate {
                    Gate::None => Gate::None,
                    Gate::Callee(t) => Gate::Callee(f(t)),
                    Gate::Unknown => Gate::Unknown,
                },
                bare: b.bare,
            })
            .collect();
        Cfg {
            blocks,
            successors: self.successors,
        }
    }

    /// Which blocks only lead to a panic or abort: every path from them
    /// ends in unwinding, or in an `unreachable` reached after a call to a
    /// function that `diverges`.
    pub fn doomed(&self, diverges: impl Fn(T) -> bool) -> Vec<bool> {
        self.doomed_except(diverges, |_| false)
    }

    /// [`Cfg::doomed`], with the blocks `returns` picks taken as ways
    /// out: for code inlined from another function, the blocks where the
    /// caller's code runs again.
    pub fn doomed_except(
        &self,
        diverges: impl Fn(T) -> bool,
        returns: impl Fn(usize) -> bool,
    ) -> Vec<bool> {
        let gate_diverges = |gate: Gate<T>| match gate {
            Gate::None => true,
            Gate::Callee(t) => diverges(t),
            Gate::Unknown => false,
        };
        let mut doomed: Vec<bool> = self
            .blocks
            .iter()
            .enumerate()
            .map(|(i, b)| {
                !returns(i)
                    && match b.ends {
                        Ending::Unwind => true,
                        Ending::Unreachable => gate_diverges(b.gate),
                        Ending::Open | Ending::Branch | Ending::Return => false,
                    }
            })
            .collect();
        // Each pass dooms at least one more block or ends the loop.
        let mut changed = true;
        while changed {
            changed = false;
            for (i, b) in self.blocks.iter().enumerate() {
                if doomed[i] || returns(i) || b.ends != Ending::Branch || b.successors_len == 0 {
                    continue;
                }
                let invoke = !matches!(b.gate, Gate::None);
                let all_doomed = self.successors_of(b).iter().enumerate().all(|(k, &s)| {
                    let target_doomed = s != UNKNOWN && doomed[s as usize];
                    if invoke && k == 0 {
                        // The normal path of an invoke. A bare
                        // `unreachable` there only says the callee does
                        // not return, so the callee decides.
                        let bare = s != UNKNOWN && self.blocks[s as usize].bare;
                        gate_diverges(b.gate) || (target_doomed && !bare)
                    } else {
                        target_doomed
                    }
                });
                if all_doomed {
                    doomed[i] = true;
                    changed = true;
                }
            }
        }
        doomed
    }

    fn successors_of(&self, b: &Block<T>) -> &[u32] {
        let start = b.successors_start as usize;
        &self.successors[start..start + b.successors_len as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(ends: Ending, successors: (u32, u32), gate: Gate<u8>, bare: bool) -> Block<u8> {
        Block {
            ends,
            successors_start: successors.0,
            successors_len: successors.1,
            gate,
            bare,
        }
    }

    /// `start` branches to `fail` or `ok`; `fail` calls callee 1 and hits
    /// `unreachable`.
    fn after_a_call(gate: Gate<u8>) -> Cfg<u8> {
        Cfg {
            blocks: vec![
                block(Ending::Branch, (0, 2), Gate::None, false),
                block(Ending::Unreachable, (2, 0), gate, false),
                block(Ending::Return, (2, 0), Gate::None, false),
            ],
            successors: vec![1, 2],
        }
    }

    #[test]
    fn an_unreachable_after_a_call_is_doomed_only_if_the_callee_diverges() {
        let cfg = after_a_call(Gate::Callee(1));
        assert_eq!(cfg.doomed(|_| true), vec![false, true, false]);
        assert_eq!(cfg.doomed(|_| false), vec![false, false, false]);
        assert!(after_a_call(Gate::None).doomed(|_| false)[1]);
        assert!(!after_a_call(Gate::Unknown).doomed(|_| true)[1]);
    }

    #[test]
    fn an_invoke_that_does_not_return_is_doomed_only_if_its_callee_diverges() {
        // `start` invokes callee 1, to a bare `unreachable` or a cleanup
        // that resumes unwinding.
        let cfg = Cfg {
            blocks: vec![
                block(Ending::Branch, (0, 2), Gate::Callee(1), false),
                block(Ending::Unreachable, (2, 0), Gate::None, true),
                block(Ending::Unwind, (2, 0), Gate::None, false),
            ],
            successors: vec![1, 2],
        };
        assert!(cfg.doomed(|_| true)[0]);
        assert!(!cfg.doomed(|_| false)[0], "an event loop is not a panic");
    }

    #[test]
    fn an_invokes_unwind_path_and_doomed_normal_path_count_as_paths() {
        // `start` invokes callee 1, to `next` or to `cleanup`.
        let cfg = |next: Ending, cleanup: Ending, gate| Cfg {
            blocks: vec![
                block(Ending::Branch, (0, 2), gate, false),
                block(next, (2, 0), Gate::None, false),
                block(cleanup, (2, 0), Gate::None, false),
            ],
            successors: vec![1, 2],
        };
        // The normal path leads to a panic that is not the call's own.
        let doomed_next = cfg(Ending::Unwind, Ending::Unwind, Gate::Callee(1));
        assert!(doomed_next.doomed(|_| false)[0]);
        // A diverging callee whose unwinding is caught and returns.
        let caught = cfg(Ending::Unwind, Ending::Return, Gate::Callee(1));
        assert!(!caught.doomed(|_| true)[0]);
        // A call through a pointer to a bare `unreachable` may loop.
        let unknown = Cfg {
            blocks: vec![
                block(Ending::Branch, (0, 2), Gate::Unknown, false),
                block(Ending::Unreachable, (2, 0), Gate::None, true),
                block(Ending::Unwind, (2, 0), Gate::None, false),
            ],
            successors: vec![1, 2],
        };
        assert!(!unknown.doomed(|_| true)[0]);
        let open = cfg(Ending::Unwind, Ending::Unwind, Gate::None);
        let open = Cfg {
            blocks: vec![
                block(Ending::Open, (0, 0), Gate::None, false),
                open.blocks[1],
            ],
            ..open
        };
        assert!(!open.doomed(|_| true)[0]);
    }

    #[test]
    fn a_branch_to_an_unknown_block_is_a_way_out() {
        let cfg = Cfg {
            blocks: vec![
                block(Ending::Branch, (0, 2), Gate::None, false),
                block(Ending::Unwind, (2, 0), Gate::None, false),
            ],
            successors: vec![1, UNKNOWN],
        };
        assert_eq!(cfg.doomed(|_| true), vec![false, true]);
    }

    #[test]
    fn a_loop_before_a_panic_is_not_doomed() {
        let cfg = Cfg {
            blocks: vec![
                block(Ending::Branch, (0, 1), Gate::None, false),
                block(Ending::Branch, (1, 2), Gate::None, false),
                block(Ending::Unwind, (3, 0), Gate::None, false),
            ],
            successors: vec![1, 1, 2],
        };
        // A block that loops to itself never returns either; it is not
        // doomed unless every way out is.
        assert_eq!(cfg.doomed(|_| true), vec![false, false, true]);
    }

    /// A control flow graph of up to eight blocks, each with up to three
    /// successors and a gate on one of four callees.
    fn any_cfg() -> impl proptest::strategy::Strategy<Value = Cfg<u8>> {
        use proptest::prelude::*;
        let block = (
            0u8..5,
            proptest::collection::vec(0u32..9, 0..4),
            0u8..6,
            any::<bool>(),
        );
        proptest::collection::vec(block, 1..8).prop_map(|blocks| {
            let n = u32::try_from(blocks.len()).unwrap();
            let mut successors = Vec::new();
            let blocks = blocks
                .into_iter()
                .map(|(ends, succ, gate, bare)| {
                    let start = u32::try_from(successors.len()).unwrap();
                    successors.extend(succ.iter().map(|&s| if s < n { s } else { UNKNOWN }));
                    Block {
                        ends: [
                            Ending::Open,
                            Ending::Unreachable,
                            Ending::Unwind,
                            Ending::Branch,
                            Ending::Return,
                        ][usize::from(ends)],
                        successors_start: start,
                        successors_len: u32::try_from(succ.len()).unwrap(),
                        gate: match gate {
                            0 => Gate::None,
                            5 => Gate::Unknown,
                            g => Gate::Callee(g - 1),
                        },
                        bare,
                    }
                })
                .collect();
            Cfg { blocks, successors }
        })
    }

    proptest::proptest! {
        #[test]
        fn a_block_that_can_reach_a_return_is_never_doomed(cfg in any_cfg()) {
            // With no callee diverging, a block from which a `return`, an
            // unknown end, or an unknown block can be reached is live.
            let doomed = cfg.doomed(|_| false);
            let mut live: Vec<bool> = cfg
                .blocks
                .iter()
                .map(|b| matches!(b.ends, Ending::Return | Ending::Open))
                .collect();
            loop {
                let mut changed = false;
                for (i, b) in cfg.blocks.iter().enumerate() {
                    let succ = &cfg.successors[b.successors_start as usize..][..b.successors_len as usize];
                    let reaches = b.ends == Ending::Branch
                        && succ.iter().any(|&s| s == UNKNOWN || live[s as usize]);
                    if !live[i] && reaches {
                        live[i] = true;
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
            for (i, (d, l)) in doomed.iter().zip(&live).enumerate() {
                proptest::prop_assert!(!(d & l), "block {i}");
            }
        }

        #[test]
        fn more_divergent_callees_never_doom_fewer_blocks(
            cfg in any_cfg(),
            fewer in 0u8..16,
            more in 0u8..16,
        ) {
            // `fewer`'s callees are a subset of `more | fewer`'s.
            let few = |c: u8| fewer & (1 << c) != 0;
            let many = |c: u8| (fewer | more) & (1 << c) != 0;
            let (a, b) = (cfg.doomed(few), cfg.doomed(many));
            for (i, (x, y)) in a.iter().zip(&b).enumerate() {
                proptest::prop_assert!(!x || *y, "block {i}");
            }
        }
    }
}
