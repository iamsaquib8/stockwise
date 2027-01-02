//! Single-writer runtime lockfile (`gateway.lock`) under `stockwise_types::folders::data_dir()`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use stockwise_types::private_fs;
use thiserror::Error;

/// Canonical lockfile name inside `stockwise_types::folders::data_dir()`.
pub const LOCK_FILE_NAME: &str = "gateway.lock";

/// Metadata stored inside `gateway.lock` while `stockwise serve` is running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayLockInfo {
    /// OS process id of the running gateway.
    pub pid: u32,
    /// Bound HTTP host:port (e.g. `"127.0.0.1:5000"`).
    pub http_addr: String,
    /// Bound WebSocket host:port (e.g. `"127.0.0.1:8765"`), if enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_addr: Option<String>,
    /// Active gateway mode (`"analyze"`, `"propose"`, `"shadow_live"`, `"sandbox"`).
    pub mode: String,
    /// UTC start time.
    pub started_at: DateTime<Utc>,
}

/// Lock acquisition errors.
#[derive(Debug, Error)]
pub enum LockError {
    /// Another gateway process is already running in this data folder.
    #[error("gateway is already running (pid {}, listening on {})", .0.pid, .0.http_addr)]
    AlreadyRunning(GatewayLockInfo),
    /// Filesystem I/O failure.
    #[error("gateway lock error: {0}")]
    Io(#[from] std::io::Error),
}

/// RAII guard owning `gateway.lock`; removes the file cleanly when dropped.
pub struct GatewayLock {
    path: PathBuf,
    info: GatewayLockInfo,
}

impl GatewayLock {
    /// Acquire `gateway.lock` inside `data_dir`, rejecting if a live PID holds it.
    pub fn acquire(data_dir: &Path, http_addr: String, mode: String) -> Result<Self, LockError> {
        Self::acquire_with_ws(data_dir, http_addr, None, mode)
    }

    /// Acquire `gateway.lock` recording both HTTP and WebSocket bind addresses.
    pub fn acquire_with_ws(
        data_dir: &Path,
        http_addr: String,
        ws_addr: Option<String>,
        mode: String,
    ) -> Result<Self, LockError> {
        private_fs::create_dir_all(data_dir)?;
        let path = data_dir.join(LOCK_FILE_NAME);
        if let Some(existing) = read_lock_at(&path)
            && is_pid_alive(existing.pid)
        {
            return Err(LockError::AlreadyRunning(existing));
        }
        let info = GatewayLockInfo {
            pid: std::process::id(),
            http_addr,
            ws_addr,
            mode,
            started_at: Utc::now(),
        };
        let bytes = serde_json::to_vec_pretty(&info)
            .map_err(|e| std::io::Error::other(format!("serialize lock: {e}")))?;
        private_fs::write(&path, &bytes)?;
        Ok(Self { path, info })
    }

    /// Borrow lock metadata.
    #[must_use]
    pub fn info(&self) -> &GatewayLockInfo {
        &self.info
    }

    /// Update the stored mode in `gateway.lock` after a mode switch.
    pub fn update_mode(&mut self, mode: &str) -> Result<(), LockError> {
        self.info.mode = mode.to_string();
        let bytes = serde_json::to_vec_pretty(&self.info)
            .map_err(|e| std::io::Error::other(format!("serialize lock: {e}")))?;
        private_fs::write(&self.path, &bytes)?;
        Ok(())
    }
}

impl Drop for GatewayLock {
    fn drop(&mut self) {
        // Only remove if our PID still owns it.
        if let Some(current) = read_lock_at(&self.path)
            && current.pid == self.info.pid
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Inspect `data_dir/gateway.lock` and return active gateway info if its PID is alive.
#[must_use]
pub fn active_gateway(data_dir: &Path) -> Option<GatewayLockInfo> {
    let info = read_lock_at(&data_dir.join(LOCK_FILE_NAME))?;
    is_pid_alive(info.pid).then_some(info)
}

fn read_lock_at(path: &Path) -> Option<GatewayLockInfo> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(unix)]
fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    // Check via `/proc/<pid>` when present (Linux) or `kill -0` fallback on macOS/BSD.
    let proc_path = PathBuf::from(format!("/proc/{pid}"));
    if Path::new("/proc").exists() {
        return proc_path.exists();
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(unix))]
fn is_pid_alive(pid: u32) -> bool {
    pid == std::process::id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_prevents_duplicate_and_cleans_up_on_drop() {
        let dir = std::env::temp_dir().join(format!("stockwise-gw-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let lock =
                GatewayLock::acquire(&dir, "127.0.0.1:5000".into(), "analyze".into()).unwrap();
            assert_eq!(lock.info().pid, std::process::id());
            assert!(active_gateway(&dir).is_some());
            let err = GatewayLock::acquire(&dir, "127.0.0.1:5001".into(), "analyze".into())
                .err()
                .expect("second lock must fail while active");
            assert!(matches!(err, LockError::AlreadyRunning(_)));
        }
        assert!(active_gateway(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
