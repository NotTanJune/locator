//! Hybrid text/fuzzy + EmbeddingGemma 2 semantic search over indexed coding agent user messages.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use serde::Serialize;

use super::parse::SessionRoots;
use super::store::{
    default_sessions_db_path, sync_sessions, SessionRecord, SessionStore, StoredMessage,
};
use super::{AgentKind, SessionHit};
use crate::embed::runtime::{query_input, with_embedder, Embedder};
use crate::embed::search::embedder_config_for_search;
use crate::embed::vector::{dot_f16, truncate_and_normalize};
use crate::query::{SearchOptions, SortField};

const RELOAD_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const MAX_SEARCH_WORKERS: usize = 8;
/// Minimum semantic cosine similarity to surface a semantic-only hit when no text matched.
const MIN_SEMANTIC_ONLY_SCORE: f32 = 0.15;

/// How a session matched the user's query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionMatchKind {
    Recent,
    Text,
    Semantic,
    Hybrid,
}

impl SessionMatchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::Text => "text",
            Self::Semantic => "semantic",
            Self::Hybrid => "hybrid",
        }
    }
}

/// Parameters for searching coding agent sessions.
#[derive(Debug, Clone)]
pub struct SessionSearchOptions {
    pub query: String,
    pub agent: Option<AgentKind>,
    pub modified_after: Option<DateTime<Utc>>,
    pub modified_before: Option<DateTime<Utc>>,
    pub sort: SortField,
    pub reverse: bool,
    pub limit: usize,
}

impl SessionSearchOptions {
    pub fn from_search_options(options: &SearchOptions) -> Self {
        let agent = options.filters.agent.as_deref().and_then(AgentKind::parse);
        Self {
            query: options.query.clone(),
            agent,
            modified_after: options.filters.modified_after,
            modified_before: options.filters.modified_before,
            sort: options.sort,
            reverse: options.reverse,
            limit: options.limit,
        }
    }
}

struct IndexedMessage {
    session_idx: usize,
    ordinal: u32,
    text: String,
    text_lower: String,
}

/// In-memory view of indexed sessions and (optional) message vectors for instant search.
pub struct SessionSearcher {
    db_path: PathBuf,
    store: SessionStore,
    sessions: Vec<SessionRecord>,
    messages: Vec<IndexedMessage>,
    /// Indices into `messages` that have a valid stored f16 vector.
    vec_msg_indices: Vec<usize>,
    /// Packed f16 bytes (`vec_msg_indices.len() * vec_dims * 2`).
    vec_bytes: Vec<u8>,
    vec_dims: usize,
    data_version: i64,
    last_check: Instant,
    last_query: Option<(String, Vec<f32>)>,
}

impl SessionSearcher {
    /// Opens `db_path` (creating if needed), syncs from `roots` if `sync_first`, and loads
    /// the in-memory index.
    pub fn open_and_sync(db_path: &Path, roots: &SessionRoots) -> Result<Self> {
        let mut store = SessionStore::open(db_path)?;
        let _ = sync_sessions(&mut store, roots, None);
        Self::from_store(store)
    }

    /// Opens an existing store without running a filesystem sync.
    pub fn open(db_path: &Path) -> Result<Self> {
        let store = SessionStore::open(db_path)?;
        Self::from_store(store)
    }

    fn from_store(store: SessionStore) -> Result<Self> {
        let db_path = store.path().to_path_buf();
        let data_version = store.data_version()?;
        let mut searcher = Self {
            db_path,
            store,
            sessions: Vec::new(),
            messages: Vec::new(),
            vec_msg_indices: Vec::new(),
            vec_bytes: Vec::new(),
            vec_dims: 0,
            data_version,
            last_check: Instant::now(),
            last_query: None,
        };
        searcher.load_all()?;
        Ok(searcher)
    }

    /// True when at least one user message has an EmbeddingGemma 2 vector stored.
    pub fn has_vectors(&self) -> bool {
        !self.vec_msg_indices.is_empty() && self.vec_dims > 0
    }

    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Reloads from SQLite if another process committed updates since the last load.
    pub fn refresh_if_changed(&mut self) -> Result<bool> {
        if self.last_check.elapsed() < RELOAD_CHECK_INTERVAL {
            return Ok(false);
        }
        self.last_check = Instant::now();
        let version = self.store.data_version()?;
        if version == self.data_version {
            return Ok(false);
        }
        self.load_all()?;
        self.data_version = version;
        Ok(true)
    }

    fn load_all(&mut self) -> Result<()> {
        self.sessions = self.store.load_sessions()?;
        let mut path_to_idx: HashMap<&str, usize> = HashMap::with_capacity(self.sessions.len());
        for (idx, session) in self.sessions.iter().enumerate() {
            path_to_idx.insert(session.source_path.as_str(), idx);
        }

        let stored = self.store.load_messages()?;
        let dims = self.store.embed_dims()?.unwrap_or(0);
        let expected_bytes = dims * 2;

        self.messages.clear();
        self.messages.reserve(stored.len());
        self.vec_msg_indices.clear();
        self.vec_bytes.clear();
        self.vec_dims = dims;

        for StoredMessage {
            source_path,
            ordinal,
            text,
            vec,
            ..
        } in stored
        {
            let Some(&session_idx) = path_to_idx.get(source_path.as_str()) else {
                continue;
            };
            let msg_idx = self.messages.len();
            let text_lower = text.to_lowercase();
            self.messages.push(IndexedMessage {
                session_idx,
                ordinal,
                text,
                text_lower,
            });
            if dims > 0 {
                if let Some(bytes) = vec {
                    if bytes.len() == expected_bytes {
                        self.vec_msg_indices.push(msg_idx);
                        self.vec_bytes.extend_from_slice(&bytes);
                    }
                }
            }
        }
        Ok(())
    }

    fn query_vector(&mut self, embedder: &mut dyn Embedder, query: &str) -> Result<Vec<f32>> {
        if !matches!(&self.last_query, Some((text, _)) if text == query) {
            let raw = embedder
                .embed_batch(&[query_input(query)])
                .context("embed session query")?
                .pop()
                .ok_or_else(|| anyhow!("embedder returned no query vector"))?;
            self.last_query = Some((query.to_string(), raw));
        }
        let raw = self
            .last_query
            .as_ref()
            .map(|(_, v)| v.as_slice())
            .unwrap_or_default();
        Ok(truncate_and_normalize(raw, self.vec_dims))
    }

    /// Searches sessions using instant text/fuzzy matching and (when `embedder` is `Some`
    /// and vectors are stored) blends semantic similarity.
    pub fn search(
        &mut self,
        options: &SessionSearchOptions,
        embedder: Option<&mut dyn Embedder>,
    ) -> Result<Vec<SessionHit>> {
        self.refresh_if_changed()?;
        if options.limit == 0 || self.sessions.is_empty() {
            return Ok(Vec::new());
        }

        let query = options.query.trim();
        if query.is_empty() {
            return Ok(self.recent_sessions(options));
        }

        let allowed: Vec<bool> = self
            .sessions
            .iter()
            .map(|s| session_matches_filters(s, options))
            .collect();

        // 1. Text + fuzzy matching across all user messages.
        let text_best = self.score_text_matches(query, &allowed);

        // 2. Semantic matching if vectors exist and an embedder was provided.
        let sem_best: Vec<Option<(f32, usize)>> = match embedder {
            Some(emb) if self.has_vectors() => {
                let qvec = self.query_vector(emb, query)?;
                self.score_semantic_matches(&qvec, &allowed)
            }
            _ => vec![None; self.sessions.len()],
        };

        // 3. Fuse text + semantic per session.
        let mut hits = Vec::new();
        for (session_idx, session) in self.sessions.iter().enumerate() {
            if !allowed[session_idx] {
                continue;
            }
            let text_hit = text_best[session_idx];
            let sem_hit = sem_best[session_idx];

            let (score, msg_idx, match_kind) = match (text_hit, sem_hit) {
                (Some((t_score, t_msg)), Some((s_score, s_msg))) if s_score > 0.0 => {
                    let combined = 0.65 * t_score + 0.55 * s_score;
                    let chosen_msg = if t_score >= 0.75 || t_score >= s_score {
                        t_msg
                    } else {
                        s_msg
                    };
                    (combined, chosen_msg, SessionMatchKind::Hybrid)
                }
                (Some((t_score, t_msg)), _) => (t_score, t_msg, SessionMatchKind::Text),
                (None, Some((s_score, s_msg))) if s_score >= MIN_SEMANTIC_ONLY_SCORE => {
                    (s_score, s_msg, SessionMatchKind::Semantic)
                }
                _ => continue,
            };

            let msg = &self.messages[msg_idx];
            hits.push(build_hit(session, msg, score, match_kind));
        }

        sort_session_hits(&mut hits, options.sort, options.reverse);
        hits.truncate(options.limit);
        Ok(hits)
    }

    fn recent_sessions(&self, options: &SessionSearchOptions) -> Vec<SessionHit> {
        // Pick the first user message of each session as its preview snippet.
        let mut first_msg: Vec<Option<usize>> = vec![None; self.sessions.len()];
        for (idx, msg) in self.messages.iter().enumerate() {
            let slot = &mut first_msg[msg.session_idx];
            if slot.is_none() {
                *slot = Some(idx);
            }
        }

        let mut hits = Vec::new();
        for (session_idx, session) in self.sessions.iter().enumerate() {
            if !session_matches_filters(session, options) {
                continue;
            }
            let snippet = first_msg[session_idx]
                .map(|i| self.messages[i].text.clone())
                .unwrap_or_default();
            hits.push(SessionHit {
                agent: session.agent,
                session_id: session.session_id.clone(),
                source_path: session.source_path.clone(),
                cwd: session.cwd.clone(),
                project_name: session.project_name.clone(),
                updated_at: session.updated_at,
                message_count: session.message_count,
                matched_message: snippet,
                matched_ordinal: 0,
                score: 0.0,
                match_kind: SessionMatchKind::Recent,
                resume_command: session.agent.resume_command(&session.session_id),
            });
        }

        let effective_sort = if options.sort == SortField::Relevance {
            SortField::Modified
        } else {
            options.sort
        };
        let effective_reverse = if options.sort == SortField::Relevance {
            true
        } else {
            options.reverse
        };
        sort_session_hits(&mut hits, effective_sort, effective_reverse);
        hits.truncate(options.limit);
        hits
    }

    fn score_text_matches(&self, query: &str, allowed: &[bool]) -> Vec<Option<(f32, usize)>> {
        let query_lower = query.to_lowercase();
        let tokens: Vec<&str> = query_lower.split_whitespace().collect();
        if tokens.is_empty() {
            return vec![None; self.sessions.len()];
        }

        let mut best: Vec<Option<(f32, usize)>> = vec![None; self.sessions.len()];
        let mut session_token_hits: Vec<(u64, Option<usize>)> =
            vec![(0u64, None); self.sessions.len()];
        let token_mask_all = if tokens.len() <= 64 {
            if tokens.len() == 64 {
                u64::MAX
            } else {
                (1u64 << tokens.len()) - 1
            }
        } else {
            u64::MAX
        };

        // Pre-seed token hits from project_name / cwd / agent so queries like "locator preview"
        // match a session in the `locator` project where the user asked about "preview".
        for (s_idx, session) in self.sessions.iter().enumerate() {
            if !allowed[s_idx] {
                continue;
            }
            let meta_lower = format!(
                "{} {} {}",
                session.agent.as_str(),
                session.project_name.to_lowercase(),
                session.cwd.as_deref().unwrap_or("").to_lowercase()
            );
            let mut mask = 0u64;
            for (t_idx, tok) in tokens.iter().take(64).enumerate() {
                if meta_lower.contains(tok) {
                    mask |= 1u64 << t_idx;
                }
            }
            session_token_hits[s_idx].0 = mask;
        }

        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut needle_buf = Vec::new();
        let mut hay_buf = Vec::new();
        let fuzzy_needle = query_lower.replace(' ', "");
        let can_fuzzy = fuzzy_needle.chars().count() >= 3 && tokens.len() <= 2;

        for (msg_idx, msg) in self.messages.iter().enumerate() {
            if !allowed[msg.session_idx] {
                continue;
            }
            let hay = msg.text_lower.as_str();
            let mut score: Option<f32> = None;

            if hay.contains(&query_lower) {
                // Exact phrase match: 0.95..1.0 (shorter focused prompts get a slight boost).
                let focus_bonus =
                    0.05 * (query_lower.len() as f32 / hay.len().max(1) as f32).min(1.0);
                score = Some(0.95 + focus_bonus);
            } else if tokens.len() > 1 && tokens.iter().all(|tok| hay.contains(tok)) {
                // All tokens present in this single user message.
                let matched_len: usize = tokens.iter().map(|t| t.len()).sum();
                let density = (matched_len as f32 / hay.len().max(1) as f32).min(1.0);
                score = Some(0.80 + 0.12 * density);
            } else {
                // Track cross-message / metadata token coverage for multi-word queries.
                if tokens.len() > 1 {
                    let mut msg_mask = 0u64;
                    for (t_idx, tok) in tokens.iter().take(64).enumerate() {
                        if hay.contains(tok) {
                            msg_mask |= 1u64 << t_idx;
                        }
                    }
                    if msg_mask != 0 {
                        let entry = &mut session_token_hits[msg.session_idx];
                        entry.0 |= msg_mask;
                        if entry.1.is_none() {
                            entry.1 = Some(msg_idx);
                        }
                    }
                }
                // Fuzzy fallback for single/short queries (e.g. typo or abbreviation).
                if can_fuzzy && hay.len() <= 2000 {
                    let needle_u = Utf32Str::new(&fuzzy_needle, &mut needle_buf);
                    let hay_u = Utf32Str::new(hay, &mut hay_buf);
                    if let Some(raw) = matcher.fuzzy_match(hay_u, needle_u) {
                        let min_threshold = (fuzzy_needle.len() as u32).saturating_mul(14).max(40);
                        if u32::from(raw) >= min_threshold {
                            let norm = ((raw as f32) / (fuzzy_needle.len().max(1) as f32 * 32.0))
                                .clamp(0.0, 1.0);
                            score = Some(0.35 + 0.25 * norm);
                        }
                    }
                }
            }

            if let Some(s) = score {
                let slot = &mut best[msg.session_idx];
                if slot.is_none_or(|(prev, _)| s > prev) {
                    *slot = Some((s, msg_idx));
                }
            }
        }

        // Apply cross-session / project+prompt token matches when all tokens were covered.
        if tokens.len() > 1 && tokens.len() <= 64 {
            for (s_idx, (mask, first_msg)) in session_token_hits.into_iter().enumerate() {
                if best[s_idx].is_some() || mask != token_mask_all {
                    continue;
                }
                let msg_idx =
                    first_msg.or_else(|| self.messages.iter().position(|m| m.session_idx == s_idx));
                if let Some(m_idx) = msg_idx {
                    best[s_idx] = Some((0.68, m_idx));
                }
            }
        }

        best
    }

    fn score_semantic_matches(&self, query: &[f32], allowed: &[bool]) -> Vec<Option<(f32, usize)>> {
        if self.vec_msg_indices.is_empty() || query.len() != self.vec_dims {
            return vec![None; self.sessions.len()];
        }
        let bytes_per = self.vec_dims * 2;
        let count = self.vec_msg_indices.len();
        let mut scores = vec![0.0f32; count];

        let workers = std::thread::available_parallelism()
            .map(|c| c.get())
            .unwrap_or(1)
            .clamp(1, MAX_SEARCH_WORKERS);
        let per_worker = count.div_ceil(workers);
        std::thread::scope(|scope| {
            for (worker, out) in scores.chunks_mut(per_worker).enumerate() {
                let start = worker * per_worker * bytes_per;
                let vecs = &self.vec_bytes[start..];
                scope.spawn(move || {
                    for (slot, vec) in out.iter_mut().zip(vecs.chunks_exact(bytes_per)) {
                        *slot = dot_f16(query, vec);
                    }
                });
            }
        });

        let mut best: Vec<Option<(f32, usize)>> = vec![None; self.sessions.len()];
        for (&msg_idx, score) in self.vec_msg_indices.iter().zip(scores) {
            let s_idx = self.messages[msg_idx].session_idx;
            if !allowed[s_idx] {
                continue;
            }
            let slot = &mut best[s_idx];
            if slot.is_none_or(|(prev, _)| score > prev) {
                *slot = Some((score, msg_idx));
            }
        }
        best
    }
}

fn session_matches_filters(session: &SessionRecord, options: &SessionSearchOptions) -> bool {
    if let Some(agent) = options.agent {
        if session.agent != agent {
            return false;
        }
    }
    if let Some(after) = options.modified_after {
        match session.updated_at {
            Some(ts) if ts >= after => {}
            _ => return false,
        }
    }
    if let Some(before) = options.modified_before {
        match session.updated_at {
            Some(ts) if ts <= before => {}
            _ => return false,
        }
    }
    true
}

fn build_hit(
    session: &SessionRecord,
    msg: &IndexedMessage,
    score: f32,
    match_kind: SessionMatchKind,
) -> SessionHit {
    SessionHit {
        agent: session.agent,
        session_id: session.session_id.clone(),
        source_path: session.source_path.clone(),
        cwd: session.cwd.clone(),
        project_name: session.project_name.clone(),
        updated_at: session.updated_at,
        message_count: session.message_count,
        matched_message: msg.text.clone(),
        matched_ordinal: msg.ordinal,
        score,
        match_kind,
        resume_command: session.agent.resume_command(&session.session_id),
    }
}

fn sort_session_hits(hits: &mut [SessionHit], sort: SortField, reverse: bool) {
    hits.sort_by(|a, b| {
        let ord = match sort {
            SortField::Relevance => b
                .score
                .partial_cmp(&a.score)
                .unwrap_or(Ordering::Equal)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.source_path.cmp(&b.source_path)),
            SortField::Modified | SortField::Created => a
                .updated_at
                .cmp(&b.updated_at)
                .then_with(|| a.source_path.cmp(&b.source_path)),
            SortField::Name => a
                .project_name
                .to_lowercase()
                .cmp(&b.project_name.to_lowercase())
                .then_with(|| b.updated_at.cmp(&a.updated_at)),
            SortField::Path => a
                .cwd
                .as_deref()
                .unwrap_or(&a.source_path)
                .cmp(b.cwd.as_deref().unwrap_or(&b.source_path)),
            SortField::Kind => a
                .agent
                .as_str()
                .cmp(b.agent.as_str())
                .then_with(|| b.updated_at.cmp(&a.updated_at)),
            SortField::Size => a
                .message_count
                .cmp(&b.message_count)
                .then_with(|| b.updated_at.cmp(&a.updated_at)),
        };
        if reverse {
            ord.reverse()
        } else {
            ord
        }
    });
}

/// One-shot session query for `lctr find --mode sessions`.
/// Syncs changed session files incrementally, uses semantic vectors automatically
/// when present and the embedding model is installed, and falls back to instant text search.
pub fn query_sessions(options: &SessionSearchOptions) -> Result<Vec<SessionHit>> {
    let db_path = default_sessions_db_path()?;
    let roots = SessionRoots::default_roots();
    query_sessions_at(&db_path, &roots, options)
}

/// One-shot session query against an explicit `db_path` and `roots` (used by tests and CLI).
pub fn query_sessions_at(
    db_path: &Path,
    roots: &SessionRoots,
    options: &SessionSearchOptions,
) -> Result<Vec<SessionHit>> {
    let mut searcher = SessionSearcher::open_and_sync(db_path, roots)?;
    if searcher.has_vectors() && !options.query.trim().is_empty() {
        if let Ok(config) = embedder_config_for_search() {
            return with_embedder(&config, |embedder| searcher.search(options, Some(embedder)));
        }
    }
    searcher.search(options, None)
}
