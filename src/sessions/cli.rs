//! CLI handlers for `lctr sessions scan`, `lctr sessions status`, and `lctr sessions clear`.

use std::io::{self, IsTerminal};
use std::path::Path;

use anyhow::Result;
use indicatif::{ProgressBar, ProgressStyle};

use super::parse::SessionRoots;
use super::store::{
    default_sessions_db_path, sync_sessions, EmbedSessionsSummary, SessionStore, SyncSummary,
};
use super::AgentKind;
use crate::config::Config;
use crate::embed::model::{self, DownloadProgress};
use crate::embed::pipeline::MODEL_ID;
use crate::embed::runtime::{fake_from_env, with_embedder, EmbedderConfig};

/// Runs `lctr sessions scan [--em] [--agent <agent>]`.
pub fn run_sessions_scan(em: bool, agent: Option<AgentKind>) -> Result<()> {
    let db_path = default_sessions_db_path()?;
    let roots = SessionRoots::default_roots();
    let (sync, embed) = run_sessions_scan_at(&db_path, &roots, em, agent)?;

    println!(
        "sessions synced: {} updated, {} unchanged, {} pruned ({} sessions, {} user messages)",
        sync.updated, sync.unchanged, sync.pruned, sync.total_sessions, sync.total_messages
    );

    if let Some(embed) = embed {
        if embed.cleared_for_model_change {
            println!("previous session embeddings cleared after model/dims change");
        }
        println!(
            "sessions embedded: {} newly embedded, {} already embedded ({} total user messages)",
            embed.embedded, embed.already_embedded, embed.total_messages
        );
    }

    Ok(())
}

/// Core implementation of `lctr sessions scan`, parameterized by paths for testing.
pub fn run_sessions_scan_at(
    db_path: &Path,
    roots: &SessionRoots,
    em: bool,
    agent: Option<AgentKind>,
) -> Result<(SyncSummary, Option<EmbedSessionsSummary>)> {
    let mut store = SessionStore::open(db_path)?;
    let sync = sync_sessions(&mut store, roots, agent)?;

    if !em {
        return Ok((sync, None));
    }

    let config = Config::load();
    let dims = usize::from(config.embed_dims);
    let fake = fake_from_env();
    let embedder_cfg = if fake {
        EmbedderConfig {
            text_model: None,
            vision_model: None,
            fake: true,
        }
    } else {
        let text_model = ensure_text_model_with_progress()?;
        EmbedderConfig {
            text_model: Some(text_model),
            vision_model: None,
            fake: false,
        }
    };

    let interactive = io::stderr().is_terminal();
    let bar = if interactive {
        let pb = ProgressBar::new(0);
        pb.set_style(
            ProgressStyle::with_template(
                "embedding sessions {bar:28.cyan/dim} {pos}/{len} ({eta})",
            )
            .unwrap_or_else(|_| ProgressStyle::default_bar()),
        );
        Some(pb)
    } else {
        None
    };

    let summary = with_embedder(&embedder_cfg, |embedder| {
        store.embed_pending_messages(embedder, MODEL_ID, dims, agent, |done, total| {
            if let Some(ref pb) = bar {
                pb.set_length(total as u64);
                pb.set_position(done as u64);
            }
        })
    })?;

    if let Some(pb) = bar {
        pb.finish_and_clear();
    }

    Ok((sync, Some(summary)))
}

fn ensure_text_model_with_progress() -> Result<std::path::PathBuf> {
    let mut bar: Option<ProgressBar> = None;
    let interactive = io::stderr().is_terminal();
    let path = model::ensure_text_model(&mut |progress: DownloadProgress| {
        if !interactive {
            return;
        }
        let pb = bar.get_or_insert_with(|| {
            let pb = ProgressBar::new(progress.total);
            pb.set_style(
                ProgressStyle::with_template(
                    "downloading text model {bar:28.cyan/dim} {bytes}/{total_bytes}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar()),
            );
            pb
        });
        pb.set_length(progress.total);
        pb.set_position(progress.downloaded);
    })?;
    if let Some(pb) = bar {
        pb.finish_and_clear();
    }
    Ok(path)
}

/// Formats a human-readable status report for `lctr sessions status`.
pub fn sessions_status_report() -> Result<String> {
    let db_path = default_sessions_db_path()?;
    sessions_status_report_at(&db_path)
}

pub fn sessions_status_report_at(db_path: &Path) -> Result<String> {
    let Some(store) = SessionStore::open_readonly(db_path)? else {
        return Ok(format!(
            "sessions index: not created yet ({})\nrun `lctr sessions scan` (or `lctr sessions scan --em` for semantic search)\n",
            db_path.display()
        ));
    };
    let stats = store.stats()?;
    let mut out = String::new();
    out.push_str(&format!(
        "sessions index: {} ({} bytes)\n",
        stats.db_path.display(),
        stats.db_bytes
    ));
    out.push_str(&format!(
        "indexed: {} sessions, {} user messages\n",
        stats.total_sessions, stats.total_messages
    ));
    if stats.embedded_messages > 0 {
        out.push_str(&format!(
            "embedded: {}/{} user messages ({}, {}d)\n",
            stats.embedded_messages,
            stats.total_messages,
            stats.embed_model.as_deref().unwrap_or("unknown"),
            stats.embed_dims.unwrap_or(0)
        ));
    } else {
        out.push_str("embedded: 0 (run `lctr sessions scan --em` for semantic search)\n");
    }
    for (agent, sessions, messages) in &stats.per_agent {
        out.push_str(&format!(
            "  {:<12} {:>5} sessions, {:>6} user messages\n",
            agent.display_name(),
            sessions,
            messages
        ));
    }
    Ok(out)
}

/// Deletes `sessions.sqlite` (and `-wal`/`-shm` side files).
pub fn clear_sessions() -> Result<u64> {
    let db_path = default_sessions_db_path()?;
    crate::db::delete_index_files(&db_path)
}
