//! Parent links (spec §4.2): a recorded parent PID is trusted only if that process is older than
//! the child, which rejects links to a process that reused the parent's PID.
//!
//! On Linux, start times are whole clock ticks (`USER_HZ`, 10 ms), so a wrapper (`sh -c`,
//! `timeout`, `tini`) and the child it forks at once often share a start time. There a parent
//! with the **same** start time is accepted too: Linux hands out PIDs in sequence, so a PID is
//! reused only after a full wrap of `pid_max`, never within one tick (ADR 0010). Windows and
//! macOS keep the strict rule (their clocks are fine-grained and Windows reuses PIDs quickly).

use std::collections::HashMap;

use crate::platform::RawProc;

/// Whether this OS's start times are coarse enough that a parent and its child can share one.
pub const COARSE_START_TIMES: bool = cfg!(target_os = "linux");

/// For each process, the index of its validated parent, or `None` for a root.
/// PID 0 (System Idle Process) is never a parent.
#[must_use]
pub fn link<S: std::hash::BuildHasher>(
    procs: &[RawProc],
    by_pid: &HashMap<u32, usize, S>,
) -> Vec<Option<usize>> {
    link_with(procs, by_pid, COARSE_START_TIMES)
}

/// [`link`] with the start-time rule as a parameter: `coarse` also accepts a parent whose
/// start time equals the child's. Equal times allow cycles (in a torn scan); they are cut.
#[must_use]
pub fn link_with<S: std::hash::BuildHasher>(
    procs: &[RawProc],
    by_pid: &HashMap<u32, usize, S>,
    coarse: bool,
) -> Vec<Option<usize>> {
    let mut links: Vec<Option<usize>> = procs
        .iter()
        .enumerate()
        .map(|(i, child)| {
            let &j = by_pid.get(&child.ppid)?;
            let parent = &procs[j];
            let older = if coarse {
                parent.key.create_time <= child.key.create_time
            } else {
                parent.key.create_time < child.key.create_time
            };
            (j != i && parent.key.pid != 0 && older).then_some(j)
        })
        .collect();
    if coarse {
        break_cycles(&mut links);
    }
    links
}

/// Cuts every cycle of `links` (each walk up from a node either reaches a root or comes back).
fn break_cycles(links: &mut [Option<usize>]) {
    // 0 = unvisited, 1 = on the current walk, 2 = done (leads to a root).
    let mut state = vec![0u8; links.len()];
    for start in 0..links.len() {
        let mut path = Vec::new();
        let mut at = Some(start);
        while let Some(i) = at {
            match state[i] {
                2 => break,
                1 => {
                    // Back on the current walk: `i`'s link closes a cycle.
                    links[i] = None;
                    break;
                }
                _ => {
                    state[i] = 1;
                    path.push(i);
                    at = links[i];
                }
            }
        }
        for i in path {
            state[i] = 2;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProcKey;

    fn p(pid: u32, parent: u32, t: u64) -> RawProc {
        RawProc::new(
            ProcKey {
                pid,
                create_time: t,
            },
            parent,
            "x.exe",
        )
    }

    fn run(procs: &[RawProc]) -> Vec<Option<usize>> {
        let by_pid: HashMap<u32, usize> = procs
            .iter()
            .enumerate()
            .map(|(i, p)| (p.key.pid, i))
            .collect();
        link(procs, &by_pid)
    }

    fn run_with(procs: &[RawProc], coarse: bool) -> Vec<Option<usize>> {
        let by_pid: HashMap<u32, usize> = procs
            .iter()
            .enumerate()
            .map(|(i, p)| (p.key.pid, i))
            .collect();
        link_with(procs, &by_pid, coarse)
    }

    #[test]
    fn older_parent_is_linked() {
        assert_eq!(run(&[p(10, 0, 1), p(11, 10, 2)]), vec![None, Some(0)]);
    }

    #[test]
    fn parent_younger_than_child_is_not_a_parent() {
        assert_eq!(run(&[p(10, 0, 5), p(11, 10, 2)]), vec![None, None]);
    }

    #[test]
    fn same_create_time_is_not_a_parent_with_fine_clocks() {
        assert_eq!(
            run_with(&[p(10, 0, 5), p(11, 10, 5)], false),
            vec![None, None]
        );
    }

    #[test]
    fn same_create_time_is_a_parent_with_coarse_clocks() {
        // Linux start times are whole clock ticks (10 ms): a wrapper that forks at once
        // shares its child's start time.
        assert_eq!(
            run_with(&[p(10, 0, 5), p(11, 10, 5)], true),
            vec![None, Some(0)]
        );
    }

    #[test]
    fn equal_time_cycles_are_broken() {
        // Two processes naming each other as parent (only possible with a torn scan).
        let links = run_with(&[p(10, 11, 5), p(11, 10, 5), p(12, 11, 6)], true);
        assert_eq!(links[2], Some(1), "the older link outside the cycle stays");
        assert!(
            links[0].is_none() || links[1].is_none(),
            "a cycle must not survive: {links:?}"
        );
        let three = run_with(&[p(1, 3, 5), p(2, 1, 5), p(3, 2, 5)], true);
        assert!(three.iter().any(Option::is_none), "{three:?}");
    }

    #[test]
    fn pid_reuse_orphan_becomes_root() {
        // The real parent of 11 (pid 10, t=1) exited; a new process reused pid 10 at t=9.
        assert_eq!(run(&[p(10, 3, 9), p(11, 10, 2)]), vec![None, None]);
    }

    #[test]
    fn idle_is_never_a_parent_and_self_parent_is_root() {
        assert_eq!(
            run(&[p(0, 0, 0), p(4, 0, 1), p(7, 7, 3)]),
            vec![None, None, None]
        );
    }

    #[test]
    fn missing_parent_is_root() {
        assert_eq!(run(&[p(11, 99, 2)]), vec![None]);
    }
}
