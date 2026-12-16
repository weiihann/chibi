//! Semantic TUI theme harmonized with the pixel cat's warm palette, safe on both dark and
//! light terminals and strictly colour-free under [`ColorProfile::Plain`].

use ratatui::style::{Color, Modifier, Style};

use crate::style::ColorProfile;

/// Primary warm orange brand accent.
pub const BRAND_ORANGE: Color = Color::Rgb(232, 138, 56);

/// Cat fur orange for secondary accents and keycaps.
pub const CAT_FUR: Color = Color::Rgb(244, 162, 89);

/// Light fur cream, paired only with [`CAT_OUTLINE`] as a self-backed highlight.
pub const CAT_CREAM: Color = Color::Rgb(251, 211, 141);

/// Dark warm outline brown, used as the selection highlight background in TrueColor.
pub const CAT_OUTLINE: Color = Color::Rgb(59, 42, 32);

/// Subtle warm gray-brown for card borders and horizontal rules.
pub const BORDER_WARM: Color = Color::Rgb(140, 124, 112);

/// Sage green for verified receipts and incoming value.
pub const SAGE_OK: Color = Color::Rgb(88, 176, 122);

/// Warm amber for outgoing value.
pub const AMBER_OUT: Color = Color::Rgb(218, 146, 74);

/// Warm gold for notices and non-fatal warnings.
pub const GOLD_WARN: Color = Color::Rgb(219, 166, 56);

/// Coral red for validation errors, reverts, mainnet refusal, and bait warnings.
pub const CORAL_ERR: Color = Color::Rgb(224, 96, 108);

/// Soft periwinkle blue for explorer links and informational highlights.
pub const PERIWINKLE: Color = Color::Rgb(126, 168, 224);

/// The TUI's semantic style palette for one [`ColorProfile`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    /// Active terminal colour capability.
    pub profile: ColorProfile,
}

impl Theme {
    /// Builds the theme for `profile`.
    pub const fn new(profile: ColorProfile) -> Self {
        Self { profile }
    }

    /// Brand title style (`chibi`).
    pub const fn brand(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(BRAND_ORANGE).add_modifier(Modifier::BOLD),
            ColorProfile::Ansi16 => Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ColorProfile::Plain => Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// Warm accent for active badges and emphasized totals.
    pub const fn accent(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(CAT_FUR),
            ColorProfile::Ansi16 => Style::new().fg(Color::Yellow),
            ColorProfile::Plain => Style::new(),
        }
    }

    /// Passive card border and rule style.
    pub const fn border(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(BORDER_WARM),
            ColorProfile::Ansi16 => Style::new().add_modifier(Modifier::DIM),
            ColorProfile::Plain => Style::new(),
        }
    }

    /// Focused modal and confirmation frame border style.
    pub const fn border_focus(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(BRAND_ORANGE),
            ColorProfile::Ansi16 => Style::new().fg(Color::Yellow),
            ColorProfile::Plain => Style::new(),
        }
    }

    /// Muted helper text, hints, and footer keys.
    pub const fn muted(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor | ColorProfile::Ansi16 | ColorProfile::Plain => {
                Style::new().add_modifier(Modifier::DIM)
            }
        }
    }

    /// Inactive form and detail field labels.
    pub const fn label(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor | ColorProfile::Ansi16 | ColorProfile::Plain => {
                Style::new().add_modifier(Modifier::DIM)
            }
        }
    }

    /// Focused field label, active marker, and modal title style.
    pub const fn label_focused(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(BRAND_ORANGE).add_modifier(Modifier::BOLD),
            ColorProfile::Ansi16 => Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ColorProfile::Plain => Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// Verified success status.
    pub const fn verified(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(SAGE_OK),
            ColorProfile::Ansi16 => Style::new().fg(Color::Green),
            ColorProfile::Plain => Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// Positive incoming value in history tables and details.
    pub const fn inflow(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(SAGE_OK),
            ColorProfile::Ansi16 => Style::new().fg(Color::Green),
            ColorProfile::Plain => Style::new(),
        }
    }

    /// Negative outgoing value in history tables and details.
    pub const fn outflow(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(AMBER_OUT),
            ColorProfile::Ansi16 => Style::new().fg(Color::Yellow),
            ColorProfile::Plain => Style::new(),
        }
    }

    /// Non-fatal warnings, notices, and backup cautions.
    pub const fn warning(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(GOLD_WARN),
            ColorProfile::Ansi16 => Style::new().fg(Color::Yellow),
            ColorProfile::Plain => Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// Validation errors, failed transfers, mainnet refusal, and bait warnings.
    pub const fn danger(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(CORAL_ERR),
            ColorProfile::Ansi16 => Style::new().fg(Color::Red),
            ColorProfile::Plain => Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// Explorer links and informational values.
    pub const fn info(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(PERIWINKLE),
            ColorProfile::Ansi16 => Style::new().fg(Color::Cyan),
            ColorProfile::Plain => Style::new().add_modifier(Modifier::UNDERLINED),
        }
    }

    /// Highlighted action keys in prompts and footers.
    pub const fn keycap(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new().fg(CAT_FUR).add_modifier(Modifier::BOLD),
            ColorProfile::Ansi16 => Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ColorProfile::Plain => Style::new().add_modifier(Modifier::BOLD),
        }
    }

    /// Selected row highlight for menus, pickers, and history tables.
    ///
    /// Pairs [`CAT_CREAM`] foreground with [`CAT_OUTLINE`] background in TrueColor and uses
    /// `REVERSED` in Ansi16 and Plain so selection stays legible on both dark and light themes.
    pub const fn selected_row(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor => Style::new()
                .fg(CAT_CREAM)
                .bg(CAT_OUTLINE)
                .add_modifier(Modifier::BOLD),
            ColorProfile::Ansi16 => {
                Style::new().add_modifier(Modifier::REVERSED.union(Modifier::BOLD))
            }
            ColorProfile::Plain => Style::new().add_modifier(Modifier::REVERSED),
        }
    }

    /// Text input caret style.
    #[allow(dead_code, reason = "used by cursor input rendering")]
    pub const fn cursor(self) -> Style {
        match self.profile {
            ColorProfile::TrueColor | ColorProfile::Ansi16 | ColorProfile::Plain => {
                Style::new().add_modifier(Modifier::REVERSED)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_theme_sets_zero_foreground_or_background_colours() {
        let theme = Theme::new(ColorProfile::Plain);
        let styles = [
            theme.brand(),
            theme.accent(),
            theme.border(),
            theme.border_focus(),
            theme.muted(),
            theme.label(),
            theme.label_focused(),
            theme.verified(),
            theme.inflow(),
            theme.outflow(),
            theme.warning(),
            theme.danger(),
            theme.info(),
            theme.keycap(),
            theme.selected_row(),
            theme.cursor(),
        ];
        for style in styles {
            assert_eq!((style.fg, style.bg), (None, None), "{style:?}");
        }
        assert!(
            theme
                .selected_row()
                .add_modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn selected_row_is_self_backed_in_truecolor_and_reversed_in_ansi16() {
        let tc = Theme::new(ColorProfile::TrueColor).selected_row();
        assert_eq!(tc.fg, Some(CAT_CREAM));
        assert_eq!(tc.bg, Some(CAT_OUTLINE));
        assert!(tc.add_modifier.contains(Modifier::BOLD));

        let ansi = Theme::new(ColorProfile::Ansi16).selected_row();
        assert_eq!((ansi.fg, ansi.bg), (None, None));
        assert!(ansi.add_modifier.contains(Modifier::REVERSED));
        assert!(ansi.add_modifier.contains(Modifier::BOLD));
    }
}
