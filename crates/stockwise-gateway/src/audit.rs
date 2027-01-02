//! Structured SQLite WAL audit log and request latency telemetry (`gateway-audit.db`).

use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::path::Path;
use std::sync::Mutex;
use stockwise_types::private_fs;
use thiserror::Error;

const SCHEMA_SQL: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;

CREATE TABLE IF NOT EXISTS gateway_audit (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_utc       TEXT NOT NULL,
    key_name     TEXT NOT NULL,
    client_ip    TEXT NOT NULL,
    method       TEXT NOT NULL,
    endpoint     TEXT NOT NULL,
    symbol       TEXT,
    mode         TEXT NOT NULL,
    http_status  INTEGER NOT NULL,
    latency_us   INTEGER NOT NULL,
    verdict      TEXT NOT NULL,
    detail       TEXT
);

CREATE INDEX IF NOT EXISTS idx_gateway_audit_ts ON gateway_audit(id DESC);
"#;

/// Audit storage error.
#[derive(Debug, Error)]
pub enum AuditError {
    /// Filesystem creation/permission error.
    #[error("audit folder error: {0}")]
    Io(#[from] std::io::Error),
    /// SQLite error.
    #[error("audit sqlite error: {0}")]
    Sql(#[from] rusqlite::Error),
}

/// One recorded gateway HTTP request/decision.
#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry {
    /// Auto-increment row id.
    pub id: i64,
    /// RFC3339 UTC timestamp.
    pub ts_utc: String,
    /// Authenticated key name or `"anonymous"`.
    pub key_name: String,
    /// Resolved client IP address.
    pub client_ip: String,
    /// HTTP method (`GET`, `POST`, ...).
    pub method: String,
    /// Route path (e.g. `/api/v1/placeorder`).
    pub endpoint: String,
    /// Optional target symbol.
    pub symbol: Option<String>,
    /// Active gateway mode when processed.
    pub mode: String,
    /// HTTP status code returned.
    pub http_status: u16,
    /// End-to-end handler latency in microseconds.
    pub latency_us: u64,
    /// Outcome label (`ok`, `rejected`, `unauthorized`, `rate_limited`, `error`).
    pub verdict: String,
    /// Optional short non-secret detail.
    pub detail: Option<String>,
}

/// New audit event to append.
#[derive(Debug, Clone)]
pub struct NewAuditEntry<'a> {
    pub key_name: &'a str,
    pub client_ip: &'a str,
    pub method: &'a str,
    pub endpoint: &'a str,
    pub symbol: Option<&'a str>,
    pub mode: &'a str,
    pub http_status: u16,
    pub latency_us: u64,
    pub verdict: &'a str,
    pub detail: Option<&'a str>,
}

/// Summary latency statistics across recent requests.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LatencySummary {
    /// Total recorded requests in audit table.
    pub total_requests: u64,
    /// Median latency in microseconds (over up to the last 1,000 requests).
    pub p50_us: u64,
    /// 95th percentile latency in microseconds.
    pub p95_us: u64,
    /// 99th percentile latency in microseconds.
    pub p99_us: u64,
}

/// SQLite-backed append-only gateway audit log.
pub struct AuditLog {
    conn: Mutex<Connection>,
}

impl AuditLog {
    /// Open or create an audit database at `path` with owner-only permissions.
    pub fn open(path: &Path) -> Result<Self, AuditError> {
        if let Some(parent) = path.parent() {
            private_fs::create_dir_all(parent)?;
        }
        private_fs::prepare_sqlite(path);
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Open an in-memory audit database (for offline tests).
    pub fn open_in_memory() -> Result<Self, AuditError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Record a request/decision entry.
    pub fn record(&self, entry: &NewAuditEntry<'_>) -> Result<(), AuditError> {
        let now: DateTime<Utc> = Utc::now();
        let conn = self.conn.lock().expect("audit mutex poisoned");
        conn.execute(
            "INSERT INTO gateway_audit
                (ts_utc, key_name, client_ip, method, endpoint, symbol, mode, http_status, latency_us, verdict, detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                now.to_rfc3339(),
                entry.key_name,
                entry.client_ip,
                entry.method,
                entry.endpoint,
                entry.symbol,
                entry.mode,
                i64::from(entry.http_status),
                i64::try_from(entry.latency_us).unwrap_or(i64::MAX),
                entry.verdict,
                entry.detail,
            ],
        )?;
        Ok(())
    }

    /// Return the newest `limit` audit entries.
    pub fn recent(&self, limit: usize) -> Result<Vec<AuditEntry>, AuditError> {
        let limit = i64::try_from(limit.min(500)).unwrap_or(100);
        let conn = self.conn.lock().expect("audit mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, ts_utc, key_name, client_ip, method, endpoint, symbol, mode,
                    http_status, latency_us, verdict, detail
             FROM gateway_audit
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit], |row| {
                let status: i64 = row.get(8)?;
                let latency: i64 = row.get(9)?;
                Ok(AuditEntry {
                    id: row.get(0)?,
                    ts_utc: row.get(1)?,
                    key_name: row.get(2)?,
                    client_ip: row.get(3)?,
                    method: row.get(4)?,
                    endpoint: row.get(5)?,
                    symbol: row.get(6)?,
                    mode: row.get(7)?,
                    http_status: u16::try_from(status).unwrap_or(0),
                    latency_us: u64::try_from(latency).unwrap_or(0),
                    verdict: row.get(10)?,
                    detail: row.get(11)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Compute p50/p95/p99 latency summary over the most recent 1,000 requests.
    pub fn latency_summary(&self) -> Result<LatencySummary, AuditError> {
        let conn = self.conn.lock().expect("audit mutex poisoned");
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM gateway_audit", [], |r| r.get(0))?;
        let mut stmt =
            conn.prepare("SELECT latency_us FROM gateway_audit ORDER BY id DESC LIMIT 1000")?;
        let mut samples = stmt
            .query_map([], |r| {
                let v: i64 = r.get(0)?;
                Ok(u64::try_from(v).unwrap_or(0))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        samples.sort_unstable();
        Ok(LatencySummary {
            total_requests: u64::try_from(total).unwrap_or(0),
            p50_us: percentile(&samples, 50),
            p95_us: percentile(&samples, 95),
            p99_us: percentile(&samples, 99),
        })
    }
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (sorted.len().saturating_sub(1) * pct) / 100;
    sorted[idx]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_records_entries_and_computes_percentiles() {
        let log = AuditLog::open_in_memory().unwrap();
        for us in [100_u64, 200, 300, 400, 5000] {
            log.record(&NewAuditEntry {
                key_name: "bot",
                client_ip: "127.0.0.1",
                method: "POST",
                endpoint: "/api/v1/placeorder",
                symbol: Some("RELIANCE.NS"),
                mode: "analyze",
                http_status: 200,
                latency_us: us,
                verdict: "ok",
                detail: None,
            })
            .unwrap();
        }
        let entries = log.recent(10).unwrap();
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].latency_us, 5000);

        let summary = log.latency_summary().unwrap();
        assert_eq!(summary.total_requests, 5);
        assert_eq!(summary.p50_us, 300);
        assert!(summary.p99_us >= 400);
    }
}
