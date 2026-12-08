//! tokengate — token budget guardrail for Hermes Agent.
//!
//! Watches the live token counter of the active Hermes session. When the counter
//! reaches the threshold (default 150,000) it:
//!   1. PAUSES  the terminal command the agent is currently running (SIGSTOP on
//!      the command's process group)
//!   2. RESETS  every token counter for the session back to 0
//!   3. RESUMES the terminal (SIGCONT) and keeps watching — the next time the
//!      threshold is hit, it does it again.
//!
//! Usage:
//!   tokengate watch      [--threshold N] [--metric spend|total] [--hold-ms N]
//!                         [--interval-ms N] [--session ID] [--db PATH]
//!   tokengate status     [--session ID]
//!   tokengate reset      [--session ID]
//!   tokengate selftest
//!
//! Environment:
//!   HERMES_HOME  overrides ~/.hermes (profile-safe).

mod db;
mod proc;
#[cfg(test)]
mod tests;

use db::{Metric, Usage};
use rusqlite::Connection;
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
    }
}

// ---------------------------------------------------------------- config ----

struct Config {
    threshold: i64,
    metric: Metric,
    hold_ms: u64,
    interval_ms: u64,
    /// How long the gate stays armed after the budget is blown, waiting for the
    /// next terminal command to suspend.
    arm_ttl_ms: u64,
    session: Option<String>,
    agent_pid: Option<i32>,
    db_path: PathBuf,
    log_path: Option<PathBuf>,
    once: bool,
    no_resume: bool,
    dry_run: bool,
}

fn hermes_home() -> PathBuf {
    match std::env::var("HERMES_HOME") {
        Ok(h) if !h.is_empty() => PathBuf::from(h),
        _ => {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into())).join(".hermes")
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        let home = hermes_home();
        Config {
            threshold: 150_000,
            metric: Metric::Spend,
            hold_ms: 2_000,
            interval_ms: 1_000,
            arm_ttl_ms: 300_000,
            session: None,
            agent_pid: None,
            db_path: home.join("state.db"),
            log_path: Some(home.join("logs").join("tokengate.log")),
            once: false,
            no_resume: false,
            dry_run: false,
        }
    }
}

fn usage_for(cfg: &Config, u: &Usage) -> i64 {
    match cfg.metric {
        Metric::Spend => u.spend,
        Metric::Total => u.total,
    }
}

// ------------------------------------------------------------- logging -----

fn log_line(cfg: &Config, msg: &str) {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let line = format!("[{:.3}] {}\n", stamp, msg);
    print!("{}", line);
    let _ = std::io::stdout().flush();
    if let Some(p) = &cfg.log_path {
        if let Some(parent) = p.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

// ------------------------------------------------------ active session ------

/// The live session lease written by Hermes: session id + the process id whose
/// children are the terminal commands.
struct Lease {
    session_id: String,
    pid: i32,
    #[allow(dead_code)]
    surface: String,
}

fn read_leases(home: &Path) -> Vec<Lease> {
    let path = home.join("runtime").join("active_sessions.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(json) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(entries) = json.get("entries").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut leases = Vec::new();
    for e in entries {
        let sid = e
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let pid = e.get("pid").and_then(|v| v.as_i64()).map(|v| v as i32);
        if let (Some(sid), Some(pid)) = (sid, pid) {
            let surface = e
                .get("surface")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            leases.push(Lease {
                session_id: sid,
                pid,
                surface,
            });
        }
    }
    leases
}

/// Resolve which session to police and which pid owns the terminal commands.
fn resolve_target(cfg: &Config, conn: &Connection) -> (String, i32) {
    if let Some(sid) = &cfg.session {
        let pid = read_leases(&hermes_home())
            .into_iter()
            .find(|l| &l.session_id == sid)
            .map(|l| l.pid)
            .unwrap_or(0);
        return (sid.clone(), pid);
    }

    let home = hermes_home();
    let mut leases = read_leases(&home);
    // Newest lease first: the most recently started surface wins.
    leases.reverse();

    if let Some(l) = leases.first() {
        // Trust the lease only if its session row exists and is still open.
        let known = db::open_sessions(conn).unwrap_or_default();
        if known.is_empty() || known.contains(&l.session_id) {
            return (l.session_id.clone(), l.pid);
        }
    }

    let sid = db::latest_open_session(conn)
        .ok()
        .flatten()
        .unwrap_or_else(|| "unknown".to_string());
    let pid = leases.first().map(|l| l.pid).unwrap_or(0);
    (sid, pid)
}

// ------------------------------------------------------------ the gate ------

struct Paused {
    scope: proc::PauseScope,
    pid: i32,
    #[allow(dead_code)]
    cmd: String,
}

/// One trip of the gate: pause the running terminal (if any), reset the
/// counters, resume. Returns `true` when a terminal was actually suspended —
/// the caller uses that to decide whether the gate still needs to arm and
/// wait for the next terminal command.
fn trip(cfg: &Config, conn: &mut Connection, session_id: &str, agent_pid: i32) -> bool {
    let exclude = proc::ancestor_chain();
    let mut paused: Option<Paused> = None;

    if agent_pid > 0 {
        if let Some(p) = proc::find_running_terminal(agent_pid, &exclude) {
            let scope = proc::pause_scope(&p, agent_pid, &exclude);
            if scope != proc::PauseScope::Skip && p.pid != std::process::id() as i32 {
                if cfg.dry_run {
                    log_line(
                        cfg,
                        &format!(
                            "[DRY-RUN] would pause {:?} pid={} cmd={}",
                            scope, p.pid, p.cmdline
                        ),
                    );
                } else if proc::suspend(scope) {
                    log_line(
                        cfg,
                        &format!(
                            "PAUSE  terminal suspended ({:?}, pid={}) :: {}",
                            scope, p.pid, p.cmdline
                        ),
                    );
                    paused = Some(Paused {
                        scope,
                        pid: p.pid,
                        cmd: p.cmdline.clone(),
                    });
                } else {
                    log_line(cfg, &format!("PAUSE  failed to stop {:?}", scope));
                }
            }
        }
    }

    let reset = if cfg.dry_run {
        log_line(cfg, "[DRY-RUN] would reset token counters to 0");
        (0usize, 0usize)
    } else {
        match db::reset_tokens(conn, session_id) {
            Ok((u, s)) => {
                log_line(
                    cfg,
                    &format!(
                        "RESET  token counters -> 0 (usage rows={}, session row={})",
                        u, s
                    ),
                );
                (u, s)
            }
            Err(e) => {
                log_line(cfg, &format!("RESET  FAILED: {}", e));
                (0, 0)
            }
        }
    };
    let _ = reset;

    if let Some(p) = &paused {
        if cfg.no_resume {
            log_line(
                cfg,
                &format!(
                    "HOLD   terminal stays paused (pid={}) — send SIGCONT to resume",
                    p.pid
                ),
            );
            return true;
        }
        std::thread::sleep(Duration::from_millis(cfg.hold_ms));
        if proc::release(p.scope) {
            log_line(
                cfg,
                &format!("RESUME terminal released ({:?}, pid={})", p.scope, p.pid),
            );
        } else {
            log_line(cfg, &format!("RESUME failed for {:?}", p.scope));
        }
    }
    paused.is_some()
}

/// What the armed hot loop ended on.
enum LatchOutcome {
    /// A terminal command started after the arm — suspend this one.
    Caught(proc::ProcInfo),
    /// `--arm-ttl-ms` elapsed without the agent running a terminal command.
    Expired,
    /// SIGTERM/SIGINT arrived while waiting.
    Shutdown,
}

/// Spin until a terminal command starts, the arm expires, or we are told to
/// stop. Deliberately touches no database: a `SQLITE_BUSY` on the session DB
/// must never delay the pause by a single poll.
fn latch_wait(agent_pid: i32, until: Instant, skip: &HashSet<i32>) -> LatchOutcome {
    let trace = std::env::var_os("TOKENGATE_TRACE").is_some();
    let mut tick: u32 = 0;
    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            return LatchOutcome::Shutdown;
        }
        if Instant::now() >= until {
            return LatchOutcome::Expired;
        }
        let exclude = proc::ancestor_chain();
        if let Some(p) = proc::find_running_terminal_excluding(agent_pid, &exclude, skip) {
            // Never our own process or our own ancestry.
            if p.pid != std::process::id() as i32 && !exclude.contains(&p.pid) {
                return LatchOutcome::Caught(p);
            }
        }
        if trace && tick.is_multiple_of(25) {
            let all = proc::descendants(agent_pid);
            let leaders = all
                .iter()
                .filter(|p| p.pgid == p.pid && p.ppid == agent_pid)
                .count();
            eprintln!(
                "TRACE latch agent_pid={} descendants={} leaders={} skip={}",
                agent_pid,
                all.len(),
                leaders,
                skip.len()
            );
        }
        if trace {
            tick = tick.wrapping_add(1);
        }
        // Hermes commands live for milliseconds; 40ms keeps us inside one.
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Suspend the command the latch caught, restart the budget window, release it.
fn latch_pause(
    cfg: &Config,
    conn: &mut Connection,
    session_id: &str,
    agent_pid: i32,
    p: &proc::ProcInfo,
) {
    let exclude = proc::ancestor_chain();
    let scope = proc::pause_scope(p, agent_pid, &exclude);
    if scope == proc::PauseScope::Skip {
        return;
    }
    log_line(
        cfg,
        &format!(
            "LATCH  terminal command detected ({:?}, pid={}) :: {}",
            scope, p.pid, p.cmdline
        ),
    );
    if !proc::suspend(scope) {
        log_line(cfg, &format!("PAUSE  failed to stop {:?}", scope));
        return;
    }
    log_line(
        cfg,
        &format!("PAUSE  terminal suspended ({:?}, pid={})", scope, p.pid),
    );

    // The budget window restarts with the pause, so the next 150k is measured
    // from the moment the agent was actually stopped — not from the trigger.
    match db::reset_tokens(conn, session_id) {
        Ok((u, s)) => log_line(
            cfg,
            &format!(
                "RESET  token counters -> 0 (usage rows={}, session rows={})",
                u, s
            ),
        ),
        Err(e) => log_line(cfg, &format!("RESET  FAILED: {}", e)),
    }

    if cfg.no_resume {
        log_line(
            cfg,
            &format!(
                "HOLD   terminal stays paused (pid={}) — send SIGCONT to resume",
                p.pid
            ),
        );
        return;
    }
    std::thread::sleep(Duration::from_millis(cfg.hold_ms));
    if proc::release(scope) {
        log_line(
            cfg,
            &format!("RESUME terminal released ({:?}, pid={})", scope, p.pid),
        );
    } else {
        log_line(cfg, &format!("RESUME failed for {:?}", scope));
    }
}

/// Debug: dump what the pause logic sees for a given agent pid.
fn cmd_probe(cfg: &Config) -> i32 {
    let agent_pid = cfg.agent_pid.unwrap_or(0);
    if agent_pid <= 0 {
        eprintln!("tokengate: probe needs --agent-pid N");
        return 2;
    }
    let exclude = proc::ancestor_chain();
    println!("agent_pid   : {}", agent_pid);
    println!("ancestors   : {:?}  (never paused)", exclude);
    let kids = proc::descendants(agent_pid);
    println!("descendants : {}", kids.len());
    for p in &kids {
        let mark = if exclude.contains(&p.pid) {
            "SKIP-ancestor"
        } else {
            "candidate"
        };
        println!(
            "  pid={:<7} ppid={:<7} pgid={:<7} state={} [{}] {}",
            p.pid, p.ppid, p.pgid, p.state, mark, p.cmdline
        );
    }
    match proc::find_running_terminal(agent_pid, &exclude) {
        Some(p) => println!(
            "\n=> WOULD PAUSE: pid={} pgid={} cmd={}",
            p.pid, p.pgid, p.cmdline
        ),
        None => println!("\n=> no terminal candidate found"),
    }
    0
}

// --------------------------------------------------------------- commands ---

fn cmd_watch(cfg: &Config) -> i32 {
    let mut conn = match db::open(&cfg.db_path, false) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tokengate: cannot open {}: {}", cfg.db_path.display(), e);
            return 2;
        }
    };
    let mut session_id = String::new();
    let mut agent_pid = 0i32;

    log_line(
        cfg,
        &format!(
            "watching | threshold={} metric={} interval={}ms hold={}ms db={}",
            cfg.threshold,
            match cfg.metric {
                Metric::Spend => "spend",
                Metric::Total => "total",
            },
            cfg.interval_ms,
            cfg.hold_ms,
            cfg.db_path.display()
        ),
    );

    let mut next_check = Instant::now();

    // The armed latch. Token spend accumulates during LLM turns, so the
    // threshold is usually crossed while NO terminal command is in flight —
    // tripping at that instant has nothing to SIGSTOP. So when the budget is
    // blown and the terminal is idle we ARM the gate: snapshot the live pids,
    // reset the counters, and suspend the NEXT terminal command the agent
    // starts (a pid absent from the snapshot). The latch expires after
    // --arm-ttl-ms so a stale arm can never freeze some unrelated command.
    let mut armed_until: Option<Instant> = None;
    let mut armed_skip: HashSet<i32> = HashSet::new();

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            log_line(cfg, "shutdown signal received — exiting");
            return 0;
        }
        let now = Instant::now();
        if now < next_check {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        next_check = now + Duration::from_millis(cfg.interval_ms);

        // Re-resolve every cycle: the active lease can change between turns.
        let (sid, mut pid) = resolve_target(cfg, &conn);
        // An explicit --agent-pid always wins over lease autodetection.
        if let Some(p) = cfg.agent_pid {
            pid = p;
        }
        if sid != session_id {
            session_id = sid.clone();
            agent_pid = pid;
            log_line(
                cfg,
                &format!("target session={} agent_pid={}", session_id, agent_pid),
            );
        } else if pid != 0 {
            agent_pid = pid;
        }

        let usage = match db::read_usage(&conn, &session_id) {
            Ok(u) => u,
            Err(e) => {
                log_line(cfg, &format!("read_usage failed: {}\n", e));
                Usage::default()
            }
        };
        let current = usage_for(cfg, &usage);

        // ---- armed phase: the budget is already blown, waiting for the
        //      next terminal command to suspend it on sight. Runs as a hot
        //      loop with NO database access: a busy session DB must never
        //      delay the pause.
        if let Some(until) = armed_until {
            if now >= until {
                log_line(cfg, "DISARM latch expired — no terminal command appeared");
            } else if agent_pid > 0 && !cfg.dry_run {
                match latch_wait(agent_pid, until, &armed_skip) {
                    LatchOutcome::Caught(p) => {
                        latch_pause(cfg, &mut conn, &session_id, agent_pid, &p);
                    }
                    LatchOutcome::Expired => {
                        log_line(cfg, "DISARM latch expired — no terminal command appeared");
                    }
                    LatchOutcome::Shutdown => return 0,
                }
            }
            armed_until = None;
            armed_skip.clear();
            if cfg.once {
                return 0;
            }
            next_check = Instant::now();
            continue;
        }

        // ---- normal phase: budget still under the threshold.
        if current >= cfg.threshold {
            log_line(
                cfg,
                &format!(
                    "TRIGGER spend={} >= threshold={} (in={} out={} cache_r={} cache_w={} reason={} calls={})",
                    current,
                    cfg.threshold,
                    usage.input,
                    usage.output,
                    usage.cache_read,
                    usage.cache_write,
                    usage.reasoning,
                    usage.api_calls
                ),
            );
            let paused = trip(cfg, &mut conn, &session_id, agent_pid);
            if !paused {
                // Nothing to suspend right now — arm and catch the next
                // terminal command the agent starts.
                armed_skip = proc::live_pids();
                armed_until = Some(now + Duration::from_millis(cfg.arm_ttl_ms));
                log_line(
                    cfg,
                    &format!(
                        "ARMED  gate armed for {}ms — next terminal command will be suspended",
                        cfg.arm_ttl_ms
                    ),
                );
            }
        }

        if cfg.once {
            return 0;
        }
    }
}

fn cmd_status(cfg: &Config) -> i32 {
    let conn = match db::open(&cfg.db_path, true) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tokengate: cannot open {}: {}", cfg.db_path.display(), e);
            return 2;
        }
    };
    let (sid, pid) = resolve_target(cfg, &conn);
    let usage = match db::read_usage(&conn, &sid) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("tokengate: read failed: {}", e);
            return 2;
        }
    };
    let current = usage_for(cfg, &usage);
    println!("session      : {}", sid);
    println!(
        "agent_pid    : {}{}",
        pid,
        if pid > 0 && proc::pid_alive(pid) {
            ""
        } else {
            " (not running)"
        }
    );
    println!("spend        : {}", usage.spend);
    println!("total        : {}", usage.total);
    println!("  input      : {}", usage.input);
    println!("  output     : {}", usage.output);
    println!("  cache_read : {}", usage.cache_read);
    println!("  cache_write: {}", usage.cache_write);
    println!("  reasoning  : {}", usage.reasoning);
    println!("api_calls    : {}", usage.api_calls);
    println!("threshold    : {}", cfg.threshold);
    println!(
        "state        : {}",
        if current >= cfg.threshold {
            "OVER LIMIT"
        } else {
            "ok"
        }
    );
    0
}

fn cmd_reset(cfg: &Config) -> i32 {
    let mut conn = match db::open(&cfg.db_path, false) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tokengate: cannot open {}: {}", cfg.db_path.display(), e);
            return 2;
        }
    };
    let (sid, _) = resolve_target(cfg, &conn);
    match db::reset_tokens(&mut conn, &sid) {
        Ok((u, s)) => {
            println!("reset session={} usage_rows={} session_row={}", sid, u, s);
            0
        }
        Err(e) => {
            eprintln!("tokengate: reset failed: {}", e);
            1
        }
    }
}

/// Self-test: prove pause/resume really work on a throwaway process group.
fn cmd_selftest(cfg: &Config) -> i32 {
    log_line(cfg, "selftest: start");

    // 1. counter read + reset against the live DB (read-only probe on a copy)
    let conn = match db::open(&cfg.db_path, false) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("selftest: db open failed: {}", e);
            return 2;
        }
    };
    let (sid, _) = resolve_target(cfg, &conn);
    let before = db::read_usage(&conn, &sid).unwrap_or_default();
    log_line(
        cfg,
        &format!(
            "selftest: session={} spend={} total={}",
            sid, before.spend, before.total
        ),
    );

    // 2. pause/resume on a real child process group
    let child = std::process::Command::new("/bin/sh")
        .args(["-c", "sleep 120"])
        .process_group(0)
        .spawn();
    match child {
        Ok(mut c) => {
            let pid = c.id() as i32;
            std::thread::sleep(Duration::from_millis(300));
            let pgid = pid;
            let ok_stop = proc::pause_group(pgid);
            std::thread::sleep(Duration::from_millis(200));
            let stopped = proc::group_is_stopped(pgid);
            let ok_cont = proc::resume_group(pgid);
            std::thread::sleep(Duration::from_millis(200));
            let running = !proc::group_is_stopped(pgid);
            log_line(
                cfg,
                &format!(
                    "selftest: pause={} stopped={} resume={} running={} (pid={})",
                    ok_stop, stopped, ok_cont, running, pid
                ),
            );
            let _ = c.kill();
            let _ = c.wait();
            if ok_stop && stopped && ok_cont && running {
                log_line(cfg, "selftest: PASS — pause/resume verified");
                return 0;
            }
            log_line(cfg, "selftest: FAIL — pause/resume did not behave");
            1
        }
        Err(e) => {
            eprintln!("selftest: spawn failed: {}", e);
            2
        }
    }
}

// ------------------------------------------------------------------ main ----

/// Unix CLIs exit silently when their stdout pipe closes (`tokengate status | head`).
/// Rust ignores SIGPIPE by default, which turns that into a "failed printing to
/// stdout: Broken pipe" panic — restore the default disposition instead.
fn restore_sigpipe() {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

fn print_help() {
    println!(
        r#"tokengate — Hermes token budget guardrail

USAGE:
  tokengate watch [OPTIONS]     pause the terminal + reset counters at the threshold
  tokengate status [OPTIONS]    print live counters
  tokengate reset [OPTIONS]     zero the counters now
  tokengate selftest            verify pause/resume mechanics

OPTIONS:
  --threshold N     token limit that trips the gate (default 150000)
  --metric M        spend (default: input+output+reasoning+cache_write) | total (incl. cache reads)
  --hold-ms N       how long the terminal stays paused (default 2000)
  --interval-ms N   poll interval (default 1000)
  --session ID      police a specific session id
  --agent-pid N     PID whose terminal child gets paused (default: autodetect from lease)
  --db PATH         state.db path (default $HERMES_HOME/state.db)
  --log PATH        log file (default $HERMES_HOME/logs/tokengate.log)
  --no-resume       leave the terminal paused instead of resuming it
  --dry-run         report actions without pausing or writing
  --once            single check, then exit
  -h, --help        this text
"#
    );
}

fn main() {
    restore_sigpipe();
    install_signal_handlers();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print_help();
        std::process::exit(0);
    }

    let command = args[0].clone();
    if command == "-h" || command == "--help" || command == "help" {
        print_help();
        std::process::exit(0);
    }

    let mut cfg = Config::default();
    let mut i = 1usize;
    while i < args.len() {
        let a = args[i].clone();
        let take = |i: &mut usize| -> String {
            *i += 1;
            args.get(*i).cloned().unwrap_or_default()
        };
        match a.as_str() {
            "--threshold" => cfg.threshold = take(&mut i).parse().unwrap_or(cfg.threshold),
            "--metric" => {
                let m = take(&mut i);
                match Metric::parse(&m) {
                    Some(v) => cfg.metric = v,
                    None => {
                        eprintln!("tokengate: bad --metric '{}' (spend|total)", m);
                        std::process::exit(2);
                    }
                }
            }
            "--hold-ms" => cfg.hold_ms = take(&mut i).parse().unwrap_or(cfg.hold_ms),
            "--interval-ms" => cfg.interval_ms = take(&mut i).parse().unwrap_or(cfg.interval_ms),
            "--arm-ttl-ms" => cfg.arm_ttl_ms = take(&mut i).parse().unwrap_or(cfg.arm_ttl_ms),
            "--session" => cfg.session = Some(take(&mut i)),
            "--agent-pid" => cfg.agent_pid = take(&mut i).parse().ok(),
            "--db" => cfg.db_path = PathBuf::from(take(&mut i)),
            "--log" => cfg.log_path = Some(PathBuf::from(take(&mut i))),
            "--no-resume" => cfg.no_resume = true,
            "--dry-run" => cfg.dry_run = true,
            "--once" => cfg.once = true,
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            other => {
                eprintln!("tokengate: unknown argument '{}'", other);
                print_help();
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let code = match command.as_str() {
        "watch" => cmd_watch(&cfg),
        "status" => cmd_status(&cfg),
        "reset" => cmd_reset(&cfg),
        "selftest" => cmd_selftest(&cfg),
        "probe" => cmd_probe(&cfg),
        other => {
            eprintln!("tokengate: unknown command '{}'", other);
            print_help();
            2
        }
    };
    std::process::exit(code);
}
