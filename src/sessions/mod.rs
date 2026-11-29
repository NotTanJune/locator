//! Local coding agent session indexing and search.
//!
//! Indexes only the user's messages from Claude Code, OpenAI Codex, Gemini CLI,
//! and Antigravity session folders into a private SQLite store (`sessions.sqlite`),
//! supporting instant text/fuzzy search and optional EmbeddingGemma 2 semantic search.

pub mod cli;
pub mod parse;
pub mod preview;
pub mod search;
pub mod store;

use std::fmt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::Serialize;

pub use cli::{clear_sessions, run_sessions_scan, sessions_status_report};
pub use parse::{discover_sessions, parse_session_file, DiscoveredSession, SessionRoots};
pub use preview::{format_session_preview, render_session_preview_lines};
pub use search::{query_sessions, SessionMatchKind, SessionSearchOptions, SessionSearcher};
pub use store::{
    default_sessions_db_path, sync_sessions, SessionRecord, SessionStats, SessionStore, SyncSummary,
};

/// Supported coding agent harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentKind {
    Claude,
    Codex,
    Gemini,
    Antigravity,
}

impl AgentKind {
    pub const ALL: [AgentKind; 4] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Gemini,
        AgentKind::Antigravity,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Antigravity => "antigravity",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Gemini => "Gemini CLI",
            Self::Antigravity => "Antigravity",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claudecode" => Some(Self::Claude),
            "codex" | "openai-codex" => Some(Self::Codex),
            "gemini" | "gemini-cli" | "geminicli" => Some(Self::Gemini),
            "antigravity" | "agy" => Some(Self::Antigravity),
            _ => None,
        }
    }

    /// Shell command to resume this session in its native CLI.
    pub fn resume_command(self, session_id: &str) -> String {
        match self {
            Self::Claude => format!("claude --resume {session_id}"),
            Self::Codex => format!("codex resume {session_id}"),
            Self::Gemini => format!("gemini --resume {session_id}"),
            Self::Antigravity => format!("agy --resume {session_id}"),
        }
    }
}

impl fmt::Display for AgentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One user message extracted from a session transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UserMessage {
    pub ordinal: u32,
    pub timestamp: Option<DateTime<Utc>>,
    pub text: String,
}

/// Parsed representation of a coding agent session (user messages only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSession {
    pub agent: AgentKind,
    pub session_id: String,
    pub source_path: PathBuf,
    pub cwd: Option<String>,
    pub project_name: String,
    pub started_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub messages: Vec<UserMessage>,
}

/// One search match against a coding agent session.
#[derive(Debug, Clone, Serialize)]
pub struct SessionHit {
    pub agent: AgentKind,
    pub session_id: String,
    pub source_path: String,
    pub cwd: Option<String>,
    pub project_name: String,
    pub updated_at: Option<DateTime<Utc>>,
    pub message_count: usize,
    pub matched_message: String,
    pub matched_ordinal: u32,
    pub score: f32,
    pub match_kind: SessionMatchKind,
    pub resume_command: String,
}

impl SessionHit {
    /// Target path to open when the user presses `o`: project working directory if
    /// it exists on disk, otherwise the raw transcript file.
    pub fn open_target(&self) -> PathBuf {
        if let Some(cwd) = self.cwd.as_deref() {
            let cwd_path = Path::new(cwd);
            if cwd_path.exists() {
                return cwd_path.to_path_buf();
            }
        }
        PathBuf::from(&self.source_path)
    }
}

/// Short human-readable project label derived from a `cwd` or fallback.
pub fn derive_project_name(cwd: Option<&str>, fallback: &str) -> String {
    if let Some(cwd) = cwd {
        let trimmed = cwd.trim_end_matches(['/', '\\']);
        if let Some(name) = Path::new(trimmed).file_name().and_then(|n| n.to_str()) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    fallback.to_string()
}

/// Stable FNV-1a 64-bit hash used to detect unchanged message text across session appends.
pub(crate) fn fnv1a_64(text: &str) -> i64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash as i64
}
