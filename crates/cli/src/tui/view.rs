//! Turning the [`App`] into a [`View`] and drawing it with ratatui. Reads the state; changes
//! nothing.

use std::fmt::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use alloy_primitives::{Address, U256};
use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Padding, Paragraph, Wrap};

use super::app::{
    App, BACKUP_WARNING, Choice, ClipboardWrite, Entry, Field, HistoryView, NoticeKind, Overlay,
    PAUSED, ReceiveItem, ReceiveModal, ResolveState, SIDE_CAT_COLUMNS, Screen, SendState, Sending,
    UnlockOrigin, show,
};
use super::cat::{self, Pose};
use super::input::{SecretInput, TextInput};
use super::theme::Theme;
use super::transfer::{Asset, Fee};
use crate::activity::{self, AMOUNT_COLUMNS, Cells, DetailLine, format_units};

/// Log lines the log pane shows at most.
pub const LOG_PANE_LINES: u16 = 10;

/// The narrowest terminal the card is drawn on; narrower ones get the borderless layout.
const CARD_MIN_WIDTH: u16 = 44;

/// The shortest terminal the card is drawn on; shorter ones get the borderless layout.
const CARD_MIN_HEIGHT: u16 = 14;

/// The card's widest.
const CARD_MAX_WIDTH: u16 = 120;

/// The card's tallest without the log pane.
const CARD_MAX_HEIGHT: u16 = 36;

/// The largest pixel cat scale.
const MAX_CAT_SCALE: usize = 2;

/// The widest ASCII cat frame, so a centered ASCII cat holds still as it animates.
const ASCII_CAT_COLUMNS: u16 = 13;

/// The token row's hint while some pinned key is not held yet.
const TOKENS_UNPROVEN: &str = "more tokens appear once their balances are proven";

/// The token list's title.
const PICKER_TITLE: &str = "choose a token";

/// The token list's keys, on its bottom border.
const PICKER_KEYS: &str = "type to filter · Enter pick · Esc cancel";

/// The columns between a form row's values on one line.
const VALUE_GAP: &str = "   ";

/// A backup row's bytes: three columns of a 2-digit number and a word padded to 10.
const BACKUP_ROW_BYTES: usize = 3 * 16;

/// The dozing cat while waiting for a state peer: it breathes, then peeks.
const DOZING: [[&str; 4]; 3] = [
    ["  /\\_/\\", " ( -.- )  z", "  > ^ <", " (\")_(\")"],
    ["  /\\_/\\", " ( -.- )  zZ", "  > ^ <", " (\")_(\")"],
    ["  /\\_/\\", " ( o.- )", "  > ^ <", " (\")_(\")"],
];

/// The cat perking up at its first state peer, sparkles twinkling.
const EXCITED: [[&str; 4]; 2] = [
    ["*  /\\_/\\   *", "  ( ^o^ )", "*  > ^ <   *", "  (\")_(\")"],
    [
        "+  /\\_/\\   +",
        "  ( ^O^ )  *",
        "+  > ^ <   +",
        "  (\")_(\")",
    ],
];

/// The cat asleep while no state peer is connected.
const SLEEPY: [[&str; 4]; 2] = [
    ["  /\\_/\\", " ( u.u )  zzz", "  > ^ <", " (\")_(\")"],
    ["  /\\_/\\", " ( u.u )  ZZZ", "  > ^ <", " (\")_(\")"],
];

/// The cat at a verified successful receipt.
const HAPPY: [&str; 4] = ["  /\\_/\\", " ( ^.^ )  ~", "  > ^ <", " (\")_(\")"];

/// The cat at a failed receipt.
const SAD: [&str; 4] = ["  /\\_/\\", " ( ;.; )", "  > ^ <", " (\")_(\")"];

/// Braille spinner frames shown while scrypt unlocks or encrypts a keystore.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Hint appended to persistent dismissible notices when it fits on one line.
const DISMISS_HINT: &str = " · Esc dismiss";

/// A footer shortcut: keycap label and short action description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeyHint {
    key: &'static str,
    label: &'static str,
}

impl KeyHint {
    const fn new(key: &'static str, label: &'static str) -> Self {
        Self { key, label }
    }

    fn width(self) -> usize {
        self.key.chars().count() + 1 + self.label.chars().count()
    }
}

/// Telemetry and identity data used to budget card border titles against the rendered width.
#[derive(Clone, Debug)]
struct CardChrome {
    network: String,
    identity: HeaderIdentity,
    status: HeaderStatus,
    rpc_url: Option<String>,
    pending_tx: bool,
}

/// Identity segment on the card's top-left border, degrading cleanly as width narrows.
#[derive(Clone, Debug)]
enum HeaderIdentity {
    None,
    Watching,
    Account {
        name: Option<String>,
        full: String,
        short: String,
    },
}

/// Live telemetry segment on the card's top-right border.
#[derive(Clone, Debug)]
enum HeaderStatus {
    Omitted,
    Waiting {
        peers: usize,
    },
    Anchoring {
        peers: usize,
    },
    Paused {
        peers: usize,
    },
    Proving {
        head: u64,
        held: usize,
        total: usize,
    },
    Synced {
        head: u64,
        state_peers: usize,
        peers: usize,
    },
}

/// A rendered notice ready for draw-time layout.
#[derive(Clone, Debug)]
struct NoticeView {
    kind: NoticeKind,
    text: String,
    dismissible: bool,
}

/// Window of buffered tracing lines for the open log drawer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogSnapshot {
    /// Visible lines, oldest first.
    pub lines: Vec<String>,
    /// Total lines currently held in the log buffer.
    pub total: usize,
    /// Clamped lines scrolled up from the newest line (`0` = live tail).
    pub offset_from_bottom: usize,
}

impl LogSnapshot {
    /// Slices `all` into a window of at most `visible` lines, `offset_from_bottom` lines above
    /// the newest line.
    #[cfg(test)]
    pub fn from_slice(all: &[String], visible: usize, offset_from_bottom: usize) -> Self {
        let total = all.len();
        let max_offset = total.saturating_sub(visible);
        let clamped = offset_from_bottom.min(max_offset);
        let end = total.saturating_sub(clamped);
        let start = end.saturating_sub(visible);
        Self {
            lines: all[start..end].to_vec(),
            total,
            offset_from_bottom: clamped,
        }
    }
}

/// Rendered log drawer state carried by [`View`].
#[derive(Clone, Debug)]
struct LogView {
    snapshot: LogSnapshot,
    focused: bool,
}

/// A centered modal drawn over the active body.
#[derive(Clone, Debug)]
enum Modal {
    Receive {
        lines: Vec<Line<'static>>,
        bottom: &'static str,
    },
    Help {
        rows: Vec<Row>,
        scroll: usize,
    },
}

/// What the screen shows, built from the [`App`] on the control loop and drawn on the render
/// thread. Passwords and typed secrets are already masked; the one secret it can hold is the
/// new recovery phrase on Backup, gone with the next view sent.
#[derive(Clone, Debug)]
pub struct View {
    theme: Theme,
    header: Line<'static>,
    chrome: CardChrome,
    body: Body,
    modal: Option<Modal>,
    /// The keys the footer names, packed into rows when drawn.
    keys: Vec<KeyHint>,
    notice: Option<NoticeView>,
    /// Buffered log window and focus state while the log drawer is open.
    logs: Option<LogView>,
    /// Latest requested OSC-52 clipboard write, deduplicated by `seq` on the render thread.
    clipboard: Option<ClipboardWrite>,
}

/// What the body shows.
#[derive(Clone, Debug)]
enum Body {
    /// A cat with a few lines under it, centered in the body: Waiting, Excited, Paused, and
    /// Sending once the receipt is verified.
    Scene { cat: Cat, lines: Vec<Line<'static>> },
    /// Rows from the top left: setup, unlock, the form, and Sending until the receipt is
    /// verified.
    Page {
        rows: Vec<Row>,
        /// The idle cat's frame, drawn right of the form where it fits.
        side: Option<u32>,
        /// The token list, drawn over the form.
        picker: Option<Popup>,
        /// The account's newest activities, under the rows where they fit.
        recent: Option<Recent>,
    },
    /// The transfer confirmation box: Review.
    Review {
        title: &'static str,
        lines: Vec<Line<'static>>,
    },
    /// The watched addresses, viewport scroll derived from `selected`: Watching.
    Watch {
        /// One row per watched address.
        addresses: Vec<Row>,
        /// The index in `addresses` of the selected address.
        selected: usize,
        /// The rows under the addresses.
        after: Vec<Row>,
        /// The idle cat's frame, drawn right of the list where it fits.
        side: Option<u32>,
        /// The account's newest activities, under the list where they fit.
        recent: Option<Recent>,
    },
    /// The history pane: `head` from the top left, then the table, scrolled so its selected
    /// row shows.
    History { head: Vec<Row>, table: Table },
    /// One entry's details under a top/counter row: the display rows of `rows` from display row
    /// `first` on, scrolled no further than the last row showing at the bottom.
    Detail { rows: Vec<Row>, first: usize },
}

/// The account's newest entries shown under a page, in the rows it leaves.
#[derive(Clone, Debug)]
struct Recent {
    heading: Line<'static>,
    /// The entries, newest first; `None` when none is recorded.
    table: Option<Table>,
}

impl Recent {
    /// A blank line, the heading and as many whole table rows as fit in `room` rows of a
    /// body `width` columns wide; none unless the heading, the table's heading and one row
    /// fit.
    fn fitted(self, width: u16, room: usize, theme: Theme) -> Vec<Line<'static>> {
        let heading = Paragraph::new(vec![self.heading.clone()])
            .wrap(Wrap { trim: false })
            .line_count(width);
        let body = match &self.table {
            Some(table) => table.lines(usize::from(width), theme),
            None => vec![Line::styled("  no activity recorded yet", theme.muted())],
        };
        let fits = room.saturating_sub(1 + heading);
        if fits < body.len().min(2) {
            return Vec::new();
        }
        let mut lines = vec![Line::default(), self.heading];
        lines.extend(body.into_iter().take(fits));
        lines
    }
}

/// A column of the history table, in the order drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Column {
    Tx,
    Block,
    Age,
    From,
    To,
    Amount,
    Fee,
}

impl Column {
    const ALL: [Self; 7] = [
        Self::Tx,
        Self::Block,
        Self::Age,
        Self::From,
        Self::To,
        Self::Amount,
        Self::Fee,
    ];

    /// The columns a narrow body drops, first to last. Age, To and Amount always stay.
    const DROPPED: [Self; 4] = [Self::Block, Self::Fee, Self::From, Self::Tx];

    const fn heading(self) -> &'static str {
        match self {
            Self::Tx => "Txn Hash",
            Self::Block => "Block",
            Self::Age => "Age",
            Self::From => "From",
            Self::To => "To",
            Self::Amount => "Amount",
            Self::Fee => "Fee",
        }
    }

    const fn right_aligned(self) -> bool {
        match self {
            Self::Block | Self::Age | Self::Amount | Self::Fee => true,
            Self::Tx | Self::From | Self::To => false,
        }
    }

    fn cell(self, cells: &Cells) -> &str {
        match self {
            Self::Tx => &cells.tx,
            Self::Block => &cells.block,
            Self::Age => &cells.age,
            Self::From => &cells.from,
            Self::To => &cells.to,
            Self::Amount => &cells.amount,
            Self::Fee => &cells.fee,
        }
    }
}

/// The columns between two table columns.
const COLUMN_GAP: &str = "  ";

/// History entries as a table: one row per entry, each column as wide as its widest cell.
#[derive(Clone, Debug)]
struct Table {
    /// Each entry's cells, and whether it holds a zero transfer it did not send.
    rows: Vec<(Cells, bool)>,
    /// The row marked `▸` in the gutter; `None` in a table nothing is chosen from.
    selected: Option<usize>,
}

impl Table {
    fn new(entries: &[activity::Entry], selected: Option<usize>) -> Self {
        Self {
            rows: entries
                .iter()
                .map(|entry| (entry.cells.clone(), entry.warning))
                .collect(),
            selected,
        }
    }

    /// The dim heading line, then one line per row, for a body `width` columns wide. Whole
    /// columns drop in [`Column::DROPPED`] order until the rest fit; then Amount is cut.
    fn lines(&self, width: usize, theme: Theme) -> Vec<Line<'static>> {
        let mut columns: Vec<(Column, usize)> = Column::ALL
            .into_iter()
            .map(|column| {
                let widest = self
                    .rows
                    .iter()
                    .map(|(cells, _)| column.cell(cells).chars().count())
                    .fold(column.heading().len(), usize::max);
                let cap = if column == Column::Amount {
                    AMOUNT_COLUMNS
                } else {
                    usize::MAX
                };
                (column, widest.min(cap))
            })
            .collect();
        let total = |columns: &[(Column, usize)]| {
            2 + columns.iter().map(|(_, width)| width).sum::<usize>()
                + COLUMN_GAP.len() * columns.len().saturating_sub(1)
        };
        for dropped in Column::DROPPED {
            if total(&columns) <= width {
                break;
            }
            columns.retain(|(column, _)| *column != dropped);
        }
        let excess = total(&columns).saturating_sub(width);
        for (column, room) in &mut columns {
            if *column == Column::Amount {
                *room = room.saturating_sub(excess).max(1);
            }
        }
        let line = |gutter: &'static str, cells: Option<&Cells>, flagged: bool, chosen: bool| {
            let base = if chosen {
                theme.selected_row()
            } else {
                Style::new()
            };
            let mut spans = vec![Span::styled(gutter, base)];
            for (at, &(column, room)) in columns.iter().enumerate() {
                if at > 0 {
                    spans.push(Span::styled(COLUMN_GAP, base));
                }
                let text = cells.map_or(column.heading(), |cells| column.cell(cells));
                let shown = fit(
                    text,
                    room,
                    column.right_aligned(),
                    chosen || at + 1 < columns.len(),
                );
                let accent = cells.and_then(|_| {
                    if (flagged && column == Column::Amount) || text.starts_with('⚠') {
                        Some(theme.danger())
                    } else if column == Column::Amount && text.starts_with('+') {
                        Some(theme.inflow())
                    } else if column == Column::Amount && text.starts_with('-') {
                        Some(theme.outflow())
                    } else {
                        None
                    }
                });
                let style = accent.map_or(base, |accent| base.patch(accent));
                spans.push(Span::styled(shown, style));
            }
            cut_line(spans, width)
        };
        let mut lines = Vec::with_capacity(self.rows.len() + 1);
        lines.push(line("  ", None, false, false).style(theme.muted()));
        for (at, (cells, flagged)) in self.rows.iter().enumerate() {
            let chosen = self.selected == Some(at);
            let gutter = if chosen { "▸ " } else { "  " };
            lines.push(line(gutter, Some(cells), *flagged, chosen));
        }
        lines
    }
}

/// The `spans` cut to `width` columns, ending in `…` when cut.
fn cut_line(spans: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let columns: usize = spans.iter().map(|span| span.content.chars().count()).sum();
    if columns <= width {
        return Line::from(spans);
    }
    let mut room = width.saturating_sub(1);
    let mut cut = Vec::with_capacity(spans.len());
    for span in spans {
        let count = span.content.chars().count();
        if count < room {
            room -= count;
            cut.push(span);
            continue;
        }
        let text: String = span.content.chars().take(room).chain(['…']).collect();
        cut.push(Span::styled(text, span.style));
        break;
    }
    Line::from(cut)
}

/// `text` in `width` columns: cut with `…` when wider, right-aligned when `right`, and
/// padded with spaces when `pad`.
fn fit(text: &str, width: usize, right: bool, pad: bool) -> String {
    let columns = text.chars().count();
    if columns > width {
        let mut cut: String = text.chars().take(width.saturating_sub(1)).collect();
        cut.push('…');
        return cut;
    }
    if right {
        if text.is_empty() && !pad {
            String::new()
        } else {
            format!("{}{text}", " ".repeat(width - columns))
        }
    } else if pad {
        format!("{text}{}", " ".repeat(width - columns))
    } else {
        text.to_owned()
    }
}

/// A watch list laid out for a body of a given width, deriving its viewport scroll from
/// `selected`.
struct WatchList {
    /// Each address's lines and the body rows they take.
    addresses: Vec<(Vec<Line<'static>>, usize)>,
    /// The index in `addresses` of the selected address.
    selected: usize,
    /// The lines under the addresses.
    after: Vec<Line<'static>>,
    /// The body rows `after` takes.
    after_rows: usize,
}

impl WatchList {
    /// `addresses` with `selected` highlighted and `after` laid out for a body `width` columns
    /// wide.
    fn new(addresses: Vec<Row>, selected: usize, after: Vec<Row>, width: u16) -> Self {
        let lay_out = |rows: Vec<Row>| {
            let mut lines = Vec::new();
            for row in rows {
                row.lay_out(usize::from(width), &mut lines);
            }
            let height = Paragraph::new(lines.clone())
                .wrap(Wrap { trim: false })
                .line_count(width);
            (lines, height)
        };
        let selected = selected.min(addresses.len().saturating_sub(1));
        let addresses = addresses
            .into_iter()
            .map(|row| lay_out(vec![row]))
            .collect();
        let (after, after_rows) = lay_out(after);
        Self {
            addresses,
            selected,
            after,
            after_rows,
        }
    }

    /// What a body `height` rows tall shows starting from `first`: the end of the addresses
    /// shown, then whether it shows `↓ N more`, the top row and `after`.
    fn shown_from(&self, first: usize, height: u16) -> (usize, bool, bool, bool) {
        let len = self.addresses.len();
        let first = first.min(len);
        let room = usize::from(height).saturating_sub(1 + self.after_rows);
        let rest = &self.addresses[first..];
        if rest.iter().map(|(_, rows)| rows).sum::<usize>() <= room {
            return (len, false, true, true);
        }
        let room = room.saturating_sub(1);
        let mut used = 0;
        let mut end = first;
        for (_, rows) in rest {
            if used + rows > room {
                break;
            }
            used += rows;
            end += 1;
        }
        if end > first {
            return (end, end < len, true, true);
        }
        let mut room = usize::from(height);
        for (_, rows) in rest {
            if end > first && *rows > room {
                break;
            }
            room = room.saturating_sub(*rows);
            end += 1;
        }
        let down = end < len && room > 0;
        room -= usize::from(down);
        let top = room > 0;
        room -= usize::from(top);
        (end, down, top, self.after_rows <= room)
    }

    /// The smallest viewport start `first <= selected` that keeps `selected` visible in `height`.
    fn first_for(&self, height: u16) -> usize {
        if self.addresses.is_empty() {
            return 0;
        }
        (0..=self.selected)
            .find(|&first| self.shown_from(first, height).0 > self.selected)
            .unwrap_or(self.selected)
    }

    /// The page rows for a body `height` rows tall: a dim `↑ N more` (else a blank row), the
    /// addresses shown, a dim `↓ N more` when some below are hidden, then `after`.
    fn rows(mut self, height: u16, theme: Theme) -> Vec<Row> {
        let dim = theme.muted();
        let len = self.addresses.len();
        let first = self.first_for(height);
        let (end, down, top, after) = self.shown_from(first, height);
        let mut rows = Vec::new();
        if top {
            rows.push(Row::Text(if first > 0 {
                Line::styled(format!("  ↑ {first} more"), dim)
            } else {
                Line::default()
            }));
        }
        for (lines, _) in self.addresses.drain(first..end) {
            rows.extend(lines.into_iter().map(Row::Text));
        }
        if down {
            rows.push(Row::Text(Line::styled(
                format!("  ↓ {} more", len - end),
                dim,
            )));
        }
        if after {
            rows.extend(self.after.into_iter().map(Row::Text));
        }
        rows
    }
}

/// A page row.
#[derive(Clone, Debug)]
enum Row {
    /// A line word-wrapped to the body's width.
    Text(Line<'static>),
    /// A line in a style, wrapped at spaces, each continuation [`HANGING_INDENT`] in.
    Hanging(String, Style),
    /// A labelled row rendered with distinct label and value styles and hanging continuations.
    DetailField {
        label: &'static str,
        value: String,
        label_width: usize,
        label_style: Style,
        value_style: Style,
    },
    /// A form row: its label, then its values [`VALUE_GAP`] apart, each kept whole. A value
    /// that does not fit on the line starts the next one, under the first value.
    Form {
        label: Span<'static>,
        values: Vec<Span<'static>>,
        base: Style,
    },
}

impl Row {
    /// Pushes its lines for a body `width` columns wide.
    fn lay_out(self, width: usize, lines: &mut Vec<Line<'static>>) {
        let (label, values, base) = match self {
            Self::Text(line) => return lines.push(line),
            Self::Hanging(text, style) => {
                return lines.extend(
                    hanging(&text, width)
                        .into_iter()
                        .map(|line| line.style(style)),
                );
            }
            Self::DetailField {
                label,
                value,
                label_width,
                label_style,
                value_style,
            } => {
                return lines.extend(hanging_field(
                    label,
                    &value,
                    label_width,
                    label_style,
                    value_style,
                    width,
                ));
            }
            Self::Form {
                label,
                values,
                base,
            } => (label, values, base),
        };
        let mut line = Line::from(label);
        let indent = line.width();
        for (at, value) in values.into_iter().enumerate() {
            if at > 0 {
                if line.width() + VALUE_GAP.len() + value.width() <= width {
                    line.push_span(Span::styled(VALUE_GAP, base));
                } else {
                    lines.push(std::mem::replace(
                        &mut line,
                        Line::from(Span::styled(" ".repeat(indent), base)),
                    ));
                }
            }
            line.push_span(value);
        }
        lines.push(line);
    }
}

/// A scene's cat: frame `n` of a pixel cat pose, or an ASCII cat.
#[derive(Clone, Copy, Debug)]
enum Cat {
    Pixels { pose: Pose, n: u32 },
    Ascii([&'static str; 4]),
}

/// The token list drawn in a bordered box over the body, below one of its lines.
#[derive(Clone, Debug)]
struct Popup {
    /// The page row it opens below.
    below: usize,
    filter: Line<'static>,
    /// One line per match, or why there is none.
    rows: Vec<Line<'static>>,
    /// The highlighted entry of `rows`.
    highlighted: usize,
    hint: Option<Line<'static>>,
}

impl View {
    /// The screen for `app` at `now`, with `logs` in the log drawer when it is open.
    pub fn new(app: &App, logs: LogSnapshot, now: Instant) -> Self {
        let theme = Theme::new(app.color_profile);
        let log_view = app.log_drawer.is_open().then(|| LogView {
            snapshot: logs,
            focused: app.log_drawer.is_focused(),
        });
        Self {
            theme,
            header: header_line(app, theme),
            chrome: card_chrome(app),
            body: body(app, now, theme),
            modal: modal(app, theme),
            keys: keys(app),
            notice: notice_view(app),
            logs: log_view,
            clipboard: app.pending_clipboard.clone(),
        }
    }

    /// The latest requested OSC-52 clipboard write, if any.
    pub fn clipboard(&self) -> Option<&ClipboardWrite> {
        self.clipboard.as_ref()
    }
}

/// The number of visible content rows inside the open log drawer for `app`'s terminal size.
pub fn log_visible_lines(app: &App) -> usize {
    if !app.log_drawer.is_open() {
        return 0;
    }
    if app.width == 0 || app.height == 0 {
        return usize::from(LOG_PANE_LINES);
    }
    let theme = Theme::new(app.color_profile);
    let pane = log_pane(true);
    let area = inner(Rect::new(0, 0, app.width, app.height), pane);
    let notice = notice_view(app).map(|notice| notice_paragraph(&notice, area.width, theme));
    let keys = keys(app);
    let ([_, _, _, log_area], _) = split(area, &keys, notice.as_ref(), pane, theme);
    usize::from(log_area.height.saturating_sub(2))
}

/// The card in `area` with a log pane `pane` rows tall, `None` when `area` is too small for
/// one.
fn card(area: Rect, pane: u16) -> Option<Rect> {
    if area.width < CARD_MIN_WIDTH || area.height < CARD_MIN_HEIGHT {
        return None;
    }
    let width = (area.width - 4).min(CARD_MAX_WIDTH);
    let height = (area.height - 2).min(CARD_MAX_HEIGHT.saturating_add(pane));
    Some(Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    ))
}

/// Draws the whole screen: in a card titled with the header when the terminal has room for
/// one, else borderless under a header row.
pub fn draw(frame: &mut Frame<'_>, view: View) {
    let theme = view.theme;
    let pane = log_pane(view.logs.is_some());
    let screen = frame.area();
    if let Some(card) = card(screen, pane) {
        frame.render_widget(Clear, card);
        frame.render_widget(card_block(&view.chrome, card.width, theme), card);
    } else {
        frame.render_widget(
            Paragraph::new(view.header),
            Rect {
                height: screen.height.min(1),
                ..screen
            },
        );
    }
    let area = inner(screen, pane);
    let notice = view
        .notice
        .as_ref()
        .map(|notice| notice_paragraph(notice, area.width, theme));
    let (areas, footer) = split(area, &view.keys, notice.as_ref(), pane, theme);
    match view.body {
        Body::Scene { cat, lines } => scene(frame, cat, lines, areas[0]),
        Body::Page {
            rows,
            side,
            picker,
            recent,
        } => page(frame, rows, side, picker, recent, areas[0], theme),
        Body::Review { title, lines } => review_page(frame, title, lines, areas[0], theme),
        Body::Watch {
            addresses,
            selected,
            after,
            side,
            recent,
        } => {
            let list = WatchList::new(addresses, selected, after, area.width);
            let rows = list.rows(areas[0].height, theme);
            page(frame, rows, side, None, recent, areas[0], theme);
        }
        Body::History { head, table } => history_page(frame, head, &table, areas[0], theme),
        Body::Detail { rows, first } => detail_page(frame, rows, first, areas[0], theme),
    }
    if let Some(modal) = view.modal {
        draw_modal(frame, modal, areas[0], theme);
    }
    let [_, notice_area, footer_area, log_area] = areas;
    if let Some(paragraph) = notice {
        frame.render_widget(paragraph, notice_area);
    }
    frame.render_widget(footer, footer_area);
    if let Some(logs) = view.logs {
        draw_logs(frame, &logs, log_area, theme);
    }
}

/// Draws the level-tinted scrollable log drawer in `log_area`.
fn draw_logs(frame: &mut Frame<'_>, logs: &LogView, log_area: Rect, theme: Theme) {
    let shown = usize::from(log_area.height.saturating_sub(2));
    let all = &logs.snapshot.lines;
    let tail = &all[all.len().saturating_sub(shown)..];
    let total = logs.snapshot.total;
    let offset = logs.snapshot.offset_from_bottom;
    let title = if total == 0 {
        " log ".to_owned()
    } else if offset == 0 {
        if logs.focused {
            format!(" log · live ({total}) · ↑↓ scroll · Esc unfocus ")
        } else {
            format!(" log · live ({total}) · L scroll ")
        }
    } else {
        let end = total.saturating_sub(offset);
        let start = end.saturating_sub(tail.len()).saturating_add(1).min(end);
        if logs.focused {
            format!(" log · {start}–{end}/{total} (↑{offset}) · G live · Esc unfocus ")
        } else {
            format!(" log · {start}–{end}/{total} (↑{offset}) · L scroll ")
        }
    };
    let border_style = if logs.focused {
        theme.border_focus()
    } else {
        theme.border()
    };
    let title_style = if logs.focused {
        theme.label_focused()
    } else {
        theme.muted()
    };
    frame.render_widget(
        Paragraph::new(
            tail.iter()
                .map(|line| log_line(line, theme))
                .collect::<Vec<_>>(),
        )
        .block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(border_style)
                .title(Span::styled(title, title_style)),
        ),
        log_area,
    );
}

/// Styles a tracing log line by its level token (`ERROR`, `WARN`, `INFO`, `DEBUG`, `TRACE`).
fn log_line(line: &str, theme: Theme) -> Line<'static> {
    let mut offset = 0;
    for token in line.split_whitespace().take(3) {
        let rel = line[offset..].find(token).unwrap_or(0);
        let start = offset + rel;
        let end = start + token.len();
        match token {
            "ERROR" => return Line::styled(line.to_owned(), theme.danger()),
            "WARN" => return Line::styled(line.to_owned(), theme.warning()),
            "DEBUG" | "TRACE" => return Line::styled(line.to_owned(), theme.muted()),
            "INFO" => {
                let mut spans = Vec::with_capacity(3);
                if start > 0 {
                    spans.push(Span::raw(line[..start].to_owned()));
                }
                spans.push(Span::styled("INFO", theme.info()));
                if end < line.len() {
                    spans.push(Span::raw(line[end..].to_owned()));
                }
                return Line::from(spans);
            }
            _ => {}
        }
        offset = end;
    }
    Line::raw(line.to_owned())
}

/// The rows the log pane takes, borders included, when `open`.
const fn log_pane(open: bool) -> u16 {
    if open { LOG_PANE_LINES + 2 } else { 0 }
}

/// Extracts the identity, live telemetry, RPC URL, and pending-tx pill state for card borders.
fn card_chrome(app: &App) -> CardChrome {
    let identity = if app.watch_only() {
        HeaderIdentity::Watching
    } else if let Some(sender) = app.sender {
        HeaderIdentity::Account {
            name: app.balances.name.clone(),
            full: sender.to_checksum(None),
            short: activity::short(sender),
        }
    } else {
        HeaderIdentity::None
    };
    let status = header_status(app);
    let pending_tx =
        app.screen != Screen::Sending && app.sending.as_ref().is_some_and(Sending::in_flight);
    CardChrome {
        network: app.network.to_string(),
        identity,
        status,
        rpc_url: app.telemetry.rpc_url.clone(),
        pending_tx,
    }
}

/// Maps `app`'s screen and [`NodeTelemetry`](super::app::NodeTelemetry) to the top-right status.
fn header_status(app: &App) -> HeaderStatus {
    let t = &app.telemetry;
    match app.screen {
        Screen::Menu
        | Screen::Backup
        | Screen::Confirm
        | Screen::Import
        | Screen::Existing
        | Screen::Password
        | Screen::WatchAddress
        | Screen::Unlock => HeaderStatus::Omitted,
        Screen::Waiting => HeaderStatus::Waiting {
            peers: app.waiting.peers,
        },
        Screen::Excited => {
            if t.head == 0 {
                HeaderStatus::Anchoring {
                    peers: t.peers.max(app.waiting.peers),
                }
            } else if t.pinned_total > 0 && t.tokens_unproven() {
                HeaderStatus::Proving {
                    head: t.head,
                    held: t.pinned_held,
                    total: t.pinned_total,
                }
            } else {
                HeaderStatus::Synced {
                    head: t.head,
                    state_peers: t.state_peers,
                    peers: t.peers.max(t.state_peers),
                }
            }
        }
        Screen::Paused => HeaderStatus::Paused { peers: t.peers },
        Screen::Ready | Screen::Watching | Screen::Review | Screen::Sending => {
            if t.state_peers == 0 {
                HeaderStatus::Paused { peers: t.peers }
            } else if t.pinned_total > 0 && t.tokens_unproven() {
                HeaderStatus::Proving {
                    head: t.head,
                    held: t.pinned_held,
                    total: t.pinned_total,
                }
            } else {
                HeaderStatus::Synced {
                    head: t.head,
                    state_peers: t.state_peers,
                    peers: t.peers.max(t.state_peers),
                }
            }
        }
    }
}

/// The card's border with width-budgeted top and bottom telemetry titles.
fn card_block(chrome: &CardChrome, card_width: u16, theme: Theme) -> Block<'static> {
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme.border())
        .padding(Padding::horizontal(1));
    let budget = usize::from(card_width.saturating_sub(4));
    let (top_left, top_right) = top_titles(chrome, budget, theme);
    block = block.title_top(top_left.left_aligned());
    if let Some(right) = top_right {
        block = block.title_top(right.right_aligned());
    }
    let (bottom_left, bottom_right) = bottom_titles(chrome, budget, theme);
    if let Some(left) = bottom_left {
        block = block.title_bottom(left.left_aligned());
    }
    if let Some(right) = bottom_right {
        block = block.title_bottom(right.right_aligned());
    }
    block
}

/// Candidate top-left titles from richest to shortest, tagged with whether the network is shown.
fn top_left_candidates(chrome: &CardChrome, theme: Theme) -> Vec<(Line<'static>, bool)> {
    let make = |tail: Option<String>| {
        let mut spans = vec![Span::raw(" "), Span::styled("chibi", theme.brand())];
        if let Some(tail) = tail {
            spans.push(Span::raw(tail));
        }
        spans.push(Span::raw(" "));
        Line::from(spans)
    };
    let net = &chrome.network;
    let mut options = Vec::with_capacity(6);
    match &chrome.identity {
        HeaderIdentity::Account {
            name: Some(name),
            full,
            short,
        } => {
            options.push((make(Some(format!(" · {net} · {name} · {full}"))), true));
            options.push((make(Some(format!(" · {net} · {name} · {short}"))), true));
            options.push((make(Some(format!(" · {net} · {name}"))), true));
            options.push((make(Some(format!(" · {net} · {short}"))), true));
        }
        HeaderIdentity::Account {
            name: None,
            full,
            short,
        } => {
            options.push((make(Some(format!(" · {net} · {full}"))), true));
            options.push((make(Some(format!(" · {net} · {short}"))), true));
        }
        HeaderIdentity::Watching => {
            options.push((make(Some(format!(" · {net} · watching"))), true));
        }
        HeaderIdentity::None => {}
    }
    options.push((make(Some(format!(" · {net}"))), true));
    options.push((make(None), false));
    options
}

/// Full and compact top-right status titles for `status`.
fn status_titles(
    status: &HeaderStatus,
    theme: Theme,
) -> (Option<Line<'static>>, Option<Line<'static>>) {
    match *status {
        HeaderStatus::Omitted => (None, None),
        HeaderStatus::Waiting { peers } => (
            Some(Line::styled(
                format!(" ○ waiting · {peers}p "),
                theme.muted(),
            )),
            Some(Line::styled(" ○ waiting ", theme.muted())),
        ),
        HeaderStatus::Anchoring { peers } => (
            Some(Line::from(vec![
                Span::styled(" ◐ ", theme.warning()),
                Span::styled(format!("anchoring · {peers}p "), theme.muted()),
            ])),
            Some(Line::from(vec![
                Span::styled(" ◐ ", theme.warning()),
                Span::styled("anchoring ", theme.muted()),
            ])),
        ),
        HeaderStatus::Paused { peers } => (
            Some(Line::from(vec![
                Span::styled(" ○ ", theme.warning()),
                Span::styled("paused", theme.warning()),
                Span::styled(format!(" · 0/{peers} snap "), theme.muted()),
            ])),
            Some(Line::styled(" ○ paused ", theme.warning())),
        ),
        HeaderStatus::Proving { head, held, total } => {
            let grouped = activity::grouped(head);
            (
                Some(Line::from(vec![
                    Span::styled(" ◐ ", theme.warning()),
                    Span::raw(format!("#{grouped}")),
                    Span::styled(format!(" · proving {held}/{total} "), theme.muted()),
                ])),
                Some(Line::from(vec![
                    Span::styled(" ◐ ", theme.warning()),
                    Span::raw(format!("#{grouped} ")),
                ])),
            )
        }
        HeaderStatus::Synced {
            head,
            state_peers,
            peers,
        } => {
            let grouped = activity::grouped(head);
            (
                Some(Line::from(vec![
                    Span::styled(" ● ", theme.verified()),
                    Span::raw(format!("#{grouped}")),
                    Span::styled(format!(" · {state_peers}/{peers} snap "), theme.muted()),
                ])),
                Some(Line::from(vec![
                    Span::styled(" ● ", theme.verified()),
                    Span::raw(format!("#{grouped} ")),
                ])),
            )
        }
    }
}

/// Selects the richest top-left and top-right titles that fit within `budget` without colliding.
fn top_titles(
    chrome: &CardChrome,
    budget: usize,
    theme: Theme,
) -> (Line<'static>, Option<Line<'static>>) {
    let (full_right, compact_right) = status_titles(&chrome.status, theme);
    let left_options = top_left_candidates(chrome, theme);
    for right in [full_right, compact_right].into_iter().flatten() {
        let right_width = right.width();
        if right_width > budget {
            continue;
        }
        let left_budget = budget - right_width;
        if let Some((left, _)) = left_options
            .iter()
            .find(|(line, has_network)| *has_network && line.width() <= left_budget)
        {
            return (left.clone(), Some(right));
        }
    }
    let left = left_options
        .into_iter()
        .find(|(line, _)| line.width() <= budget)
        .map_or_else(
            || {
                Line::from(vec![
                    Span::raw(" "),
                    Span::styled("chibi", theme.brand()),
                    Span::raw(" "),
                ])
            },
            |(line, _)| line,
        );
    (left, None)
}

/// Selects the bottom-left RPC URL and bottom-right pending-tx pill that fit within `budget`.
fn bottom_titles(
    chrome: &CardChrome,
    budget: usize,
    theme: Theme,
) -> (Option<Line<'static>>, Option<Line<'static>>) {
    let left = chrome.rpc_url.as_ref().map(|url| {
        Line::from(vec![
            Span::styled(" rpc ", theme.muted()),
            Span::styled(url.clone(), theme.info()),
            Span::raw(" "),
        ])
    });
    let right = chrome
        .pending_tx
        .then(|| Line::styled(" ◌ tx pending · t view ", theme.warning()));
    match (left, right) {
        (Some(l), Some(r)) if l.width() + r.width() <= budget => (Some(l), Some(r)),
        (_, Some(r)) if r.width() <= budget => (None, Some(r)),
        (Some(l), _) if l.width() <= budget => (Some(l), None),
        _ => (None, None),
    }
}

/// Where the screen draws on `screen` with a log pane `pane` rows tall: inside the card when
/// there is room for one, else under the header row.
fn inner(screen: Rect, pane: u16) -> Rect {
    if let Some(card) = card(screen, pane) {
        return Block::bordered()
            .border_type(BorderType::Rounded)
            .padding(Padding::horizontal(1))
            .inner(card);
    }
    let header = screen.height.min(1);
    Rect {
        y: screen.y + header,
        height: screen.height - header,
        ..screen
    }
}

/// Builds [`NoticeView`] for `app`'s active notice.
fn notice_view(app: &App) -> Option<NoticeView> {
    let notice = app.notice.as_ref()?;
    Some(NoticeView {
        kind: notice.kind,
        text: notice.text.clone(),
        dismissible: notice.expires_at.is_none() && app.can_dismiss_notice(),
    })
}

/// The notice styled by severity and wrapped, appending a dim `· Esc dismiss` hint when
/// persistent, dismissible, and fitting on one line.
fn notice_paragraph(notice: &NoticeView, width: u16, theme: Theme) -> Paragraph<'static> {
    let style = match notice.kind {
        NoticeKind::Info => theme.info(),
        NoticeKind::Success => theme.verified(),
        NoticeKind::Warn => theme.warning(),
        NoticeKind::Error => theme.danger(),
    };
    let mut spans = vec![Span::styled(notice.text.clone(), style)];
    if notice.dismissible
        && notice.text.chars().count() + DISMISS_HINT.chars().count() <= usize::from(width)
    {
        spans.push(Span::styled(DISMISS_HINT, theme.muted()));
    }
    Paragraph::new(Line::from(spans)).wrap(Wrap { trim: false })
}

/// The body, notice, footer, and log pane areas of `area`, top to bottom, for `notice`, a
/// log pane `pane` rows tall, and a footer naming `keys`, which it returns too.
fn split(
    area: Rect,
    keys: &[KeyHint],
    notice: Option<&Paragraph<'_>>,
    pane: u16,
    theme: Theme,
) -> ([Rect; 4], Paragraph<'static>) {
    let footer = Paragraph::new(footer_lines(keys, area.width, theme)).wrap(Wrap { trim: false });
    let footer_rows = u16::try_from(footer.line_count(area.width))
        .unwrap_or(u16::MAX)
        .max(1);
    let free = area.height.saturating_sub(1);
    let rows = notice.map_or(0, |paragraph| {
        u16::try_from(paragraph.line_count(area.width))
            .unwrap_or(u16::MAX)
            .min(free)
    });
    let rest = free - rows;
    let more = (footer_rows - 1).min(rest.saturating_sub(1));
    let rest = rest - more;
    let pane = if rest >= 2 { pane.min(rest - 1) } else { 0 };
    let mut next = area.y;
    let mut take = |height: u16| {
        let rect = Rect::new(area.x, next, area.width, height.min(area.bottom() - next));
        next += rect.height;
        rect
    };
    let body = take(rest - pane);
    let notice_area = take(rows);
    let footer_area = take(1 + more);
    let log_area = take(pane);
    ([body, notice_area, footer_area, log_area], footer)
}

/// Draws the cat, a blank line and `lines` under it, each centered, the whole centered in
/// `body`.
fn scene(frame: &mut Frame<'_>, cat: Cat, lines: Vec<Line<'static>>, body: Rect) {
    let (art, width) = match cat {
        Cat::Pixels { pose, n } => {
            let scale = cat_scale(body);
            let width = u16::try_from(cat::WIDTH * scale).unwrap_or(u16::MAX);
            (cat::lines(&cat::frame(pose, n), scale), width)
        }
        Cat::Ascii(rows) => (rows.map(Line::raw).to_vec(), ASCII_CAT_COLUMNS),
    };
    let art_rows = u16::try_from(art.len()).unwrap_or(u16::MAX);
    let text = Paragraph::new(lines)
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: false });
    let text_rows = u16::try_from(text.line_count(body.width)).unwrap_or(u16::MAX);
    let height = art_rows.saturating_add(1).saturating_add(text_rows);
    let top = body.y + body.height.saturating_sub(height) / 2;
    let left = body.x + body.width.saturating_sub(width) / 2;
    frame.render_widget(
        Paragraph::new(art),
        Rect::new(left, top, width, art_rows).intersection(body),
    );
    frame.render_widget(
        text,
        Rect::new(
            body.x,
            top.saturating_add(art_rows).saturating_add(1),
            body.width,
            text_rows,
        )
        .intersection(body),
    );
}

/// The largest pixel cat scale up to [`MAX_CAT_SCALE`] at which the cat takes at most half
/// of `body` each way, at least 1.
fn cat_scale(body: Rect) -> usize {
    let (width, height) = (usize::from(body.width), usize::from(body.height));
    (1..=MAX_CAT_SCALE)
        .rev()
        .find(|scale| cat::WIDTH * scale <= width / 2 && cat::HEIGHT / 2 * scale <= height / 2)
        .unwrap_or(1)
}

/// Draws `rows` from the top left of `body`, the side cat right of them where it fits,
/// `recent` in the rows left under both, and the token list over them.
fn page(
    frame: &mut Frame<'_>,
    rows: Vec<Row>,
    side: Option<u32>,
    picker: Option<Popup>,
    recent: Option<Recent>,
    body: Rect,
    theme: Theme,
) {
    let mut lines = Vec::with_capacity(rows.len());
    let mut above = 0;
    for (at, row) in rows.into_iter().enumerate() {
        row.lay_out(usize::from(body.width), &mut lines);
        if picker.as_ref().is_some_and(|popup| popup.below == at) {
            above = lines.len();
        }
    }
    let side = side.and_then(|n| side_cat(&lines, &cat::frame(Pose::Idle, n), body));
    let picker = picker.map(|popup| {
        let above = Paragraph::new(lines[..above].to_vec())
            .wrap(Wrap { trim: false })
            .line_count(body.width);
        let top = body
            .y
            .saturating_add(u16::try_from(above).unwrap_or(u16::MAX));
        let room = body.bottom().saturating_sub(top).saturating_sub(2);
        let lines = popup.lines(usize::from(room), theme);
        (popup_area(popup.widest(), lines.len(), top, body), lines)
    });
    let page = Paragraph::new(lines).wrap(Wrap { trim: false });
    let recent = recent.map(|recent| {
        let cat_rows = side.as_ref().map_or(0, |(rect, _)| rect.bottom() - body.y);
        let top = u16::try_from(page.line_count(body.width))
            .unwrap_or(u16::MAX)
            .max(cat_rows);
        let room = body.height.saturating_sub(top);
        let lines = recent.fitted(body.width, usize::from(room), theme);
        let rect = Rect::new(body.x, body.y.saturating_add(top), body.width, room);
        (rect.intersection(body), lines)
    });
    frame.render_widget(page, body);
    if let Some((rect, lines)) = recent {
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), rect);
    }
    if let Some((rect, cat)) = side {
        frame.render_widget(Paragraph::new(cat), rect);
    }
    if let Some((rect, lines)) = picker {
        frame.render_widget(Clear, rect);
        frame.render_widget(
            Paragraph::new(lines).block(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(theme.border_focus())
                    .title(Span::styled(PICKER_TITLE, theme.label_focused()))
                    .title_bottom(Span::styled(PICKER_KEYS, theme.muted())),
            ),
            rect,
        );
    }
}

/// Draws the transfer review inside a rounded confirmation frame when `body` fits one.
fn review_page(
    frame: &mut Frame<'_>,
    title: &'static str,
    lines: Vec<Line<'static>>,
    body: Rect,
    theme: Theme,
) {
    if body.width < 10 || body.height < 5 {
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
        return;
    }
    let widest = lines
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(0)
        .max(title.chars().count());
    let box_width = u16::try_from(widest + 4)
        .unwrap_or(u16::MAX)
        .min(body.width);
    let inner_width = box_width.saturating_sub(4).max(1);
    let content = Paragraph::new(lines).wrap(Wrap { trim: false });
    let content_rows = u16::try_from(content.line_count(inner_width)).unwrap_or(u16::MAX);
    let box_height = content_rows.saturating_add(2).min(body.height);
    let top = if body.height > box_height {
        body.y + 1
    } else {
        body.y
    };
    let rect = Rect::new(body.x, top, box_width, box_height).intersection(body);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme.border_focus())
        .title(Span::styled(title, theme.label_focused()))
        .padding(Padding::horizontal(1));
    frame.render_widget(content.block(block), rect);
}

/// Draws `head` from the top left of `body`, then the table's heading, a subtle horizontal
/// rule, and as many of its rows as fit, starting low enough that the selected row shows.
fn history_page(frame: &mut Frame<'_>, head: Vec<Row>, table: &Table, body: Rect, theme: Theme) {
    let mut lines = Vec::new();
    for row in head {
        row.lay_out(usize::from(body.width), &mut lines);
    }
    let used = Paragraph::new(lines.clone())
        .wrap(Wrap { trim: false })
        .line_count(body.width);
    let mut table_lines = table.lines(usize::from(body.width), theme).into_iter();
    let show_rule = usize::from(body.height) >= used + 3;
    if let Some(heading) = table_lines.next() {
        let rule_width = heading
            .width()
            .saturating_sub(2)
            .min(usize::from(body.width).saturating_sub(2));
        lines.push(heading);
        if show_rule {
            lines.push(if rule_width > 0 {
                Line::styled(format!("  {}", "─".repeat(rule_width)), theme.border())
            } else {
                Line::styled("─".repeat(usize::from(body.width)), theme.border())
            });
        }
    }
    let room = usize::from(body.height)
        .saturating_sub(used + 1 + usize::from(show_rule))
        .max(1);
    let first = table
        .selected
        .map_or(0, |selected| (selected + 1).saturating_sub(room));
    lines.extend(table_lines.skip(first).take(room));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
}

/// Draws a blank or scroll-counter row, then the display rows of `rows` from display row
/// `first` on in the rest of `body`, starting no later than [`detail_last`].
fn detail_page(frame: &mut Frame<'_>, rows: Vec<Row>, first: usize, body: Rect, theme: Theme) {
    let laid = laid_out(rows, body.width);
    let total = laid.len();
    let visible = usize::from(body.height).saturating_sub(1);
    let first = first.min(detail_last(total, body));
    let top = if total > visible && visible > 0 {
        let start = first + 1;
        let end = (first + visible).min(total);
        Line::styled(format!("  lines {start}–{end}/{total}"), theme.muted())
    } else {
        Line::default()
    };
    let mut lines = vec![top];
    lines.extend(laid.into_iter().skip(first));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
}

/// The display rows of `rows` in a body `width` columns wide.
fn laid_out(rows: Vec<Row>, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for row in rows {
        row.lay_out(usize::from(width), &mut lines);
    }
    lines
}

/// The last of `lines` display rows a detail can start from in `body`: the one that leaves
/// the rows under its blank row full, 0 when all of them fit.
fn detail_last(lines: usize, body: Rect) -> usize {
    lines.saturating_sub(usize::from(body.height).saturating_sub(1))
}

/// [`detail_last`] for the details open in `app` on its `width` x `height` terminal, 0 when
/// none show.
pub fn detail_end(app: &App) -> usize {
    let Some(HistoryView::Detail { first }) = app.history_view() else {
        return 0;
    };
    let theme = Theme::new(app.color_profile);
    let Body::Detail { rows, .. } = detail(app, first, theme) else {
        return 0;
    };
    let pane = log_pane(app.log_drawer.is_open());
    let area = inner(Rect::new(0, 0, app.width, app.height), pane);
    let notice = notice_view(app).map(|notice| notice_paragraph(&notice, area.width, theme));
    let keys = keys(app);
    let ([body, ..], _) = split(area, &keys, notice.as_ref(), pane, theme);
    detail_last(laid_out(rows, body.width).len(), body)
}

/// The last display row the open Help modal can start from on `app`'s terminal, 0 when closed.
pub fn help_end(app: &App) -> usize {
    let Overlay::Help { .. } = app.overlay else {
        return 0;
    };
    let theme = Theme::new(app.color_profile);
    let pane = log_pane(app.log_drawer.is_open());
    let area = inner(Rect::new(0, 0, app.width, app.height), pane);
    let notice = notice_view(app).map(|notice| notice_paragraph(&notice, area.width, theme));
    let keys = keys(app);
    let ([body, ..], _) = split(area, &keys, notice.as_ref(), pane, theme);
    if body.width < 12 || body.height < 5 {
        return 0;
    }
    let (_, laid, inner_h) = help_layout(help_rows(app, theme), body);
    laid.len().saturating_sub(inner_h)
}

/// Formats `address` in checksummed hex grouped into 4-character blocks after `0x` for visual
/// verification (`0x3499 ddf9 E66b ...`).
fn grouped_checksum(address: Address) -> String {
    let full = address.to_checksum(None);
    let mut out = String::with_capacity(full.len() + 9);
    out.push_str(&full[..6]);
    for chunk in full.as_bytes()[6..].chunks(4) {
        out.push(' ');
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
    }
    out
}

/// Builds the active centered modal (`Receive` or `Help`), if any.
fn modal(app: &App, theme: Theme) -> Option<Modal> {
    match &app.overlay {
        Overlay::Receive(receive) => Some(receive_modal(app, receive, theme)),
        Overlay::Help { scroll } => Some(Modal::Help {
            rows: help_rows(app, theme),
            scroll: *scroll,
        }),
        Overlay::None | Overlay::TokenPicker(_) | Overlay::History(_) => None,
    }
}

fn receive_modal(app: &App, receive: &ReceiveModal, theme: Theme) -> Modal {
    let rpc_url = app.telemetry.rpc_url.as_deref();
    let items = receive.items(rpc_url);
    let selected_item = items
        .get(receive.selected.min(items.len().saturating_sub(1)))
        .copied();
    let mut lines = Vec::with_capacity(6);
    lines.push(Line::from(vec![
        Span::styled("  network      ", theme.label()),
        Span::raw(format!("{} (chain id {})", app.network, app.chain_id)),
    ]));
    lines.push(Line::default());

    let addr_selected = selected_item == Some(ReceiveItem::Address);
    let addr_full = receive.account.to_checksum(None);
    if addr_selected {
        lines.push(Line::styled(
            format!("▸ [1] address  {addr_full}"),
            theme.selected_row(),
        ));
    } else {
        lines.push(Line::from(vec![
            Span::raw("  "),
            Span::styled("[1]", theme.keycap()),
            Span::styled(" address  ", theme.label()),
            Span::raw(addr_full),
        ]));
    }
    lines.push(Line::styled(
        format!("               {}", grouped_checksum(receive.account)),
        theme.muted(),
    ));

    if let Some(url) = rpc_url {
        let rpc_selected = selected_item == Some(ReceiveItem::Rpc);
        if rpc_selected {
            lines.push(Line::styled(
                format!("▸ [2] rpc      {url}"),
                theme.selected_row(),
            ));
        } else {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("[2]", theme.keycap()),
                Span::styled(" rpc      ", theme.label()),
                Span::styled(url.to_owned(), theme.info()),
            ]));
        }
    } else {
        lines.push(Line::from(vec![
            Span::styled("      rpc      ", theme.label()),
            Span::styled("not serving", theme.muted()),
        ]));
    }

    if let Some(ens) = &receive.ens_name {
        let ens_selected = selected_item == Some(ReceiveItem::Ens);
        if ens_selected {
            lines.push(Line::styled(
                format!("▸ [3] ens      {ens}"),
                theme.selected_row(),
            ));
        } else {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("[3]", theme.keycap()),
                Span::styled(" ens      ", theme.label()),
                Span::raw(ens.clone()),
            ]));
        }
    }

    let bottom = match (rpc_url.is_some(), receive.ens_name.is_some()) {
        (true, true) => " 1/c addr · 2/u rpc · 3 ens · Enter copy · Esc close ",
        (true, false) => " 1/c addr · 2/u rpc · Enter copy · Esc close ",
        (false, true) => " 1/c addr · 3 ens · Enter copy · Esc close ",
        (false, false) => " 1/c addr · Enter copy · Esc close ",
    };
    Modal::Receive { lines, bottom }
}

/// Structured rows for the scrollable Help modal.
fn help_rows(app: &App, theme: Theme) -> Vec<Row> {
    let section = |title: &'static str| Row::Hanging(title.to_owned(), theme.label_focused());
    let entry = |key: &'static str, desc: &'static str| Row::DetailField {
        label: key,
        value: desc.to_owned(),
        label_width: 17,
        label_style: theme.keycap(),
        value_style: Style::new(),
    };
    let telemetry = &app.telemetry;
    let rpc = telemetry.rpc_url.as_deref().unwrap_or("starting");
    let head = if telemetry.head > 0 {
        format!("#{}", activity::grouped(telemetry.head))
    } else {
        "anchoring".to_owned()
    };
    let peers = format!(
        "{}/{} snap",
        telemetry.state_peers,
        telemetry.peers.max(telemetry.state_peers)
    );
    vec![
        section("Navigation"),
        entry("↑↓ / Tab", "move field or list selection"),
        entry("j / k", "move down / up in lists, details, logs, help"),
        entry("PgUp / PgDn", "scroll 10 rows"),
        entry(
            "Home / g, End / G",
            "jump to top / bottom (oldest / live in logs)",
        ),
        entry("Enter", "open picker, review transfer, or entry details"),
        entry("Esc", "close overlay, unfocus logs, back, dismiss"),
        Row::Text(Line::default()),
        section("Editing"),
        entry("← → / Home / End", "move cursor inside input fields"),
        entry("Ctrl+←→ / Alt+B,F", "jump by word (non-secret fields)"),
        entry("BS / Del / Ctrl+D", "erase character before / under cursor"),
        entry("Ctrl+W / Ctrl+K", "erase word / erase to end of line"),
        entry("Ctrl+U", "clear current field"),
        Row::Text(Line::default()),
        section("Actions"),
        entry("r", "open receive modal (address, checksum, RPC)"),
        entry("c", "copy address, tx hash, or active send hash"),
        entry("e", "copy explorer URL (detail or verified send)"),
        entry("s", "send to counterparty (detail, safe rows)"),
        entry("h", "open account history (works while paused)"),
        entry("t", "view pending or recent transfer"),
        Row::Text(Line::default()),
        section("Panes & Node"),
        entry("l / Ctrl+L", "toggle bottom log drawer"),
        entry("L", "focus / unfocus log drawer scrolling"),
        entry("? / F1", "toggle help (F1 works in recipient field)"),
        entry("q / Ctrl+C", "quit and stop the node"),
        Row::Text(Line::default()),
        Row::Hanging(
            format!(
                "  network: {} (chain id {}) · head: {head} · peers: {peers}",
                app.network, app.chain_id
            ),
            theme.muted(),
        ),
        Row::Hanging(format!("  rpc: {rpc}"), theme.muted()),
    ]
}

/// Centered modal area for [`Modal::Help`] inside `body`.
fn help_modal_rect(body: Rect) -> Rect {
    let width = body.width.min(76);
    let height = body.height.min(26);
    Rect::new(
        body.x + body.width.saturating_sub(width) / 2,
        body.y + body.height.saturating_sub(height) / 2,
        width,
        height,
    )
    .intersection(body)
}

/// Shared layout geometry and wrapped lines for [`Modal::Help`] so [`help_end`] and
/// [`draw_modal`] always measure the exact same width and height.
fn help_layout(rows: Vec<Row>, body: Rect) -> (Rect, Vec<Line<'static>>, usize) {
    let rect = help_modal_rect(body);
    let inner_w = rect.width.saturating_sub(4).max(1);
    let inner_h = usize::from(rect.height.saturating_sub(2));
    (rect, laid_out(rows, inner_w), inner_h)
}

/// Draws a centered rounded modal (`Receive` or `Help`) over `body`.
fn draw_modal(frame: &mut Frame<'_>, modal: Modal, body: Rect, theme: Theme) {
    if body.width < 12 || body.height < 5 {
        return;
    }
    match modal {
        Modal::Receive { lines, bottom } => {
            let widest = lines
                .iter()
                .map(Line::width)
                .max()
                .unwrap_or(0)
                .max(bottom.chars().count());
            let width = u16::try_from(widest + 4)
                .unwrap_or(u16::MAX)
                .min(body.width);
            let inner_w = width.saturating_sub(4).max(1);
            let content = Paragraph::new(lines).wrap(Wrap { trim: false });
            let content_rows = u16::try_from(content.line_count(inner_w)).unwrap_or(u16::MAX);
            let height = content_rows.saturating_add(2).min(body.height);
            let rect = Rect::new(
                body.x + body.width.saturating_sub(width) / 2,
                body.y + body.height.saturating_sub(height) / 2,
                width,
                height,
            )
            .intersection(body);
            frame.render_widget(Clear, rect);
            let block = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(theme.border_focus())
                .title(Span::styled(" receive ", theme.label_focused()))
                .title_bottom(Span::styled(bottom, theme.muted()))
                .padding(Padding::horizontal(1));
            frame.render_widget(content.block(block), rect);
        }
        Modal::Help { rows, scroll } => {
            let (rect, laid, inner_h) = help_layout(rows, body);
            let total = laid.len();
            let max_scroll = total.saturating_sub(inner_h);
            let first = scroll.min(max_scroll);
            let shown: Vec<Line<'static>> = laid.into_iter().skip(first).take(inner_h).collect();
            let mut block = Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(theme.border_focus())
                .title(Span::styled(" help ", theme.label_focused()))
                .title_bottom(Span::styled(
                    " ↑↓/jk scroll · PgUp/PgDn page · ?/F1/Esc close ",
                    theme.muted(),
                ))
                .padding(Padding::horizontal(1));
            if total > inner_h && inner_h > 0 {
                let start = first + 1;
                let end = (first + inner_h).min(total);
                block = block.title_top(
                    Line::styled(format!(" lines {start}–{end}/{total} "), theme.muted())
                        .right_aligned(),
                );
            }
            frame.render_widget(Clear, rect);
            frame.render_widget(Paragraph::new(shown).block(block), rect);
        }
    }
}

/// The side cat cropped to its pixels and anchored to the right edge of `body` whenever
/// `widest + 2 + width <= body.width` and `body` is at least [`SIDE_CAT_COLUMNS`] wide, so
/// typing in the form does not shift the cat horizontally.
fn side_cat(
    lines: &[Line<'_>],
    grid: &cat::Grid,
    body: Rect,
) -> Option<(Rect, Vec<Line<'static>>)> {
    if body.width < SIDE_CAT_COLUMNS {
        return None;
    }
    let widest = u16::try_from(lines.iter().map(Line::width).max().unwrap_or(0)).ok()?;
    let available = body.width.checked_sub(widest.checked_add(2)?)?;
    let room = body.height.saturating_sub(1);
    let bounds = cat::Bounds::of(grid)?;
    let (scale, width, height) = side_cat_size(&bounds, available, room)?;
    let x = body.right().saturating_sub(width);
    Some((
        Rect::new(x, body.y + 1, width, height.min(room)),
        cat::cropped(grid, &bounds, scale),
    ))
}

/// The scale and the cells across and down of a cat cropped to `bounds`: twice its size
/// where that fits whole in `columns` by `rows`, else its own size where it fits across.
fn side_cat_size(bounds: &cat::Bounds, columns: u16, rows: u16) -> Option<(usize, u16, u16)> {
    [2, 1].into_iter().find_map(|scale| {
        let (across, down) = bounds.cells(scale);
        let width = u16::try_from(across.len()).ok()?;
        let height = u16::try_from(down.len()).unwrap_or(u16::MAX);
        (width <= columns && (scale == 1 || height <= rows)).then_some((scale, width, height))
    })
}

/// Where a box `height` lines tall goes: from row `top`, two columns into `body`, as wide as
/// `widest`, title and keys need up to two columns less than `body`, clipped to `body`.
fn popup_area(widest: usize, height: usize, top: u16, body: Rect) -> Rect {
    let widest = [PICKER_TITLE.chars().count(), PICKER_KEYS.chars().count()]
        .into_iter()
        .fold(widest, usize::max);
    let width = u16::try_from(widest + 2)
        .unwrap_or(u16::MAX)
        .min(body.width.saturating_sub(2));
    let height = u16::try_from(height + 2).unwrap_or(u16::MAX);
    Rect::new(body.x.saturating_add(2), top, width, height).intersection(body)
}

fn header_line(app: &App, theme: Theme) -> Line<'static> {
    let mut spans = vec![
        Span::styled("chibi", theme.brand()),
        Span::raw(format!(" · {}", app.network)),
    ];
    if app.watch_only() {
        spans.push(Span::raw(" · watching"));
    }
    if let Some(name) = &app.balances.name {
        spans.push(Span::raw(format!(" · {name}")));
    }
    if let Some(sender) = app.sender {
        spans.push(Span::raw(format!(" · {}", sender.to_checksum(None))));
    }
    Line::from(spans)
}

/// The pixel cat up at `now` if there is one, else `ascii`.
fn cat(app: &App, now: Instant, ascii: [&'static str; 4]) -> Cat {
    app.cat().map_or(Cat::Ascii(ascii), |pose| Cat::Pixels {
        pose,
        n: app.cat_frame(now),
    })
}

/// Frame `n` of an animation, one step per tick.
fn pick<T: Copy, const N: usize>(frames: &[T; N], tick: u64) -> T {
    frames[usize::try_from(tick % N as u64).unwrap_or_default()]
}

/// A page of `lines` under a blank one, with no side cat or token list.
fn plain(write: impl FnOnce(&mut Vec<Line<'static>>)) -> Body {
    let mut lines = Vec::new();
    write(&mut lines);
    rows(lines.into_iter().map(Row::Text).collect())
}

/// A page of `rows` under a blank line, with no side cat or token list.
fn rows(rows: Vec<Row>) -> Body {
    Body::Page {
        rows: std::iter::once(Row::Text(Line::default()))
            .chain(rows)
            .collect(),
        side: None,
        picker: None,
        recent: None,
    }
}

/// The newest entries of the account in view, once a read for it has finished, headed by the
/// account itself when several addresses are watched.
fn recent(app: &App, theme: Theme) -> Option<Recent> {
    let account = app.history_account()?;
    let (read, history) = app.history.as_ref()?.read.as_ref()?;
    if *read != account {
        return None;
    }
    let heading = if app.screen == Screen::Watching && app.watched.len() > 1 {
        format!("  recent activity of {}", account.to_checksum(None))
    } else {
        "  recent activity".to_owned()
    };
    Some(Recent {
        heading: Line::styled(heading, theme.muted()),
        table: (!history.entries.is_empty()).then(|| Table::new(&history.entries, None)),
    })
}

fn body(app: &App, now: Instant, theme: Theme) -> Body {
    match app.history_view() {
        None => {}
        Some(HistoryView::List) => return history(app, theme),
        Some(HistoryView::Detail { first }) => return detail(app, first, theme),
    }
    match app.screen {
        Screen::Menu => plain(|lines| menu(app, lines, theme)),
        Screen::Backup => plain(|lines| backup(app, lines, theme)),
        Screen::Confirm => plain(|lines| confirm(app, lines, theme)),
        Screen::Import => plain(|lines| import(app, lines, theme)),
        Screen::Existing => plain(|lines| existing(app, lines, theme)),
        Screen::Password => plain(|lines| new_password(app, lines, theme)),
        Screen::WatchAddress => plain(|lines| watch_address(app, lines, theme)),
        Screen::Unlock => plain(|lines| unlock(app, lines, theme)),
        Screen::Waiting => Body::Scene {
            cat: cat(app, now, pick(&DOZING, app.frame)),
            lines: vec![Line::raw(format!(
                "looking for a state peer · peers {} · state peers {} · {}",
                app.waiting.peers,
                app.waiting.state_peers,
                elapsed(app.waiting.elapsed)
            ))],
        },
        Screen::Excited => Body::Scene {
            cat: cat(app, now, pick(&EXCITED, app.frame)),
            lines: vec![
                Line::styled("found a state peer!", theme.verified()),
                Line::styled("anchoring at a verified head...", theme.muted()),
            ],
        },
        Screen::Paused => Body::Scene {
            cat: cat(app, now, pick(&SLEEPY, app.frame)),
            lines: vec![
                Line::styled(PAUSED, theme.warning()),
                Line::styled(
                    if app.watch_only() {
                        "nothing can be proven until one connects"
                    } else {
                        "nothing can be proven or sent until one connects; your form is kept"
                    },
                    theme.muted(),
                ),
            ],
        },
        Screen::Ready => {
            let mut rows = vec![Row::Text(Line::default())];
            let token_row = form(app, &mut rows, theme);
            let picker = picker_popup(app, token_row, theme);
            let side = (app.cat() == Some(Pose::Idle) && matches!(app.overlay, Overlay::None))
                .then(|| app.cat_frame(now));
            Body::Page {
                rows,
                side,
                picker,
                recent: recent(app, theme),
            }
        }
        Screen::Watching => {
            let mut after = Vec::new();
            if app.tokens_unproven() {
                after.push(Row::Text(Line::default()));
                after.push(Row::Text(Line::styled(
                    format!("  {TOKENS_UNPROVEN}"),
                    theme.muted(),
                )));
            }
            Body::Watch {
                addresses: watched(app, theme),
                selected: app.watch_selected,
                after,
                side: (app.cat() == Some(Pose::Idle) && matches!(app.overlay, Overlay::None))
                    .then(|| app.cat_frame(now)),
                recent: recent(app, theme),
            }
        }
        Screen::Review => review(app, theme),
        Screen::Sending => sending(app, now, theme),
    }
}

fn menu(app: &App, lines: &mut Vec<Line<'static>>, theme: Theme) {
    lines.push(Line::raw("no keystore yet: set up the wallet to send from"));
    lines.push(Line::default());
    for choice in Choice::ALL {
        let selected = app.setup.choice == choice;
        if selected {
            lines.push(Line::styled(
                format!("▸ {}", choice.label()),
                theme.selected_row(),
            ));
        } else {
            lines.push(Line::raw(format!("  {}", choice.label())));
        }
    }
    setup_error(app, lines, theme);
}

/// The new phrase in three numbered columns, read down.
fn backup(app: &App, lines: &mut Vec<Line<'static>>, theme: Theme) {
    lines.push(Line::raw("your new recovery phrase:"));
    lines.push(Line::default());
    let words: Vec<&str> = app
        .setup
        .phrase
        .as_ref()
        .map(|phrase| phrase.split(' ').collect())
        .unwrap_or_default();
    let rows = words.len().div_ceil(3);
    for row in 0..rows {
        let mut line = String::with_capacity(BACKUP_ROW_BYTES);
        for at in (row..words.len()).step_by(rows) {
            let _ = write!(line, "  {:>2}. {:<10}", at + 1, words[at]);
        }
        lines.push(Line::raw(line));
    }
    lines.push(Line::default());
    lines.push(Line::styled(BACKUP_WARNING, theme.warning()));
}

fn confirm(app: &App, lines: &mut Vec<Line<'static>>, theme: Theme) {
    let [first, second] = app.setup.asked;
    lines.push(Line::raw(format!(
        "confirm your recovery phrase: enter words {} and {}",
        first + 1,
        second + 1
    )));
    lines.push(Line::default());
    let mut spans = vec![Span::styled(
        format!("word {}  ", app.setup.asked[app.setup.asking] + 1),
        theme.label_focused(),
    )];
    spans.extend(secret_spans(&app.setup.input, !app.setup.saving, theme));
    lines.push(Line::from(spans));
    setup_error(app, lines, theme);
}

fn import(app: &App, lines: &mut Vec<Line<'static>>, theme: Theme) {
    lines.push(Line::raw(
        "type or paste a private key (64 hex digits) or a recovery phrase (12 or 24 words)",
    ));
    lines.push(Line::default());
    let mut spans = vec![Span::styled("secret  ", theme.label_focused())];
    spans.extend(secret_spans(&app.setup.input, !app.setup.saving, theme));
    lines.push(Line::from(spans));
    setup_error(app, lines, theme);
}

fn existing(app: &App, lines: &mut Vec<Line<'static>>, theme: Theme) {
    lines.push(Line::raw(
        "the path of an encrypted JSON keystore, absolute or starting with ~/",
    ));
    lines.push(Line::default());
    let mut spans = vec![Span::styled("path  ", theme.label_focused())];
    spans.extend(text_spans(&app.setup.path, !app.setup.saving, None, theme));
    lines.push(Line::from(spans));
    setup_error(app, lines, theme);
}

fn watch_address(app: &App, lines: &mut Vec<Line<'static>>, theme: Theme) {
    lines.push(Line::raw(
        "the address to watch: 0x and 40 hex digits, checksummed or all lowercase",
    ));
    lines.push(Line::default());
    let mut spans = vec![Span::styled("address  ", theme.label_focused())];
    spans.extend(text_spans(
        &app.setup.address,
        !app.setup.saving,
        None,
        theme,
    ));
    lines.push(Line::from(spans));
    setup_error(app, lines, theme);
}

fn new_password(app: &App, lines: &mut Vec<Line<'static>>, theme: Theme) {
    lines.push(Line::raw(
        "choose a password to encrypt the keystore with, at least 8 characters",
    ));
    lines.push(Line::default());
    let field = |entry: Entry, label: &str, input: &SecretInput| {
        let focused = app.setup.entry == entry;
        let marker = if focused { "▸" } else { " " };
        let style = if focused {
            theme.label_focused()
        } else {
            theme.label()
        };
        let mut spans = vec![Span::styled(format!("{marker} {label:<9} "), style)];
        spans.extend(secret_spans(input, focused && !app.setup.saving, theme));
        Line::from(spans)
    };
    lines.push(field(Entry::First, "password", &app.password));
    lines.push(field(Entry::Again, "again", &app.setup.again));
    if app.setup.saving {
        lines.push(Line::styled(
            format!(
                "{} encrypting and saving the keystore...",
                pick(&SPINNER, app.frame)
            ),
            theme.muted(),
        ));
    }
    setup_error(app, lines, theme);
}

fn setup_error(app: &App, lines: &mut Vec<Line<'static>>, theme: Theme) {
    if let Some(error) = &app.setup.error {
        lines.push(error_line(error, theme));
    }
}

/// Spans for a [`TextInput`] with a caret when `focused` and an optional dim placeholder when
/// empty.
fn text_spans(
    input: &TextInput,
    focused: bool,
    placeholder: Option<&'static str>,
    theme: Theme,
) -> Vec<Span<'static>> {
    if input.is_empty() {
        if let Some(hint) = placeholder {
            if focused {
                let mut chars = hint.chars();
                if let Some(first) = chars.next() {
                    let rest = chars.as_str();
                    let mut spans = vec![Span::styled(
                        first.to_string(),
                        theme.muted().patch(theme.cursor()),
                    )];
                    if !rest.is_empty() {
                        spans.push(Span::styled(rest.to_owned(), theme.muted()));
                    }
                    return spans;
                }
            }
            return vec![Span::styled(hint.to_owned(), theme.muted())];
        }
        return if focused {
            vec![Span::styled(" ", theme.cursor())]
        } else {
            Vec::new()
        };
    }
    if !focused {
        return vec![Span::raw(input.as_str().to_owned())];
    }
    let (before, at, after) = input.parts();
    let mut spans = Vec::with_capacity(3);
    if !before.is_empty() {
        spans.push(Span::raw(before.to_owned()));
    }
    match at {
        Some(ch) => spans.push(Span::styled(ch.to_string(), theme.cursor())),
        None => spans.push(Span::styled(" ", theme.cursor())),
    }
    if !after.is_empty() {
        spans.push(Span::raw(after.to_owned()));
    }
    spans
}

/// Spans for a [`SecretInput`], built solely from star counts so no secret bytes ever reach
/// [`View`].
fn secret_spans(input: &SecretInput, focused: bool, theme: Theme) -> Vec<Span<'static>> {
    let (before, at_cursor, after) = input.masked_parts();
    if !focused {
        let total = before + usize::from(at_cursor) + after;
        return if total == 0 {
            Vec::new()
        } else {
            vec![Span::raw("*".repeat(total))]
        };
    }
    let mut spans = Vec::with_capacity(3);
    if before > 0 {
        spans.push(Span::raw("*".repeat(before)));
    }
    let caret = if at_cursor { "*" } else { " " };
    spans.push(Span::styled(caret, theme.cursor()));
    if after > 0 {
        spans.push(Span::raw("*".repeat(after)));
    }
    spans
}

/// Formats `path` with a leading `~/` when it lives under `home`.
fn shorten_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(rest) = home.and_then(|home| path.strip_prefix(home).ok()) {
        if rest.as_os_str().is_empty() {
            return "~".to_owned();
        }
        return format!("~/{}", rest.display());
    }
    path.display().to_string()
}

fn unlock(app: &App, lines: &mut Vec<Line<'static>>, theme: Theme) {
    lines.push(Line::raw("unlock your keystore to send from it"));
    if let Some(path) = &app.keystore {
        lines.push(Line::styled(
            shorten_path(path, app.setup.home.as_deref()),
            theme.muted(),
        ));
    }
    lines.push(Line::default());
    let mut spans = vec![Span::styled("password  ", theme.label_focused())];
    spans.extend(secret_spans(&app.password, !app.unlocking, theme));
    lines.push(Line::from(spans));
    if app.unlocking {
        lines.push(Line::styled(
            format!("{} unlocking...", pick(&SPINNER, app.frame)),
            theme.muted(),
        ));
    }
    if let Some(error) = &app.unlock_error {
        lines.push(error_line(error, theme));
    }
}

/// Pushes the form, returning the index of its token row.
fn form(app: &App, rows: &mut Vec<Row>, theme: Theme) -> usize {
    let from = app
        .sender
        .map(|sender| sender.to_checksum(None))
        .unwrap_or_default();
    rows.push(Row::Form {
        label: Span::styled("  from    ", theme.label()),
        values: vec![
            Span::raw(from),
            Span::raw(balance(app.balance(Asset::Eth), Asset::Eth)),
        ],
        base: Style::new(),
    });
    let asset = app.form.asset;
    let field_label = |name: Field, label: &str| {
        let focused = app.form.field == name;
        let marker = if focused { "▸" } else { " " };
        let style = if focused {
            theme.label_focused()
        } else {
            theme.label()
        };
        Span::styled(format!("{marker} {label:<7} "), style)
    };
    let input_row =
        |name: Field, label: &str, input: &TextInput, placeholder: Option<&'static str>| {
            let focused = app.form.field == name
                && matches!(app.overlay, Overlay::None)
                && !app.log_drawer.is_focused();
            let mut spans = vec![field_label(name, label)];
            spans.extend(text_spans(input, focused, placeholder, theme));
            Row::Text(Line::from(spans))
        };
    let mut token = vec![
        Span::styled(format!("< {} >", asset.symbol()), theme.accent()),
        Span::raw(balance(app.balance(asset), asset)),
    ];
    let dim = theme.muted();
    if app.form.field == Field::Token {
        token.push(Span::styled("Enter to choose", dim));
    }
    if app.tokens_unproven() {
        token.push(Span::styled(TOKENS_UNPROVEN, dim));
    }
    let token_row = rows.len();
    rows.push(Row::Form {
        label: field_label(Field::Token, "token"),
        values: token,
        base: Style::new(),
    });
    rows.push(input_row(
        Field::Amount,
        "amount",
        &app.form.amount,
        Some("0.00 or max"),
    ));
    if let Some(error) = &app.form.amount_error {
        rows.push(Row::Text(error_line(error, theme)));
    }
    let to_placeholder = if app.ens_resolver.is_some() {
        Some("0x… or name.eth")
    } else {
        Some("0x…")
    };
    rows.push(input_row(Field::To, "to", &app.form.to, to_placeholder));
    if let Some(error) = &app.form.to_error {
        rows.push(Row::Text(error_line(error, theme)));
    } else {
        match app.resolution() {
            ResolveState::Debouncing { .. } | ResolveState::InFlight { .. } => {
                rows.push(Row::Text(Line::styled("          resolving...", dim)));
            }
            ResolveState::Resolved { address, .. } => rows.push(Row::Text(Line::styled(
                format!("          → {}", address.to_checksum(None)),
                dim,
            ))),
            ResolveState::Failed { reason, .. } => rows.push(Row::Text(error_line(reason, theme))),
            ResolveState::Idle => {}
        }
        if let Some(warning) = app.to_warning() {
            rows.push(Row::Text(Line::styled(
                format!("          {warning}"),
                theme.warning(),
            )));
        }
    }
    let fee_span = match app.fee() {
        Some(Ok(fee)) => Span::raw(fee_text(fee)),
        Some(Err(reason)) => Span::styled(reason.clone(), theme.danger()),
        None if app.is_estimating() => Span::styled("estimating...", dim),
        None => Span::raw(String::new()),
    };
    rows.push(Row::Form {
        label: Span::styled("  fee     ", theme.label()),
        values: vec![fee_span],
        base: Style::new(),
    });
    if let Some(error) = &app.form.fee_error {
        rows.push(Row::Text(error_line(error, theme)));
    }
    token_row
}

/// One row per watched address: the address, its name, ETH and each held token, with `▸` and
/// [`Theme::selected_row`] on [`App::watch_selected`].
fn watched(app: &App, theme: Theme) -> Vec<Row> {
    let mut rows = Vec::with_capacity(app.watched.len());
    for (at, (address, balances)) in app.watched.iter().enumerate() {
        let chosen = at == app.watch_selected;
        let base = if chosen {
            theme.selected_row()
        } else {
            Style::new()
        };
        let label = Span::styled(if chosen { "▸ " } else { "  " }, base);
        let mut values = vec![Span::styled(address.to_checksum(None), base)];
        if let Some(name) = &balances.name {
            values.push(Span::styled(name.clone(), base));
        }
        values.push(Span::styled(balance(balances.eth, Asset::Eth), base));
        values.extend(
            balances
                .tokens
                .iter()
                .map(|(token, amount)| Span::styled(show(*amount, Asset::Token(*token)), base)),
        );
        rows.push(Row::Form {
            label,
            values,
            base,
        });
    }
    rows
}

/// The open token list below body line `below`: the filter, then each matching asset with
/// its balance, the highlighted one marked.
fn picker_popup(app: &App, below: usize, theme: Theme) -> Option<Popup> {
    let Overlay::TokenPicker(picker) = &app.overlay else {
        return None;
    };
    let assets = app.assets();
    let width = |text: fn(Asset) -> &'static str| {
        assets
            .iter()
            .map(|asset| text(*asset).chars().count())
            .max()
            .unwrap_or(0)
    };
    let (symbols, names) = (width(Asset::symbol), width(Asset::name));
    let matches = picker.matches(&assets);
    let highlighted = picker.position(&matches);
    let mut rows: Vec<Line<'static>> = matches
        .into_iter()
        .enumerate()
        .map(|(at, asset)| {
            let selected = at == highlighted;
            let marker = if selected { "▸" } else { " " };
            let text = format!(
                "{marker} {:<symbols$}  {:<names$}  {}",
                asset.symbol(),
                asset.name(),
                balance(app.balance(asset), asset)
            );
            if selected {
                Line::styled(text, theme.selected_row())
            } else {
                Line::raw(text)
            }
        })
        .collect();
    if rows.is_empty() {
        rows.push(Line::styled("no token matches", theme.muted()));
    }
    let mut filter_spans = vec![Span::styled("filter  ", theme.label())];
    filter_spans.extend(text_spans(&picker.filter, true, None, theme));
    Some(Popup {
        below,
        filter: Line::from(filter_spans),
        rows,
        highlighted,
        hint: app
            .tokens_unproven()
            .then(|| Line::styled(TOKENS_UNPROVEN, theme.muted())),
    })
}

impl Popup {
    /// The widest line it can show.
    fn widest(&self) -> usize {
        std::iter::once(&self.filter)
            .chain(&self.rows)
            .chain(&self.hint)
            .map(Line::width)
            .max()
            .unwrap_or(0)
    }

    /// Its lines in at most `room` rows where it can: when the rows do not fit, a window
    /// keeping the highlighted one, with a dim count above and below for those left out.
    /// When even that is too tall, the rows come first, then the counts, the filter and
    /// the hint.
    fn lines(&self, room: usize, theme: Theme) -> Vec<Line<'static>> {
        let fit = room
            .saturating_sub(1 + usize::from(self.hint.is_some()))
            .max(1);
        let (count, at) = (self.rows.len(), self.highlighted);
        let (start, end) = if count <= fit {
            (0, count)
        } else {
            let shown = fit.saturating_sub(1).max(1);
            if at < shown {
                (0, shown)
            } else if at >= count - shown {
                (count - shown, count)
            } else {
                let shown = fit.saturating_sub(2).max(1);
                (at + 1 - shown, at + 1)
            }
        };
        let more = |arrow: &str, hidden: usize| {
            Line::styled(format!("{arrow} {hidden} more"), theme.muted())
        };
        let mut lines = vec![self.filter.clone()];
        if start > 0 {
            lines.push(more("↑", start));
        }
        lines.extend_from_slice(&self.rows[start..end]);
        if end < count {
            lines.push(more("↓", count - end));
        }
        lines.extend(self.hint.clone());
        if lines.len() <= room.max(1) {
            return lines;
        }
        let shown = room.clamp(1, count);
        let start = (at + 1).saturating_sub(shown).min(count - shown);
        let end = start + shown;
        let mut spare = room.max(1) - shown;
        let mut take = |wanted: bool| {
            let taken = wanted && spare > 0;
            spare -= usize::from(taken);
            taken
        };
        let up = take(start > 0);
        let down = take(end < count);
        let filter = take(true);
        let hint = take(self.hint.is_some());
        let mut lines = Vec::with_capacity(room);
        if filter {
            lines.push(self.filter.clone());
        }
        if up {
            lines.push(more("↑", start));
        }
        lines.extend_from_slice(&self.rows[start..end]);
        if down {
            lines.push(more("↓", count - end));
        }
        if hint {
            lines.extend(self.hint.clone());
        }
        lines
    }
}

fn review(app: &App, theme: Theme) -> Body {
    let Some(review) = &app.review else {
        return plain(|_| {});
    };
    let draft = review.draft;
    let field = |label: &'static str, value: Span<'static>| {
        Line::from(vec![
            Span::styled(format!("{label:<9}  "), theme.label()),
            value,
        ])
    };
    let mut lines = vec![field(
        "network",
        Span::raw(format!("{} (chain id {})", app.network, app.chain_id)),
    )];
    match &review.name {
        Some(name) => {
            lines.push(field("to", Span::raw(name.to_string())));
            lines.push(Line::raw(format!(
                "           {}",
                draft.to.to_checksum(None)
            )));
        }
        None => lines.push(field("to", Span::raw(draft.to.to_checksum(None)))),
    }
    lines.push(field("amount", Span::raw(show(draft.amount, draft.asset))));
    lines.push(field("max fee", Span::raw(fee_text(&review.fee))));
    let max_total = match draft.asset {
        Asset::Eth => show(
            draft.amount.saturating_add(review.fee.max_cost()),
            Asset::Eth,
        ),
        Asset::Token(_) => format!(
            "{} + up to {}",
            show(draft.amount, draft.asset),
            show(review.fee.max_cost(), Asset::Eth)
        ),
    };
    lines.push(field("max total", Span::styled(max_total, theme.accent())));
    lines.push(Line::default());
    match review.refused {
        Some(reason) => lines.push(Line::styled(reason, theme.danger())),
        None => lines.push(Line::from(vec![
            Span::styled("y", theme.keycap()),
            Span::raw(" signs and sends · "),
            Span::styled("n", theme.keycap()),
            Span::raw(" goes back"),
        ])),
    }
    Body::Review {
        title: " review the transfer ",
        lines,
    }
}

/// Visual state of one step in the `Sending` lifecycle stepper.
#[derive(Clone, Copy)]
enum StepStatus {
    Done,
    Active,
    Pending,
    Failed,
    Warned,
}

impl StepStatus {
    const fn glyph(self) -> &'static str {
        match self {
            Self::Done => "✓",
            Self::Active => "●",
            Self::Pending => "○",
            Self::Failed | Self::Warned => "✕",
        }
    }

    const fn style(self, theme: Theme) -> Style {
        match self {
            Self::Done => theme.verified(),
            Self::Active => theme.accent(),
            Self::Pending => theme.muted(),
            Self::Failed => theme.danger(),
            Self::Warned => theme.warning(),
        }
    }
}

/// The 4-step lifecycle stepper line for `state`.
fn stepper_line(state: &SendState, theme: Theme) -> Line<'static> {
    let steps: [(StepStatus, &'static str); 4] = match state {
        SendState::Signing => [
            (StepStatus::Active, "Sign"),
            (StepStatus::Pending, "Broadcast"),
            (StepStatus::Pending, "Included"),
            (StepStatus::Pending, "Verified"),
        ],
        SendState::Pending => [
            (StepStatus::Done, "Sign"),
            (StepStatus::Active, "Broadcast"),
            (StepStatus::Pending, "Included"),
            (StepStatus::Pending, "Verified"),
        ],
        SendState::Included => [
            (StepStatus::Done, "Sign"),
            (StepStatus::Done, "Broadcast"),
            (StepStatus::Active, "Included"),
            (StepStatus::Pending, "Verified"),
        ],
        SendState::Succeeded => [
            (StepStatus::Done, "Sign"),
            (StepStatus::Done, "Broadcast"),
            (StepStatus::Done, "Included"),
            (StepStatus::Done, "Verified"),
        ],
        SendState::Failed => [
            (StepStatus::Done, "Sign"),
            (StepStatus::Done, "Broadcast"),
            (StepStatus::Done, "Included"),
            (StepStatus::Failed, "Reverted"),
        ],
        SendState::Rejected(_) => [
            (StepStatus::Done, "Sign"),
            (StepStatus::Failed, "Rejected"),
            (StepStatus::Pending, "Included"),
            (StepStatus::Pending, "Verified"),
        ],
        SendState::Dropped => [
            (StepStatus::Done, "Sign"),
            (StepStatus::Done, "Broadcast"),
            (StepStatus::Warned, "Dropped"),
            (StepStatus::Pending, "Verified"),
        ],
    };
    let mut spans = Vec::with_capacity(steps.len() * 2 - 1);
    for (at, (status, label)) in steps.into_iter().enumerate() {
        if at > 0 {
            spans.push(Span::styled(" ── ", theme.muted()));
        }
        spans.push(Span::styled(
            format!("{} {label}", status.glyph()),
            status.style(theme),
        ));
    }
    Line::from(spans)
}

/// The transfer under way: a scene with the cat once its receipt is verified, else a page.
fn sending(app: &App, now: Instant, theme: Theme) -> Body {
    let Some(sending) = &app.sending else {
        return plain(|_| {});
    };
    let ascii = match sending.state {
        SendState::Succeeded => Some(HAPPY),
        SendState::Failed => Some(SAD),
        SendState::Signing
        | SendState::Pending
        | SendState::Included
        | SendState::Rejected(_)
        | SendState::Dropped => None,
    };
    let mut lines = vec![stepper_line(&sending.state, theme)];
    if ascii.is_none() {
        lines.push(Line::default());
    }
    lines.push(Line::raw(format!(
        "sending {} to {}",
        show(sending.draft.amount, sending.draft.asset),
        sending.draft.to.to_checksum(None)
    )));
    if let Some(hash) = sending.hash {
        lines.push(Line::from(vec![
            Span::styled("hash ", theme.label()),
            Span::raw(hash.to_string()),
        ]));
    }
    let (status, style) = match &sending.state {
        SendState::Signing => ("signing and sending...".to_owned(), theme.muted()),
        SendState::Pending if sending.still_pending() => (
            format!(
                "still pending after {} blocks; chibi keeps rebroadcasting it and bumps no fee",
                sending.pending_heads
            ),
            theme.warning(),
        ),
        SendState::Pending => (
            "pending: waiting to be included in a block".to_owned(),
            theme.muted(),
        ),
        SendState::Included => (
            "included in a block; verifying the receipt...".to_owned(),
            theme.muted(),
        ),
        SendState::Succeeded => (
            "sent! the receipt is verified with status 1".to_owned(),
            theme.verified(),
        ),
        SendState::Failed => (
            "the transfer failed: the verified receipt has status 0".to_owned(),
            theme.danger(),
        ),
        SendState::Rejected(reason) => (format!("not sent: {reason}"), theme.danger()),
        SendState::Dropped => (
            "this transfer was replaced or dropped: its nonce was used by another transaction"
                .to_owned(),
            theme.danger(),
        ),
    };
    lines.push(Line::styled(status, style));
    if let (SendState::Succeeded | SendState::Failed, Some(hash)) = (&sending.state, sending.hash) {
        lines.push(Line::styled(app.explorer.tx_url(hash), theme.info()));
    }
    match ascii {
        Some(ascii) => Body::Scene {
            cat: cat(app, now, ascii),
            lines,
        },
        None => plain(|page| page.append(&mut lines)),
    }
}

/// How far an activity's continuation rows sit in from the body's edge.
const HANGING_INDENT: &str = "    ";

/// `text` in lines at most `width` columns wide, broken at spaces with each continuation
/// [`HANGING_INDENT`] in, and a word wider than a continuation's room split at the width.
fn hanging(text: &str, width: usize) -> Vec<Line<'static>> {
    let columns = |text: &str| text.chars().count();
    if columns(text) <= width {
        return vec![Line::raw(text.to_owned())];
    }
    let words = text.trim_start_matches(' ');
    let mut line = text[..text.len() - words.len()].to_owned();
    let mut lines = Vec::new();
    let mut fresh = true;
    let mut gap = 1;
    for word in words.split(' ') {
        if word.is_empty() {
            gap += 1;
            continue;
        }
        if !fresh {
            if columns(&line) + gap + columns(word) > width {
                lines.push(Line::raw(std::mem::replace(
                    &mut line,
                    HANGING_INDENT.to_owned(),
                )));
            } else {
                line.extend(std::iter::repeat_n(' ', gap));
            }
        }
        let mut word = word;
        loop {
            let room = width.saturating_sub(columns(&line)).max(1);
            let Some((split, _)) = word.char_indices().nth(room) else {
                line.push_str(word);
                break;
            };
            line.push_str(&word[..split]);
            lines.push(Line::raw(std::mem::replace(
                &mut line,
                HANGING_INDENT.to_owned(),
            )));
            word = &word[split..];
        }
        fresh = false;
        gap = 1;
    }
    lines.push(Line::raw(line));
    lines
}

/// Renders a labelled field with `label_style` on the label (padded to `label_width`) and
/// `value_style` on the value, breaking long values into [`HANGING_INDENT`] continuations at
/// `width`.
fn hanging_field(
    label: &'static str,
    value: &str,
    label_width: usize,
    label_style: Style,
    value_style: Style,
    width: usize,
) -> Vec<Line<'static>> {
    let prefix = format!("  {label:<label_width$}  ");
    let prefix_cols = prefix.chars().count();
    if value.trim().is_empty() {
        return hanging(&format!("  {label}"), width)
            .into_iter()
            .map(|line| line.style(label_style))
            .collect();
    }
    if prefix_cols + value.chars().count() <= width {
        return vec![Line::from(vec![
            Span::styled(prefix, label_style),
            Span::styled(value.to_owned(), value_style),
        ])];
    }
    let mut lines = Vec::new();
    let first_word = value.split(' ').find(|word| !word.is_empty());
    let mut current_prefix =
        if first_word.is_some_and(|word| prefix_cols + word.chars().count() <= width) {
            Some(Span::styled(prefix, label_style))
        } else {
            lines.extend(
                hanging(&format!("  {label}"), width)
                    .into_iter()
                    .map(|line| line.style(label_style)),
            );
            None
        };
    let mut value_buf = if current_prefix.is_some() {
        String::new()
    } else {
        HANGING_INDENT.to_owned()
    };
    let mut fresh = true;
    let mut gap = 1;
    for word in value.trim_start_matches(' ').split(' ') {
        if word.is_empty() {
            gap += 1;
            continue;
        }
        let used = current_prefix
            .as_ref()
            .map_or(0, |span| span.content.chars().count())
            + value_buf.chars().count();
        if !fresh {
            if used + gap + word.chars().count() > width {
                lines.push(finish_field_line(
                    current_prefix.take(),
                    std::mem::replace(&mut value_buf, HANGING_INDENT.to_owned()),
                    value_style,
                ));
            } else {
                value_buf.extend(std::iter::repeat_n(' ', gap));
            }
        }
        let mut word = word;
        loop {
            let used = current_prefix
                .as_ref()
                .map_or(0, |span| span.content.chars().count())
                + value_buf.chars().count();
            let room = width.saturating_sub(used).max(1);
            let Some((split, _)) = word.char_indices().nth(room) else {
                value_buf.push_str(word);
                break;
            };
            value_buf.push_str(&word[..split]);
            lines.push(finish_field_line(
                current_prefix.take(),
                std::mem::replace(&mut value_buf, HANGING_INDENT.to_owned()),
                value_style,
            ));
            word = &word[split..];
        }
        fresh = false;
        gap = 1;
    }
    if current_prefix.is_some() || !value_buf.is_empty() {
        lines.push(finish_field_line(current_prefix, value_buf, value_style));
    }
    lines
}

fn finish_field_line(
    prefix: Option<Span<'static>>,
    text: String,
    value_style: Style,
) -> Line<'static> {
    match prefix {
        Some(prefix) => Line::from(vec![prefix, Span::styled(text, value_style)]),
        None => Line::styled(text, value_style),
    }
}

/// The history pane: the account (with position counter when populated), its dim coverage
/// line, then a table of its entries with the selected one marked.
fn history(app: &App, theme: Theme) -> Body {
    let Some(account) = app.history_account() else {
        return rows(Vec::new());
    };
    let read = app
        .history
        .as_ref()
        .and_then(|cache| Some((cache.read.as_ref()?, cache.selected)));
    let Some(((_, history), selected)) = read.filter(|((read, _), _)| *read == account) else {
        return rows(vec![
            Row::Text(Line::raw(format!("  {}", account.to_checksum(None)))),
            Row::Text(Line::styled("  reading history...", theme.muted())),
        ]);
    };
    let account_line = if history.entries.is_empty() {
        Line::raw(format!("  {}", account.to_checksum(None)))
    } else {
        Line::from(vec![
            Span::raw(format!("  {}   ", account.to_checksum(None))),
            Span::styled(
                format!("{} / {}", selected + 1, history.entries.len()),
                theme.muted(),
            ),
        ])
    };
    let mut head = vec![
        Row::Text(account_line),
        Row::Hanging(format!("  {}", history.coverage), theme.muted()),
    ];
    if history.entries.is_empty() {
        return rows(head);
    }
    head.insert(0, Row::Text(Line::default()));
    head.push(Row::Text(Line::default()));
    Body::History {
        head,
        table: Table::new(&history.entries, Some(selected)),
    }
}

/// The selected entry's details from display row `first` on, rendered directly from
/// [`DetailLine`] with semantic styles; the table when nothing is selected or the entries
/// read are about another account than the one in view.
fn detail(app: &App, first: usize, theme: Theme) -> Body {
    let account = app.history_account();
    let selected = app.history.as_ref().and_then(|pane| {
        let (_, history) = pane
            .read
            .as_ref()
            .filter(|(read, _)| Some(*read) == account)?;
        history.entries.get(pane.selected)
    });
    let Some(entry) = selected else {
        return history(app, theme);
    };
    let rows = entry
        .detail
        .iter()
        .map(|line| match line {
            DetailLine::Blank => Row::Text(Line::default()),
            DetailLine::Field { label, value } => {
                let value_style = match (*label, value.as_str()) {
                    ("status", "success") => theme.verified(),
                    ("status", "failed") => theme.danger(),
                    _ => Style::new(),
                };
                Row::DetailField {
                    label,
                    value: value.clone(),
                    label_width: 11,
                    label_style: theme.label(),
                    value_style,
                }
            }
            DetailLine::Text(text) => {
                let style = if text.starts_with("https://") || text.starts_with("http://") {
                    theme.info()
                } else if text.contains("zero transfer you did not send") || text.starts_with('⚠')
                {
                    theme.danger()
                } else if text.starts_with('+') {
                    theme.inflow()
                } else if text.starts_with('-') {
                    theme.outflow()
                } else {
                    Style::new()
                };
                Row::Hanging(format!("  {text}"), style)
            }
        })
        .collect();
    Body::Detail { rows, first }
}

/// The keys the footer names for `app`'s current overlay, log focus, or screen.
fn keys(app: &App) -> Vec<KeyHint> {
    match &app.overlay {
        Overlay::Help { .. } => {
            return vec![
                KeyHint::new("↑↓/jk", "scroll"),
                KeyHint::new("PgUp/PgDn", "page"),
                KeyHint::new("g/G", "ends"),
                KeyHint::new("?/F1/Esc", "close"),
            ];
        }
        Overlay::Receive(receive) => {
            let mut out = vec![KeyHint::new("1/c", "addr")];
            if app.telemetry.rpc_url.is_some() {
                out.push(KeyHint::new("2/u", "rpc"));
            }
            if receive.ens_name.is_some() {
                out.push(KeyHint::new("3", "ens"));
            }
            out.push(KeyHint::new("↑↓/Enter", "copy"));
            out.push(KeyHint::new("r/Esc", "close"));
            return out;
        }
        Overlay::History(HistoryView::List) if app.history.is_some() => {
            let mut out = vec![
                KeyHint::new("↑↓", "choose"),
                KeyHint::new("Enter", "detail"),
            ];
            if app
                .selected_history_entry()
                .is_some_and(|entry| entry.hash.is_some())
            {
                out.push(KeyHint::new("c", "hash"));
            }
            out.push(KeyHint::new("h/Esc", "close"));
            out.push(KeyHint::new("l", "logs"));
            out.push(KeyHint::new("q", "quit"));
            return out;
        }
        Overlay::History(HistoryView::Detail { .. }) if app.history.is_some() => {
            let mut out = vec![KeyHint::new("Esc", "back")];
            if app
                .selected_history_entry()
                .is_some_and(|entry| entry.hash.is_some())
            {
                out.push(KeyHint::new("c", "hash"));
                out.push(KeyHint::new("e", "link"));
            }
            if app.can_send_to_counterparty() {
                out.push(KeyHint::new("s", "send"));
            }
            out.push(KeyHint::new("h", "close"));
            out.push(KeyHint::new("l", "logs"));
            out.push(KeyHint::new("q", "quit"));
            return out;
        }
        Overlay::History(_) | Overlay::TokenPicker(_) | Overlay::None => {}
    }
    if app.log_drawer.is_focused() {
        return vec![
            KeyHint::new("↑↓/jk", "scroll"),
            KeyHint::new("PgUp/Dn", "page"),
            KeyHint::new("g/G", "ends"),
            KeyHint::new("Esc/L", "unfocus"),
            KeyHint::new("l", "close"),
        ];
    }
    let with_tail = |mut out: Vec<KeyHint>, history: bool| {
        if history {
            out.push(KeyHint::new("h", "history"));
        }
        out.push(KeyHint::new("l", "logs"));
        out.push(KeyHint::new("?", "help"));
        out.push(KeyHint::new("q", "quit"));
        out
    };
    let show_history = app.history_key() && !app.history_shown();
    match app.screen {
        Screen::Menu => vec![
            KeyHint::new("up/down", "choose"),
            KeyHint::new("Enter", "select"),
            KeyHint::new("Esc", "quit"),
        ],
        Screen::Backup => vec![
            KeyHint::new("Enter", "I wrote them down"),
            KeyHint::new("Esc", "back to the menu, discarding them"),
        ],
        Screen::Confirm => vec![
            KeyHint::new("Enter", "check"),
            KeyHint::new("ctrl+u", "clear"),
            KeyHint::new("Esc", "discard & back"),
        ],
        Screen::Import | Screen::Existing => vec![
            KeyHint::new("Enter", "continue"),
            KeyHint::new("ctrl+u", "clear"),
            KeyHint::new("Esc", "back to the menu"),
        ],
        Screen::Password => vec![
            KeyHint::new("up/down", "field"),
            KeyHint::new("Enter", "continue"),
            KeyHint::new("ctrl+u", "clear"),
            KeyHint::new("Esc", "back to the menu"),
        ],
        Screen::WatchAddress => vec![
            KeyHint::new("Enter", "watch"),
            KeyHint::new("ctrl+u", "clear"),
            KeyHint::new("Esc", "back"),
        ],
        Screen::Unlock if app.unlock_origin == UnlockOrigin::Direct => vec![
            KeyHint::new("Enter", "unlock"),
            KeyHint::new("ctrl+u", "clear"),
            KeyHint::new("Tab", "watch only"),
            KeyHint::new("Esc", "quit"),
        ],
        Screen::Unlock => vec![
            KeyHint::new("Enter", "unlock"),
            KeyHint::new("ctrl+u", "clear"),
            KeyHint::new("Tab", "watch only"),
            KeyHint::new("Esc", "back"),
        ],
        Screen::Waiting | Screen::Excited => with_tail(Vec::new(), false),
        Screen::Paused => with_tail(
            vec![KeyHint::new("c", "copy"), KeyHint::new("r", "recv")],
            show_history,
        ),
        Screen::Watching => {
            let mut out = Vec::with_capacity(7);
            if app.watched.len() > 1 {
                out.push(KeyHint::new("↑↓", "select"));
            }
            out.push(KeyHint::new("c", "copy"));
            out.push(KeyHint::new("r", "recv"));
            with_tail(out, show_history)
        }
        Screen::Ready if app.typing_recipient() => vec![
            KeyHint::new("↑↓", "field"),
            KeyHint::new("ctrl+u", "clear"),
            KeyHint::new("Enter", "review"),
            KeyHint::new("F1", "help"),
            KeyHint::new("Ctrl-C", "quit"),
        ],
        Screen::Ready if app.form.field == Field::Amount => with_tail(
            vec![
                KeyHint::new("↑↓", "field"),
                KeyHint::new("Enter", "review"),
                KeyHint::new("r", "recv"),
            ],
            show_history,
        ),
        Screen::Ready => with_tail(
            vec![
                KeyHint::new("↑↓", "field"),
                KeyHint::new("←→/↵", "token"),
                KeyHint::new("r", "recv"),
            ],
            show_history,
        ),
        Screen::Review => {
            let mut out = Vec::with_capacity(2);
            if app
                .review
                .as_ref()
                .is_some_and(|review| review.refused.is_none())
            {
                out.push(KeyHint::new("y", "send"));
            }
            out.push(KeyHint::new("n", "back"));
            with_tail(out, false)
        }
        Screen::Sending => {
            let mut out = vec![KeyHint::new("Enter", "back")];
            if let Some(sending) = &app.sending
                && sending.hash.is_some()
            {
                out.push(KeyHint::new("c", "hash"));
                if matches!(sending.state, SendState::Succeeded | SendState::Failed) {
                    out.push(KeyHint::new("e", "link"));
                }
            }
            with_tail(out, show_history)
        }
    }
}

/// `keys` rendered as keycap + dim label pairs separated by dim ` · `, as many to a row as fit
/// in `width` columns, none split across rows.
fn footer_lines(keys: &[KeyHint], width: u16, theme: Theme) -> Vec<Line<'static>> {
    let dim = theme.muted();
    let cap = theme.keycap();
    let separator = Span::styled(" · ", dim);
    let mut lines = Vec::new();
    let mut line = Line::default();
    for &hint in keys {
        let hint_width = hint.width();
        if !line.spans.is_empty() {
            if line.width() + separator.width() + hint_width <= usize::from(width) {
                line.push_span(separator.clone());
            } else {
                lines.push(std::mem::take(&mut line));
            }
        }
        line.push_span(Span::styled(hint.key, cap));
        line.push_span(Span::styled(" ", dim));
        line.push_span(Span::styled(hint.label, dim));
    }
    lines.push(line);
    lines
}

fn error_line(text: &str, theme: Theme) -> Line<'static> {
    Line::styled(format!("          {text}"), theme.danger())
}

fn balance(amount: Option<U256>, asset: Asset) -> String {
    amount.map_or_else(
        || format!("? {}", asset.symbol()),
        |amount| show(amount, asset),
    )
}

/// The fee caps: the most the transfer can cost, then its gas and fee per gas.
fn fee_text(fee: &Fee) -> String {
    format!(
        "{} ({} gas at up to {} gwei)",
        show(fee.max_cost(), Asset::Eth),
        fee.gas_limit,
        format_units(U256::from(fee.max_fee_per_gas), 9)
    )
}

/// `1m20s`-style elapsed time.
fn elapsed(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3_600 => format!("{}m{:02}s", seconds / 60, seconds % 60),
        _ => format!(
            "{}h{:02}m{:02}s",
            seconds / 3_600,
            seconds % 3_600 / 60,
            seconds % 60
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use alloy_primitives::{Address, address};
    use chibi_core::history::At;
    use chibi_node::{Network, Startup, Token};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::{Buffer, Cell};
    use ratatui::style::{Color, Modifier};

    use super::*;
    use crate::style::ColorProfile;
    use crate::tui::app::{
        Balances, EXCITED_FOR, EnsName, HistoryCache, HistoryLines, LogDrawer, Notice, Overlay,
        Picker, ReceiveModal, Review, Sending,
    };
    use crate::tui::theme;
    use crate::tui::transfer::Draft;

    const SENDER: Address = address!("0x17c5185167401ed00cf5f5b2fc97d9bbfdb7d025");
    const TKN: Token = Token {
        symbol: "TKN",
        name: "Test token",
        address: address!("0x00000000000000000000000000000000000070c3"),
        decimals: 6,
    };
    const REGISTRY: &[Token] = &[TKN];
    const WEIHAN: Address = address!("0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7");

    fn screen(app: &App, logs: &[String]) -> String {
        sized(app, logs, 120, 30)
    }

    fn sized(app: &App, logs: &[String], width: u16, height: u16) -> String {
        let buffer = drawn(app, logs, width, height);
        let width = usize::from(buffer.area().width);
        buffer
            .content()
            .chunks(width)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn drawn(app: &App, logs: &[String], width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let snapshot = if app.log_drawer.is_open() {
            let pane = log_pane(true);
            let theme = Theme::new(app.color_profile);
            let area = inner(Rect::new(0, 0, width, height), pane);
            let notice =
                notice_view(app).map(|notice| notice_paragraph(&notice, area.width, theme));
            let keys = keys(app);
            let ([_, _, _, log_area], _) = split(area, &keys, notice.as_ref(), pane, theme);
            let visible = usize::from(log_area.height.saturating_sub(2));
            LogSnapshot::from_slice(logs, visible, app.log_drawer.offset_from_bottom())
        } else {
            LogSnapshot::default()
        };
        terminal
            .draw(|frame| draw(frame, View::new(app, snapshot, Instant::now())))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    /// The text inside the card on a `width` x `height` terminal, one row per line.
    fn inside(app: &App, logs: &[String], width: u16, height: u16) -> String {
        let pane = if app.log_drawer.is_open() {
            LOG_PANE_LINES + 2
        } else {
            0
        };
        let card = card(Rect::new(0, 0, width, height), pane).unwrap();
        let buffer = drawn(app, logs, width, height);
        (card.y + 1..card.bottom() - 1)
            .map(|y| {
                (card.x + 2..card.right() - 2)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Asserts that `cat`'s cells are drawn with their top left corner at (`x`, `y`).
    fn assert_cat_at(buffer: &Buffer, cat: &[Line<'_>], x: u16, y: u16) {
        for (row, line) in (y..).zip(cat) {
            for (column, span) in (x..).zip(&line.spans) {
                let cell = &buffer[(column, row)];
                assert_eq!(
                    (
                        cell.symbol(),
                        Some(cell.fg).filter(|&fg| fg != Color::Reset),
                        Some(cell.bg).filter(|&bg| bg != Color::Reset)
                    ),
                    (span.content.as_ref(), span.style.fg, span.style.bg),
                    "({column}, {row})"
                );
            }
        }
    }

    /// Row `y` of `buffer` from column `x` on.
    fn row_from(buffer: &Buffer, x: u16, y: u16) -> String {
        (x..buffer.area().width)
            .map(|x| buffer[(x, y)].symbol())
            .collect()
    }

    fn half_block(symbol: &str) -> bool {
        matches!(symbol, "▀" | "▄")
    }

    fn waiting() -> App {
        let mut app = App::new(Network::Sepolia, 11_155_111, REGISTRY, false);
        app.unlocked(Ok(SENDER));
        app.startup(
            Startup::Waiting {
                peers: 12,
                state_peers: 0,
                elapsed: Duration::from_secs(80),
            },
            Instant::now(),
        );
        app
    }

    #[test]
    fn unlock_masks_the_password() {
        let mut app = App::new(Network::Sepolia, 11_155_111, REGISTRY, false);
        app.password.paste("hunter2", false);
        let shown = screen(&app, &[]);
        assert!(shown.contains("password  *******"), "{shown}");
        assert!(!shown.contains("hunter2"), "{shown}");
    }

    #[test]
    fn waiting_shows_the_dozing_cat_and_the_peer_counts() {
        let mut app = waiting();
        let shown = screen(&app, &[]);
        assert!(shown.contains(" ( -.- )  z"), "{shown}");
        assert!(
            shown.contains("looking for a state peer · peers 12 · state peers 0 · 1m20s"),
            "{shown}"
        );
        let now = Instant::now();
        app.tick(now);
        app.tick(now);
        assert!(screen(&app, &[]).contains(" ( o.- )"));
        assert!(!shown.contains('▀') && !shown.contains('▄'), "{shown}");
        let buffer = drawn(&waiting(), &[], 120, 40);
        assert!(row_from(&buffer, 53, 16).starts_with("  /\\_/\\ "));
        assert!(row_from(&buffer, 53, 17).starts_with(" ( -.- )  z"));
        assert_eq!(buffer[(52, 17)].symbol(), " ");
    }

    #[test]
    fn waiting_with_pixel_cats_draws_the_dozing_cat_in_half_blocks() {
        const OUTLINE: Color = Color::Rgb(59, 42, 32);
        let mut app = waiting();
        app.color_profile = ColorProfile::TrueColor;
        app.width = 100;
        let buffer = drawn(&app, &[], 100, 30);
        let cell = |x: u16, y: u16| {
            let cell = &buffer[(x, y)];
            (cell.symbol(), cell.fg, cell.bg)
        };
        assert_eq!(cell(39, 10), (" ", Color::Reset, Color::Reset));
        assert_eq!(cell(42, 10), ("▄", OUTLINE, Color::Reset));
        assert_eq!(cell(41, 11), ("▀", OUTLINE, OUTLINE));
        assert_eq!(
            cell(42, 11),
            ("▀", Color::Rgb(242, 139, 155), Color::Rgb(242, 139, 155))
        );
        let shown = screen(&app, &[]);
        assert!(
            shown.contains("looking for a state peer · peers 12 · state peers 0 · 1m20s"),
            "{shown}"
        );
        assert!(!shown.contains("( -.- )"), "{shown}");
    }

    #[test]
    fn the_card_is_centered_capped_and_gives_way_on_small_terminals() {
        let card = |width, height, pane| card(Rect::new(0, 0, width, height), pane);
        assert_eq!(card(200, 60, 0), Some(Rect::new(40, 12, 120, 36)));
        assert_eq!(card(80, 24, 0), Some(Rect::new(2, 1, 76, 22)));
        assert_eq!(
            card(120, 40, LOG_PANE_LINES + 2),
            Some(Rect::new(2, 1, 116, 38))
        );
        assert_eq!(card(43, 30, 0), None);
        assert_eq!(card(80, 13, 0), None);
    }

    #[test]
    fn waiting_sits_in_a_rounded_card_with_the_cat_twice_as_big_and_centered() {
        let mut app = waiting();
        app.color_profile = ColorProfile::TrueColor;
        app.width = 120;
        let buffer = drawn(&app, &[], 120, 40);
        let card = Rect::new(2, 2, 116, 36);
        for (at, corner) in [
            ((2, 2), "╭"),
            ((117, 2), "╮"),
            ((2, 37), "╰"),
            ((117, 37), "╯"),
        ] {
            assert_eq!(buffer[at].symbol(), corner, "{at:?}");
        }
        let header = format!(" {} ", header_line(&app, Theme::new(app.color_profile)));
        assert!(row_from(&buffer, 3, 2).starts_with(&header), "{header}");
        assert!(
            row_from(&buffer, 3, 2).contains(" ○ waiting · 12p ╮"),
            "{}",
            row_from(&buffer, 3, 2)
        );
        for y in 0..40 {
            for x in 0..120 {
                if !card.contains((x, y).into()) {
                    assert_eq!(buffer[(x, y)], Cell::default(), "({x}, {y})");
                }
            }
        }
        let cat = cat::lines(&cat::frame(Pose::Dozing, 0), 2);
        assert_eq!(cat[0].width(), 44);
        assert_cat_at(&buffer, &cat, 38, 10);
        let status = "looking for a state peer · peers 12 · state peers 0 · 1m20s";
        assert_eq!(status.chars().count(), 59);
        assert!(row_from(&buffer, 31, 27).starts_with(status));
        assert_eq!(buffer[(30, 27)].symbol(), " ");
    }

    #[test]
    fn the_cat_is_its_own_size_on_an_80_by_24_terminal() {
        let mut app = waiting();
        app.color_profile = ColorProfile::TrueColor;
        app.width = 80;
        let buffer = drawn(&app, &[], 80, 24);
        assert_eq!(buffer[(2, 1)].symbol(), "╭");
        assert_eq!(buffer[(77, 22)].symbol(), "╯");
        assert_cat_at(&buffer, &cat::lines(&cat::frame(Pose::Dozing, 0), 1), 29, 6);
        let status = "looking for a state peer · peers 12 · state peers 0 · 1m20s";
        assert!(row_from(&buffer, 11, 15).starts_with(status));
        assert_eq!(buffer[(10, 15)].symbol(), " ");
    }

    #[test]
    fn the_ascii_cats_fit_the_columns_they_are_centered_in() {
        let widest = DOZING
            .iter()
            .chain(&EXCITED)
            .chain(&SLEEPY)
            .chain([&HAPPY, &SAD])
            .flatten()
            .map(|line| line.chars().count())
            .max();
        assert_eq!(widest, Some(usize::from(ASCII_CAT_COLUMNS)));
    }

    #[test]
    fn a_small_terminal_keeps_the_borderless_layout() {
        let app = waiting();
        let shown = sized(&app, &[], 40, 12);
        assert!(shown.starts_with("chibi · "), "{shown}");
        assert!(!shown.contains('╭') && !shown.contains('│'), "{shown}");
        assert!(
            shown
                .lines()
                .last()
                .unwrap()
                .starts_with("l logs · ? help · q quit"),
            "{shown}"
        );
    }

    #[test]
    fn excited_shows_the_found_peer() {
        let mut app = waiting();
        app.startup(Startup::FoundStatePeer, Instant::now());
        let shown = screen(&app, &[]);
        assert!(shown.contains("found a state peer!"), "{shown}");
        assert!(shown.contains("( ^o^ )"), "{shown}");
    }

    fn ready() -> App {
        let mut app = waiting();
        let now = Instant::now();
        app.startup(Startup::Serving, now);
        app.tick(now + EXCITED_FOR);
        app.health(100, 1);
        app.balances(Balances {
            eth: Some(U256::from(3_000_000_000_000_000_000u64)),
            tokens: vec![(TKN, U256::from(1_500_000))],
            name: None,
        });
        app
    }

    #[test]
    fn ready_shows_the_form() {
        let shown = screen(&ready(), &[]);
        for expected in [
            "from    0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025   3.00 ETH",
            "  token   < ETH >   3.00 ETH",
            "▸ amount",
            "  to",
            "  fee",
            "Enter review",
        ] {
            assert!(shown.contains(expected), "{expected}\n{shown}");
        }
    }

    #[test]
    fn the_header_names_the_primary_name_before_the_address() {
        let mut app = ready();
        assert_eq!(
            header_line(&app, Theme::new(app.color_profile)).to_string(),
            "chibi · sepolia · 0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025"
        );
        app.balances(Balances {
            name: Some("weihan.eth".to_owned()),
            ..app.balances.clone()
        });
        assert_eq!(
            header_line(&app, Theme::new(app.color_profile)).to_string(),
            "chibi · sepolia · weihan.eth · 0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025"
        );
    }

    #[test]
    fn the_to_row_shows_a_name_resolving_then_its_address_or_why_not() {
        let mut app = ready();
        let now = Instant::now();
        app.form.field = Field::To;
        app.form.to.set("weihan.eth");
        let weihan = EnsName::parse("weihan.eth").unwrap();
        let (id, asked) = app.resolve_request(now).unwrap();
        assert_eq!(asked, weihan);
        let rows = inside_rows(&app, 120, 40);
        let to = rows
            .iter()
            .position(|row| row == "▸ to      weihan.eth")
            .unwrap();
        assert_eq!(rows[to + 1], "          resolving...");

        app.resolved(id, Ok(WEIHAN), now);
        let rows = inside_rows(&app, 120, 40);
        assert_eq!(
            rows[to + 1],
            "          → 0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7"
        );

        let offchain = "offchain.eth is served offchain, which chibi does not follow";
        app.form.to.set("offchain.eth");
        let (id, _) = app.resolve_request(now).unwrap();
        app.resolved(id, Err(offchain.to_owned()), now);
        let buffer = drawn(&app, &[], 120, 40);
        let rows = inside_rows(&app, 120, 40);
        assert_eq!(rows[to + 1], format!("          {offchain}"));
        let card = card(Rect::new(0, 0, 120, 40), 0).unwrap();
        let row = card.y + 1 + u16::try_from(to + 1).unwrap();
        assert_eq!(buffer[(card.x + 12, row)].fg, Color::Red);
    }

    #[test]
    fn on_the_to_field_the_footer_clears_with_ctrl_u_quits_with_ctrl_c_and_drops_the_log_key() {
        let mut app = ready();
        app.form.field = Field::To;
        let rows = inside_rows(&app, 120, 40);
        assert_eq!(
            rows[rows.len() - 2..],
            [
                "",
                "↑↓ field · ctrl+u clear · Enter review · F1 help · Ctrl-C quit"
            ]
        );
    }

    #[test]
    fn text_fields_and_screens_name_ctrl_u_in_the_footer() {
        let clears = |app: &App| {
            keys(app)
                .iter()
                .any(|hint| hint.key == "ctrl+u" && hint.label == "clear")
        };
        let mut app = ready();
        for (field, expected) in [
            (Field::Token, false),
            (Field::Amount, false),
            (Field::To, true),
        ] {
            app.form.field = field;
            assert_eq!(clears(&app), expected, "{field:?}");
        }
        for (screen, expected) in [
            (Screen::Unlock, true),
            (Screen::Menu, false),
            (Screen::Backup, false),
            (Screen::Confirm, true),
            (Screen::Import, true),
            (Screen::Existing, true),
            (Screen::Password, true),
            (Screen::WatchAddress, true),
            (Screen::Waiting, false),
            (Screen::Watching, false),
            (Screen::Review, false),
            (Screen::Sending, false),
        ] {
            app.screen = screen;
            assert_eq!(clears(&app), expected, "{screen:?}");
        }
    }

    #[test]
    fn review_shows_the_name_and_the_address_it_resolved_to() {
        let mut app = ready();
        app.review = Some(Review {
            draft: Draft {
                asset: Asset::Eth,
                to: WEIHAN,
                amount: U256::from(1_000_000_000_000_000u64),
            },
            name: Some(EnsName::parse("weihan.eth").unwrap()),
            fee: Fee {
                gas_limit: 21_000,
                max_fee_per_gas: 2_750_000_000,
                max_priority_fee_per_gas: 1_000_000_000,
            },
            refused: None,
        });
        app.screen = Screen::Review;
        let rows = inside_rows(&app, 120, 40);
        let to = rows
            .iter()
            .position(|row| row.contains("to         weihan.eth"))
            .unwrap();
        assert!(
            rows[to + 1].contains("0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7"),
            "{rows:#?}"
        );
        assert_eq!(rows[to + 1].find("0x"), rows[to].find("weihan"));
    }

    #[test]
    fn the_idle_cat_sits_right_of_the_form_only_on_wide_terminals() {
        let mut app = ready();
        app.width = 120;
        let plain = drawn(&app, &[], 120, 30);
        app.color_profile = ColorProfile::TrueColor;
        let with_cat = drawn(&app, &[], 120, 30);
        let form_right = (2..14)
            .flat_map(|y| (4..116).map(move |x| (x, y)))
            .filter(|&at| plain[at].symbol() != " ")
            .map(|(x, _)| x)
            .max()
            .unwrap();
        let mut cat_cells = 0;
        for y in 0..30 {
            for x in 0..120 {
                if plain[(x, y)].symbol() != " " {
                    assert_eq!(
                        plain[(x, y)].symbol(),
                        with_cat[(x, y)].symbol(),
                        "({x}, {y})"
                    );
                }
                if half_block(with_cat[(x, y)].symbol()) {
                    assert!(x > form_right, "({x}, {y}) right of {form_right}");
                    cat_cells += 1;
                }
            }
        }
        assert!(cat_cells > 50, "{cat_cells}");
        let cat_columns = |buffer: &Buffer| {
            let columns: Vec<u16> = buffer
                .content()
                .iter()
                .enumerate()
                .filter(|(_, cell)| half_block(cell.symbol()))
                .map(|(at, _)| buffer.pos_of(at).0)
                .collect();
            columns.iter().max().unwrap() - columns.iter().min().unwrap() + 1
        };
        assert_eq!(cat_columns(&with_cat), 16);
        app.pinned(6, 6, true);
        assert_eq!(cat_columns(&drawn(&app, &[], 120, 40)), 32);

        app.color_profile = ColorProfile::Ansi16;
        app.width = 60;
        let narrow = sized(&app, &[], 60, 30);
        app.color_profile = ColorProfile::TrueColor;
        assert_eq!(sized(&app, &[], 60, 30), narrow);
        assert!(self::cat_cells(&drawn(&app, &[], 60, 30)).is_empty());
        app.width = 100;
        assert_eq!(sized(&app, &[], 60, 30), narrow);
        assert!(self::cat_cells(&drawn(&app, &[], 60, 30)).is_empty());
    }

    #[test]
    fn the_token_row_says_more_tokens_appear_until_every_pinned_key_is_held() {
        const HINT: &str = "more tokens appear once their balances are proven";
        let mut app = ready();
        app.pinned(4, 6, true);
        assert!(screen(&app, &[]).contains(HINT));
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    View::new(&app, LogSnapshot::default(), Instant::now()),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = (0..30)
            .find(|&y| {
                (0..100)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("  token   < ETH >   3.00 ETH   more tokens appear")
            })
            .expect("the token row carries the hint");
        let hint_x = (0..100)
            .find(|&x| buffer[(x, row)].symbol() == "m")
            .unwrap();
        assert!(buffer[(hint_x, row)].modifier.contains(Modifier::DIM));
        let token_x = (0..100)
            .find(|&x| buffer[(x, row)].symbol() == "<")
            .unwrap();
        assert!(!buffer[(token_x, row)].modifier.contains(Modifier::DIM));

        app.pinned(6, 6, true);
        assert!(!screen(&app, &[]).contains(HINT));
    }

    /// The form on the token row holding 3 ETH, 25 USDC and 0.5 WETH, sending WETH.
    fn on_the_token_row() -> App {
        const USDC: Token = Token {
            symbol: "USDC",
            name: "USD Coin (Circle)",
            address: address!("0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238"),
            decimals: 6,
        };
        const WETH: Token = Token {
            symbol: "WETH",
            name: "Wrapped Ether",
            address: address!("0xfFf9976782d46CC05630D1f6eBAb18b2324d6B14"),
            decimals: 18,
        };
        let mut app = ready();
        app.balances(Balances {
            eth: Some(U256::from(3_000_000_000_000_000_000u64)),
            tokens: vec![
                (USDC, U256::from(25_000_000)),
                (WETH, U256::from(500_000_000_000_000_000u64)),
            ],
            name: None,
        });
        app.form.asset = Asset::Token(WETH);
        app.form.field = Field::Token;
        app
    }

    #[test]
    fn the_token_list_opens_below_the_token_row_and_leaves_the_form_in_place() {
        let mut app = on_the_token_row();
        let closed = drawn(&app, &[], 120, 40);
        let shown = sized(&app, &[], 120, 40);
        assert!(
            shown.contains("▸ token   < WETH >   0.50 WETH   Enter to choose   more tokens"),
            "{shown}"
        );
        assert!(
            row_from(&closed, 4, 4).starts_with("  from    0x17c5"),
            "{shown}"
        );
        let row = row_from(&closed, 4, 5);
        let hint_x = 4 + u16::try_from(row.find("Enter").unwrap()).unwrap();
        assert!(closed[(hint_x, 5)].modifier.contains(Modifier::DIM));
        assert!(!closed[(hint_x - 4, 5)].modifier.contains(Modifier::DIM));
        assert!(!shown.contains("choose a token"), "{shown}");

        app.overlay = Overlay::TokenPicker(Picker {
            filter: TextInput::new(),
            highlighted: app.assets()[2],
        });
        let open = drawn(&app, &[], 120, 40);
        let shown = sized(&app, &[], 120, 40);
        for expected in [
            "╭choose a token",
            "│  ETH   Ether              3.00 ETH",
            "│  USDC  USD Coin (Circle)  25.00 USDC",
            "│▸ WETH  Wrapped Ether      0.50 WETH",
            "│more tokens appear once their balances are proven",
            "╰type to filter · Enter pick · Esc cancel",
        ] {
            assert!(shown.contains(expected), "{expected}\n{shown}");
        }
        let corner = |symbol: &str| {
            (0..40)
                .flat_map(|y| (0..120).map(move |x| (x, y)))
                .find(|&at| open[at].symbol() == symbol && closed[at].symbol() != symbol)
                .unwrap()
        };
        let (left, top) = corner("╭");
        let (right, bottom) = corner("╯");
        assert_eq!((left, top), (6, 6), "{shown}");
        for y in 0..40 {
            for x in 0..120 {
                if !(left..=right).contains(&x) || !(top..=bottom).contains(&y) {
                    assert_eq!(open[(x, y)], closed[(x, y)], "({x}, {y})\n{shown}");
                }
            }
        }

        let mut filter = TextInput::new();
        filter.set("dai");
        app.overlay = Overlay::TokenPicker(Picker {
            filter,
            highlighted: Asset::Eth,
        });
        let shown = sized(&app, &[], 120, 40);
        assert!(shown.contains("│no token matches"), "{shown}");
        assert!(shown.contains("│filter  dai"), "{shown}");
    }

    #[test]
    fn the_token_list_fits_a_tiny_terminal() {
        let mut app = on_the_token_row();
        app.overlay = Overlay::TokenPicker(Picker {
            filter: TextInput::new(),
            highlighted: Asset::Eth,
        });
        for (width, height) in [(20, 8), (3, 2), (1, 1), (120, 5)] {
            sized(&app, &[], width, height);
        }
    }

    /// [`ready`] holding 4.019083742425574983 ETH, on the token row.
    fn rich() -> App {
        let mut app = ready();
        app.balances(Balances {
            eth: Some(U256::from(4_019_083_742_425_574_983u64)),
            tokens: vec![(TKN, U256::from(1_500_000))],
            name: None,
        });
        app.form.field = Field::Token;
        app
    }

    /// The rows inside the card on a `width` x `height` terminal, trailing blanks dropped.
    fn inside_rows(app: &App, width: u16, height: u16) -> Vec<String> {
        inside(app, &[], width, height)
            .lines()
            .map(|row| row.trim_end().to_owned())
            .collect()
    }

    #[test]
    fn a_form_row_too_wide_for_the_card_continues_under_its_values() {
        let app = rich();
        let rows = inside_rows(&app, 80, 24);
        assert_eq!(
            rows[1..7],
            [
                "  from    0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025",
                "          4.019083742425574983 ETH",
                "▸ token   < ETH >   4.019083742425574983 ETH   Enter to choose",
                "          more tokens appear once their balances are proven",
                "  amount  0.00 or max",
                "  to      0x… or name.eth",
            ],
            "{rows:#?}"
        );
        let buffer = drawn(&app, &[], 80, 24);
        assert_eq!(buffer[(14, 6)].symbol(), "m");
        assert!(buffer[(14, 6)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn a_wide_card_keeps_each_form_row_on_one_line() {
        let mut app = rich();
        let rows = inside_rows(&app, 200, 60);
        assert_eq!(
            rows[1..4],
            [
                "  from    0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025   4.019083742425574983 ETH",
                "▸ token   < ETH >   4.019083742425574983 ETH   Enter to choose   more tokens appear once their balances are proven",
                "  amount  0.00 or max",
            ],
            "{rows:#?}"
        );
        app.pinned(6, 6, true);
        let rows = inside_rows(&app, 120, 40);
        assert_eq!(
            rows[1..4],
            [
                "  from    0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025   4.019083742425574983 ETH",
                "▸ token   < ETH >   4.019083742425574983 ETH   Enter to choose",
                "  amount  0.00 or max",
            ],
            "{rows:#?}"
        );
    }

    #[test]
    fn the_footer_packs_its_keys_into_as_few_rows_as_hold_them() {
        let app = ready();
        let last = |rows: Vec<String>, count: usize| rows[rows.len() - count..].to_vec();
        assert_eq!(
            last(inside_rows(&app, 80, 24), 2),
            [
                "",
                "↑↓ field · Enter review · r recv · l logs · ? help · q quit",
            ]
        );
        assert_eq!(
            last(inside_rows(&app, 120, 40), 2),
            [
                "",
                "↑↓ field · Enter review · r recv · l logs · ? help · q quit",
            ]
        );
        let borderless = sized(&app, &[], 43, 30)
            .lines()
            .map(|row| row.trim_end().to_owned())
            .collect();
        assert_eq!(
            last(borderless, 3),
            [
                "",
                "↑↓ field · Enter review · r recv · l logs",
                "? help · q quit",
            ]
        );
    }

    #[test]
    fn the_token_list_opens_below_the_token_rows_last_line_on_an_80_by_24_terminal() {
        let mut app = on_the_token_row();
        let closed = drawn(&app, &[], 80, 24);
        let rows = inside_rows(&app, 80, 24);
        assert_eq!(
            rows[1..4],
            [
                "  from    0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025   3.00 ETH",
                "▸ token   < WETH >   0.50 WETH   Enter to choose",
                "          more tokens appear once their balances are proven",
            ],
            "{rows:#?}"
        );
        app.overlay = Overlay::TokenPicker(Picker {
            filter: TextInput::new(),
            highlighted: app.assets()[2],
        });
        let open = drawn(&app, &[], 80, 24);
        let shown = sized(&app, &[], 80, 24);
        let corner = |symbol: &str| {
            (0..24)
                .flat_map(|y| (0..80).map(move |x| (x, y)))
                .find(|&at| open[at].symbol() == symbol && closed[at].symbol() != symbol)
                .unwrap()
        };
        let (left, top) = corner("╭");
        let (right, bottom) = corner("╯");
        assert_eq!((left, top), (6, 6), "{shown}");
        for y in 0..24 {
            for x in 0..80 {
                if !(left..=right).contains(&x) || !(top..=bottom).contains(&y) {
                    assert_eq!(open[(x, y)], closed[(x, y)], "({x}, {y})\n{shown}");
                }
            }
        }
    }

    #[test]
    fn the_side_cat_doubles_only_where_its_bounds_fit_whole() {
        let bounds = cat::Bounds {
            columns: 3..19,
            rows: 2..16,
        };
        assert_eq!(side_cat_size(&bounds, 40, 20), Some((2, 32, 14)));
        assert_eq!(side_cat_size(&bounds, 32, 14), Some((2, 32, 14)));
        assert_eq!(side_cat_size(&bounds, 40, 13), Some((1, 16, 7)));
        assert_eq!(side_cat_size(&bounds, 31, 20), Some((1, 16, 7)));
        assert_eq!(side_cat_size(&bounds, 16, 3), Some((1, 16, 7)));
        assert_eq!(side_cat_size(&bounds, 15, 20), None);
    }

    #[test]
    fn the_token_list_stays_above_the_notice_and_footer() {
        let mut app = on_the_token_row();
        app.notice = Some(Notice::persistent(NoticeKind::Warn, "a notice"));
        let closed = drawn(&app, &[], 120, 10);
        app.overlay = Overlay::TokenPicker(Picker {
            filter: TextInput::new(),
            highlighted: app.assets()[2],
        });
        let open = drawn(&app, &[], 120, 10);
        let shown = sized(&app, &[], 120, 10);
        assert!(shown.contains("╭choose a token"), "{shown}");
        assert!(shown.contains("│▸ WETH"), "{shown}");
        assert_eq!(row_from(&open, 0, 8).trim_end(), "a notice", "{shown}");
        for x in 0..120 {
            assert_eq!(open[(x, 9)], closed[(x, 9)], "({x}, 9)\n{shown}");
        }
    }

    #[test]
    fn a_short_token_list_keeps_the_highlighted_row_first() {
        let popup = Popup {
            below: 0,
            filter: Line::raw("filter"),
            rows: ["  ETH", "  USDC", "> WETH"].map(Line::raw).to_vec(),
            highlighted: 2,
            hint: Some(Line::raw("hint")),
        };
        let text = |room| {
            popup
                .lines(room, Theme::new(ColorProfile::Plain))
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        assert_eq!(text(1), ["> WETH"]);
        assert_eq!(text(2), ["  USDC", "> WETH"]);
        assert_eq!(text(3), ["  ETH", "  USDC", "> WETH"]);
        assert_eq!(text(4), ["filter", "↑ 2 more", "> WETH", "hint"]);
        assert_eq!(text(5), ["filter", "  ETH", "  USDC", "> WETH", "hint"]);
    }

    #[test]
    fn a_long_token_list_scrolls_to_keep_the_highlighted_row_visible() {
        const fn token(symbol: &'static str, byte: u8) -> Token {
            let mut address = [0; 20];
            address[19] = byte;
            Token {
                symbol,
                name: "Test token",
                address: Address::new(address),
                decimals: 6,
            }
        }
        let mut app = ready();
        app.balances(Balances {
            eth: Some(U256::from(3_000_000_000_000_000_000u64)),
            tokens: ["TA", "TB", "TC", "TD", "TE", "TF", "TG"]
                .into_iter()
                .zip(1..)
                .map(|(symbol, byte)| (token(symbol, byte), U256::from(1_000_000)))
                .collect(),
            name: None,
        });
        app.form.field = Field::Token;
        let closed = drawn(&app, &[], 120, 13);
        app.overlay = Overlay::TokenPicker(Picker {
            filter: TextInput::new(),
            highlighted: app.assets()[7],
        });
        let open = drawn(&app, &[], 120, 13);
        let shown = sized(&app, &[], 120, 13);
        for expected in ["│↑ 5 more", "│  TE ", "│  TF ", "│▸ TG "] {
            assert!(shown.contains(expected), "{expected}\n{shown}");
        }
        assert!(!shown.contains("│  TD "), "{shown}");
        for x in 0..120 {
            assert_eq!(open[(x, 12)], closed[(x, 12)], "({x}, 12)\n{shown}");
        }
    }

    #[test]
    fn paused_shows_the_sleepy_cat_and_why() {
        let mut app = ready();
        app.health(101, 0);
        let shown = screen(&app, &[]);
        assert!(shown.contains("( u.u )"), "{shown}");
        assert!(shown.contains("waiting for a state peer"), "{shown}");
    }

    #[test]
    fn the_log_pane_shows_the_tail_of_the_log() {
        let mut app = ready();
        let logs: Vec<String> = (0..30).map(|n| format!("log line {n}")).collect();
        assert!(!screen(&app, &logs).contains("log line 29"));
        app.log_drawer = LogDrawer::Open {
            offset_from_bottom: 0,
            focused: false,
        };
        let shown = screen(&app, &logs);
        assert!(shown.contains("log line 29"), "{shown}");
        assert!(shown.contains("log line 20"), "{shown}");
        assert!(!shown.contains("log line 19"), "{shown}");
    }

    #[test]
    fn a_replaced_or_dropped_transfer_says_its_nonce_was_used() {
        let mut app = ready();
        app.screen = Screen::Sending;
        app.sending = Some(Sending {
            draft: Draft {
                asset: Asset::Eth,
                to: SENDER,
                amount: U256::from(1_000_000_000u64),
            },
            hash: Some(alloy_primitives::TxHash::ZERO),
            state: SendState::Dropped,
            pending_heads: 0,
        });
        let shown = screen(&app, &[]);
        assert!(
            shown.contains(
                "this transfer was replaced or dropped: its nonce was used by another transaction"
            ),
            "{shown}"
        );
    }

    const EXPLORER_TX: &str = "https://sepolia.etherscan.io/tx/0xb7f9b94255de07145c869c658b4a1b7f6fcfe3e155c56b031e7a2254c5f286e5";

    fn sent(state: SendState) -> String {
        let mut app = ready();
        app.screen = Screen::Sending;
        app.sending = Some(Sending {
            draft: Draft {
                asset: Asset::Eth,
                to: SENDER,
                amount: U256::from(1_000_000_000u64),
            },
            hash: Some(alloy_primitives::b256!(
                "0xb7f9b94255de07145c869c658b4a1b7f6fcfe3e155c56b031e7a2254c5f286e5"
            )),
            state,
            pending_heads: 0,
        });
        sized(&app, &[], 120, 40)
    }

    #[test]
    fn a_verified_send_links_its_explorer_page_on_one_line() {
        for state in [SendState::Succeeded, SendState::Failed] {
            let shown = sent(state);
            assert!(
                shown.lines().any(|row| row.contains(EXPLORER_TX)),
                "{shown}"
            );
        }
    }

    #[test]
    fn an_unverified_or_unsent_transfer_has_no_explorer_link() {
        for state in [
            SendState::Included,
            SendState::Signing,
            SendState::Rejected("nonce too low".to_owned()),
            SendState::Dropped,
        ] {
            let shown = sent(state);
            assert!(!shown.contains("etherscan"), "{shown}");
        }
    }

    #[test]
    fn elapsed_time_reads_like_1m20s() {
        assert_eq!(elapsed(Duration::from_secs(45)), "45s");
        assert_eq!(elapsed(Duration::from_secs(80)), "1m20s");
        assert_eq!(elapsed(Duration::from_secs(3_725)), "1h02m05s");
    }

    const ANVIL_PHRASE: &str = "test test test test test test test test test test test junk";

    fn setting_up() -> App {
        let mut app = App::new(Network::Sepolia, 11_155_111, REGISTRY, false);
        app.setup(None);
        app
    }

    #[test]
    fn setup_offers_three_ways_to_get_a_wallet_or_just_watching() {
        let mut app = setting_up();
        let shown = screen(&app, &[]);
        for expected in [
            "no keystore yet: set up the wallet to send from",
            "▸ create a new wallet",
            "  import a private key or recovery phrase",
            "  use an existing keystore file",
            "  just watch balances, without a wallet",
            "up/down choose · Enter select · Esc quit",
        ] {
            assert!(shown.contains(expected), "{expected}\n{shown}");
        }
        app.setup.choice = Choice::Existing;
        assert!(screen(&app, &[]).contains("▸ use an existing keystore file"));
    }

    #[test]
    fn the_backup_shows_the_twelve_words_numbered_once() {
        let mut app = setting_up();
        app.screen = Screen::Backup;
        app.setup.phrase = Some(zeroize::Zeroizing::new(
            ANVIL_PHRASE.replace("test junk", "test chibi"),
        ));
        let shown = screen(&app, &[]);
        for expected in [
            " 1. test",
            " 9. test",
            "11. test",
            "12. chibi",
            "write these words down. anyone with them controls this wallet. chibi will not show them again.",
        ] {
            assert!(shown.contains(expected), "{expected}\n{shown}");
        }
        assert_eq!(shown.matches("chibi").count(), 3, "{shown}");
    }

    #[test]
    fn the_confirmation_names_the_positions_and_masks_the_word() {
        let mut app = setting_up();
        app.screen = Screen::Confirm;
        app.setup.phrase = Some(zeroize::Zeroizing::new(ANVIL_PHRASE.to_owned()));
        app.setup.asked = [2, 8];
        app.setup.input.paste("tset", false);
        let shown = screen(&app, &[]);
        assert!(
            shown.contains("confirm your recovery phrase: enter words 3 and 9"),
            "{shown}"
        );
        assert!(shown.contains("word 3  ****"), "{shown}");
        assert!(!shown.contains("tset"), "{shown}");
        app.setup.asking = 1;
        app.setup.input.clear();
        assert!(screen(&app, &[]).contains("word 9  "));
    }

    #[test]
    fn secret_and_password_fields_never_render_their_text() {
        let mut app = setting_up();
        app.screen = Screen::Import;
        app.setup.input.paste("deadbeef", false);
        let shown = screen(&app, &[]);
        assert!(shown.contains("secret  ********"), "{shown}");
        assert!(!shown.contains("deadbeef"), "{shown}");

        app.setup.input.clear();
        app.screen = Screen::Password;
        app.password.paste("hunter22", false);
        app.setup.again.paste("hunter2", false);
        app.setup.entry = Entry::Again;
        let shown = screen(&app, &[]);
        assert!(shown.contains("  password  ********"), "{shown}");
        assert!(shown.contains("▸ again     *******"), "{shown}");
        assert!(!shown.contains("hunter"), "{shown}");
    }

    #[test]
    fn a_wallet_saved_without_its_config_shows_the_whole_way_to_start_again() {
        let path = Path::new(
            "/home/someone/.config/chibi/keystores/0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025.json",
        );
        let config = Path::new("/home/someone/.config/chibi/config.toml");
        let mut app = App::new(Network::Sepolia, 11_155_111, REGISTRY, false);
        app.unrecorded(SENDER, path, config, "the file is read-only");
        let shown: String = inside(&app, &[], 120, 30)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let notice: String = format!(
            "but could not record it in {}: the file is read-only. start with --keystore {} next time.",
            config.display(),
            path.display()
        )
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
        assert!(shown.contains(&notice), "{shown}");
    }

    fn squeezed(text: &str) -> String {
        text.chars().filter(|c| !c.is_whitespace()).collect()
    }

    #[test]
    fn the_quit_warning_shows_whole_over_a_pending_transfer_and_the_log_pane() {
        let mut app = ready();
        app.screen = Screen::Sending;
        app.sending = Some(Sending {
            draft: Draft {
                asset: Asset::Eth,
                to: SENDER,
                amount: U256::from(1_000_000_000u64),
            },
            hash: Some(alloy_primitives::TxHash::ZERO),
            state: SendState::Pending,
            pending_heads: 0,
        });
        let warning = "a transfer is still pending; chibi's outbox rebroadcasts it on the next run. press q again to quit";
        app.notice = Some(Notice::persistent(NoticeKind::Warn, warning));
        app.log_drawer = LogDrawer::Open {
            offset_from_bottom: 0,
            focused: false,
        };
        let logs: Vec<String> = (0..30).map(|i| format!("log line {i}")).collect();
        let shown = squeezed(&inside(&app, &logs, 100, 18));
        assert!(shown.contains(&squeezed(warning)), "{shown}");
    }

    #[test]
    fn a_long_notice_shows_whole_on_ready_with_the_log_pane() {
        let mut app = ready();
        let notice = "saved your wallet 0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025 to /home/someone/.config/chibi/keystores/0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025.json, but could not record it in /home/someone/.config/chibi/config.toml: the file is read-only. start with --keystore /home/someone/.config/chibi/keystores/0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025.json next time.";
        app.notice = Some(Notice::persistent(NoticeKind::Warn, notice));
        app.log_drawer = LogDrawer::Open {
            offset_from_bottom: 0,
            focused: false,
        };
        let logs: Vec<String> = (0..30).map(|i| format!("log line {i}")).collect();
        let shown = squeezed(&inside(&app, &logs, 80, 24));
        assert!(shown.contains(&squeezed(notice)), "{shown}");
    }

    #[test]
    fn a_notice_with_runs_of_spaces_and_wide_characters_shows_whole() {
        let mut app = ready();
        let notice = "could not write  /tmp/日本日本日本日本日本/a.json:  denied";
        app.notice = Some(Notice::persistent(NoticeKind::Warn, notice));
        let shown = squeezed(&sized(&app, &[], 20, 30));
        assert!(shown.contains(&squeezed(notice)), "{shown}");
    }

    #[test]
    fn a_notice_fits_exactly_between_the_header_and_the_footer() {
        let mut app = ready();
        let notice = "press q again to quit; a transfer is pending";
        app.notice = Some(Notice::persistent(NoticeKind::Warn, notice));
        let tall = sized(&app, &[], 30, 30);
        let tall: Vec<&str> = tall.lines().collect();
        app.log_drawer = LogDrawer::Open {
            offset_from_bottom: 0,
            focused: false,
        };
        let logs: Vec<String> = (0..30).map(|i| format!("log line {i}")).collect();
        let shown = sized(&app, &logs, 30, 4);
        let rows: Vec<&str> = shown.lines().collect();
        assert_eq!(rows[0], tall[0], "{shown}");
        assert_eq!(squeezed(&rows[1..3].concat()), squeezed(notice), "{shown}");
        assert_eq!(rows[3], tall[27], "{shown}");
    }

    /// Watching WEIHAN, named and holding 3 ETH and 1.5 TKN, and SENDER holding 0.25 ETH.
    fn watching() -> App {
        let mut app = watching_only(&[WEIHAN, SENDER]);
        app.refreshed(vec![
            (
                WEIHAN,
                Balances {
                    eth: Some(U256::from(3_000_000_000_000_000_000u64)),
                    tokens: vec![(TKN, U256::from(1_500_000))],
                    name: Some("weihan.eth".to_owned()),
                },
            ),
            (
                SENDER,
                Balances {
                    eth: Some(U256::from(250_000_000_000_000_000u64)),
                    tokens: Vec::new(),
                    name: None,
                },
            ),
        ]);
        app
    }

    /// Watching `addresses` with no balances yet, serving with a state peer.
    fn watching_only(addresses: &[Address]) -> App {
        let mut app = App::new(Network::Sepolia, 11_155_111, REGISTRY, false);
        app.watch_list(addresses);
        app.setup(None);
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let now = Instant::now();
        app.startup(Startup::Serving, now);
        app.tick(now + EXCITED_FOR);
        app.health(100, 1);
        app
    }

    #[test]
    fn watching_lists_each_address_with_its_name_and_balances() {
        const HINT: &str = "more tokens appear once their balances are proven";
        let mut app = watching();
        assert_eq!(app.screen, Screen::Watching);
        assert_eq!(
            header_line(&app, Theme::new(app.color_profile)).to_string(),
            "chibi · sepolia · watching"
        );
        let shown = inside(&app, &[], 120, 40);
        let weihan = shown
            .find("0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7   weihan.eth   3.00 ETH   1.50 TKN")
            .expect(&shown);
        let sender = shown
            .find("0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025   0.25 ETH")
            .expect(&shown);
        assert!(weihan < sender, "{shown}");
        assert!(shown.contains(HINT), "{shown}");
        assert!(shown.contains("l logs · ? help · q quit"), "{shown}");
        for absent in ["from", "amount", "fee", "Enter review"] {
            assert!(!shown.contains(absent), "{absent}\n{shown}");
        }
        app.pinned(6, 6, true);
        assert!(!inside(&app, &[], 120, 40).contains(HINT));
    }

    #[test]
    fn watching_clips_on_tiny_terminals_without_panicking() {
        let mut app = watching();
        app.color_profile = ColorProfile::TrueColor;
        app.width = 120;
        let logs: Vec<String> = (0..30).map(|i| format!("log line {i}")).collect();
        for logs_open in [false, true] {
            app.log_drawer = if logs_open {
                LogDrawer::Open {
                    offset_from_bottom: 0,
                    focused: false,
                }
            } else {
                LogDrawer::Closed
            };
            for (width, height) in [(1, 1), (10, 3), (30, 5), (43, 13), (44, 14), (70, 16)] {
                let shown = sized(&app, &logs, width, height);
                assert_eq!(shown.lines().count(), usize::from(height));
            }
        }
    }

    #[test]
    fn watching_scrolls_a_list_taller_than_the_body_by_address() {
        let addresses: Vec<Address> = (1..=12).map(Address::with_last_byte).collect();
        let rows = |at: std::ops::Range<usize>, selected: usize| {
            addresses[at.clone()]
                .iter()
                .enumerate()
                .map(|(offset, address)| {
                    let marker = if at.start + offset == selected {
                        "▸"
                    } else {
                        " "
                    };
                    format!("{marker} {}   ? ETH", address.to_checksum(None))
                })
                .collect::<Vec<_>>()
        };
        let shown = |app: &App| {
            inside(app, &[], 120, 16)
                .lines()
                .map(|line| line.trim_end().to_owned())
                .collect::<Vec<_>>()
        };
        let hint = format!("  {TOKENS_UNPROVEN}");
        let hint = hint.as_str();
        let footer = "↑↓ select · c copy · r recv · l logs · ? help · q quit";
        let mut app = watching_only(&addresses);
        let mut expected = vec![String::new()];
        expected.extend(rows(0..7, 0));
        expected.extend(["  ↓ 5 more", "", hint, footer].map(str::to_owned));
        assert_eq!(shown(&app), expected);

        for _ in 0..7 {
            app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        let mut expected = vec!["  ↑ 1 more".to_owned()];
        expected.extend(rows(1..8, 7));
        expected.extend(["  ↓ 4 more", "", hint, footer].map(str::to_owned));
        assert_eq!(shown(&app), expected);

        for _ in 0..20 {
            app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        let mut expected = vec!["  ↑ 4 more".to_owned()];
        expected.extend(rows(4..12, 11));
        expected.extend(["", hint, footer].map(str::to_owned));
        assert_eq!(shown(&app), expected);

        app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(shown(&app)[0], "  ↑ 4 more");
        for (width, height) in [(1, 1), (10, 3), (30, 5), (43, 13), (44, 14)] {
            assert_eq!(
                sized(&app, &[], width, height).lines().count(),
                usize::from(height)
            );
        }
    }

    #[test]
    fn a_watched_address_taller_than_the_body_shows_its_first_rows() {
        let address = |name: &'static str| Row::Form {
            label: Span::raw(name),
            values: (0..9).map(|i| Span::raw(format!("{i} TOKEN"))).collect(),
            base: Style::new(),
        };
        let hint = || vec![Row::Text(Line::raw("hint"))];
        let text = |list: WatchList, height: u16| {
            list.rows(height, Theme::new(ColorProfile::Plain))
                .into_iter()
                .take(usize::from(height))
                .map(|row| match row {
                    Row::Text(line) => line.to_string().trim_end().to_owned(),
                    Row::Form { .. } | Row::Hanging(..) | Row::DetailField { .. } => {
                        unreachable!()
                    }
                })
                .collect::<Vec<_>>()
        };
        let one = WatchList::new(vec![address("0xA")], 0, hint(), 10);
        assert_eq!(text(one, 3), ["0xA0 TOKEN", "   1 TOKEN", "   2 TOKEN"]);
        let two = || WatchList::new(vec![address("0xA"), address("0xB")], 1, hint(), 10);
        assert_eq!(text(two(), 3), ["0xB0 TOKEN", "   1 TOKEN", "   2 TOKEN"]);
        let mut expected = vec!["  ↑ 1 more".to_owned(), "0xB0 TOKEN".to_owned()];
        expected.extend((1..9).map(|i| format!("   {i} TOKEN")));
        assert_eq!(text(two(), 10), expected);
        assert!(text(two(), 0).is_empty());
    }

    #[test]
    fn an_oversized_watched_address_shows_its_address_with_the_log_pane_open() {
        let mut app = watching_only(&[WEIHAN]);
        app.refreshed(vec![(
            WEIHAN,
            Balances {
                eth: Some(U256::from(1)),
                tokens: vec![(TKN, U256::from(1_500_000)); 200],
                name: None,
            },
        )]);
        app.log_drawer = LogDrawer::Open {
            offset_from_bottom: 0,
            focused: false,
        };
        let shown = inside(&app, &[], 80, 24);
        assert!(shown.contains(&WEIHAN.to_checksum(None)), "{shown}");
    }

    #[test]
    fn a_watch_list_that_fits_shows_no_scroll_marks_or_key() {
        let twelve: Vec<Address> = (1..=12).map(Address::with_last_byte).collect();
        for app in [watching(), watching_only(&twelve)] {
            let shown = inside(&app, &[], 120, 24);
            for address in &app.watched {
                assert!(shown.contains(&address.0.to_checksum(None)), "{shown}");
            }
            for absent in ["  ↑ ", "  ↓ "] {
                assert!(!shown.contains(absent), "{absent}\n{shown}");
            }
            assert!(shown.contains("↑↓ select · c copy · r recv"), "{shown}");
            assert!(shown.contains("l logs · ? help · q quit"), "{shown}");
        }
    }

    #[test]
    fn the_address_prompt_and_unlock_name_their_keys() {
        let mut app = App::new(Network::Sepolia, 11_155_111, REGISTRY, false);
        assert!(
            screen(&app, &[]).contains("Enter unlock · ctrl+u clear · Tab watch only · Esc quit"),
            "{}",
            screen(&app, &[])
        );
        app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        for c in "0x12".chars() {
            app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let shown = screen(&app, &[]);
        for expected in [
            "the address to watch",
            "address  0x12",
            "expected 0x followed by 40 hex digits",
            "Enter watch · ctrl+u clear · Esc back",
        ] {
            assert!(shown.contains(expected), "{expected}\n{shown}");
        }
    }

    /// Presses `code` the way the control loop does: storing where the scrollable overlays end
    /// first.
    fn press(app: &mut App, code: KeyCode) {
        app.set_detail_end(detail_end(app));
        app.set_help_end(help_end(app));
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn with_history(mut app: App) -> App {
        app.history = Some(HistoryCache::default());
        app
    }

    const COVERAGE: &str = "history since block 11,856,337 · gaps: none · no sends found";

    /// An entry of block `number` with `cells` in column order.
    fn entry(number: u64, cells: [&str; 7], warning: bool) -> activity::Entry {
        let [tx, block, age, from, to, amount, fee] = cells.map(str::to_owned);
        let is_tx = tx.starts_with("0x");
        activity::Entry {
            key: activity::EntryKey {
                number,
                at: At::Tx(0),
                nth: 0,
            },
            hash: is_tx.then(|| {
                alloy_primitives::TxHash::with_last_byte(u8::try_from(number % 256).unwrap())
            }),
            counterparty: (!warning && is_tx && to != "you")
                .then_some(address!("0xd72A04f52788544702EA111E54B4B226Fd328146")),
            cells: Cells {
                tx,
                block,
                age,
                from,
                to,
                amount,
                fee,
            },
            warning,
            detail: Vec::new(),
        }
    }

    /// Five entries, newest first, of the kinds a real account shows; the first has details.
    fn five_entries() -> Vec<activity::Entry> {
        let mut entries = vec![
            entry(
                5,
                [
                    "0x671e…4543",
                    "11,969,090",
                    "7m",
                    "you",
                    "0xd72A…8146",
                    "-1.00 USDC",
                    "<0.000001",
                ],
                false,
            ),
            entry(
                4,
                [
                    "0x9a3c…01fe",
                    "11,966,550",
                    "2h",
                    "you",
                    "you",
                    "0.000000001 ETH",
                    "0.000016",
                ],
                false,
            ),
            entry(
                3,
                [
                    "withdrawal",
                    "11,962,690",
                    "13h",
                    "validator 42",
                    "you",
                    "+0.50 ETH",
                    "",
                ],
                false,
            ),
            entry(
                2,
                [
                    "0x5b20…77aa",
                    "11,962,527",
                    "13h",
                    "you",
                    "⚠ hidden",
                    "⚠ 0.00 USDC",
                    "",
                ],
                true,
            ),
            entry(
                1,
                [
                    "0x0c4d…9e31",
                    "11,856,400",
                    "2d",
                    "you",
                    "0xAbFC…D06f",
                    "-0.000000000001669629 ETH",
                    "0.000512",
                ],
                false,
            ),
        ];
        let field = |label, value: &str| DetailLine::Field {
            label,
            value: value.to_owned(),
        };
        entries[0].detail = vec![
            field("transaction", HASH),
            field("block", "11,969,090 · 7 min ago"),
            field("status", "success"),
            field("from", "0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025 (you)"),
            field("to", "0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238"),
            field("nonce", "46"),
            field("fee", "0.000000000001669629 ETH"),
            DetailLine::Blank,
            DetailLine::Text("-1.00 USDC to 0xd72A04f52788544702EA111E54B4B226Fd328146".to_owned()),
            DetailLine::Blank,
            DetailLine::Text(format!("https://sepolia.etherscan.io/tx/{HASH}")),
        ];
        entries
    }

    const HASH: &str = "0x671eb606000de4305cab87a0f6b334fef8ac4be6e994536e05586d7752e24543";

    /// [`five_entries`] as a table in a body 112 columns wide, nothing selected.
    const AT_112: [&str; 6] = [
        "  Txn Hash          Block  Age  From          To                             Amount        Fee",
        "  0x671e…4543  11,969,090   7m  you           0xd72A…8146                -1.00 USDC  <0.000001",
        "  0x9a3c…01fe  11,966,550   2h  you           you                   0.000000001 ETH   0.000016",
        "  withdrawal   11,962,690  13h  validator 42  you                         +0.50 ETH",
        "  0x5b20…77aa  11,962,527  13h  you           ⚠ hidden                  ⚠ 0.00 USDC",
        "  0x0c4d…9e31  11,856,400   2d  you           0xAbFC…D06f  -0.000000000001669629 E…   0.000512",
    ];

    /// [`five_entries`] in a body 88 columns wide: Block dropped, Fee kept.
    const AT_88: [&str; 6] = [
        "  Txn Hash     Age  From          To                             Amount        Fee",
        "  0x671e…4543   7m  you           0xd72A…8146                -1.00 USDC  <0.000001",
        "  0x9a3c…01fe   2h  you           you                   0.000000001 ETH   0.000016",
        "  withdrawal   13h  validator 42  you                         +0.50 ETH",
        "  0x5b20…77aa  13h  you           ⚠ hidden                  ⚠ 0.00 USDC",
        "  0x0c4d…9e31   2d  you           0xAbFC…D06f  -0.000000000001669629 E…   0.000512",
    ];

    /// [`five_entries`] in a body 72 columns wide: Block and Fee dropped.
    const AT_72: [&str; 6] = [
        "  Txn Hash     Age  From          To                             Amount",
        "  0x671e…4543   7m  you           0xd72A…8146                -1.00 USDC",
        "  0x9a3c…01fe   2h  you           you                   0.000000001 ETH",
        "  withdrawal   13h  validator 42  you                         +0.50 ETH",
        "  0x5b20…77aa  13h  you           ⚠ hidden                  ⚠ 0.00 USDC",
        "  0x0c4d…9e31   2d  you           0xAbFC…D06f  -0.000000000001669629 E…",
    ];

    /// [`five_entries`] in a body 60 columns wide: From dropped too, Txn Hash kept.
    const AT_60: [&str; 6] = [
        "  Txn Hash     Age  To                             Amount",
        "  0x671e…4543   7m  0xd72A…8146                -1.00 USDC",
        "  0x9a3c…01fe   2h  you                   0.000000001 ETH",
        "  withdrawal   13h  you                         +0.50 ETH",
        "  0x5b20…77aa  13h  ⚠ hidden                  ⚠ 0.00 USDC",
        "  0x0c4d…9e31   2d  0xAbFC…D06f  -0.000000000001669629 E…",
    ];

    /// [`five_entries`] in a body 42 columns wide: From and Txn Hash dropped too, Amount cut.
    const AT_42: [&str; 6] = [
        "  Age  To                           Amount",
        "   7m  0xd72A…8146              -1.00 USDC",
        "   2h  you                 0.000000001 ETH",
        "  13h  you                       +0.50 ETH",
        "  13h  ⚠ hidden                ⚠ 0.00 USDC",
        "   2d  0xAbFC…D06f  -0.000000000001669629…",
    ];

    /// `table` with its header rule and row `at` (0 for the first under the rule) marked selected.
    fn marked(table: &[&str], at: usize) -> Vec<String> {
        let mut out = Vec::with_capacity(table.len() + 1);
        out.push(table[0].to_owned());
        out.push(format!(
            "  {}",
            "─".repeat(table[0].chars().count().saturating_sub(2))
        ));
        for (n, row) in table[1..].iter().enumerate() {
            if n == at {
                out.push(format!("▸ {}", &row[2..]));
            } else {
                out.push((*row).to_owned());
            }
        }
        out
    }

    /// `app` with history on and `entries` read for `account`.
    fn read(app: App, account: Address, entries: Vec<activity::Entry>) -> App {
        let mut app = with_history(app);
        assert_eq!(app.history_request(false), Some(account));
        app.history_read(
            account,
            Some(HistoryLines {
                coverage: COVERAGE.to_owned(),
                entries,
            }),
        );
        app
    }

    #[test]
    fn the_open_history_pane_shows_the_coverage_then_one_row_per_entry_with_one_selected() {
        let mut app = with_history(ready());
        press(&mut app, KeyCode::Char('h'));
        let account = "  0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025";
        let rows = inside_rows(&app, 120, 30);
        assert_eq!(rows[..3], ["", account, "  reading history..."]);

        assert_eq!(app.history_request(false), Some(SENDER));
        app.history_read(
            SENDER,
            Some(HistoryLines {
                coverage: COVERAGE.to_owned(),
                entries: five_entries(),
            }),
        );
        let rows = inside_rows(&app, 120, 30);
        assert_eq!(
            rows[..4],
            [
                "",
                &format!("{account}   1 / 5"),
                &format!("  {COVERAGE}"),
                ""
            ]
        );
        assert_eq!(rows[4..11], marked(&AT_112, 0), "{rows:#?}");
        assert_eq!(
            rows.last().unwrap(),
            "↑↓ choose · Enter detail · c hash · h/Esc close · l logs · q quit"
        );

        press(&mut app, KeyCode::Down);
        let rows = inside_rows(&app, 120, 30);
        assert_eq!(rows[1], format!("{account}   2 / 5"));
        assert_eq!(rows[4..11], marked(&AT_112, 1), "{rows:#?}");
        press(&mut app, KeyCode::Esc);
        assert!(inside(&app, &[], 120, 30).contains("▸ amount"));
    }

    #[test]
    fn narrow_bodies_drop_block_fee_from_then_txn_hash_and_cut_the_amount() {
        let mut app = read(ready(), SENDER, five_entries());
        press(&mut app, KeyCode::Char('h'));
        for (width, table) in [
            (120, AT_112),
            (96, AT_88),
            (80, AT_72),
            (68, AT_60),
            (50, AT_42),
        ] {
            let rows = inside_rows(&app, width, 24);
            let heading = rows
                .iter()
                .position(|row| row == table[0])
                .unwrap_or_else(|| panic!("{width}: {rows:#?}"));
            assert_eq!(
                rows[heading..heading + 7],
                marked(&table, 0),
                "{width}: {rows:#?}"
            );
        }
    }

    #[test]
    fn enter_shows_the_selected_entrys_details_in_full_and_esc_returns_to_the_same_row() {
        let mut app = read(ready(), SENDER, five_entries());
        press(&mut app, KeyCode::Char('h'));
        press(&mut app, KeyCode::Enter);
        let rows = inside_rows(&app, 120, 30);
        assert_eq!(
            rows[..12],
            [
                "",
                "  transaction  0x671eb606000de4305cab87a0f6b334fef8ac4be6e994536e05586d7752e24543",
                "  block        11,969,090 · 7 min ago",
                "  status       success",
                "  from         0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025 (you)",
                "  to           0x1c7D4B196Cb0C7B01d743Fbc6116a902379C7238",
                "  nonce        46",
                "  fee          0.000000000001669629 ETH",
                "",
                "  -1.00 USDC to 0xd72A04f52788544702EA111E54B4B226Fd328146",
                "",
                "  https://sepolia.etherscan.io/tx/0x671eb606000de4305cab87a0f6b334fef8ac4be6e994536e05586d7752e24543",
            ],
            "{rows:#?}"
        );
        assert_eq!(
            rows.last().unwrap(),
            "Esc back · c hash · e link · s send · h close · l logs · q quit"
        );

        press(&mut app, KeyCode::Down);
        assert_eq!(inside_rows(&app, 120, 30), rows);
        press(&mut app, KeyCode::Esc);
        assert_eq!(inside_rows(&app, 120, 30)[4..11], marked(&AT_112, 0));

        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(inside_rows(&app, 120, 30)[4..11], marked(&AT_112, 1));
    }

    #[test]
    fn details_read_for_another_account_are_never_drawn() {
        let mut app = read(watching(), WEIHAN, five_entries());
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('h'));
        app.overlay = Overlay::History(HistoryView::Detail { first: 0 });
        let rows = inside_rows(&app, 120, 30);
        assert_eq!(
            rows[..3],
            [
                "",
                "  0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025",
                "  reading history..."
            ],
            "{rows:#?}"
        );
    }

    #[test]
    fn details_taller_than_the_body_scroll_by_row_until_their_last_row_shows() {
        let mut app = read(ready(), SENDER, five_entries());
        (app.width, app.height) = (80, 16);
        press(&mut app, KeyCode::Char('h'));
        press(&mut app, KeyCode::Enter);
        let body = |app: &App| {
            let rows = inside_rows(app, 80, 16);
            rows[..rows.len() - 1].to_vec()
        };
        assert_eq!(
            body(&app)[..3],
            [
                "  lines 1–10/13",
                "  transaction",
                "    0x671eb606000de4305cab87a0f6b334fef8ac4be6e994536e05586d7752e24543"
            ]
        );
        press(&mut app, KeyCode::Down);
        assert_eq!(
            body(&app)[1],
            "    0x671eb606000de4305cab87a0f6b334fef8ac4be6e994536e05586d7752e24543"
        );
        press(&mut app, KeyCode::Down);
        assert_eq!(body(&app)[1], "  block        11,969,090 · 7 min ago");
        for _ in 0..10 {
            press(&mut app, KeyCode::Down);
        }
        let rows = body(&app);
        assert_eq!(
            rows.last().unwrap(),
            "    4be6e994536e05586d7752e24543",
            "{rows:#?}"
        );
        press(&mut app, KeyCode::Up);
        assert_eq!(body(&app)[2..], rows[1..rows.len() - 1]);
    }

    #[test]
    fn a_detail_row_wrapped_past_a_short_body_scrolls_to_its_end_and_straight_back() {
        let mut app = read(ready(), SENDER, five_entries());
        (app.width, app.height) = (20, 8);
        press(&mut app, KeyCode::Char('h'));
        press(&mut app, KeyCode::Enter);
        let body = |app: &App| {
            let buffer = drawn(app, &[], 20, 8);
            (1..8)
                .map(|y| row_from(&buffer, 0, y).trim_end().to_owned())
                .take_while(|row| !row.starts_with("Esc back"))
                .collect::<Vec<_>>()
        };
        let url = "  https://sepolia.etherscan.io/tx/0x671eb606000de4305cab87a0f6b334fef8ac4be6e994536e05586d7752e24543";
        let tail = hanging(url, 20).last().unwrap().to_string();
        assert!(
            body(&app).len() < hanging(url, 20).len(),
            "{:#?}",
            body(&app)
        );
        for _ in 0..100 {
            press(&mut app, KeyCode::Down);
        }
        let end = body(&app);
        assert_eq!(end.last(), Some(&tail), "{end:#?}");
        press(&mut app, KeyCode::Up);
        let up = body(&app);
        assert_eq!(up[2..], end[1..end.len() - 1], "{up:#?}");
    }

    #[test]
    fn up_and_down_scroll_the_details_by_a_row_between_their_first_and_last_start() {
        let mut app = read(watching(), WEIHAN, five_entries());
        (app.width, app.height) = (80, 8);
        press(&mut app, KeyCode::Char('h'));
        press(&mut app, KeyCode::Enter);
        let first = |app: &App| match app.history_view() {
            Some(HistoryView::Detail { first }) => Some(first),
            None | Some(HistoryView::List) => None,
        };
        press(&mut app, KeyCode::Up);
        assert_eq!(first(&app), Some(0));
        let end = detail_end(&app);
        assert!(end >= 2, "{end}");
        for _ in 0..end + 5 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(first(&app), Some(end));
        press(&mut app, KeyCode::Up);
        assert_eq!(first(&app), Some(end - 1));
        assert_eq!(app.history.as_ref().map(|pane| pane.selected), Some(0));
    }

    #[test]
    fn the_selected_row_stays_in_view_as_it_moves_down_a_long_history() {
        let entries = (0..40)
            .map(|n| {
                let tx = format!("tx {n}");
                let block = format!("11,900,{n:03}");
                entry(
                    100 - n,
                    [&tx, &block, "1m", "0x1111…2222", "you", "+0.001 ETH", ""],
                    false,
                )
            })
            .collect();
        let mut app = read(ready(), SENDER, entries);
        press(&mut app, KeyCode::Char('h'));
        let table = |app: &App| inside_rows(app, 120, 16)[6..11].to_vec();
        let rows = table(&app);
        assert!(rows[0].starts_with("▸ tx 0 ") && rows[4].starts_with("  tx 4 "));
        for _ in 0..10 {
            press(&mut app, KeyCode::Down);
        }
        let rows = table(&app);
        assert!(rows[0].starts_with("  tx 6 "), "{rows:#?}");
        assert!(rows[4].starts_with("▸ tx 10 "), "{rows:#?}");
    }

    #[test]
    fn below_the_mandatory_columns_width_each_table_row_takes_one_screen_row() {
        let rows_of = |app: &App, width: u16, height: u16| -> Vec<String> {
            sized(app, &[], width, height)
                .lines()
                .map(|row| row.trim_end().to_owned())
                .collect()
        };
        let entries = (0..40)
            .map(|n| {
                let tx = format!("tx {n}");
                let block = format!("11,900,{n:03}");
                entry(
                    100 - n,
                    [&tx, &block, "1m", "0x1111…2222", "you", "+0.001 ETH", ""],
                    false,
                )
            })
            .collect();
        let mut app = read(ready(), SENDER, entries);
        press(&mut app, KeyCode::Char('h'));
        for _ in 0..10 {
            press(&mut app, KeyCode::Down);
            let rows = rows_of(&app, 20, 16);
            assert!(rows.iter().any(|row| row.starts_with("▸ ")), "{rows:#?}");
        }

        let app = read(watching_only(&[WEIHAN]), WEIHAN, five_entries());
        let rows = rows_of(&app, 20, 60);
        let recent = recent_rows(&rows).expect("a section");
        assert_eq!(recent.len(), 7, "{rows:#?}");
        assert!(recent.iter().all(|row| row.chars().count() <= 20));
    }

    #[test]
    fn a_flagged_row_shows_its_amount_in_the_warning_colour() {
        let app = read(ready(), SENDER, five_entries());
        let buffer = drawn(&app, &[], 120, 40);
        let colour_of = |text: &str| {
            let (x, y) = (0..40)
                .flat_map(|y| (0..120).map(move |x| (x, y)))
                .find(|&(x, y)| row_from(&buffer, x, y).starts_with(text))
                .unwrap_or_else(|| panic!("{text}"));
            buffer[(x, y)].fg
        };
        assert_eq!(colour_of("⚠ 0.00 USDC"), Color::Red);
        assert_eq!(colour_of("⚠ hidden"), Color::Red);
        assert_eq!(colour_of("+0.50 ETH"), Color::Green);
        assert_eq!(colour_of("-1.00 USDC"), Color::Yellow);
        assert_eq!(colour_of("0.000000001 ETH"), Color::Reset);
    }

    #[test]
    fn a_wrapped_coverage_line_continues_four_spaces_in_without_splitting_a_dot() {
        let mut app = with_history(ready());
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.history_request(false), Some(SENDER));
        let coverage = "history since block 11,962,247 · gaps: 11,966,534-11,966,544, 11,966,588-11,966,605 · nonce 42 unexplained between blocks 11,962,690 and 11,966,550 · earlier sends may predate the history";
        app.history_read(
            SENDER,
            Some(HistoryLines {
                coverage: coverage.to_owned(),
                entries: Vec::new(),
            }),
        );
        let rows = inside_rows(&app, 80, 24);
        let start = rows
            .iter()
            .position(|row| row.starts_with("  history since"))
            .expect("coverage row");
        let end = start
            + rows[start..]
                .iter()
                .take_while(|row| !row.is_empty())
                .count();
        let wrapped = &rows[start..end];
        assert!(wrapped.len() > 1, "{rows:#?}");
        for row in &wrapped[1..] {
            assert!(
                row.starts_with("    ") && !row.starts_with("     "),
                "{rows:#?}"
            );
        }
        let joined: Vec<&str> = wrapped.iter().map(|row| row.trim()).collect();
        assert_eq!(joined.join(" "), coverage, "{rows:#?}");
    }

    #[test]
    fn the_history_pane_says_when_nothing_is_recorded_yet() {
        let mut app = with_history(watching());
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.history_request(false), Some(WEIHAN));
        app.history_read(
            WEIHAN,
            Some(HistoryLines {
                coverage: crate::activity::NO_HISTORY.to_owned(),
                entries: Vec::new(),
            }),
        );
        let rows = inside_rows(&app, 120, 30);
        assert_eq!(
            rows[..4],
            [
                "",
                "  0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7",
                "  no history yet",
                ""
            ]
        );
    }

    #[test]
    fn the_footer_names_the_history_key_only_with_history_on() {
        let twelve: Vec<Address> = (1..=12).map(Address::with_last_byte).collect();
        let cases = [
            (
                ready(),
                "r recv · l logs · ? help · q quit",
                "r recv · h history · l logs · ? help · q quit",
            ),
            (
                watching(),
                "↑↓ select · c copy · r recv · l logs · ? help · q quit",
                "↑↓ select · c copy · r recv · h history · l logs · ? help · q quit",
            ),
            (
                watching_only(&twelve),
                "↑↓ select · c copy · r recv · l logs · ? help · q quit",
                "↑↓ select · c copy · r recv · h history · l logs · ? help · q quit",
            ),
        ];
        for (app, off, on) in cases {
            let shown = inside(&app, &[], 120, 16);
            assert!(
                shown.contains(off) && !shown.contains("h history"),
                "{shown}"
            );
            let app = with_history(app);
            let shown = inside(&app, &[], 120, 16);
            assert!(shown.contains(on), "{shown}");
        }
        let mut app = with_history(ready());
        app.form.field = Field::To;
        assert!(!inside(&app, &[], 120, 30).contains("h history"));
    }

    /// The rows from the `recent activity` heading's blank row on, `None` without one.
    fn recent_rows(rows: &[String]) -> Option<Vec<String>> {
        let heading = rows
            .iter()
            .position(|row| row.starts_with("  recent activity"))?;
        assert_eq!(rows[heading - 1], "", "{rows:#?}");
        Some(
            rows[heading..]
                .iter()
                .take_while(|row| !row.is_empty())
                .cloned()
                .collect(),
        )
    }

    fn cat_cells(buffer: &Buffer) -> Vec<(u16, u16, Cell)> {
        let width = buffer.area().width;
        (0..buffer.area().height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .filter(|&at| half_block(buffer[at].symbol()))
            .map(|(x, y)| (x, y, buffer[(x, y)].clone()))
            .collect()
    }

    fn to_strings(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|&row| row.to_owned()).collect()
    }

    #[test]
    fn the_send_form_shows_the_newest_entries_as_a_table_under_it_with_the_cat_in_place() {
        let mut app = ready();
        app.color_profile = ColorProfile::TrueColor;
        app.width = 120;
        let alone = drawn(&app, &[], 120, 40);
        let app = read(app, SENDER, five_entries());
        let rows = inside_rows(&app, 120, 40);
        let mut expected = vec!["  recent activity"];
        expected.extend(AT_112);
        assert_eq!(recent_rows(&rows), Some(to_strings(&expected)), "{rows:#?}");
        let heading = rows.iter().position(|row| row == "  recent activity");
        let fee = rows.iter().position(|row| row.contains("  fee"));
        assert!(fee < heading, "{rows:#?}");
        let with = drawn(&app, &[], 120, 40);
        assert!(!cat_cells(&alone).is_empty());
        assert_eq!(cat_cells(&with), cat_cells(&alone));
        let cat_bottom = cat_cells(&with).iter().map(|&(_, y, _)| y).max().unwrap();
        let heading_y = (0..40)
            .find(|&y| row_from(&with, 0, y).contains("recent activity"))
            .unwrap();
        assert!(heading_y > cat_bottom + 1, "{heading_y} {cat_bottom}");
    }

    #[test]
    fn a_short_send_form_shows_only_the_rows_that_fit_under_the_table_heading() {
        let app = read(ready(), SENDER, five_entries());
        let expected = |shown: usize| {
            let mut rows = vec!["  recent activity"];
            rows.extend(&AT_72[..=shown]);
            rows.push("↑↓ field · Enter review · r recv · h history · l logs · ? help · q quit");
            Some(to_strings(&rows))
        };
        let rows = inside_rows(&app, 80, 20);
        assert_eq!(recent_rows(&rows), expected(5), "{rows:#?}");
        let rows = inside_rows(&app, 80, 19);
        assert_eq!(recent_rows(&rows), expected(4), "{rows:#?}");
        let rows = inside_rows(&app, 80, 16);
        assert_eq!(recent_rows(&rows), expected(1), "{rows:#?}");

        let rows = inside_rows(&app, 80, 15);
        assert_eq!(recent_rows(&rows), None, "{rows:#?}");
        assert!(rows.iter().any(|row| row.contains("  fee")), "{rows:#?}");
    }

    #[test]
    fn a_word_wider_than_a_continuation_row_is_split_at_the_width() {
        let lines = hanging("  1  to 0xAbFC25F2A93829e9A500A5641222F1f2530BD06f", 20);
        let rows: Vec<String> = lines.iter().map(ToString::to_string).collect();
        assert_eq!(
            rows,
            [
                "  1  to",
                "    0xAbFC25F2A93829",
                "    e9A500A5641222F1",
                "    f2530BD06f",
            ]
        );
    }

    #[test]
    fn the_watch_screen_names_the_account_of_its_entries_only_when_watching_several() {
        let one = read(watching_only(&[WEIHAN]), WEIHAN, five_entries());
        let rows = inside_rows(&one, 120, 30);
        let recent = recent_rows(&rows).expect("a section");
        assert_eq!(recent[..3], ["  recent activity", AT_112[0], AT_112[1]]);

        let several = read(watching(), WEIHAN, five_entries());
        let rows = inside_rows(&several, 120, 30);
        let recent = recent_rows(&rows).expect("a section");
        assert_eq!(
            recent[..2],
            [
                "  recent activity of 0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7",
                AT_112[0]
            ]
        );
        let list = rows
            .iter()
            .position(|row| row.contains("0x17c5185167401eD00cF5F5b2fc97D9BBfDb7D025"));
        let heading = rows
            .iter()
            .position(|row| row.starts_with("  recent activity"));
        assert!(list < heading, "{rows:#?}");

        let twelve: Vec<Address> = (1..=12).map(Address::with_last_byte).collect();
        let off = inside_rows(&watching_only(&twelve), 120, 16);
        let on = read(watching_only(&twelve), twelve[0], five_entries());
        let rows = inside_rows(&on, 120, 16);
        assert_eq!(recent_rows(&rows), None, "{rows:#?}");
        assert_eq!(rows[..rows.len() - 1], off[..off.len() - 1]);
    }

    #[test]
    fn the_section_says_when_no_activity_is_recorded_and_is_absent_before_the_first_read() {
        let mut app = with_history(watching_only(&[WEIHAN]));
        assert_eq!(recent_rows(&inside_rows(&app, 120, 30)), None);
        assert_eq!(app.history_request(false), Some(WEIHAN));
        assert_eq!(recent_rows(&inside_rows(&app, 120, 30)), None);
        app.history_read(
            WEIHAN,
            Some(HistoryLines {
                coverage: crate::activity::NO_HISTORY.to_owned(),
                entries: Vec::new(),
            }),
        );
        assert_eq!(
            recent_rows(&inside_rows(&app, 120, 30)),
            Some(vec![
                "  recent activity".to_owned(),
                "  no activity recorded yet".to_owned()
            ])
        );
    }

    #[test]
    fn with_history_off_the_form_and_watch_screen_draw_as_before() {
        for mut app in [ready(), watching()] {
            let before = drawn(&app, &[], 120, 40);
            let account = app.history_account().unwrap();
            assert_eq!(app.history_request(true), None);
            app.history_read(
                account,
                Some(HistoryLines {
                    coverage: String::new(),
                    entries: five_entries(),
                }),
            );
            assert_eq!(drawn(&app, &[], 120, 40), before);
        }
    }

    #[test]
    fn no_color_emits_zero_ansi_colors_across_every_screen() {
        let assert_zero_color = |name: &str, app: &App, logs: &[String]| {
            let buffer = drawn(app, logs, 120, 40);
            for y in 0..40 {
                for x in 0..120 {
                    let cell = &buffer[(x, y)];
                    assert_eq!(
                        (cell.fg, cell.bg),
                        (Color::Reset, Color::Reset),
                        "{name} ({x}, {y}) symbol={:?}",
                        cell.symbol()
                    );
                }
            }
        };
        let logs = vec![
            "2026-10-21T12:00:00Z ERROR chibi: boom".to_owned(),
            "2026-10-21T12:00:01Z  WARN chibi: caution".to_owned(),
            "2026-10-21T12:00:02Z  INFO chibi: starting".to_owned(),
            "2026-10-21T12:00:03Z DEBUG chibi: detail".to_owned(),
        ];

        let mut unlock = App::new(Network::Sepolia, 11_155_111, REGISTRY, true);
        unlock.color_profile = ColorProfile::Plain;
        unlock.unlock_error = Some("wrong password, try again".to_owned());
        unlock.notice = Some(Notice::persistent(NoticeKind::Warn, "a notice"));
        assert_zero_color("unlock", &unlock, &logs);

        for screen in [
            Screen::Menu,
            Screen::Backup,
            Screen::Confirm,
            Screen::Import,
            Screen::Existing,
            Screen::Password,
            Screen::WatchAddress,
        ] {
            let mut app = setting_up();
            app.color_profile = ColorProfile::Plain;
            app.screen = screen;
            app.setup.phrase = Some(zeroize::Zeroizing::new(ANVIL_PHRASE.to_owned()));
            app.setup.error = Some("an error".to_owned());
            app.notice = Some(Notice::persistent(NoticeKind::Info, "a notice"));
            assert_zero_color(&format!("{screen:?}"), &app, &logs);
        }

        let mut wait = waiting();
        wait.color_profile = ColorProfile::Plain;
        wait.width = 120;
        assert_zero_color("waiting", &wait, &logs);

        let mut excited = waiting();
        excited.color_profile = ColorProfile::Plain;
        excited.width = 120;
        excited.startup(Startup::FoundStatePeer, Instant::now());
        assert_zero_color("excited", &excited, &logs);

        let mut form = read(ready(), SENDER, five_entries());
        form.color_profile = ColorProfile::Plain;
        form.width = 120;
        form.log_drawer = LogDrawer::Open {
            offset_from_bottom: 0,
            focused: false,
        };
        form.telemetry.rpc_url = Some("http://127.0.0.1:8545".to_owned());
        form.pinned(8, 14, false);
        form.sending = Some(Sending {
            draft: Draft {
                asset: Asset::Eth,
                to: SENDER,
                amount: U256::from(1_000_000_000u64),
            },
            hash: Some(alloy_primitives::TxHash::ZERO),
            state: SendState::Pending,
            pending_heads: 0,
        });
        form.notice = Some(Notice::persistent(NoticeKind::Success, "a notice"));
        form.form.amount_error = Some("bad amount".to_owned());
        form.form.to_error = Some("bad to".to_owned());
        form.form.fee_error = Some("bad fee".to_owned());
        assert_zero_color("ready-proving-pending", &form, &logs);
        form.pinned(14, 14, true);
        form.notice = Some(Notice::toast(
            NoticeKind::Error,
            "transfer reverted",
            Instant::now(),
        ));
        assert_zero_color("ready-synced-toast", &form, &logs);

        form.form.to_error = None;
        form.form.asset = Asset::Token(TKN);
        form.form.to.set(TKN.address.to_checksum(None));
        assert_zero_color("ready-warning", &form, &logs);

        form.overlay = Overlay::TokenPicker(Picker {
            filter: TextInput::new(),
            highlighted: Asset::Eth,
        });
        assert_zero_color("picker", &form, &logs);
        form.overlay = Overlay::None;

        form.overlay = Overlay::Receive(ReceiveModal {
            account: SENDER,
            ens_name: Some("weihan.eth".to_owned()),
            selected: 0,
        });
        assert_zero_color("receive", &form, &logs);

        form.overlay = Overlay::Help { scroll: 0 };
        assert_zero_color("help", &form, &logs);
        form.overlay = Overlay::None;

        form.log_drawer = LogDrawer::Open {
            offset_from_bottom: 1,
            focused: true,
        };
        assert_zero_color("focused-logs", &form, &logs);
        form.log_drawer.unfocus();

        press(&mut form, KeyCode::Char('h'));
        assert_zero_color("history-list", &form, &logs);
        press(&mut form, KeyCode::Enter);
        assert_zero_color("history-detail", &form, &logs);

        let mut watch = read(watching(), WEIHAN, five_entries());
        watch.color_profile = ColorProfile::Plain;
        watch.width = 120;
        watch.telemetry.rpc_url = Some("http://127.0.0.1:8545".to_owned());
        watch.notice = Some(Notice::persistent(NoticeKind::Warn, "watch notice"));
        assert_zero_color("watching", &watch, &logs);

        let mut paused = ready();
        paused.color_profile = ColorProfile::Plain;
        paused.width = 120;
        paused.health(101, 0);
        assert_zero_color("paused", &paused, &logs);

        for refused in [None, Some(crate::tui::app::MAINNET_REFUSED)] {
            let mut rev = ready();
            rev.color_profile = ColorProfile::Plain;
            rev.screen = Screen::Review;
            rev.review = Some(Review {
                draft: Draft {
                    asset: Asset::Eth,
                    to: WEIHAN,
                    amount: U256::from(1_000_000_000_000_000u64),
                },
                name: Some(EnsName::parse("weihan.eth").unwrap()),
                fee: Fee {
                    gas_limit: 21_000,
                    max_fee_per_gas: 2_750_000_000,
                    max_priority_fee_per_gas: 1_000_000_000,
                },
                refused,
            });
            assert_zero_color("review", &rev, &logs);
        }

        for state in [
            SendState::Signing,
            SendState::Pending,
            SendState::Included,
            SendState::Succeeded,
            SendState::Failed,
            SendState::Rejected("nonce too low".to_owned()),
            SendState::Dropped,
        ] {
            let mut app = ready();
            app.color_profile = ColorProfile::Plain;
            app.width = 120;
            app.screen = Screen::Sending;
            app.sending = Some(Sending {
                draft: Draft {
                    asset: Asset::Eth,
                    to: SENDER,
                    amount: U256::from(1_000_000_000u64),
                },
                hash: Some(alloy_primitives::b256!(
                    "0xb7f9b94255de07145c869c658b4a1b7f6fcfe3e155c56b031e7a2254c5f286e5"
                )),
                state,
                pending_heads: 12,
            });
            assert_zero_color("sending", &app, &logs);
        }
    }

    #[test]
    fn the_side_cat_stays_anchored_to_the_right_edge_while_typing() {
        let mut app = ready();
        app.color_profile = ColorProfile::TrueColor;
        app.width = 120;
        app.pinned(6, 6, true);
        let before = drawn(&app, &[], 120, 40);
        let cat_before = cat_cells(&before);
        assert!(!cat_before.is_empty());
        let right_edge = cat_before.iter().map(|&(x, _, _)| x).max().unwrap();
        let body = inner(Rect::new(0, 0, 120, 40), 0);
        assert_eq!(right_edge, body.right() - 1);

        app.form.field = Field::To;
        app.form
            .to
            .set("a-very-long-subname.of-an-ethereum-name.example.eth.test.domain");
        let after = drawn(&app, &[], 120, 40);
        assert_eq!(cat_cells(&after), cat_before);
    }

    #[test]
    fn the_token_picker_uses_a_rounded_border_and_selected_row_style() {
        let mut app = on_the_token_row();
        app.color_profile = ColorProfile::TrueColor;
        app.overlay = Overlay::TokenPicker(Picker {
            filter: TextInput::new(),
            highlighted: app.assets()[2],
        });
        let buffer = drawn(&app, &[], 120, 40);
        assert_eq!(buffer[(6, 6)].symbol(), "╭");
        assert_eq!(buffer[(6, 6)].fg, theme::BRAND_ORANGE);
        let shown = sized(&app, &[], 120, 40);
        assert!(shown.contains("╭choose a token"), "{shown}");
        assert!(shown.contains("│▸ WETH"), "{shown}");
        let weth_y = (0..40)
            .find(|&y| row_from(&buffer, 0, y).contains("▸ WETH"))
            .unwrap();
        let marker_x = (0..120)
            .find(|&x| buffer[(x, weth_y)].symbol() == "▸")
            .unwrap();
        assert_eq!(buffer[(marker_x, weth_y)].fg, theme::CAT_CREAM);
        assert_eq!(buffer[(marker_x, weth_y)].bg, theme::CAT_OUTLINE);
    }

    #[test]
    fn review_renders_inside_a_rounded_frame_with_max_total_and_mainnet_refusal() {
        let fee = Fee {
            gas_limit: 21_000,
            max_fee_per_gas: 2_750_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
        };
        let mut app = ready();
        app.color_profile = ColorProfile::TrueColor;
        app.screen = Screen::Review;
        app.review = Some(Review {
            draft: Draft {
                asset: Asset::Eth,
                to: WEIHAN,
                amount: U256::from(1_000_000_000_000_000u64),
            },
            name: Some(EnsName::parse("weihan.eth").unwrap()),
            fee,
            refused: None,
        });
        let buffer = drawn(&app, &[], 120, 40);
        let text = inside(&app, &[], 120, 40);
        assert!(text.contains("╭"), "{text}");
        assert!(text.contains("╯"), "{text}");
        assert!(text.contains("max total"), "{text}");
        assert!(text.contains("0.00105775 ETH"), "{text}");
        let top_corner = (4..116)
            .flat_map(|x| (3..37).map(move |y| (x, y)))
            .find(|&at| buffer[at].symbol() == "╭")
            .expect("inner review frame");
        assert_eq!(buffer[top_corner].fg, theme::BRAND_ORANGE);

        app.review = Some(Review {
            draft: Draft {
                asset: Asset::Token(TKN),
                to: WEIHAN,
                amount: U256::from(1_500_000),
            },
            name: None,
            fee,
            refused: Some(crate::tui::app::MAINNET_REFUSED),
        });
        let buffer = drawn(&app, &[], 120, 40);
        let text = inside(&app, &[], 120, 40);
        assert!(text.contains("1.50 TKN + up to 0.00005775 ETH"), "{text}");
        let refused_pos = (0..40)
            .flat_map(|y| (0..120).map(move |x| (x, y)))
            .find(|&(x, y)| row_from(&buffer, x, y).starts_with(crate::tui::app::MAINNET_REFUSED))
            .expect("mainnet refusal");
        assert_eq!(buffer[refused_pos].fg, theme::CORAL_ERR);
    }

    #[test]
    fn detail_styles_fields_status_bait_and_explorer_links_structurally() {
        let mut entries = five_entries();
        entries[0].detail.insert(
            7,
            DetailLine::Text(
                "-0.00 USDC to 0x1111111111111111111111111111111111111111 (zero transfer you did not send; do not copy this address)".to_owned(),
            ),
        );
        let mut app = read(ready(), SENDER, entries);
        app.color_profile = ColorProfile::TrueColor;
        press(&mut app, KeyCode::Char('h'));
        press(&mut app, KeyCode::Enter);
        let buffer = drawn(&app, &[], 120, 40);
        let cell_of = |text: &str| {
            let (x, y) = (0..40)
                .flat_map(|y| (0..120).map(move |x| (x, y)))
                .find(|&(x, y)| row_from(&buffer, x, y).starts_with(text))
                .unwrap_or_else(|| panic!("missing {text}"));
            buffer[(x, y)].clone()
        };
        assert!(cell_of("status").modifier.contains(Modifier::DIM));
        assert_eq!(cell_of("success").fg, theme::SAGE_OK);
        assert_eq!(cell_of("-0.00 USDC to 0x1111").fg, theme::CORAL_ERR);
        assert_eq!(
            cell_of("https://sepolia.etherscan.io/tx/").fg,
            theme::PERIWINKLE
        );
    }

    #[test]
    fn history_table_right_aligns_numbers_draws_a_header_rule_and_tints_flows_and_bait() {
        let mut app = read(ready(), SENDER, five_entries());
        app.color_profile = ColorProfile::TrueColor;
        press(&mut app, KeyCode::Char('h'));
        let buffer = drawn(&app, &[], 120, 40);
        let rows = inside_rows(&app, 120, 40);
        assert!(rows.iter().any(|row| row.contains("────")), "{rows:#?}");
        let cell_of = |text: &str| {
            let (x, y) = (0..40)
                .flat_map(|y| (0..120).map(move |x| (x, y)))
                .find(|&(x, y)| row_from(&buffer, x, y).starts_with(text))
                .unwrap_or_else(|| panic!("missing {text}"));
            buffer[(x, y)].clone()
        };
        assert_eq!(cell_of("+0.50 ETH").fg, theme::SAGE_OK);
        assert_eq!(cell_of("-1.00 USDC").fg, theme::AMBER_OUT);
        assert_eq!(cell_of("⚠ 0.00 USDC").fg, theme::CORAL_ERR);
        assert_eq!(cell_of("⚠ hidden").fg, theme::CORAL_ERR);
        let marker = cell_of("▸ ");
        assert_eq!(marker.fg, theme::CAT_CREAM);
        assert_eq!(marker.bg, theme::CAT_OUTLINE);
        let end_col = |row: &str, needle: &str| {
            let start = row.find(needle).unwrap();
            row[..start].chars().count() + needle.chars().count()
        };
        let header = rows.iter().find(|r| r.contains("Txn Hash")).unwrap();
        let row0 = rows.iter().find(|r| r.contains("0x671e…4543")).unwrap();
        assert_eq!(
            end_col(header, "Age"),
            end_col(row0, "7m"),
            "{header}\n{row0}"
        );
        assert_eq!(
            end_col(header, "Amount"),
            end_col(row0, "-1.00 USDC"),
            "{header}\n{row0}"
        );
        assert_eq!(
            end_col(header, "Fee"),
            end_col(row0, "<0.000001"),
            "{header}\n{row0}"
        );
    }

    #[test]
    fn empty_form_fields_show_dim_placeholders_and_focused_caret() {
        let mut app = ready();
        app.color_profile = ColorProfile::TrueColor;
        let buffer = drawn(&app, &[], 120, 40);
        let shown = inside(&app, &[], 120, 40);
        assert!(shown.contains("▸ amount  0.00 or max"), "{shown}");
        assert!(shown.contains("  to      0x… or name.eth"), "{shown}");

        let amount_y = (0..40)
            .find(|&y| row_from(&buffer, 0, y).contains("▸ amount"))
            .unwrap();
        let caret_x = (0..120)
            .find(|&x| row_from(&buffer, x, amount_y).starts_with("0.00 or max"))
            .unwrap();
        assert!(
            buffer[(caret_x, amount_y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(buffer[(caret_x, amount_y)].modifier.contains(Modifier::DIM));
        assert!(
            buffer[(caret_x + 1, amount_y)]
                .modifier
                .contains(Modifier::DIM)
        );
        assert!(
            !buffer[(caret_x + 1, amount_y)]
                .modifier
                .contains(Modifier::REVERSED)
        );

        let mut hoodi = App::new(Network::Hoodi, 560_048, &[], false);
        hoodi.unlocked(Ok(SENDER));
        let now = Instant::now();
        hoodi.startup(Startup::Serving, now);
        hoodi.tick(now + EXCITED_FOR);
        hoodi.health(100, 1);
        let shown = inside(&hoodi, &[], 120, 40);
        assert!(shown.contains("  to      0x…"), "{shown}");
        assert!(!shown.contains("name.eth"), "{shown}");
    }

    #[test]
    fn caret_highlights_the_character_under_cursor_in_text_and_masked_secret_inputs() {
        let mut app = ready();
        app.color_profile = ColorProfile::TrueColor;
        app.form.field = Field::To;
        app.form.to.set("weihan.eth");
        app.form.to.move_home();
        app.form.to.move_right();
        app.form.to.move_right();
        app.form.to.move_right();
        let buffer = drawn(&app, &[], 120, 40);
        let to_y = (0..40)
            .find(|&y| row_from(&buffer, 0, y).contains("▸ to"))
            .unwrap();
        let start_x = (0..120)
            .find(|&x| row_from(&buffer, x, to_y).starts_with("weihan.eth"))
            .unwrap();
        assert!(
            !buffer[(start_x + 2, to_y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert_eq!(buffer[(start_x + 3, to_y)].symbol(), "h");
        assert!(
            buffer[(start_x + 3, to_y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            !buffer[(start_x + 4, to_y)]
                .modifier
                .contains(Modifier::REVERSED)
        );

        let mut unlock = App::new(Network::Sepolia, 11_155_111, REGISTRY, false);
        unlock.color_profile = ColorProfile::TrueColor;
        unlock.password.paste("s3cr3t!", false);
        unlock.password.move_left();
        unlock.password.move_left();
        let view = View::new(&unlock, LogSnapshot::default(), Instant::now());
        let debug = format!("{view:?}");
        assert!(!debug.contains("s3cr3t!"), "{debug}");
        let buffer = drawn(&unlock, &[], 120, 40);
        let pw_y = (0..40)
            .find(|&y| row_from(&buffer, 0, y).contains("password"))
            .unwrap();
        let stars_x = (0..120)
            .find(|&x| row_from(&buffer, x, pw_y).starts_with("*******"))
            .unwrap();
        assert!(
            !buffer[(stars_x + 4, pw_y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert_eq!(buffer[(stars_x + 5, pw_y)].symbol(), "*");
        assert!(
            buffer[(stars_x + 5, pw_y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            !buffer[(stars_x + 6, pw_y)]
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn invalid_to_or_hoodi_ens_never_shows_estimating_on_the_fee_row() {
        let mut app = ready();
        app.form.amount.set("1");
        app.form.to.set("0x123");
        let rows = inside_rows(&app, 120, 40);
        let fee = rows.iter().find(|row| row.contains("fee")).unwrap();
        assert!(!fee.contains("estimating..."), "{fee}");

        let mut hoodi = App::new(Network::Hoodi, 560_048, REGISTRY, false);
        hoodi.unlocked(Ok(SENDER));
        let now = Instant::now();
        hoodi.startup(Startup::Serving, now);
        hoodi.tick(now + super::super::app::EXCITED_FOR);
        hoodi.health(100, 1);
        hoodi.balances(Balances {
            eth: Some(U256::from(3_000_000_000_000_000_000u64)),
            tokens: Vec::new(),
            name: None,
        });
        hoodi.form.amount.set("1");
        hoodi.form.to.set("alice.eth");
        let rows = inside_rows(&hoodi, 120, 40);
        let fee = rows.iter().find(|row| row.contains("fee")).unwrap();
        assert!(!fee.contains("estimating..."), "{fee}");
    }

    #[test]
    fn unlock_shows_shortened_keystore_path_dimly_and_animates_braille_spinner() {
        let mut app = App::new(Network::Sepolia, 11_155_111, REGISTRY, false);
        app.setup.home = Some(std::path::PathBuf::from("/home/alice"));
        app.keystore = Some(std::path::PathBuf::from(
            "/home/alice/.config/chibi/keystores/0x1234.json",
        ));
        app.unlocking = true;
        let rows = inside_rows(&app, 120, 40);
        assert!(
            rows.iter()
                .any(|row| row.contains("~/.config/chibi/keystores/0x1234.json")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("⠋ unlocking...")),
            "{rows:#?}"
        );
        app.tick_frame();
        let next = inside_rows(&app, 120, 40);
        assert!(
            next.iter().any(|row| row.contains("⠙ unlocking...")),
            "{next:#?}"
        );
    }

    #[test]
    fn card_header_budgets_width_at_80x24_and_shows_grouped_head_peers_and_proving() {
        let mut app = ready();
        app.color_profile = ColorProfile::TrueColor;
        app.balances(Balances {
            name: Some("weihan.eth".to_owned()),
            ..app.balances.clone()
        });
        let now = Instant::now();
        app.health_at(11_941_326, 12, 2, now);
        app.pinned(14, 14, true);

        let buffer = drawn(&app, &[], 80, 24);
        let top = row_from(&buffer, 2, 1);
        let card_top: String = top.chars().take(76).collect();
        assert!(card_top.starts_with('╭'), "{card_top}");
        assert!(card_top.ends_with('╮'), "{card_top}");
        assert!(card_top.contains("chibi · sepolia"), "{card_top}");
        assert!(card_top.contains("● #11,941,326 · 2/12 snap"), "{card_top}");
        assert!(card_top.contains("──"), "{card_top}");

        app.pinned(8, 14, false);
        let buffer = drawn(&app, &[], 80, 24);
        let card_top: String = row_from(&buffer, 2, 1).chars().take(76).collect();
        assert!(
            card_top.contains("◐ #11,941,326 · proving 8/14"),
            "{card_top}"
        );
        let dot_x = (2..78)
            .find(|&x| buffer[(x, 1)].symbol() == "◐")
            .expect("proving dot");
        assert_eq!(buffer[(dot_x, 1)].fg, theme::GOLD_WARN);

        app.health_at(11_941_326, 12, 0, now);
        let buffer = drawn(&app, &[], 80, 24);
        let card_top: String = row_from(&buffer, 2, 1).chars().take(76).collect();
        assert!(card_top.contains("○ paused · 0/12 snap"), "{card_top}");
    }

    #[test]
    fn card_bottom_border_shows_rpc_url_and_pending_tx_pill_without_stealing_body_rows() {
        let mut app = ready();
        app.color_profile = ColorProfile::TrueColor;
        let baseline_rows = inside_rows(&app, 80, 24).len();
        app.telemetry.rpc_url = Some("http://127.0.0.1:8545".to_owned());
        app.sending = Some(Sending {
            draft: Draft {
                asset: Asset::Eth,
                to: SENDER,
                amount: U256::from(1_000_000_000u64),
            },
            hash: Some(alloy_primitives::TxHash::ZERO),
            state: SendState::Pending,
            pending_heads: 0,
        });

        let buffer = drawn(&app, &[], 80, 24);
        let bottom: String = row_from(&buffer, 2, 22).chars().take(76).collect();
        assert!(bottom.starts_with('╰'), "{bottom}");
        assert!(bottom.ends_with('╯'), "{bottom}");
        assert!(bottom.contains("rpc http://127.0.0.1:8545"), "{bottom}");
        assert!(bottom.contains("◌ tx pending · t view"), "{bottom}");
        assert_eq!(inside_rows(&app, 80, 24).len(), baseline_rows);

        app.screen = Screen::Sending;
        let buffer = drawn(&app, &[], 80, 24);
        let bottom: String = row_from(&buffer, 2, 22).chars().take(76).collect();
        assert!(bottom.contains("rpc http://127.0.0.1:8545"), "{bottom}");
        assert!(!bottom.contains("tx pending"), "{bottom}");
    }

    #[test]
    fn ready_footer_fits_on_one_row_at_80x24_and_120x40_across_all_fields() {
        for history_on in [false, true] {
            for field in [Field::Token, Field::Amount, Field::To] {
                let mut app = ready();
                if history_on {
                    app.history = Some(HistoryCache::default());
                }
                app.form.field = field;
                for (width, height) in [(80, 24), (120, 40)] {
                    let rows = inside_rows(&app, width, height);
                    let len = rows.len();
                    assert!(
                        rows[len - 2].is_empty(),
                        "footer wrapped onto 2 rows at {width}x{height} field={field:?} history={history_on}:\n{rows:#?}"
                    );
                    assert!(
                        !rows[len - 1].is_empty(),
                        "missing footer at {width}x{height}"
                    );
                }
            }
        }
    }

    #[test]
    fn sending_renders_four_step_lifecycle_stepper_across_states_and_keeps_explorer_url_unsplit() {
        let states = [
            (
                SendState::Signing,
                "● Sign ── ○ Broadcast ── ○ Included ── ○ Verified",
            ),
            (
                SendState::Pending,
                "✓ Sign ── ● Broadcast ── ○ Included ── ○ Verified",
            ),
            (
                SendState::Included,
                "✓ Sign ── ✓ Broadcast ── ● Included ── ○ Verified",
            ),
            (
                SendState::Succeeded,
                "✓ Sign ── ✓ Broadcast ── ✓ Included ── ✓ Verified",
            ),
            (
                SendState::Failed,
                "✓ Sign ── ✓ Broadcast ── ✓ Included ── ✕ Reverted",
            ),
            (
                SendState::Dropped,
                "✓ Sign ── ✓ Broadcast ── ✕ Dropped ── ○ Verified",
            ),
        ];
        for (state, expected) in states {
            let is_verified = matches!(state, SendState::Succeeded | SendState::Failed);
            let shown = sent(state);
            assert!(
                shown.lines().any(|row| row.contains(expected)),
                "missing stepper {expected}\n{shown}"
            );
            if is_verified {
                assert!(
                    shown.lines().any(|row| row.contains(EXPLORER_TX)),
                    "explorer URL split or missing\n{shown}"
                );
            }
        }
    }

    #[test]
    fn persistent_notice_shows_dim_esc_dismiss_hint_when_space_fits() {
        let mut app = ready();
        app.color_profile = ColorProfile::TrueColor;
        app.notice = Some(crate::tui::app::Notice::persistent(
            crate::tui::app::NoticeKind::Warn,
            "config is read-only",
        ));
        let buffer = drawn(&app, &[], 80, 24);
        let rows = inside_rows(&app, 80, 24);
        assert!(
            rows.iter()
                .any(|row| row.contains("config is read-only · Esc dismiss")),
            "{rows:#?}"
        );
        let y = (0..24)
            .find(|&y| row_from(&buffer, 0, y).contains("· Esc dismiss"))
            .unwrap();
        let x = (0..80)
            .find(|&x| row_from(&buffer, x, y).starts_with("· Esc dismiss"))
            .unwrap();
        assert!(buffer[(x, y)].modifier.contains(Modifier::DIM));

        app.notice = Some(crate::tui::app::Notice::toast(
            crate::tui::app::NoticeKind::Success,
            "transfer confirmed",
            Instant::now(),
        ));
        let rows = inside_rows(&app, 80, 24);
        assert!(
            rows.iter().any(|row| row.contains("transfer confirmed")),
            "{rows:#?}"
        );
        assert!(
            !rows.iter().any(|row| row.contains("Esc dismiss")),
            "{rows:#?}"
        );
    }

    #[test]
    fn receive_modal_renders_grouped_checksum_network_rpc_and_ens_in_rounded_frame() {
        let mut app = ready();
        app.color_profile = ColorProfile::TrueColor;
        app.telemetry.rpc_url = Some("http://127.0.0.1:8545".to_owned());
        app.balances(Balances {
            name: Some("weihan.eth".to_owned()),
            ..app.balances.clone()
        });
        app.overlay = Overlay::Receive(ReceiveModal {
            account: WEIHAN,
            ens_name: Some("weihan.eth".to_owned()),
            selected: 0,
        });
        let buffer = drawn(&app, &[], 80, 24);
        let text = inside(&app, &[], 80, 24);
        assert!(text.contains("receive"), "{text}");
        assert!(text.contains("sepolia (chain id 11155111)"), "{text}");
        assert!(
            text.contains("▸ [1] address  0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7"),
            "{text}"
        );
        assert!(
            text.contains("0x3499 ddf9 E66b 53Ca 4845 54d5 309B f325 21AA E5a7"),
            "{text}"
        );
        assert!(
            text.contains("[2] rpc      http://127.0.0.1:8545"),
            "{text}"
        );
        assert!(text.contains("[3] ens      weihan.eth"), "{text}");
        let group_y = (0..24)
            .find(|&y| row_from(&buffer, 0, y).contains("0x3499 ddf9"))
            .unwrap();
        let group_x = (0..80)
            .find(|&x| row_from(&buffer, x, group_y).starts_with("0x3499 ddf9"))
            .unwrap();
        assert!(buffer[(group_x, group_y)].modifier.contains(Modifier::DIM));
        let corner = (4..76)
            .flat_map(|x| (2..22).map(move |y| (x, y)))
            .find(|&at| buffer[at].symbol() == "╭")
            .expect("receive modal border");
        assert_eq!(buffer[corner].fg, theme::BRAND_ORANGE);
    }

    #[test]
    fn help_modal_renders_shortcuts_telemetry_and_scrolls_matching_help_end() {
        let mut app = ready();
        app.color_profile = ColorProfile::TrueColor;
        (app.width, app.height) = (80, 20);
        app.telemetry.rpc_url = Some("http://127.0.0.1:8545".to_owned());
        app.health_at(11_941_326, 12, 2, Instant::now());
        press(&mut app, KeyCode::Char('?'));

        let end = help_end(&app);
        assert!(end > 0, "help should scroll at 80x20: {end}");
        let top = inside(&app, &[], 80, 20);
        assert!(top.contains("help"), "{top}");
        assert!(top.contains("Navigation"), "{top}");
        assert!(top.contains("lines 1–"), "{top}");

        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.overlay, Overlay::Help { scroll: end });
        let bottom = inside(&app, &[], 80, 20);
        assert!(bottom.contains("#11,941,326"), "{bottom}");
        assert!(bottom.contains("2/12 snap"), "{bottom}");
        assert!(bottom.contains("http://127.0.0.1:8545"), "{bottom}");
    }

    #[test]
    fn log_drawer_renders_level_tints_focus_border_and_scrolled_window() {
        let mut app = ready();
        app.color_profile = ColorProfile::TrueColor;
        app.log_drawer = LogDrawer::Open {
            offset_from_bottom: 10,
            focused: true,
        };
        let mut logs: Vec<String> = (0..30).map(|i| format!("INFO line {i}")).collect();
        logs[10] = "2026-10-21T12:00:00Z ERROR chibi: peer failed".to_owned();
        logs[11] = "2026-10-21T12:00:01Z  WARN chibi: slow reply".to_owned();
        logs[12] = "2026-10-21T12:00:02Z  INFO chibi: head advanced".to_owned();
        logs[13] = "2026-10-21T12:00:03Z DEBUG chibi: snap detail".to_owned();

        let buffer = drawn(&app, &logs, 120, 40);
        let text = inside(&app, &logs, 120, 40);
        assert!(text.contains("log · 11–20/30 (↑10)"), "{text}");
        assert!(text.contains("ERROR chibi: peer failed"), "{text}");
        assert!(text.contains("WARN chibi: slow reply"), "{text}");
        assert!(text.contains("INFO chibi: head advanced"), "{text}");
        assert!(text.contains("DEBUG chibi: snap detail"), "{text}");
        assert!(!text.contains("INFO line 29"), "{text}");

        let cell_of = |needle: &str| {
            let (x, y) = (0..40)
                .flat_map(|y| (0..120).map(move |x| (x, y)))
                .find(|&(x, y)| row_from(&buffer, x, y).starts_with(needle))
                .unwrap_or_else(|| panic!("missing {needle}\n{text}"));
            buffer[(x, y)].clone()
        };
        assert_eq!(cell_of("2026-10-21T12:00:00Z ERROR").fg, theme::CORAL_ERR);
        assert_eq!(cell_of("2026-10-21T12:00:01Z  WARN").fg, theme::GOLD_WARN);
        assert_eq!(cell_of("INFO chibi: head advanced").fg, theme::PERIWINKLE);
        assert!(
            cell_of("2026-10-21T12:00:03Z DEBUG")
                .modifier
                .contains(Modifier::DIM)
        );
        let border_y = (0..40)
            .find(|&y| row_from(&buffer, 0, y).contains("log · 11–20/30"))
            .unwrap();
        let rule_x = (4..116)
            .find(|&x| buffer[(x, border_y)].symbol() == "─")
            .unwrap();
        assert_eq!(buffer[(rule_x, border_y)].fg, theme::BRAND_ORANGE);
    }

    #[test]
    fn detail_footer_omits_s_on_bait_withdrawal_and_watch_mode() {
        let mut app = read(ready(), SENDER, five_entries());
        press(&mut app, KeyCode::Char('h'));
        press(&mut app, KeyCode::Enter);
        let normal = inside_rows(&app, 120, 30);
        assert_eq!(
            normal.last().unwrap(),
            "Esc back · c hash · e link · s send · h close · l logs · q quit"
        );
        press(&mut app, KeyCode::Esc);

        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        let withdrawal = inside_rows(&app, 120, 30);
        assert_eq!(
            withdrawal.last().unwrap(),
            "Esc back · h close · l logs · q quit"
        );
        press(&mut app, KeyCode::Esc);

        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        let bait = inside_rows(&app, 120, 30);
        assert_eq!(
            bait.last().unwrap(),
            "Esc back · c hash · e link · h close · l logs · q quit"
        );

        let mut watch = read(watching(), WEIHAN, five_entries());
        press(&mut watch, KeyCode::Char('h'));
        press(&mut watch, KeyCode::Enter);
        let watch_detail = inside_rows(&watch, 120, 30);
        assert_eq!(
            watch_detail.last().unwrap(),
            "Esc back · c hash · e link · h close · l logs · q quit"
        );
    }

    #[test]
    fn unit_5_overlays_and_focused_logs_keep_single_line_footers_at_80x24_and_120x40() {
        let assert_one_line = |name: &str, app: &App| {
            for (w, h) in [(80, 24), (120, 40)] {
                let theme = Theme::new(app.color_profile);
                let pane = log_pane(app.log_drawer.is_open());
                let area = inner(Rect::new(0, 0, w, h), pane);
                let hints = keys(app);
                let lines = footer_lines(&hints, area.width, theme);
                assert_eq!(
                    lines.len(),
                    1,
                    "{name} wrapped footer at {w}x{h} (width={}): {lines:?}",
                    area.width
                );
            }
        };

        let mut app = read(ready(), SENDER, five_entries());
        app.telemetry.rpc_url = Some("http://127.0.0.1:8545".to_owned());
        assert_one_line("ready-amount", &app);
        app.form.field = Field::Token;
        assert_one_line("ready-token", &app);
        app.form.field = Field::To;
        assert_one_line("ready-to", &app);
        app.form.field = Field::Amount;

        app.overlay = Overlay::Receive(ReceiveModal {
            account: SENDER,
            ens_name: Some("weihan.eth".to_owned()),
            selected: 0,
        });
        assert_one_line("receive", &app);

        app.overlay = Overlay::Help { scroll: 0 };
        assert_one_line("help", &app);

        app.overlay = Overlay::History(HistoryView::List);
        assert_one_line("history-list", &app);

        app.overlay = Overlay::History(HistoryView::Detail { first: 0 });
        assert_one_line("history-detail", &app);

        app.overlay = Overlay::None;
        app.log_drawer = LogDrawer::Open {
            offset_from_bottom: 0,
            focused: true,
        };
        assert_one_line("log-drawer-focused", &app);
        app.log_drawer = LogDrawer::Closed;

        app.health_at(101, 4, 0, Instant::now());
        assert_one_line("paused-with-history", &app);

        let watch = read(watching(), WEIHAN, five_entries());
        assert_one_line("watching-with-history", &watch);

        let mut sending_app = read(ready(), SENDER, five_entries());
        sending_app.screen = Screen::Sending;
        sending_app.sending = Some(Sending {
            draft: Draft {
                asset: Asset::Eth,
                to: WEIHAN,
                amount: U256::from(1_000_000_000u64),
            },
            hash: Some(alloy_primitives::TxHash::ZERO),
            state: SendState::Succeeded,
            pending_heads: 0,
        });
        assert_one_line("sending-verified-with-history", &sending_app);
    }

    #[test]
    fn help_modal_never_clips_descriptions_and_matches_help_end_across_terminal_sizes() {
        for (width, height) in [(80, 24), (120, 40), (200, 60), (40, 12)] {
            let mut app = ready();
            app.color_profile = ColorProfile::TrueColor;
            (app.width, app.height) = (width, height);
            app.telemetry.rpc_url = Some("http://127.0.0.1:8545".to_owned());
            app.health_at(11_941_326, 12, 2, Instant::now());
            app.overlay = Overlay::Help { scroll: 0 };

            let theme = Theme::new(app.color_profile);
            let pane = log_pane(app.log_drawer.is_open());
            let area = inner(Rect::new(0, 0, width, height), pane);
            let ([body, ..], _) = split(area, &keys(&app), None, pane, theme);
            let rect = help_modal_rect(body);
            let inner_w = rect.width.saturating_sub(4).max(1);
            let inner_h = usize::from(rect.height.saturating_sub(2));
            let laid = laid_out(help_rows(&app, theme), inner_w);
            assert!(
                laid.iter().all(|line| line.width() <= usize::from(inner_w)),
                "help line wider than inner_w={inner_w} at {width}x{height}: {laid:#?}"
            );
            let end = help_end(&app);
            assert_eq!(end, laid.len().saturating_sub(inner_h), "{width}x{height}");

            let mut all_text = String::new();
            for scroll in 0..=end {
                app.overlay = Overlay::Help { scroll };
                all_text.push_str(&sized(&app, &[], width, height));
                all_text.push('\n');
            }
            if width >= 80 {
                for expected in [
                    "(address, checksum, RPC)",
                    "(oldest / live in logs)",
                    "(non-secret fields)",
                    "quit and stop the node",
                    "#11,941,326",
                    "http://127.0.0.1:8545",
                ] {
                    assert!(
                        all_text.contains(expected),
                        "missing {expected:?} in Help at {width}x{height}:\n{all_text}"
                    );
                }
            } else {
                for expected in ["RPC)", "node", "#11,941,326", "http://127.0.0.1:8545"] {
                    assert!(
                        all_text.contains(expected),
                        "missing wrapped {expected:?} in Help at {width}x{height}:\n{all_text}"
                    );
                }
            }
            app.overlay = Overlay::Help { scroll: end };
            let bottom = sized(&app, &[], width, height);
            assert!(
                bottom.contains("http://127.0.0.1:8545"),
                "help_end did not reach bottom telemetry at {width}x{height}:\n{bottom}"
            );
        }
    }

    #[test]
    fn review_footer_omits_y_send_when_refused_on_mainnet() {
        let make = |refused| {
            let mut app = ready();
            app.screen = Screen::Review;
            app.review = Some(Review {
                draft: Draft {
                    asset: Asset::Eth,
                    to: WEIHAN,
                    amount: U256::from(1_000_000_000_000_000u64),
                },
                name: None,
                fee: Fee {
                    gas_limit: 21_000,
                    max_fee_per_gas: 2_750_000_000,
                    max_priority_fee_per_gas: 1_000_000_000,
                },
                refused,
            });
            app
        };

        let allowed = inside_rows(&make(None), 120, 30);
        assert_eq!(
            allowed.last().unwrap(),
            "y send · n back · l logs · ? help · q quit"
        );

        let refused = inside_rows(&make(Some(crate::tui::app::MAINNET_REFUSED)), 120, 30);
        assert_eq!(refused.last().unwrap(), "n back · l logs · ? help · q quit");
    }
}
