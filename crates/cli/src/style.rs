//! Terminal colour capability detection shared by the CLI and the TUI.

use std::ffi::OsString;

/// The colour level a terminal supports and the user allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorProfile {
    /// 24-bit RGB colour (`COLORTERM` is `truecolor` or `24bit` and `NO_COLOR` is unset).
    TrueColor,
    /// Standard 16-colour ANSI palette (colour allowed without 24-bit support).
    Ansi16,
    /// Zero colour escapes: text modifiers only (`NO_COLOR` set, `TERM=dumb`, or non-TTY CLI).
    Plain,
}

impl ColorProfile {
    /// Detects the colour profile for the full-screen TUI from `env`.
    ///
    /// Any `NO_COLOR` value (including empty) or `TERM=dumb` forces [`Self::Plain`].
    pub fn detect_tui(env: impl Fn(&str) -> Option<OsString>) -> Self {
        if env("NO_COLOR").is_some() || env("TERM").is_some_and(|term| term == "dumb") {
            return Self::Plain;
        }
        if env("COLORTERM").is_some_and(|colorterm| {
            colorterm.to_str().is_some_and(|value| {
                value.eq_ignore_ascii_case("truecolor") || value.eq_ignore_ascii_case("24bit")
            })
        }) {
            return Self::TrueColor;
        }
        Self::Ansi16
    }

    /// Detects the colour profile for line-oriented CLI output from `is_tty` and `env`.
    ///
    /// Non-TTY output always gets [`Self::Plain`] so pipes and scripts stay ANSI-free.
    #[allow(dead_code, reason = "used by CLI commands outside the TUI")]
    pub fn detect_cli(is_tty: bool, env: impl Fn(&str) -> Option<OsString>) -> Self {
        if !is_tty {
            return Self::Plain;
        }
        Self::detect_tui(env)
    }

    /// Whether the terminal can draw 24-bit half-block pixel cats.
    pub const fn supports_pixel_cats(self) -> bool {
        matches!(self, Self::TrueColor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of<'a>(
        colorterm: Option<&'a str>,
        no_color: Option<&'a str>,
        term: Option<&'a str>,
    ) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| match key {
            "COLORTERM" => colorterm.map(OsString::from),
            "NO_COLOR" => no_color.map(OsString::from),
            "TERM" => term.map(OsString::from),
            _ => None,
        }
    }

    #[test]
    fn tui_detection_maps_truecolor_ansi16_and_plain() {
        assert_eq!(
            ColorProfile::detect_tui(env_of(Some("truecolor"), None, Some("xterm-256color"))),
            ColorProfile::TrueColor
        );
        assert_eq!(
            ColorProfile::detect_tui(env_of(Some("24bit"), None, None)),
            ColorProfile::TrueColor
        );
        assert_eq!(
            ColorProfile::detect_tui(env_of(Some("256"), None, Some("xterm-256color"))),
            ColorProfile::Ansi16
        );
        assert_eq!(
            ColorProfile::detect_tui(env_of(None, None, None)),
            ColorProfile::Ansi16
        );
        assert_eq!(
            ColorProfile::detect_tui(env_of(Some("truecolor"), Some("1"), None)),
            ColorProfile::Plain
        );
        assert_eq!(
            ColorProfile::detect_tui(env_of(Some("24bit"), Some(""), None)),
            ColorProfile::Plain
        );
        assert_eq!(
            ColorProfile::detect_tui(env_of(Some("truecolor"), None, Some("dumb"))),
            ColorProfile::Plain
        );
    }

    #[test]
    fn cli_detection_disables_colour_when_not_a_tty() {
        assert_eq!(
            ColorProfile::detect_cli(false, env_of(Some("truecolor"), None, None)),
            ColorProfile::Plain
        );
        assert_eq!(
            ColorProfile::detect_cli(true, env_of(Some("truecolor"), None, None)),
            ColorProfile::TrueColor
        );
        assert_eq!(
            ColorProfile::detect_cli(true, env_of(None, None, None)),
            ColorProfile::Ansi16
        );
        assert_eq!(
            ColorProfile::detect_cli(true, env_of(Some("truecolor"), Some("1"), None)),
            ColorProfile::Plain
        );
    }

    #[test]
    fn only_truecolor_supports_pixel_cats() {
        assert!(ColorProfile::TrueColor.supports_pixel_cats());
        assert!(!ColorProfile::Ansi16.supports_pixel_cats());
        assert!(!ColorProfile::Plain.supports_pixel_cats());
    }
}
