//! Preview formatter for coding agent sessions shown in the TUI preview pane.

use std::path::Path;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::store::{default_sessions_db_path, SessionRecord, SessionStore};
use super::{SessionHit, UserMessage};
use crate::preview::Preview;
use crate::tui::theme::{Theme, ThemeName};

/// Renders a session preview (`Preview::Info`) from the stored user messages in
/// `sessions.sqlite`, highlighting the matched user prompt when present.
pub fn format_session_preview(
    hit: &SessionHit,
    db_path: Option<&Path>,
    max_lines: usize,
) -> Preview {
    let resolved = db_path
        .map(Path::to_path_buf)
        .or_else(|| default_sessions_db_path().ok());
    let (record, messages) = resolved
        .and_then(|p| SessionStore::open_readonly(&p).ok().flatten())
        .map(|store| {
            let rec = store.session_by_path(&hit.source_path).ok().flatten();
            let msgs = store
                .messages_for_session(&hit.source_path)
                .unwrap_or_default();
            (rec, msgs)
        })
        .unwrap_or((None, Vec::new()));

    let lines = render_session_preview_lines(
        hit,
        record.as_ref(),
        &messages,
        &Theme::from_name(ThemeName::Default),
        max_lines,
    );
    Preview::Info(lines)
}

/// Builds styled ratatui `Line`s for a session preview (metadata header + resume command
/// + user messages with the matched prompt marked).
pub fn render_session_preview_lines(
    hit: &SessionHit,
    record: Option<&SessionRecord>,
    messages: &[UserMessage],
    theme: &Theme,
    max_lines: usize,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let muted = Style::default().fg(theme.muted);
    let accent = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let text = Style::default().fg(theme.text);
    let ok = Style::default().fg(theme.ok);
    let warn = Style::default().fg(theme.warn);

    lines.push(Line::from(vec![
        Span::styled(hit.agent.display_name().to_string(), accent),
        Span::styled("  \u{b7}  ", muted),
        Span::styled(hit.project_name.clone(), text.add_modifier(Modifier::BOLD)),
    ]));

    if let Some(cwd) = hit.cwd.as_deref() {
        lines.push(Line::from(vec![
            Span::styled("dir     ", muted),
            Span::styled(cwd.to_string(), text),
        ]));
    }

    lines.push(Line::from(vec![
        Span::styled("session ", muted),
        Span::styled(hit.session_id.clone(), muted),
    ]));

    let updated = hit
        .updated_at
        .or_else(|| record.and_then(|r| r.updated_at))
        .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "unknown".to_string());
    lines.push(Line::from(vec![
        Span::styled("updated ", muted),
        Span::styled(updated, ok),
        Span::styled(format!("  ({} prompts)", hit.message_count), muted),
    ]));

    lines.push(Line::from(vec![
        Span::styled("resume  ", muted),
        Span::styled(hit.resume_command.clone(), warn),
    ]));

    lines.push(Line::from(Span::styled("\u{2500}".repeat(40), muted)));

    if messages.is_empty() {
        if !hit.matched_message.is_empty() {
            lines.push(Line::from(Span::styled(hit.matched_message.clone(), text)));
        } else {
            lines.push(Line::from(Span::styled("(no user messages)", muted)));
        }
        lines.truncate(max_lines);
        return lines;
    }

    // Show messages starting near the matched prompt if it's deep in a long session,
    // while keeping context.
    let start_idx = messages
        .iter()
        .position(|m| m.ordinal == hit.matched_ordinal)
        .map(|pos| pos.saturating_sub(1))
        .unwrap_or(0);

    if start_idx > 0 {
        lines.push(Line::from(Span::styled(
            format!("... ({start_idx} earlier prompts)"),
            muted,
        )));
    }

    for msg in &messages[start_idx..] {
        if lines.len() >= max_lines {
            break;
        }
        let is_match = msg.ordinal == hit.matched_ordinal && hit.score > 0.0;
        let marker = if is_match { "\u{25b8} " } else { "  " };
        let ts_label = msg
            .timestamp
            .map(|t| format!(" {}", t.format("%H:%M")))
            .unwrap_or_default();
        let header_style = if is_match { accent } else { muted };
        lines.push(Line::from(vec![Span::styled(
            format!("{marker}#{}{ts_label}", msg.ordinal + 1),
            header_style,
        )]));

        let body_style = if is_match {
            text.add_modifier(Modifier::BOLD)
        } else {
            text
        };
        for raw_line in msg.text.lines().take(12) {
            if lines.len() >= max_lines {
                break;
            }
            lines.push(Line::from(Span::styled(
                format!("  {raw_line}"),
                body_style,
            )));
        }
        if msg.text.lines().count() > 12 && lines.len() < max_lines {
            lines.push(Line::from(Span::styled("  ...", muted)));
        }
        if lines.len() < max_lines {
            lines.push(Line::from(""));
        }
    }

    lines.truncate(max_lines);
    lines
}
