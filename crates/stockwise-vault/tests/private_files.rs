//! Vault files are readable only by their owner, whatever the umask.
#![cfg(unix)]

use rust_decimal_macros::dec;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use stockwise_types::{Bar, InstrumentId, Price};
use stockwise_vault::{SegmentKind, Vault};

const CHILD_DIR: &str = "STOCKWISE_TEST_PRIVATE_DIR";

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            walk(&path, out);
        }
        out.push(path);
    }
}

#[test]
fn vault_files_are_owner_only_under_an_open_umask() {
    if let Some(base) = std::env::var_os(CHILD_DIR) {
        check_vault(Path::new(&base));
        return;
    }
    let base = std::env::temp_dir().join(format!("stockwise-vault-modes-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    // The umask is process-wide, so the check runs in a child process.
    let status = Command::new("sh")
        .args(["-c", "umask 000; exec \"$@\"", "sh"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "vault_files_are_owner_only_under_an_open_umask"])
        .env(CHILD_DIR, &base)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(base.join("checked").exists(), "the child ran no test");
    fs::remove_dir_all(&base).unwrap();
}

fn check_vault(base: &Path) {
    // A root the user made and shares: its own mode must survive.
    let root = base.join("shared");
    fs::create_dir(&root).unwrap();
    chmod(&root, 0o755);

    let id: InstrumentId = "AAPL".parse().unwrap();
    let price = Price::try_new(dec!(10)).unwrap();
    let bar = Bar {
        instrument: id.clone(),
        open_ts_ns: 1,
        close_ts_ns: 2,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: dec!(1),
    };
    let bars = |vault: &Vault| {
        vault
            .read_bars(&id, SegmentKind::Bars1d, 0, 10)
            .unwrap()
            .len()
    };

    let vault = Vault::open(&root).unwrap();
    vault
        .write_bars(&id, SegmentKind::Bars1d, std::slice::from_ref(&bar))
        .unwrap();
    let mut created = Vec::new();
    walk(&root, &mut created);
    for path in &created {
        let want = if path.is_dir() { 0o700 } else { 0o600 };
        assert_eq!(mode(path), want, "{}", path.display());
    }
    let files: Vec<&PathBuf> = created.iter().filter(|p| p.is_file()).collect();
    for name in [".swv", "catalog.db", "catalog.db-wal", "catalog.db-shm"] {
        assert!(
            files.iter().any(|p| p.to_string_lossy().ends_with(name)),
            "{name} was not checked"
        );
    }

    // As left by a release that created everything world-readable.
    for file in &files {
        chmod(file, 0o644);
    }
    let reopened = Vault::open(&root).unwrap();
    assert_eq!(bars(&reopened), 1);
    for file in &files {
        assert_eq!(mode(file), 0o600, "{}", file.display());
    }

    let segment = files
        .iter()
        .find(|p| p.extension().is_some_and(|e| e == "swv"))
        .unwrap();
    chmod(segment, 0o644);
    assert!(reopened.verify_all(None).unwrap().iter().all(|r| r.ok));
    assert_eq!(mode(segment), 0o600);
    assert_eq!(mode(&root), 0o755, "the user's own directory was changed");

    // Proves to the parent that the test filter matched.
    fs::write(base.join("checked"), b"").unwrap();
}
