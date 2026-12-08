//! SQLite access to the Hermes state store.
//!
//! Live counters live in `sessions` (main agent loop) and `session_model_usage`
//! (per model / per task, includes aux calls). Hermes writes BOTH with delta
//! semantics (`col = col + ?`), so zeroing them restarts the counter from 0 and
//! the next API call accumulates on top of the new baseline.

use rusqlite::{Connection, OpenFlags};
use std::path::Path;

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub reasoning: i64,
    pub api_calls: i64,
    pub spend: i64,
    pub total: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    /// Tokens you actually pay for: input + output + reasoning + cache writes.
    Spend,
    /// Every token that crossed the wire, cache reads included.
    Total,
}

impl Metric {
    pub fn parse(s: &str) -> Option<Metric> {
        match s {
            "spend" | "cost" => Some(Metric::Spend),
            "total" | "all" => Some(Metric::Total),
            _ => None,
        }
    }
}

pub fn open(db_path: &Path, readonly: bool) -> rusqlite::Result<Connection> {
    let flags = if readonly {
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_URI
    };
    let conn = Connection::open_with_flags(db_path, flags)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    Ok(conn)
}

/// Cumulative usage for one session, summed across every model/task row.
pub fn read_usage(conn: &Connection, session_id: &str) -> rusqlite::Result<Usage> {
    let (mut input, mut output, mut cache_read, mut cache_write, mut reasoning, mut api_calls) = {
        let mut stmt = conn.prepare(
            "SELECT COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0),
                    COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(cache_write_tokens),0),
                    COALESCE(SUM(reasoning_tokens),0), COALESCE(SUM(api_call_count),0)
             FROM session_model_usage WHERE session_id = ?1",
        )?;
        let mut rows = stmt.query([session_id])?;
        match rows.next()? {
            Some(row) => (
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ),
            None => (0, 0, 0, 0, 0, 0),
        }
    };

    // The sessions row mirrors the main loop. session_model_usage already holds
    // that main-loop row, so only add the difference — never the whole row.
    let (si, so, sc, scw, sr, sa, main_in) = {
        let mut stmt = conn.prepare(
            "SELECT COALESCE(input_tokens,0), COALESCE(output_tokens,0), COALESCE(cache_read_tokens,0),
                    COALESCE(cache_write_tokens,0), COALESCE(reasoning_tokens,0), COALESCE(api_call_count,0)
             FROM sessions WHERE id = ?1",
        )?;
        let mut rows = stmt.query([session_id])?;
        let row = match rows.next()? {
            Some(r) => (
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ),
            None => (0, 0, 0, 0, 0, 0),
        };
        let main_in: i64 = {
            let mut s2 = conn.prepare(
                "SELECT COALESCE(SUM(input_tokens),0) FROM session_model_usage
                 WHERE session_id = ?1 AND task = ''",
            )?;
            s2.query_row([session_id], |r| r.get(0))?
        };
        (row.0, row.1, row.2, row.3, row.4, row.5, main_in)
    };

    if si > main_in {
        input += si - main_in;
        output += so;
        cache_read += sc;
        cache_write += scw;
        reasoning += sr;
        api_calls += sa;
    }

    let spend = input + output + reasoning + cache_write;
    let total = spend + cache_read;
    Ok(Usage {
        input,
        output,
        cache_read,
        cache_write,
        reasoning,
        api_calls,
        spend,
        total,
    })
}

/// Zero every token counter for the session, in one transaction.
///
/// Deliberately NOT touched:
///   - api_call_count       : drives billing-route attribution (first accounted route)
///   - estimated_cost_usd   : money ledger, not a token counter
///   - actual_cost_usd      : money ledger, not a token counter
pub fn reset_tokens(conn: &mut Connection, session_id: &str) -> rusqlite::Result<(usize, usize)> {
    let tx = conn.transaction()?;
    let usage_rows = {
        let mut stmt = tx.prepare(
            "UPDATE session_model_usage SET input_tokens = 0, output_tokens = 0,
                    cache_read_tokens = 0, cache_write_tokens = 0, reasoning_tokens = 0
             WHERE session_id = ?1",
        )?;
        stmt.execute([session_id])?
    };
    let session_rows = {
        let mut stmt = tx.prepare(
            "UPDATE sessions SET input_tokens = 0, output_tokens = 0,
                    cache_read_tokens = 0, cache_write_tokens = 0, reasoning_tokens = 0
             WHERE id = ?1",
        )?;
        stmt.execute([session_id])?
    };
    tx.commit()?;
    Ok((usage_rows, session_rows))
}

/// Newest session that has not ended — used when no active lease is registered.
pub fn latest_open_session(conn: &Connection) -> rusqlite::Result<Option<String>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM sessions WHERE ended_at IS NULL ORDER BY started_at DESC LIMIT 1",
    )?;
    let mut rows = stmt.query([])?;
    match rows.next()? {
        Some(row) => Ok(Some(row.get::<_, String>(0)?)),
        None => Ok(None),
    }
}

/// All sessions that have not ended, newest first.
pub fn open_sessions(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt =
        conn.prepare("SELECT id FROM sessions WHERE ended_at IS NULL ORDER BY started_at DESC")?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(row.get::<_, String>(0)?);
    }
    Ok(out)
}
