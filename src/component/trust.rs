use std::{collections::VecDeque, sync::Arc};

use async_trait::async_trait;
use color_eyre::Result;
use crossterm::event::{KeyCode, KeyEvent, MouseEvent, MouseEventKind};
use parking_lot::Mutex;
use ratatui::{
    Frame,
    backend::FromCrossterm,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
};
use tracing::instrument;

use super::Component;
use crate::{
    app::Action,
    config::{KeyBindingsConfig, Theme},
    errors::AppError,
    model::{CompletionDiff, TrustedCompletion},
    process::ProcessOutput,
    service::{IntelliShellService, PendingWorkspaceTrust, TrustDecision},
    widgets::{CustomList, ErrorPopup, NewVersionBanner},
};

const ACTION_LABELS: [&str; 5] = [
    "[1] Trust once (this invocation only)",
    "[2] Trust this file content only",
    "[3] Always trust this folder",
    "[4] Do not trust this folder",
    "[5] Skip this time (Esc)",
];

/// Interactive component prompting the user to review and decide trust for untrusted workspace
/// `.intellishell` files containing dynamic completions, before switching to the target component.
pub struct TrustPromptComponent {
    /// Service for interacting with storage
    service: IntelliShellService,
    /// The visual theme for styling the component
    theme: Theme,
    /// Whether the TUI is in inline mode or not
    inline: bool,
    /// The component to switch to once all prompts are resolved
    next: Option<Box<dyn Component>>,
    /// The state of the component
    state: Arc<Mutex<TrustPromptComponentState<'static>>>,
}
struct TrustPromptComponentState<'a> {
    /// Queue of workspaces awaiting a trust decision, the front being the one currently displayed
    pending: VecDeque<PendingWorkspaceTrust>,
    /// Total number of prompts when the component was created
    total_prompts: usize,
    /// 1-based index of the prompt currently displayed
    current_index: usize,
    /// The list of available decisions
    actions: CustomList<'a, String>,
    /// Vertical scroll offset of the completions panel
    scroll_offset: u16,
    /// Maximum vertical scroll offset of the completions panel, updated on render
    max_scroll: u16,
    /// Decision requested by a shortcut key (or Esc) and pending to be applied after the key event is processed
    pending_decision: Option<TrustDecision>,
    /// Popup for displaying error messages
    error: ErrorPopup<'a>,
}

impl TrustPromptComponent {
    /// Creates a new [`TrustPromptComponent`] for the given pending workspace prompts, switching to `next` once
    /// all prompts have been resolved.
    pub fn new(
        service: IntelliShellService,
        theme: Theme,
        inline: bool,
        pending: Vec<PendingWorkspaceTrust>,
        next: Box<dyn Component>,
    ) -> Self {
        let total_prompts = pending.len();
        let items = ACTION_LABELS.iter().map(|s| (*s).to_string()).collect();
        let actions = CustomList::new(theme.clone(), inline, items).title(" Decision (↑/↓ + Enter, 1-5, Esc to skip) ");
        let error = ErrorPopup::empty(&theme);

        Self {
            service,
            theme,
            inline,
            next: Some(next),
            state: Arc::new(Mutex::new(TrustPromptComponentState {
                pending: pending.into(),
                total_prompts,
                current_index: 1,
                actions,
                scroll_offset: 0,
                max_scroll: 0,
                pending_decision: None,
                error,
            })),
        }
    }

    /// Wraps `next` in a [`TrustPromptComponent`] if `pending` is non-empty, otherwise returns `next` directly.
    pub fn wrap_if_needed(
        service: IntelliShellService,
        theme: Theme,
        inline: bool,
        pending: Vec<PendingWorkspaceTrust>,
        next: Box<dyn Component>,
    ) -> Box<dyn Component> {
        if pending.is_empty() {
            next
        } else {
            Box::new(Self::new(service, theme, inline, pending, next))
        }
    }
}

impl<'a> TrustPromptComponentState<'a> {
    fn selected_decision(&self) -> TrustDecision {
        match self.actions.selected_index() {
            Some(0) => TrustDecision::TrustOnce,
            Some(1) => TrustDecision::TrustFileContent,
            Some(2) => TrustDecision::TrustFolder,
            Some(3) => TrustDecision::DenyFolder,
            _ => TrustDecision::Skip,
        }
    }
}

#[async_trait]
impl Component for TrustPromptComponent {
    fn name(&self) -> &'static str {
        "TrustPromptComponent"
    }

    fn min_inline_height(&self) -> u16 {
        // Header (up to 2) + Completions (1 title + 3) + Actions (5)
        let own_height = 11;
        let next_height = self.next.as_ref().map_or(0, |n| n.min_inline_height());
        own_height.max(next_height)
    }

    #[instrument(skip_all)]
    async fn init_and_peek(&mut self) -> Result<Action> {
        if self.state.lock().pending.is_empty() {
            Ok(self.finish())
        } else {
            Ok(Action::NoOp)
        }
    }

    #[instrument(skip_all)]
    fn render(&mut self, frame: &mut Frame, area: Rect) {
        let mut state = self.state.lock();
        let Some(current) = state.pending.front().cloned() else {
            return;
        };

        let has_changes = current.previous_completions.is_some();
        let primary = Style::from_crossterm(self.theme.primary);
        let secondary = Style::from_crossterm(self.theme.secondary);
        let accent = Style::from_crossterm(self.theme.accent);
        let destructive = Style::from_crossterm(self.theme.destructive);

        let (header_height, header_min, border) = if self.inline {
            (if has_changes { 2 } else { 1 }, 4, Borders::TOP)
        } else {
            (if has_changes { 7 } else { 5 }, 5, Borders::ALL)
        };
        let actions_height = ACTION_LABELS.len() as u16 + if self.inline { 0 } else { 2 };
        let layout = Layout::vertical([
            Constraint::Length(header_height),
            Constraint::Min(header_min),
            Constraint::Length(actions_height),
        ]);
        let layout = if self.inline { layout } else { layout.margin(1) };
        let [header_area, completions_area, actions_area] = layout.areas(area);

        // Header
        let changed_line = Line::from(vec![Span::styled(
            "! Completions changed since last approval — review the diff below.",
            destructive.add_modifier(Modifier::BOLD),
        )]);
        if self.inline {
            let prompt_counter = if state.total_prompts > 1 {
                format!(" ({}/{})", state.current_index, state.total_prompts)
            } else {
                String::new()
            };
            let mut header_lines = vec![Line::from(vec![
                Span::styled("WARNING: ", destructive.add_modifier(Modifier::BOLD)),
                Span::styled(format!("Untrusted workspace completions{prompt_counter}: "), primary),
                Span::styled(current.workspace_path.clone(), accent.add_modifier(Modifier::BOLD)),
            ])];
            if has_changes {
                header_lines.push(changed_line);
            }
            frame.render_widget(Paragraph::new(header_lines).wrap(Wrap { trim: false }), header_area);
        } else {
            let header_title = if state.total_prompts > 1 {
                format!(
                    " Untrusted Workspace Completions ({}/{}) ",
                    state.current_index, state.total_prompts
                )
            } else {
                " Untrusted Workspace Completions ".to_string()
            };
            let mut header_lines = vec![
                Line::from(vec![
                    Span::styled("WARNING: ", destructive.add_modifier(Modifier::BOLD)),
                    Span::styled(
                        "Completion providers execute shell commands automatically when filling variables.",
                        primary,
                    ),
                ]),
                Line::from(vec![
                    Span::styled("Workspace: ", secondary),
                    Span::styled(current.workspace_path.clone(), accent.add_modifier(Modifier::BOLD)),
                ]),
                Line::from(vec![Span::styled(
                    "Scope: These completions apply ONLY to commands defined in this workspace.",
                    secondary,
                )]),
            ];
            if has_changes {
                header_lines.push(changed_line);
            }
            let header = Paragraph::new(header_lines).wrap(Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(header_title)
                    .style(destructive),
            );
            frame.render_widget(header, header_area);
        }

        // Completions list / diff
        let completion_lines = self.build_completion_lines(&current);
        let border_height = if self.inline { 1 } else { 2 };
        let border_width = if self.inline { 0 } else { 2 };
        let inner_height = completions_area.height.saturating_sub(border_height);
        let inner_width = completions_area.width.saturating_sub(border_width);
        let total_lines = wrapped_line_count(&completion_lines, inner_width);
        state.max_scroll = total_lines.saturating_sub(inner_height);
        state.scroll_offset = state.scroll_offset.min(state.max_scroll);

        let completions_title = if state.max_scroll > 0 {
            format!(
                " Completions ({}) — PgUp/PgDn to scroll ",
                current.trusted_completions.len()
            )
        } else {
            format!(" Completions ({}) ", current.trusted_completions.len())
        };
        let completions_widget = Paragraph::new(completion_lines)
            .scroll((state.scroll_offset, 0))
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(border).title(completions_title).style(primary));
        frame.render_widget(completions_widget, completions_area);

        // Actions menu
        frame.render_widget(&mut state.actions, actions_area);

        // Render the new version banner and error message as an overlay
        if let Some(new_version) = self.service.poll_new_version() {
            NewVersionBanner::new(&self.theme, new_version).render_in(frame, area);
        }
        state.error.render_in(frame, area);
    }

    fn tick(&mut self) -> Result<Action> {
        self.state.lock().error.tick();
        Ok(Action::NoOp)
    }

    fn exit(&mut self) -> Result<Action> {
        self.state.lock().pending_decision = Some(TrustDecision::Skip);
        Ok(Action::NoOp)
    }

    async fn process_key_event(&mut self, keybindings: &KeyBindingsConfig, key: KeyEvent) -> Result<Action> {
        let action = self.default_process_key_event(keybindings, key).await?;
        let pending_decision = self.state.lock().pending_decision.take();
        if let Some(decision) = pending_decision {
            return self.apply_decision(decision).await;
        }
        if let Some(action) = action {
            return Ok(action);
        }
        let mut state = self.state.lock();
        match key.code {
            KeyCode::PageUp => {
                state.scroll_offset = state.scroll_offset.saturating_sub(5);
            }
            KeyCode::PageDown => {
                state.scroll_offset = (state.scroll_offset.saturating_add(5)).min(state.max_scroll);
            }
            _ => {}
        }
        Ok(Action::NoOp)
    }

    fn process_mouse_event(&mut self, mouse: MouseEvent) -> Result<Action> {
        let mut state = self.state.lock();
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                state.scroll_offset = state.scroll_offset.saturating_sub(3);
            }
            MouseEventKind::ScrollDown => {
                state.scroll_offset = (state.scroll_offset.saturating_add(3)).min(state.max_scroll);
            }
            _ => {}
        }
        Ok(Action::NoOp)
    }

    fn move_up(&mut self) -> Result<Action> {
        self.state.lock().actions.select_prev();
        Ok(Action::NoOp)
    }

    fn move_down(&mut self) -> Result<Action> {
        self.state.lock().actions.select_next();
        Ok(Action::NoOp)
    }

    fn move_prev(&mut self) -> Result<Action> {
        self.move_up()
    }

    fn move_next(&mut self) -> Result<Action> {
        self.move_down()
    }

    fn move_home(&mut self, absolute: bool) -> Result<Action> {
        if absolute {
            self.state.lock().actions.select_first();
        }
        Ok(Action::NoOp)
    }

    fn move_end(&mut self, absolute: bool) -> Result<Action> {
        if absolute {
            self.state.lock().actions.select_last();
        }
        Ok(Action::NoOp)
    }

    fn insert_char(&mut self, c: char) -> Result<Action> {
        self.state.lock().pending_decision = match c {
            '1' => Some(TrustDecision::TrustOnce),
            '2' => Some(TrustDecision::TrustFileContent),
            '3' => Some(TrustDecision::TrustFolder),
            '4' => Some(TrustDecision::DenyFolder),
            '5' => Some(TrustDecision::Skip),
            _ => None,
        };
        Ok(Action::NoOp)
    }

    #[instrument(skip_all)]
    async fn selection_confirm(&mut self) -> Result<Action> {
        let decision = self.state.lock().selected_decision();
        self.apply_decision(decision).await
    }

    #[instrument(skip_all)]
    async fn selection_execute(&mut self) -> Result<Action> {
        self.selection_confirm().await
    }
}

impl TrustPromptComponent {
    fn finish(&mut self) -> Action {
        match self.next.take() {
            Some(next) => Action::SwitchComponent(next),
            None => Action::Quit(ProcessOutput::success()),
        }
    }

    async fn apply_decision(&mut self, decision: TrustDecision) -> Result<Action> {
        let current = self.state.lock().pending.front().cloned();
        let Some(current) = current else {
            return Ok(self.finish());
        };

        // Only drop the prompt once the decision has been applied, so a failure can be retried
        if let Err(err) = self.service.apply_workspace_trust_decision(current, decision).await {
            self.state
                .lock()
                .error
                .set_temp_message(AppError::into_report(err).to_string());
            return Ok(Action::NoOp);
        }

        let mut state = self.state.lock();
        state.pending.pop_front();

        if state.pending.is_empty() {
            drop(state);
            Ok(self.finish())
        } else {
            state.current_index += 1;
            state.scroll_offset = 0;
            state.max_scroll = 0;
            state.actions.select_first();
            Ok(Action::NoOp)
        }
    }

    fn format_completion_target(c: &TrustedCompletion) -> String {
        match &c.root_cmd {
            Some(root) => format!("({root}) {{{{{}}}}}", c.variable),
            None => format!("{{{{{}}}}}", c.variable),
        }
    }

    fn build_completion_lines(&self, current: &PendingWorkspaceTrust) -> Vec<Line<'static>> {
        let primary = Style::from_crossterm(self.theme.primary);
        let secondary = Style::from_crossterm(self.theme.secondary);
        let accent = Style::from_crossterm(self.theme.accent);
        let comment = Style::from_crossterm(self.theme.comment);
        let error = Style::from_crossterm(self.theme.error);
        let destructive = Style::from_crossterm(self.theme.destructive);

        if let Some(prev) = &current.previous_completions {
            let diffs = CompletionDiff::diff(prev, &current.trusted_completions);
            let mut lines = Vec::new();
            for diff in diffs {
                match diff {
                    CompletionDiff::Added(c) => {
                        lines.push(Line::from(vec![
                            Span::styled("[NEW] ", comment.add_modifier(Modifier::BOLD)),
                            Span::styled(Self::format_completion_target(&c), accent),
                            Span::styled(" -> ", secondary),
                            Span::styled(c.provider, primary),
                        ]));
                    }
                    CompletionDiff::Modified { old, new } => {
                        lines.push(Line::from(vec![
                            Span::styled("[MODIFIED] ", destructive.add_modifier(Modifier::BOLD)),
                            Span::styled(Self::format_completion_target(&new), accent),
                        ]));
                        lines.push(Line::from(vec![
                            Span::styled("    old: ", secondary),
                            Span::styled(old.provider, error),
                        ]));
                        lines.push(Line::from(vec![
                            Span::styled("    new: ", secondary),
                            Span::styled(new.provider, primary.add_modifier(Modifier::BOLD)),
                        ]));
                    }
                    CompletionDiff::Removed(c) => {
                        lines.push(Line::from(vec![
                            Span::styled("[REMOVED] ", secondary),
                            Span::styled(Self::format_completion_target(&c), secondary),
                            Span::styled(" -> ", secondary),
                            Span::styled(c.provider, secondary),
                        ]));
                    }
                    CompletionDiff::Unchanged(c) => {
                        lines.push(Line::from(vec![
                            Span::styled("[UNCHANGED] ", secondary),
                            Span::styled(Self::format_completion_target(&c), secondary),
                            Span::styled(" -> ", secondary),
                            Span::styled(c.provider, secondary),
                        ]));
                    }
                }
            }
            lines
        } else {
            current
                .trusted_completions
                .iter()
                .map(|c| {
                    Line::from(vec![
                        Span::styled("  $ ", secondary),
                        Span::styled(Self::format_completion_target(c), accent),
                        Span::styled(" -> ", secondary),
                        Span::styled(c.provider.clone(), primary),
                    ])
                })
                .collect()
        }
    }
}

/// Counts the number of visual rows `lines` occupy when word-wrapped (`Wrap { trim: false }`) to `width`.
fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> u16 {
    use unicode_width::UnicodeWidthChar;

    let max_width = width as usize;
    if max_width == 0 {
        return lines.len().min(u16::MAX as usize) as u16;
    }

    let mut total_rows: usize = 0;
    for line in lines {
        let mut row_width: usize = 0;
        let mut rows: usize = 1;
        let mut word_width: usize = 0;

        for span in &line.spans {
            for ch in span.content.chars() {
                let ch_width = ch.width().unwrap_or(0);
                if ch.is_whitespace() {
                    // Flush pending word
                    if word_width > 0 {
                        if row_width + word_width > max_width && row_width > 0 {
                            rows += 1;
                            row_width = word_width;
                        } else {
                            row_width += word_width;
                        }
                        word_width = 0;
                    }
                    // Place whitespace
                    if row_width + ch_width > max_width {
                        rows += 1;
                        row_width = ch_width;
                    } else {
                        row_width += ch_width;
                    }
                } else if word_width + ch_width > max_width {
                    // Word itself exceeds max_width: flush current row if non-empty, then wrap mid-word
                    if row_width > 0 {
                        rows += 1;
                        row_width = 0;
                    }
                    if word_width > 0 {
                        rows += 1;
                    }
                    word_width = ch_width;
                } else {
                    word_width += ch_width;
                }
            }
        }

        if word_width > 0 && row_width + word_width > max_width && row_width > 0 {
            rows += 1;
        }

        total_rows = total_rows.saturating_add(rows);
    }

    total_rows.min(u16::MAX as usize) as u16
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};

    use super::*;
    use crate::{
        component::EmptyComponent,
        config::{AiConfig, SearchTuning},
        model::{SOURCE_WORKSPACE, VariableCompletion},
        storage::SqliteStorage,
    };

    struct TallComponent(u16);
    impl Component for TallComponent {
        fn name(&self) -> &'static str {
            "TallComponent"
        }

        fn min_inline_height(&self) -> u16 {
            self.0
        }

        fn render(&mut self, _frame: &mut Frame, _area: Rect) {}
    }

    async fn test_service() -> IntelliShellService {
        let storage = SqliteStorage::new_in_memory().await.unwrap();
        IntelliShellService::new(
            storage,
            SearchTuning::default(),
            AiConfig::default(),
            std::env::temp_dir(),
            false,
        )
    }

    fn sample_pending() -> PendingWorkspaceTrust {
        let completion = VariableCompletion::new(SOURCE_WORKSPACE, "git", "branch", "git branch");
        let trusted = TrustedCompletion {
            root_cmd: Some("git".to_string()),
            variable: "branch".to_string(),
            provider: "git branch".to_string(),
        };
        PendingWorkspaceTrust {
            workspace_path: "/tmp/repo".to_string(),
            completions: vec![completion],
            trusted_completions: vec![trusted],
            completions_hash: "abc123".to_string(),
            completions_json: "[]".to_string(),
            previous_completions: None,
        }
    }

    #[tokio::test]
    async fn test_wrap_if_needed_returns_next_when_empty() {
        let service = test_service().await;
        let wrapped =
            TrustPromptComponent::wrap_if_needed(service, Theme::default(), true, Vec::new(), Box::new(EmptyComponent));
        assert_eq!(wrapped.name(), "EmptyComponent");
    }

    #[tokio::test]
    async fn test_min_inline_height_respects_next_component() {
        let service = test_service().await;
        let prompt_small_next = TrustPromptComponent::new(
            service.clone(),
            Theme::default(),
            true,
            vec![sample_pending()],
            Box::new(TallComponent(5)),
        );
        assert_eq!(prompt_small_next.min_inline_height(), 11);

        let prompt_tall_next = TrustPromptComponent::new(
            service,
            Theme::default(),
            true,
            vec![sample_pending()],
            Box::new(TallComponent(18)),
        );
        assert_eq!(prompt_tall_next.min_inline_height(), 18);
    }

    #[tokio::test]
    async fn test_resolving_last_prompt_switches_to_next_component() {
        let service = test_service().await;
        let mut prompt = TrustPromptComponent::new(
            service,
            Theme::default(),
            true,
            vec![sample_pending()],
            Box::new(TallComponent(7)),
        );

        let action = prompt.apply_decision(TrustDecision::Skip).await.unwrap();
        match action {
            Action::SwitchComponent(next) => assert_eq!(next.name(), "TallComponent"),
            _ => panic!("Expected Action::SwitchComponent after last trust prompt"),
        }
    }

    #[tokio::test]
    async fn test_home_end_only_move_selection_when_absolute() {
        let service = test_service().await;
        let mut prompt = TrustPromptComponent::new(
            service,
            Theme::default(),
            true,
            vec![sample_pending()],
            Box::new(EmptyComponent),
        );
        prompt.move_end(false).unwrap();
        assert_eq!(prompt.state.lock().selected_decision(), TrustDecision::TrustOnce);
        prompt.move_end(true).unwrap();
        assert_eq!(prompt.state.lock().selected_decision(), TrustDecision::Skip);
        prompt.move_home(false).unwrap();
        assert_eq!(prompt.state.lock().selected_decision(), TrustDecision::Skip);
        prompt.move_home(true).unwrap();
        assert_eq!(prompt.state.lock().selected_decision(), TrustDecision::TrustOnce);
    }

    #[tokio::test]
    async fn test_render_inline_and_fullscreen() {
        let service = test_service().await;
        for inline in [true, false] {
            let mut prompt = TrustPromptComponent::new(
                service.clone(),
                Theme::default(),
                inline,
                vec![sample_pending()],
                Box::new(EmptyComponent),
            );
            let height = if inline { prompt.min_inline_height() } else { 24 };
            let mut terminal = Terminal::new(TestBackend::new(80, height)).unwrap();
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    prompt.render(frame, area);
                })
                .unwrap();
        }
    }

    #[test]
    fn test_wrapped_line_count_accounts_for_long_lines() {
        let lines = vec![
            Line::from("short"),
            Line::from("git for-each-ref --format='%(refname:short)' refs/heads refs/remotes/origin"),
        ];
        assert_eq!(wrapped_line_count(&lines, 20), 5);
        assert_eq!(wrapped_line_count(&lines, 100), 2);
    }
}
