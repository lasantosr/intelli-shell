//! Reedline editor and prompt adapter implementation.

use std::{
    io::Write,
    sync::{Arc, atomic::AtomicBool},
};

use crossterm::{
    cursor,
    event::{KeyCode, KeyModifiers},
    style,
    terminal::{self, ClearType},
};
use reedline::{
    Color, CwdAwareHinter, DEFAULT_MULTILINE_INDICATOR, DefaultHinter, EditCommand, Emacs, History, HistoryItem,
    Keybindings, Reedline, ReedlineEvent, ReedlineMenu, SearchDirection, SearchFilter, SearchQuery,
    default_emacs_keybindings,
};
use unicode_width::UnicodeWidthStr;

use super::{super::session::RemoteContext, history_menu::HistoryListMenu};
use crate::config::{Config, RemoteHinterMode, RemoteHistorySearchMode, ShellBinding, ShellHotkeys};

const HISTORY_MENU_NAME: &str = "history_menu";

/// Constructs a new [`Reedline`] line editor instance configured for remote REPL interaction.
///
/// Configures Emacs edit mode with custom hotkey chords, history exclusion prefix, break signal,
/// ANSI color support, optional current working directory, and the configured remote hinter.
pub fn build_line_editor(
    config: &Config,
    history: Box<dyn History>,
    cwd: Option<String>,
    break_signal: Arc<AtomicBool>,
    use_color: bool,
) -> Reedline {
    let keybindings = create_keybindings(&config.hotkeys, config.remote.history.search);
    let edit_mode = Box::new(Emacs::new(keybindings));

    let mut builder = Reedline::create()
        .with_edit_mode(edit_mode)
        .with_history(history)
        .with_history_exclusion_prefix(Some(" ".to_string()))
        .with_break_signal(break_signal)
        .with_ansi_colors(use_color)
        .with_cwd(cwd);

    if config.remote.history.search == RemoteHistorySearchMode::List {
        let history_menu = HistoryListMenu::new(HISTORY_MENU_NAME, &config.theme);
        builder = builder.with_menu(ReedlineMenu::HistoryMenu(Box::new(history_menu)));
    }

    let hint_style = Color::Default.dimmed();
    match config.remote.hinter.mode {
        RemoteHinterMode::None => {}
        RemoteHinterMode::Default => {
            let hinter = DefaultHinter::default()
                .with_min_chars(config.remote.hinter.min_chars)
                .with_style(hint_style);
            builder = builder.with_hinter(Box::new(hinter));
        }
        RemoteHinterMode::Cwd => {
            let hinter = CwdAwareHinter::default()
                .with_min_chars(config.remote.hinter.min_chars)
                .with_style(hint_style);
            builder = builder.with_hinter(Box::new(hinter));
        }
    }

    builder
}

/// Helper to create a [`HistoryItem`] populated with remote invocation working directory, hostname, exit status, and
/// duration.
pub fn create_remote_history_item(
    cmd: impl Into<String>,
    context: &RemoteContext,
    invocation_cwd: &str,
    exit_status: Option<i64>,
    duration: Option<std::time::Duration>,
) -> HistoryItem {
    let mut item = HistoryItem::from_command_line(cmd);
    item.cwd = Some(invocation_cwd.to_string());
    item.hostname = Some(context.host().to_string());
    item.exit_status = exit_status;
    item.duration = duration;
    item
}

/// Constructs Reedline [`Keybindings`] incorporating user-configured hotkeys.
///
/// Binds standard navigation chords alongside custom shortcuts for bookmark search (`Ctrl+Space`),
/// new bookmark creation, variable replacement, and command fixing.
pub fn create_keybindings(hotkeys: &ShellHotkeys, history_search: RemoteHistorySearchMode) -> Keybindings {
    let mut kb = default_emacs_keybindings();

    if history_search == RemoteHistorySearchMode::List {
        kb.add_binding(
            KeyModifiers::CONTROL,
            KeyCode::Char('r'),
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu(HISTORY_MENU_NAME.to_string()),
                ReedlineEvent::MenuNext,
            ]),
        );
    }

    // Bind Esc to exit reverse history search, close menus, clear selection, and otherwise clear the line buffer
    kb.add_binding(
        KeyModifiers::NONE,
        KeyCode::Esc,
        ReedlineEvent::UntilFound(vec![ReedlineEvent::Esc, ReedlineEvent::Edit(vec![EditCommand::Clear])]),
    );

    let mut bind_hotkey = |binding: &ShellBinding, action: &'static str| {
        let event = binding.to_key_event();
        let cmd = ReedlineEvent::ExecuteHostCommand(action.to_string());
        kb.add_binding(event.modifiers, event.code, cmd.clone());

        if let KeyCode::Char(c) = event.code {
            if c.is_ascii_uppercase() {
                kb.add_binding(event.modifiers, KeyCode::Char(c.to_ascii_lowercase()), cmd.clone());
            } else if c.is_ascii_lowercase() {
                kb.add_binding(event.modifiers, KeyCode::Char(c.to_ascii_uppercase()), cmd.clone());
            }
        }

        if event.modifiers.contains(KeyModifiers::CONTROL) {
            let is_ctrl_space = matches!(event.code, KeyCode::Char(' ') | KeyCode::Char('@') | KeyCode::Null);
            if is_ctrl_space {
                kb.add_binding(KeyModifiers::CONTROL, KeyCode::Char(' '), cmd.clone());
                kb.add_binding(KeyModifiers::CONTROL, KeyCode::Char('@'), cmd.clone());
                kb.add_binding(KeyModifiers::CONTROL, KeyCode::Null, cmd);
            }
        }
    };

    bind_hotkey(&hotkeys.search, "search");
    bind_hotkey(&hotkeys.bookmark, "new");
    bind_hotkey(&hotkeys.variable, "replace");
    bind_hotkey(&hotkeys.fix, "fix");

    kb
}

/// Retrieves the most recent command lines recorded in the local Reedline history.
pub(super) fn fetch_recent_history(line_editor: Option<&Reedline>, limit: usize) -> Vec<String> {
    if let Some(editor) = line_editor {
        let query = SearchQuery {
            direction: SearchDirection::Backward,
            start_time: None,
            end_time: None,
            start_id: None,
            end_id: None,
            limit: Some(limit as i64),
            filter: SearchFilter::anything(None),
        };
        if let Ok(mut items) = editor.history().search(query) {
            items.reverse();
            return items.into_iter().map(|it| it.command_line).collect();
        }
    }
    Vec::new()
}

/// Drains any pending terminal events accumulated in the crossterm event queue.
///
/// When transitioning between Reedline (line editor raw mode) and interactive TUI screens
/// (or returning back to the REPL prompt), unconsumed keystrokes (such as rapid presses or
/// trailing newlines) can remain in the terminal input buffer. Draining them ensures the TUI
/// doesn't immediately exit or trigger unintended actions upon launch, and keeps the subsequent
/// prompt clean.
pub(super) fn drain_crossterm_events() {
    while crossterm::event::poll(std::time::Duration::ZERO).unwrap_or(false) {
        let _ = crossterm::event::read();
    }
}

/// Calculates the number of terminal lines occupied by the prompt display string.
#[cfg(test)]
pub(super) fn prompt_line_count(prompt_display: &str) -> u16 {
    (prompt_display.bytes().filter(|&b| b == b'\n').count() + 1) as u16
}

fn wrapped_row_count(line_width: usize, terminal_width: Option<usize>) -> usize {
    match terminal_width {
        Some(w) => {
            if line_width == 0 {
                1
            } else {
                line_width.div_ceil(w)
            }
        }
        None => 1,
    }
}

/// Calculates the number of terminal rows occupied by `prompt_display` followed by `user_buf`,
/// accounting for explicit newlines, Reedline's multiline continuation indicator, and line wrapping at
/// `terminal_width`.
pub(super) fn prompt_and_buffer_line_count(prompt_display: &str, user_buf: &str, terminal_width: Option<u16>) -> u16 {
    let width = terminal_width.filter(|&w| w > 0).map(usize::from);
    let clean_prompt = strip_ansi_escapes::strip_str(prompt_display);
    let clean_buf = strip_ansi_escapes::strip_str(user_buf);
    let multiline_indicator_width = DEFAULT_MULTILINE_INDICATOR.width();

    let mut prompt_lines = clean_prompt.split('\n').peekable();
    let mut buf_lines = clean_buf.split('\n');
    let first_buf_line = buf_lines.next().unwrap_or("");

    let mut total: usize = 0;
    while let Some(p_line) = prompt_lines.next() {
        let line_width = if prompt_lines.peek().is_none() {
            p_line.width() + first_buf_line.width()
        } else {
            p_line.width()
        };
        total += wrapped_row_count(line_width, width);
    }

    for b_line in buf_lines {
        total += wrapped_row_count(multiline_indicator_width + b_line.width(), width);
    }

    u16::try_from(total).unwrap_or(u16::MAX).max(1)
}

/// Cleans the prompt area from the terminal display using the provided writer.
pub(super) fn clear_prompt_area<W: Write>(writer: &mut W, prompt_display: &str) {
    clear_prompt_area_with_buffer(writer, prompt_display, "", 0);
}

/// Cleans the prompt and user buffer area from the terminal display based on the cursor's byte offset.
pub(super) fn clear_prompt_area_with_buffer<W: Write>(
    writer: &mut W,
    prompt_display: &str,
    user_buf: &str,
    cursor_byte: usize,
) {
    let terminal_width = crossterm::terminal::size().ok().map(|(w, _)| w);
    clear_prompt_area_with_buffer_at(writer, prompt_display, user_buf, cursor_byte, terminal_width);
}

pub(super) fn clear_prompt_area_with_buffer_at<W: Write>(
    writer: &mut W,
    prompt_display: &str,
    user_buf: &str,
    cursor_byte: usize,
    terminal_width: Option<u16>,
) {
    let mut end = cursor_byte.min(user_buf.len());
    while end > 0 && !user_buf.is_char_boundary(end) {
        end -= 1;
    }
    let line_count = prompt_and_buffer_line_count(prompt_display, &user_buf[..end], terminal_width);
    if line_count > 1 {
        let _ = crossterm::execute!(
            writer,
            cursor::MoveUp(line_count - 1),
            cursor::MoveToColumn(0),
            terminal::Clear(ClearType::FromCursorDown),
        );
    } else {
        let _ = crossterm::execute!(
            writer,
            cursor::MoveToColumn(0),
            terminal::Clear(ClearType::FromCursorDown),
        );
    }
    let _ = writer.flush();
}

/// Cleans the prompt area (accounting for multi-line prompts) and prints the prompt,
/// optionally followed by an executed command line.
pub(super) fn print_prompt_and_command<W: Write>(writer: &mut W, prompt_display: &str, cmd: Option<&str>) {
    clear_prompt_area(writer, prompt_display);
    let _ = crossterm::execute!(writer, style::Print(prompt_display));
    if let Some(cmd) = cmd {
        let _ = crossterm::execute!(writer, style::Print(cmd), style::Print("\r\n"));
    }
    let _ = writer.flush();
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyEvent;

    use super::*;

    #[test]
    fn test_create_keybindings_includes_hotkeys() {
        let hotkeys = ShellHotkeys {
            search: ShellBinding::new(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL))
                .unwrap_or_else(|_| panic!("Valid hotkey")),
            bookmark: ShellBinding::new(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT))
                .unwrap_or_else(|_| panic!("Valid hotkey")),
            variable: ShellBinding::new(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT))
                .unwrap_or_else(|_| panic!("Valid hotkey")),
            fix: ShellBinding::new(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT))
                .unwrap_or_else(|_| panic!("Valid hotkey")),
        };

        let keybindings = create_keybindings(&hotkeys, RemoteHistorySearchMode::List);

        // Verify Ctrl+R opens/cycles the history menu in list mode
        assert_eq!(
            keybindings.find_binding(KeyModifiers::CONTROL, KeyCode::Char('r')),
            Some(ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu(HISTORY_MENU_NAME.to_string()),
                ReedlineEvent::MenuNext,
            ]))
        );

        // Verify inline mode preserves Reedline's default single-line reverse search
        let inline_keybindings = create_keybindings(&hotkeys, RemoteHistorySearchMode::Inline);
        assert_eq!(
            inline_keybindings.find_binding(KeyModifiers::CONTROL, KeyCode::Char('r')),
            Some(ReedlineEvent::SearchHistory)
        );

        // Verify search hotkey binding and chords
        assert_eq!(
            keybindings.find_binding(KeyModifiers::CONTROL, KeyCode::Char(' ')),
            Some(ReedlineEvent::ExecuteHostCommand("search".to_string()))
        );
        assert_eq!(
            keybindings.find_binding(KeyModifiers::CONTROL, KeyCode::Char('@')),
            Some(ReedlineEvent::ExecuteHostCommand("search".to_string()))
        );
        assert_eq!(
            keybindings.find_binding(KeyModifiers::CONTROL, KeyCode::Null),
            Some(ReedlineEvent::ExecuteHostCommand("search".to_string()))
        );

        // Verify bookmark, variable, fix bindings
        assert_eq!(
            keybindings.find_binding(KeyModifiers::ALT, KeyCode::Char('b')),
            Some(ReedlineEvent::ExecuteHostCommand("new".to_string()))
        );
        assert_eq!(
            keybindings.find_binding(KeyModifiers::ALT, KeyCode::Char('v')),
            Some(ReedlineEvent::ExecuteHostCommand("replace".to_string()))
        );
        assert_eq!(
            keybindings.find_binding(KeyModifiers::ALT, KeyCode::Char('f')),
            Some(ReedlineEvent::ExecuteHostCommand("fix".to_string()))
        );

        // Verify Esc key binding uses UntilFound so reverse history search / menus close before clearing buffer
        assert_eq!(
            keybindings.find_binding(KeyModifiers::NONE, KeyCode::Esc),
            Some(ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Esc,
                ReedlineEvent::Edit(vec![EditCommand::Clear])
            ]))
        );
        assert!(Color::Default.dimmed().is_dimmed);
    }

    #[test]
    fn test_prompt_line_count() {
        let single_line_prompt = "user@host:~$ ";
        assert_eq!(prompt_line_count(single_line_prompt), 1);

        let multi_line_prompt = "[bash] user@host:/var/log\n> ";
        assert_eq!(prompt_line_count(multi_line_prompt), 2);

        assert_eq!(prompt_line_count("[bash] user@host:~\n"), 2);
        assert_eq!(prompt_line_count("[bash] user@host:~\n> "), 2);
    }

    #[test]
    fn test_prompt_and_buffer_line_count() {
        // Multi-line user buffer without width wrapping
        assert_eq!(prompt_and_buffer_line_count("> ", "echo 1\necho 2", None), 2);
        assert_eq!(prompt_and_buffer_line_count("host\n> ", "echo 1\necho 2\n", None), 4);

        // Wrapping across terminal width
        assert_eq!(prompt_and_buffer_line_count("> ", "12345678", Some(10)), 1); // 2 + 8 = 10 -> 1 row
        assert_eq!(prompt_and_buffer_line_count("> ", "123456789", Some(10)), 2); // 2 + 9 = 11 -> 2 rows
        assert_eq!(prompt_and_buffer_line_count("host\n> ", "123456789", Some(10)), 3); // "host" (1) + "> 123456789" (2) = 3 rows

        // Zero width falls back to newline counting
        assert_eq!(prompt_and_buffer_line_count("> ", "123456789", Some(0)), 1);

        // ANSI color sequences do not inflate row count
        assert_eq!(
            prompt_and_buffer_line_count("\x1b[32muser@host\x1b[0m:~$ ", "ls", Some(20)),
            1
        );

        // Wide CJK characters occupy two display columns each
        assert_eq!(prompt_and_buffer_line_count("> ", "你好世界", Some(10)), 1); // 2 + 8 = 10 -> 1 row
        assert_eq!(prompt_and_buffer_line_count("> ", "你好世界a", Some(10)), 2); // 2 + 9 = 11 -> 2 rows

        // Multiline continuation lines include Reedline's 4-column "::: " indicator
        assert_eq!(prompt_and_buffer_line_count("> ", "1\n123456", Some(10)), 2); // "::: 123456" = 10 cols -> 1 row
        assert_eq!(prompt_and_buffer_line_count("> ", "1\n1234567", Some(10)), 3); // "::: 1234567" = 11 cols -> 2 rows
    }

    #[test]
    fn test_clear_prompt_area_from_cursor_does_not_overshoot_above_prompt() {
        let mut out = Vec::new();
        clear_prompt_area_with_buffer_at(&mut out, "> ", "12345678901234567890", 0, Some(10));
        let rendered = String::from_utf8(out).unwrap();
        assert!(
            !rendered.contains('A'),
            "Must not emit CSI MoveUp when cursor is on row 0: {rendered:?}"
        );

        // Cursor on row 1 (byte 8 -> "> 12345678" = 10 cols, row 0; byte 9 -> row 1) moves up 1 row, not 2
        let mut out_row1 = Vec::new();
        clear_prompt_area_with_buffer_at(&mut out_row1, "> ", "12345678901234567890", 9, Some(10));
        let rendered_row1 = String::from_utf8(out_row1).unwrap();
        assert!(
            rendered_row1.contains("\x1b[1A"),
            "Expected MoveUp(1) when cursor is on row 1, got: {rendered_row1:?}"
        );
    }
}
