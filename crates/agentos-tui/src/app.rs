//! The event-driven application loop (model-update-view).
//!
//! One loop owns [`AppState`]; input, runtime events, approvals and the
//! tick are all messages. The render path never performs model calls or
//! tool executions (see `docs/architecture/tui.md`).

use std::time::Duration;

use crossterm::event::{Event as CEvent, EventStream, KeyCode, KeyEvent, KeyModifiers};
use futures::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use tokio_util::sync::CancellationToken;

use crate::bridge::{Bridge, TuiContext, normalize_model_spec};
use crate::commands::{parse_command, validate_command};
use crate::events::{ApprovalAnswer, RUNTIME_CHANNEL_CAPACITY, UiEvent};
use crate::model_picker::ModelCatalog;
use crate::picker::{Picker, Row};
use crate::prefs::{TuiPrefs, load_prefs, save_theme};
use crate::render;
use crate::state::{AppState, Modal, PermissionRows, RunPhase};
use crate::terminal::agentos_terminal;
use crate::theme::{RealEnv, ThemeId, Tone, resolve_color_support};
use crate::transcript::{BlockKind, RunOutcome, ToolBlock, ToolKind, ToolStatus, UsageView};
use crate::util::{parse_session_id, relative_ms};

const TICK_MS: u64 = 120;
const FLASH_TTL: Duration = Duration::from_secs(6);

/// Placeholder for a consumed approval reply.
fn unused_reply() -> tokio::sync::oneshot::Sender<ApprovalAnswer> {
    let (tx, _rx) = tokio::sync::oneshot::channel();
    tx
}

/// Runs the interactive TUI until the user exits. Returns `true` when the
/// user asked to fall back to the legacy REPL (`/repl`).
pub async fn run(ctx: TuiContext, shutdown: CancellationToken) -> anyhow::Result<bool> {
    let depth = resolve_color_support(&RealEnv);
    let mut prefs = load_prefs(&ctx.workspace);
    let theme_id = prefs
        .theme
        .as_deref()
        .and_then(ThemeId::parse_named)
        .or_else(|| ctx.config_theme.as_deref().and_then(ThemeId::parse_named))
        .unwrap_or(ThemeId::OpenCodeDark);
    // agentos.jsonc `[tui]` section sits beneath the tui.jsonc files.
    prefs = prefs
        .overlay(TuiPrefs::from_section(ctx.config_tui.as_ref()))
        .with_defaults();

    // Channels: runtime events + approvals + input.
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<UiEvent>(RUNTIME_CHANNEL_CAPACITY);
    let (bridge, mut approval_rx) = Bridge::new(ctx, event_tx.clone());

    let mut state = AppState::new(
        theme_id,
        prefs,
        bridge.workspace().to_path_buf(),
        bridge.agent_name().to_owned(),
        bridge.initial_model(),
    );
    state.theme = crate::theme::Theme::resolve(theme_id, depth);
    state.bridge = Some(bridge.clone());
    state.model_catalog = Some(ModelCatalog::from_providers(bridge.providers()));
    state.tool_summaries = bridge.tool_summaries().to_vec();
    state.agent_identities = bridge.agent_identities().to_vec();
    bridge.set_initial_session().await;
    if let Some(session) = bridge.current_session().await {
        state.status.session_id = Some(session.to_string());
    }
    bridge.refresh_git_branch();
    bridge.refresh_file_mentions();
    bridge.list_sessions().await; // sidebar data
    // Warm the agent build in the background (task never blocks UI).
    let warm_bridge = bridge.clone();
    tokio::spawn(async move { crate::bridge::warm_agent(&warm_bridge).await });

    let _guard = agentos_terminal()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    terminal.clear()?;

    let (input_tx, mut input_rx) =
        tokio::sync::mpsc::channel::<CEvent>(crate::events::INPUT_CHANNEL_CAPACITY);
    let input_task = tokio::spawn(input_loop(input_tx, shutdown.clone()));

    let signal_task = tokio::spawn(shutdown_signals(event_tx.clone(), shutdown.clone()));

    let mut tick = tokio::time::interval(Duration::from_millis(TICK_MS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut dirty = true;
    let mut fallback_repl = false;
    loop {
        if dirty {
            terminal.draw(|frame| render::render(frame, &mut state))?;
            dirty = false;
        }

        tokio::select! {
            maybe_event = input_rx.recv() => {
                match maybe_event {
                    Some(event) => dirty |= handle_input(&mut state, event).await,
                    None => break,
                }
            }
            approval = approval_rx.recv() => {
                if let Some(prompt) = approval {
                    state.phase = RunPhase::WaitingForApproval;
                    let rows = PermissionRows::from_request(&prompt, &state.workspace.display().to_string());
                    state.modal = Some(Modal::Permission { prompt, rows, cursor: 0 });
                    dirty = true;
                }
            }
            message = event_rx.recv() => {
                match message {
                    Some(event) => dirty |= handle_event(&mut state, event).await,
                    None => break,
                }
            }
            _ = tick.tick() => {
                if state.phase.is_active() && state.animate {
                    state.spinner_index = state.spinner_index.wrapping_add(1);
                    dirty = true;
                }
                state.flash_expired(FLASH_TTL);
            }
        }

        if state.should_exit {
            fallback_repl = state.fallback_repl;
            break;
        }
    }

    input_task.abort();
    signal_task.abort();
    let _ = bridge.cancel_active().await;
    drop(terminal);
    drop(_guard);
    Ok(fallback_repl)
}

/// Background crossterm event pump.
async fn input_loop(tx: tokio::sync::mpsc::Sender<CEvent>, shutdown: CancellationToken) {
    let mut stream = EventStream::new();
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            event = stream.next() => {
                match event {
                    Some(Ok(event)) => {
                        if tx.send(event).await.is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        }
    }
}

/// SIGINT/SIGTERM -> graceful shutdown event.
async fn shutdown_signals(tx: tokio::sync::mpsc::Sender<UiEvent>, _shutdown: CancellationToken) {
    use tokio::signal::unix::SignalKind;
    let mut terminate = match tokio::signal::unix::signal(SignalKind::terminate()) {
        Ok(signal) => signal,
        Err(_) => return,
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            let _ = tx.send(UiEvent::Shutdown).await;
        }
        _ = terminate.recv() => {
            let _ = tx.send(UiEvent::Shutdown).await;
        }
    }
}

// --- input handling ----------------------------------------------------

async fn handle_input(state: &mut AppState, event: CEvent) -> bool {
    match event {
        CEvent::Key(key) if key.kind == crossterm::event::KeyEventKind::Press => {
            handle_key(state, key).await
        }
        CEvent::Resize(_, _) => {
            state.invalidate_layout();
            true
        }
        CEvent::Paste(text) => {
            if state.modal.is_none() {
                apply_paste(state, &text);
            }
            true
        }
        _ => false,
    }
}

async fn handle_key(state: &mut AppState, key: KeyEvent) -> bool {
    if state.modal.is_some() {
        return handle_modal_key(state, key).await;
    }
    match key.code {
        KeyCode::Char('q') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.should_exit = true;
            true
        }
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            handle_ctrl_c(state).await
        }
        KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            open_model_picker(state).await;
            true
        }
        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            open_command_palette(state).await;
            true
        }
        KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::ALT) => {
            toggle_last_tool_detail(state);
            true
        }
        KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            open_session_picker(state).await;
            true
        }
        KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.blocks.clear();
            state.invalidate_layout();
            true
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            scroll(state, 10);
            true
        }
        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            scroll(state, -10);
            true
        }
        KeyCode::PageUp => {
            scroll(state, 20);
            true
        }
        KeyCode::PageDown => {
            scroll(state, -20);
            true
        }
        // Composer editing
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
            state.composer.newline();
            state.suggestions_dismissed = false;
            true
        }
        KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.composer.newline();
            state.suggestions_dismissed = false;
            true
        }
        KeyCode::Enter => {
            // Popup open and the submission target is not already the
            // completed form: Enter selects the highlighted suggestion.
            let text = state.composer.lines().first().cloned().unwrap_or_default();
            if let Some(selected) = state.suggestion_selected().map(|row| row.label) {
                let trimmed = text.trim_end().to_owned();
                if trimmed != selected && trimmed != format!("{selected} ") {
                    state.accept_suggestion();
                    state.suggestions_dismissed = true;
                    return true;
                }
            }
            let text = state.composer.commit_history();
            state.suggestion_cursor = 0;
            state.suggestions_dismissed = false;
            if !text.is_empty() {
                handle_submit(state, &text).await;
            }
            true
        }
        KeyCode::Tab => {
            state.accept_suggestion();
            true
        }
        KeyCode::Esc if state.suggestion_popup_visible() => {
            state.suggestions_dismissed = true;
            true
        }
        KeyCode::Up if state.suggestion_popup_visible() => {
            state.move_suggestion_cursor(false);
            true
        }
        KeyCode::Down if state.suggestion_popup_visible() => {
            state.move_suggestion_cursor(true);
            true
        }
        KeyCode::Up if state.composer.is_multiline() => {
            state.composer.move_up();
            true
        }
        KeyCode::Up => {
            state.composer.history_prev();
            true
        }
        KeyCode::Down if state.composer.is_multiline() => {
            state.composer.move_down();
            true
        }
        KeyCode::Down => {
            state.composer.history_next();
            true
        }
        KeyCode::Left if key.modifiers.contains(KeyModifiers::ALT) => {
            state.composer.move_word_left();
            true
        }
        KeyCode::Right if key.modifiers.contains(KeyModifiers::ALT) => {
            state.composer.move_word_right();
            true
        }
        KeyCode::Left => {
            state.composer.move_left();
            true
        }
        KeyCode::Right => {
            state.composer.move_right();
            true
        }
        KeyCode::Home => {
            state.composer.move_home();
            true
        }
        KeyCode::End => {
            state.composer.move_end();
            true
        }
        KeyCode::Backspace => {
            state.composer.backspace();
            state.suggestions_dismissed = false;
            true
        }
        KeyCode::Delete => {
            state.composer.delete();
            state.suggestions_dismissed = false;
            true
        }
        KeyCode::Char(ch) => {
            state.composer.insert(&ch.to_string());
            state.suggestions_dismissed = false;
            if ch == '@' {
                if let Some(bridge) = state.bridge.as_ref() {
                    bridge.refresh_file_mentions();
                }
            }
            true
        }
        _ => false,
    }
}

fn scroll(state: &mut AppState, lines: isize) {
    let current = state.scroll_from_tail.unwrap_or(0) as isize;
    let next = (current + lines).max(0);
    state.scroll_from_tail = Some(next as u16);
}

/// Bracketed paste: insert the payload verbatim into the composer. The
/// editor's line splitter turns `\n` into soft lines instead of submits,
/// so a multiline paste can never fire the `KeyCode::Enter` path.
fn apply_paste(state: &mut AppState, text: &str) {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    state.composer.insert(&normalized);
    if normalized.contains('@') {
        if let Some(bridge) = state.bridge.as_ref() {
            bridge.refresh_file_mentions();
        }
    }
    state.suggestions_dismissed = false;
}

/// Ctrl+C: cancel the active run; when idle, exit on the second press.
async fn handle_ctrl_c(state: &mut AppState) -> bool {
    if let Some(bridge) = state.bridge.as_ref() {
        if bridge.run_active().await && bridge.cancel_active().await {
            state.phase = RunPhase::Idle;
            state.stop_running_tools();
            state.finalize_last_assistant();
            state.push_block(BlockKind::RunResult {
                outcome: RunOutcome::Cancelled,
                usage: None,
                turns: state.status.turn.unwrap_or(0),
            });
            state.flash(Tone::Info, "run cancelled");
            return true;
        }
    }
    if state.composer.is_empty() {
        state.should_exit = true;
    } else {
        state.flash(Tone::Info, "press Ctrl+C again (with empty prompt) to exit");
    }
    true
}

// --- submit / commands -------------------------------------------------

async fn handle_submit(state: &mut AppState, raw: &str) {
    if let Some((name, args)) = parse_command(raw) {
        if let Err(message) = validate_command(&name, &args) {
            state.push_block(BlockKind::Notice {
                tone: Tone::Error,
                text: message,
            });
            return;
        }
        match dispatch_command(state, &name, &args).await {
            Ok(()) => {}
            Err(message) => state.push_block(BlockKind::Notice {
                tone: Tone::Error,
                text: message,
            }),
        }
        return;
    }
    if state.status.model.is_none() {
        state.push_block(BlockKind::Notice {
            tone: Tone::Warning,
            text: "no model selected — open /model to choose one".to_owned(),
        });
        open_model_picker(state).await;
        return;
    }
    let Some(bridge) = state.bridge.clone() else {
        return;
    };
    state.push_block(BlockKind::User {
        text: raw.to_owned(),
    });
    state.phase = RunPhase::PreparingContext;
    state.phase_started = std::time::Instant::now();
    state.status.running_tasks += 1;
    match bridge.submit_prompt(raw).await {
        Ok(()) => {
            state.phase = RunPhase::WaitingForModel;
        }
        Err(error) => {
            state.push_block(BlockKind::Notice {
                tone: Tone::Error,
                text: error,
            });
            state.escape_phase();
            state.status.running_tasks = state.status.running_tasks.saturating_sub(1);
        }
    }
}

/// Executes a slash command; `Err` carries a user-facing message.
async fn dispatch_command(state: &mut AppState, name: &str, args: &str) -> Result<(), String> {
    match name {
        "exit" | "quit" => {
            state.should_exit = true;
            Ok(())
        }
        "clear" => {
            state.blocks.clear();
            state.invalidate_layout();
            Ok(())
        }
        "help" => {
            state.modal = Some(Modal::Help { scroll: 0 });
            Ok(())
        }
        "tools" => {
            let rows: Vec<Line<'static>> = state
                .tool_summaries
                .iter()
                .map(|(tool, description)| {
                    Line::from(vec![
                        Span::styled(
                            format!("  {tool:<14}"),
                            Style::new().fg(state.theme.tokens.primary),
                        ),
                        Span::styled(
                            description.clone(),
                            Style::new().fg(state.theme.tokens.foreground_muted),
                        ),
                    ])
                })
                .collect();
            state.modal = Some(Modal::ToolsList { rows, scroll: 0 });
            Ok(())
        }
        "theme" => {
            if args.trim().is_empty() {
                state.modal = Some(Modal::ThemePicker {
                    picker: Picker::new(crate::render::modals::theme_rows(Some(state.theme.id))),
                });
            } else {
                apply_theme_by_name(state, args.trim()).await;
            }
            Ok(())
        }
        "status" => {
            state.push_block(BlockKind::Notice {
                tone: Tone::Info,
                text: format!(
                    "workspace {} · model {} · session {} · tokens {}",
                    state.workspace.display(),
                    state.model_label(),
                    state
                        .status
                        .session_id
                        .clone()
                        .unwrap_or_else(|| "none".into()),
                    if state.status.usage.total() > 0 {
                        state.status.usage.label()
                    } else {
                        "—".into()
                    }
                ),
            });
            Ok(())
        }
        "repl" => {
            state.fallback_repl = true;
            state.should_exit = true;
            Ok(())
        }
        // Everything below reaches the runtime bridge.
        _ => {
            let bridge = state
                .bridge
                .clone()
                .ok_or_else(|| "bridge unavailable".to_owned())?;
            match name {
                "model" => {
                    if args.trim().is_empty() {
                        open_model_picker(state).await;
                    } else {
                        select_model_direct(state, args.trim()).await;
                    }
                    Ok(())
                }
                "session" => {
                    if let Some(session) = state.status.session_id.clone() {
                        state.push_block(BlockKind::Notice {
                            tone: Tone::Info,
                            text: format!("session {session}"),
                        });
                    } else {
                        open_session_picker(state).await;
                    }
                    Ok(())
                }
                "new" => {
                    bridge.reset_session().await;
                    stop_run_for_session_switch(state).await;
                    state.status.session_id = None;
                    state.push_block(BlockKind::Notice {
                        tone: Tone::Success,
                        text: "new session ready".to_owned(),
                    });
                    Ok(())
                }
                "resume" => {
                    open_session_picker(state).await;
                    Ok(())
                }
                "agents" => {
                    open_agent_panel(state).await;
                    Ok(())
                }
                other => Err(format!("unknown command /{other}")),
            }
        }
    }
}

async fn select_model_direct(state: &mut AppState, spec: &str) {
    let Some(bridge) = state.bridge.clone() else {
        return;
    };
    match normalize_model_spec(spec) {
        Ok(clean) => match bridge.select_model(clean).await {
            Ok(model) => {
                state.status.model = Some(model.clone());
                state.push_block(BlockKind::Notice {
                    tone: Tone::Success,
                    text: format!("model set to {model}"),
                });
            }
            Err(e) => state.push_block(BlockKind::Notice {
                tone: Tone::Error,
                text: e,
            }),
        },
        Err(e) => state.push_block(BlockKind::Notice {
            tone: Tone::Error,
            text: e,
        }),
    }
}

async fn apply_theme_by_name(state: &mut AppState, name: &str) {
    match ThemeId::parse_named(name) {
        Some(id) => {
            state.apply_theme(id);
            match save_theme(&state.workspace, id.as_config_name().to_owned()) {
                Ok(_) => state.flash(Tone::Success, format!("theme set to {name}")),
                Err(e) => state.flash(Tone::Warning, format!("theme set (not persisted: {e})")),
            }
        }
        None => {
            let names = ThemeId::all()
                .iter()
                .map(|id| id.as_config_name())
                .collect::<Vec<_>>()
                .join(", ");
            state.push_block(BlockKind::Notice {
                tone: Tone::Error,
                text: format!("unknown theme {name:?}; available: {names}"),
            });
        }
    }
}

// --- modal keys --------------------------------------------------------

async fn handle_modal_key(state: &mut AppState, key: KeyEvent) -> bool {
    let taken = state.modal.take();
    let Some(mut modal) = taken else {
        return false;
    };

    // Permission dialog first: it owns Enter/Esc and must reply exactly
    // once (via the owned oneshot).
    if let Modal::Permission { prompt, cursor, .. } = &mut modal {
        return match key.code {
            KeyCode::Up => {
                *cursor = cursor.saturating_sub(1);
                state.modal = Some(modal);
                true
            }
            KeyCode::Down => {
                *cursor = (*cursor + 1).min(2);
                state.modal = Some(modal);
                true
            }
            KeyCode::Enter => {
                let answer = match *cursor {
                    0 => ApprovalAnswer::AllowOnce,
                    1 => ApprovalAnswer::AllowSession,
                    _ => ApprovalAnswer::Deny,
                };
                let reply = std::mem::replace(&mut prompt.reply, unused_reply());
                let _ = reply.send(answer);
                state.phase = RunPhase::ExecutingTools;
                true
            }
            KeyCode::Esc => {
                let reply = std::mem::replace(&mut prompt.reply, unused_reply());
                let _ = reply.send(ApprovalAnswer::Deny);
                state.phase = RunPhase::ExecutingTools;
                true
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                // Cancel the run from the dialog: deny the pending tool
                // (the dialog closes) and route to the cancel path.
                let reply = std::mem::replace(&mut prompt.reply, unused_reply());
                let _ = reply.send(ApprovalAnswer::Deny);
                state.phase = RunPhase::ExecutingTools;
                return handle_ctrl_c(state).await;
            }
            _ => {
                state.modal = Some(modal);
                false
            }
        };
    }

    match &mut modal {
        Modal::Help { scroll } => match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                *scroll = scroll.saturating_sub(1);
                state.modal = Some(modal);
                true
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::PageDown => {
                *scroll += if key.code == KeyCode::PageDown { 10 } else { 1 };
                state.modal = Some(modal);
                true
            }
            KeyCode::PageUp => {
                *scroll = scroll.saturating_sub(10);
                state.modal = Some(modal);
                true
            }
            KeyCode::Esc | KeyCode::Enter => true, // modal stays closed
            _ => {
                state.modal = Some(modal);
                false
            }
        },
        Modal::ToolsList { scroll, .. } => match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                *scroll = scroll.saturating_sub(1);
                state.modal = Some(modal);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                *scroll += 1;
                state.modal = Some(modal);
                true
            }
            KeyCode::PageDown => {
                *scroll += 10;
                state.modal = Some(modal);
                true
            }
            KeyCode::PageUp => {
                *scroll = scroll.saturating_sub(10);
                state.modal = Some(modal);
                true
            }
            KeyCode::Esc | KeyCode::Enter => true,
            _ => {
                state.modal = Some(modal);
                false
            }
        },
        _ => {
            if matches!(
                modal,
                Modal::ModelPicker { .. }
                    | Modal::CommandPalette { .. }
                    | Modal::ThemePicker { .. }
                    | Modal::SessionPicker { .. }
                    | Modal::AgentPanel { .. }
            ) {
                return handle_picker_modal(state, modal, key).await;
            }
            unreachable!("modal variants covered")
        }
    }
}

/// Picker modals: navigation mutates in place; selection consumes the
/// modal (Enter/Esc close it and route the choice).
async fn handle_picker_modal(state: &mut AppState, mut modal: Modal, key: KeyEvent) -> bool {
    let picker = match &mut modal {
        Modal::ModelPicker { picker, .. }
        | Modal::CommandPalette { picker }
        | Modal::ThemePicker { picker }
        | Modal::SessionPicker { picker }
        | Modal::AgentPanel { picker } => picker,
        _ => unreachable!("picker modals only"),
    };
    match key.code {
        KeyCode::Esc => {
            // Modal discarded.
            true
        }
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.modal = Some(modal);
            return handle_ctrl_c(state).await;
        }
        KeyCode::Up | KeyCode::Char('k') => {
            picker.move_up();
            state.modal = Some(modal);
            true
        }
        KeyCode::Down | KeyCode::Char('j') => {
            picker.move_down();
            state.modal = Some(modal);
            true
        }
        KeyCode::Home => {
            picker.move_first();
            state.modal = Some(modal);
            true
        }
        KeyCode::End => {
            picker.move_last();
            state.modal = Some(modal);
            true
        }
        KeyCode::PageUp => {
            picker.page_up(8);
            state.modal = Some(modal);
            true
        }
        KeyCode::PageDown => {
            picker.page_down(8);
            state.modal = Some(modal);
            true
        }
        KeyCode::Backspace => {
            picker.query_backspace();
            state.modal = Some(modal);
            true
        }
        KeyCode::Enter => {
            let chosen = picker.selected().cloned();
            if let Some(row) = chosen {
                handle_picker_selection(state, row).await;
            }
            true
        }
        KeyCode::Char(_c) if key.modifiers.contains(KeyModifiers::CONTROL) => {
            state.modal = Some(modal);
            false
        }
        KeyCode::Char(c) => {
            picker.query_char(c);
            state.modal = Some(modal);
            true
        }
        _ => {
            state.modal = Some(modal);
            false
        }
    }
}

async fn handle_picker_selection(state: &mut AppState, row: Row) {
    let id = row.id;
    if id.starts_with("note:") || id == "none" || id == "loading" {
        return;
    }
    if id.starts_with("theme:") {
        let name = id.trim_start_matches("theme:").to_owned();
        apply_theme_by_name(state, &name).await;
        return;
    }
    if id.starts_with("session:") {
        let session_id = id.trim_start_matches("session:").to_owned();
        resume_session(state, &session_id).await;
        return;
    }
    if id.starts_with("cmd:") {
        let command = id.trim_start_matches("cmd:").to_owned();
        let _ = dispatch_command(state, &command, "").await;
        return;
    }
    // Otherwise: a model spec (contains '/').
    if id.contains('/') {
        select_model_direct(state, &id).await;
    }
}

async fn resume_session(state: &mut AppState, session_id: &str) {
    let Some(bridge) = state.bridge.clone() else {
        return;
    };
    let Some(store) = bridge.store() else {
        state.push_block(BlockKind::Notice {
            tone: Tone::Error,
            text: "sessions are disabled in configuration".into(),
        });
        return;
    };
    match parse_session_id(session_id) {
        Ok(session) => {
            stop_run_for_session_switch(state).await;
            bridge.set_session(session).await;
            state.status.session_id = Some(session_id.to_owned());
            bridge.list_sessions().await; // keep the sidebar current
            match store.load_messages(session).await {
                Ok(messages) => {
                    state.blocks.clear();
                    state.invalidate_layout();
                    let mut rehydrated = 0usize;
                    for message in messages {
                        let text = message.text();
                        if text.trim().is_empty() {
                            continue;
                        }
                        let block = match message.role {
                            agentos_core::Role::User => BlockKind::User { text },
                            agentos_core::Role::Assistant => BlockKind::Assistant {
                                text,
                                streaming: false,
                            },
                        };
                        state.blocks.push_back(block);
                        rehydrated += 1;
                    }
                    state.invalidate_layout();
                    state.push_block(BlockKind::Notice {
                        tone: Tone::Success,
                        text: format!(
                            "resumed session {} ({rehydrated} messages)",
                            session_id.chars().take(8).collect::<String>()
                        ),
                    });
                }
                Err(e) => state.push_block(BlockKind::Notice {
                    tone: Tone::Error,
                    text: format!("session load failed: {e}"),
                }),
            }
        }
        Err(e) => state.push_block(BlockKind::Notice {
            tone: Tone::Error,
            text: e.to_string(),
        }),
    }
}

/// Stale-guard for switching sessions: the active run belongs to the
/// old session, so cancel it and stop its tool blocks before the new
/// session's view takes over. `RunTaskEnded` for the cancelled run is
/// harmless afterwards (saturating bookkeeping).
async fn stop_run_for_session_switch(state: &mut AppState) {
    if let Some(bridge) = state.bridge.clone() {
        bridge.cancel_active().await;
    }
    state.stop_running_tools();
    state.escape_phase();
}

// --- modal openers -----------------------------------------------------

pub async fn open_model_picker(state: &mut AppState) {
    let catalog = state
        .model_catalog
        .get_or_insert_with(ModelCatalog::default)
        .clone();
    let mut rows = catalog.rows(state.status.model.as_deref());
    if rows.is_empty() && !catalog.is_loading() {
        rows.push(Row::new("loading", "discovering models…"));
    }
    let mut picker = Picker::new(rows);
    if let Some(model) = state.status.model.clone() {
        // Preselect the current model row when present.
        if let Some(pos) = picker.visible().iter().position(|r| r.id == model) {
            picker.page_down(pos);
        }
    }
    state.modal = Some(Modal::ModelPicker {
        picker,
        loading_providers: catalog.loading.clone(),
    });
    if let Some(bridge) = state.bridge.clone() {
        bridge.refresh_catalog().await;
    }
}

pub async fn open_session_picker(state: &mut AppState) {
    // Degraded: no store at all (sessions disabled in configuration) —
    // never show a picker that could only resolve "no saved sessions".
    if let Some(bridge) = state.bridge.as_ref() {
        if bridge.store().is_none() {
            state.push_block(BlockKind::Notice {
                tone: Tone::Warning,
                text: "sessions are disabled in configuration".into(),
            });
            return;
        }
    }
    state.modal = Some(Modal::SessionPicker {
        picker: Picker::new(vec![Row::new("loading", "loading sessions…")]),
    });
    if let Some(bridge) = state.bridge.clone() {
        bridge.list_sessions().await;
    }
}

/// Opens the agent panel: registered identities plus the live delegation
/// history derived from `delegate` tool-call blocks. Runtime events only
/// expose the parent side of a delegation — the panel presents exactly
/// what is observable (identity, task, lifecycle status) instead of
/// fabricating child internals.
pub async fn open_agent_panel(state: &mut AppState) {
    let mut rows: Vec<Row> = state
        .agent_identities
        .iter()
        .map(|name| Row::new(name.clone(), name.clone()).detail("registered identity"))
        .collect();
    if rows.is_empty() {
        rows.push(Row::new("none", "no [agents] configured in agentos.jsonc"));
    }
    rows.push(Row::new("header:delegations", "Delegation activity").detail("parent-side"));
    let mut delegations = 0usize;
    for block in state.blocks.iter() {
        let BlockKind::Tool(tool) = block else {
            continue;
        };
        if tool.tool != "delegate" {
            continue;
        }
        delegations += 1;
        let outcome = match tool.status {
            ToolStatus::Succeeded => "✓",
            ToolStatus::Failed => "✗",
            ToolStatus::Denied | ToolStatus::Cancelled => "⊘",
            ToolStatus::Running | ToolStatus::AwaitingApproval | ToolStatus::Requested => "◌",
        };
        let elapsed = match tool.status {
            // Running blocks count from their own start, not the run
            // phase; finished blocks keep the authoritative duration.
            ToolStatus::Running | ToolStatus::AwaitingApproval | ToolStatus::Requested => {
                format!(
                    "{:.0}s",
                    tool.started_at
                        .map_or(0.0, |start| start.elapsed().as_secs_f32())
                )
            }
            _ => tool
                .duration_ms
                .map(|d| format!("{d}ms"))
                .unwrap_or_else(|| "—".into()),
        };
        rows.push(
            Row::new(
                format!("closure:{}", tool.call_id),
                format!("{outcome} {summary}", summary = tool.summary),
            )
            .detail(elapsed),
        );
    }
    if delegations == 0 {
        rows.push(Row::new(
            "none-delegations",
            "no delegations in this session",
        ));
    }
    state.modal = Some(Modal::AgentPanel {
        picker: Picker::new(rows),
    });
}

/// Opens the command palette over the slash-command registry.
pub async fn open_command_palette(state: &mut AppState) {
    let rows: Vec<Row> = crate::commands::COMMANDS
        .iter()
        .map(|spec| {
            Row::new(format!("cmd:{}", spec.name), spec.full_display())
                .group("commands")
                .detail(spec.description)
        })
        .collect();
    state.modal = Some(Modal::CommandPalette {
        picker: Picker::new(rows),
    });
}

/// Toggles detail expansion on the most recent tool block.
fn toggle_last_tool_detail(state: &mut AppState) {
    for block in state.blocks.iter_mut().rev() {
        if let BlockKind::Tool(tool) = block {
            tool.expanded = !tool.expanded;
            state.invalidate_layout();
            return;
        }
    }
}

// --- runtime event handling --------------------------------------------

async fn handle_event(state: &mut AppState, event: UiEvent) -> bool {
    match event {
        UiEvent::Runtime(event) => handle_agent_event(state, *event).await,
        UiEvent::RunTaskEnded => {
            state.status.running_tasks = state.status.running_tasks.saturating_sub(1);
            state.escape_phase();
            true
        }
        UiEvent::ApprovalRequested(_) => false, // routed via approval_rx
        UiEvent::ModelCatalog {
            provider, models, ..
        } => {
            let catalog = state
                .model_catalog
                .get_or_insert_with(ModelCatalog::default);
            catalog.apply(&provider, models);
            let snapshot = catalog.clone();
            if let Some(Modal::ModelPicker {
                picker,
                loading_providers,
            }) = state.modal.as_mut()
            {
                let rows = snapshot.rows(state.status.model.as_deref());
                picker.set_rows(rows);
                *loading_providers = snapshot.loading.clone();
            }
            true
        }
        UiEvent::Sessions(sessions) => {
            state.sidebar_sessions = sessions
                .iter()
                .take(12)
                .map(|session| crate::state::SidebarSession {
                    id: session.id.to_string(),
                    title: session.title.clone(),
                    updated_at_ms: session.updated_at_ms,
                })
                .collect();
            if let Some(Modal::SessionPicker { picker }) = state.modal.as_mut() {
                let mut rows: Vec<Row> = sessions
                    .iter()
                    .map(|session| {
                        Row::new(format!("session:{}", session.id), session.title.clone())
                            .group("sessions")
                            .detail(format!(
                                "{} msg(s) · {}",
                                session.message_count,
                                relative_ms(session.updated_at_ms)
                            ))
                    })
                    .collect();
                if rows.is_empty() {
                    // Store enabled but nothing saved yet (the degraded
                    // no-store case never opens the picker).
                    rows.push(Row::new("none", "no saved sessions"));
                }
                picker.set_rows(rows);
            }
            true
        }
        UiEvent::SessionActivated(id) => {
            state.status.session_id = Some(id);
            if let Some(bridge) = state.bridge.clone() {
                bridge.list_sessions().await; // refresh the sidebar
            }
            true
        }
        UiEvent::GitBranch(branch) => {
            state.status.git_branch = branch;
            true
        }
        UiEvent::FileMentions(files) => {
            state.file_mentions = files;
            true
        }
        UiEvent::Flash { tone, text } => {
            state.flash(tone, text);
            true
        }
        UiEvent::Shutdown => {
            state.should_exit = true;
            true
        }
    }
}

async fn handle_agent_event(state: &mut AppState, event: agentos::AgentEvent) -> bool {
    use agentos::AgentEvent::*;
    match event {
        RunStarted { model, .. } => {
            state.phase = RunPhase::WaitingForModel;
            state.phase_started = std::time::Instant::now();
            state.status.model = Some(model);
            true
        }
        ModelResponseChunk { text } => {
            if state.phase == RunPhase::WaitingForModel {
                state.phase = RunPhase::Streaming;
            }
            state.append_streaming(&text);
            true
        }
        ToolCallRequested { call } => {
            state.finalize_last_assistant();
            state.phase = RunPhase::ExecutingTools;
            let kind = ToolKind::from_name(&call.tool);
            let summary = ToolBlock::summarize(&call.tool, &call.input);
            state.blocks.push_back(BlockKind::Tool(ToolBlock {
                call_id: call.id.clone(),
                tool: call.tool.clone(),
                kind,
                summary,
                input_json: serde_json::to_string_pretty(&call.input)
                    .unwrap_or_else(|_| "{}".to_owned()),
                output_preview: None,
                detail_pages: vec![],
                status: ToolStatus::Requested,
                started_at: Some(std::time::Instant::now()),
                duration_ms: None,
                output_bytes: None,
                error: None,
                side_effect: None,
                expanded: false,
            }));
            state.status.active_tool = Some(call.tool);
            true
        }
        ToolApprovalRequested { call } => {
            state.phase = RunPhase::WaitingForApproval;
            if let Some(tool) = state.tool_block_mut(&call.id) {
                tool.status = ToolStatus::AwaitingApproval;
            }
            true
        }
        ToolCallResolved { call_id, approved } => {
            if let Some(tool) = state.tool_block_mut(&call_id) {
                tool.status = if approved {
                    ToolStatus::Running
                } else {
                    ToolStatus::Denied
                };
            }
            if !approved {
                state.phase = RunPhase::Streaming;
            }
            true
        }
        ToolExecutionStarted { call_id, tool } => {
            state.phase = RunPhase::ExecutingTools;
            if let Some(tool_block) = state.tool_block_mut(&call_id) {
                tool_block.status = ToolStatus::Running;
                tool_block.started_at = Some(std::time::Instant::now());
            }
            state.status.active_tool = Some(tool);
            true
        }
        ToolExecutionCompleted {
            call_id,
            duration_ms,
            output_bytes,
        } => {
            if let Some(tool) = state.tool_block_mut(&call_id) {
                tool.status = ToolStatus::Succeeded;
                tool.duration_ms = Some(duration_ms);
                tool.output_bytes = Some(output_bytes);
            }
            state.status.active_tool = None;
            true
        }
        ToolExecutionFailed { call_id, error } => {
            if let Some(tool) = state.tool_block_mut(&call_id) {
                tool.status = ToolStatus::Failed;
                tool.error = Some(error.clone());
            }
            state.status.active_tool = None;
            true
        }
        TurnCompleted { index, usage } => {
            state.status.usage = UsageView {
                input_tokens: state.status.usage.input_tokens + usage.input_tokens,
                output_tokens: state.status.usage.output_tokens + usage.output_tokens,
            };
            state.status.turn = Some(index);
            state.finalize_last_assistant();
            true
        }
        RunCompleted { usage, turns, .. } => {
            state.status.usage = UsageView {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
            };
            state.finalize_last_assistant();
            state.blocks.push_back(BlockKind::RunResult {
                outcome: RunOutcome::Completed,
                usage: Some(state.status.usage),
                turns,
            });
            state.escape_phase();
            true
        }
        RunFailed { error, .. } => {
            state.finalize_last_assistant();
            state.blocks.push_back(BlockKind::RunResult {
                outcome: RunOutcome::Failed(error),
                usage: None,
                turns: state.status.turn.unwrap_or(0),
            });
            state.escape_phase();
            true
        }
        RunCancelled { .. } => {
            state.finalize_last_assistant();
            state.blocks.push_back(BlockKind::RunResult {
                outcome: RunOutcome::Cancelled,
                usage: None,
                turns: state.status.turn.unwrap_or(0),
            });
            state.escape_phase();
            true
        }
        RunStateEntered { .. }
        | ContextCompacted { .. }
        | TurnStarted { .. }
        | ModelRequestStarted { .. } => false,
    }
}

#[cfg(test)]
mod m2_tests {
    use super::*;
    use crate::prefs::TuiPrefs;
    use crate::theme::ThemeId;
    use crate::transcript::{ToolBlock, ToolKind, ToolStatus};

    fn state() -> AppState {
        AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            Some("mock/dev".into()),
        )
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[tokio::test]
    async fn paste_inserts_multiline_without_submitting() {
        let mut st = state();
        apply_paste(&mut st, "line one\nline two");
        assert_eq!(st.composer.text(), "line one\nline two");
        assert!(st.blocks.is_empty(), "paste must never submit");
    }

    #[tokio::test]
    async fn paste_then_enter_submits_once() {
        let mut st = state();
        apply_paste(&mut st, "before\nafter\n");
        assert!(handle_key(&mut st, key(KeyCode::Enter, KeyModifiers::empty())).await);
        assert!(st.composer.is_empty(), "one Enter submits the whole paste");
    }

    #[tokio::test]
    async fn letters_like_e_reach_the_composer() {
        let mut st = state();
        for ch in "the editor".chars() {
            handle_key(&mut st, key(KeyCode::Char(ch), KeyModifiers::empty())).await;
        }
        assert_eq!(st.composer.text(), "the editor");
    }

    #[tokio::test]
    async fn alt_e_toggles_tool_detail_without_inserting() {
        let mut st = state();
        st.push_block(BlockKind::Tool(ToolBlock {
            call_id: "c1".into(),
            tool: "shell".into(),
            kind: ToolKind::Shell,
            summary: "ls".into(),
            input_json: "{}".into(),
            output_preview: None,
            detail_pages: vec![],
            status: ToolStatus::Succeeded,
            started_at: None,
            duration_ms: None,
            output_bytes: None,
            error: None,
            side_effect: None,
            expanded: false,
        }));
        assert!(handle_key(&mut st, key(KeyCode::Char('e'), KeyModifiers::ALT)).await);
        let expanded = st
            .blocks
            .iter()
            .any(|b| matches!(b, BlockKind::Tool(t) if t.expanded));
        assert!(expanded);
        assert!(
            st.composer.is_empty(),
            "Alt+E must not type into the composer"
        );
    }
}

#[cfg(test)]
mod m4_tests {
    use super::*;
    use crate::events::ApprovalPrompt;
    use crate::prefs::TuiPrefs;
    use crate::theme::ThemeId;
    use agentos_core::ids::SessionId;
    use agentos_core::permission::PermissionRequest;
    use agentos_core::tool::SideEffect;
    use agentos_session::SessionSummary;

    fn state() -> AppState {
        AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            Some("mock/dev".into()),
        )
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn request() -> PermissionRequest {
        PermissionRequest {
            tool: "shell".into(),
            input: serde_json::json!({"command": "rm -rf ./target"}),
            side_effect: SideEffect::ExternalProcess,
        }
    }

    /// Opens a permission dialog in `state`, keeping the reply receiver.
    fn open_permission(state: &mut AppState) -> tokio::sync::oneshot::Receiver<ApprovalAnswer> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        state.phase = RunPhase::WaitingForApproval;
        state.modal = Some(Modal::Permission {
            prompt: ApprovalPrompt {
                id: 1,
                request: request(),
                reply,
            },
            rows: PermissionRows::from_request(
                &ApprovalPrompt {
                    id: 1,
                    request: request(),
                    reply: unused_reply(),
                },
                "/tmp/ws",
            ),
            cursor: 0,
        });
        rx
    }

    #[tokio::test]
    async fn permission_modal_blocks_composer_keys() {
        let mut st = state();
        let rx = open_permission(&mut st);
        for ch in "hello".chars() {
            handle_key(&mut st, key(KeyCode::Char(ch), KeyModifiers::empty())).await;
        }
        assert!(
            st.composer.is_empty(),
            "composer keys must not leak into the permission dialog"
        );
        assert!(st.modal.is_some(), "dialog stays open while typing");
        drop(rx);
    }

    #[tokio::test]
    async fn permission_cursor_moves_over_three_options() {
        let mut st = state();
        let rx = open_permission(&mut st);
        handle_key(&mut st, key(KeyCode::Down, KeyModifiers::empty())).await;
        handle_key(&mut st, key(KeyCode::Down, KeyModifiers::empty())).await;
        let Some(Modal::Permission { cursor, .. }) = st.modal.as_ref() else {
            panic!("dialog open");
        };
        assert_eq!(*cursor, 2, "down twice lands on Deny");
        handle_key(&mut st, key(KeyCode::Up, KeyModifiers::empty())).await;
        let Some(Modal::Permission { cursor, .. }) = st.modal.as_ref() else {
            panic!("dialog open");
        };
        assert_eq!(*cursor, 1);
        drop(rx);
    }

    #[tokio::test]
    async fn permission_enter_answers_exactly_once_and_closes() {
        let mut st = state();
        let mut rx = open_permission(&mut st);
        assert!(handle_key(&mut st, key(KeyCode::Enter, KeyModifiers::empty())).await);
        assert_eq!(rx.try_recv().ok(), Some(ApprovalAnswer::AllowOnce));
        assert!(st.modal.is_none(), "Enter closes the dialog");
        assert_eq!(st.phase, RunPhase::ExecutingTools);
        // A second Enter falls through to the composer path: empty composer
        // submits nothing and there is no second reply channel.
        handle_key(&mut st, key(KeyCode::Enter, KeyModifiers::empty())).await;
        assert_eq!(rx.try_recv().ok(), None, "reply is consumed exactly once");
    }

    #[tokio::test]
    async fn permission_session_option_answers_allow_session() {
        let mut st = state();
        let mut rx = open_permission(&mut st);
        handle_key(&mut st, key(KeyCode::Down, KeyModifiers::empty())).await;
        handle_key(&mut st, key(KeyCode::Enter, KeyModifiers::empty())).await;
        assert_eq!(rx.try_recv().ok(), Some(ApprovalAnswer::AllowSession));
        drop(rx);
    }

    #[tokio::test]
    async fn permission_esc_denies() {
        let mut st = state();
        let mut rx = open_permission(&mut st);
        assert!(handle_key(&mut st, key(KeyCode::Esc, KeyModifiers::empty())).await);
        assert_eq!(rx.try_recv().ok(), Some(ApprovalAnswer::Deny));
        assert!(st.modal.is_none());
        assert_eq!(st.phase, RunPhase::ExecutingTools);
        drop(rx);
    }

    #[tokio::test]
    async fn permission_ctrl_c_denies_then_cancels() {
        let mut st = state();
        let mut rx = open_permission(&mut st);
        assert!(handle_key(&mut st, key(KeyCode::Char('c'), KeyModifiers::CONTROL)).await);
        assert_eq!(rx.try_recv().ok(), Some(ApprovalAnswer::Deny));
        assert!(st.modal.is_none(), "Ctrl+C closes the dialog");
        // No bridge: the cancel path falls through to idle-exit semantics
        // with an empty composer.
        assert!(st.should_exit);
    }

    #[tokio::test]
    async fn palette_blocks_composer_keys() {
        let mut st = state();
        open_command_palette(&mut st).await;
        for ch in "abc".chars() {
            handle_key(&mut st, key(KeyCode::Char(ch), KeyModifiers::empty())).await;
        }
        assert!(st.composer.is_empty(), "palette owns character input");
        let Some(Modal::CommandPalette { picker }) = st.modal.as_ref() else {
            panic!("palette open");
        };
        assert_eq!(picker.query(), "abc");
    }

    #[tokio::test]
    async fn palette_filters_and_enter_dispatches() {
        let mut st = state();
        open_command_palette(&mut st).await;
        for ch in "exi".chars() {
            handle_key(&mut st, key(KeyCode::Char(ch), KeyModifiers::empty())).await;
        }
        let Some(Modal::CommandPalette { picker }) = st.modal.as_ref() else {
            panic!("palette open");
        };
        let labels: Vec<&str> = picker.visible().iter().map(|r| r.label.as_str()).collect();
        assert!(
            labels.iter().all(|l| l.contains("/exit")),
            "filter narrows to the matching command: {labels:?}"
        );
        assert!(handle_key(&mut st, key(KeyCode::Enter, KeyModifiers::empty())).await);
        assert!(st.modal.is_none(), "Enter consumes the palette");
        assert!(st.should_exit, "the selected command ran (exit dispatched)");
    }

    #[tokio::test]
    async fn palette_enter_on_no_match_closes_without_action() {
        let mut st = state();
        open_command_palette(&mut st).await;
        for ch in "zzzz".chars() {
            handle_key(&mut st, key(KeyCode::Char(ch), KeyModifiers::empty())).await;
        }
        assert!(handle_key(&mut st, key(KeyCode::Enter, KeyModifiers::empty())).await);
        assert!(st.modal.is_none(), "Esc-like close with nothing selected");
        assert!(!st.should_exit, "no command ran");
        assert!(st.composer.is_empty(), "nothing reached the composer");
    }

    #[tokio::test]
    async fn palette_esc_closes_without_dispatch() {
        let mut st = state();
        open_command_palette(&mut st).await;
        assert!(handle_key(&mut st, key(KeyCode::Esc, KeyModifiers::empty())).await);
        assert!(st.modal.is_none());
        assert!(!st.should_exit, "Esc never runs a command");
    }

    fn summary(title: &str) -> SessionSummary {
        SessionSummary {
            id: SessionId::new(),
            title: title.to_owned(),
            created_at_ms: 0,
            updated_at_ms: 1_700_000_000_000,
            message_count: 4,
        }
    }

    #[tokio::test]
    async fn session_picker_loading_row_replaced_by_data() {
        let mut st = state();
        open_session_picker(&mut st).await;
        let Some(Modal::SessionPicker { picker }) = st.modal.as_ref() else {
            panic!("picker open");
        };
        assert_eq!(picker.visible().len(), 1);
        assert_eq!(picker.visible()[0].id, "loading");
        handle_event(
            &mut st,
            UiEvent::Sessions(vec![summary("fix the parser"), summary("wiring")]),
        )
        .await;
        let Some(Modal::SessionPicker { picker }) = st.modal.as_ref() else {
            panic!("picker stays open");
        };
        let rows: Vec<&str> = picker.visible().iter().map(|r| r.id.as_str()).collect();
        assert!(
            !rows.contains(&"loading"),
            "loading row replaced when data arrives"
        );
        assert_eq!(rows.len(), 2);
        let selected = picker.selected().expect("first row selected");
        assert!(selected.id.starts_with("session:"));
        assert_eq!(selected.label, "fix the parser");
        assert_eq!(
            picker.visible()[0].group.as_deref(),
            Some("sessions"),
            "group header drives the rendering"
        );
    }

    #[tokio::test]
    async fn session_picker_empty_data_shows_empty_state() {
        let mut st = state();
        open_session_picker(&mut st).await;
        handle_event(&mut st, UiEvent::Sessions(vec![])).await;
        let Some(Modal::SessionPicker { picker }) = st.modal.as_ref() else {
            panic!("picker stays open");
        };
        assert_eq!(picker.visible().len(), 1);
        assert_eq!(picker.visible()[0].id, "none");
        assert_eq!(picker.visible()[0].label, "no saved sessions");
    }

    #[tokio::test]
    async fn session_selection_guards_non_actionable_rows() {
        let mut st = state();
        // Non-actionable rows are a no-op (no crash, no stray notice).
        handle_picker_selection(&mut st, Row::new("loading", "loading…")).await;
        handle_picker_selection(&mut st, Row::new("none", "no saved sessions")).await;
        assert!(st.blocks.is_empty());
        // A real selection without a bridge is a silent no-op.
        handle_picker_selection(&mut st, Row::new("session:1234", "fix").group("sessions")).await;
        assert!(st.blocks.is_empty());
    }
}

#[cfg(test)]
mod m5_tests {
    use std::sync::Arc;

    use agentos::session::memory::MemoryStore;
    use agentos_core::ids::SessionId;
    use agentos_session::SessionSummary;

    use super::*;
    use crate::state::{AppState, Modal};
    use crate::theme::ThemeId;
    use crate::transcript::{ToolBlock, ToolKind, ToolStatus};

    fn state() -> AppState {
        AppState::new(
            ThemeId::AgentosDark,
            TuiPrefs::default().with_defaults(),
            "/tmp/ws".into(),
            "agentos".into(),
            None,
        )
    }

    fn summary(id: &SessionId, title: &str, ms: u64) -> SessionSummary {
        SessionSummary {
            id: *id,
            title: title.to_owned(),
            created_at_ms: ms,
            updated_at_ms: ms,
            message_count: 2,
        }
    }

    fn delegate_block(call_id: &str, status: ToolStatus, duration_ms: Option<u64>) -> BlockKind {
        BlockKind::Tool(ToolBlock {
            call_id: call_id.to_owned(),
            tool: "delegate".to_owned(),
            kind: ToolKind::Model,
            summary: "→ researcher analyze the logs".to_owned(),
            input_json: "{}".to_owned(),
            output_preview: None,
            detail_pages: vec![],
            status,
            started_at: Some(std::time::Instant::now()),
            duration_ms,
            output_bytes: None,
            error: None,
            side_effect: None,
            expanded: false,
        })
    }

    fn open_panel_rows(state: &AppState) -> Vec<String> {
        let Some(Modal::AgentPanel { picker }) = &state.modal else {
            panic!("agent panel modal expected");
        };
        picker
            .visible()
            .iter()
            .map(|row| format!("{}|{}", row.label, row.detail.as_deref().unwrap_or("")))
            .collect()
    }

    #[tokio::test]
    async fn sessions_event_feeds_sidebar_bounded() {
        let mut st = state();
        // Store contract: most recent first. 14 entries, sidebar keeps 12.
        let ids: Vec<SessionId> = (0..14).map(|_| SessionId::new()).collect();
        let events: Vec<SessionSummary> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| summary(id, &format!("session {i}"), (100 - i as u64) * 1_000))
            .collect();
        handle_event(&mut st, UiEvent::Sessions(events)).await;
        assert_eq!(st.sidebar_sessions.len(), 12, "sidebar display is bounded");
        assert_eq!(st.sidebar_sessions[0].title, "session 0");
        assert_eq!(st.sidebar_sessions[0].id, ids[0].to_string());
        let kept: Vec<String> = st
            .sidebar_sessions
            .iter()
            .map(|s| s.title.clone())
            .collect();
        assert!(kept.contains(&"session 11".to_owned()));
        assert!(!kept.contains(&"session 12".to_owned()), "oldest dropped");
    }

    #[tokio::test]
    async fn sessions_event_updates_open_session_picker() {
        let mut st = state();
        st.modal = Some(Modal::SessionPicker {
            picker: Picker::new(vec![Row::new("loading", "loading sessions…")]),
        });
        let id = SessionId::new();
        handle_event(
            &mut st,
            UiEvent::Sessions(vec![summary(&id, "fix the bug", 42)]),
        )
        .await;
        let Some(Modal::SessionPicker { picker }) = &st.modal else {
            panic!("session picker expected");
        };
        let rows: Vec<String> = picker.visible().iter().map(|r| r.label.clone()).collect();
        assert!(rows.contains(&"fix the bug".to_owned()), "rows: {rows:?}");
    }

    #[tokio::test]
    async fn agent_panel_lists_identities_and_delegations() {
        let mut st = state();
        st.agent_identities = vec!["researcher".into(), "reviewer".into()];
        st.push_block(delegate_block("d1", ToolStatus::Succeeded, Some(1200)));
        st.push_block(delegate_block("d2", ToolStatus::Failed, Some(90)));
        st.push_block(BlockKind::Tool(ToolBlock {
            call_id: "s1".into(),
            tool: "shell".into(),
            kind: ToolKind::Shell,
            summary: "cargo test".into(),
            input_json: "{}".into(),
            output_preview: None,
            detail_pages: vec![],
            status: ToolStatus::Succeeded,
            started_at: None,
            duration_ms: Some(10),
            output_bytes: None,
            error: None,
            side_effect: None,
            expanded: false,
        }));
        open_agent_panel(&mut st).await;
        let rows = open_panel_rows(&st);
        let text = rows.join("\n");
        assert!(text.contains("researcher|registered identity"), "{text}");
        assert!(text.contains("reviewer|registered identity"), "{text}");
        assert!(text.contains("✓ → researcher"), "{text}");
        assert!(
            text.contains("1200ms"),
            "succeeded uses duration_ms: {text}"
        );
        assert!(text.contains("✗ → researcher"), "{text}");
        // The plain shell call is not a delegation.
        assert!(!text.contains("cargo test"), "{text}");
    }

    #[tokio::test]
    async fn agent_panel_running_block_elapses_from_its_own_start() {
        let mut st = state();
        st.push_block(delegate_block("d1", ToolStatus::Running, None));
        st.phase_started = std::time::Instant::now() - Duration::from_secs(60);
        open_agent_panel(&mut st).await;
        let rows = open_panel_rows(&st);
        let running = rows.iter().find(|r| r.starts_with("◌")).unwrap();
        let detail = running.rsplit('|').next().unwrap();
        // A 60s-old phase anchor would say "60s"; the per-call started_at
        // must land well under that.
        let secs: u32 = detail
            .trim_end_matches('s')
            .parse()
            .expect("elapsed seconds");
        assert!(secs < 60, "running elapsed is per-call: {detail}");
    }

    #[tokio::test]
    async fn agent_panel_empty_states() {
        let mut st = state();
        st.agent_identities = vec![];
        open_agent_panel(&mut st).await;
        let rows = open_panel_rows(&st);
        let joined = rows.join("\n");
        assert!(joined.contains("no [agents] configured"), "{joined}");
        assert!(
            joined.contains("no delegations in this session"),
            "{joined}"
        );
    }

    #[tokio::test]
    async fn agent_panel_running_tool_of_non_delegate_ignored() {
        let mut st = state();
        st.push_block(delegate_block("d1", ToolStatus::Cancelled, None));
        open_agent_panel(&mut st).await;
        let text = open_panel_rows(&st).join("\n");
        assert!(text.contains("⊘ → researcher"), "{text}");
    }

    #[tokio::test]
    async fn session_switch_cancels_run_and_stops_stale_tools() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<UiEvent>(16);
        let ctx = TuiContext {
            workspace: "/tmp/ws".into(),
            workspace_title: "ws".into(),
            agent_name: "agentos".into(),
            providers: Default::default(),
            store: Some(Arc::new(MemoryStore::default())),
            make_agent: Arc::new(|_, _| Box::pin(async { Err("unused".to_owned()) })),
            initial_model: None,
            config_theme: None,
            config_tui: None,
            initial_session: None,
            tool_summaries: vec![],
            agent_identities: vec![],
        };
        let (bridge, _approval_rx) = crate::bridge::Bridge::new(ctx, tx);
        let mut st = state();
        st.bridge = Some(bridge.clone());
        // Simulate an in-flight run with a requested delegation block.
        st.phase = RunPhase::ExecutingTools;
        st.push_block(delegate_block("d1", ToolStatus::Requested, None));
        st.status.active_tool = Some("delegate".into());
        // An active run slot (built without a spawned task) exists to be
        // cancelled by the guard.
        handle_event(
            &mut st,
            UiEvent::SessionActivated(SessionId::new().to_string()),
        )
        .await;
        // The bridge alone shows no active run left; state side checked
        // via the switch helper directly below.
        let mut st2 = state();
        st2.bridge = Some(bridge);
        st2.push_block(delegate_block("d1", ToolStatus::Running, None));
        st2.status.running_tasks = 1;
        stop_run_for_session_switch(&mut st2).await;
        // The cancelled run's own completion note still lands later.
        handle_event(&mut st2, UiEvent::RunTaskEnded).await;
        assert_eq!(st2.status.running_tasks, 0);
        match st2.blocks.make_contiguous()[0] {
            BlockKind::Tool(ref tool) => assert_eq!(tool.status, ToolStatus::Cancelled),
            _ => panic!("expected tool block"),
        }
        assert!(st2.status.active_tool.is_none());
        assert_eq!(st2.phase, RunPhase::Idle);
    }
}
