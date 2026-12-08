//! Unit tests for the token accounting and process-detection logic.
//!
//! The DB tests build an in-memory SQLite with the same columns the Hermes
//! state store uses, so the aggregation/reset semantics are pinned down without
//! touching the live database.

use crate::db::{self, Metric};
use crate::proc;
use rusqlite::Connection;

// --------------------------------------------------------------- fixtures ---

const SCHEMA: &str = "
CREATE TABLE sessions (
    id                TEXT PRIMARY KEY,
    input_tokens      INTEGER,
    output_tokens     INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    reasoning_tokens  INTEGER,
    api_call_count    INTEGER,
    estimated_cost_usd REAL,
    actual_cost_usd   REAL,
    started_at        INTEGER,
    ended_at          INTEGER
);
CREATE TABLE session_model_usage (
    session_id         TEXT,
    model              TEXT,
    task               TEXT,
    input_tokens       INTEGER,
    output_tokens      INTEGER,
    cache_read_tokens  INTEGER,
    cache_write_tokens INTEGER,
    reasoning_tokens   INTEGER,
    api_call_count     INTEGER
);";

fn fixture() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn
}

/// A session whose `sessions` row mirrors the main-loop `session_model_usage`
/// row exactly — the normal Hermes CLI/TUI shape.
fn seed_mirrored(conn: &Connection, sid: &str) {
    conn.execute(
        "INSERT INTO sessions (id, input_tokens, output_tokens, cache_read_tokens,
                cache_write_tokens, reasoning_tokens, api_call_count, started_at)
         VALUES (?1, 1000, 200, 5000, 0, 100, 7, 100)",
        [sid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_model_usage (session_id, model, task, input_tokens,
                output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, api_call_count)
         VALUES (?1, 'm', '', 1000, 200, 5000, 0, 100, 7)",
        [sid],
    )
    .unwrap();
}

// ------------------------------------------------------------------- db ----

#[test]
fn read_usage_sums_every_task_row() {
    let conn = fixture();
    conn.execute(
        "INSERT INTO session_model_usage (session_id, model, task, input_tokens,
                output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, api_call_count)
         VALUES ('s1','m','',      100, 10, 900, 0, 5, 2),
                ('s1','m','aux',    50,  5, 100, 7, 1, 1),
                ('s2','m','',     9999, 9,   9, 0, 9, 9)",
        [],
    )
    .unwrap();

    let u = db::read_usage(&conn, "s1").unwrap();
    assert_eq!(u.input, 150);
    assert_eq!(u.output, 15);
    assert_eq!(u.cache_read, 1000);
    assert_eq!(u.cache_write, 7);
    assert_eq!(u.reasoning, 6);
    assert_eq!(u.api_calls, 3);
}

#[test]
fn read_usage_does_not_double_count_the_sessions_row() {
    // sessions row == main-loop usage row: counting it again would inflate
    // the total by exactly the main loop's usage.
    let conn = fixture();
    seed_mirrored(&conn, "s1");

    let u = db::read_usage(&conn, "s1").unwrap();
    assert_eq!(u.input, 1000, "sessions row must not be added twice");
    assert_eq!(u.output, 200);
    assert_eq!(u.cache_read, 5000);
    assert_eq!(u.reasoning, 100);
    assert_eq!(u.api_calls, 7);
}

#[test]
fn read_usage_adds_sessions_row_excess() {
    // The gateway path writes the sessions row with absolute totals that can
    // run ahead of the per-task rows; the difference must still be counted.
    let conn = fixture();
    conn.execute(
        "INSERT INTO sessions (id, input_tokens, output_tokens, cache_read_tokens,
                cache_write_tokens, reasoning_tokens, api_call_count, started_at)
         VALUES ('s1', 1500, 200, 5000, 0, 100, 7, 100)",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO session_model_usage (session_id, model, task, input_tokens,
                output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, api_call_count)
         VALUES ('s1','m','', 1000, 200, 5000, 0, 100, 7)",
        [],
    )
    .unwrap();

    let u = db::read_usage(&conn, "s1").unwrap();
    assert_eq!(u.input, 1500, "excess 500 over the main row must be added");
}

#[test]
fn spend_excludes_cache_reads_but_total_includes_them() {
    let conn = fixture();
    seed_mirrored(&conn, "s1");

    let u = db::read_usage(&conn, "s1").unwrap();
    assert_eq!(u.spend, 1000 + 200 + 100, "spend = in + out + reasoning");
    assert_eq!(u.total, u.spend + 5000);
}

#[test]
fn reset_tokens_zeroes_counters_but_keeps_ledgers() {
    let conn = fixture();
    seed_mirrored(&conn, "s1");
    conn.execute(
        "UPDATE sessions SET estimated_cost_usd = 1.25, actual_cost_usd = 0.75 WHERE id = 's1'",
        [],
    )
    .unwrap();

    let mut conn = conn;
    let (usage_rows, session_rows) = db::reset_tokens(&mut conn, "s1").unwrap();
    assert_eq!(usage_rows, 1);
    assert_eq!(session_rows, 1);

    let u = db::read_usage(&conn, "s1").unwrap();
    assert_eq!(u.spend, 0, "counters must be back to zero");
    assert_eq!(u.total, 0);

    // api_call_count drives billing-route attribution — it must survive.
    // The money ledger is not a token counter — it must survive too.
    let (calls, est, act): (i64, f64, f64) = conn
        .query_row(
            "SELECT api_call_count, estimated_cost_usd, actual_cost_usd FROM sessions WHERE id='s1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(calls, 7, "api_call_count must not be reset");
    assert_eq!(est, 1.25);
    assert_eq!(act, 0.75);
}

#[test]
fn reset_only_touches_the_targeted_session() {
    let conn = fixture();
    seed_mirrored(&conn, "s1");
    seed_mirrored(&conn, "s2");

    let mut conn = conn;
    db::reset_tokens(&mut conn, "s1").unwrap();

    assert_eq!(db::read_usage(&conn, "s1").unwrap().spend, 0);
    assert_eq!(
        db::read_usage(&conn, "s2").unwrap().spend,
        1300,
        "other sessions must be untouched"
    );
}

#[test]
fn latest_open_session_picks_the_newest_unfinished() {
    let conn = fixture();
    conn.execute(
        "INSERT INTO sessions (id, started_at, ended_at) VALUES
            ('old', 100, NULL), ('new', 200, NULL), ('done', 300, 400)",
        [],
    )
    .unwrap();
    assert_eq!(
        db::latest_open_session(&conn).unwrap().as_deref(),
        Some("new")
    );
    assert_eq!(db::open_sessions(&conn).unwrap(), vec!["new", "old"]);
}

#[test]
fn metric_parses_its_aliases() {
    assert_eq!(Metric::parse("spend"), Some(Metric::Spend));
    assert_eq!(Metric::parse("cost"), Some(Metric::Spend));
    assert_eq!(Metric::parse("total"), Some(Metric::Total));
    assert_eq!(Metric::parse("all"), Some(Metric::Total));
    assert_eq!(Metric::parse("nonsense"), None);
}

// ----------------------------------------------------------------- proc ----

#[test]
fn parse_stat_handles_comm_with_spaces_and_parens() {
    // Build a well-formed stat line field by field: hand-counting 50 fields
    // is a great way to test the wrong offset.
    let mut fields = vec![
        "1234",
        "(my (weird) proc)",
        "S", // pid, comm, state
        "42",
        "42",
        "41",
        "3000", // ppid, pgrp, session, tty_nr
    ];
    fields.extend(std::iter::repeat_n("0", 14)); // fields 8..=21
    fields.push("987654"); // field 22 = starttime
    fields.extend(std::iter::repeat_n("0", 30)); // fields 23..=52
    let raw = fields.join(" ");

    let p = proc::parse_stat(&raw).unwrap();
    assert_eq!(p.pid, 1234);
    assert_eq!(p.ppid, 42);
    assert_eq!(p.pgid, 42);
    assert_eq!(p.state, 'S');
    assert_eq!(p.starttime, 987654);
}

#[test]
fn parse_stat_reads_the_real_self_entry() {
    let raw = std::fs::read_to_string(format!("/proc/{}/stat", std::process::id())).unwrap();
    let p = proc::parse_stat(&raw).unwrap();
    assert_eq!(p.pid, std::process::id() as i32);
    assert!(p.ppid > 0);
    assert!(!p.state.is_whitespace());
}

#[test]
fn shell_detection_matches_real_shells_only() {
    assert!(proc::looks_like_shell(
        "/usr/bin/bash -c source /x/hermes-snap-a.sh"
    ));
    assert!(proc::looks_like_shell("/bin/sh -c sleep 60"));
    assert!(!proc::looks_like_shell("sleep 90"));
    assert!(!proc::looks_like_shell(""));
}

#[test]
fn hermes_infrastructure_is_never_a_pause_target() {
    assert!(proc::is_hermes_infra(
        "/usr/local/bin/node /jb/ui-tui/dist/entry.js"
    ));
    assert!(proc::is_hermes_infra(
        "python /tmp/hermes_kernel_x/hermes_kernel_runner.py"
    ));
    assert!(!proc::is_hermes_infra("sleep 90"));
    // An unreadable cmdline is treated as infrastructure: never pause what we
    // cannot identify.
    assert!(proc::is_hermes_infra(""));

    // Regression: Hermes embeds the session cwd into every command wrapper
    // (`builtin cd -- /home/container/tokengate`). Treating that as "our own
    // infrastructure" silently disabled the pause for every command run from
    // the project directory.
    let wrapper = "/usr/bin/bash -c source .../hermes-snap.sh || true \
                   builtin cd -- /home/container/tokengate || exit 126 eval 'sleep 4'";
    assert!(!proc::is_hermes_infra(wrapper));
}

#[test]
fn ancestor_chain_starts_at_self_and_reaches_init() {
    let chain = proc::ancestor_chain();
    assert_eq!(chain[0], std::process::id() as i32);
    assert!(chain.len() >= 2);
    assert_eq!(chain[chain.len() - 1], 1, "chain must terminate at init");
    let mut sorted = chain.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), chain.len(), "chain must not contain cycles");
}

#[test]
fn descendants_contains_our_own_children() {
    let me = std::process::id() as i32;
    let kids = proc::descendants(me);
    // The test binary itself has no children, but the walk must terminate and
    // must not include the root.
    assert!(!kids.iter().any(|p| p.pid == me));
}

#[test]
fn pid_alive_detects_live_and_dead_pids() {
    assert!(proc::pid_alive(std::process::id() as i32));
    assert!(!proc::pid_alive(4_000_000));
}

#[test]
fn live_pids_contains_self_and_is_a_real_snapshot() {
    let snap = proc::live_pids();
    assert!(snap.contains(&(std::process::id() as i32)));
    assert!(snap.contains(&1), "init must be in the snapshot");
}

#[test]
fn latch_skips_pids_that_already_existed_at_arm_time() {
    let _g = proc_tree_lock();
    // A snapshot containing every live pid means every running process is
    // "already seen" — so nothing qualifies as a newly started terminal.
    let everything = proc::live_pids();
    let me = std::process::id() as i32;
    assert!(proc::find_running_terminal_excluding(me, &[], &everything).is_none());
}

/// Serializes tests that inspect the live process tree: cargo runs tests in
/// parallel threads inside ONE process, so a setsid'd `sleep` spawned by one
/// test is a legitimate candidate for its neighbours.
fn proc_tree_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn latch_finds_a_child_started_after_the_snapshot() {
    let _g = proc_tree_lock();
    // Snapshot BEFORE spawning: the child is new, so it must be visible.
    let before = proc::live_pids();
    // Hermes starts every terminal command with `start_new_session=True`, which
    // makes the command its own process-group leader. A plain spawn would inherit
    // our group and must NOT be a candidate (stopping it would stop us too).
    let mut child = unsafe {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("sleep")
            .arg("30")
            .pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
            .spawn()
            .expect("spawn sleep")
    };

    // The child is a direct child of this process, exactly how Hermes' terminal
    // tool spawns commands relative to the agent.
    let me = std::process::id() as i32;
    let mut found = None;
    for _ in 0..50 {
        found = proc::find_running_terminal_excluding(me, &[], &before);
        if found.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let hit = found.expect("the freshly spawned sleep must be detected");
    assert_eq!(hit.pid, child.id() as i32);
    assert_eq!(hit.pgid, hit.pid, "a real command leads its own group");

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn a_child_sharing_our_group_is_never_a_candidate() {
    let _g = proc_tree_lock();
    // This is the container-freeze bug pinned as a test: a descendant that is
    // NOT a group leader shares its group with the whole panel (entrypoint ->
    // hermes -> dashboard -> this test). Stopping that group stops everything,
    // so it must be filtered out.
    let before = proc::live_pids();
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn sleep");

    let me = std::process::id() as i32;
    let mut guard = None;
    for _ in 0..25 {
        guard = proc::find_running_terminal_excluding(me, &[], &before);
        if guard.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        guard.is_none(),
        "a non-leader descendant shares the container group and must be skipped"
    );

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn pause_scope_never_groups_a_foreign_pgid() {
    let ours = [1_000_i32]; // our own pid + ancestry
    let leader = proc::ProcInfo {
        pid: 2_000,
        ppid: 1,
        pgid: 2_000,
        state: 'S',
        starttime: 0,
        cmdline: "sleep 90".into(),
    };
    assert_eq!(
        proc::pause_scope(&leader, 1, &ours),
        proc::PauseScope::Group(2_000)
    );

    let foreign = proc::ProcInfo {
        pid: 2_001,
        ppid: 1,
        pgid: 7, // the entrypoint group holding the whole panel
        state: 'S',
        starttime: 0,
        cmdline: "npm".into(),
    };
    assert_eq!(
        proc::pause_scope(&foreign, 1, &ours),
        proc::PauseScope::Single(2_001),
        "a non-leader must degrade to a single-pid stop, never a group stop"
    );

    let ancestor = proc::ProcInfo {
        pid: 1_000,
        ppid: 1,
        pgid: 1_000,
        state: 'S',
        starttime: 0,
        cmdline: "bash".into(),
    };
    assert_eq!(
        proc::pause_scope(&ancestor, 1, &ours),
        proc::PauseScope::Skip,
        "our own ancestry is never signalled"
    );
}
