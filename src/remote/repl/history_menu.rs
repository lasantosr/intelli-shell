//! Custom themed history list menu for Reedline (`Ctrl+R`).

use crossterm::style::{Attribute, Color as CrosstermColor, ContentStyle};
use reedline::{
    Color, Completer, Editor, InputMode, Menu, MenuBuilder, MenuEvent, MenuSettings, MenuTextStyle, OutputMode,
    Painter, Suggestion,
    menu_functions::{get_match_indices, replace_in_buffer, resolve_completer_input, style_suggestion},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::config::Theme;

const DEFAULT_MAX_VISIBLE_ROWS: usize = 10;

/// Single-column, themed history search menu with 1-line sliding scroll and match highlighting.
pub struct HistoryListMenu {
    settings: MenuSettings,
    colors: MenuTextStyle,
    highlight_symbol: String,
    inactive_prefix: String,
    active: bool,
    needs_refresh: bool,
    values: Vec<Suggestion>,
    selected: usize,
    scroll_offset: usize,
    saved_input: Option<String>,
    query: String,
    terminal_columns: u16,
    max_visible_rows: usize,
}

impl HistoryListMenu {
    /// Creates a new [`HistoryListMenu`] styled according to the active [`Theme`].
    pub fn new(name: &str, theme: &Theme) -> Self {
        let to_style = |cs: ContentStyle, fallback_bg: Option<CrosstermColor>| {
            let mut s = Color::Default.normal();
            if let Some(fg) = cs.foreground_color {
                s = s.fg(crossterm_color_to_reedline(fg));
            }
            if let Some(bg) = cs.background_color.or(fallback_bg) {
                s = s.on(crossterm_color_to_reedline(bg));
            }
            if cs.attributes.has(Attribute::Bold) {
                s = s.bold();
            }
            if cs.attributes.has(Attribute::Dim) {
                s = s.dimmed();
            }
            if cs.attributes.has(Attribute::Italic) {
                s = s.italic();
            }
            if cs.attributes.has(Attribute::Underlined) {
                s = s.underline();
            }
            if cs.attributes.has(Attribute::Reverse) {
                s = s.reverse();
            }
            s
        };

        let colors = MenuTextStyle {
            text_style: to_style(theme.primary, None),
            selected_text_style: to_style(theme.highlight_primary, theme.highlight),
            description_style: to_style(theme.comment, None),
            match_style: to_style(theme.accent, None),
            selected_match_style: to_style(theme.highlight_accent, theme.highlight),
        };

        let highlight_symbol = theme.highlight_symbol.clone();
        let inactive_prefix = " ".repeat(highlight_symbol.width());

        let menu = Self {
            settings: MenuSettings::default(),
            colors,
            highlight_symbol,
            inactive_prefix,
            active: false,
            needs_refresh: false,
            values: Vec::new(),
            selected: 0,
            scroll_offset: 0,
            saved_input: None,
            query: String::new(),
            terminal_columns: 80,
            max_visible_rows: DEFAULT_MAX_VISIBLE_ROWS,
        };

        menu.with_name(name).with_input_mode(InputMode::CursorPrefix)
    }

    fn visible_rows(&self, available_lines: u16) -> usize {
        self.values
            .len()
            .min(self.max_visible_rows)
            .min(available_lines as usize)
    }

    fn adjust_scroll(&mut self, visible_rows: usize) {
        if visible_rows == 0 || self.values.is_empty() {
            self.scroll_offset = 0;
            return;
        }
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + visible_rows {
            self.scroll_offset = self.selected + 1 - visible_rows;
        }
        let max_offset = self.values.len().saturating_sub(visible_rows);
        self.scroll_offset = self.scroll_offset.min(max_offset);
    }

    fn move_next(&mut self, step: usize, visible_rows: usize) {
        if self.values.is_empty() {
            return;
        }
        if step == 1 {
            self.selected = (self.selected + 1) % self.values.len();
        } else {
            self.selected = (self.selected + step).min(self.values.len() - 1);
        }
        self.adjust_scroll(visible_rows);
    }

    fn move_prev(&mut self, step: usize, visible_rows: usize) {
        if self.values.is_empty() {
            return;
        }
        if step == 1 {
            self.selected = if self.selected == 0 {
                self.values.len() - 1
            } else {
                self.selected - 1
            };
        } else {
            self.selected = self.selected.saturating_sub(step);
        }
        self.adjust_scroll(visible_rows);
    }

    fn refresh_values(&mut self, editor: &Editor, completer: &mut dyn Completer) {
        let (input, pos) = resolve_completer_input(editor, &mut self.saved_input, &self.settings);
        let result = completer.complete(&input, pos);
        self.values = result.suggestions().to_vec();
        self.query = input;
        self.selected = 0;
        self.scroll_offset = 0;
    }

    fn render_row(&self, suggestion: &Suggestion, is_selected: bool, use_ansi_coloring: bool) -> String {
        let prefix = if is_selected {
            &self.highlight_symbol
        } else {
            &self.inactive_prefix
        };
        let total_cols = self.terminal_columns as usize;
        let max_text_cols = total_cols.saturating_sub(prefix.width());
        let single_line = sanitize_single_line(suggestion.display_value());
        let truncated = truncate_to_width(&single_line, max_text_cols);

        if !use_ansi_coloring {
            return format!("{prefix}{truncated}");
        }

        let colors = &self.colors;
        let text_style = if is_selected {
            &colors.selected_text_style
        } else {
            &colors.text_style
        };
        let match_style = if is_selected {
            &colors.selected_match_style
        } else {
            &colors.match_style
        };

        let match_indices = get_match_indices(&truncated, &suggestion.match_indices, &self.query);
        let styled_text = style_suggestion(&truncated, &match_indices, text_style, match_style, None);
        let styled_prefix = text_style.paint(prefix);

        let used_cols = prefix.width() + truncated.width();
        let pad_cols = total_cols.saturating_sub(used_cols);
        if is_selected && pad_cols > 0 {
            let padding = text_style.paint(" ".repeat(pad_cols));
            format!("{styled_prefix}{styled_text}{padding}")
        } else {
            format!("{styled_prefix}{styled_text}")
        }
    }
}

impl MenuBuilder for HistoryListMenu {
    fn settings_mut(&mut self) -> &mut MenuSettings {
        &mut self.settings
    }
}

impl Menu for HistoryListMenu {
    fn settings(&self) -> &MenuSettings {
        &self.settings
    }

    fn is_active(&self) -> bool {
        self.active
    }

    fn set_active(&mut self, active: bool) {
        self.active = active;
    }

    fn clear_input(&mut self) {
        self.saved_input = None;
        self.query.clear();
    }

    fn reset_position(&mut self) {
        self.selected = 0;
        self.scroll_offset = 0;
    }

    fn menu_event(&mut self, event: MenuEvent) {
        let visible = self.max_visible_rows;
        match event {
            MenuEvent::Activate(_) => {
                self.active = true;
                self.saved_input = None;
                self.needs_refresh = true;
                self.selected = 0;
                self.scroll_offset = 0;
            }
            MenuEvent::Deactivate => {
                self.active = false;
                self.needs_refresh = false;
                self.clear_input();
            }
            MenuEvent::Edit(_) => {
                self.needs_refresh = true;
                self.selected = 0;
                self.scroll_offset = 0;
            }
            MenuEvent::NextElement | MenuEvent::MoveDown | MenuEvent::MoveRight => {
                self.move_next(1, visible);
            }
            MenuEvent::PreviousElement | MenuEvent::MoveUp | MenuEvent::MoveLeft => {
                self.move_prev(1, visible);
            }
            MenuEvent::NextPage => {
                self.move_next(visible.max(1), visible);
            }
            MenuEvent::PreviousPage => {
                self.move_prev(visible.max(1), visible);
            }
        }
    }

    fn can_quick_complete(&self) -> bool {
        false
    }

    fn can_partially_complete(
        &mut self,
        _values_updated: bool,
        _editor: &mut Editor,
        _completer: &mut dyn Completer,
    ) -> bool {
        false
    }

    fn update_values(&mut self, editor: &mut Editor, completer: &mut dyn Completer) {
        self.refresh_values(editor, completer);
    }

    fn update_working_details(&mut self, editor: &mut Editor, completer: &mut dyn Completer, painter: &Painter) {
        self.terminal_columns = painter.screen_width().max(1);
        if self.needs_refresh {
            self.needs_refresh = false;
            self.refresh_values(editor, completer);
        }
        let remaining = painter.remaining_lines().max(1) as usize;
        let visible = self.values.len().min(self.max_visible_rows).min(remaining);
        self.adjust_scroll(visible);
    }

    fn replace_in_buffer(&self, editor: &mut Editor) {
        let selected = self.values.get(self.selected).cloned();
        replace_in_buffer(selected, editor, Some(OutputMode::FullBuffer));
    }

    fn menu_required_lines(&self, _terminal_columns: u16) -> u16 {
        self.values.len().min(self.max_visible_rows) as u16
    }

    fn menu_string(&self, available_lines: u16, use_ansi_coloring: bool) -> String {
        let visible = self.visible_rows(available_lines);
        if visible == 0 {
            return String::new();
        }
        let end = (self.scroll_offset + visible).min(self.values.len());
        let mut out = String::new();
        for (idx, suggestion) in self.values[self.scroll_offset..end].iter().enumerate() {
            let actual_idx = self.scroll_offset + idx;
            out.push_str(&self.render_row(suggestion, actual_idx == self.selected, use_ansi_coloring));
            if actual_idx + 1 < end {
                out.push_str("\r\n");
            }
        }
        out
    }

    fn min_rows(&self) -> u16 {
        0
    }

    fn get_values(&self) -> &[Suggestion] {
        &self.values
    }
}

fn sanitize_single_line(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c })
        .filter(|c| !c.is_control())
        .collect()
}

fn truncate_to_width(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let mut width = 0;
    let mut end_byte = 0;
    for (idx, ch) in s.char_indices() {
        let ch_w = ch.width().unwrap_or(0);
        if width + ch_w > max_width {
            break;
        }
        width += ch_w;
        end_byte = idx + ch.len_utf8();
    }
    s[..end_byte].to_string()
}

fn crossterm_color_to_reedline(color: CrosstermColor) -> Color {
    match color {
        CrosstermColor::Reset => Color::Default,
        CrosstermColor::Black => Color::Black,
        CrosstermColor::DarkGrey => Color::DarkGray,
        CrosstermColor::Red => Color::LightRed,
        CrosstermColor::DarkRed => Color::Red,
        CrosstermColor::Green => Color::LightGreen,
        CrosstermColor::DarkGreen => Color::Green,
        CrosstermColor::Yellow => Color::LightYellow,
        CrosstermColor::DarkYellow => Color::Yellow,
        CrosstermColor::Blue => Color::LightBlue,
        CrosstermColor::DarkBlue => Color::Blue,
        CrosstermColor::Magenta => Color::LightMagenta,
        CrosstermColor::DarkMagenta => Color::Magenta,
        CrosstermColor::Cyan => Color::LightCyan,
        CrosstermColor::DarkCyan => Color::Cyan,
        CrosstermColor::White => Color::White,
        CrosstermColor::Grey => Color::LightGray,
        CrosstermColor::Rgb { r, g, b } => Color::Rgb(r, g, b),
        CrosstermColor::AnsiValue(v) => Color::Fixed(v),
    }
}

#[cfg(test)]
mod tests {
    use reedline::Span;

    use super::*;

    fn sample_suggestions(count: usize) -> Vec<Suggestion> {
        (0..count)
            .map(|i| Suggestion {
                value: format!("cd ~/dir-{i}"),
                span: Span::new(0, 0),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn test_history_list_menu_wraps_and_scrolls() {
        let theme = Theme::default();
        let mut menu = HistoryListMenu::new("history_menu", &theme);
        menu.max_visible_rows = 3;
        menu.values = sample_suggestions(5);
        menu.query = "cd".to_string();

        // Moving down past visible window scrolls 1 row at a time
        menu.menu_event(MenuEvent::NextElement);
        menu.menu_event(MenuEvent::NextElement);
        menu.menu_event(MenuEvent::NextElement);
        assert_eq!(menu.selected, 3);
        assert_eq!(menu.scroll_offset, 1);

        // Moving down from last item wraps to 0
        menu.menu_event(MenuEvent::NextElement);
        menu.menu_event(MenuEvent::NextElement);
        assert_eq!(menu.selected, 0);
        assert_eq!(menu.scroll_offset, 0);

        // Moving up from 0 wraps to last item
        menu.menu_event(MenuEvent::PreviousElement);
        assert_eq!(menu.selected, 4);
        assert_eq!(menu.scroll_offset, 2);
    }

    #[test]
    fn test_history_list_menu_renders_highlight_symbol_and_match_style() {
        let mut theme = Theme::default();
        theme.highlight_symbol = "» ".to_string();
        theme.accent.foreground_color = Some(CrosstermColor::Yellow);

        let mut menu = HistoryListMenu::new("history_menu", &theme);
        menu.terminal_columns = 40;
        menu.values = sample_suggestions(2);
        menu.query = "cd".to_string();

        let plain = menu.menu_string(10, false);
        let lines: Vec<&str> = plain.split("\r\n").collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "» cd ~/dir-0");
        assert_eq!(lines[1], "  cd ~/dir-1");

        let colored = menu.menu_string(10, true);
        assert!(colored.contains("» "));
        // Accent color (LightYellow = 93m) applied to matched "cd"
        assert!(colored.contains("\x1b[93m"), "Expected accent ANSI code in {colored:?}");
    }

    #[test]
    fn test_history_list_menu_refreshes_on_edit() {
        use reedline::{CompletionResult, UndoBehavior};

        struct PrefixFilterCompleter(Vec<&'static str>);
        impl Completer for PrefixFilterCompleter {
            fn complete(&mut self, line: &str, _pos: usize) -> CompletionResult {
                CompletionResult::fresh(
                    self.0
                        .iter()
                        .filter(|cmd| cmd.contains(line))
                        .map(|cmd| Suggestion {
                            value: (*cmd).to_string(),
                            span: Span::new(0, 0),
                            ..Default::default()
                        })
                        .collect::<Vec<_>>(),
                )
            }
        }

        let theme = Theme::default();
        let mut menu = HistoryListMenu::new("history_menu", &theme);
        let mut editor = Editor::default();
        let mut completer = PrefixFilterCompleter(vec!["ls -la", "cd /tmp", "git status"]);

        // Pre-filtering: text typed before pressing Ctrl+R filters immediately on Activate
        editor.edit_buffer(|buf| buf.insert_str("git"), UndoBehavior::CreateUndoPoint);
        menu.menu_event(MenuEvent::Activate(false));
        assert!(menu.needs_refresh);
        menu.needs_refresh = false;
        menu.refresh_values(&editor, &mut completer);
        assert_eq!(menu.get_values().len(), 1);
        assert_eq!(menu.get_values()[0].value, "git status");
        assert_eq!(menu.query, "git");

        // Typing further while menu is open continues filtering
        editor.edit_buffer(|buf| buf.insert_str(" st"), UndoBehavior::CreateUndoPoint);
        menu.menu_event(MenuEvent::Edit(false));
        assert!(menu.needs_refresh);
        menu.needs_refresh = false;
        menu.refresh_values(&editor, &mut completer);
        assert_eq!(menu.get_values().len(), 1);
        assert_eq!(menu.get_values()[0].value, "git status");
        assert_eq!(menu.query, "git st");
    }
}
