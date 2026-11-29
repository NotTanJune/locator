//! Discovery and streaming user-message parsers for local coding agent sessions:
//! - Claude Code (`~/.claude/projects/<project>/<session-id>.jsonl`)
//! - OpenAI Codex (`~/.codex/sessions/**/rollout-*.jsonl`, `~/.codex/archived_sessions/*.jsonl`)
//! - Gemini CLI (`~/.gemini/tmp/<project>/chats/session-*.{json,jsonl}`)
//! - Antigravity (`~/.gemini/antigravity{-cli,}/brain/<id>/.system_generated/logs/transcript.jsonl`)

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{derive_project_name, AgentKind, ParsedSession, UserMessage};

/// Configurable roots for discovering local coding agent sessions.
#[derive(Debug, Clone)]
pub struct SessionRoots {
    pub claude_projects: Vec<PathBuf>,
    pub codex_sessions: Vec<PathBuf>,
    pub gemini_tmp: Vec<PathBuf>,
    pub gemini_projects_json: Option<PathBuf>,
    pub antigravity_brains: Vec<PathBuf>,
}

impl SessionRoots {
    /// Builds default roots under `home` (`~/.claude`, `~/.codex`, `~/.gemini`).
    pub fn from_home(home: &Path) -> Self {
        let gemini = home.join(".gemini");
        Self {
            claude_projects: vec![home.join(".claude").join("projects")],
            codex_sessions: vec![
                home.join(".codex").join("sessions"),
                home.join(".codex").join("archived_sessions"),
            ],
            gemini_tmp: vec![gemini.join("tmp")],
            gemini_projects_json: Some(gemini.join("projects.json")),
            antigravity_brains: vec![
                gemini.join("antigravity-cli").join("brain"),
                gemini.join("antigravity").join("brain"),
            ],
        }
    }

    /// Default roots for the current user. Respects `LCTR_SESSIONS_HOME` for testing
    /// or custom home directories.
    pub fn default_roots() -> Self {
        let home = std::env::var_os("LCTR_SESSIONS_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(dirs::home_dir);
        match home {
            Some(dir) => Self::from_home(&dir),
            None => Self {
                claude_projects: Vec::new(),
                codex_sessions: Vec::new(),
                gemini_tmp: Vec::new(),
                gemini_projects_json: None,
                antigravity_brains: Vec::new(),
            },
        }
    }
}

/// One discovered session file on disk with lightweight stat metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSession {
    pub agent: AgentKind,
    pub path: PathBuf,
    pub mtime: i64,
    pub size: i64,
}

/// Walks all configured agent session roots and returns discovered transcript files.
pub fn discover_sessions(
    roots: &SessionRoots,
    filter: Option<AgentKind>,
) -> Vec<DiscoveredSession> {
    let mut out = Vec::new();
    let allow = |kind: AgentKind| filter.is_none() || filter == Some(kind);

    if allow(AgentKind::Claude) {
        for root in &roots.claude_projects {
            discover_claude(root, &mut out);
        }
    }
    if allow(AgentKind::Codex) {
        for root in &roots.codex_sessions {
            discover_codex(root, &mut out);
        }
    }
    if allow(AgentKind::Gemini) {
        for root in &roots.gemini_tmp {
            discover_gemini(root, &mut out);
        }
    }
    if allow(AgentKind::Antigravity) {
        for root in &roots.antigravity_brains {
            discover_antigravity(root, &mut out);
        }
    }

    out.sort_by(|a, b| a.path.cmp(&b.path));
    out.dedup_by(|a, b| a.path == b.path);
    out
}

fn push_discovered(agent: AgentKind, path: PathBuf, out: &mut Vec<DiscoveredSession>) {
    let Ok(meta) = fs::metadata(&path) else {
        return;
    };
    if !meta.is_file() || meta.len() == 0 {
        return;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    out.push(DiscoveredSession {
        agent,
        path,
        mtime,
        size: meta.len() as i64,
    });
}

fn discover_claude(root: &Path, out: &mut Vec<DiscoveredSession>) {
    let Ok(projects) = fs::read_dir(root) else {
        return;
    };
    for project_entry in projects.flatten() {
        let project_path = project_entry.path();
        if !project_path.is_dir() {
            continue;
        }
        let Ok(files) = fs::read_dir(&project_path) else {
            continue;
        };
        for file_entry in files.flatten() {
            let path = file_entry.path();
            if !path.is_file() {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            // Skip subagent transcripts (`agent-*.jsonl`).
            let is_subagent = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("agent-"));
            if is_subagent {
                continue;
            }
            push_discovered(AgentKind::Claude, path, out);
        }
    }
}

fn discover_codex(root: &Path, out: &mut Vec<DiscoveredSession>) {
    if !root.is_dir() {
        return;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                push_discovered(AgentKind::Codex, path, out);
            }
        }
    }
}

fn discover_gemini(root: &Path, out: &mut Vec<DiscoveredSession>) {
    let Ok(projects) = fs::read_dir(root) else {
        return;
    };
    for project_entry in projects.flatten() {
        let chats_dir = project_entry.path().join("chats");
        let Ok(files) = fs::read_dir(&chats_dir) else {
            continue;
        };
        for file_entry in files.flatten() {
            let path = file_entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str());
            if matches!(ext, Some("json" | "jsonl")) {
                push_discovered(AgentKind::Gemini, path, out);
            }
        }
    }
}

fn discover_antigravity(root: &Path, out: &mut Vec<DiscoveredSession>) {
    let Ok(conversations) = fs::read_dir(root) else {
        return;
    };
    for entry in conversations.flatten() {
        let conv_dir = entry.path();
        if !conv_dir.is_dir() {
            continue;
        }
        let transcript = conv_dir
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        if transcript.is_file() {
            push_discovered(AgentKind::Antigravity, transcript, out);
        }
    }
}

/// Parses a single session transcript file into a `ParsedSession` containing ONLY
/// the user's messages. Returns `Ok(None)` when the session has no user messages.
pub fn parse_session_file(
    agent: AgentKind,
    path: &Path,
    gemini_projects_json: Option<&Path>,
) -> Result<Option<ParsedSession>> {
    match agent {
        AgentKind::Claude => parse_claude_session(path),
        AgentKind::Codex => parse_codex_session(path),
        AgentKind::Gemini => parse_gemini_session(path, gemini_projects_json),
        AgentKind::Antigravity => parse_antigravity_session(path),
    }
}

fn parse_claude_session(path: &Path) -> Result<Option<ParsedSession>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let reader = BufReader::new(file);

    let fallback_id = file_stem_string(path);
    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut started_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut messages = Vec::new();

    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Fast skip: once metadata is captured, ignore lines that cannot be user messages.
        let have_meta = session_id.is_some() && cwd.is_some();
        if have_meta && !trimmed.contains("\"user\"") {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        if session_id.is_none() {
            if let Some(id) = value.get("sessionId").and_then(Value::as_str) {
                if !id.is_empty() {
                    session_id = Some(id.to_string());
                }
            }
        }
        if cwd.is_none() {
            if let Some(dir) = value.get("cwd").and_then(Value::as_str) {
                if !dir.is_empty() {
                    cwd = Some(dir.to_string());
                }
            }
        }
        let ts = value
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_timestamp);
        update_bounds(&mut started_at, &mut updated_at, ts);

        if value.get("type").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if value.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || value.get("isMeta").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }

        let Some(message) = value.get("message") else {
            continue;
        };
        if let Some(role) = message.get("role").and_then(Value::as_str) {
            if role != "user" {
                continue;
            }
        }
        let Some(content) = message.get("content") else {
            continue;
        };
        let Some(raw_text) = extract_claude_user_content(content) else {
            continue;
        };
        let cleaned = clean_claude_user_text(&raw_text);
        if cleaned.is_empty() {
            continue;
        }
        messages.push(UserMessage {
            ordinal: messages.len() as u32,
            timestamp: ts,
            text: cleaned,
        });
    }

    if messages.is_empty() {
        return Ok(None);
    }

    let fallback_project = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("claude");
    let project_name = derive_project_name(cwd.as_deref(), fallback_project);
    let mtime_fallback = file_mtime_utc(path);

    Ok(Some(ParsedSession {
        agent: AgentKind::Claude,
        session_id: session_id.unwrap_or(fallback_id),
        source_path: path.to_path_buf(),
        cwd,
        project_name,
        started_at: started_at.or(mtime_fallback),
        updated_at: updated_at.or(mtime_fallback),
        messages,
    }))
}

fn extract_claude_user_content(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                // Skip tool_result entries: Claude Code logs tool outputs under type="user".
                let item_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
                if item_type == "tool_result" {
                    continue;
                }
                if item_type == "text" || item_type == "input_text" {
                    if let Some(text) = obj.get("text").and_then(Value::as_str) {
                        let t = text.trim();
                        if !t.is_empty() {
                            parts.push(t.to_string());
                        }
                    }
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

fn clean_claude_user_text(raw: &str) -> String {
    let mut text = strip_xml_block(raw, "system-reminder");
    text = strip_xml_block(&text, "ide_opened_file");
    text = strip_xml_block(&text, "ide_selection");
    text = strip_xml_block(&text, "local-command-caveat");
    text = strip_xml_block(&text, "local-command-stdout");
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Pure slash-command meta wrappers with no real user prompt.
    if trimmed.starts_with("<command-name>")
        && trimmed.ends_with("</command-args>")
        && !trimmed.contains('\n')
    {
        return String::new();
    }
    trimmed.to_string()
}

fn parse_codex_session(path: &Path) -> Result<Option<ParsedSession>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let reader = BufReader::new(file);

    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut started_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut event_messages: Vec<UserMessage> = Vec::new();
    let mut response_messages: Vec<UserMessage> = Vec::new();

    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Fast prefilter for huge Codex rollout lines (tool outputs, reasoning, diffs).
        let interesting = trimmed.contains("\"session_meta\"")
            || trimmed.contains("\"turn_context\"")
            || trimmed.contains("\"user_message\"")
            || (trimmed.contains("\"response_item\"") && trimmed.contains("\"user\""))
            || session_id.is_none();
        if !interesting {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let ts = value
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_timestamp);
        update_bounds(&mut started_at, &mut updated_at, ts);

        let entry_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        match entry_type {
            "session_meta" => {
                if let Some(payload) = value.get("payload") {
                    if session_id.is_none() {
                        session_id = payload
                            .get("id")
                            .or_else(|| payload.get("session_id"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                    }
                    if cwd.is_none() {
                        cwd = payload
                            .get("cwd")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                    }
                    if let Some(meta_ts) = payload
                        .get("timestamp")
                        .and_then(Value::as_str)
                        .and_then(parse_timestamp)
                    {
                        update_bounds(&mut started_at, &mut updated_at, Some(meta_ts));
                    }
                }
            }
            "turn_context" => {
                if cwd.is_none() {
                    cwd = value
                        .get("payload")
                        .and_then(|p| p.get("cwd"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
            "event_msg" => {
                if let Some(payload) = value.get("payload") {
                    if payload.get("type").and_then(Value::as_str) == Some("user_message") {
                        if let Some(msg) = payload.get("message").and_then(Value::as_str) {
                            let cleaned = msg.trim();
                            if !cleaned.is_empty() {
                                event_messages.push(UserMessage {
                                    ordinal: event_messages.len() as u32,
                                    timestamp: ts,
                                    text: cleaned.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            "response_item" => {
                if let Some(payload) = value.get("payload") {
                    let is_user_msg = payload.get("type").and_then(Value::as_str)
                        == Some("message")
                        && payload.get("role").and_then(Value::as_str) == Some("user");
                    if is_user_msg {
                        if let Some(text) = extract_codex_response_user_text(payload.get("content"))
                        {
                            response_messages.push(UserMessage {
                                ordinal: response_messages.len() as u32,
                                timestamp: ts,
                                text,
                            });
                        }
                    }
                }
            }
            _ => {
                // Legacy Codex line 1 header without `"type": "session_meta"`.
                if session_id.is_none() {
                    if let Some(id) = value.get("id").and_then(Value::as_str) {
                        if !id.is_empty() {
                            session_id = Some(id.to_string());
                        }
                    }
                }
                if cwd.is_none() {
                    if let Some(dir) = value.get("cwd").and_then(Value::as_str) {
                        if !dir.is_empty() {
                            cwd = Some(dir.to_string());
                        }
                    }
                }
            }
        }
    }

    // Prefer verbatim `event_msg` user prompts when present; fall back to filtered `response_item`.
    let messages = if !event_messages.is_empty() {
        event_messages
    } else {
        response_messages
    };
    if messages.is_empty() {
        return Ok(None);
    }

    let fallback_id = extract_codex_id_from_filename(path);
    let project_name = derive_project_name(cwd.as_deref(), "codex");
    let mtime_fallback = file_mtime_utc(path);

    Ok(Some(ParsedSession {
        agent: AgentKind::Codex,
        session_id: session_id.unwrap_or(fallback_id),
        source_path: path.to_path_buf(),
        cwd,
        project_name,
        started_at: started_at.or(mtime_fallback),
        updated_at: updated_at.or(mtime_fallback),
        messages,
    }))
}

fn extract_codex_response_user_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    let mut parts = Vec::new();
    match content {
        Value::String(s) => {
            if !is_codex_boilerplate(s) {
                let t = s.trim();
                if !t.is_empty() {
                    parts.push(t.to_string());
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(kind, "input_text" | "text") {
                    if let Some(text) = obj.get("text").and_then(Value::as_str) {
                        if !is_codex_boilerplate(text) {
                            let t = text.trim();
                            if !t.is_empty() {
                                parts.push(t.to_string());
                            }
                        }
                    }
                }
            }
        }
        _ => return None,
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn is_codex_boilerplate(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with("<environment_context>")
        || trimmed.starts_with("# AGENTS.md")
        || trimmed.starts_with("<INSTRUCTIONS>")
        || trimmed.starts_with("<permissions instructions>")
        || trimmed.starts_with("<collaboration_mode>")
        || trimmed.starts_with("<user_instructions>")
        || trimmed.starts_with("<turn_aborted>")
}

fn extract_codex_id_from_filename(path: &Path) -> String {
    let stem = file_stem_string(path);
    // Pattern: `rollout-2026-09-07T08-30-00-<uuid>`
    if let Some(rest) = stem.strip_prefix("rollout-") {
        // Skip `YYYY-MM-DDThh-mm-ss-` (20 chars) if present.
        if rest.len() > 20 && rest.as_bytes().get(19) == Some(&b'-') {
            return rest[20..].to_string();
        }
    }
    stem
}

struct GeminiParsed {
    session_id: Option<String>,
    started_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
    messages: Vec<UserMessage>,
}

fn parse_gemini_session(
    path: &Path,
    gemini_projects_json: Option<&Path>,
) -> Result<Option<ParsedSession>> {
    let project_dir = path.parent().and_then(Path::parent);
    let cwd = resolve_gemini_cwd(project_dir, gemini_projects_json);
    let fallback_project = project_dir
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("gemini");

    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let parsed = if ext == "jsonl" {
        parse_gemini_jsonl(path)?
    } else {
        parse_gemini_json(path)?
    };

    if parsed.messages.is_empty() {
        return Ok(None);
    }

    let project_name = derive_project_name(cwd.as_deref(), fallback_project);
    let mtime_fallback = file_mtime_utc(path);

    Ok(Some(ParsedSession {
        agent: AgentKind::Gemini,
        session_id: parsed.session_id.unwrap_or_else(|| file_stem_string(path)),
        source_path: path.to_path_buf(),
        cwd,
        project_name,
        started_at: parsed.started_at.or(mtime_fallback),
        updated_at: parsed.updated_at.or(mtime_fallback),
        messages: parsed.messages,
    }))
}

fn parse_gemini_json(path: &Path) -> Result<GeminiParsed> {
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let Ok(root) = serde_json::from_str::<Value>(&raw) else {
        return Ok(GeminiParsed {
            session_id: None,
            started_at: None,
            updated_at: None,
            messages: Vec::new(),
        });
    };

    let session_id = root
        .get("sessionId")
        .or_else(|| root.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut started_at = root
        .get("startTime")
        .and_then(Value::as_str)
        .and_then(parse_timestamp);
    let mut updated_at = root
        .get("lastUpdated")
        .and_then(Value::as_str)
        .and_then(parse_timestamp);

    let mut messages = Vec::new();
    if let Some(items) = root.get("messages").and_then(Value::as_array) {
        for item in items {
            let is_user = item.get("type").and_then(Value::as_str) == Some("user")
                || item.get("role").and_then(Value::as_str) == Some("user");
            if !is_user {
                continue;
            }
            let ts = item
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_timestamp);
            update_bounds(&mut started_at, &mut updated_at, ts);
            if let Some(text) = extract_gemini_content(item) {
                messages.push(UserMessage {
                    ordinal: messages.len() as u32,
                    timestamp: ts,
                    text,
                });
            }
        }
    }

    Ok(GeminiParsed {
        session_id,
        started_at,
        updated_at,
        messages,
    })
}

fn parse_gemini_jsonl(path: &Path) -> Result<GeminiParsed> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let reader = BufReader::new(file);

    let mut session_id: Option<String> = None;
    let mut started_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut messages = Vec::new();

    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let ts = value
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_timestamp);
        update_bounds(&mut started_at, &mut updated_at, ts);

        if value.get("type").and_then(Value::as_str) == Some("session_metadata") {
            if session_id.is_none() {
                session_id = value
                    .get("sessionId")
                    .or_else(|| value.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            continue;
        }

        let is_user = value.get("type").and_then(Value::as_str) == Some("user")
            || value.get("role").and_then(Value::as_str) == Some("user");
        if !is_user {
            continue;
        }
        if let Some(text) = extract_gemini_content(&value) {
            messages.push(UserMessage {
                ordinal: messages.len() as u32,
                timestamp: ts,
                text,
            });
        }
    }

    Ok(GeminiParsed {
        session_id,
        started_at,
        updated_at,
        messages,
    })
}

fn extract_gemini_content(item: &Value) -> Option<String> {
    if let Some(content) = item.get("content") {
        if let Some(text) = extract_text_value(content) {
            return Some(text);
        }
    }
    if let Some(parts) = item.get("parts") {
        if let Some(text) = extract_text_value(parts) {
            return Some(text);
        }
    }
    item.get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn extract_text_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                match item {
                    Value::String(s) => {
                        let t = s.trim();
                        if !t.is_empty() {
                            out.push(t.to_string());
                        }
                    }
                    Value::Object(map) => {
                        if let Some(t) = map.get("text").and_then(Value::as_str) {
                            let t = t.trim();
                            if !t.is_empty() {
                                out.push(t.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            (!out.is_empty()).then(|| out.join("\n"))
        }
        _ => None,
    }
}

fn resolve_gemini_cwd(project_dir: Option<&Path>, projects_json: Option<&Path>) -> Option<String> {
    let dir = project_dir?;
    // Gemini CLI writes `.project_root` inside `~/.gemini/tmp/<project>/`.
    let root_marker = dir.join(".project_root");
    if let Ok(contents) = fs::read_to_string(&root_marker) {
        let trimmed = contents.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    // Fallback: look up folder name in `~/.gemini/projects.json` (`{"projects": {"/path": "name"}}`).
    let folder_name = dir.file_name()?.to_str()?;
    let json_path = projects_json?;
    let raw = fs::read_to_string(json_path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let map: &serde_json::Map<String, Value> = value
        .get("projects")
        .and_then(Value::as_object)
        .or_else(|| value.as_object())?;
    for (path_key, val) in map {
        if val.as_str() == Some(folder_name) {
            return Some(path_key.clone());
        }
    }
    None
}

fn parse_antigravity_session(path: &Path) -> Result<Option<ParsedSession>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let reader = BufReader::new(file);

    // Path shape: `.../brain/<conversation-id>/.system_generated/logs/transcript.jsonl`
    let session_id = path
        .parent() // logs
        .and_then(Path::parent) // .system_generated
        .and_then(Path::parent) // <conversation-id>
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .map(str::to_string)
        .unwrap_or_else(|| file_stem_string(path));

    let mut started_at: Option<DateTime<Utc>> = None;
    let mut updated_at: Option<DateTime<Utc>> = None;
    let mut messages = Vec::new();
    let mut inferred_cwd: Option<String> = None;

    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Only parse USER_INPUT lines (plus a quick check for workspace paths).
        if !trimmed.contains("\"USER_INPUT\"") {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("USER_INPUT") {
            continue;
        }
        if let Some(source) = value.get("source").and_then(Value::as_str) {
            if !source.starts_with("USER") {
                continue;
            }
        }
        let ts = value
            .get("created_at")
            .or_else(|| value.get("timestamp"))
            .and_then(Value::as_str)
            .and_then(parse_timestamp);
        update_bounds(&mut started_at, &mut updated_at, ts);

        let Some(raw) = value.get("content").and_then(Value::as_str) else {
            continue;
        };
        if inferred_cwd.is_none() {
            inferred_cwd = extract_workspace_hint(raw);
        }
        let cleaned = extract_antigravity_user_text(raw);
        if cleaned.is_empty() {
            continue;
        }
        messages.push(UserMessage {
            ordinal: messages.len() as u32,
            timestamp: ts,
            text: cleaned,
        });
    }

    if messages.is_empty() {
        return Ok(None);
    }

    let project_name = derive_project_name(inferred_cwd.as_deref(), "antigravity");
    let mtime_fallback = file_mtime_utc(path);

    Ok(Some(ParsedSession {
        agent: AgentKind::Antigravity,
        session_id,
        source_path: path.to_path_buf(),
        cwd: inferred_cwd,
        project_name,
        started_at: started_at.or(mtime_fallback),
        updated_at: updated_at.or(mtime_fallback),
        messages,
    }))
}

fn extract_antigravity_user_text(raw: &str) -> String {
    if let Some(inner) = extract_xml_inner(raw, "USER_REQUEST") {
        let trimmed = inner.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let mut cleaned = strip_xml_block(raw, "ADDITIONAL_METADATA");
    cleaned = strip_xml_block(&cleaned, "USER_SETTINGS_CHANGE");
    cleaned.trim().to_string()
}

fn extract_workspace_hint(raw: &str) -> Option<String> {
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Command Working Directory:") {
            let p = rest.trim();
            if !p.is_empty() {
                return Some(p.to_string());
            }
        }
    }
    None
}

fn extract_xml_inner<'a>(input: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = input.find(&open)? + open.len();
    let end = input[start..].find(&close)?;
    Some(&input[start..start + end])
}

fn strip_xml_block(input: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(&open) {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + open.len()..];
        if let Some(end) = after_open.find(&close) {
            rest = &after_open[end + close.len()..];
        } else {
            // Unclosed tag: drop remainder of that block.
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn update_bounds(
    started: &mut Option<DateTime<Utc>>,
    updated: &mut Option<DateTime<Utc>>,
    ts: Option<DateTime<Utc>>,
) {
    let Some(ts) = ts else {
        return;
    };
    if started.is_none_or(|s| ts < s) {
        *started = Some(ts);
    }
    if updated.is_none_or(|u| ts > u) {
        *updated = Some(ts);
    }
}

fn file_mtime_utc(path: &Path) -> Option<DateTime<Utc>> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    Some(DateTime::<Utc>::from(modified))
}

fn file_stem_string(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("session")
        .to_string()
}

/// Helper for tests and diagnostics: count discovered sessions per agent.
pub fn count_by_agent(sessions: &[DiscoveredSession]) -> HashMap<AgentKind, usize> {
    let mut counts = HashMap::new();
    for session in sessions {
        *counts.entry(session.agent).or_insert(0) += 1;
    }
    counts
}
