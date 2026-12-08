//! Process helpers: enumerate /proc, find the live terminal command, pause/resume it.
//!
//! Pause = SIGSTOP to the whole process group (the shell Hermes spawned runs with
//! `start_new_session=True`, so pgid == pid and the group covers its children).
//! Resume = SIGCONT on the same group.
//!
//! SAFETY: only a process that LEADS its own group is ever signalled. See
//! [`pause_scope`] — signalling a non-leader means signalling a group we do not
//! own, which in this container is the entrypoint group holding Hermes itself.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct ProcInfo {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    pub state: char,
    pub starttime: u64,
    pub cmdline: String,
}

/// Parse /proc/<pid>/stat. Format: `pid (comm) state ppid pgrp session ... starttime`.
/// comm may contain spaces and parens, so anchor on the LAST ')'.
pub(crate) fn parse_stat(raw: &str) -> Option<ProcInfo> {
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    let pid: i32 = raw[..open].trim().parse().ok()?;
    let comm = &raw[open + 1..close];
    let rest: Vec<&str> = raw[close + 1..].split_whitespace().collect();
    // rest[0] = field 3 (state); field N -> rest[N - 3]
    let field = |n: usize| -> Option<&str> { rest.get(n - 3).copied() };
    let state = field(3)?.chars().next()?;
    let ppid: i32 = field(4)?.parse().ok()?;
    let pgid: i32 = field(5)?.parse().ok()?;
    let starttime: u64 = field(22)?.parse().ok()?;
    let _ = comm;
    Some(ProcInfo {
        pid,
        ppid,
        pgid,
        state,
        starttime,
        cmdline: String::new(),
    })
}

fn read_cmdline(pid: i32) -> String {
    let path = format!("/proc/{}/cmdline", pid);
    match fs::read(&path) {
        Ok(bytes) => bytes
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect::<Vec<_>>()
            .join(" "),
        Err(_) => String::new(),
    }
}

/// Every live process we can see.
pub fn list_procs() -> Vec<ProcInfo> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let pid: i32 = match name.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let Ok(raw) = fs::read_to_string(format!("/proc/{}/stat", pid)) else {
            continue;
        };
        let Some(mut info) = parse_stat(&raw) else {
            continue;
        };
        info.cmdline = read_cmdline(pid);
        out.push(info);
    }
    out
}

/// Our own pid and every ancestor of it — never pause these (that would freeze us
/// or the shell that is waiting on us).
pub fn ancestor_chain() -> Vec<i32> {
    let mut chain = Vec::new();
    let mut cur = std::process::id() as i32;
    let procs = list_procs();
    for _ in 0..64 {
        if cur <= 0 {
            break;
        }
        chain.push(cur);
        match procs.iter().find(|p| p.pid == cur) {
            Some(p) => cur = p.ppid,
            None => break,
        }
    }
    chain
}

pub(crate) fn looks_like_shell(cmdline: &str) -> bool {
    let c = cmdline.trim();
    if c.is_empty() {
        return false;
    }
    c.contains("/bin/sh")
        || c.contains("/bin/bash")
        || c.contains("/bin/dash")
        || c.contains("/bin/zsh")
        || c.contains("/usr/bin/sh")
        || c.contains("/usr/bin/bash")
        || c.contains("hermes-snap")
}

/// Hermes' own infrastructure — never a "terminal command", so never paused.
pub(crate) fn is_hermes_infra(cmdline: &str) -> bool {
    let c = cmdline.trim();
    if c.is_empty() {
        return true;
    }
    // The TUI / kernel runner / dashboard must never be paused.
    //
    // Deliberately name-based and narrow: Hermes embeds the session working
    // directory in every command wrapper (`builtin cd -- <cwd>`), so a
    // substring test on the project name would misclassify every command run
    // from that directory as infrastructure.
    c.contains("ui-tui")
        || c.contains("hermes_kernel")
        || c.contains("hermes dashboard")
        || c.contains("hermes_kernel_runner")
}

/// Every descendant of `root` (recursive via ppid), excluding `root` itself.
pub fn descendants(root: i32) -> Vec<ProcInfo> {
    let procs = list_procs();
    let mut by_ppid: HashMap<i32, Vec<ProcInfo>> = HashMap::new();
    for p in &procs {
        by_ppid.entry(p.ppid).or_default().push(p.clone());
    }
    let mut out = Vec::new();
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    seen.insert(root);
    while let Some(pid) = stack.pop() {
        if let Some(kids) = by_ppid.get(&pid) {
            for k in kids {
                if seen.insert(k.pid) {
                    out.push(k.clone());
                    stack.push(k.pid);
                }
            }
        }
    }
    out
}

/// Every live pid right now — used as the "already existed" snapshot when the
/// gate arms, so a terminal that starts AFTER the arm can be told apart from
/// the ones that were already running.
pub fn live_pids() -> HashSet<i32> {
    list_procs().into_iter().map(|p| p.pid).collect()
}

/// Where a pause signal has to go to freeze one command without dragging the
/// rest of the container down with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseScope {
    /// The command leads its own process group — stop the group, children included.
    Group(i32),
    /// The command shares a group with other processes — stop only this pid.
    Single(i32),
    /// Touching this would reach our own ancestry or the agent process.
    Skip,
}

/// Decide how to suspend one candidate.
///
/// Hermes' terminal tool starts every command with `start_new_session=True`, so a
/// real command is always the LEADER of its own process group. Anything that is
/// NOT a leader belongs to somebody else's group — in this container that is
/// `pgid=7`, the entrypoint chain holding the dashboard, the node TUI and this
/// daemon. Group-stopping one of those freezes the whole panel, so the scope
/// degrades to the single pid, and never to the foreign group.
pub fn pause_scope(p: &ProcInfo, agent_pid: i32, exclude: &[i32]) -> PauseScope {
    if exclude.contains(&p.pid) || p.pid == agent_pid {
        PauseScope::Skip
    } else if p.pgid == p.pid {
        PauseScope::Group(p.pgid)
    } else {
        PauseScope::Single(p.pid)
    }
}

/// Stop exactly what `scope` says, and nothing more.
pub fn suspend(scope: PauseScope) -> bool {
    match scope {
        PauseScope::Group(pgid) => pause_group(pgid),
        PauseScope::Single(pid) => signal(pid, libc::SIGSTOP),
        PauseScope::Skip => false,
    }
}

/// Undo [`suspend`].
pub fn release(scope: PauseScope) -> bool {
    match scope {
        PauseScope::Group(pgid) => resume_group(pgid),
        PauseScope::Single(pid) => signal(pid, libc::SIGCONT),
        PauseScope::Skip => false,
    }
}

fn signal(pid: i32, sig: i32) -> bool {
    unsafe { libc::kill(pid, sig) == 0 }
}

/// Find the terminal command the agent is currently running.
///
/// Hermes' terminal tool spawns each command as a descendant of the agent
/// process — a foreground shell wrapper (`/usr/bin/bash -c ... hermes-snap ...`)
/// or a raw exec (`sleep 90`) for background commands. Candidates are additionally
/// restricted to process-group leaders so the result is always something Hermes
/// owns and it is always safe to stop the whole group.
///
/// `exclude` is our own ancestry — pausing an ancestor would stop the daemon's
/// ability to send the matching SIGCONT.
pub fn find_running_terminal(agent_pid: i32, exclude: &[i32]) -> Option<ProcInfo> {
    find_running_terminal_excluding(agent_pid, exclude, &HashSet::new())
}

/// Same as [`find_running_terminal`], but pids in `skip` are ignored.
///
/// The armed gate uses this: the snapshot taken at arm time goes into `skip`, so
/// the only thing that can match is a terminal command started AFTER the budget
/// was blown.
pub fn find_running_terminal_excluding(
    agent_pid: i32,
    exclude: &[i32],
    skip: &HashSet<i32>,
) -> Option<ProcInfo> {
    let mut candidates: Vec<ProcInfo> = descendants(agent_pid)
        .into_iter()
        .filter(|p| p.state != 'Z' && p.state != 'X')
        .filter(|p| !exclude.contains(&p.pid))
        .filter(|p| !skip.contains(&p.pid))
        .filter(|p| !is_hermes_infra(&p.cmdline))
        .filter(|p| p.ppid == agent_pid || looks_like_shell(&p.cmdline))
        .filter(|p| p.pgid == p.pid)
        .collect();
    // Newest start time wins: that is the command in flight.
    candidates.sort_by_key(|p| std::cmp::Reverse(p.starttime));
    candidates.into_iter().next()
}

/// SIGSTOP the whole process group. Returns false if the group is gone.
pub fn pause_group(pgid: i32) -> bool {
    unsafe { libc::kill(-pgid, libc::SIGSTOP) == 0 }
}

/// SIGCONT the whole process group.
pub fn resume_group(pgid: i32) -> bool {
    unsafe { libc::kill(-pgid, libc::SIGCONT) == 0 }
}

/// Is the group currently stopped? (process state 'T')
pub fn group_is_stopped(pgid: i32) -> bool {
    list_procs()
        .into_iter()
        .filter(|p| p.pgid == pgid)
        .any(|p| p.state == 'T')
}

/// True when a process with this pid exists.
pub fn pid_alive(pid: i32) -> bool {
    Path::new(&format!("/proc/{}", pid)).exists()
}
