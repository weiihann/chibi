//! Terminal colour capability detection and ANSI formatting shared by the CLI and the TUI.

use std::ffi::OsString;
use std::fmt;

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

/// Zero-allocation ANSI style wrappers for line-oriented CLI output.
///
/// Under [`ColorProfile::Plain`], every wrapper formats the raw inner value with zero escape
/// bytes so piped output and `NO_COLOR` stay strictly plain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CliStyle {
    profile: ColorProfile,
}

impl CliStyle {
    /// Builds CLI styling for `profile`.
    pub const fn new(profile: ColorProfile) -> Self {
        Self { profile }
    }

    /// Builds plain styling that emits zero ANSI escape bytes.
    pub const fn plain() -> Self {
        Self {
            profile: ColorProfile::Plain,
        }
    }

    /// Whether this style emits zero ANSI escape bytes.
    pub const fn is_plain(self) -> bool {
        matches!(self.profile, ColorProfile::Plain)
    }

    /// Bold warm brand orange accent (`232,138,56`).
    pub const fn brand<T: fmt::Display>(self, value: T) -> Styled<T> {
        let prefix = match self.profile {
            ColorProfile::TrueColor => "\x1b[1;38;2;232;138;56m",
            ColorProfile::Ansi16 => "\x1b[1;33m",
            ColorProfile::Plain => "",
        };
        Styled { value, prefix }
    }

    /// Sage green for running status, verified state, and incoming value (`88,176,122`).
    pub const fn verified<T: fmt::Display>(self, value: T) -> Styled<T> {
        let prefix = match self.profile {
            ColorProfile::TrueColor => "\x1b[38;2;88;176;122m",
            ColorProfile::Ansi16 => "\x1b[32m",
            ColorProfile::Plain => "",
        };
        Styled { value, prefix }
    }

    /// Warm amber for outgoing value (`218,146,74`).
    pub const fn outflow<T: fmt::Display>(self, value: T) -> Styled<T> {
        let prefix = match self.profile {
            ColorProfile::TrueColor => "\x1b[38;2;218;146;74m",
            ColorProfile::Ansi16 => "\x1b[33m",
            ColorProfile::Plain => "",
        };
        Styled { value, prefix }
    }

    /// Warm gold for non-fatal warnings and reset notices (`219,166,56`).
    pub const fn warning<T: fmt::Display>(self, value: T) -> Styled<T> {
        let prefix = match self.profile {
            ColorProfile::TrueColor => "\x1b[38;2;219;166;56m",
            ColorProfile::Ansi16 => "\x1b[33m",
            ColorProfile::Plain => "",
        };
        Styled { value, prefix }
    }

    /// Coral red for failed sends and address-poisoning bait warnings (`224,96,108`).
    pub const fn danger<T: fmt::Display>(self, value: T) -> Styled<T> {
        let prefix = match self.profile {
            ColorProfile::TrueColor => "\x1b[38;2;224;96;108m",
            ColorProfile::Ansi16 => "\x1b[31m",
            ColorProfile::Plain => "",
        };
        Styled { value, prefix }
    }

    /// Soft periwinkle blue for URLs and informational highlights (`126,168,224`).
    pub const fn info<T: fmt::Display>(self, value: T) -> Styled<T> {
        let prefix = match self.profile {
            ColorProfile::TrueColor => "\x1b[38;2;126;168;224m",
            ColorProfile::Ansi16 => "\x1b[36m",
            ColorProfile::Plain => "",
        };
        Styled { value, prefix }
    }

    /// Dim secondary metadata, coverage lines, and unproven `?` placeholders.
    pub const fn muted<T: fmt::Display>(self, value: T) -> Styled<T> {
        let prefix = match self.profile {
            ColorProfile::TrueColor | ColorProfile::Ansi16 => "\x1b[2m",
            ColorProfile::Plain => "",
        };
        Styled { value, prefix }
    }

    /// Bold emphasis without changing the foreground colour.
    pub const fn bold<T: fmt::Display>(self, value: T) -> Styled<T> {
        let prefix = match self.profile {
            ColorProfile::TrueColor | ColorProfile::Ansi16 => "\x1b[1m",
            ColorProfile::Plain => "",
        };
        Styled { value, prefix }
    }
}

/// A value paired with an optional ANSI SGR prefix that resets on display.
#[derive(Clone, Copy, Debug)]
pub struct Styled<T> {
    value: T,
    prefix: &'static str,
}

impl<T: fmt::Display> fmt::Display for Styled<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.prefix.is_empty() {
            fmt::Display::fmt(&self.value, f)
        } else {
            write!(f, "{}{}\x1b[0m", self.prefix, self.value)
        }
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

    #[test]
    fn cli_style_plain_emits_zero_escape_bytes() {
        let style = CliStyle::plain();
        assert!(style.is_plain());
        let samples = [
            style.brand("sepolia").to_string(),
            style.verified("ok").to_string(),
            style.outflow("-1.00 ETH").to_string(),
            style.warning("warn").to_string(),
            style.danger("err").to_string(),
            style.info("http://127.0.0.1:8545").to_string(),
            style.muted("dim").to_string(),
            style.bold("alice.eth").to_string(),
        ];
        assert_eq!(
            samples,
            [
                "sepolia",
                "ok",
                "-1.00 ETH",
                "warn",
                "err",
                "http://127.0.0.1:8545",
                "dim",
                "alice.eth",
            ]
        );
        for sample in samples {
            assert!(!sample.contains('\x1b'), "{sample:?}");
        }
    }

    #[test]
    fn cli_style_truecolor_and_ansi16_emit_expected_escapes() {
        let tc = CliStyle::new(ColorProfile::TrueColor);
        assert!(!tc.is_plain());
        assert_eq!(
            tc.brand("chibi").to_string(),
            "\x1b[1;38;2;232;138;56mchibi\x1b[0m"
        );
        assert_eq!(
            tc.verified("ok").to_string(),
            "\x1b[38;2;88;176;122mok\x1b[0m"
        );
        assert_eq!(
            tc.outflow("-1").to_string(),
            "\x1b[38;2;218;146;74m-1\x1b[0m"
        );
        assert_eq!(tc.warning("w").to_string(), "\x1b[38;2;219;166;56mw\x1b[0m");
        assert_eq!(tc.danger("e").to_string(), "\x1b[38;2;224;96;108me\x1b[0m");
        assert_eq!(tc.info("u").to_string(), "\x1b[38;2;126;168;224mu\x1b[0m");
        assert_eq!(tc.muted("m").to_string(), "\x1b[2mm\x1b[0m");
        assert_eq!(tc.bold("b").to_string(), "\x1b[1mb\x1b[0m");

        let ansi = CliStyle::new(ColorProfile::Ansi16);
        assert!(!ansi.is_plain());
        assert_eq!(ansi.brand("chibi").to_string(), "\x1b[1;33mchibi\x1b[0m");
        assert_eq!(ansi.verified("ok").to_string(), "\x1b[32mok\x1b[0m");
        assert_eq!(ansi.outflow("-1").to_string(), "\x1b[33m-1\x1b[0m");
        assert_eq!(ansi.warning("w").to_string(), "\x1b[33mw\x1b[0m");
        assert_eq!(ansi.danger("e").to_string(), "\x1b[31me\x1b[0m");
        assert_eq!(ansi.info("u").to_string(), "\x1b[36mu\x1b[0m");
        assert_eq!(ansi.muted("m").to_string(), "\x1b[2mm\x1b[0m");
        assert_eq!(ansi.bold("b").to_string(), "\x1b[1mb\x1b[0m");
    }
}
