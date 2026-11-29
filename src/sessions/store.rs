//! Private SQLite store (`sessions.sqlite`) for indexed coding agent sessions,
//! user messages, incremental sync, and optional EmbeddingGemma 2 message vectors.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use super::parse::{discover_sessions, parse_session_file, SessionRoots};
use super::{fnv1a_64, AgentKind, ParsedSession, UserMessage};
use crate::embed::runtime::{document_input, Embedder};
use crate::embed::vector::{encode_f16, truncate_and_normalize};

const SCHEMA_VERSION: &str = "1";
const SESSIONS_DB_NAME: &str = "sessions.sqlite";
const EMBED_BATCH_SIZE: usize = 16;
/// Cap chars sent to the embedding model per user message (roughly ~1,500 tokens).
const MAX_EMBED_MESSAGE_CHARS: usize = 6_000;

/// Default path for the sessions database (`<locator_data_dir>/sessions.sqlite`).
pub fn default_sessions_db_path() -> Result<PathBuf> {
    Ok(crate::db::locator_data_dir()?.join(SESSIONS_DB_NAME))
}

/// Stored metadata for one session row.
#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub source_path: String,
    pub agent: AgentKind,
    pub session_id: String,
    pub cwd: Option<String>,
    pub project_name: String,
    pub started_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub message_count: usize,
}

/// One stored user message with its session metadata and optional f16 vector.
#[derive(Debug, Clone)]
pub(crate) struct StoredMessage {
    pub source_path: String,
    pub ordinal: u32,
    pub text: String,
    pub vec: Option<Vec<u8>>,
}

/// Summary of an incremental sync pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncSummary {
    pub discovered: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub pruned: usize,
    pub skipped_empty: usize,
    pub total_sessions: u64,
    pub total_messages: u64,
}

/// Summary of an embedding pass over user messages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EmbedSessionsSummary {
    pub embedded: usize,
    pub already_embedded: usize,
    pub total_messages: usize,
    pub cleared_for_model_change: bool,
}

/// High-level stats for `lctr sessions status`.
#[derive(Debug, Clone, Default)]
pub struct SessionStats {
    pub db_path: PathBuf,
    pub db_bytes: u64,
    pub total_sessions: u64,
    pub total_messages: u64,
    pub embedded_messages: u64,
    pub embed_model: Option<String>,
    pub embed_dims: Option<usize>,
    pub per_agent: Vec<(AgentKind, u64, u64)>,
}

pub struct SessionStore {
    conn: Connection,
    path: PathBuf,
}

#[cfg(unix)]
fn restrict_to_owner(path: &Path) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("create sessions store {}", path.display()))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restrict sessions store {}", path.display()))
}

#[cfg(not(unix))]
fn restrict_to_owner(_path: &Path) -> Result<()> {
    Ok(())
}

impl SessionStore {
    /// Opens or creates the sessions database at `path` (owner-only 0600 on Unix).
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                crate::db::create_index_dir(parent)
                    .with_context(|| format!("create {}", parent.display()))?;
            }
        }
        restrict_to_owner(path)?;
        let conn = Connection::open(path)
            .with_context(|| format!("open sessions store {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("enable WAL on sessions store")?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .context("set synchronous on sessions store")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sessions (
                 source_path TEXT PRIMARY KEY,
                 agent TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 cwd TEXT,
                 project_name TEXT NOT NULL,
                 mtime INTEGER NOT NULL,
                 size INTEGER NOT NULL,
                 started_at INTEGER,
                 updated_at INTEGER,
                 message_count INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS messages (
                 id INTEGER PRIMARY KEY,
                 source_path TEXT NOT NULL,
                 ordinal INTEGER NOT NULL,
                 timestamp INTEGER,
                 text TEXT NOT NULL,
                 text_hash INTEGER NOT NULL,
                 vec BLOB,
                 UNIQUE(source_path, ordinal)
             );
             CREATE INDEX IF NOT EXISTS idx_messages_source ON messages(source_path);
             CREATE INDEX IF NOT EXISTS idx_sessions_agent ON sessions(agent);
             CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_at DESC);",
        )
        .context("create sessions schema")?;
        let store = Self {
            conn,
            path: path.to_path_buf(),
        };
        store.set_meta("schema_version", SCHEMA_VERSION)?;
        Ok(store)
    }

    /// Opens an existing sessions database read-only. Returns `None` if missing.
    pub fn open_readonly(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open sessions store {}", path.display()))?;
        Ok(Some(Self {
            conn,
            path: path.to_path_buf(),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .context("read sessions meta")
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .context("write sessions meta")?;
        Ok(())
    }

    pub fn embed_dims(&self) -> Result<Option<usize>> {
        match self.get_meta("embed_dims")? {
            Some(v) => Ok(Some(
                v.parse().context("stored embed_dims is not a number")?,
            )),
            None => Ok(None),
        }
    }

    pub fn embed_model(&self) -> Result<Option<String>> {
        self.get_meta("embed_model")
    }

    /// Ensures stored message vectors match `(model, dims)`. If they changed, nulls
    /// out `vec` so messages will be re-embedded while preserving all session text.
    pub fn ensure_embed_compatible(&self, model: &str, dims: usize) -> Result<bool> {
        let stored_model = self.get_meta("embed_model")?;
        let stored_dims = self.get_meta("embed_dims")?;
        let wanted_dims = dims.to_string();
        if stored_model.as_deref() == Some(model)
            && stored_dims.as_deref() == Some(wanted_dims.as_str())
        {
            return Ok(false);
        }
        let cleared = stored_model.is_some() || stored_dims.is_some();
        if cleared {
            self.conn
                .execute("UPDATE messages SET vec = NULL WHERE vec IS NOT NULL", [])
                .context("clear stale session vectors")?;
        }
        self.set_meta("embed_model", model)?;
        self.set_meta("embed_dims", &wanted_dims)?;
        Ok(cleared)
    }

    /// Current SQLite data version for detecting commits from other processes.
    pub fn data_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?)
    }

    /// Returns `(mtime, size)` per stored `source_path`, optionally filtered by agent.
    pub fn stored_stamps(&self, filter: Option<AgentKind>) -> Result<HashMap<String, (i64, i64)>> {
        let mut out = HashMap::new();
        if let Some(agent) = filter {
            let mut stmt = self
                .conn
                .prepare("SELECT source_path, mtime, size FROM sessions WHERE agent = ?1")?;
            let rows = stmt.query_map(params![agent.as_str()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (path, mtime, size) = row?;
                out.insert(path, (mtime, size));
            }
        } else {
            let mut stmt = self
                .conn
                .prepare("SELECT source_path, mtime, size FROM sessions")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (path, mtime, size) = row?;
                out.insert(path, (mtime, size));
            }
        }
        Ok(out)
    }

    /// Upserts a parsed session and its user messages in one transaction, preserving
    /// any existing embedding vectors whose `(ordinal, text_hash)` did not change.
    pub fn upsert_session(&mut self, session: &ParsedSession, mtime: i64, size: i64) -> Result<()> {
        let source_path = session.source_path.to_string_lossy().to_string();
        let tx = self.conn.transaction().context("begin session upsert")?;

        // Preserve vectors for unchanged message ordinals when a session grows.
        let mut preserved: HashMap<(u32, i64), Vec<u8>> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT ordinal, text_hash, vec FROM messages WHERE source_path = ?1 AND vec IS NOT NULL",
            )?;
            let rows = stmt.query_map(params![&source_path], |row| {
                Ok((
                    row.get::<_, i64>(0)? as u32,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })?;
            for row in rows {
                let (ord, hash, vec) = row?;
                preserved.insert((ord, hash), vec);
            }
        }

        tx.execute(
            "INSERT INTO sessions (
                 source_path, agent, session_id, cwd, project_name,
                 mtime, size, started_at, updated_at, message_count
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(source_path) DO UPDATE SET
                 agent = excluded.agent,
                 session_id = excluded.session_id,
                 cwd = excluded.cwd,
                 project_name = excluded.project_name,
                 mtime = excluded.mtime,
                 size = excluded.size,
                 started_at = excluded.started_at,
                 updated_at = excluded.updated_at,
                 message_count = excluded.message_count",
            params![
                &source_path,
                session.agent.as_str(),
                &session.session_id,
                session.cwd.as_deref(),
                &session.project_name,
                mtime,
                size,
                session.started_at.map(|t| t.timestamp()),
                session.updated_at.map(|t| t.timestamp()),
                session.messages.len() as i64,
            ],
        )?;

        tx.execute(
            "DELETE FROM messages WHERE source_path = ?1",
            params![&source_path],
        )?;

        {
            let mut insert = tx.prepare(
                "INSERT INTO messages (source_path, ordinal, timestamp, text, text_hash, vec)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for msg in &session.messages {
                let hash = fnv1a_64(&msg.text);
                let vec = preserved.get(&(msg.ordinal, hash));
                insert.execute(params![
                    &source_path,
                    i64::from(msg.ordinal),
                    msg.timestamp.map(|t| t.timestamp()),
                    &msg.text,
                    hash,
                    vec.map(Vec::as_slice),
                ])?;
            }
        }

        tx.commit().context("commit session upsert")?;
        Ok(())
    }

    /// Deletes a session and its messages by `source_path`.
    pub fn delete_session(&mut self, source_path: &str) -> Result<()> {
        let tx = self.conn.transaction().context("begin session delete")?;
        tx.execute(
            "DELETE FROM messages WHERE source_path = ?1",
            params![source_path],
        )?;
        tx.execute(
            "DELETE FROM sessions WHERE source_path = ?1",
            params![source_path],
        )?;
        tx.commit().context("commit session delete")?;
        Ok(())
    }

    /// Loads all stored session records, newest first.
    pub fn load_sessions(&self) -> Result<Vec<SessionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT source_path, agent, session_id, cwd, project_name,
                    started_at, updated_at, message_count
             FROM sessions
             ORDER BY COALESCE(updated_at, 0) DESC, source_path ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let agent_str: String = row.get(1)?;
            let started: Option<i64> = row.get(5)?;
            let updated: Option<i64> = row.get(6)?;
            Ok(SessionRecord {
                source_path: row.get(0)?,
                agent: AgentKind::parse(&agent_str).unwrap_or(AgentKind::Claude),
                session_id: row.get(2)?,
                cwd: row.get(3)?,
                project_name: row.get(4)?,
                started_at: started.and_then(|s| DateTime::from_timestamp(s, 0)),
                updated_at: updated.and_then(|s| DateTime::from_timestamp(s, 0)),
                message_count: row.get::<_, i64>(7)?.max(0) as usize,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Loads all stored messages (text + optional f16 vector).
    pub(crate) fn load_messages(&self) -> Result<Vec<StoredMessage>> {
        let mut stmt = self.conn.prepare(
            "SELECT source_path, ordinal, text, vec
             FROM messages
             ORDER BY source_path, ordinal",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(StoredMessage {
                source_path: row.get(0)?,
                ordinal: row.get::<_, i64>(1)? as u32,
                text: row.get(2)?,
                vec: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Loads all user messages for a single session (for the preview pane).
    pub fn messages_for_session(&self, source_path: &str) -> Result<Vec<UserMessage>> {
        let mut stmt = self.conn.prepare(
            "SELECT ordinal, timestamp, text
             FROM messages
             WHERE source_path = ?1
             ORDER BY ordinal ASC",
        )?;
        let rows = stmt.query_map(params![source_path], |row| {
            let ts: Option<i64> = row.get(1)?;
            Ok(UserMessage {
                ordinal: row.get::<_, i64>(0)? as u32,
                timestamp: ts.and_then(|s| DateTime::from_timestamp(s, 0)),
                text: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Looks up a single session record by `source_path`.
    pub fn session_by_path(&self, source_path: &str) -> Result<Option<SessionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT source_path, agent, session_id, cwd, project_name,
                    started_at, updated_at, message_count
             FROM sessions
             WHERE source_path = ?1",
        )?;
        stmt.query_row(params![source_path], |row| {
            let agent_str: String = row.get(1)?;
            let started: Option<i64> = row.get(5)?;
            let updated: Option<i64> = row.get(6)?;
            Ok(SessionRecord {
                source_path: row.get(0)?,
                agent: AgentKind::parse(&agent_str).unwrap_or(AgentKind::Claude),
                session_id: row.get(2)?,
                cwd: row.get(3)?,
                project_name: row.get(4)?,
                started_at: started.and_then(|s| DateTime::from_timestamp(s, 0)),
                updated_at: updated.and_then(|s| DateTime::from_timestamp(s, 0)),
                message_count: row.get::<_, i64>(7)?.max(0) as usize,
            })
        })
        .optional()
        .context("read session record")
    }

    pub fn embedded_message_count(&self) -> Result<u64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM messages WHERE vec IS NOT NULL",
            [],
            |row| row.get::<_, i64>(0),
        )? as u64)
    }

    /// Collects stats for `lctr sessions status`.
    pub fn stats(&self) -> Result<SessionStats> {
        let total_sessions = self
            .conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get::<_, i64>(0))?
            as u64;
        let total_messages = self
            .conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0))?
            as u64;
        let embedded_messages = self.embedded_message_count()?;
        let embed_model = self.embed_model()?;
        let embed_dims = self.embed_dims()?;

        let mut per_agent = Vec::new();
        for agent in AgentKind::ALL {
            let (s_count, m_count): (i64, i64) = self.conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(message_count), 0)
                 FROM sessions WHERE agent = ?1",
                params![agent.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if s_count > 0 {
                per_agent.push((agent, s_count as u64, m_count as u64));
            }
        }

        let db_bytes =
            file_len(&self.path) + file_len(&PathBuf::from(format!("{}-wal", self.path.display())));

        Ok(SessionStats {
            db_path: self.path.clone(),
            db_bytes,
            total_sessions,
            total_messages,
            embedded_messages,
            embed_model,
            embed_dims,
            per_agent,
        })
    }

    /// Embeds all unembedded user messages in batches using `embedder`.
    /// Calls `on_progress(done, total)` after each batch.
    pub fn embed_pending_messages(
        &mut self,
        embedder: &mut dyn Embedder,
        model_id: &str,
        dims: usize,
        filter: Option<AgentKind>,
        mut on_progress: impl FnMut(usize, usize),
    ) -> Result<EmbedSessionsSummary> {
        let cleared_for_model_change = self.ensure_embed_compatible(model_id, dims)?;

        let total_messages = self
            .conn
            .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get::<_, i64>(0))?
            as usize;

        let pending: Vec<(i64, String)> = {
            let mut out = Vec::new();
            if let Some(agent) = filter {
                let mut stmt = self.conn.prepare(
                    "SELECT m.id, m.text
                     FROM messages m
                     JOIN sessions s ON s.source_path = m.source_path
                     WHERE m.vec IS NULL AND s.agent = ?1
                     ORDER BY m.id ASC",
                )?;
                let rows = stmt.query_map(params![agent.as_str()], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
                for row in rows {
                    out.push(row?);
                }
            } else {
                let mut stmt = self.conn.prepare(
                    "SELECT m.id, m.text
                     FROM messages m
                     WHERE m.vec IS NULL
                     ORDER BY m.id ASC",
                )?;
                let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
                for row in rows {
                    out.push(row?);
                }
            }
            out
        };

        let pending_total = pending.len();
        let already_embedded = total_messages.saturating_sub(pending_total);
        let mut embedded = 0usize;

        for batch in pending.chunks(EMBED_BATCH_SIZE) {
            let inputs: Vec<_> = batch
                .iter()
                .map(|(_, text)| {
                    let clipped = clip_chars(text, MAX_EMBED_MESSAGE_CHARS);
                    document_input(clipped)
                })
                .collect();
            let vectors = embedder
                .embed_batch(&inputs)
                .context("embed session user messages")?;
            let tx = self
                .conn
                .transaction()
                .context("begin vector batch write")?;
            {
                let mut update = tx.prepare("UPDATE messages SET vec = ?1 WHERE id = ?2")?;
                for ((id, _), raw_vec) in batch.iter().zip(vectors.iter()) {
                    let norm = truncate_and_normalize(raw_vec, dims);
                    let bytes = encode_f16(&norm);
                    update.execute(params![bytes, id])?;
                }
            }
            tx.commit().context("commit vector batch write")?;
            embedded += batch.len();
            on_progress(embedded, pending_total);
        }

        Ok(EmbedSessionsSummary {
            embedded,
            already_embedded,
            total_messages,
            cleared_for_model_change,
        })
    }
}

/// Incrementally scans `roots` and syncs changed/new/deleted sessions into `store`.
pub fn sync_sessions(
    store: &mut SessionStore,
    roots: &SessionRoots,
    filter: Option<AgentKind>,
) -> Result<SyncSummary> {
    let discovered = discover_sessions(roots, filter);
    let existing = store.stored_stamps(filter)?;
    let mut seen = HashSet::with_capacity(discovered.len());

    let mut summary = SyncSummary {
        discovered: discovered.len(),
        ..Default::default()
    };

    for item in &discovered {
        let key = item.path.to_string_lossy().to_string();
        seen.insert(key.clone());

        if let Some(&(mtime, size)) = existing.get(&key) {
            if mtime == item.mtime && size == item.size {
                summary.unchanged += 1;
                continue;
            }
        }

        match parse_session_file(
            item.agent,
            &item.path,
            roots.gemini_projects_json.as_deref(),
        ) {
            Ok(Some(parsed)) => {
                store.upsert_session(&parsed, item.mtime, item.size)?;
                summary.updated += 1;
            }
            Ok(None) => {
                // Transcript exists but has no user messages (e.g., empty or tool-only).
                if existing.contains_key(&key) {
                    store.delete_session(&key)?;
                }
                summary.skipped_empty += 1;
            }
            Err(_) => {
                // Unreadable/transient file: skip without failing the whole sync.
                summary.skipped_empty += 1;
            }
        }
    }

    for stale_path in existing.keys() {
        if !seen.contains(stale_path) {
            store.delete_session(stale_path)?;
            summary.pruned += 1;
        }
    }

    let stats = store.stats()?;
    summary.total_sessions = stats.total_sessions;
    summary.total_messages = stats.total_messages;
    Ok(summary)
}

fn clip_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}
