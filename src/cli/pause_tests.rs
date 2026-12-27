use super::*;

struct Folder(PathBuf);

impl Folder {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("sw-pause-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn pauses(&self) -> Pauses {
        Pauses::beside(&self.0.join("paper.db"))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_pause_lasts_until_it_is_ended_and_is_remembered() {
    let folder = Folder::new("lasts");
    let pauses = folder.pauses();
    let why = |name: &str| folder.pauses().look(name).0;
    assert_eq!(why("a"), None);
    assert!(!pauses.resume("a", 5).unwrap());
    assert_eq!(pauses.pause("a", 10).unwrap(), (10, false));
    assert_eq!(pauses.pause(" a ", 11).unwrap(), (10, true));
    assert_eq!(why("a").as_deref(), Some(PAUSED));
    assert_eq!(why("a-2"), None);
    assert!(pauses.resume("a", 20).unwrap());
    assert_eq!(why("a"), None);
    assert_eq!(pauses.look("a").1.unwrap().from_ns, 10);
    pauses.pause("a", 30).unwrap();
    // The clock was set back.
    pauses.resume("a", 25).unwrap();
    let pause = |from_ns, to_ns| Pause {
        from_ns,
        to_ns: Some(to_ns),
        ended: Vec::new(),
    };
    assert_eq!(pauses.of("a").unwrap(), [pause(10, 20), pause(30, 30)]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&pauses.0).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{mode:o}");
    }
}

#[test]
fn a_file_that_cannot_be_read_is_no_permission_to_buy_and_is_not_overwritten() {
    let folder = Folder::new("damaged");
    let pauses = folder.pauses();
    for text in ["", "{", r#"{"format": 2, "strategies": {}}"#] {
        std::fs::write(&pauses.0, text).unwrap();
        let why = pauses.look("a").0.unwrap();
        assert!(why.contains("paused"), "{why}");
        assert!(pauses.pause("a", 1).is_err());
        assert!(pauses.resume("a", 1).is_err());
        assert_eq!(std::fs::read_to_string(&pauses.0).unwrap(), text);
    }
}

#[test]
fn a_pause_meets_a_time_only_while_it_lasts() {
    let over = Pause {
        from_ns: 10,
        to_ns: Some(20),
        ended: Vec::new(),
    };
    let on = Pause {
        from_ns: 10,
        to_ns: None,
        ended: Vec::new(),
    };
    for (from, to, meets) in [
        (1, 9, false),
        (1, 10, true),
        (12, 13, true),
        (19, 40, true),
        (20, 40, false),
    ] {
        assert_eq!(over.meets(from, to), meets, "{from} to {to}");
        assert_eq!(on.meets(from, to), to >= 10, "{from} to {to}");
    }
}

#[test]
fn a_name_that_is_the_start_of_another_does_not_match_its_orders() {
    for (name, id, own) in [
        ("sma", "run-5-sma-3", true),
        ("sma", "run-5-sma-stop-3", true),
        ("sma", "run-5-sma-2-3", false),
        ("sma-2", "run-5-sma-2-3", true),
        ("sma", "cli-5", false),
    ] {
        assert_eq!(is_order_of(name, id), own, "{name} {id}");
    }
}

#[test]
fn a_purchase_belongs_to_the_strategy_with_the_whole_name() {
    for (name, id, own) in [
        ("sma", "run-5-sma-3", true),
        ("sma", "run-5-sma-stop-3", false),
        ("sma-stop", "run-5-sma-stop-3", true),
        ("sma", "run-5-sma-2-3", false),
        ("sma", "run-5-sma-x", false),
        ("sma", "cli-5", false),
    ] {
        assert_eq!(is_purchase_of(name, id), own, "{name} {id}");
    }
}
