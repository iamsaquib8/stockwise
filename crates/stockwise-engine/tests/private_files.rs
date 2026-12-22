//! The paper ledger is readable only by its owner, whatever the umask.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use stockwise_engine::PaperBackplane;

const CHILD_DIR: &str = "STOCKWISE_TEST_PRIVATE_DIR";

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn paper_ledger_files_are_owner_only_under_an_open_umask() {
    if let Some(base) = std::env::var_os(CHILD_DIR) {
        check_ledger(Path::new(&base));
        return;
    }
    let base = std::env::temp_dir().join(format!("stockwise-paper-modes-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    chmod(&base, 0o755);
    // The umask is process-wide, so the check runs in a child process.
    let status = Command::new("sh")
        .args(["-c", "umask 000; exec \"$@\"", "sh"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "paper_ledger_files_are_owner_only_under_an_open_umask",
        ])
        .env(CHILD_DIR, &base)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(base.join("checked").exists(), "the child ran no test");
    fs::remove_dir_all(&base).unwrap();
}

fn check_ledger(base: &Path) {
    let dir = base.join("data/stockwise");
    let db = dir.join("paper.db");
    let files = [
        db.clone(),
        dir.join("paper.db-wal"),
        dir.join("paper.db-shm"),
    ];

    let first = PaperBackplane::open(&db).unwrap();
    assert_eq!(mode(&base.join("data")), 0o700);
    assert_eq!(mode(&dir), 0o700);
    for file in &files {
        assert_eq!(mode(file), 0o600, "{}", file.display());
    }

    // As left by a release that created everything world-readable.
    chmod(&dir, 0o755);
    for file in &files {
        chmod(file, 0o644);
    }
    let second = PaperBackplane::open(&db).unwrap();
    for file in &files {
        assert_eq!(mode(file), 0o600, "{}", file.display());
    }
    assert_eq!(mode(&dir), 0o755, "an existing directory was changed");
    assert_eq!(mode(base), 0o755, "an existing directory was changed");
    drop((first, second));

    // Proves to the parent that the test filter matched.
    fs::write(base.join("checked"), b"").unwrap();
}
