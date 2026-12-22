//! `procinfo`'s reads on Windows, which has no process groups and keeps no
//! word of which program is in front in a terminal. Both are read from the
//! tree of what started what: the program in front is found by going down
//! from the pane's own through each shell to what it started last, and a
//! program that isn't a shell is taken with everything it started as its
//! group, as a shell on Unix gives each command a group of its own.
//!
//! The list of processes is one call for all of them, kept for a moment,
//! since the server asks once for every pane as it draws.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use switchboard_sys::process::{self, Listed};

/// How long a list of the processes is good for.
const KEPT: Duration = Duration::from_millis(250);

static LISTED: Mutex<Option<(Instant, Arc<Vec<Listed>>)>> = Mutex::new(None);

fn listed() -> Arc<Vec<Listed>> {
    let mut kept = LISTED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, list)) = kept.as_ref()
        && at.elapsed() < KEPT
    {
        return list.clone();
    }
    let list = Arc::new(process::list());
    *kept = Some((Instant::now(), list.clone()));
    list
}

/// Whether `child`, started by `parent`, is a command of its own: `parent`
/// is a shell, or Switchboard standing in for the program it was asked to
/// become (Unix's exec), whose child is then the program.
fn hands_over(parent: &str, child: &str) -> bool {
    let shell = |name: &str| {
        [
            "bash",
            "cmd",
            "elvish",
            "fish",
            "nu",
            "powershell",
            "pwsh",
            "sh",
            "xonsh",
            "zsh",
        ]
        .iter()
        .any(|s| name.eq_ignore_ascii_case(s))
    };
    if ["conhost", "OpenConsole"].contains(&child) {
        return false;
    }
    shell(parent)
        || (parent.eq_ignore_ascii_case("switchboard")
            && (shell(child) || ["claude", "node"].contains(&child)))
}

/// `front_of` in `all`, `started` saying when a process did, and
/// `windowed` whether it has windows rather than a terminal, which a shell
/// starts and doesn't wait for.
fn front_in(
    all: &[Listed],
    root: u32,
    started: impl Fn(u32) -> Option<SystemTime>,
    windowed: impl Fn(u32) -> bool,
) -> u32 {
    let mut at = root;
    let mut passed = vec![root];
    while let Some(parent) = all.iter().find(|p| p.pid == at) {
        let born = started(at);
        let next = all
            .iter()
            .filter(|c| c.parent == at && !passed.contains(&c.pid))
            .filter(|c| hands_over(&parent.name, &c.name))
            // A pid is used again once its process has ended, so a child
            // older than its parent is another's.
            .filter(|c| started(c.pid) >= born && !windowed(c.pid))
            .max_by_key(|c| started(c.pid));
        let Some(next) = next else { break };
        at = next.pid;
        passed.push(at);
    }
    at
}

/// The program in front in the terminal whose own program is `root`.
pub fn front_of(root: u32) -> u32 {
    front_in(&listed(), root, process::started_at, process::is_windowed)
}

/// `group_of` in `all`: the first program above `pid`, or itself, that a
/// shell started.
fn group_in(all: &[Listed], pid: u32) -> Option<u32> {
    let find = |pid: u32| all.iter().find(|p| p.pid == pid);
    let mut at = find(pid)?;
    // No tree of processes is this deep; a loop of pids used again is.
    for _ in 0..64 {
        match find(at.parent) {
            Some(parent) if parent.pid != 0 && !hands_over(&parent.name, &at.name) => at = parent,
            _ => break,
        }
    }
    Some(at.pid)
}

pub fn group_of(pid: u32) -> Option<u32> {
    group_in(&listed(), pid)
}

/// A shell's own group is itself alone; another program's, it and
/// everything it started.
pub fn group_members(group: u32) -> Vec<u32> {
    let all = listed();
    let Some(leader) = all.iter().find(|p| p.pid == group) else {
        return Vec::new();
    };
    let mut members = vec![group];
    if !hands_over(&leader.name, "") {
        members.extend(process::descendants(&all, group));
    }
    members
}

pub fn children_of(pid: u32) -> Vec<u32> {
    listed()
        .iter()
        .filter(|p| p.parent == pid && p.pid != pid)
        .map(|p| p.pid)
        .collect()
}

pub fn cwd_of(pid: u32) -> Option<PathBuf> {
    process::cwd(pid)
}

pub fn command_of(pid: u32) -> Option<String> {
    let all = listed();
    all.iter().find(|p| p.pid == pid).map(|p| p.name.clone())
}

pub fn args_of(pid: u32) -> Option<Vec<String>> {
    process::args(pid)
}

pub fn started_at(pid: u32) -> Option<SystemTime> {
    process::started_at(pid)
}

pub fn all_usage() -> Vec<super::ProcUsage> {
    process::list()
        .into_iter()
        .filter(|p| p.pid != 0)
        .map(|p| {
            let (cpu_ns, memory) = process::usage(p.pid).unwrap_or_default();
            super::ProcUsage {
                pid: p.pid,
                ppid: p.parent,
                name: p.name,
                cpu_ns,
                memory,
            }
        })
        .collect()
}

pub fn system() -> Option<super::System> {
    let s = process::system()?;
    Some(super::System {
        cpu_ns_busy: s.busy,
        cpu_ns_total: s.total,
        cores: std::thread::available_parallelism().map_or(1, |n| n.get()),
        memory_used: s.memory_used,
        memory_total: s.memory_total,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(of: &[(u32, u32, &str)]) -> Vec<Listed> {
        of.iter()
            .map(|(pid, parent, name)| Listed {
                pid: *pid,
                parent: *parent,
                name: name.to_string(),
            })
            .collect()
    }

    /// Each process started a second after the one numbered before it.
    fn front(all: &[Listed], root: u32) -> u32 {
        let at = |pid: u32| Some(SystemTime::UNIX_EPOCH + Duration::from_secs(pid.into()));
        front_in(all, root, at, |pid| pid == 99)
    }

    #[test]
    fn claude_is_in_front_whatever_it_runs() {
        let all = tree(&[
            (10, 1, "pwsh"),
            (11, 10, "conhost"),
            (12, 10, "cmd"),
            (13, 12, "claude"),
            (14, 13, "bash"),
            (15, 14, "cargo"),
        ]);
        assert_eq!(front(&all, 10), 13);
        assert_eq!(group_in(&all, 13), Some(13));
        assert_eq!(
            group_in(&all, 14),
            Some(13),
            "what it started is its group's"
        );
    }

    #[test]
    fn a_shell_alone_is_in_front_with_a_window_it_opened_or_an_old_pid_under_it() {
        let all = tree(&[(10, 1, "pwsh"), (99, 10, "Code"), (5, 10, "node")]);
        assert_eq!(front(&all, 10), 10);
    }

    #[test]
    fn the_last_started_is_in_front_and_switchboard_stands_in_for_claude_alone() {
        let all = tree(&[
            (10, 1, "bash"),
            (11, 10, "ping"),
            (12, 10, "switchboard"),
            (13, 12, "claude"),
        ]);
        assert_eq!(front(&all, 10), 13);
        let view = tree(&[(10, 1, "switchboard"), (11, 10, "git")]);
        assert_eq!(front(&view, 10), 10, "a view running git is still the view");
    }
}
