//! End-to-end tests for `search` filters, `search --count-by`, the `timeline` command,
//! human-friendly `--since/--until`, and the matching HTTP endpoints.
//!
//! The fixture has no `message_fts.db`, so every search here runs through the scan
//! fallback. The native FTS path is covered by unit tests in `wx-db` (which also check
//! that both paths agree on the filter semantics).

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde_json::Value;
use tempfile::TempDir;

const TEST_KEY_HEX: &str = "abababababababababababababababababababababababababababababababab";
const ACCOUNT_ID: &str = "wxid_me_ab12";
const SELF_WXID: &str = "wxid_me";

const ALICE: &str = "wxid_alice";
const BOB: &str = "wxid_bob";
const GROUP: &str = "team@chatroom";

const TABLE_ALICE: &str = "Msg_29a6db07e8bbdb53f5d54cc3c309f3f1";
const TABLE_BOB: &str = "Msg_8a7b11f2fd24e19a60664a5fe5d56342";
const TABLE_GROUP: &str = "Msg_adcd19623ae4b1f076f9731d6c37b266";

const MINUTE: i64 = 60;
const DAY: i64 = 86_400;

/// Serialize server startup so ephemeral-port selection and binding do not race.
static SERVER_START_LOCK: Mutex<()> = Mutex::new(());

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_wx-cli")
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs() as i64
}

// ---------------------------------------------------------------------------
// search: filters (scan fallback path)
// ---------------------------------------------------------------------------

#[test]
fn search_without_filters_keeps_existing_behaviour() {
    let fixture = Fixture::new();
    let result = fixture.local(&["search", "report"]);
    assert_eq!(result["paging"]["total"], 6, "{result}");
    assert_eq!(result["paging"]["limit"], 20);
    // Default order stays newest-first.
    assert_sorted(&result, false);
    let first = &result["items"][0];
    for field in [
        "server_id",
        "talker",
        "talker_display_name",
        "sender",
        "sender_display_name",
        "direction",
        "create_time",
        "sort_seq",
        "msg_type",
        "sub_type",
        "snippet",
        "hit_type",
    ] {
        assert!(first.get(field).is_some(), "missing {field}: {first}");
    }
}

#[test]
fn search_since_and_until_bound_the_time_range() {
    let fixture = Fixture::new();
    let cutoff = now() - DAY;

    let recent = fixture.local(&["search", "report", "--since", "1d"]);
    assert_eq!(recent["paging"]["total"], 4, "{recent}");
    assert!(times(&recent).iter().all(|t| *t >= cutoff - 5));

    let older = fixture.local(&["search", "report", "--until", "1d"]);
    assert_eq!(older["paging"]["total"], 2, "{older}");
    assert!(times(&older).iter().all(|t| *t <= cutoff + 5));

    // Unix seconds keep working.
    let unix = (now() - 2 * DAY).to_string();
    let by_unix = fixture.local(&["search", "report", "--since", &unix]);
    assert_eq!(by_unix["paging"]["total"], 4, "{by_unix}");

    // Local date-time form.
    let window = fixture.local(&[
        "search",
        "report",
        "--since",
        "2000-01-01",
        "--until",
        "2000-01-02T08:00",
    ]);
    assert_eq!(window["paging"]["total"], 0, "{window}");
}

#[test]
fn search_chat_type_splits_private_and_group() {
    let fixture = Fixture::new();

    let group = fixture.local(&["search", "report", "--chat-type", "group"]);
    assert_eq!(group["paging"]["total"], 3, "{group}");
    assert!(talkers(&group).iter().all(|t| t == GROUP));

    let private = fixture.local(&["search", "report", "--chat-type", "private"]);
    assert_eq!(private["paging"]["total"], 3, "{private}");
    assert!(talkers(&private).iter().all(|t| t == ALICE));

    let recent_group =
        fixture.local(&["search", "report", "--since", "1d", "--chat-type", "group"]);
    assert_eq!(recent_group["paging"]["total"], 2, "{recent_group}");
}

#[test]
fn search_in_restricts_conversations_by_name_or_id() {
    let fixture = Fixture::new();

    // Display name resolves the same way `query <CONTACT>` does.
    let by_name = fixture.local(&["search", "report", "--in", "Alice"]);
    assert_eq!(by_name["paging"]["total"], 3, "{by_name}");
    assert!(talkers(&by_name).iter().all(|t| t == ALICE));

    let by_id = fixture.local(&["search", "report", "--in", GROUP]);
    assert_eq!(by_id["paging"]["total"], 3, "{by_id}");
    assert!(talkers(&by_id).iter().all(|t| t == GROUP));

    let both = fixture.local(&["search", "report", "--in", GROUP, "--in", "Alice"]);
    assert_eq!(both["paging"]["total"], 6, "{both}");

    // A conversation filter that excludes the only private match.
    let none = fixture.local(&["search", "report", "--in", BOB]);
    assert_eq!(none["paging"]["total"], 0, "{none}");

    let stderr = fixture.local_failure(&["search", "report", "--in", "Nobody Here"]);
    assert!(stderr.contains("not found"), "{stderr}");
}

#[test]
fn search_from_and_from_me_restrict_senders() {
    let fixture = Fixture::new();

    let from_bob = fixture.local(&["search", "report", "--from", "Bob"]);
    assert_eq!(from_bob["paging"]["total"], 1, "{from_bob}");
    assert_eq!(from_bob["items"][0]["sender"], BOB);
    assert_eq!(from_bob["items"][0]["talker"], GROUP);

    let from_me = fixture.local(&["search", "report", "--from-me"]);
    assert_eq!(from_me["paging"]["total"], 2, "{from_me}");
    for item in items(&from_me) {
        assert_eq!(item["sender"], SELF_WXID);
        assert_eq!(item["direction"], "outgoing");
    }

    let mine_in_group = fixture.local(&["search", "report", "--from-me", "--chat-type", "group"]);
    assert_eq!(mine_in_group["paging"]["total"], 1, "{mine_in_group}");

    let conflict = fixture.local_failure(&["search", "report", "--from", "Bob", "--from-me"]);
    assert!(conflict.contains("cannot be used with"), "{conflict}");
}

#[test]
fn search_order_asc_returns_oldest_first() {
    let fixture = Fixture::new();
    let asc = fixture.local(&["search", "report", "--order", "asc"]);
    assert_eq!(asc["paging"]["total"], 6, "{asc}");
    assert_sorted(&asc, true);

    let page = fixture.local(&[
        "search", "report", "--order", "asc", "--limit", "2", "--offset", "1",
    ]);
    assert_eq!(page["paging"]["returned"], 2);
    assert_eq!(page["paging"]["has_more"], true);
    assert_eq!(times(&page), times(&asc)[1..3].to_vec());
}

#[test]
fn search_count_by_talker_summarizes_conversations() {
    let fixture = Fixture::new();

    let all = fixture.local(&["search", "report", "--count-by", "talker"]);
    assert_eq!(all["paging"]["total"], 2, "{all}");
    assert_eq!(all["total_hits"], 6);
    // Equal hit counts: the conversation with the most recent hit comes first.
    assert_eq!(all["items"][0]["talker"], GROUP);
    assert_eq!(all["items"][0]["chat_type"], "group");
    assert_eq!(all["items"][0]["hits"], 3);
    assert_eq!(all["items"][1]["talker"], ALICE);
    assert_eq!(all["items"][1]["chat_type"], "private");
    assert_eq!(all["items"][1]["hits"], 3);
    let last_group = all["items"][0]["last_create_time"].as_i64().unwrap();
    assert!((now() - last_group - 2 * MINUTE).abs() < 30, "{all}");
    assert!(all["items"][0]["talker_display_name"].is_string());

    let from_alice = fixture.local(&[
        "search",
        "report",
        "--from",
        "Alice",
        "--count-by",
        "talker",
    ]);
    assert_eq!(from_alice["total_hits"], 3, "{from_alice}");
    assert_eq!(from_alice["items"][0]["talker"], ALICE);
    assert_eq!(from_alice["items"][0]["hits"], 2);
    assert_eq!(from_alice["items"][1]["talker"], GROUP);
    assert_eq!(from_alice["items"][1]["hits"], 1);

    let paged = fixture.local(&[
        "search",
        "report",
        "--count-by",
        "talker",
        "--limit",
        "1",
        "--offset",
        "1",
    ]);
    assert_eq!(paged["paging"]["returned"], 1);
    assert_eq!(paged["paging"]["total"], 2);
    assert_eq!(paged["items"][0]["talker"], ALICE);

    let text = fixture.local_text(&["search", "report", "--count-by", "talker"]);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].trim_start().starts_with("3  "), "{text}");
    assert!(lines[0].contains("群「"), "{text}");
    assert!(lines[1].ends_with("Alice"), "{text}");
}

// ---------------------------------------------------------------------------
// --since / --until on every command
// ---------------------------------------------------------------------------

#[test]
fn time_arguments_work_on_query_and_export() {
    let fixture = Fixture::new();

    let recent = fixture.local(&["query", ALICE, "--since", "1d"]);
    assert_eq!(recent["paging"]["total"], 2, "{recent}");
    let old = fixture.local(&["query", ALICE, "--until", "2d"]);
    assert_eq!(old["paging"]["total"], 1, "{old}");
    let unix = (now() - DAY).to_string();
    let by_unix = fixture.local(&["query", ALICE, "--since", &unix]);
    assert_eq!(by_unix["paging"]["total"], 2, "{by_unix}");
    let by_date = fixture.local(&["query", ALICE, "--since", "2000-01-01"]);
    assert_eq!(by_date["paging"]["total"], 3, "{by_date}");

    let out_dir = fixture.root.path().join("export-out");
    let output = fixture
        .command()
        .args([
            "export",
            ALICE,
            "--output",
            out_dir.to_str().unwrap(),
            "--since",
            "1d",
            "--until",
            "now",
            "--no-media",
            "--format",
            "json",
            "--data-dir",
            &fixture.account_dir(),
            "--key",
            TEST_KEY_HEX,
        ])
        .output()
        .expect("run export");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let exported = read_single_json(&out_dir);
    assert!(exported.contains("report from alice"), "{exported}");
    assert!(exported.contains("my report reply"), "{exported}");
    assert!(!exported.contains("old report"), "{exported}");
}

#[test]
fn invalid_time_arguments_fail_with_a_clear_message() {
    let fixture = Fixture::new();
    let out_dir = fixture.root.path().join("unused");
    let commands: [Vec<&str>; 4] = [
        vec!["query", ALICE, "--since", "soon"],
        vec!["search", "report", "--until", "12/01/2026"],
        vec!["timeline", "--since", "30x"],
        vec![
            "export",
            ALICE,
            "--output",
            out_dir.to_str().unwrap(),
            "--since",
            "2026-13-40",
        ],
    ];
    for args in commands {
        let output = fixture.command().args(&args).output().expect("run wx-cli");
        assert!(!output.status.success(), "{args:?} should fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("invalid time"), "{args:?}: {stderr}");
        assert!(stderr.contains("30d"), "{args:?}: {stderr}");
    }

    let inverted = fixture.local_failure(&["search", "report", "--since", "1h", "--until", "2h"]);
    assert!(inverted.contains("--since must be earlier"), "{inverted}");
    let inverted = fixture.local_failure(&["timeline", "--since", "1h", "--until", "2h"]);
    assert!(inverted.contains("--since must be earlier"), "{inverted}");
}

// ---------------------------------------------------------------------------
// timeline command (local path)
// ---------------------------------------------------------------------------

#[test]
fn timeline_defaults_to_the_last_24_hours_newest_first() {
    let fixture = Fixture::new();
    let result = fixture.local(&["timeline"]);
    assert_eq!(result["paging"]["total"], 5, "{result}");
    assert_eq!(result["paging"]["limit"], 50);
    assert_sorted(&result, false);
    assert!(times(&result).iter().all(|t| *t >= now() - DAY - 5));
    let first = &result["items"][0];
    assert_eq!(first["talker"], GROUP);
    for field in [
        "sort_seq",
        "server_id",
        "msg_type",
        "sender",
        "talker",
        "talker_display_name",
        "sender_display_name",
        "create_time",
        "direction",
        "snippet",
    ] {
        assert!(first.get(field).is_some(), "missing {field}: {first}");
    }

    let text = fixture.local_text(&["timeline"]);
    assert_eq!(text.lines().count(), 5, "{text}");
    assert!(text.contains("[群「"), "{text}");
    assert!(text.contains("[Alice] << report from alice"), "{text}");
    assert!(text.contains("[Alice] >> my report reply"), "{text}");
}

#[test]
fn timeline_filters_by_time_chat_type_type_and_order() {
    let fixture = Fixture::new();

    let private = fixture.local(&["timeline", "--since", "2h", "--chat-type", "private"]);
    assert_eq!(private["paging"]["total"], 3, "{private}");
    assert!(talkers(&private).iter().all(|t| t == ALICE || t == BOB));

    let group = fixture.local(&["timeline", "--chat-type", "group"]);
    assert_eq!(group["paging"]["total"], 2, "{group}");

    let month = fixture.local(&["timeline", "--since", "30d", "--order", "asc"]);
    assert_eq!(month["paging"]["total"], 7, "{month}");
    assert_sorted(&month, true);

    let older = fixture.local(&["timeline", "--since", "30d", "--until", "1d"]);
    assert_eq!(older["paging"]["total"], 2, "{older}");

    let page = fixture.local(&["timeline", "--limit", "2", "--offset", "1"]);
    assert_eq!(page["paging"]["returned"], 2);
    assert_eq!(page["paging"]["has_more"], true);

    let images = fixture.local(&["timeline", "--type", "image"]);
    assert_eq!(images["paging"]["total"], 0, "{images}");
    let text = fixture.local(&["timeline", "--type", "text"]);
    assert_eq!(text["paging"]["total"], 5, "{text}");
}

#[test]
fn timeline_respects_hidden_contacts_unless_show_hidden() {
    let fixture = Fixture::new();
    fixture.hide_contacts(&[BOB]);

    let hidden = fixture.local(&["timeline"]);
    assert_eq!(hidden["paging"]["total"], 3, "{hidden}");
    assert!(talkers(&hidden).iter().all(|t| t != BOB));

    let shown = fixture.local(&["timeline", "--show-hidden"]);
    assert_eq!(shown["paging"]["total"], 5, "{shown}");
}

// ---------------------------------------------------------------------------
// HTTP endpoints + CLI through a running server
// ---------------------------------------------------------------------------

#[test]
fn http_search_applies_filters_and_rejects_unknown_parameters() {
    let server = TestServer::spawn();

    let all = server.get_ok("/api/v1/search?q=report");
    assert_eq!(all["paging"]["total"], 6, "{all}");

    let recent = server.get_ok("/api/v1/search?q=report&since=1d");
    assert_eq!(recent["paging"]["total"], 4, "{recent}");
    let unix_since = now() - DAY;
    let by_unix = server.get_ok(&format!("/api/v1/search?q=report&since={unix_since}"));
    assert_eq!(by_unix["paging"]["total"], 4, "{by_unix}");

    let filtered =
        server.get_ok("/api/v1/search?q=report&in=team%40chatroom&in=Alice&from=Alice&order=asc");
    assert_eq!(filtered["paging"]["total"], 3, "{filtered}");
    assert_sorted(&filtered, true);

    let from_me = server.get_ok("/api/v1/search?q=report&from_me=1&chat_type=private");
    assert_eq!(from_me["paging"]["total"], 1, "{from_me}");
    assert_eq!(from_me["items"][0]["direction"], "outgoing");

    let counts = server.get_ok("/api/v1/search?q=report&count_by=talker&since=1d");
    assert_eq!(counts["paging"]["total"], 2, "{counts}");
    assert_eq!(counts["total_hits"], 4);
    assert_eq!(counts["items"][0]["hits"], 2);

    for (path, expected) in [
        (
            "/api/v1/search?q=report&sinse=1d",
            "unknown parameter: sinse",
        ),
        ("/api/v1/search?q=report&since=soon", "invalid time"),
        ("/api/v1/search?q=report&chat_type=all", "invalid chat_type"),
        ("/api/v1/search?q=report&order=newest", "invalid order"),
        (
            "/api/v1/search?q=report&count_by=sender",
            "invalid count_by",
        ),
        ("/api/v1/search?q=report&in=Nobody%20Here", "not found"),
        ("/api/v1/search?limit=5", "missing required parameter: q"),
    ] {
        let (status, body) = server.get(path);
        assert_eq!(status, 400, "{path}: {body}");
        let error = body["error"].as_str().unwrap_or_default();
        assert!(error.contains(expected), "{path}: {body}");
    }
}

#[test]
fn http_timeline_bounds_are_optional() {
    let server = TestServer::spawn();

    // Neither bound: the last 24 hours.
    let default = server.get_ok("/api/v1/timeline");
    assert_eq!(default["paging"]["total"], 5, "{default}");
    assert_eq!(default["paging"]["limit"], 20);

    // Only `since` (previously: "missing required parameter: until").
    let since_only = server.get_ok(&format!("/api/v1/timeline?since={}", now() - 30 * DAY));
    assert_eq!(since_only["paging"]["total"], 7, "{since_only}");
    let relative = server.get_ok("/api/v1/timeline?since=2h&chat_type=private");
    assert_eq!(relative["paging"]["total"], 3, "{relative}");

    // Only `until`: the 24 hours before it (covers the 3-day-old group message).
    let until_only = server.get_ok(&format!(
        "/api/v1/timeline?until={}",
        now() - 2 * DAY - DAY / 2
    ));
    assert_eq!(until_only["paging"]["total"], 1, "{until_only}");

    // Both bounds keep working exactly as before.
    let both = server.get_ok(&format!(
        "/api/v1/timeline?since={}&until={}&order=asc",
        now() - 30 * DAY,
        now() - DAY
    ));
    assert_eq!(both["paging"]["total"], 2, "{both}");
    assert_sorted(&both, true);

    for (path, expected) in [
        ("/api/v1/timeline?since=200&until=100", "since must be less"),
        ("/api/v1/timeline?chat_type=everyone", "invalid chat_type"),
        ("/api/v1/timeline?since=soon", "invalid time"),
    ] {
        let (status, body) = server.get(path);
        assert_eq!(status, 400, "{path}: {body}");
        let error = body["error"].as_str().unwrap_or_default();
        assert!(error.contains(expected), "{path}: {body}");
    }
}

#[test]
fn http_messages_accept_human_time_forms() {
    let server = TestServer::spawn();
    let recent = server.get_ok("/api/v1/messages?contact=wxid_alice&since=1d");
    assert_eq!(recent["paging"]["total"], 2, "{recent}");
    let unix = server.get_ok(&format!(
        "/api/v1/messages?contact=wxid_alice&since={}",
        now() - DAY
    ));
    assert_eq!(unix["paging"]["total"], 2, "{unix}");
    let (status, body) = server.get("/api/v1/messages?contact=wxid_alice&since=soon");
    assert_eq!(status, 400, "{body}");
    assert!(body["error"].as_str().unwrap().contains("invalid time"));
}

#[test]
fn health_advertises_filter_capabilities() {
    let server = TestServer::spawn();
    let health = server.get_ok("/api/v1/health");
    let capabilities: Vec<&str> = health["capabilities"]
        .as_array()
        .expect("capabilities array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(capabilities.contains(&"search_filters"), "{health}");
    assert!(capabilities.contains(&"timeline_filters"), "{health}");
}

#[test]
fn cli_uses_running_server_for_filtered_search_and_timeline() {
    let server = TestServer::spawn();

    let search = server.cli(&["search", "report", "--since", "1d", "--chat-type", "group"]);
    assert_eq!(search["paging"]["total"], 2, "{search}");
    assert!(talkers(&search).iter().all(|t| t == GROUP));

    let counts = server.cli(&["search", "report", "--count-by", "talker", "--in", "Alice"]);
    assert_eq!(counts["total_hits"], 3, "{counts}");
    assert_eq!(counts["items"][0]["talker"], ALICE);

    let timeline = server.cli(&["timeline"]);
    assert_eq!(timeline["paging"]["total"], 5, "{timeline}");
    assert_eq!(timeline["paging"]["limit"], 50);

    let private = server.cli(&["timeline", "--since", "2h", "--chat-type", "private"]);
    assert_eq!(private["paging"]["total"], 3, "{private}");
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn items(envelope: &Value) -> &Vec<Value> {
    envelope["items"].as_array().expect("items array")
}

fn times(envelope: &Value) -> Vec<i64> {
    items(envelope)
        .iter()
        .map(|item| item["create_time"].as_i64().expect("create_time"))
        .collect()
}

fn talkers(envelope: &Value) -> Vec<String> {
    items(envelope)
        .iter()
        .map(|item| item["talker"].as_str().expect("talker").to_string())
        .collect()
}

fn assert_sorted(envelope: &Value, ascending: bool) {
    let actual = times(envelope);
    let mut expected = actual.clone();
    expected.sort_unstable();
    if !ascending {
        expected.reverse();
    }
    assert_eq!(actual, expected, "{envelope}");
}

fn read_single_json(dir: &Path) -> String {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current).expect("read export dir").flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "json") {
                return fs::read_to_string(path).expect("read export json");
            }
        }
    }
    panic!("no JSON export under {}", dir.display());
}

struct Fixture {
    root: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = TempDir::new().expect("tempdir");
        let db_root = root.path().join(ACCOUNT_ID).join("db_storage");
        for dir in ["contact", "session", "message"] {
            fs::create_dir_all(db_root.join(dir)).expect("create db dir");
        }
        let raw_key = test_raw_key();
        create_contact_db(&db_root.join("contact").join("contact.db"), &raw_key);
        create_session_db(&db_root.join("session").join("session.db"), &raw_key);
        create_message_db(&db_root.join("message").join("message_0.db"), &raw_key);
        Self { root }
    }

    fn account_dir(&self) -> String {
        self.root
            .path()
            .join(ACCOUNT_ID)
            .to_str()
            .expect("utf8 path")
            .to_string()
    }

    fn hide_contacts(&self, contacts: &[&str]) {
        let config_dir = self.root.path().join(".config").join("wechat-utils");
        fs::create_dir_all(&config_dir).expect("create config dir");
        let list = contacts
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");
        fs::write(
            config_dir.join("settings.toml"),
            format!("[accounts.\"{ACCOUNT_ID}\"]\nignore_contacts = [{list}]\n"),
        )
        .expect("write settings");
    }

    /// A command isolated from the developer's real account and any real server.
    fn command(&self) -> Command {
        let mut command = Command::new(bin());
        command
            .env("HOME", self.root.path())
            .env("WECHAT_CLI_SERVER_URL", "http://127.0.0.1:9")
            .env_remove("WECHAT_CLI_SERVER_TOKEN");
        command
    }

    fn local_output(&self, args: &[&str], format: &str) -> std::process::Output {
        let account_dir = self.account_dir();
        self.command()
            .args(args)
            .args([
                "--no-server",
                "--data-dir",
                &account_dir,
                "--key",
                TEST_KEY_HEX,
                "--format",
                format,
            ])
            .output()
            .expect("run wx-cli")
    }

    /// Run a query command locally (no server) and parse its JSON output.
    fn local(&self, args: &[&str]) -> Value {
        let output = self.local_output(args, "json");
        assert!(
            output.status.success(),
            "command failed: {args:?}\nstderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("parse json output")
    }

    fn local_text(&self, args: &[&str]) -> String {
        let output = self.local_output(args, "text");
        assert!(
            output.status.success(),
            "command failed: {args:?}\nstderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("utf8 output")
    }

    fn local_failure(&self, args: &[&str]) -> String {
        let output = self.local_output(args, "json");
        assert!(
            !output.status.success(),
            "command unexpectedly succeeded: {args:?}\nstdout={}",
            String::from_utf8_lossy(&output.stdout)
        );
        String::from_utf8_lossy(&output.stderr).to_string()
    }
}

struct TestServer {
    fixture: Fixture,
    child: Child,
    base_url: String,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl TestServer {
    fn spawn() -> Self {
        let fixture = Fixture::new();
        let runtime_root = fixture.root.path().join("runtime");
        let _start_guard = SERVER_START_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let port = TcpListener::bind("127.0.0.1:0")
            .expect("bind ephemeral port")
            .local_addr()
            .expect("listener addr")
            .port();
        let mut child = fixture
            .command()
            .args([
                "server",
                "_worker",
                "--data-dir",
                &fixture.account_dir(),
                "--key",
                TEST_KEY_HEX,
                "--host",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--poll",
                "--poll-ms",
                "1000",
                "--runtime-root",
                runtime_root.to_str().expect("runtime root utf8"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn wx-cli server worker");

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().expect("poll child") {
                panic!("server worker exited early with {status}");
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            assert!(Instant::now() < deadline, "server did not start on {port}");
            thread::sleep(Duration::from_millis(50));
        }

        let server = Self {
            fixture,
            child,
            base_url: format!("http://127.0.0.1:{port}"),
        };
        // Wait until the worker reports ready so CLI health probes succeed.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (status, body) = server.get("/api/v1/health");
            if status == 200 && body["ready"] == true {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "server never became ready: {body}"
            );
            thread::sleep(Duration::from_millis(50));
        }
        server
    }

    fn get(&self, path: &str) -> (u16, Value) {
        match ureq::get(&format!("{}{path}", self.base_url)).call() {
            Ok(response) => {
                let status = response.status();
                (status, response.into_json().expect("json body"))
            }
            Err(ureq::Error::Status(status, response)) => {
                let text = response.into_string().unwrap_or_default();
                let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
                (status, body)
            }
            Err(err) => panic!("request {path} failed: {err}"),
        }
    }

    fn get_ok(&self, path: &str) -> Value {
        let (status, body) = self.get(path);
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    /// Run a query command that must be answered by this server.
    fn cli(&self, args: &[&str]) -> Value {
        let output = self
            .fixture
            .command()
            .args(args)
            .args([
                "--server-only",
                "--server-url",
                &self.base_url,
                "--format",
                "json",
            ])
            .output()
            .expect("run wx-cli");
        assert!(
            output.status.success(),
            "command failed: {args:?}\nstderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("parse json output")
    }
}

fn test_raw_key() -> [u8; 32] {
    let bytes = hex::decode(TEST_KEY_HEX).expect("decode test key");
    let mut raw_key = [0_u8; 32];
    raw_key.copy_from_slice(&bytes);
    raw_key
}

fn create_encrypted_db(
    path: &Path,
    raw_key: &[u8; 32],
    schema_sql: &str,
    seed: impl FnOnce(&Connection),
) {
    let conn = Connection::open(path).expect("open sqlite");
    unsafe {
        let rc = rusqlite::ffi::sqlite3_key(
            conn.handle(),
            raw_key.as_ptr() as *const _,
            raw_key.len() as i32,
        );
        assert_eq!(rc, 0, "sqlite3_key rc={rc}");
    }
    conn.execute_batch(schema_sql).expect("apply schema");
    seed(&conn);
}

fn create_contact_db(path: &Path, raw_key: &[u8; 32]) {
    create_encrypted_db(
        path,
        raw_key,
        "CREATE TABLE contact (
            username TEXT PRIMARY KEY,
            alias TEXT DEFAULT '',
            remark TEXT DEFAULT '',
            nick_name TEXT DEFAULT '',
            description TEXT DEFAULT NULL,
            extra_buffer BLOB DEFAULT NULL
        );
        CREATE TABLE contact_label (
            label_id_ TEXT,
            label_name_ TEXT,
            sort_order_ INTEGER
        );",
        |conn| {
            for (username, nick_name) in [
                (ALICE, "Alice"),
                (BOB, "Bob"),
                (GROUP, "Team Room"),
                (SELF_WXID, "Me"),
            ] {
                conn.execute(
                    "INSERT INTO contact (username, nick_name) VALUES (?1, ?2)",
                    params![username, nick_name],
                )
                .expect("insert contact");
            }
        },
    );
}

fn create_session_db(path: &Path, raw_key: &[u8; 32]) {
    let now = now();
    create_encrypted_db(
        path,
        raw_key,
        "CREATE TABLE SessionTable (
            username TEXT,
            sort_timestamp INTEGER,
            summary TEXT,
            last_msg_type INTEGER DEFAULT NULL,
            last_msg_sender TEXT DEFAULT NULL,
            last_sender_display_name TEXT DEFAULT NULL
        );",
        |conn| {
            for (username, age, sender, name) in [
                (GROUP, 2 * MINUTE, ALICE, "Alice"),
                (BOB, 4 * MINUTE, BOB, "Bob"),
                (ALICE, 5 * MINUTE, SELF_WXID, "Me"),
            ] {
                conn.execute(
                    "INSERT INTO SessionTable VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![username, now - age, "summary", Some(1_i64), sender, name],
                )
                .expect("insert session");
            }
        },
    );
}

/// Messages relative to "now" (keyword: `report`):
///
/// | talker | sender | age   | text                  |
/// |--------|--------|-------|-----------------------|
/// | alice  | alice  | 10d   | old report            |
/// | alice  | alice  | 10min | report from alice     |
/// | alice  | me     | 5min  | my report reply       |
/// | bob    | bob    | 4min  | bob says hello        |
/// | group  | me     | 3d    | group report mine     |
/// | group  | bob    | 3min  | group report one      |
/// | group  | alice  | 2min  | group report two      |
fn create_message_db(path: &Path, raw_key: &[u8; 32]) {
    let now = now();
    let table_ddl = |table: &str| {
        format!(
            "CREATE TABLE [{table}] (
                sort_seq INTEGER,
                server_id INTEGER,
                local_type INTEGER,
                real_sender_id INTEGER,
                create_time INTEGER,
                message_content BLOB,
                packed_info_data BLOB,
                status INTEGER,
                WCDB_CT_message_content INTEGER
            );"
        )
    };
    let schema = format!(
        "CREATE TABLE Timestamp (timestamp INTEGER);
         CREATE TABLE Name2Id (rowid INTEGER PRIMARY KEY, user_name TEXT);
         {}{}{}",
        table_ddl(TABLE_ALICE),
        table_ddl(TABLE_BOB),
        table_ddl(TABLE_GROUP),
    );

    create_encrypted_db(path, raw_key, &schema, |conn| {
        conn.execute("INSERT INTO Timestamp VALUES (?1)", params![now - 30 * DAY])
            .expect("insert timestamp");
        for (rowid, username) in [(1_i64, ALICE), (2, BOB), (3, GROUP), (4, SELF_WXID)] {
            conn.execute(
                "INSERT INTO Name2Id VALUES (?1, ?2)",
                params![rowid, username],
            )
            .expect("insert name2id");
        }

        // (table, sender rowid, age in seconds, text)
        let messages: [(&str, i64, i64, &str); 7] = [
            (TABLE_ALICE, 1, 10 * DAY, "old report"),
            (TABLE_ALICE, 1, 10 * MINUTE, "report from alice"),
            (TABLE_ALICE, 4, 5 * MINUTE, "my report reply"),
            (TABLE_BOB, 2, 4 * MINUTE, "bob says hello"),
            (TABLE_GROUP, 4, 3 * DAY, "group report mine"),
            (TABLE_GROUP, 2, 3 * MINUTE, "group report one"),
            (TABLE_GROUP, 1, 2 * MINUTE, "group report two"),
        ];
        for (index, (table, sender_id, age, text)) in messages.into_iter().enumerate() {
            let create_time = now - age;
            conn.execute(
                &format!("INSERT INTO [{table}] VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"),
                params![
                    create_time * 1000,
                    3000 + index as i64,
                    1_i64,
                    sender_id,
                    create_time,
                    text.as_bytes(),
                    None::<Vec<u8>>,
                    0_i32,
                    None::<i32>,
                ],
            )
            .expect("insert message");
        }
    });
}
