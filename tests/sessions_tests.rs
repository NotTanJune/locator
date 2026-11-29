use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use locator::embed::fake::HashEmbedder;
use locator::embed::pipeline::MODEL_ID;
use locator::query::SortField;
use locator::sessions::cli::{run_sessions_scan_at, sessions_status_report_at};
use locator::sessions::parse::{discover_sessions, parse_session_file, SessionRoots};
use locator::sessions::preview::render_session_preview_lines;
use locator::sessions::search::{
    query_sessions_at, SessionMatchKind, SessionSearchOptions, SessionSearcher,
};
use locator::sessions::store::{sync_sessions, SessionStore};
use locator::sessions::AgentKind;
use locator::tui::theme::{Theme, ThemeName};
use tempfile::tempdir;

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write fixture");
}

fn fixture_home(root: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    // 1. Claude Code session (plus a subagent file that must be skipped).
    let claude_path =
        root.join(".claude/projects/-Users-dev-locator/11111111-aaaa-bbbb-cccc-000000000001.jsonl");
    write_file(
        &claude_path,
        concat!(
            r#"{"type":"user","sessionId":"11111111-aaaa-bbbb-cccc-000000000001","cwd":"/Users/dev/locator","timestamp":"2026-10-01T10:00:00Z","message":{"role":"user","content":"Fix the terminal flicker during scan dashboard redraw"}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"11111111-aaaa-bbbb-cccc-000000000001","cwd":"/Users/dev/locator","timestamp":"2026-10-01T10:00:10Z","message":{"role":"assistant","content":[{"type":"text","text":"SECRET_ASSISTANT_ONLY_PHRASE_XYZ"}]}}"#,
            "\n",
            r#"{"type":"user","sessionId":"11111111-aaaa-bbbb-cccc-000000000001","cwd":"/Users/dev/locator","timestamp":"2026-10-01T10:00:15Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ignored tool output"}]}}"#,
            "\n",
            r#"{"type":"user","isSidechain":true,"sessionId":"11111111-aaaa-bbbb-cccc-000000000001","cwd":"/Users/dev/locator","timestamp":"2026-10-01T10:00:20Z","message":{"role":"user","content":"sidechain prompt should be skipped"}}"#,
            "\n",
            r#"{"type":"user","sessionId":"11111111-aaaa-bbbb-cccc-000000000001","cwd":"/Users/dev/locator","timestamp":"2026-10-01T10:05:00Z","message":{"role":"user","content":[{"type":"text","text":"<system-reminder>hidden noise</system-reminder>\nAlso benchmark sqlite WAL compaction speed"}]}}"#,
            "\n",
        ),
    );
    let claude_subagent = root.join(".claude/projects/-Users-dev-locator/agent-sub123.jsonl");
    write_file(
        &claude_subagent,
        r#"{"type":"user","sessionId":"sub","cwd":"/Users/dev/locator","message":{"role":"user","content":"subagent prompt must not be indexed"}}"#,
    );

    // 2. OpenAI Codex session (with boilerplate response_item AND verbatim event_msg user_message).
    let codex_path = root.join(
        ".codex/sessions/2026/10/02/rollout-2026-10-02T08-30-00-22222222-bbbb-cccc-dddd-000000000002.jsonl",
    );
    write_file(
        &codex_path,
        concat!(
            r#"{"timestamp":"2026-10-02T08:30:00Z","type":"session_meta","payload":{"id":"22222222-bbbb-cccc-dddd-000000000002","cwd":"/Users/dev/auth-service"}}"#,
            "\n",
            r##"{"timestamp":"2026-10-02T08:30:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions for repo..."}]}}"##,
            "\n",
            r#"{"timestamp":"2026-10-02T08:30:02Z","type":"event_msg","payload":{"type":"user_message","message":"Refactor JWT middleware to rotate refresh tokens safely"}}"#,
            "\n",
            r#"{"timestamp":"2026-10-02T08:30:10Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"CODEX_ASSISTANT_ONLY_TEXT"}]}}"#,
            "\n",
        ),
    );

    // 3. Gemini CLI session (.json with .project_root).
    let gemini_project_dir = root.join(".gemini/tmp/abcdef123456");
    write_file(
        &gemini_project_dir.join(".project_root"),
        "/Users/dev/web-ui\n",
    );
    let gemini_path = gemini_project_dir.join("chats/session-2026-10-03.json");
    write_file(
        &gemini_path,
        r#"{
  "sessionId": "gem-33333333",
  "startTime": "2026-10-03T09:00:00Z",
  "lastUpdated": "2026-10-03T09:15:00Z",
  "messages": [
    {"type": "user", "timestamp": "2026-10-03T09:00:00Z", "content": "Add dark mode contrast check for the settings modal"},
    {"type": "gemini", "timestamp": "2026-10-03T09:01:00Z", "content": "GEMINI_MODEL_ONLY_REPLY"}
  ]
}"#,
    );

    // 4. Antigravity CLI transcript.jsonl.
    let agy_path = root.join(
        ".gemini/antigravity-cli/brain/44444444-dddd-eeee-ffff-000000000004/.system_generated/logs/transcript.jsonl",
    );
    write_file(
        &agy_path,
        concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-10-04T12:00:00Z","content":"<USER_REQUEST>\nAdd session search mode to locator for coding agents\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nCommand Working Directory: /Users/dev/locator\n</ADDITIONAL_METADATA>"}"#,
            "\n",
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-10-04T12:00:05Z","content":"ANTIGRAVITY_MODEL_ONLY_RESPONSE"}"#,
            "\n",
        ),
    );

    (claude_path, codex_path, gemini_path, agy_path)
}

#[test]
fn discovers_and_parses_all_four_agent_harnesses_user_messages_only() {
    let dir = tempdir().expect("tempdir");
    let (claude_path, codex_path, gemini_path, agy_path) = fixture_home(dir.path());
    let roots = SessionRoots::from_home(dir.path());

    let discovered = discover_sessions(&roots, None);
    assert_eq!(discovered.len(), 4, "subagent file must be skipped");

    let claude = parse_session_file(AgentKind::Claude, &claude_path, None)
        .unwrap()
        .expect("claude session");
    assert_eq!(claude.session_id, "11111111-aaaa-bbbb-cccc-000000000001");
    assert_eq!(claude.project_name, "locator");
    assert_eq!(claude.messages.len(), 2);
    assert_eq!(
        claude.messages[0].text,
        "Fix the terminal flicker during scan dashboard redraw"
    );
    assert_eq!(
        claude.messages[1].text,
        "Also benchmark sqlite WAL compaction speed"
    );
    assert!(!claude
        .messages
        .iter()
        .any(|m| m.text.contains("hidden noise")));

    let codex = parse_session_file(AgentKind::Codex, &codex_path, None)
        .unwrap()
        .expect("codex session");
    assert_eq!(codex.session_id, "22222222-bbbb-cccc-dddd-000000000002");
    assert_eq!(codex.project_name, "auth-service");
    assert_eq!(codex.messages.len(), 1);
    assert_eq!(
        codex.messages[0].text,
        "Refactor JWT middleware to rotate refresh tokens safely"
    );

    let gemini = parse_session_file(
        AgentKind::Gemini,
        &gemini_path,
        roots.gemini_projects_json.as_deref(),
    )
    .unwrap()
    .expect("gemini session");
    assert_eq!(gemini.session_id, "gem-33333333");
    assert_eq!(gemini.project_name, "web-ui");
    assert_eq!(gemini.cwd.as_deref(), Some("/Users/dev/web-ui"));
    assert_eq!(gemini.messages.len(), 1);
    assert!(gemini.messages[0].text.contains("dark mode contrast"));

    let agy = parse_session_file(AgentKind::Antigravity, &agy_path, None)
        .unwrap()
        .expect("antigravity session");
    assert_eq!(agy.session_id, "44444444-dddd-eeee-ffff-000000000004");
    assert_eq!(agy.project_name, "locator");
    assert_eq!(agy.messages.len(), 1);
    assert_eq!(
        agy.messages[0].text,
        "Add session search mode to locator for coding agents"
    );
}

#[test]
fn codex_fallback_filters_boilerplate_when_no_event_msg_present() {
    let dir = tempdir().expect("tempdir");
    let path = dir
        .path()
        .join("rollout-2026-10-05T10-00-00-deadbeef.jsonl");
    write_file(
        &path,
        concat!(
            r#"{"timestamp":"2026-10-05T10:00:00Z","type":"session_meta","payload":{"cwd":"/tmp/demo"}}"#,
            "\n",
            r#"{"timestamp":"2026-10-05T10:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>os=mac</environment_context>"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-10-05T10:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Build a csv parser in Rust"}]}}"#,
            "\n",
        ),
    );
    let parsed = parse_session_file(AgentKind::Codex, &path, None)
        .unwrap()
        .expect("codex fallback");
    assert_eq!(parsed.session_id, "deadbeef");
    assert_eq!(parsed.messages.len(), 1);
    assert_eq!(parsed.messages[0].text, "Build a csv parser in Rust");
}

#[test]
fn incremental_sync_preserves_unchanged_vectors_and_prunes_deleted_files() {
    let dir = tempdir().expect("tempdir");
    let (claude_path, codex_path, _, _) = fixture_home(dir.path());
    let roots = SessionRoots::from_home(dir.path());
    let db_path = dir.path().join("sessions.sqlite");

    let mut store = SessionStore::open(&db_path).expect("open store");
    let first = sync_sessions(&mut store, &roots, None).expect("first sync");
    assert_eq!(first.updated, 4);
    assert_eq!(first.total_sessions, 4);
    assert_eq!(first.total_messages, 5);

    // Embed all 5 user messages with deterministic HashEmbedder.
    let mut embedder = HashEmbedder;
    let emb1 = store
        .embed_pending_messages(&mut embedder, MODEL_ID, 256, None, |_, _| {})
        .expect("embed 1");
    assert_eq!(emb1.embedded, 5);
    assert_eq!(store.embedded_message_count().unwrap(), 5);

    // Second sync without changes does zero work.
    let second = sync_sessions(&mut store, &roots, None).expect("second sync");
    assert_eq!(second.updated, 0);
    assert_eq!(second.unchanged, 4);

    // Append one new user message to the Claude session: the 2 old vectors must be preserved,
    // leaving only 1 message pending!
    let mut content = fs::read_to_string(&claude_path).unwrap();
    content.push_str(
        r#"{"type":"user","sessionId":"11111111-aaaa-bbbb-cccc-000000000001","cwd":"/Users/dev/locator","timestamp":"2026-10-01T10:10:00Z","message":{"role":"user","content":"Now write unit tests for session indexing"}}"#,
    );
    content.push('\n');
    fs::write(&claude_path, content).unwrap();

    let third = sync_sessions(&mut store, &roots, None).expect("third sync");
    assert_eq!(third.updated, 1);
    assert_eq!(third.total_messages, 6);
    assert_eq!(
        store.embedded_message_count().unwrap(),
        5,
        "existing message vectors must survive session growth"
    );

    let emb2 = store
        .embed_pending_messages(&mut embedder, MODEL_ID, 256, None, |_, _| {})
        .expect("embed 2");
    assert_eq!(emb2.embedded, 1);
    assert_eq!(emb2.already_embedded, 5);

    // Deleting the Codex file prunes it cleanly.
    fs::remove_file(&codex_path).unwrap();
    let fourth = sync_sessions(&mut store, &roots, None).expect("fourth sync");
    assert_eq!(fourth.pruned, 1);
    assert_eq!(fourth.total_sessions, 3);
}

#[test]
fn search_matches_only_user_messages_supports_filters_and_hybrid_semantic() {
    let dir = tempdir().expect("tempdir");
    fixture_home(dir.path());
    let roots = SessionRoots::from_home(dir.path());
    let db_path = dir.path().join("sessions.sqlite");

    // Assistant-only phrases must never match!
    let assistant_hits = query_sessions_at(
        &db_path,
        &roots,
        &SessionSearchOptions {
            query: "SECRET_ASSISTANT_ONLY_PHRASE_XYZ".to_string(),
            agent: None,
            modified_after: None,
            modified_before: None,
            sort: SortField::Relevance,
            reverse: false,
            limit: 20,
        },
    )
    .expect("search");
    assert!(
        assistant_hits.is_empty(),
        "assistant replies must not be indexed"
    );

    // Empty query returns all 4 sessions ordered newest first.
    let recent = query_sessions_at(
        &db_path,
        &roots,
        &SessionSearchOptions {
            query: String::new(),
            agent: None,
            modified_after: None,
            modified_before: None,
            sort: SortField::Relevance,
            reverse: false,
            limit: 20,
        },
    )
    .expect("recent");
    assert_eq!(recent.len(), 4);
    assert_eq!(recent[0].agent, AgentKind::Antigravity);
    assert_eq!(recent[0].match_kind, SessionMatchKind::Recent);
    assert_eq!(
        recent[0].resume_command,
        "agy --resume 44444444-dddd-eeee-ffff-000000000004"
    );

    // Multi-word text search across user messages.
    let jwt_hits = query_sessions_at(
        &db_path,
        &roots,
        &SessionSearchOptions {
            query: "jwt refresh tokens".to_string(),
            agent: None,
            modified_after: None,
            modified_before: None,
            sort: SortField::Relevance,
            reverse: false,
            limit: 20,
        },
    )
    .expect("jwt search");
    assert_eq!(jwt_hits.len(), 1);
    assert_eq!(jwt_hits[0].agent, AgentKind::Codex);
    assert_eq!(
        jwt_hits[0].resume_command,
        "codex resume 22222222-bbbb-cccc-dddd-000000000002"
    );
    assert_eq!(jwt_hits[0].match_kind, SessionMatchKind::Text);

    // Agent filter isolates only Claude sessions.
    let claude_only = query_sessions_at(
        &db_path,
        &roots,
        &SessionSearchOptions {
            query: String::new(),
            agent: Some(AgentKind::Claude),
            modified_after: None,
            modified_before: None,
            sort: SortField::Relevance,
            reverse: false,
            limit: 20,
        },
    )
    .expect("claude filter");
    assert_eq!(claude_only.len(), 1);
    assert_eq!(claude_only[0].agent, AgentKind::Claude);

    // Embed with fake embedder and confirm hybrid search engages.
    let mut store = SessionStore::open(&db_path).expect("open");
    let mut embedder = HashEmbedder;
    store
        .embed_pending_messages(&mut embedder, MODEL_ID, 256, None, |_, _| {})
        .expect("embed");
    drop(store);

    let mut searcher = SessionSearcher::open(&db_path).expect("open searcher");
    assert!(searcher.has_vectors());
    let hybrid_hits = searcher
        .search(
            &SessionSearchOptions {
                query: "terminal flicker dashboard".to_string(),
                agent: None,
                modified_after: None,
                modified_before: None,
                sort: SortField::Relevance,
                reverse: false,
                limit: 10,
            },
            Some(&mut embedder),
        )
        .expect("hybrid search");
    assert!(!hybrid_hits.is_empty());
    assert_eq!(hybrid_hits[0].agent, AgentKind::Claude);
    assert_eq!(hybrid_hits[0].match_kind, SessionMatchKind::Hybrid);

    // Preview lines include agent, resume command, and highlighted prompt.
    let store = SessionStore::open(&db_path).expect("open");
    let record = store.session_by_path(&hybrid_hits[0].source_path).unwrap();
    let messages = store
        .messages_for_session(&hybrid_hits[0].source_path)
        .unwrap();
    let lines = render_session_preview_lines(
        &hybrid_hits[0],
        record.as_ref(),
        &messages,
        &Theme::from_name(ThemeName::Default),
        100,
    );
    let rendered = lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("Claude Code"));
    assert!(rendered.contains("claude --resume 11111111-aaaa-bbbb-cccc-000000000001"));
    assert!(rendered.contains("\u{25b8} #1"));
}

#[test]
fn cli_sessions_scan_status_find_and_clear_end_to_end() {
    let dir = tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let home_dir = dir.path().join("home");
    fixture_home(&home_dir);

    // 1. `lctr sessions scan --em` with fake embedder.
    let scan = Command::cargo_bin("lctr")
        .unwrap()
        .env("LCTR_DATA_DIR", &data_dir)
        .env("LCTR_SESSIONS_HOME", &home_dir)
        .env("LCTR_EMBED_FAKE", "1")
        .args(["sessions", "scan", "--em"])
        .output()
        .expect("run sessions scan");
    assert!(
        scan.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&scan.stderr)
    );
    let stdout = String::from_utf8_lossy(&scan.stdout);
    assert!(stdout.contains("4 sessions"), "{stdout}");
    assert!(stdout.contains("5 newly embedded"), "{stdout}");

    // 2. `lctr sessions status`.
    let status = Command::cargo_bin("lctr")
        .unwrap()
        .env("LCTR_DATA_DIR", &data_dir)
        .env("LCTR_SESSIONS_HOME", &home_dir)
        .args(["sessions", "status"])
        .output()
        .expect("run sessions status");
    assert!(status.status.success());
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_out.contains("indexed: 4 sessions, 5 user messages"),
        "{status_out}"
    );
    assert!(status_out.contains("embedded: 5/5"), "{status_out}");

    // 3. `lctr find --mode sessions --output json` works without any file index!
    let find = Command::cargo_bin("lctr")
        .unwrap()
        .current_dir(dir.path())
        .env("LCTR_DATA_DIR", &data_dir)
        .env("LCTR_SESSIONS_HOME", &home_dir)
        .env("LCTR_EMBED_FAKE", "1")
        .args([
            "find",
            "sqlite WAL compaction",
            "--mode",
            "sessions",
            "--output",
            "json",
        ])
        .output()
        .expect("run find --mode sessions");
    assert!(
        find.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&find.stderr)
    );
    let hits: serde_json::Value = serde_json::from_slice(&find.stdout).expect("valid json hits");
    let arr = hits.as_array().expect("json array");
    assert!(!arr.is_empty());
    assert_eq!(arr[0]["agent"], "claude");
    assert_eq!(
        arr[0]["resume_command"],
        "claude --resume 11111111-aaaa-bbbb-cccc-000000000001"
    );

    // 4. `lctr sessions clear`.
    let clear = Command::cargo_bin("lctr")
        .unwrap()
        .env("LCTR_DATA_DIR", &data_dir)
        .args(["sessions", "clear"])
        .output()
        .expect("run sessions clear");
    assert!(clear.status.success());
    let report = sessions_status_report_at(&data_dir.join("sessions.sqlite")).unwrap();
    assert!(report.contains("not created yet"), "{report}");

    // Smoke-check library helper `run_sessions_scan_at` without embeddings too.
    let roots = SessionRoots::from_home(&home_dir);
    let (sync, emb) = run_sessions_scan_at(&data_dir.join("sessions.sqlite"), &roots, false, None)
        .expect("scan_at");
    assert_eq!(sync.total_sessions, 4);
    assert!(emb.is_none());
}
