mod common;
use common::*;
use mattermost_mcp::{config::Config, inbound::*, state};
use std::collections::HashMap;

#[test]
fn system_filter_ports_all_reference_cases() {
    for spec in ["", "  ", ",,"] {
        for kind in [
            "system_join_channel",
            "system_leave_channel",
            "system_add_to_channel",
            "system_header_change",
        ] {
            assert!(suppressed(kind, spec));
        }
    }
    for kind in ["", "custom_matterpoll"] {
        assert!(!suppressed(kind, ""));
    }
    for kind in ["system_join_channel", "system_channel_deleted"] {
        assert!(!suppressed(kind, " ALL "));
    }
    let spec = "system_join_channel, System_Leave_Channel";
    assert!(!suppressed("system_join_channel", spec));
    assert!(!suppressed("SYSTEM_LEAVE_CHANNEL", spec));
    assert!(suppressed("system_add_to_channel", spec));
}
#[test]
fn prefix_ports_notification_cases_byte_for_byte() {
    for p in ["", "   ", "\n\t"] {
        assert_eq!(prefix("  body\n ", p), "  body\n ");
        assert_eq!(prefix("", p), "");
    }
    assert_eq!(
        prefix("the memo", "Follow the spec."),
        "Follow the spec.\n\nthe memo"
    );
    assert_eq!(
        prefix("  the memo  ", "  Follow the spec.  "),
        "Follow the spec.\n\n  the memo  "
    );
}
#[test]
fn transcript_dates_names_order_newlines_blanks_and_empty() {
    assert_eq!(format_posts(&[], &HashMap::new()), "(no messages found)");
    let mut older = post("older", 1751554800000);
    older.message = "  first \r\n   second  ".into();
    let mut newer = post("newer", 1751558400000);
    newer.user_id = "abcdefghijkl".into();
    newer.message = " \t ".into();
    let names = HashMap::from([("user-placeholder".into(), "alice".into())]);
    assert_eq!(
        format_posts(&[newer, older], &names),
        "[2025-07-03 15:00] alice: first second\n[2025-07-03 16:00] user:abcdefgh: (no text / attachment)"
    );
}
#[test]
fn sender_gating_missing_corrupt_open_allowlist() {
    let dir = tempdir();
    let path = dir.path().join("access.json");
    assert!(allowed(&path, "someone"));
    std::fs::write(&path, "bad").unwrap();
    assert!(allowed(&path, "someone"));
    std::fs::write(&path, r#"{"policy":"open","allowFrom":[]}"#).unwrap();
    assert!(allowed(&path, "someone"));
    std::fs::write(&path, r#"{"policy":"allowlist","allowFrom":["someone"]}"#).unwrap();
    assert!(allowed(&path, "someone"));
    assert!(!allowed(&path, "other"));
}
#[test]
fn permission_regex_excludes_l_and_consumes_only_full_matches() {
    for s in ["yes abcde", " Y ABCDE \n", "No zyxwv", "n abcde"] {
        assert!(verdict(s).is_some());
    }
    assert_eq!(
        verdict(" YES ABCDE ").unwrap(),
        serde_json::json!({"request_id":"abcde","behavior":"allow"})
    );
    assert_eq!(verdict("n abcde").unwrap()["behavior"], "deny");
    for s in [
        "yes abcle",
        "yes abcKe",
        "yeſ abcde",
        "yes abcd",
        "yes abcdef",
        "say yes abcde",
        "yes abcde please",
    ] {
        assert!(verdict(s).is_none());
    }
}
#[test]
fn config_required_vars_dotenv_precedence_and_defaults() {
    let dir = tempdir();
    let mut vars = HashMap::from([(
        "MATTERMOST_STATE_DIR".into(),
        dir.path().to_string_lossy().into(),
    )]);
    assert!(Config::from_map(vars.clone()).is_err());
    std::fs::write(dir.path().join(".env"),"MATTERMOST_URL=https://mattermost.example.invalid/\nMATTERMOST_BOT_TOKEN=token-placeholder\nMATTERMOST_CHANNEL_ID=channel-placeholder\nMATTERMOST_INBOUND_PREFIX=file prefix\n").unwrap();
    vars.insert("MATTERMOST_INBOUND_PREFIX".into(), "env prefix".into());
    let c = Config::from_map(vars.clone()).unwrap();
    assert_eq!(c.url, "https://mattermost.example.invalid");
    assert_eq!(c.inbound_prefix, "env prefix");
    assert_eq!(c.ping_interval.as_millis(), 30000);
    vars.insert("MATTERMOST_PING_INTERVAL_MS".into(), "0".into());
    assert!(
        Config::from_map(vars.clone())
            .unwrap()
            .ping_interval
            .is_zero()
    );
    let mut bad_ping = vars.clone();
    bad_ping.insert("MATTERMOST_PING_INTERVAL_MS".into(), "soon".into());
    let error = Config::from_map(bad_ping).err().unwrap().to_string();
    assert!(error.contains("MATTERMOST_PING_INTERVAL_MS"), "{error}");
    vars.insert("MATTERMOST_CHANNEL_ID".into(), "../bad".into());
    assert!(Config::from_map(vars).is_err());
}
#[test]
fn delivered_id_cache_evicts_oldest_at_500() {
    let mut ids = state::Delivered::default();
    assert!(ids.insert("first"));
    assert!(!ids.insert("first"));
    for n in 0..500 {
        assert!(ids.insert(&format!("p{n}")));
    }
    assert!(!ids.insert("p499"));
    assert!(ids.insert("first"));
}
#[test]
fn disk_claim_is_atomic_across_processes_and_pruned() {
    // This test also acts as its own subprocess worker. No ignored test or helper binary.
    if let Ok(path) = std::env::var("MM_TEST_CLAIM_DIR") {
        let won = state::claim(std::path::Path::new(&path), "shared").unwrap();
        if won {
            std::fs::write(
                std::path::Path::new(&path).join(format!("winner-{}", std::process::id())),
                "",
            )
            .unwrap();
        }
        return;
    }
    let dir = tempdir();
    let mut children = (0..8)
        .map(|_| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "disk_claim_is_atomic_across_processes_and_pruned",
                    "--nocapture",
                ])
                .env("MM_TEST_CLAIM_DIR", dir.path())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect::<Vec<_>>();
    for child in &mut children {
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(
        std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("winner-"))
            .count(),
        1
    );
    for n in 0..510 {
        assert!(state::claim(dir.path(), &format!("p{n}")).unwrap());
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 500);
    assert!(!state::claim(dir.path(), "p509").unwrap());
    assert!(state::claim(dir.path(), "../escape").is_err());
}
#[test]
fn shared_state_never_regresses_under_concurrent_writers() {
    let dir = tempdir();
    let path = dir.path().join("last.json");
    let threads = (1..20)
        .rev()
        .map(|n| {
            let path = path.clone();
            std::thread::spawn(move || state::save(&path, &post(&format!("p{n}"), n)).unwrap())
        })
        .collect::<Vec<_>>();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(state::load(&path).unwrap().create_at, 19);
}
#[test]
fn malformed_events_wrong_channel_and_wrong_payload_are_ignored() {
    use mattermost_mcp::client::parse_event;
    for text in [
        "not-json",
        "{}",
        r#"{"event":"posted","broadcast":{"channel_id":"channel-placeholder"},"data":{"post":"broken"}}"#,
    ] {
        assert!(parse_event(text, "channel-placeholder").is_none());
    }
    let p = post("p", 1);
    assert!(parse_event(&frame(&p), "different").is_none());
    assert!(parse_event(&frame(&p), "channel-placeholder").is_some());
}
