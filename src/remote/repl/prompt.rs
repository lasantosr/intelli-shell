//! Prompt formatting engine, Reedline prompt adapter, and remote telemetry resolution for remote REPL sessions.
//!
//! Provides decoupled, testable prompt templating for left, right, and indicator
//! prompts, supporting local client tokens, standard remote tokens, and dynamic
//! telemetry extensions with full theme styling support.

use std::{borrow::Cow, collections::HashMap, time::Duration};

use crossterm::style::{Attribute, ContentStyle};
use reedline::{
    Color, DEFAULT_MULTILINE_INDICATOR, DEFAULT_NORMAL_PROMPT_INDICATOR, DEFAULT_SELECT_PROMPT_INDICATOR, Prompt,
    PromptEditMode, PromptHelixMode, PromptHistorySearch, PromptHistorySearchStatus, PromptViMode,
};

use crate::{
    config::{
        BuiltinPromptToken, PromptSegment, PromptTemplate, RemoteElementConfig, RemotePromptElementsConfig, Theme,
    },
    remote::{protocol::sanitize_telemetry_value, session::RemoteContext},
};

/// Custom Reedline [`Prompt`] implementation rendering remote session context.
#[derive(Clone)]
pub struct RemotePrompt {
    /// Left prompt segment (e.g., `user@host:cwd `).
    pub left: String,
    /// Right prompt segment (e.g., git branch, exit code, execution duration).
    pub right: String,
    /// Prompt indicator for regular edit mode (e.g., `> `).
    pub indicator: String,
}

impl Prompt for RemotePrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.left)
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.right)
    }

    fn render_prompt_indicator(&self, prompt_mode: PromptEditMode) -> Cow<'_, str> {
        match prompt_mode {
            PromptEditMode::Default
            | PromptEditMode::Emacs
            | PromptEditMode::Vi(PromptViMode::Insert)
            | PromptEditMode::Helix(PromptHelixMode::Insert) => Cow::Borrowed(&self.indicator),
            PromptEditMode::Vi(PromptViMode::Normal) | PromptEditMode::Helix(PromptHelixMode::Normal) => {
                DEFAULT_NORMAL_PROMPT_INDICATOR.into()
            }
            PromptEditMode::Vi(PromptViMode::Visual) | PromptEditMode::Helix(PromptHelixMode::Select) => {
                DEFAULT_SELECT_PROMPT_INDICATOR.into()
            }
            PromptEditMode::Custom(ref s) => format!("({s})").into(),
        }
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed(DEFAULT_MULTILINE_INDICATOR)
    }

    fn render_prompt_history_search_indicator(&self, history_search: PromptHistorySearch) -> Cow<'_, str> {
        let prefix = match history_search.status {
            PromptHistorySearchStatus::Passing => "",
            PromptHistorySearchStatus::Failing => "failing ",
        };
        Cow::Owned(format!("({prefix}reverse-search: {}) ", history_search.term))
    }

    fn get_prompt_color(&self) -> Color {
        Color::Default
    }

    fn get_prompt_multiline_color(&self) -> Color {
        Color::Default
    }

    fn get_indicator_color(&self) -> Color {
        Color::Default
    }

    fn get_prompt_right_color(&self) -> Color {
        Color::Default
    }
}

/// Contextual state used to format dynamic prompt templates.
#[derive(Clone)]
pub struct PromptContext<'a> {
    /// Remote session context (user, host, shell, cwd)
    pub remote_context: &'a RemoteContext,
    /// Numeric exit status code of the last executed command
    pub last_exit_code: i32,
    /// Wall-clock execution duration of the last executed command
    pub last_duration: Option<Duration>,
    /// Remote telemetry key-value pairs captured via OSC 1337 sequences
    pub telemetry: &'a HashMap<String, String>,
    /// Active theme used for default element color styling
    pub theme: Option<&'a Theme>,
}

impl<'a> std::fmt::Debug for PromptContext<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PromptContext")
            .field("remote_context", &self.remote_context)
            .field("last_exit_code", &self.last_exit_code)
            .field("last_duration", &self.last_duration)
            .field("telemetry", &self.telemetry)
            .field("has_theme", &self.theme.is_some())
            .finish()
    }
}

impl<'a> PromptContext<'a> {
    /// Creates a new prompt context.
    pub fn new(
        remote_context: &'a RemoteContext,
        last_exit_code: i32,
        last_duration: Option<Duration>,
        telemetry: &'a HashMap<String, String>,
        theme: Option<&'a Theme>,
    ) -> Self {
        Self {
            remote_context,
            last_exit_code,
            last_duration,
            telemetry,
            theme,
        }
    }

    /// Resolves the effective style for an element.
    ///
    /// If an explicit custom color is configured on the element, it is applied directly.
    /// Otherwise, falls back to the style derived from the active [`Theme`], or a default
    /// neutral style if no theme is available.
    pub fn resolve_style(
        &self,
        custom_color: Option<ContentStyle>,
        theme_fallback: impl FnOnce(&Theme) -> ContentStyle,
    ) -> ContentStyle {
        if let Some(style) = custom_color {
            style
        } else if let Some(theme) = self.theme {
            theme_fallback(theme)
        } else {
            ContentStyle::default()
        }
    }
}

/// Formatter that interpolates built-in and extensible telemetry tokens into prompt strings.
pub struct PromptFormatter;

impl PromptFormatter {
    /// Formats an optional duration into a concise, human-readable string (e.g. `120ms`, `1.4s`, `2m 15s`).
    pub fn format_duration(duration: Option<Duration>) -> String {
        let Some(d) = duration else {
            return String::new();
        };

        let total_ms = d.as_millis();
        if total_ms < 1000 {
            format!("{total_ms}ms")
        } else if d.as_secs() < 60 {
            format!("{:.1}s", d.as_secs_f64())
        } else {
            let minutes = d.as_secs() / 60;
            let seconds = d.as_secs() % 60;
            format!("{minutes}m {seconds}s")
        }
    }

    /// Renders a pre-parsed [`PromptTemplate`] using the supplied context and element definitions.
    pub fn render_prompt(
        template: &PromptTemplate,
        context: &PromptContext<'_>,
        elements: &RemotePromptElementsConfig,
        use_color: bool,
    ) -> String {
        if template.is_empty() {
            return String::new();
        }

        let mut result = String::with_capacity(64);
        for segment in template.segments() {
            match segment {
                PromptSegment::Literal(lit) => result.push_str(lit),
                PromptSegment::Builtin(token) => {
                    if let Some(rendered) = Self::render_builtin(*token, elements, context, use_color) {
                        result.push_str(&rendered);
                    }
                }
                PromptSegment::Custom(name) => {
                    if let Some(custom_elem) = elements.custom.get(name.as_str())
                        && let Some(rendered) = Self::render_custom(custom_elem, name, context, use_color)
                    {
                        result.push_str(&rendered);
                    }
                }
            }
        }
        result
    }

    /// Renders a built-in prompt element with theme-aware styling.
    pub fn render_builtin(
        token: BuiltinPromptToken,
        elements: &RemotePromptElementsConfig,
        context: &PromptContext<'_>,
        use_color: bool,
    ) -> Option<String> {
        let (formatted, style) = match token {
            BuiltinPromptToken::Cwd => {
                let cwd = context.remote_context.display_cwd();
                let style = context.resolve_style(elements.cwd.color, |t| {
                    let mut s = t.accent;
                    s.attributes.set(Attribute::Bold);
                    s
                });
                (format!("{}{cwd}{}", elements.cwd.prefix, elements.cwd.suffix), style)
            }
            BuiltinPromptToken::Date => {
                use std::fmt::Write;

                let now = chrono::Local::now();
                let mut date_str = String::new();
                if write!(date_str, "{}", now.format(&elements.date.format)).is_err() || date_str.is_empty() {
                    return None;
                }
                let style = context.resolve_style(elements.date.color, |t| t.secondary);
                (
                    format!("{}{date_str}{}", elements.date.prefix, elements.date.suffix),
                    style,
                )
            }
            BuiltinPromptToken::Duration => {
                let dur = Self::format_duration(context.last_duration);
                if dur.is_empty() {
                    return None;
                }
                let style = context.resolve_style(elements.duration.color, |t| t.secondary);
                (
                    format!("{}{dur}{}", elements.duration.prefix, elements.duration.suffix),
                    style,
                )
            }
            BuiltinPromptToken::ExitCode => {
                if elements.exit_code.hide_on_success && context.last_exit_code == 0 {
                    return None;
                }
                let exit_str = context.last_exit_code.to_string();
                let style = if context.last_exit_code == 0 {
                    context.resolve_style(elements.exit_code.ok_color, |t| t.secondary)
                } else {
                    context.resolve_style(elements.exit_code.error_color, |t| t.error)
                };
                (
                    format!("{}{exit_str}{}", elements.exit_code.prefix, elements.exit_code.suffix),
                    style,
                )
            }
            BuiltinPromptToken::Host => {
                let host = context.remote_context.host();
                let style = context.resolve_style(elements.host.color, |t| {
                    let mut s = t.comment;
                    s.attributes.set(Attribute::Bold);
                    s.attributes.unset(Attribute::Italic);
                    s
                });
                (format!("{}{host}{}", elements.host.prefix, elements.host.suffix), style)
            }
            BuiltinPromptToken::Shell => {
                let effective_shell = context.remote_context.effective_shell();
                let shell = effective_shell.name();
                let style = context.resolve_style(elements.shell.color, |t| t.secondary);
                (
                    format!("{}{shell}{}", elements.shell.prefix, elements.shell.suffix),
                    style,
                )
            }
            BuiltinPromptToken::User => {
                let user = context.remote_context.user()?;
                let style = context.resolve_style(elements.user.color, |t| {
                    let mut s = t.comment;
                    s.attributes.set(Attribute::Bold);
                    s.attributes.unset(Attribute::Italic);
                    s
                });
                (format!("{}{user}{}", elements.user.prefix, elements.user.suffix), style)
            }
        };

        if use_color {
            Some(format!("{}", style.apply(&formatted)))
        } else {
            Some(formatted)
        }
    }

    /// Renders a custom user-defined telemetry element with theme-aware styling.
    pub fn render_custom(
        element: &RemoteElementConfig,
        token_name: &str,
        context: &PromptContext<'_>,
        use_color: bool,
    ) -> Option<String> {
        let val = context.telemetry.get(token_name)?;
        if val.is_empty() {
            return None;
        }
        let sanitized = sanitize_telemetry_value(val);
        if sanitized.is_empty() {
            return None;
        }
        let style = context.resolve_style(element.color, |t| t.accent);
        let formatted = format!("{}{sanitized}{}", element.prefix, element.suffix);
        if use_color {
            Some(format!("{}", style.apply(&formatted)))
        } else {
            Some(formatted)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::parse_style, remote::shell::RemoteShell};

    fn create_test_context() -> (RemoteContext, HashMap<String, String>) {
        let mut ctx = RemoteContext::mock("alice@prod-server:22");
        ctx.set_cwd("/var/www/app".to_string());
        ctx.set_remote_shell(Some(RemoteShell::Zsh));
        let mut telemetry = HashMap::new();
        telemetry.insert("git_branch".to_string(), "main".to_string());
        telemetry.insert("k8s_ctx".to_string(), "production".to_string());
        (ctx, telemetry)
    }

    #[test]
    fn test_remote_prompt_rendering() {
        let prompt = RemotePrompt {
            left: "[sh] user@host:/var/log ".to_string(),
            right: String::new(),
            indicator: "> ".to_string(),
        };

        assert_eq!(prompt.render_prompt_left(), "[sh] user@host:/var/log ");
        assert_eq!(prompt.render_prompt_indicator(PromptEditMode::Default), "> ");
        assert_eq!(
            prompt.render_prompt_indicator(PromptEditMode::Vi(PromptViMode::Normal)),
            ": "
        );
        assert_eq!(
            prompt.render_prompt_indicator(PromptEditMode::Vi(PromptViMode::Visual)),
            "+ "
        );
        assert_eq!(prompt.render_prompt_right(), "");
        assert_eq!(prompt.render_prompt_multiline_indicator(), "::: ");

        let search = PromptHistorySearch {
            status: PromptHistorySearchStatus::Passing,
            term: "grep".to_string(),
        };
        assert_eq!(
            prompt.render_prompt_history_search_indicator(search),
            "(reverse-search: grep) "
        );

        let search_failing = PromptHistorySearch {
            status: PromptHistorySearchStatus::Failing,
            term: "nonexistent".to_string(),
        };
        assert_eq!(
            prompt.render_prompt_history_search_indicator(search_failing),
            "(failing reverse-search: nonexistent) "
        );

        assert_eq!(prompt.get_prompt_color(), Color::Default);
        assert_eq!(prompt.get_prompt_multiline_color(), Color::Default);
        assert_eq!(prompt.get_indicator_color(), Color::Default);
        assert_eq!(prompt.get_prompt_right_color(), Color::Default);
    }

    #[test]
    fn test_format_duration() {
        assert_eq!(PromptFormatter::format_duration(None), "");
        assert_eq!(PromptFormatter::format_duration(Some(Duration::from_millis(0))), "0ms");
        assert_eq!(
            PromptFormatter::format_duration(Some(Duration::from_millis(120))),
            "120ms"
        );
        assert_eq!(
            PromptFormatter::format_duration(Some(Duration::from_millis(1400))),
            "1.4s"
        );
        assert_eq!(PromptFormatter::format_duration(Some(Duration::from_secs(65))), "1m 5s");
    }

    #[test]
    fn test_render_prompt_plain_builtins_and_telemetry() {
        let (remote_context, telemetry) = create_test_context();
        let context = PromptContext {
            remote_context: &remote_context,
            last_exit_code: 0,
            last_duration: Some(Duration::from_millis(450)),
            telemetry: &telemetry,
            theme: None,
        };
        let mut elements = RemotePromptElementsConfig::default();
        elements.custom.insert(
            "git_branch".to_string(),
            RemoteElementConfig {
                prefix: "(".to_string(),
                suffix: ")".to_string(),
                ..Default::default()
            },
        );

        let template = PromptTemplate::new("{shell} {user}{host}:{cwd} {git_branch} {duration}");
        let rendered = PromptFormatter::render_prompt(&template, &context, &elements, false);
        assert_eq!(rendered, "[zsh] alice@prod-server:/var/www/app (main) (450ms)");

        let empty = PromptFormatter::render_prompt(&PromptTemplate::default(), &context, &elements, false);
        assert_eq!(empty, "");
    }

    #[test]
    fn test_render_prompt_right_with_exit_code() {
        let (remote_context, telemetry) = create_test_context();
        let context = PromptContext {
            remote_context: &remote_context,
            last_exit_code: 127,
            last_duration: Some(Duration::from_secs(3)),
            telemetry: &telemetry,
            theme: None,
        };
        let elements = RemotePromptElementsConfig::default();

        let template = PromptTemplate::new("{duration} [{exit_code}]");
        let rendered = PromptFormatter::render_prompt(&template, &context, &elements, false);
        assert_eq!(rendered, "(3.0s) [[127]]");
    }

    #[test]
    fn test_render_prompt_missing_telemetry_evaluates_empty() {
        let (remote_context, telemetry) = create_test_context();
        let context = PromptContext {
            remote_context: &remote_context,
            last_exit_code: 0,
            last_duration: None,
            telemetry: &telemetry,
            theme: None,
        };
        let mut elements = RemotePromptElementsConfig::default();
        elements.custom.insert(
            "nonexistent_token".to_string(),
            RemoteElementConfig {
                prefix: "[".to_string(),
                suffix: "]".to_string(),
                ..Default::default()
            },
        );

        let template = PromptTemplate::new("prefix {nonexistent_token} suffix");
        let rendered = PromptFormatter::render_prompt(&template, &context, &elements, false);
        assert_eq!(rendered, "prefix  suffix");
    }

    #[test]
    fn test_render_prompt_theme_inheritance_and_override() {
        let (remote_context, telemetry) = create_test_context();
        let theme = Theme::default();
        let context = PromptContext {
            remote_context: &remote_context,
            last_exit_code: 1,
            last_duration: None,
            telemetry: &telemetry,
            theme: Some(&theme),
        };

        // 1. Exit code 1 inherits error style (red)
        let elements = RemotePromptElementsConfig::default();
        let rendered = PromptFormatter::render_prompt(&PromptTemplate::new("{exit_code}"), &context, &elements, true);
        let expected_exit = format!("{}", theme.error.apply("[1]"));
        assert_eq!(rendered, expected_exit);

        // 2. Success exit code inherits secondary (dim), custom telemetry inherits accent (yellow)
        let success_ctx = PromptContext {
            remote_context: &remote_context,
            last_exit_code: 0,
            last_duration: None,
            telemetry: &telemetry,
            theme: Some(&theme),
        };
        let mut elements2 = RemotePromptElementsConfig::default();
        elements2.exit_code.hide_on_success = false;
        elements2.custom.insert(
            "git_branch".to_string(),
            RemoteElementConfig {
                prefix: "(".to_string(),
                suffix: ")".to_string(),
                ..Default::default()
            },
        );
        let success_rendered = PromptFormatter::render_prompt(
            &PromptTemplate::new("{exit_code} {git_branch}"),
            &success_ctx,
            &elements2,
            true,
        );
        let expected_ok = format!("{}", theme.secondary.apply("[0]"));
        assert!(success_rendered.contains(&expected_ok));
        let expected_telemetry = format!("{}", theme.accent.apply("(main)"));
        assert!(success_rendered.contains(&expected_telemetry));

        // 3. Explicit color override on custom element overrides theme accent
        let mut elements3 = RemotePromptElementsConfig::default();
        let custom_style = parse_style("bold magenta").unwrap();
        elements3.custom.insert(
            "git_branch".to_string(),
            RemoteElementConfig {
                prefix: "".to_string(),
                suffix: "".to_string(),
                color: Some(custom_style),
                ..Default::default()
            },
        );
        let rendered_override =
            PromptFormatter::render_prompt(&PromptTemplate::new("{git_branch}"), &context, &elements3, true);
        let expected_override = format!("{}", custom_style.apply("main"));
        assert_eq!(rendered_override, expected_override);
    }

    #[test]
    fn test_render_prompt_no_token_injection_in_values() {
        let (mut remote_context, telemetry) = create_test_context();
        remote_context.set_cwd("/var/data/{exit_code}".to_string());
        let context = PromptContext {
            remote_context: &remote_context,
            last_exit_code: 42,
            last_duration: None,
            telemetry: &telemetry,
            theme: None,
        };
        let elements = RemotePromptElementsConfig::default();
        let rendered = PromptFormatter::render_prompt(&PromptTemplate::new("cwd: {cwd}"), &context, &elements, false);
        assert_eq!(rendered, "cwd: /var/data/{exit_code}");
    }

    #[test]
    fn test_render_prompt_date_empty_suppresses_prefix_suffix() {
        let (remote_context, telemetry) = create_test_context();
        let context = PromptContext {
            remote_context: &remote_context,
            last_exit_code: 0,
            last_duration: None,
            telemetry: &telemetry,
            theme: None,
        };
        let mut elements = RemotePromptElementsConfig::default();
        elements.date.format = String::new();
        let rendered =
            PromptFormatter::render_prompt(&PromptTemplate::new("time: {date}!"), &context, &elements, false);
        assert_eq!(rendered, "time: !");
    }

    #[test]
    fn test_render_builtin_date_invalid_format_does_not_panic() {
        let (remote_context, telemetry) = create_test_context();
        let context = PromptContext {
            remote_context: &remote_context,
            last_exit_code: 0,
            last_duration: None,
            telemetry: &telemetry,
            theme: None,
        };
        let mut elements = RemotePromptElementsConfig::default();
        for invalid in ["%Q", "%H:%"] {
            elements.date.format = invalid.to_string();
            let rendered = PromptFormatter::render_builtin(BuiltinPromptToken::Date, &elements, &context, false);
            assert_eq!(rendered, None, "Expected None for invalid date format '{invalid}'");
        }
    }

    #[test]
    fn test_builtin_prompt_token_variants_and_parsing() {
        assert_eq!(BuiltinPromptToken::VARIANTS.len(), 7);
        let expected = ["cwd", "date", "duration", "exit_code", "host", "shell", "user"];
        for name in expected {
            let parsed: BuiltinPromptToken = name.parse().unwrap();
            assert_eq!(parsed.to_string(), name);
            assert_eq!(parsed.as_ref(), name);
        }

        assert!("git_branch".parse::<BuiltinPromptToken>().is_err());
        assert!("".parse::<BuiltinPromptToken>().is_err());
        assert!("unknown".parse::<BuiltinPromptToken>().is_err());

        let mut names: Vec<&str> = BuiltinPromptToken::all_names().collect();
        names.sort_unstable();
        assert_eq!(names, expected);
    }
}
