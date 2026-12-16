//! The TUI's screens as a state machine: keys, start-up progress, peer counts and node
//! results in; what the event loop should do out. No terminal and no network here.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use alloy_primitives::{Address, TxHash, U256};
use chibi_node::{Explorer, Network, Startup, Token};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use zeroize::{Zeroize, Zeroizing};

use crate::activity::{self, format_units};
use crate::config::{AddressError, parse_address};
use crate::style::ColorProfile;
use crate::tui::cat::Pose;
use crate::tui::input::{SecretInput, TextInput};
use crate::tui::transfer::{Asset, Draft, Fee, Quote, Quoted};
use crate::tui::wallet::{self, SECRET_BYTES, Secret};

/// Heads a sent transfer may stay pending before the screen says it is still pending.
pub const STILL_PENDING_HEADS: u64 = 10;

/// Shown on Review instead of signing on mainnet.
pub const MAINNET_REFUSED: &str = "sending on mainnet is not enabled yet";

/// Why nothing is sent while no state peer is connected.
pub const PAUSED: &str = "waiting for a state peer";

/// The longest password accepted, in bytes: its buffer's fixed capacity.
pub const PASSWORD_BYTES: usize = 256;

/// The shortest time the Excited screen stays up, so a fast anchor still shows it.
pub const EXCITED_FOR: Duration = Duration::from_millis(1500);

/// How long one frame of a pixel cat stays up.
pub const CAT_FRAME: Duration = Duration::from_millis(250);

/// How long typing edits in `Amount` or `To` wait before asking the node for a fee quote.
pub const QUOTE_DEBOUNCE: Duration = Duration::from_millis(250);

/// How long typing edits in `To` wait before asking the node to resolve an ENS name.
pub const RESOLVE_DEBOUNCE: Duration = Duration::from_millis(300);

/// How long transient status toasts stay visible before expiring automatically.
pub const TOAST_DURATION: Duration = Duration::from_secs(3);

/// The fewest terminal columns that show the idle cat beside the form.
pub const SIDE_CAT_COLUMNS: u16 = 70;

/// The fewest characters a new keystore's password may have.
pub const PASSWORD_MIN_CHARS: usize = 8;

/// Shown with the new recovery phrase.
pub const BACKUP_WARNING: &str = "write these words down. anyone with them controls this wallet. chibi will not show them again.";

/// Why a recipient that is neither an address nor a name cannot be sent to.
const NOT_RECIPIENT: &str = "expected 0x followed by 40 hex digits, or a name like name.eth";

/// Why a name with a character outside ASCII is refused.
const NAME_NOT_ASCII: &str =
    "chibi takes names in plain letters, digits and hyphens; paste the address for others";

/// Shown on the first `q` while a transfer is in flight.
const QUIT_WARNING: &str = "a transfer is still pending; chibi's outbox rebroadcasts it on the next run. press q again to quit";

/// Which screen is up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    /// No keystore is named: create, import, or point at one.
    Menu,
    /// The new recovery phrase, shown once.
    Backup,
    /// Two words of the new phrase asked back.
    Confirm,
    /// A private key or recovery phrase to import.
    Import,
    /// The path of an existing keystore file.
    Existing,
    /// The new keystore's password, typed twice.
    Password,
    /// The address to watch, when the run watches none.
    WatchAddress,
    /// The keystore password prompt, before the node starts.
    Unlock,
    /// Waiting for the first state peer.
    Waiting,
    /// A state peer connected; the node is anchoring.
    Excited,
    /// The transfer form.
    Ready,
    /// The watched addresses and their balances, without a wallet.
    Watching,
    /// No state peer connected: nothing can be proven, so nothing is sent.
    Paused,
    /// The transfer as it will be signed.
    Review,
    /// A signed transfer, tracked until its receipt is verified.
    Sending,
}

impl Screen {
    /// Whether this is a step of setting up a wallet.
    pub const fn is_setup(self) -> bool {
        matches!(
            self,
            Self::Menu
                | Self::Backup
                | Self::Confirm
                | Self::Import
                | Self::Existing
                | Self::Password
                | Self::WatchAddress
        )
    }
}

/// A form field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// ETH or a held registry token.
    Token,
    /// A decimal amount, or `max`.
    Amount,
    /// The recipient address.
    To,
}

/// What the event loop should do after a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Decrypt the keystore with [`App::take_password`].
    Unlock,
    /// Encrypt [`App::take_secret`] with [`App::take_password`] and save it.
    Save,
    /// Unlock the keystore at this path from now on.
    Open(PathBuf),
    /// Start the node watching the run's addresses, without a wallet.
    Watch,
    /// Add this address to the config's `addresses`, then watch as [`Action::Watch`].
    Record(Address),
    /// Sign and submit this transfer.
    Send(Draft, Fee),
    /// Shut the node down and leave.
    Quit,
}

/// Peer counts while waiting for the first state peer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaitCounts {
    /// Connected devp2p sessions.
    pub peers: usize,
    /// Connected state peers.
    pub state_peers: usize,
    /// Time waited so far.
    pub elapsed: Duration,
}

/// Live verified node telemetry surfaced in the card borders.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NodeTelemetry {
    /// The latest verified head number seen.
    pub head: u64,
    /// Connected devp2p sessions.
    pub peers: usize,
    /// Connected state peers (snap/2, or settled snap/1).
    pub state_peers: usize,
    /// Pinned keys currently held at the anchor.
    pub pinned_held: usize,
    /// Total pinned keys tracked at the anchor.
    pub pinned_total: usize,
    /// Whether initial seeding has completed since the node started.
    pub seeded: bool,
    /// Local JSON-RPC URL once the node serves.
    pub rpc_url: Option<String>,
}

impl NodeTelemetry {
    /// Whether some pinned key is still unproven, so held tokens may be missing from balances.
    pub const fn tokens_unproven(&self) -> bool {
        !self.seeded || self.pinned_held < self.pinned_total
    }
}

/// Visual severity of a [`Notice`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    /// Informational status such as shutting down.
    Info,
    /// Positive outcome such as keystore saved or transfer verified.
    Success,
    /// Non-fatal warning such as read-only config, quit warning, or dropped transfer.
    Warn,
    /// Failure outcome such as a reverted or rejected transfer.
    Error,
}

/// A message shown above the footer, either persistent until dismissed or auto-expiring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    /// Semantic severity determining how the notice is styled.
    pub kind: NoticeKind,
    /// The message text.
    pub text: String,
    /// When a transient toast expires, or `None` for a persistent notice dismissed with `Esc`.
    pub expires_at: Option<Instant>,
}

impl Notice {
    /// A persistent notice that stays until replaced or dismissed with `Esc`.
    pub fn persistent(kind: NoticeKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            expires_at: None,
        }
    }

    /// A transient toast that clears automatically after [`TOAST_DURATION`].
    pub fn toast(kind: NoticeKind, text: impl Into<String>, now: Instant) -> Self {
        Self {
            kind,
            text: text.into(),
            expires_at: Some(now + TOAST_DURATION),
        }
    }
}

/// The sender's balances at the latest display snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Balances {
    /// ETH in wei, `None` until proven.
    pub eth: Option<U256>,
    /// Registry tokens with a nonzero balance, in registry order.
    pub tokens: Vec<(Token, U256)>,
    /// The sender's primary ENS name, if it has one that prints as itself.
    pub name: Option<String>,
}

/// The recipient field: an address, or a name to resolve to one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recipient {
    /// Sent to as typed.
    Address(Address),
    /// Sent to the address the node resolves it to.
    Name(EnsName),
}

/// An ENS name of lowercase ASCII labels, as [`EnsName::parse`] accepts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnsName(String);

impl EnsName {
    /// `text` lowercased, if it is ASCII and has at least two labels, each non-empty, of
    /// `a-z`, `0-9`, `-` and a leading `_`, with no `--` at its third and fourth characters.
    pub fn parse(text: &str) -> Result<Self, String> {
        if !text.is_ascii() {
            return Err(NAME_NOT_ASCII.to_owned());
        }
        let name = text.to_ascii_lowercase();
        let label = |label: &str| {
            let bytes = label.as_bytes();
            !bytes.is_empty()
                && bytes.get(2..4) != Some(b"--")
                && bytes.iter().enumerate().all(|(at, &byte)| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || byte == b'-'
                        || byte == b'_' && at == 0
                })
        };
        if name.split('.').count() < 2 || !name.split('.').all(label) {
            return Err(NOT_RECIPIENT.to_owned());
        }
        Ok(Self(name))
    }

    /// The name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EnsName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Generation identifier for a fee quote request; each request gets a larger one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteId(u64);

/// Generation identifier for an ENS resolution request; each request gets a larger one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolveId(u64);

/// Lifecycle of the fee quote for the transfer form.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum QuoteState {
    /// No valid quote to ask (empty, invalid, unresolved, zero, over-balance, or unproven).
    #[default]
    Idle,
    /// Waiting until `due` before asking `quote`, keeping `previous` visible on head refreshes.
    Debouncing {
        /// The quote to ask once `due` arrives.
        quote: Quote,
        /// When the debounce window expires.
        due: Instant,
        /// The prior completed answer kept visible while refreshing across heads.
        previous: Option<Result<Quoted, String>>,
    },
    /// Asked the node under `id` at `head`.
    InFlight {
        /// The generation id matching the in-flight task.
        id: QuoteId,
        /// The quote asked.
        quote: Quote,
        /// The head at which it was asked.
        head: u64,
        /// The prior completed answer kept visible while refreshing across heads.
        previous: Option<Result<Quoted, String>>,
    },
    /// Answered for `quote` at `head`.
    Ready {
        /// The generation id that produced this answer.
        id: QuoteId,
        /// The quote answered.
        quote: Quote,
        /// The head at which it was answered.
        head: u64,
        /// The node's answer.
        result: Result<Quoted, String>,
    },
}

/// Lifecycle of ENS resolution for the recipient field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ResolveState {
    /// The recipient field is not a resolvable ENS name.
    #[default]
    Idle,
    /// Waiting until `due` before asking the node to resolve `name`.
    Debouncing {
        /// The parsed name waiting to be resolved.
        name: EnsName,
        /// When the debounce window expires.
        due: Instant,
    },
    /// Asked the node under `id` at `head`.
    InFlight {
        /// The generation id matching the in-flight task.
        id: ResolveId,
        /// The name being resolved.
        name: EnsName,
        /// The head at which it was asked.
        head: u64,
    },
    /// Resolved `name` to `address`.
    Resolved {
        /// The resolved name.
        name: EnsName,
        /// The address it resolved to.
        address: Address,
    },
    /// Resolution failed at `head`, or ENS is unavailable on this network.
    Failed {
        /// The name that failed to resolve.
        name: EnsName,
        /// The head at which resolution failed.
        head: u64,
        /// Why it has no address chibi can send to.
        reason: String,
    },
}

/// How [`Screen::Unlock`] was entered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnlockOrigin {
    /// Started directly with `--keystore` or configured `keystore`: Esc quits and config is kept.
    #[default]
    Direct,
    /// Picked from [`Screen::Existing`]: Esc returns to Existing and unlock records it in config.
    Existing,
    /// Redirected from [`Setup`] because a keystore already existed: Esc returns to Menu.
    Kept,
}

/// The transfer form's input and the messages shown beside each field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Form {
    /// The focused field.
    pub field: Field,
    /// What is sent.
    pub asset: Asset,
    /// The amount as typed.
    pub amount: TextInput,
    /// The recipient as typed.
    pub to: TextInput,
    /// Why the amount cannot be sent.
    pub amount_error: Option<String>,
    /// Why the recipient cannot be sent to.
    pub to_error: Option<String>,
    /// Why the fee is not known.
    pub fee_error: Option<String>,
}

/// The token list opened from the token row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picker {
    /// Typed text that a symbol or name must contain, ignoring case.
    pub filter: TextInput,
    /// The highlighted asset; the first match stands in while it does not match.
    pub highlighted: Asset,
}

impl Picker {
    /// The entries of `assets` the filter matches, in order.
    pub fn matches(&self, assets: &[Asset]) -> Vec<Asset> {
        let filter = self.filter.as_str().to_lowercase();
        assets
            .iter()
            .copied()
            .filter(|asset| {
                asset.symbol().to_lowercase().contains(&filter)
                    || asset.name().to_lowercase().contains(&filter)
            })
            .collect()
    }

    /// Where the highlighted asset sits in `matches`, else the first.
    pub fn position(&self, matches: &[Asset]) -> usize {
        matches
            .iter()
            .position(|asset| *asset == self.highlighted)
            .unwrap_or_default()
    }
}

impl Form {
    /// Sends `asset` instead, dropping the errors judged for the previous one.
    fn choose(&mut self, asset: Asset) {
        if asset != self.asset {
            self.asset = asset;
            self.amount_error = None;
            self.fee_error = None;
        }
    }
}

impl Default for Form {
    fn default() -> Self {
        Self {
            field: Field::Amount,
            asset: Asset::Eth,
            amount: TextInput::new(),
            to: TextInput::new(),
            amount_error: None,
            to_error: None,
            fee_error: None,
        }
    }
}

/// A transfer ready to sign, or refused on this network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Review {
    /// The transfer.
    pub draft: Draft,
    /// The name the recipient was typed as, resolved to the draft's recipient.
    pub name: Option<EnsName>,
    /// Its gas and fee caps.
    pub fee: Fee,
    /// Why it cannot be sent here, if it cannot.
    pub refused: Option<&'static str>,
}

/// Where a sent transfer is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendState {
    /// Being signed and submitted.
    Signing,
    /// Submitted, not yet in a verified block.
    Pending,
    /// In a verified block; its receipt is not verified yet.
    Included,
    /// The verified receipt has status 1.
    Succeeded,
    /// The verified receipt has status 0.
    Failed,
    /// The node refused it; nothing was sent.
    Rejected(String),
    /// Replaced or dropped after it was submitted: its nonce went to another transaction.
    Dropped,
}

/// What the node reports for a sent transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tracked {
    /// Not yet in a verified block.
    Pending,
    /// In a verified block, receipt not verified.
    Included,
    /// The receipt is verified with this status.
    Receipt {
        /// Status 1.
        success: bool,
    },
    /// The node no longer knows it: a transaction with its nonce replaced it or was mined.
    Dropped,
}

/// The latest transfer sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sending {
    /// What was sent.
    pub draft: Draft,
    /// The transaction hash, once submitted.
    pub hash: Option<TxHash>,
    /// Where it is.
    pub state: SendState,
    /// Heads seen while it was pending.
    pub pending_heads: u64,
}

impl Sending {
    /// Whether the transfer may still be waiting in the outbox.
    pub const fn in_flight(&self) -> bool {
        matches!(
            self.state,
            SendState::Signing | SendState::Pending | SendState::Included
        )
    }

    /// Whether it has stayed pending for [`STILL_PENDING_HEADS`].
    pub const fn still_pending(&self) -> bool {
        matches!(self.state, SendState::Pending) && self.pending_heads >= STILL_PENDING_HEADS
    }
}

/// A way to get the wallet, on the setup menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// A new recovery phrase.
    Create,
    /// A private key or recovery phrase the user has.
    Import,
    /// A keystore file the user has.
    Existing,
    /// No wallet: only the balances of watched addresses.
    Watch,
}

impl Choice {
    /// The menu, top to bottom.
    pub const ALL: [Self; 4] = [Self::Create, Self::Import, Self::Existing, Self::Watch];

    /// The menu line.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Create => "create a new wallet",
            Self::Import => "import a private key or recovery phrase",
            Self::Existing => "use an existing keystore file",
            Self::Watch => "just watch balances, without a wallet",
        }
    }
}

/// Which of the new password's two fields takes the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entry {
    /// The password, typed into [`App::password`].
    First,
    /// The same again, typed into [`Setup::again`].
    Again,
}

/// The wallet being set up when no keystore is named.
///
/// Not `Debug`: it holds the phrase, the key and the password being typed. Every buffer of
/// them is zeroizing, and those typed into are allocated once at a fixed capacity.
pub struct Setup {
    /// The highlighted menu line.
    pub choice: Choice,
    /// The home directory `~/` stands for in a keystore path.
    pub home: Option<PathBuf>,
    /// The new recovery phrase, from Backup until it is confirmed or discarded.
    pub phrase: Option<Zeroizing<String>>,
    /// The two 0-based word positions Confirm asks for.
    pub asked: [usize; 2],
    /// Which of them is being asked.
    pub asking: usize,
    /// A confirmation word or the secret to import, in a buffer of [`SECRET_BYTES`].
    pub input: SecretInput,
    /// The existing keystore's path as typed.
    pub path: TextInput,
    /// The address to watch as typed.
    pub address: TextInput,
    /// The new password typed again, in a buffer of [`PASSWORD_BYTES`].
    pub again: SecretInput,
    /// The password field taking the keys.
    pub entry: Entry,
    /// Why the last step was refused.
    pub error: Option<String>,
    /// Whether the keystore is being encrypted and saved.
    pub saving: bool,
    secret: Option<Secret>,
}

impl Setup {
    fn new() -> Self {
        Self {
            choice: Choice::Create,
            home: None,
            phrase: None,
            asked: [0, 1],
            asking: 0,
            input: SecretInput::with_capacity(SECRET_BYTES),
            path: TextInput::new(),
            address: TextInput::new(),
            again: SecretInput::with_capacity(PASSWORD_BYTES),
            entry: Entry::First,
            error: None,
            saving: false,
            secret: None,
        }
    }

    /// Drops the phrase and the secret and wipes the buffers, keeping the menu line.
    fn discard(&mut self) {
        self.phrase = None;
        self.secret = None;
        self.input.clear();
        self.again.clear();
        self.path.clear();
        self.address.clear();
        self.asking = 0;
        self.entry = Entry::First;
        self.error = None;
        self.saving = false;
    }
}

/// A clipboard write requested by the user, deduplicated on the render thread by `seq`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardWrite {
    /// Monotonically increasing sequence number for this write.
    pub seq: u64,
    /// Plain text to encode into an OSC-52 sequence.
    pub text: String,
}

/// State of the bottom tracing log drawer.
///
/// Scroll offset and keyboard focus exist only while the drawer is open, making a focused
/// closed drawer unrepresentable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogDrawer {
    /// Hidden.
    #[default]
    Closed,
    /// Visible at the bottom of the card.
    Open {
        /// Buffered lines scrolled up from the newest line (`0` = live tail).
        offset_from_bottom: usize,
        /// Whether keyboard navigation currently scrolls the log drawer.
        focused: bool,
    },
}

impl LogDrawer {
    /// Whether the drawer is currently open.
    pub const fn is_open(self) -> bool {
        matches!(self, Self::Open { .. })
    }

    /// Whether keyboard navigation currently focuses the drawer.
    pub const fn is_focused(self) -> bool {
        matches!(self, Self::Open { focused: true, .. })
    }

    /// Lines scrolled up from the newest line, or `0` when closed.
    pub const fn offset_from_bottom(self) -> usize {
        match self {
            Self::Closed => 0,
            Self::Open {
                offset_from_bottom, ..
            } => offset_from_bottom,
        }
    }

    /// Removes keyboard focus while preserving the drawer's open state and scroll offset.
    pub const fn unfocus(&mut self) {
        if let Self::Open { focused, .. } = self {
            *focused = false;
        }
    }
}

/// What history holds for one account, ready to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryLines {
    /// Where its coverage starts, its gaps, and whether its sends are complete.
    pub coverage: String,
    /// Its newest entries, newest first.
    pub entries: Vec<activity::Entry>,
}

/// What the history overlay shows over the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryView {
    /// The table of entries, one selected in [`HistoryCache::selected`].
    List,
    /// The selected entry's details, from display row `first` on.
    Detail {
        /// The first display row shown.
        first: usize,
    },
}

/// One copyable row inside the Receive modal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiveItem {
    /// The checksummed Ethereum address (`[1]` / `c`).
    Address,
    /// The local JSON-RPC URL (`[2]` / `u`).
    Rpc,
    /// The account's primary ENS name (`[3]`).
    Ens,
}

/// State of the Receive modal (`r`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiveModal {
    /// The account displayed for receiving or copying.
    pub account: Address,
    /// The account's primary ENS name, when known.
    pub ens_name: Option<String>,
    /// Index into [`ReceiveModal::items`] highlighted for `Enter` copy.
    pub selected: usize,
}

impl ReceiveModal {
    /// Copyable items available in display order.
    pub fn items(&self, rpc_url: Option<&str>) -> Vec<ReceiveItem> {
        let mut items = Vec::with_capacity(3);
        items.push(ReceiveItem::Address);
        if rpc_url.is_some() {
            items.push(ReceiveItem::Rpc);
        }
        if self.ens_name.is_some() {
            items.push(ReceiveItem::Ens);
        }
        items
    }
}

/// The single mutually exclusive overlay shown over the active screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Overlay {
    /// No overlay open.
    #[default]
    None,
    /// The token picker opened from [`Field::Token`] on [`Screen::Ready`].
    TokenPicker(Picker),
    /// Account history list or entry detail.
    History(HistoryView),
    /// Receive modal showing checksummed address, grouped checksum, RPC URL, and copy actions.
    Receive(ReceiveModal),
    /// Keyboard shortcut and node telemetry reference, scrolled from `scroll`.
    Help {
        /// The first display row shown inside the modal.
        scroll: usize,
    },
}

/// Pure read-only SQLite account history cache, surviving overlay close to feed recent activity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryCache {
    /// The lines last read and the account they are about; `None` before the first read.
    pub read: Option<(Address, HistoryLines)>,
    /// The index in the entries of the one selected.
    pub selected: usize,
    /// The account last asked for, so a failed read is retried on the next refresh rather
    /// than on every tick.
    asked: Option<Address>,
    reading: bool,
}

impl HistoryCache {
    /// The entries last read, newest first.
    fn entries(&self) -> &[activity::Entry] {
        self.read
            .as_ref()
            .map_or(&[], |(_, lines)| lines.entries.as_slice())
    }

    /// The entries last read when they are about `account`, newest first.
    fn entries_of(&self, account: Option<Address>) -> &[activity::Entry] {
        match &self.read {
            Some((read, lines)) if Some(*read) == account => &lines.entries,
            Some(_) | None => &[],
        }
    }
}

/// The whole TUI state.
///
/// Not `Debug`: it holds the password being typed.
pub struct App {
    /// The screen up.
    pub screen: Screen,
    /// The followed network.
    pub network: Network,
    /// Its block explorer.
    pub explorer: Explorer,
    /// Its ENS UniversalResolver, or `None` on networks without ENS.
    pub ens_resolver: Option<Address>,
    /// Its chain id.
    pub chain_id: u64,
    /// The network's registry tokens.
    pub registry: &'static [Token],
    /// Ticks so far, for animation.
    pub frame: u64,
    /// Bottom tracing log drawer state (closed, or open with scroll offset and focus).
    pub log_drawer: LogDrawer,
    /// Pure read-only account history cache; `None` when history is off.
    pub history: Option<HistoryCache>,
    /// The active mutually exclusive overlay over the current screen.
    pub overlay: Overlay,
    /// The password typed so far, in a buffer of [`PASSWORD_BYTES`] that is never
    /// reallocated and is wiped on unlock, on quit and on drop.
    pub password: SecretInput,
    /// The keystore path currently being unlocked, if known, for dim display on Unlock.
    pub keystore: Option<PathBuf>,
    /// How [`Screen::Unlock`] was entered, controlling Esc navigation and config persistence.
    pub unlock_origin: UnlockOrigin,
    /// Whether the keystore is being decrypted.
    pub unlocking: bool,
    /// Why the last unlock failed.
    pub unlock_error: Option<String>,
    /// Peer counts while waiting for a state peer.
    pub waiting: WaitCounts,
    /// The unlocked address; `None` while watching without a wallet.
    pub sender: Option<Address>,
    /// The run's watched addresses in config order, with their balances at the latest
    /// snapshot.
    pub watched: Vec<(Address, Balances)>,
    /// The index in `watched` of the selected address on Watching.
    pub watch_selected: usize,
    /// The sender's balances.
    pub balances: Balances,
    /// Live verified head, peer, pinning, and JSON-RPC telemetry.
    pub telemetry: NodeTelemetry,
    /// The transfer form.
    pub form: Form,
    /// The debounced, generation-tagged fee quote state machine.
    pub quote: QuoteState,
    /// The debounced, generation-tagged ENS resolution state machine.
    pub resolve: ResolveState,
    /// The transfer on the Review screen.
    pub review: Option<Review>,
    /// The latest transfer sent.
    pub sending: Option<Sending>,
    /// A typed notice or expiring toast shown above the footer.
    pub notice: Option<Notice>,
    /// Latest requested OSC-52 clipboard write, deduplicated by `seq` on the render thread.
    pub pending_clipboard: Option<ClipboardWrite>,
    /// The wallet being set up.
    pub setup: Setup,
    /// Active terminal colour capability; 24-bit pixel cats draw only under TrueColor.
    pub color_profile: ColorProfile,
    /// The terminal's width in columns.
    pub width: u16,
    /// The terminal's height in rows.
    pub height: u16,
    /// The last display row the open details may start from, as the control loop last
    /// measured it; 0 when no details show.
    detail_end: usize,
    /// The last display row the open Help modal may start from.
    help_end: usize,
    /// Maximum `offset_from_bottom` for the open log drawer.
    log_end: usize,
    clipboard_seq: u64,
    quit_armed: bool,
    address_back: Screen,
    balances_asked: Option<(u64, usize)>,
    refreshing: bool,
    last_quote: QuoteId,
    last_resolve: ResolveId,
    excited_since: Option<Instant>,
    entered: Option<(Screen, Instant)>,
    serving: bool,
}

impl App {
    /// The Unlock screen for `network`.
    pub fn new(network: Network, chain_id: u64, registry: &'static [Token], logs: bool) -> Self {
        let spec = network.spec();
        Self {
            screen: Screen::Unlock,
            network,
            explorer: spec.explorer,
            ens_resolver: spec.ens_resolver,
            chain_id,
            registry,
            frame: 0,
            log_drawer: if logs {
                LogDrawer::Open {
                    offset_from_bottom: 0,
                    focused: false,
                }
            } else {
                LogDrawer::Closed
            },
            history: None,
            overlay: Overlay::None,
            password: SecretInput::with_capacity(PASSWORD_BYTES),
            keystore: None,
            unlock_origin: UnlockOrigin::Direct,
            unlocking: false,
            unlock_error: None,
            waiting: WaitCounts::default(),
            sender: None,
            watched: Vec::new(),
            watch_selected: 0,
            balances: Balances::default(),
            telemetry: NodeTelemetry::default(),
            form: Form::default(),
            quote: QuoteState::Idle,
            resolve: ResolveState::Idle,
            review: None,
            sending: None,
            notice: None,
            pending_clipboard: None,
            quit_armed: false,
            address_back: Screen::Unlock,
            setup: Setup::new(),
            balances_asked: None,
            refreshing: false,
            last_quote: QuoteId(0),
            last_resolve: ResolveId(0),
            excited_since: None,
            serving: false,
            color_profile: ColorProfile::Ansi16,
            width: 0,
            height: 0,
            detail_end: 0,
            help_end: 0,
            log_end: 0,
            clipboard_seq: 0,
            entered: None,
        }
    }

    /// Requests an OSC-52 clipboard write and displays a 3 s confirmation toast.
    pub fn copy(&mut self, text: String, label: &str, now: Instant) {
        self.clipboard_seq += 1;
        self.pending_clipboard = Some(ClipboardWrite {
            seq: self.clipboard_seq,
            text,
        });
        self.notice = Some(Notice::toast(
            NoticeKind::Success,
            format!("copied {label}"),
            now,
        ));
    }

    /// Opens `overlay`, automatically unfocusing the log drawer while keeping its scroll offset.
    fn open_overlay(&mut self, overlay: Overlay) {
        self.log_drawer.unfocus();
        self.overlay = overlay;
    }

    /// Toggles the bottom log drawer open (at live tail, unfocused) or closed.
    fn toggle_logs(&mut self) {
        self.log_drawer = match self.log_drawer {
            LogDrawer::Closed => LogDrawer::Open {
                offset_from_bottom: 0,
                focused: false,
            },
            LogDrawer::Open { .. } => LogDrawer::Closed,
        };
    }

    /// Advances the animation frame counter without running screen timers.
    pub fn tick_frame(&mut self) {
        self.frame += 1;
    }

    /// Advances the animation and runs due timers.
    pub fn tick(&mut self, now: Instant) {
        self.tick_frame();
        self.poll_timers(now);
    }

    /// Runs time-based transitions due at `now` (leaving Excited once [`EXCITED_FOR`] has
    /// elapsed and clearing expired [`Notice`] toasts).
    pub fn poll_timers(&mut self, now: Instant) {
        self.leave_excited(now);
        self.expire_notice(now);
    }

    /// Clears a transient [`Notice`] once its expiry instant has arrived.
    fn expire_notice(&mut self, now: Instant) {
        if self
            .notice
            .as_ref()
            .and_then(|notice| notice.expires_at)
            .is_some_and(|due| now >= due)
        {
            self.notice = None;
        }
    }

    /// Whether some pinned key is not held yet, so held tokens may be missing from balances.
    pub const fn tokens_unproven(&self) -> bool {
        self.telemetry.tokens_unproven()
    }

    /// Whether pressing `Esc` on the current screen dismisses a visible [`Notice`].
    pub fn can_dismiss_notice(&self) -> bool {
        matches!(self.overlay, Overlay::None)
            && !self.log_drawer.is_focused()
            && matches!(
                self.screen,
                Screen::Ready
                    | Screen::Watching
                    | Screen::Paused
                    | Screen::Waiting
                    | Screen::Excited
            )
    }

    /// The earliest instant at which a pending debounce window, Excited timer, or notice toast
    /// expires. Quote and ENS debounce deadlines are armed only while `node_ready`.
    pub fn next_deadline(&self, node_ready: bool) -> Option<Instant> {
        let excited = if self.screen == Screen::Excited && self.serving {
            self.excited_since.map(|since| since + EXCITED_FOR)
        } else {
            None
        };
        let resolve = if node_ready && self.screen == Screen::Ready && self.ens_resolver.is_some() {
            match self.resolve {
                ResolveState::Debouncing { due, .. } => Some(due),
                ResolveState::Idle
                | ResolveState::InFlight { .. }
                | ResolveState::Resolved { .. }
                | ResolveState::Failed { .. } => None,
            }
        } else {
            None
        };
        let quote = if node_ready && self.screen == Screen::Ready {
            match self.quote {
                QuoteState::Debouncing { due, .. } => Some(due),
                QuoteState::Idle | QuoteState::InFlight { .. } | QuoteState::Ready { .. } => None,
            }
        } else {
            None
        };
        let notice = self.notice.as_ref().and_then(|notice| notice.expires_at);
        [excited, resolve, quote, notice]
            .into_iter()
            .flatten()
            .min()
    }

    /// Records `now` as when the screen up was entered, unless it is the screen last
    /// recorded.
    pub fn shown(&mut self, now: Instant) {
        if self.entered.is_none_or(|(screen, _)| screen != self.screen) {
            self.entered = Some((self.screen, now));
        }
    }

    /// The pixel cat's frame at `now`: whole [`CAT_FRAME`]s since the screen up was entered,
    /// 0 before [`App::shown`] has seen it.
    pub fn cat_frame(&self, now: Instant) -> u32 {
        self.entered
            .filter(|&(screen, _)| screen == self.screen)
            .map_or(0, |(_, since)| {
                let steps =
                    now.saturating_duration_since(since).as_millis() / CAT_FRAME.as_millis();
                u32::try_from(steps).unwrap_or(u32::MAX)
            })
    }

    /// The pixel cat the screen up shows, if any: only these screens animate.
    pub fn cat(&self) -> Option<Pose> {
        if !self.color_profile.supports_pixel_cats() {
            return None;
        }
        match self.screen {
            Screen::Waiting => Some(Pose::Dozing),
            Screen::Excited => Some(Pose::Excited),
            Screen::Paused => Some(Pose::Drowsy),
            Screen::Ready | Screen::Watching
                if self.width >= SIDE_CAT_COLUMNS && matches!(self.overlay, Overlay::None) =>
            {
                Some(Pose::Idle)
            }
            Screen::Sending => match self.sending.as_ref().map(|sending| &sending.state) {
                Some(SendState::Succeeded) => Some(Pose::Happy),
                Some(SendState::Failed) => Some(Pose::Sad),
                Some(
                    SendState::Signing
                    | SendState::Pending
                    | SendState::Included
                    | SendState::Rejected(_)
                    | SendState::Dropped,
                )
                | None => None,
            },
            Screen::Menu
            | Screen::Backup
            | Screen::Confirm
            | Screen::Import
            | Screen::Existing
            | Screen::Password
            | Screen::WatchAddress
            | Screen::Unlock
            | Screen::Ready
            | Screen::Watching
            | Screen::Review => None,
        }
    }

    /// Records an inline unlock failure on [`Screen::Unlock`] without leaving the screen.
    pub fn unlock_failed(&mut self, message: String) {
        self.unlocking = false;
        self.unlock_error = Some(message);
    }

    /// The keystore decrypted to `address`, or did not.
    pub fn unlocked(&mut self, result: Result<Address, String>) {
        match result {
            Ok(address) => {
                self.unlocking = false;
                self.sender = Some(address);
                self.unlock_error = None;
                self.notice = None;
                self.screen = Screen::Waiting;
            }
            Err(reason) => self.unlock_failed(format!("{reason}, try again")),
        }
    }

    /// Whether a successful unlock should persist the keystore path into the config file.
    pub const fn should_record_keystore(&self) -> bool {
        matches!(self.unlock_origin, UnlockOrigin::Existing)
    }

    /// An existing keystore unlocked as `address`, but could not be recorded in `config`.
    pub fn unrecorded_keystore(
        &mut self,
        address: Address,
        path: &Path,
        config: &Path,
        reason: &str,
    ) {
        self.notice = Some(Notice::persistent(
            NoticeKind::Warn,
            format!(
                "unlocked {}, but could not record {} in {}: {reason}. start with --keystore {} next time.",
                address.to_checksum(None),
                path.display(),
                config.display(),
                path.display()
            ),
        ));
    }

    /// The run's watched addresses, in config order, each once.
    pub fn watch_list(&mut self, addresses: &[Address]) {
        self.watched = Vec::with_capacity(addresses.len());
        for &address in addresses {
            if !self.watched.iter().any(|(at, _)| *at == address) {
                self.watched.push((address, Balances::default()));
            }
        }
        self.watch_selected = self
            .watch_selected
            .min(self.watched.len().saturating_sub(1));
    }

    /// Whether the session watches without a wallet: past setup and unlock with no sender.
    pub const fn watch_only(&self) -> bool {
        self.sender.is_none() && !self.screen.is_setup() && !matches!(self.screen, Screen::Unlock)
    }

    /// The active account in view and its primary ENS name, if known: the unlocked wallet, or
    /// the selected watched account while watching.
    pub fn active_account(&self) -> Option<(Address, Option<String>)> {
        if let Some(sender) = self.sender {
            return Some((sender, self.balances.name.clone()));
        }
        self.watched
            .get(self.watch_selected)
            .map(|(address, balances)| (*address, balances.name.clone()))
    }

    /// The account the history pane is about: the wallet's own, or while watching, the
    /// selected watched address.
    pub fn history_account(&self) -> Option<Address> {
        self.sender.or_else(|| {
            self.watched
                .get(self.watch_selected)
                .map(|(address, _)| *address)
        })
    }

    /// Whether `h` opens the history overlay on the screen up: history is on, no free-text
    /// field takes the key, and the screen supports history (including [`Screen::Paused`]).
    pub fn history_key(&self) -> bool {
        self.history.is_some()
            && !self.typing_recipient()
            && !matches!(self.overlay, Overlay::TokenPicker(_))
            && matches!(
                self.screen,
                Screen::Ready | Screen::Watching | Screen::Paused | Screen::Sending
            )
    }

    /// The open [`HistoryView`], or `None` when history is off or closed.
    pub const fn history_view(&self) -> Option<HistoryView> {
        match (&self.history, &self.overlay) {
            (Some(_), Overlay::History(view)) => Some(*view),
            _ => None,
        }
    }

    /// Whether the history overlay is currently open over the body.
    pub const fn history_shown(&self) -> bool {
        self.history_view().is_some()
    }

    /// The selected history entry when loaded entries match [`App::history_account`].
    pub fn selected_history_entry(&self) -> Option<&activity::Entry> {
        let account = self.history_account();
        let cache = self.history.as_ref()?;
        cache.entries_of(account).get(cache.selected)
    }

    /// Whether `s` on `History(Detail)` can safely prefill the send form with the entry's
    /// counterparty: wallet mode only, never while signing is in flight, on bait rows, or without
    /// a safe counterparty.
    pub fn can_send_to_counterparty(&self) -> bool {
        self.sender.is_some()
            && !self
                .sending
                .as_ref()
                .is_some_and(|sending| sending.state == SendState::Signing)
            && self
                .selected_history_entry()
                .is_some_and(|entry| !entry.warning && entry.counterparty.is_some())
    }

    /// Stores the last display row the open details may start from, which Up and Down
    /// clamp to. The control loop measures it after every change and before the next key.
    pub fn set_detail_end(&mut self, end: usize) {
        self.detail_end = end;
    }

    /// Stores the last display row the open Help modal may start from.
    pub fn set_help_end(&mut self, end: usize) {
        self.help_end = end;
        if let Overlay::Help { scroll } = &mut self.overlay {
            *scroll = (*scroll).min(end);
        }
    }

    /// Stores the maximum scroll offset from bottom for the open log drawer.
    pub fn set_log_end(&mut self, end: usize) {
        self.log_end = end;
        if let LogDrawer::Open {
            offset_from_bottom, ..
        } = &mut self.log_drawer
        {
            *offset_from_bottom = (*offset_from_bottom).min(end);
        }
    }

    /// The account to read history for, marking it asked: while history shows, in the pane
    /// or under the form or the watch list, and no read is outstanding, when `due` (the
    /// balances refresh) or the account in view is not the one last asked for.
    pub fn history_request(&mut self, due: bool) -> Option<Address> {
        let account = self.history_account()?;
        let shown = self.history_shown() || matches!(self.screen, Screen::Ready | Screen::Watching);
        let cache = self.history.as_mut()?;
        if !shown || cache.reading || !due && cache.asked == Some(account) {
            return None;
        }
        cache.asked = Some(account);
        cache.reading = true;
        Some(account)
    }

    /// A history read for `account` finished. A failed read, `None`, keeps the last lines.
    /// The selection stays on the entry it was on. When that entry is gone it stays at its
    /// index, within the entries read, and open details go back to the list.
    pub fn history_read(&mut self, account: Address, lines: Option<HistoryLines>) {
        let Some(cache) = &mut self.history else {
            return;
        };
        cache.reading = false;
        let Some(lines) = lines else {
            return;
        };
        let same = cache
            .read
            .as_ref()
            .is_some_and(|(read, _)| *read == account);
        let key = same
            .then(|| cache.entries().get(cache.selected).map(|entry| entry.key))
            .flatten();
        let found = key.and_then(|key| lines.entries.iter().position(|entry| entry.key == key));
        cache.selected = match found {
            Some(at) => at,
            None if same => cache.selected.min(lines.entries.len().saturating_sub(1)),
            None => 0,
        };
        if found.is_none() && matches!(self.overlay, Overlay::History(HistoryView::Detail { .. })) {
            self.overlay = Overlay::History(HistoryView::List);
        }
        cache.read = Some((account, lines));
    }

    /// Opens the setup menu, for a run that names no keystore, on the watch choice when the
    /// run watches an address. `home` is what `~/` stands for in a keystore path.
    pub fn setup(&mut self, home: Option<PathBuf>) {
        self.setup.home = home;
        if !self.watched.is_empty() {
            self.setup.choice = Choice::Watch;
        }
        self.screen = Screen::Menu;
    }

    /// `address`, typed at the prompt, is watched for this run but could not be added to the
    /// config file at `config`, for `reason`.
    pub fn unrecorded_address(&mut self, address: Address, config: &Path, reason: &str) {
        let address = address.to_checksum(None);
        self.notice = Some(Notice::persistent(
            NoticeKind::Warn,
            format!(
                "watching {address} for this run; could not add it to {}: {reason}. add \"{address}\" to addresses in that file to keep watching it",
                config.display()
            ),
        ));
    }

    /// The wallet was encrypted to a new keystore at `path` and is unlocked as `address`.
    pub fn saved(&mut self, address: Address, path: &Path) {
        self.setup.discard();
        self.unlocked(Ok(address));
        self.notice = Some(Notice::persistent(
            NoticeKind::Success,
            format!(
                "saved the keystore for {} to {}",
                address.to_checksum(None),
                path.display()
            ),
        ));
    }

    /// The wallet was encrypted to a new keystore at `path` and is unlocked as `address`, but
    /// the config file at `config` could not name it, for `reason`.
    pub fn unrecorded(&mut self, address: Address, path: &Path, config: &Path, reason: &str) {
        self.saved(address, path);
        self.notice = Some(Notice::persistent(
            NoticeKind::Warn,
            format!(
                "saved your wallet {} to {}, but could not record it in {}: {reason}. start with --keystore {} next time.",
                address.to_checksum(None),
                path.display(),
                config.display(),
                path.display()
            ),
        ));
    }

    /// A keystore for `address` was already at `path`: it is kept, and unlocked as any other.
    pub fn kept(&mut self, address: Address, path: &Path) {
        self.setup.discard();
        self.keystore = Some(path.to_owned());
        self.unlock_origin = UnlockOrigin::Kept;
        self.unlock_error = None;
        self.screen = Screen::Unlock;
        self.notice = Some(Notice::persistent(
            NoticeKind::Warn,
            format!(
                "a keystore for {} is already at {} and was not overwritten; enter its password",
                address.to_checksum(None),
                path.display()
            ),
        ));
    }

    /// The wallet could not be saved; setup starts over from the menu.
    pub fn save_failed(&mut self, reason: &str) {
        self.setup.discard();
        self.setup.error = Some(format!("cannot save the keystore: {reason}"));
        self.screen = Screen::Menu;
    }

    /// The confirmed phrase or imported key, to save while [`Setup::saving`].
    pub fn take_secret(&mut self) -> Option<Secret> {
        self.setup.secret.take()
    }

    /// The node's start-up progress, observed at `now`.
    pub fn startup(&mut self, startup: Startup, now: Instant) {
        match startup {
            Startup::Waiting {
                peers,
                state_peers,
                elapsed,
            } => {
                self.telemetry.peers = peers;
                self.telemetry.state_peers = state_peers;
                self.waiting = WaitCounts {
                    peers,
                    state_peers,
                    elapsed,
                };
            }
            Startup::FoundStatePeer => {
                self.telemetry.state_peers = self.telemetry.state_peers.max(1);
                self.telemetry.peers = self.telemetry.peers.max(self.telemetry.state_peers);
                self.excite(now);
            }
            Startup::Serving => {
                self.telemetry.state_peers = self.telemetry.state_peers.max(1);
                self.telemetry.peers = self.telemetry.peers.max(self.telemetry.state_peers);
                self.serving = true;
                self.excite(now);
                self.leave_excited(now);
            }
        }
    }

    /// Shows Excited from Waiting, from `now`.
    fn excite(&mut self, now: Instant) {
        if self.screen == Screen::Waiting {
            self.screen = Screen::Excited;
            self.excited_since = Some(now);
        }
    }

    /// Moves from Excited to the form once serving and Excited was up for [`EXCITED_FOR`].
    fn leave_excited(&mut self, now: Instant) {
        if self.screen == Screen::Excited
            && self.serving
            && self
                .excited_since
                .is_some_and(|since| now.saturating_duration_since(since) >= EXCITED_FOR)
        {
            self.screen = self.form_screen();
        }
    }

    /// The node's head and state peer count, read each tick once serving.
    #[cfg(test)]
    pub fn health(&mut self, head: u64, state_peers: usize) {
        self.health_at(head, state_peers, state_peers, Instant::now());
    }

    /// [`App::health`] observed at `now`, updating [`App::telemetry`] and flushing quote/ENS
    /// refreshes on head advance or recovery from Paused.
    pub fn health_at(&mut self, head: u64, peers: usize, state_peers: usize, now: Instant) {
        let head_advanced = head > self.telemetry.head;
        if head_advanced {
            if let Some(sending) = self
                .sending
                .as_mut()
                .filter(|s| s.state == SendState::Pending)
            {
                sending.pending_heads += head - self.telemetry.head;
            }
            self.telemetry.head = head;
        }
        let previous_screen = self.screen;
        self.telemetry.peers = peers;
        self.telemetry.state_peers = state_peers;
        match self.screen {
            Screen::Review if state_peers == 0 => {
                self.review = None;
                self.screen = Screen::Paused;
            }
            Screen::Ready | Screen::Watching | Screen::Paused => {
                self.screen = self.form_screen();
                if self.screen != Screen::Ready && matches!(self.overlay, Overlay::TokenPicker(_)) {
                    self.overlay = Overlay::None;
                }
            }
            Screen::Menu
            | Screen::Backup
            | Screen::Confirm
            | Screen::Import
            | Screen::Existing
            | Screen::Password
            | Screen::WatchAddress
            | Screen::Unlock
            | Screen::Waiting
            | Screen::Excited
            | Screen::Review
            | Screen::Sending => {}
        }
        if self.screen == Screen::Ready && (head_advanced || previous_screen != Screen::Ready) {
            self.sync_resolve(now, Duration::ZERO);
            self.sync_quote(now, Duration::ZERO);
        }
    }

    /// The form, or the watched balances without a wallet, when a state peer is connected,
    /// else Paused.
    const fn form_screen(&self) -> Screen {
        if self.telemetry.state_peers == 0 {
            Screen::Paused
        } else if self.sender.is_some() {
            Screen::Ready
        } else {
            Screen::Watching
        }
    }

    /// The sender's balances at a new snapshot.
    #[cfg(test)]
    pub fn balances(&mut self, balances: Balances) {
        self.balances_at(balances, Instant::now());
    }

    /// [`App::balances`] observed at `now`, keeping [`App::quote`] in sync with balance bounds.
    pub fn balances_at(&mut self, balances: Balances, now: Instant) {
        self.balances = balances;
        if self.screen == Screen::Ready {
            self.sync_quote(now, Duration::ZERO);
        }
    }

    /// The node holds `held` of its `total` pinned keys, which are complete once `seeded`.
    pub const fn pinned(&mut self, held: usize, total: usize, seeded: bool) {
        self.telemetry.pinned_held = held;
        self.telemetry.pinned_total = total;
        self.telemetry.seeded = seeded;
    }

    /// Whether to refresh the balances at `head` with `pinned_held` pinned keys held,
    /// marking it asked: when either changed since the last refresh, or while some ETH
    /// balance shown is unproven. Never while a refresh is outstanding.
    pub fn balances_request(&mut self, head: u64, pinned_held: usize) -> bool {
        let at = (head, pinned_held);
        let proven = match self.sender {
            Some(_) => self.balances.eth.is_some(),
            None => self
                .watched
                .iter()
                .all(|(_, balances)| balances.eth.is_some()),
        };
        if self.refreshing || self.balances_asked == Some(at) && proven {
            return false;
        }
        self.balances_asked = Some(at);
        self.refreshing = true;
        true
    }

    /// A refresh finished, with the balances of every address the snapshot holds. An
    /// address it does not hold keeps its last balances.
    #[cfg(test)]
    pub fn refreshed(&mut self, balances: Vec<(Address, Balances)>) {
        self.refreshed_at(balances, Instant::now());
    }

    /// [`App::refreshed`] observed at `now`.
    pub fn refreshed_at(&mut self, balances: Vec<(Address, Balances)>, now: Instant) {
        self.refreshing = false;
        for (address, balances) in balances {
            if self.sender == Some(address) {
                self.balances_at(balances.clone(), now);
            }
            if let Some((_, watched)) = self.watched.iter_mut().find(|(at, _)| *at == address) {
                *watched = balances;
            }
        }
    }

    /// Allocates the next generation id for fee quotes.
    fn next_quote_id(&mut self) -> QuoteId {
        self.last_quote = QuoteId(self.last_quote.0 + 1);
        self.last_quote
    }

    /// Allocates the next generation id for ENS resolution.
    fn next_resolve_id(&mut self) -> ResolveId {
        self.last_resolve = ResolveId(self.last_resolve.0 + 1);
        self.last_resolve
    }

    /// Synchronizes [`App::quote`] with the form's current [`App::valid_quote`].
    ///
    /// Transitions immediately to [`QuoteState::Idle`] when the form does not produce a valid
    /// quote, preserves `previous` when refreshing the same quote across heads, and schedules
    /// [`QuoteState::Debouncing`] with `delay` otherwise.
    fn sync_quote(&mut self, now: Instant, delay: Duration) {
        let Some(quote) = self.valid_quote() else {
            self.quote = QuoteState::Idle;
            return;
        };
        if self.screen != Screen::Ready {
            return;
        }
        let current = std::mem::take(&mut self.quote);
        self.quote = match current {
            QuoteState::Ready {
                id,
                quote: same,
                head,
                result,
            } if same == quote => {
                if head == self.telemetry.head {
                    QuoteState::Ready {
                        id,
                        quote: same,
                        head,
                        result,
                    }
                } else {
                    QuoteState::Debouncing {
                        quote,
                        due: now + delay,
                        previous: Some(result),
                    }
                }
            }
            QuoteState::InFlight {
                id,
                quote: same,
                head,
                previous,
            } if same == quote => {
                if head == self.telemetry.head {
                    QuoteState::InFlight {
                        id,
                        quote: same,
                        head,
                        previous,
                    }
                } else {
                    QuoteState::Debouncing {
                        quote,
                        due: now + delay,
                        previous,
                    }
                }
            }
            QuoteState::Debouncing {
                quote: same,
                due,
                previous,
            } if same == quote => QuoteState::Debouncing {
                quote,
                due: if delay.is_zero() {
                    due.min(now)
                } else {
                    now + delay
                },
                previous,
            },
            QuoteState::Idle
            | QuoteState::Debouncing { .. }
            | QuoteState::InFlight { .. }
            | QuoteState::Ready { .. } => QuoteState::Debouncing {
                quote,
                due: now + delay,
                previous: None,
            },
        };
    }

    /// Synchronizes [`App::resolve`] with the recipient field's current ENS name.
    fn sync_resolve(&mut self, now: Instant, delay: Duration) {
        let Ok(Recipient::Name(name)) = parse_recipient(self.form.to.as_str()) else {
            self.resolve = ResolveState::Idle;
            return;
        };
        if self.screen != Screen::Ready {
            return;
        }
        if self.ens_resolver.is_none() {
            self.resolve = ResolveState::Failed {
                name,
                head: self.telemetry.head,
                reason: self.ens_unavailable(),
            };
            return;
        }
        let current = std::mem::take(&mut self.resolve);
        self.resolve = match current {
            ResolveState::Resolved {
                name: same,
                address,
            } if same == name => ResolveState::Resolved {
                name: same,
                address,
            },
            ResolveState::InFlight {
                id,
                name: same,
                head,
            } if same == name => ResolveState::InFlight {
                id,
                name: same,
                head,
            },
            ResolveState::Failed {
                name: same,
                head,
                reason,
            } if same == name && head == self.telemetry.head => ResolveState::Failed {
                name: same,
                head,
                reason,
            },
            ResolveState::Debouncing { name: same, due } if same == name => {
                ResolveState::Debouncing {
                    name: same,
                    due: if delay.is_zero() {
                        due.min(now)
                    } else {
                        now + delay
                    },
                }
            }
            ResolveState::Idle
            | ResolveState::Debouncing { .. }
            | ResolveState::InFlight { .. }
            | ResolveState::Resolved { .. }
            | ResolveState::Failed { .. } => ResolveState::Debouncing {
                name,
                due: now + delay,
            },
        };
    }

    /// Whether the fee row should render `estimating...` (a valid quote is debouncing or in
    /// flight with no prior answer to hold steady).
    pub fn is_estimating(&self) -> bool {
        matches!(
            self.quote,
            QuoteState::Debouncing { previous: None, .. }
                | QuoteState::InFlight { previous: None, .. }
        )
    }

    /// The quote to ask at `now` when the debounce window has elapsed or the head advanced,
    /// marking it in flight under a fresh [`QuoteId`]. Only while the form is up.
    pub fn estimate_request(&mut self, now: Instant) -> Option<(QuoteId, Quote)> {
        if self.screen != Screen::Ready {
            return None;
        }
        let Some(quote) = self.valid_quote() else {
            self.quote = QuoteState::Idle;
            return None;
        };
        match &self.quote {
            QuoteState::Debouncing {
                quote: same, due, ..
            } if *same == quote && now < *due => return None,
            QuoteState::InFlight {
                quote: same, head, ..
            }
            | QuoteState::Ready {
                quote: same, head, ..
            } if *same == quote && *head == self.telemetry.head => return None,
            QuoteState::Idle
            | QuoteState::Debouncing { .. }
            | QuoteState::InFlight { .. }
            | QuoteState::Ready { .. } => {}
        }
        let previous = match std::mem::take(&mut self.quote) {
            QuoteState::Debouncing {
                quote: same,
                previous,
                ..
            }
            | QuoteState::InFlight {
                quote: same,
                previous,
                ..
            } if same == quote => previous,
            QuoteState::Ready {
                quote: same,
                result,
                ..
            } if same == quote => Some(result),
            QuoteState::Idle
            | QuoteState::Debouncing { .. }
            | QuoteState::InFlight { .. }
            | QuoteState::Ready { .. } => None,
        };
        let id = self.next_quote_id();
        self.quote = QuoteState::InFlight {
            id,
            quote,
            head: self.telemetry.head,
            previous,
        };
        Some((id, quote))
    }

    /// The quote asked under `id` answered; stale ids are ignored without disturbing the
    /// active request.
    pub fn estimated(&mut self, id: QuoteId, result: Result<Quoted, String>) {
        let QuoteState::InFlight {
            id: current,
            quote,
            head,
            ..
        } = &self.quote
        else {
            return;
        };
        if *current != id {
            return;
        }
        self.quote = QuoteState::Ready {
            id,
            quote: *quote,
            head: *head,
            result,
        };
        self.form.fee_error = None;
    }

    /// The name in the recipient field to resolve at `now`, marking it in flight under a
    /// fresh [`ResolveId`] once its debounce window elapses. Only while the form is up.
    pub fn resolve_request(&mut self, now: Instant) -> Option<(ResolveId, EnsName)> {
        let Ok(Recipient::Name(name)) = parse_recipient(self.form.to.as_str()) else {
            self.resolve = ResolveState::Idle;
            return None;
        };
        if self.screen != Screen::Ready {
            return None;
        }
        if self.ens_resolver.is_none() {
            self.resolve = ResolveState::Failed {
                name,
                head: self.telemetry.head,
                reason: self.ens_unavailable(),
            };
            return None;
        }
        match &self.resolve {
            ResolveState::Debouncing { name: same, due } if *same == name && now < *due => {
                return None;
            }
            ResolveState::InFlight { name: same, .. }
            | ResolveState::Resolved { name: same, .. }
                if *same == name =>
            {
                return None;
            }
            ResolveState::Failed {
                name: same, head, ..
            } if *same == name && *head == self.telemetry.head => return None,
            ResolveState::Idle
            | ResolveState::Debouncing { .. }
            | ResolveState::InFlight { .. }
            | ResolveState::Resolved { .. }
            | ResolveState::Failed { .. } => {}
        }
        let id = self.next_resolve_id();
        self.resolve = ResolveState::InFlight {
            id,
            name: name.clone(),
            head: self.telemetry.head,
        };
        Some((id, name))
    }

    /// The node answered resolution `id` at `now`; applied only while it matches the active
    /// in-flight request and the recipient field still holds its name.
    pub fn resolved(&mut self, id: ResolveId, result: Result<Address, String>, now: Instant) {
        let ResolveState::InFlight {
            id: current,
            name,
            head,
        } = &self.resolve
        else {
            return;
        };
        if *current != id {
            return;
        }
        let (name, head) = (name.clone(), *head);
        if !matches!(parse_recipient(self.form.to.as_str()), Ok(Recipient::Name(typed)) if typed == name)
        {
            self.resolve = ResolveState::Idle;
            self.sync_quote(now, Duration::ZERO);
            return;
        }
        self.resolve = match result {
            Ok(address) => ResolveState::Resolved { name, address },
            Err(reason) => ResolveState::Failed { name, head, reason },
        };
        self.form.to_error = None;
        self.sync_quote(now, Duration::ZERO);
    }

    /// The resolution state for the name currently in the recipient field.
    pub fn resolution(&self) -> &ResolveState {
        let Ok(Recipient::Name(name)) = parse_recipient(self.form.to.as_str()) else {
            return &ResolveState::Idle;
        };
        match &self.resolve {
            ResolveState::Debouncing { name: same, .. }
            | ResolveState::InFlight { name: same, .. }
            | ResolveState::Resolved { name: same, .. }
            | ResolveState::Failed { name: same, .. }
                if *same == name =>
            {
                &self.resolve
            }
            ResolveState::Idle
            | ResolveState::Debouncing { .. }
            | ResolveState::InFlight { .. }
            | ResolveState::Resolved { .. }
            | ResolveState::Failed { .. } => &ResolveState::Idle,
        }
    }

    /// Why an ENS name cannot be resolved on this network.
    fn ens_unavailable(&self) -> String {
        format!("ENS is not deployed on {}", self.network)
    }

    /// The address the recipient field sends to, with the reason there is none yet.
    fn recipient(&self) -> Result<Address, String> {
        match parse_recipient(self.form.to.as_str())? {
            Recipient::Address(address) => Ok(address),
            Recipient::Name(name) => {
                if self.ens_resolver.is_none() {
                    return Err(self.ens_unavailable());
                }
                match self.resolution() {
                    ResolveState::Resolved { address, .. } => Ok(*address),
                    ResolveState::Failed { reason, .. } => Err(reason.clone()),
                    ResolveState::Idle
                    | ResolveState::Debouncing { .. }
                    | ResolveState::InFlight { .. } => {
                        Err(format!("waiting for {name} to resolve"))
                    }
                }
            }
        }
    }

    /// The node answered the submission.
    #[cfg(test)]
    pub fn sent(&mut self, result: Result<TxHash, String>) {
        self.sent_at(result, Instant::now());
    }

    /// [`App::sent`] observed at `now`, emitting a background toast if rejected off-screen.
    pub fn sent_at(&mut self, result: Result<TxHash, String>, now: Instant) {
        let Some(sending) = self.sending.as_mut() else {
            return;
        };
        let was_in_flight = sending.in_flight();
        match result {
            Ok(hash) => {
                sending.hash = Some(hash);
                sending.state = SendState::Pending;
            }
            Err(reason) => sending.state = SendState::Rejected(reason),
        }
        self.settle_quit_warning();
        if was_in_flight {
            self.notify_settled_in_background(now);
        }
    }

    /// The node's view of the sent transfer.
    #[cfg(test)]
    pub fn tracked(&mut self, tracked: Tracked) {
        self.tracked_at(tracked, Instant::now());
    }

    /// [`App::tracked`] observed at `now`, emitting a single expiring toast when a transfer
    /// settles while the user is on another screen.
    pub fn tracked_at(&mut self, tracked: Tracked, now: Instant) {
        let Some(sending) = self.sending.as_mut().filter(|s| s.hash.is_some()) else {
            return;
        };
        let was_in_flight = sending.in_flight();
        sending.state = match tracked {
            Tracked::Pending => SendState::Pending,
            Tracked::Included => SendState::Included,
            Tracked::Receipt { success: true } => SendState::Succeeded,
            Tracked::Receipt { success: false } => SendState::Failed,
            Tracked::Dropped => SendState::Dropped,
        };
        self.settle_quit_warning();
        if was_in_flight {
            self.notify_settled_in_background(now);
        }
    }

    /// Emits a 3 s toast when the tracked transfer just settled while off [`Screen::Sending`].
    fn notify_settled_in_background(&mut self, now: Instant) {
        if self.screen == Screen::Sending {
            return;
        }
        let Some(sending) = &self.sending else {
            return;
        };
        let (kind, text) = match &sending.state {
            SendState::Succeeded => (
                NoticeKind::Success,
                format!(
                    "transfer verified: {} · press t to view",
                    show(sending.draft.amount, sending.draft.asset)
                ),
            ),
            SendState::Failed => (
                NoticeKind::Error,
                format!(
                    "transfer reverted: {} failed · press t to view",
                    show(sending.draft.amount, sending.draft.asset)
                ),
            ),
            SendState::Dropped => (
                NoticeKind::Warn,
                "transfer replaced or dropped · press t to view".to_owned(),
            ),
            SendState::Rejected(reason) => (
                NoticeKind::Error,
                format!("transfer not sent: {reason} · press t to view"),
            ),
            SendState::Signing | SendState::Pending | SendState::Included => return,
        };
        self.notice = Some(Notice::toast(kind, text, now));
    }

    /// Drops the quit warning once no transfer is in flight.
    fn settle_quit_warning(&mut self) {
        if self.sending.as_ref().is_some_and(Sending::in_flight) {
            return;
        }
        self.quit_armed = false;
        if self
            .notice
            .as_ref()
            .is_some_and(|notice| notice.text == QUIT_WARNING)
        {
            self.notice = None;
        }
    }

    /// The hash to track, while the transfer has no verified receipt.
    pub fn tracking(&self) -> Option<TxHash> {
        self.sending
            .as_ref()
            .filter(|s| matches!(s.state, SendState::Pending | SendState::Included))
            .and_then(|s| s.hash)
    }

    /// ETH, then each held registry token: the choices for the token field.
    pub fn assets(&self) -> Vec<Asset> {
        std::iter::once(Asset::Eth)
            .chain(
                self.balances
                    .tokens
                    .iter()
                    .map(|(token, _)| Asset::Token(*token)),
            )
            .collect()
    }

    /// The sender's balance of `asset`; zero for a token it no longer holds.
    pub fn balance(&self, asset: Asset) -> Option<U256> {
        match asset {
            Asset::Eth => self.balances.eth,
            Asset::Token(token) => Some(
                self.balances
                    .tokens
                    .iter()
                    .find(|(held, _)| *held == token)
                    .map_or(U256::ZERO, |(_, amount)| *amount),
            ),
        }
    }

    /// The answer for the form's current quote, preserving the prior head's answer while
    /// refreshing across heads.
    pub fn quoted(&self) -> Option<&Result<Quoted, String>> {
        let quote = self.valid_quote()?;
        match &self.quote {
            QuoteState::Ready {
                quote: same,
                result,
                ..
            } if *same == quote => Some(result),
            QuoteState::Debouncing {
                quote: same,
                previous,
                ..
            }
            | QuoteState::InFlight {
                quote: same,
                previous,
                ..
            } if *same == quote => previous.as_ref(),
            QuoteState::Idle
            | QuoteState::Debouncing { .. }
            | QuoteState::InFlight { .. }
            | QuoteState::Ready { .. } => None,
        }
    }

    /// The fee answered for the form's current quote.
    pub fn fee(&self) -> Option<Result<&Fee, &String>> {
        self.quoted()
            .map(|quoted| quoted.as_ref().map(|quoted| &quoted.fee))
    }

    /// A warning about the recipient that does not stop the transfer.
    pub fn to_warning(&self) -> Option<String> {
        let Asset::Token(token) = self.form.asset else {
            return None;
        };
        let to = self.recipient().ok()?;
        (to == token.address).then(|| {
            format!(
                "this is the {} contract itself; tokens sent to it are usually lost",
                token.symbol
            )
        })
    }

    /// Handles one key press.
    #[cfg(test)]
    pub fn key(&mut self, key: KeyEvent) -> Option<Action> {
        self.key_at(key, Instant::now())
    }

    /// Handles one key press at `now`, scheduling or flushing debounce windows accordingly.
    pub fn key_at(&mut self, key: KeyEvent, now: Instant) -> Option<Action> {
        let ctrl_c =
            key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c');
        let tab = key.code == KeyCode::Tab;
        let key = Key::of(key);
        if self.screen == Screen::Unlock {
            return self.unlock_key(key, ctrl_c, tab);
        }
        if self.screen.is_setup() {
            return self.setup_key(key, ctrl_c);
        }
        let picking = matches!(self.overlay, Overlay::TokenPicker(_));
        let typing = self.typing_recipient();
        if ctrl_c || (!picking && !typing && key == Some(Key::Char('q'))) {
            return self.quit();
        }
        self.quit_armed = false;
        let key = key?;
        if key == Key::F1 {
            if matches!(self.overlay, Overlay::Help { .. }) {
                self.overlay = Overlay::None;
            } else {
                self.open_overlay(Overlay::Help { scroll: 0 });
            }
            return None;
        }
        if key == Key::CtrlL {
            self.toggle_logs();
            return None;
        }
        match self.overlay {
            Overlay::TokenPicker(_) => {
                self.picker_key(key, now);
                return None;
            }
            Overlay::Help { .. } => {
                self.help_key(key);
                return None;
            }
            Overlay::Receive(_) => {
                self.receive_key(key, now);
                return None;
            }
            Overlay::History(_) => {
                self.history_overlay_key(key, now);
                return None;
            }
            Overlay::None => {}
        }
        if self.log_drawer.is_focused() {
            self.log_drawer_key(key);
            return None;
        }
        if !typing {
            match key {
                Key::Char('l') => {
                    self.toggle_logs();
                    return None;
                }
                Key::Char('L') => {
                    self.log_drawer = match self.log_drawer {
                        LogDrawer::Closed => LogDrawer::Open {
                            offset_from_bottom: 0,
                            focused: true,
                        },
                        LogDrawer::Open {
                            offset_from_bottom,
                            focused,
                        } => LogDrawer::Open {
                            offset_from_bottom,
                            focused: !focused,
                        },
                    };
                    return None;
                }
                Key::Char('?') => {
                    self.open_overlay(Overlay::Help { scroll: 0 });
                    return None;
                }
                Key::Char('r')
                    if matches!(
                        self.screen,
                        Screen::Ready | Screen::Watching | Screen::Paused | Screen::Sending
                    ) =>
                {
                    if let Some((account, ens_name)) = self.active_account() {
                        self.open_overlay(Overlay::Receive(ReceiveModal {
                            account,
                            ens_name,
                            selected: 0,
                        }));
                    }
                    return None;
                }
                Key::Char('h') if self.history_key() => {
                    if let Some(cache) = &mut self.history {
                        cache.selected = 0;
                        cache.asked = None;
                    }
                    self.open_overlay(Overlay::History(HistoryView::List));
                    return None;
                }
                Key::Char('c') => {
                    if self.copy_context(now) {
                        return None;
                    }
                }
                Key::Char('e') if self.screen == Screen::Sending => {
                    if let Some(sending) = &self.sending
                        && matches!(sending.state, SendState::Succeeded | SendState::Failed)
                        && let Some(hash) = sending.hash
                    {
                        self.copy(self.explorer.tx_url(hash), "explorer URL", now);
                        return None;
                    }
                }
                Key::Char('t')
                    if self.sending.is_some()
                        && matches!(
                            self.screen,
                            Screen::Ready | Screen::Watching | Screen::Paused
                        ) =>
                {
                    self.screen = Screen::Sending;
                    return None;
                }
                Key::Char(_)
                | Key::Backspace
                | Key::Delete
                | Key::EraseWord
                | Key::EraseAll
                | Key::KillToEnd
                | Key::Enter
                | Key::Esc
                | Key::Up
                | Key::Down
                | Key::PageUp
                | Key::PageDown
                | Key::Left
                | Key::Right
                | Key::WordLeft
                | Key::WordRight
                | Key::Home
                | Key::End
                | Key::F1
                | Key::CtrlL => {}
            }
        }
        if key == Key::Esc && self.can_dismiss_notice() && self.notice.is_some() {
            self.notice = None;
            return None;
        }
        match self.screen {
            Screen::Ready => {
                self.form_key(key, now);
                None
            }
            Screen::Review => self.review_key(key, now),
            Screen::Sending => {
                self.sending_key(key);
                None
            }
            Screen::Watching => {
                self.watching_key(key);
                None
            }
            Screen::Menu
            | Screen::Backup
            | Screen::Confirm
            | Screen::Import
            | Screen::Existing
            | Screen::Password
            | Screen::WatchAddress
            | Screen::Unlock
            | Screen::Waiting
            | Screen::Excited
            | Screen::Paused => None,
        }
    }

    /// Contextual `c` copy shortcut when no overlay is open. Returns whether anything copied.
    fn copy_context(&mut self, now: Instant) -> bool {
        match self.screen {
            Screen::Ready | Screen::Watching | Screen::Paused => {
                let Some((account, _)) = self.active_account() else {
                    return false;
                };
                self.copy(account.to_checksum(None), "address", now);
                true
            }
            Screen::Sending => {
                let Some(hash) = self.sending.as_ref().and_then(|s| s.hash) else {
                    return false;
                };
                self.copy(hash.to_string(), "tx hash", now);
                true
            }
            Screen::Menu
            | Screen::Backup
            | Screen::Confirm
            | Screen::Import
            | Screen::Existing
            | Screen::Password
            | Screen::WatchAddress
            | Screen::Unlock
            | Screen::Waiting
            | Screen::Excited
            | Screen::Review => false,
        }
    }

    /// Keys while [`Overlay::Help`] is open.
    fn help_key(&mut self, key: Key) {
        let end = self.help_end;
        let Overlay::Help { scroll } = &mut self.overlay else {
            return;
        };
        match key {
            Key::Char('?') | Key::Esc => self.overlay = Overlay::None,
            Key::Char('l') => self.toggle_logs(),
            Key::Up | Key::Char('k') => *scroll = (*scroll).min(end).saturating_sub(1),
            Key::Down | Key::Char('j') => *scroll = (*scroll).saturating_add(1).min(end),
            Key::PageUp => *scroll = (*scroll).min(end).saturating_sub(10),
            Key::PageDown => *scroll = (*scroll).saturating_add(10).min(end),
            Key::Home | Key::Char('g') => *scroll = 0,
            Key::End | Key::Char('G') => *scroll = end,
            Key::Char(_)
            | Key::Backspace
            | Key::Delete
            | Key::EraseWord
            | Key::EraseAll
            | Key::KillToEnd
            | Key::Enter
            | Key::Left
            | Key::Right
            | Key::WordLeft
            | Key::WordRight
            | Key::F1
            | Key::CtrlL => {}
        }
    }

    /// Keys while [`Overlay::Receive`] is open.
    fn receive_key(&mut self, key: Key, now: Instant) {
        let rpc_url = self.telemetry.rpc_url.clone();
        let Overlay::Receive(modal) = &mut self.overlay else {
            return;
        };
        let items = modal.items(rpc_url.as_deref());
        let copy_item = |item: ReceiveItem,
                         account: Address,
                         ens: Option<String>,
                         rpc: Option<String>|
         -> Option<(String, &'static str)> {
            match item {
                ReceiveItem::Address => Some((account.to_checksum(None), "address")),
                ReceiveItem::Rpc => rpc.map(|url| (url, "RPC URL")),
                ReceiveItem::Ens => ens.map(|name| (name, "ENS name")),
            }
        };
        let (account, ens_name, selected) = (modal.account, modal.ens_name.clone(), modal.selected);
        match key {
            Key::Char('r') | Key::Esc => self.overlay = Overlay::None,
            Key::Char('l') => self.toggle_logs(),
            Key::Char('?') => self.open_overlay(Overlay::Help { scroll: 0 }),
            Key::Up | Key::Char('k') => {
                modal.selected = modal.selected.saturating_sub(1);
            }
            Key::Down | Key::Char('j') => {
                modal.selected = (modal.selected + 1).min(items.len().saturating_sub(1));
            }
            Key::Home | Key::Char('g') => modal.selected = 0,
            Key::End | Key::Char('G') => modal.selected = items.len().saturating_sub(1),
            Key::Char('1' | 'c') => {
                if let Some((text, label)) =
                    copy_item(ReceiveItem::Address, account, ens_name, rpc_url)
                {
                    self.copy(text, label, now);
                }
            }
            Key::Char('2' | 'u') => {
                if let Some((text, label)) = copy_item(ReceiveItem::Rpc, account, ens_name, rpc_url)
                {
                    self.copy(text, label, now);
                }
            }
            Key::Char('3') => {
                if let Some((text, label)) = copy_item(ReceiveItem::Ens, account, ens_name, rpc_url)
                {
                    self.copy(text, label, now);
                }
            }
            Key::Enter => {
                if let Some(&item) = items.get(selected.min(items.len().saturating_sub(1)))
                    && let Some((text, label)) = copy_item(item, account, ens_name, rpc_url)
                {
                    self.copy(text, label, now);
                }
            }
            Key::Char(_)
            | Key::Backspace
            | Key::Delete
            | Key::EraseWord
            | Key::EraseAll
            | Key::KillToEnd
            | Key::PageUp
            | Key::PageDown
            | Key::Left
            | Key::Right
            | Key::WordLeft
            | Key::WordRight
            | Key::F1
            | Key::CtrlL => {}
        }
    }

    /// Keys while [`Overlay::History`] is open.
    fn history_overlay_key(&mut self, key: Key, now: Instant) {
        if key == Key::Char('l') {
            self.toggle_logs();
            return;
        }
        if key == Key::Char('?') {
            self.open_overlay(Overlay::Help { scroll: 0 });
            return;
        }
        let Overlay::History(view) = self.overlay else {
            return;
        };
        let account = self.history_account();
        match view {
            HistoryView::List => match key {
                Key::Char('h') | Key::Esc => self.overlay = Overlay::None,
                Key::Up | Key::Char('k') => {
                    if let Some(cache) = &mut self.history {
                        cache.selected = cache.selected.saturating_sub(1);
                    }
                }
                Key::Down | Key::Char('j') => {
                    if let Some(cache) = &mut self.history {
                        let loaded = cache.entries_of(account).len();
                        cache.selected = (cache.selected + 1).min(loaded.saturating_sub(1));
                    }
                }
                Key::PageUp => {
                    if let Some(cache) = &mut self.history {
                        cache.selected = cache.selected.saturating_sub(10);
                    }
                }
                Key::PageDown => {
                    if let Some(cache) = &mut self.history {
                        let loaded = cache.entries_of(account).len();
                        cache.selected = cache
                            .selected
                            .saturating_add(10)
                            .min(loaded.saturating_sub(1));
                    }
                }
                Key::Home | Key::Char('g') => {
                    if let Some(cache) = &mut self.history {
                        cache.selected = 0;
                    }
                }
                Key::End | Key::Char('G') => {
                    if let Some(cache) = &mut self.history {
                        let loaded = cache.entries_of(account).len();
                        cache.selected = loaded.saturating_sub(1);
                    }
                }
                Key::Enter => {
                    if self
                        .history
                        .as_ref()
                        .is_some_and(|cache| !cache.entries_of(account).is_empty())
                    {
                        self.overlay = Overlay::History(HistoryView::Detail { first: 0 });
                    }
                }
                Key::Char('c') => {
                    if let Some(hash) = self.selected_history_entry().and_then(|entry| entry.hash) {
                        self.copy(hash.to_string(), "tx hash", now);
                    }
                }
                Key::Char(_)
                | Key::Backspace
                | Key::Delete
                | Key::EraseWord
                | Key::EraseAll
                | Key::KillToEnd
                | Key::Left
                | Key::Right
                | Key::WordLeft
                | Key::WordRight
                | Key::F1
                | Key::CtrlL => {}
            },
            HistoryView::Detail { first } => {
                let end = self.detail_end;
                match key {
                    Key::Char('h') => self.overlay = Overlay::None,
                    Key::Esc | Key::Backspace => {
                        self.overlay = Overlay::History(HistoryView::List);
                    }
                    Key::Up | Key::Char('k') => {
                        self.overlay = Overlay::History(HistoryView::Detail {
                            first: first.min(end).saturating_sub(1),
                        });
                    }
                    Key::Down | Key::Char('j') => {
                        self.overlay = Overlay::History(HistoryView::Detail {
                            first: first.saturating_add(1).min(end),
                        });
                    }
                    Key::PageUp => {
                        self.overlay = Overlay::History(HistoryView::Detail {
                            first: first.min(end).saturating_sub(10),
                        });
                    }
                    Key::PageDown => {
                        self.overlay = Overlay::History(HistoryView::Detail {
                            first: first.saturating_add(10).min(end),
                        });
                    }
                    Key::Home | Key::Char('g') => {
                        self.overlay = Overlay::History(HistoryView::Detail { first: 0 });
                    }
                    Key::End | Key::Char('G') => {
                        self.overlay = Overlay::History(HistoryView::Detail { first: end });
                    }
                    Key::Char('c') => {
                        if let Some(hash) =
                            self.selected_history_entry().and_then(|entry| entry.hash)
                        {
                            self.copy(hash.to_string(), "tx hash", now);
                        }
                    }
                    Key::Char('e') => {
                        if let Some(hash) =
                            self.selected_history_entry().and_then(|entry| entry.hash)
                        {
                            self.copy(self.explorer.tx_url(hash), "explorer URL", now);
                        }
                    }
                    Key::Char('s') => {
                        if self.can_send_to_counterparty()
                            && let Some(addr) = self
                                .selected_history_entry()
                                .and_then(|entry| entry.counterparty)
                        {
                            self.form.to.set(addr.to_checksum(None));
                            self.form.amount_error = None;
                            self.form.to_error = None;
                            self.form.fee_error = None;
                            self.form.field = Field::Amount;
                            self.overlay = Overlay::None;
                            self.screen = self.form_screen();
                            if self.screen == Screen::Ready {
                                self.sync_resolve(now, Duration::ZERO);
                                self.sync_quote(now, Duration::ZERO);
                            }
                        }
                    }
                    Key::Char(_)
                    | Key::Delete
                    | Key::EraseWord
                    | Key::EraseAll
                    | Key::KillToEnd
                    | Key::Enter
                    | Key::Left
                    | Key::Right
                    | Key::WordLeft
                    | Key::WordRight
                    | Key::F1
                    | Key::CtrlL => {}
                }
            }
        }
    }

    /// Keys while the bottom [`LogDrawer`] has keyboard focus.
    fn log_drawer_key(&mut self, key: Key) {
        let end = self.log_end;
        match key {
            Key::Char('l') => self.log_drawer = LogDrawer::Closed,
            Key::Esc | Key::Char('L') => self.log_drawer.unfocus(),
            Key::Char('?') => self.open_overlay(Overlay::Help { scroll: 0 }),
            Key::Up | Key::Char('k') => {
                if let LogDrawer::Open {
                    offset_from_bottom, ..
                } = &mut self.log_drawer
                {
                    *offset_from_bottom = (*offset_from_bottom).min(end).saturating_add(1).min(end);
                }
            }
            Key::Down | Key::Char('j') => {
                if let LogDrawer::Open {
                    offset_from_bottom, ..
                } = &mut self.log_drawer
                {
                    *offset_from_bottom = (*offset_from_bottom).min(end).saturating_sub(1);
                }
            }
            Key::PageUp => {
                if let LogDrawer::Open {
                    offset_from_bottom, ..
                } = &mut self.log_drawer
                {
                    *offset_from_bottom =
                        (*offset_from_bottom).min(end).saturating_add(10).min(end);
                }
            }
            Key::PageDown => {
                if let LogDrawer::Open {
                    offset_from_bottom, ..
                } = &mut self.log_drawer
                {
                    *offset_from_bottom = (*offset_from_bottom).min(end).saturating_sub(10);
                }
            }
            Key::Home | Key::Char('g') => {
                if let LogDrawer::Open {
                    offset_from_bottom, ..
                } = &mut self.log_drawer
                {
                    *offset_from_bottom = end;
                }
            }
            Key::End | Key::Char('G') => {
                if let LogDrawer::Open {
                    offset_from_bottom, ..
                } = &mut self.log_drawer
                {
                    *offset_from_bottom = 0;
                }
            }
            Key::Char(_)
            | Key::Backspace
            | Key::Delete
            | Key::EraseWord
            | Key::EraseAll
            | Key::KillToEnd
            | Key::Enter
            | Key::Left
            | Key::Right
            | Key::WordLeft
            | Key::WordRight
            | Key::F1
            | Key::CtrlL => {}
        }
    }

    /// Handles bracketed paste text on the active text or secret input, flushing quotes and
    /// ENS resolution immediately.
    pub fn paste(&mut self, text: &str, now: Instant) {
        match self.screen {
            Screen::Unlock if !self.unlocking => {
                self.password.paste(text, false);
            }
            Screen::Confirm if !self.setup.saving => {
                self.setup.input.paste(text, false);
            }
            Screen::Import if !self.setup.saving => {
                self.setup.input.paste(text, true);
            }
            Screen::Existing if !self.setup.saving => {
                self.setup.path.paste(text, |_| true);
            }
            Screen::WatchAddress if !self.setup.saving => {
                self.setup.address.paste(text, |_| true);
            }
            Screen::Password if !self.setup.saving => match self.setup.entry {
                Entry::First => {
                    self.password.paste(text, false);
                }
                Entry::Again => {
                    self.setup.again.paste(text, false);
                }
            },
            Screen::Ready => {
                self.quit_armed = false;
                if matches!(
                    self.overlay,
                    Overlay::History(_) | Overlay::Receive(_) | Overlay::Help { .. }
                ) {
                    return;
                }
                if matches!(self.overlay, Overlay::TokenPicker(_)) {
                    let assets = self.assets();
                    if let Overlay::TokenPicker(picker) = &mut self.overlay
                        && picker.filter.paste(text, |_| true)
                        && let Some(&first) = picker.matches(&assets).first()
                    {
                        picker.highlighted = first;
                    }
                    return;
                }
                match self.form.field {
                    Field::Amount => {
                        if self.form.amount.paste(text, is_amount_char) {
                            self.form.amount_error = None;
                            self.sync_quote(now, Duration::ZERO);
                        }
                    }
                    Field::To => {
                        if self.form.to.paste(text, |_| true) {
                            self.form.to_error = None;
                            self.sync_resolve(now, Duration::ZERO);
                            self.sync_quote(now, Duration::ZERO);
                        }
                    }
                    Field::Token => {}
                }
            }
            Screen::Unlock
            | Screen::Menu
            | Screen::Backup
            | Screen::Confirm
            | Screen::Import
            | Screen::Existing
            | Screen::Password
            | Screen::WatchAddress
            | Screen::Waiting
            | Screen::Excited
            | Screen::Watching
            | Screen::Paused
            | Screen::Review
            | Screen::Sending => {}
        }
    }

    /// Moves the Watching selection cursor across the watched accounts.
    fn watching_key(&mut self, key: Key) {
        let last = self.watched.len().saturating_sub(1);
        match key {
            Key::Up | Key::Char('k') => self.watch_selected = self.watch_selected.saturating_sub(1),
            Key::Down | Key::Char('j') => self.watch_selected = (self.watch_selected + 1).min(last),
            Key::PageUp => self.watch_selected = self.watch_selected.saturating_sub(10),
            Key::PageDown => {
                self.watch_selected = self.watch_selected.saturating_add(10).min(last);
            }
            Key::Home | Key::Char('g') => self.watch_selected = 0,
            Key::End | Key::Char('G') => self.watch_selected = last,
            Key::Char(_)
            | Key::Backspace
            | Key::Delete
            | Key::EraseWord
            | Key::EraseAll
            | Key::KillToEnd
            | Key::Enter
            | Key::Esc
            | Key::Left
            | Key::Right
            | Key::WordLeft
            | Key::WordRight
            | Key::F1
            | Key::CtrlL => {}
        }
    }

    /// Whether the recipient field takes every typed character, `q`, `l` and `h` included.
    pub fn typing_recipient(&self) -> bool {
        self.screen == Screen::Ready
            && matches!(self.overlay, Overlay::None)
            && !self.log_drawer.is_focused()
            && self.form.field == Field::To
    }

    fn unlock_key(&mut self, key: Option<Key>, ctrl_c: bool, tab: bool) -> Option<Action> {
        if ctrl_c {
            self.password.clear();
            return Some(Action::Quit);
        }
        if self.unlocking {
            return None;
        }
        if key == Some(Key::Esc) {
            self.password.clear();
            self.unlock_error = None;
            match self.unlock_origin {
                UnlockOrigin::Direct => return Some(Action::Quit),
                UnlockOrigin::Existing => {
                    self.notice = None;
                    self.screen = Screen::Existing;
                    return None;
                }
                UnlockOrigin::Kept => {
                    self.notice = None;
                    self.screen = Screen::Menu;
                    return None;
                }
            }
        }
        if tab {
            return self.watch();
        }
        let key = key?;
        if key != Key::Enter {
            edit_secret(&mut self.password, key);
            return None;
        }
        if self.password.is_empty() {
            return None;
        }
        self.unlock_error = None;
        self.unlocking = true;
        Some(Action::Unlock)
    }

    fn setup_key(&mut self, key: Option<Key>, ctrl_c: bool) -> Option<Action> {
        if ctrl_c {
            self.setup.discard();
            self.password.clear();
            return Some(Action::Quit);
        }
        if self.setup.saving {
            return None;
        }
        if self.screen == Screen::Menu && key == Some(Key::Esc) {
            self.setup.discard();
            self.password.clear();
            return Some(Action::Quit);
        }
        let key = key?;
        if key == Key::Esc {
            self.setup.discard();
            self.password.clear();
            self.screen = if self.screen == Screen::WatchAddress {
                self.address_back
            } else {
                Screen::Menu
            };
            return None;
        }
        match self.screen {
            Screen::Menu => return self.menu_key(key),
            Screen::Backup if key == Key::Enter => {
                self.setup.asked = wallet::positions();
                self.setup.asking = 0;
                self.screen = Screen::Confirm;
            }
            Screen::Confirm => self.confirm_key(key),
            Screen::Import => self.import_key(key),
            Screen::Existing => return self.existing_key(key),
            Screen::Password => return self.password_key(key),
            Screen::WatchAddress => return self.watch_address_key(key),
            Screen::Backup
            | Screen::Unlock
            | Screen::Waiting
            | Screen::Excited
            | Screen::Ready
            | Screen::Watching
            | Screen::Paused
            | Screen::Review
            | Screen::Sending => {}
        }
        None
    }

    /// Leaves for watching without a wallet, wiping what was typed: the node starts if the
    /// run watches an address, else the prompt asks for one.
    fn watch(&mut self) -> Option<Action> {
        self.setup.discard();
        self.password.clear();
        self.unlock_error = None;
        self.notice = None;
        if self.watched.is_empty() {
            self.address_back = self.screen;
            self.screen = Screen::WatchAddress;
            return None;
        }
        self.screen = Screen::Waiting;
        Some(Action::Watch)
    }

    fn watch_address_key(&mut self, key: Key) -> Option<Action> {
        if key != Key::Enter {
            edit_text(&mut self.setup.address, key, |_| true);
            return None;
        }
        match parse_watched(self.setup.address.as_str()) {
            Ok(address) => {
                self.setup.discard();
                self.watched.push((address, Balances::default()));
                self.screen = Screen::Waiting;
                Some(Action::Record(address))
            }
            Err(reason) => {
                self.setup.error = Some(reason);
                None
            }
        }
    }

    fn menu_key(&mut self, key: Key) -> Option<Action> {
        let choices = Choice::ALL;
        let at = choices
            .iter()
            .position(|choice| *choice == self.setup.choice)
            .unwrap_or_default();
        match key {
            Key::Down => self.setup.choice = choices[(at + 1) % choices.len()],
            Key::Up => self.setup.choice = choices[(at + choices.len() - 1) % choices.len()],
            Key::Enter => {
                self.setup.error = None;
                self.screen = match self.setup.choice {
                    Choice::Create => {
                        self.setup.phrase = Some(wallet::generate());
                        Screen::Backup
                    }
                    Choice::Import => Screen::Import,
                    Choice::Existing => Screen::Existing,
                    Choice::Watch => return self.watch(),
                };
            }
            Key::Char(_)
            | Key::Backspace
            | Key::Delete
            | Key::EraseWord
            | Key::EraseAll
            | Key::KillToEnd
            | Key::Esc
            | Key::Left
            | Key::Right
            | Key::WordLeft
            | Key::WordRight
            | Key::Home
            | Key::End
            | Key::PageUp
            | Key::PageDown
            | Key::F1
            | Key::CtrlL => {}
        }
        None
    }

    fn confirm_key(&mut self, key: Key) {
        if key != Key::Enter {
            edit_secret(&mut self.setup.input, key);
            return;
        }
        let at = self.setup.asked[self.setup.asking];
        let right = self
            .setup
            .phrase
            .as_ref()
            .and_then(|phrase| phrase.split(' ').nth(at))
            .is_some_and(|word| word.eq_ignore_ascii_case(self.setup.input.as_str().trim()));
        self.setup.input.clear();
        if !right {
            self.setup.error = Some(format!(
                "that is not word {}; check what you wrote down",
                at + 1
            ));
            return;
        }
        self.setup.error = None;
        if self.setup.asking == 0 {
            self.setup.asking = 1;
            return;
        }
        self.setup.secret = self.setup.phrase.take().map(Secret::Phrase);
        self.password_screen();
    }

    fn import_key(&mut self, key: Key) {
        if key != Key::Enter {
            edit_secret(&mut self.setup.input, key);
            return;
        }
        let parsed = wallet::parse(self.setup.input.as_str());
        self.setup.input.clear();
        match parsed {
            Ok(secret) => {
                self.setup.secret = Some(secret);
                self.password_screen();
            }
            Err(err) => self.setup.error = Some(err.to_string()),
        }
    }

    fn existing_key(&mut self, key: Key) -> Option<Action> {
        if key != Key::Enter {
            edit_text(&mut self.setup.path, key, |_| true);
            return None;
        }
        match self.keystore_path() {
            Ok(path) => {
                self.setup.discard();
                self.keystore = Some(path.clone());
                self.unlock_origin = UnlockOrigin::Existing;
                self.unlock_error = None;
                self.screen = Screen::Unlock;
                Some(Action::Open(path))
            }
            Err(reason) => {
                self.setup.error = Some(reason);
                None
            }
        }
    }

    /// The typed keystore path, absolute or under `~/`, if a file is there.
    fn keystore_path(&self) -> Result<PathBuf, String> {
        let text = self.setup.path.as_str().trim();
        if text.is_empty() {
            return Err("enter the keystore's path".to_owned());
        }
        let path = match (text.strip_prefix("~/"), &self.setup.home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => PathBuf::from(text),
        };
        if !path.is_absolute() {
            return Err("enter an absolute path, or one starting with ~/".to_owned());
        }
        if !path.is_file() {
            return Err(format!("no file at {}", path.display()));
        }
        Ok(path)
    }

    fn password_screen(&mut self) {
        self.setup.error = None;
        self.setup.entry = Entry::First;
        self.screen = Screen::Password;
    }

    fn password_key(&mut self, key: Key) -> Option<Action> {
        match (key, self.setup.entry) {
            (Key::Down, Entry::First) => return self.password_key(Key::Enter),
            (Key::Up, Entry::Again) => {
                self.setup.again.clear();
                self.setup.entry = Entry::First;
                return None;
            }
            (Key::Enter, _) => {}
            (_, entry) => {
                let field = match entry {
                    Entry::First => &mut self.password,
                    Entry::Again => &mut self.setup.again,
                };
                edit_secret(field, key);
                return None;
            }
        }
        match self.setup.entry {
            Entry::First if self.password.as_str().chars().count() < PASSWORD_MIN_CHARS => {
                self.password.clear();
                self.setup.error = Some(format!(
                    "a password needs at least {PASSWORD_MIN_CHARS} characters"
                ));
            }
            Entry::First => {
                self.setup.error = None;
                self.setup.entry = Entry::Again;
            }
            Entry::Again => {
                let same = self.password.as_str() == self.setup.again.as_str();
                self.setup.again.clear();
                self.setup.entry = Entry::First;
                if !same {
                    self.password.clear();
                    self.setup.error =
                        Some("the passwords do not match; enter them again".to_owned());
                    return None;
                }
                self.setup.error = None;
                self.setup.saving = true;
                return Some(Action::Save);
            }
        }
        None
    }

    /// Copies the typed password into a fixed-capacity zeroizing buffer for keystore decryption
    /// or encryption, immediately wiping the input while keeping its backing allocation intact.
    pub fn take_password(&mut self) -> Zeroizing<String> {
        self.password.take_string()
    }

    /// Wipes the handed-out password buffer after decrypting or saving.
    pub fn return_password(&mut self, mut password: Zeroizing<String>) {
        password.zeroize();
    }

    fn quit(&mut self) -> Option<Action> {
        let in_flight = self.sending.as_ref().is_some_and(Sending::in_flight);
        if in_flight && !self.quit_armed {
            self.quit_armed = true;
            if matches!(self.overlay, Overlay::TokenPicker(_)) {
                self.overlay = Overlay::None;
            }
            self.notice = Some(Notice::persistent(NoticeKind::Warn, QUIT_WARNING));
            return None;
        }
        self.quote = QuoteState::Idle;
        self.resolve = ResolveState::Idle;
        Some(Action::Quit)
    }

    fn form_key(&mut self, key: Key, now: Instant) {
        const FIELDS: [Field; 3] = [Field::Token, Field::Amount, Field::To];
        let at = FIELDS
            .iter()
            .position(|field| *field == self.form.field)
            .unwrap_or_default();
        match key {
            Key::Down => self.form.field = FIELDS[(at + 1) % FIELDS.len()],
            Key::Up => self.form.field = FIELDS[(at + FIELDS.len() - 1) % FIELDS.len()],
            Key::Left | Key::Right if self.form.field == Field::Token => {
                let assets = self.assets();
                let at = assets
                    .iter()
                    .position(|asset| *asset == self.form.asset)
                    .unwrap_or_default();
                let step = if key == Key::Right {
                    1
                } else {
                    assets.len() - 1
                };
                self.form.choose(assets[(at + step) % assets.len()]);
                self.sync_quote(now, Duration::ZERO);
            }
            Key::Char(_)
            | Key::Backspace
            | Key::Delete
            | Key::EraseWord
            | Key::EraseAll
            | Key::KillToEnd
            | Key::Left
            | Key::Right
            | Key::WordLeft
            | Key::WordRight
            | Key::Home
            | Key::End => match self.form.field {
                Field::Amount => {
                    if edit_text(&mut self.form.amount, key, is_amount_char) {
                        self.form.amount_error = None;
                        self.sync_quote(now, QUOTE_DEBOUNCE);
                    }
                }
                Field::To => {
                    if edit_text(&mut self.form.to, key, |c| !c.is_control()) {
                        self.form.to_error = None;
                        self.sync_resolve(now, RESOLVE_DEBOUNCE);
                        self.sync_quote(now, QUOTE_DEBOUNCE);
                    }
                }
                Field::Token => {}
            },
            Key::Enter if self.form.field == Field::Token => {
                self.open_overlay(Overlay::TokenPicker(Picker {
                    filter: TextInput::new(),
                    highlighted: self.form.asset,
                }));
            }
            Key::Enter => self.submit_at(now),
            Key::Esc | Key::PageUp | Key::PageDown | Key::F1 | Key::CtrlL => {}
        }
    }

    /// A key while the token list is open: every printable character edits the filter.
    fn picker_key(&mut self, key: Key, now: Instant) {
        let assets = self.assets();
        let Overlay::TokenPicker(picker) = &mut self.overlay else {
            return;
        };
        let matches = picker.matches(&assets);
        let at = picker.position(&matches);
        let count = matches.len().max(1);
        match key {
            Key::Down | Key::Up => {
                let step = if key == Key::Down { 1 } else { count - 1 };
                if let Some(&asset) = matches.get((at + step) % count) {
                    picker.highlighted = asset;
                }
            }
            Key::Char(_)
            | Key::Backspace
            | Key::Delete
            | Key::EraseWord
            | Key::EraseAll
            | Key::KillToEnd
            | Key::Left
            | Key::Right
            | Key::WordLeft
            | Key::WordRight
            | Key::Home
            | Key::End => {
                if edit_text(&mut picker.filter, key, |_| true)
                    && let Some(&first) = picker.matches(&assets).first()
                {
                    picker.highlighted = first;
                }
            }
            Key::Enter => {
                if let Some(&asset) = matches.get(at) {
                    self.overlay = Overlay::None;
                    self.form.choose(asset);
                    self.form.field = Field::Amount;
                    self.sync_quote(now, Duration::ZERO);
                }
            }
            Key::Esc => self.overlay = Overlay::None,
            Key::PageUp | Key::PageDown | Key::F1 | Key::CtrlL => {}
        }
    }

    fn review_key(&mut self, key: Key, now: Instant) -> Option<Action> {
        match key {
            Key::Char('y' | 'Y') => {
                let review = self.review.take_if(|review| review.refused.is_none())?;
                self.sending = Some(Sending {
                    draft: review.draft,
                    hash: None,
                    state: SendState::Signing,
                    pending_heads: 0,
                });
                self.notice = None;
                self.screen = Screen::Sending;
                Some(Action::Send(review.draft, review.fee))
            }
            Key::Char('n' | 'N') | Key::Esc => {
                self.review = None;
                self.screen = self.form_screen();
                if self.screen == Screen::Ready {
                    self.sync_resolve(now, Duration::ZERO);
                    self.sync_quote(now, Duration::ZERO);
                }
                None
            }
            Key::Char(_)
            | Key::Backspace
            | Key::Delete
            | Key::EraseWord
            | Key::EraseAll
            | Key::KillToEnd
            | Key::Enter
            | Key::Up
            | Key::Down
            | Key::PageUp
            | Key::PageDown
            | Key::Left
            | Key::Right
            | Key::WordLeft
            | Key::WordRight
            | Key::Home
            | Key::End
            | Key::F1
            | Key::CtrlL => None,
        }
    }

    fn sending_key(&mut self, key: Key) {
        let Some(sending) = &self.sending else {
            return;
        };
        if !matches!(key, Key::Enter | Key::Esc) || sending.state == SendState::Signing {
            return;
        }
        if sending.state == SendState::Succeeded {
            self.form.amount.clear();
            self.form.to.clear();
            self.quote = QuoteState::Idle;
            self.resolve = ResolveState::Idle;
        }
        self.screen = self.form_screen();
    }

    /// Checks every field; on success shows Review with the quoted draft and fee. Flushes
    /// pending debounce timers immediately so Enter never waits for typing debounce.
    fn submit_at(&mut self, now: Instant) {
        self.sync_resolve(now, Duration::ZERO);
        self.sync_quote(now, Duration::ZERO);
        let to = self.recipient();
        let quoted = self.valid_quote().map(|_| match self.quoted() {
            Some(Ok(quoted)) => Ok(*quoted),
            Some(Err(reason)) => Err(reason.clone()),
            None => Err("waiting for the fee estimate".to_owned()),
        });
        let known_fee = quoted
            .as_ref()
            .and_then(|quoted| quoted.as_ref().ok())
            .map(|quoted| &quoted.fee);
        let amount = match self.amount() {
            Ok(Amount::Exact(amount)) => self.check_amount(amount, known_fee),
            Ok(Amount::Max) => self.check_max(known_fee),
            Err(reason) => Err(reason),
        };
        self.form.to_error = to.as_ref().err().cloned();
        self.form.fee_error = quoted
            .as_ref()
            .and_then(|quoted| quoted.as_ref().err().cloned());
        self.form.amount_error = amount.as_ref().err().cloned();
        let (Ok(_), Ok(()), Some(Ok(quoted))) = (to, amount, quoted) else {
            return;
        };
        let name = match parse_recipient(self.form.to.as_str()) {
            Ok(Recipient::Name(name)) => Some(name),
            Ok(Recipient::Address(_)) | Err(_) => None,
        };
        self.review = Some(Review {
            draft: quoted.draft,
            name,
            fee: quoted.fee,
            refused: (self.network == Network::Mainnet).then_some(MAINNET_REFUSED),
        });
        self.screen = Screen::Review;
    }

    /// The amount field parsed for the chosen asset.
    fn amount(&self) -> Result<Amount, String> {
        let text = self.form.amount.as_str().trim();
        if text.eq_ignore_ascii_case("max") {
            return Ok(Amount::Max);
        }
        let asset = self.form.asset;
        parse_units(text, asset.decimals())
            .map(Amount::Exact)
            .map_err(|err| match err {
                UnitsError::Empty => "enter an amount".to_owned(),
                UnitsError::Malformed => "not a decimal amount".to_owned(),
                UnitsError::Decimals => format!(
                    "{} has at most {} decimals",
                    asset.symbol(),
                    asset.decimals()
                ),
            })
    }

    /// Checks that the sender's ETH balance is proven and covers `fee` for an ERC-20 transfer.
    fn check_token_gas(&self, fee: &Fee) -> Result<(), String> {
        let eth = self
            .balances
            .eth
            .ok_or_else(|| "your ETH balance for gas is not proven yet".to_owned())?;
        if eth < fee.max_cost() {
            return Err(format!(
                "your ETH balance of {} does not cover the max fee {}",
                show(eth, Asset::Eth),
                show(fee.max_cost(), Asset::Eth)
            ));
        }
        Ok(())
    }

    /// An exact amount checked against the balance, for ETH against the balance less the
    /// max fee, and for tokens against the ETH balance covering the max fee.
    fn check_amount(&self, amount: U256, fee: Option<&Fee>) -> Result<(), String> {
        let asset = self.form.asset;
        if amount.is_zero() {
            return Err("the amount must be more than 0".to_owned());
        }
        let balance = self
            .balance(asset)
            .ok_or_else(|| "the balance is not proven yet".to_owned())?;
        if amount > balance {
            return Err(format!(
                "more than your balance of {}",
                show(balance, asset)
            ));
        }
        match (asset, fee) {
            (Asset::Eth, Some(fee)) if amount.saturating_add(fee.max_cost()) > balance => {
                Err(format!(
                    "the amount plus the max fee {} is more than your balance of {}",
                    show(fee.max_cost(), Asset::Eth),
                    show(balance, Asset::Eth)
                ))
            }
            (Asset::Token(_), Some(fee)) => self.check_token_gas(fee),
            (Asset::Eth | Asset::Token(_), Some(_) | None) => Ok(()),
        }
    }

    /// `max` needs a proven nonzero balance; for ERC-20 tokens, ETH must also cover `fee`.
    fn check_max(&self, fee: Option<&Fee>) -> Result<(), String> {
        let asset = self.form.asset;
        let balance = self
            .balance(asset)
            .ok_or_else(|| "the balance is not proven yet".to_owned())?;
        if balance.is_zero() {
            return Err(format!("you hold no {}", asset.symbol()));
        }
        match (asset, fee) {
            (Asset::Token(_), Some(fee)) => self.check_token_gas(fee),
            (Asset::Eth | Asset::Token(_), Some(_) | None) => Ok(()),
        }
    }

    /// The valid fee quote for the form's current inputs, or `None` when the recipient is
    /// empty/invalid/unresolved, the amount is empty/invalid/zero/over-balance, or the
    /// asset's balance is unproven.
    fn valid_quote(&self) -> Option<Quote> {
        let to = self.recipient().ok()?;
        let asset = self.form.asset;
        let balance = self.balance(asset)?;
        match (self.amount().ok()?, asset) {
            (Amount::Exact(amount), _) => {
                if amount.is_zero() || amount > balance {
                    return None;
                }
                Some(Quote::Exact(Draft { asset, to, amount }))
            }
            (Amount::Max, Asset::Eth) => {
                if balance.is_zero() {
                    return None;
                }
                Some(Quote::MaxEth { to, balance })
            }
            (Amount::Max, Asset::Token(_)) => {
                if balance.is_zero() {
                    return None;
                }
                Some(Quote::Exact(Draft {
                    asset,
                    to,
                    amount: balance,
                }))
            }
        }
    }
}

/// The keys the screens act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Char(char),
    Backspace,
    Delete,
    EraseWord,
    EraseAll,
    KillToEnd,
    Enter,
    Esc,
    Up,
    Down,
    PageUp,
    PageDown,
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
    F1,
    CtrlL,
}

impl Key {
    /// Maps a terminal key event into a TUI key, or `None` when ignored.
    ///
    /// Crossterm decodes the `^H` byte some terminals send for Backspace as `Ctrl+H`, and `AltGr`
    /// characters arrive as `Ctrl+Alt` so only `Ctrl`-without-`Alt` characters are ignored.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "crossterm has many keys the TUI ignores"
    )]
    const fn of(event: KeyEvent) -> Option<Self> {
        let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
        let alt = event.modifiers.contains(KeyModifiers::ALT);
        Some(match event.code {
            KeyCode::Char('a') if ctrl && !alt => Self::Home,
            KeyCode::Char('d') if ctrl && !alt => Self::Delete,
            KeyCode::Char('e') if ctrl && !alt => Self::End,
            KeyCode::Char('h') if ctrl && !alt => Self::Backspace,
            KeyCode::Char('k') if ctrl && !alt => Self::KillToEnd,
            KeyCode::Char('l') if ctrl && !alt => Self::CtrlL,
            KeyCode::Char('u') if ctrl && !alt => Self::EraseAll,
            KeyCode::Char('w') if ctrl && !alt => Self::EraseWord,
            KeyCode::Char(_) if ctrl && !alt => return None,
            KeyCode::Char('b') if alt && !ctrl => Self::WordLeft,
            KeyCode::Char('f') if alt && !ctrl => Self::WordRight,
            KeyCode::Char(c) => Self::Char(c),
            KeyCode::Backspace if ctrl || alt => Self::EraseWord,
            KeyCode::Backspace => Self::Backspace,
            KeyCode::Delete => Self::Delete,
            KeyCode::Home => Self::Home,
            KeyCode::End => Self::End,
            KeyCode::PageUp => Self::PageUp,
            KeyCode::PageDown => Self::PageDown,
            KeyCode::F(1) => Self::F1,
            KeyCode::Enter => Self::Enter,
            KeyCode::Esc => Self::Esc,
            KeyCode::Up | KeyCode::BackTab => Self::Up,
            KeyCode::Down | KeyCode::Tab => Self::Down,
            KeyCode::Left if ctrl || alt => Self::WordLeft,
            KeyCode::Right if ctrl || alt => Self::WordRight,
            KeyCode::Left => Self::Left,
            KeyCode::Right => Self::Right,
            _ => return None,
        })
    }
}

/// Whether `c` is accepted in the form's amount field: decimal digits, `.`, or case-insensitive
/// `max`.
const fn is_amount_char(c: char) -> bool {
    c.is_ascii_digit() || matches!(c, '.' | 'm' | 'a' | 'x' | 'M' | 'A' | 'X')
}

/// The amount field: a number, or everything that can be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Amount {
    Exact(U256),
    Max,
}

/// `amount` of `asset` for display, with its symbol.
pub fn show(amount: U256, asset: Asset) -> String {
    format!(
        "{} {}",
        format_units(amount, asset.decimals()),
        asset.symbol()
    )
}

/// Edits `input` with `key`, returning whether its text changed.
fn edit_text(input: &mut TextInput, key: Key, accepts: impl Fn(char) -> bool) -> bool {
    match key {
        Key::Char(c) if accepts(c) => {
            input.insert(c);
            true
        }
        Key::Char(_)
        | Key::Enter
        | Key::Esc
        | Key::Up
        | Key::Down
        | Key::PageUp
        | Key::PageDown
        | Key::F1
        | Key::CtrlL => false,
        Key::Backspace => input.backspace(),
        Key::Delete => input.delete(),
        Key::EraseWord => input.erase_word(),
        Key::EraseAll => input.clear(),
        Key::KillToEnd => input.erase_to_end(),
        Key::Left => {
            input.move_left();
            false
        }
        Key::Right => {
            input.move_right();
            false
        }
        Key::WordLeft => {
            input.move_word_left();
            false
        }
        Key::WordRight => {
            input.move_word_right();
            false
        }
        Key::Home => {
            input.move_home();
            false
        }
        Key::End => {
            input.move_end();
            false
        }
    }
}

/// Edits `input` with `key`, returning whether its bytes changed.
/// Word-jump keys are ignored so cursor navigation never leaks word boundaries in secrets.
fn edit_secret(input: &mut SecretInput, key: Key) -> bool {
    match key {
        Key::Char(c) => input.insert(c),
        Key::Backspace => input.backspace(),
        Key::Delete => input.delete(),
        Key::EraseWord => input.erase_word(),
        Key::EraseAll => input.clear(),
        Key::KillToEnd => input.erase_to_end(),
        Key::Left => {
            input.move_left();
            false
        }
        Key::Right => {
            input.move_right();
            false
        }
        Key::Home => {
            input.move_home();
            false
        }
        Key::End => {
            input.move_end();
            false
        }
        Key::WordLeft
        | Key::WordRight
        | Key::Enter
        | Key::Esc
        | Key::Up
        | Key::Down
        | Key::PageUp
        | Key::PageDown
        | Key::F1
        | Key::CtrlL => false,
    }
}

/// The recipient field as an address or a name, with the reason it cannot be sent to.
fn parse_recipient(text: &str) -> Result<Recipient, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("enter the recipient's address".to_owned());
    }
    if !text.starts_with("0x") {
        return EnsName::parse(text).map(Recipient::Name);
    }
    nonzero_address(text, "refusing to send to the zero address").map(Recipient::Address)
}

/// The address typed at the watch prompt, with the reason it cannot be watched. Names are
/// refused: nothing resolves before the node starts.
fn parse_watched(text: &str) -> Result<Address, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("enter the address to watch".to_owned());
    }
    if !text.starts_with("0x") && EnsName::parse(text).is_ok() {
        return Err("enter the address; names resolve only once the node runs".to_owned());
    }
    nonzero_address(text, "refusing to watch the zero address")
}

/// `text` as a checksummed or all-lowercase address other than zero, which is refused with
/// `zero`.
fn nonzero_address(text: &str, zero: &str) -> Result<Address, String> {
    match parse_address(text) {
        Ok(Address::ZERO) => Err(zero.to_owned()),
        Ok(address) => Ok(address),
        Err(AddressError::Malformed(_)) => Err("expected 0x followed by 40 hex digits".to_owned()),
        Err(AddressError::Checksum(_)) => Err(
            "the checksum does not match; check the address, or type it all lowercase".to_owned(),
        ),
    }
}

/// Why a decimal amount did not parse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnitsError {
    Empty,
    Malformed,
    Decimals,
}

/// A decimal amount in base units of a token with `decimals` decimals.
fn parse_units(text: &str, decimals: u8) -> Result<U256, UnitsError> {
    if text.is_empty() {
        return Err(UnitsError::Empty);
    }
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty() && fraction.is_empty() || !digits(whole) || !digits(fraction) {
        return Err(UnitsError::Malformed);
    }
    let fraction = fraction.trim_end_matches('0');
    if fraction.len() > usize::from(decimals) {
        return Err(UnitsError::Decimals);
    }
    let padded = format!(
        "{whole}{fraction}{}",
        "0".repeat(usize::from(decimals) - fraction.len())
    );
    U256::from_str_radix(&padded, 10).map_err(|_| UnitsError::Malformed)
}

#[cfg(test)]
mod tests {
    use alloy_primitives::{address, b256};

    use super::*;

    const SENDER: Address = address!("0x17c5185167401ed00cf5f5b2fc97d9bbfdb7d025");
    const BOB: &str = "0x0000000000000000000000000000000000000b0b";
    const TOKEN: Address = address!("0x00000000000000000000000000000000000070c3");
    const TKN: Token = Token {
        symbol: "TKN",
        name: "Test token",
        address: TOKEN,
        decimals: 6,
    };
    const REGISTRY: &[Token] = &[TKN];
    const SEPOLIA_ID: u64 = 11_155_111;
    const FEE: Fee = Fee {
        gas_limit: 21_000,
        max_fee_per_gas: 2_750_000_000,
        max_priority_fee_per_gas: 1_000_000_000,
    };

    fn press(app: &mut App, code: KeyCode) -> Option<Action> {
        app.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn typed(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    fn eth(milli: u64) -> U256 {
        U256::from(milli) * U256::from(1_000_000_000_000_000u64)
    }

    /// Unlocked, serving with a state peer, holding 3 ETH and 1.5 TKN.
    fn ready(network: Network) -> App {
        let mut app = App::new(network, SEPOLIA_ID, REGISTRY, false);
        app.unlocked(Ok(SENDER));
        let now = Instant::now();
        app.startup(Startup::Serving, now);
        app.tick(now + EXCITED_FOR);
        app.health(100, 1);
        app.balances(Balances {
            eth: Some(eth(3_000)),
            tokens: vec![(TKN, U256::from(1_500_000))],
            name: None,
        });
        app
    }

    /// Fills the form, answers its quote with `fee` as a node whose fee does not depend on the
    /// amount, and presses Enter.
    fn submit(app: &mut App, amount: &str, to: &str, fee: Result<Fee, String>) {
        let now = Instant::now();
        app.form.field = Field::Amount;
        typed(app, amount);
        app.form.field = Field::To;
        typed(app, to);
        let ready_at = now + QUOTE_DEBOUNCE.max(RESOLVE_DEBOUNCE);
        if let Some((id, quote)) = app.estimate_request(ready_at) {
            let quoted = fee.map(|fee| Quoted {
                draft: match quote {
                    Quote::Exact(draft) => draft,
                    Quote::MaxEth { to, balance } => Draft {
                        asset: Asset::Eth,
                        to,
                        amount: balance.saturating_sub(fee.max_cost()),
                    },
                },
                fee,
            });
            app.estimated(id, quoted);
        }
        press(app, KeyCode::Enter);
    }

    #[test]
    fn the_password_never_outgrows_its_buffer_and_is_wiped_on_quit() {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        let capacity = app.password.capacity();
        typed(&mut app, &"é".repeat(200));
        assert_eq!(
            (app.password.len(), app.password.capacity()),
            (256, capacity)
        );
        press(&mut app, KeyCode::Backspace);
        typed(&mut app, "abc");
        assert_eq!(app.password.len(), 256);
        assert!(app.password.as_str().ends_with("éab"));
        assert_eq!(press(&mut app, KeyCode::Esc), Some(Action::Quit));
        assert!(app.password.is_empty());
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn ctrl_w_and_alt_or_ctrl_backspace_erase_a_word_ctrl_u_all_and_other_ctrl_letters_nothing() {
        let alt = KeyModifiers::ALT;
        let none = KeyModifiers::NONE;
        for (code, modifiers, key) in [
            (
                KeyCode::Char('w'),
                KeyModifiers::CONTROL,
                Some(Key::EraseWord),
            ),
            (KeyCode::Backspace, alt, Some(Key::EraseWord)),
            (
                KeyCode::Backspace,
                KeyModifiers::CONTROL,
                Some(Key::EraseWord),
            ),
            (
                KeyCode::Char('u'),
                KeyModifiers::CONTROL,
                Some(Key::EraseAll),
            ),
            (
                KeyCode::Char('h'),
                KeyModifiers::CONTROL,
                Some(Key::Backspace),
            ),
            (KeyCode::Char('a'), KeyModifiers::CONTROL, Some(Key::Home)),
            (KeyCode::Char('e'), KeyModifiers::CONTROL, Some(Key::End)),
            (KeyCode::Char('d'), KeyModifiers::CONTROL, Some(Key::Delete)),
            (
                KeyCode::Char('k'),
                KeyModifiers::CONTROL,
                Some(Key::KillToEnd),
            ),
            (KeyCode::Delete, none, Some(Key::Delete)),
            (KeyCode::Home, none, Some(Key::Home)),
            (KeyCode::End, none, Some(Key::End)),
            (KeyCode::Left, KeyModifiers::CONTROL, Some(Key::WordLeft)),
            (KeyCode::Right, KeyModifiers::CONTROL, Some(Key::WordRight)),
            (KeyCode::Char('b'), alt, Some(Key::WordLeft)),
            (KeyCode::Char('f'), alt, Some(Key::WordRight)),
            (KeyCode::Char('x'), KeyModifiers::CONTROL, None),
            (KeyCode::Char('w'), none, Some(Key::Char('w'))),
            (KeyCode::Backspace, none, Some(Key::Backspace)),
            (
                KeyCode::Char('@'),
                KeyModifiers::CONTROL | alt,
                Some(Key::Char('@')),
            ),
        ] {
            assert_eq!(
                Key::of(KeyEvent::new(code, modifiers)),
                key,
                "{code:?} {modifiers:?}"
            );
        }
    }

    #[test]
    fn erasing_a_word_takes_trailing_spaces_and_the_word_before_them() {
        let edited = |text: &str, key| {
            let mut buffer = TextInput::new();
            buffer.set(text);
            let changed = edit_text(&mut buffer, key, |_| true);
            (buffer.as_str().to_owned(), changed)
        };
        let erased = |text: &str| (text.to_owned(), true);
        assert_eq!(
            edited("word1 word2 word3", Key::EraseWord),
            erased("word1 word2 ")
        );
        assert_eq!(edited("abc  ", Key::EraseWord), erased(""));
        assert_eq!(
            edited("0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7", Key::EraseWord),
            erased("")
        );
        assert_eq!(edited("word1 word2", Key::EraseAll), erased(""));
        assert_eq!(edited("wé", Key::Backspace), erased("w"));
        for key in [Key::Backspace, Key::EraseWord, Key::EraseAll, Key::Enter] {
            assert_eq!(edited("", key), (String::new(), false));
        }

        let mut buffer = TextInput::new();
        buffer.set("ab");
        assert!(!edit_text(&mut buffer, Key::Char('c'), |c| c != 'c'));
        assert!(edit_text(&mut buffer, Key::Char('d'), |c| c != 'c'));
        assert_eq!(buffer.as_str(), "abd");
    }

    #[test]
    fn ctrl_w_on_unlock_erases_the_password_within_its_buffer() {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        let (at, capacity) = (app.password.as_ptr(), app.password.capacity());
        typed(&mut app, "correct horse");
        assert_eq!(app.key(ctrl('w')), None);
        assert_eq!(app.password.as_str(), "correct ");
        assert_eq!(app.key(ctrl('w')), None);
        assert_eq!(
            (
                app.password.as_str(),
                app.password.as_ptr(),
                app.password.capacity()
            ),
            ("", at, capacity)
        );
        typed(&mut app, "hunter2");
        assert_eq!(app.key(ctrl('u')), None);
        assert_eq!(app.password.as_str(), "");
        assert_eq!(app.key(ctrl('c')), Some(Action::Quit));
    }

    #[test]
    fn unlock_then_wait_then_perk_up_then_serve() {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        assert_eq!(app.screen, Screen::Unlock);
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        typed(&mut app, "qlx");
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Action::Unlock));
        assert!(app.unlocking);
        let capacity = app.password.capacity();
        let password = app.take_password();
        assert_eq!(password.as_str(), "qlx");
        app.return_password(password);
        assert_eq!(
            (app.password.as_str(), app.password.capacity()),
            ("", capacity)
        );
        app.unlocked(Err("wrong password".to_owned()));
        assert_eq!(
            (app.screen, app.unlock_error.as_deref()),
            (Screen::Unlock, Some("wrong password, try again"))
        );

        typed(&mut app, "hunter2");
        press(&mut app, KeyCode::Enter);
        app.unlocked(Ok(SENDER));
        assert_eq!((app.screen, app.sender), (Screen::Waiting, Some(SENDER)));

        let now = Instant::now();
        app.startup(
            Startup::Waiting {
                peers: 7,
                state_peers: 0,
                elapsed: Duration::from_secs(80),
            },
            now,
        );
        assert_eq!(
            (app.screen, app.waiting),
            (
                Screen::Waiting,
                WaitCounts {
                    peers: 7,
                    state_peers: 0,
                    elapsed: Duration::from_secs(80),
                }
            )
        );
        app.startup(Startup::FoundStatePeer, now);
        assert_eq!(app.screen, Screen::Excited);
        app.startup(Startup::Serving, now + Duration::from_millis(1499));
        assert_eq!(app.screen, Screen::Excited);
        app.tick(now + Duration::from_millis(1500));
        assert_eq!(app.screen, Screen::Ready);
    }

    #[test]
    fn the_excited_cat_shows_for_a_second_and_a_half_even_when_only_serving_is_seen() {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        app.unlocked(Ok(SENDER));
        let now = Instant::now();
        app.startup(Startup::Serving, now);
        assert_eq!(app.screen, Screen::Excited);
        app.tick(now + Duration::from_millis(1000));
        assert_eq!(app.screen, Screen::Excited);
        app.tick(now + Duration::from_millis(1500));
        assert_eq!(app.screen, Screen::Ready);
    }

    #[test]
    fn the_cat_frame_counts_quarter_seconds_since_the_screen_was_entered() {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        app.unlocked(Ok(SENDER));
        let now = Instant::now();
        let at = |millis| now + Duration::from_millis(millis);
        app.shown(now);
        assert_eq!(app.cat_frame(now), 0);
        assert_eq!(app.cat_frame(at(749)), 2);
        assert_eq!(app.cat_frame(at(750)), 3);
        app.shown(at(900));
        assert_eq!(app.cat_frame(at(1000)), 4);
        app.startup(Startup::FoundStatePeer, at(1000));
        assert_eq!(app.cat_frame(at(1100)), 0);
        app.shown(at(1100));
        assert_eq!(app.cat_frame(at(1100)), 0);
        assert_eq!(app.cat_frame(at(1850)), 3);
    }

    #[test]
    fn only_the_cat_screens_animate_and_only_with_pixel_cats() {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        app.color_profile = ColorProfile::TrueColor;
        app.width = 100;
        assert_eq!((app.screen, app.cat()), (Screen::Unlock, None));
        app.unlocked(Ok(SENDER));
        assert_eq!(app.cat(), Some(Pose::Dozing));
        app.color_profile = ColorProfile::Ansi16;
        assert_eq!(app.cat(), None);
        app.color_profile = ColorProfile::Plain;
        assert_eq!(app.cat(), None);
        app.color_profile = ColorProfile::TrueColor;
        app.startup(Startup::FoundStatePeer, Instant::now());
        assert_eq!(app.cat(), Some(Pose::Excited));

        let mut app = ready(Network::Sepolia);
        app.color_profile = ColorProfile::TrueColor;
        app.width = 69;
        assert_eq!((app.screen, app.cat()), (Screen::Ready, None));
        app.width = 70;
        assert_eq!(app.cat(), Some(Pose::Idle));
        submit(&mut app, "1", BOB, Ok(FEE));
        assert_eq!((app.screen, app.cat()), (Screen::Review, None));
        press(&mut app, KeyCode::Char('y'));
        assert_eq!((app.screen, app.cat()), (Screen::Sending, None));
        app.sent(Ok(TxHash::ZERO));
        app.tracked(Tracked::Included);
        assert_eq!(app.cat(), None);
        app.tracked(Tracked::Receipt { success: true });
        assert_eq!(app.cat(), Some(Pose::Happy));
        press(&mut app, KeyCode::Enter);
        app.health(101, 0);
        assert_eq!(
            (app.screen, app.cat()),
            (Screen::Paused, Some(Pose::Drowsy))
        );

        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        app.color_profile = ColorProfile::TrueColor;
        app.width = 100;
        app.setup(None);
        assert_eq!((app.screen, app.cat()), (Screen::Menu, None));
    }

    #[test]
    fn a_failed_transfer_shows_the_sad_pixel_cat() {
        let mut app = ready(Network::Sepolia);
        app.color_profile = ColorProfile::TrueColor;
        app.width = 100;
        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        app.sent(Ok(TxHash::ZERO));
        app.tracked(Tracked::Receipt { success: false });
        assert_eq!(app.cat(), Some(Pose::Sad));
    }

    #[test]
    fn the_excited_cat_waits_for_serving_then_pauses_without_a_state_peer() {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        app.unlocked(Ok(SENDER));
        let now = Instant::now();
        app.startup(Startup::FoundStatePeer, now);
        app.tick(now + Duration::from_secs(5));
        assert_eq!(app.screen, Screen::Excited);
        app.startup(Startup::Serving, now + Duration::from_secs(6));
        assert_eq!(app.screen, Screen::Ready);

        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        app.unlocked(Ok(SENDER));
        app.startup(Startup::FoundStatePeer, now);
        app.startup(Startup::Serving, now + Duration::from_millis(100));
        app.health(100, 0);
        assert_eq!(app.screen, Screen::Excited);
        app.tick(now + Duration::from_millis(1500));
        assert_eq!(app.screen, Screen::Paused);
    }

    #[test]
    fn losing_every_state_peer_pauses_the_form_and_keeps_its_input() {
        let mut app = ready(Network::Sepolia);
        typed(&mut app, "1.5");
        app.health(101, 0);
        assert_eq!(app.screen, Screen::Paused);
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(app.screen, Screen::Paused);
        assert_eq!(app.estimate_request(Instant::now() + QUOTE_DEBOUNCE), None);
        app.health(102, 2);
        assert_eq!(
            (app.screen, app.form.amount.as_str()),
            (Screen::Ready, "1.5")
        );

        submit(&mut app, "", BOB, Ok(FEE));
        assert_eq!(app.screen, Screen::Review);
        app.health(103, 0);
        assert_eq!((app.screen, app.review.as_ref()), (Screen::Paused, None));
        assert_eq!(press(&mut app, KeyCode::Char('y')), None);
        app.health(104, 1);
        assert_eq!(app.screen, Screen::Ready);
    }

    #[test]
    fn review_shows_the_transfer_and_y_sends_it() {
        let mut app = ready(Network::Sepolia);
        submit(&mut app, "1.25", BOB, Ok(FEE));
        let draft = Draft {
            asset: Asset::Eth,
            to: parse_address(BOB).unwrap(),
            amount: eth(1_250),
        };
        assert_eq!(app.screen, Screen::Review);
        assert_eq!(
            app.review,
            Some(Review {
                draft,
                name: None,
                fee: FEE,
                refused: None,
            })
        );
        assert_eq!(press(&mut app, KeyCode::Char('n')), None);
        assert_eq!(app.screen, Screen::Ready);
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Some(Action::Send(draft, FEE))
        );
        assert_eq!(app.screen, Screen::Sending);
    }

    #[test]
    fn mainnet_shows_balances_but_review_refuses_to_send() {
        let mut app = ready(Network::Mainnet);
        submit(&mut app, "1", BOB, Ok(FEE));
        assert_eq!(app.screen, Screen::Review);
        assert_eq!(
            app.review.as_ref().and_then(|review| review.refused),
            Some("sending on mainnet is not enabled yet")
        );
        assert_eq!(press(&mut app, KeyCode::Char('y')), None);
        assert_eq!(app.screen, Screen::Review);
    }

    #[test]
    fn hoodi_allows_sending_after_review() {
        let mut app = ready(Network::Hoodi);
        submit(&mut app, "1", BOB, Ok(FEE));
        let draft = Draft {
            asset: Asset::Eth,
            to: parse_address(BOB).unwrap(),
            amount: eth(1_000),
        };
        assert_eq!(app.screen, Screen::Review);
        assert_eq!(
            app.review,
            Some(Review {
                draft,
                name: None,
                fee: FEE,
                refused: None,
            })
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Some(Action::Send(draft, FEE))
        );
        assert_eq!(app.screen, Screen::Sending);
    }

    #[test]
    fn hoodi_refuses_an_ens_recipient_without_asking_the_node() {
        let mut app = ready(Network::Hoodi);
        let now = Instant::now();
        typed(&mut app, "1");
        press(&mut app, KeyCode::Down);
        typed(&mut app, "alice.eth");
        assert_eq!(app.resolve_request(now + RESOLVE_DEBOUNCE), None);
        assert_eq!(
            app.resolution(),
            &ResolveState::Failed {
                name: name("alice.eth"),
                head: 100,
                reason: "ENS is not deployed on hoodi".to_owned(),
            }
        );
        assert_eq!(app.quote, QuoteState::Idle);
        assert!(!app.is_estimating());
        assert_eq!(app.estimate_request(now + QUOTE_DEBOUNCE), None);
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            (app.screen, errors(&app)),
            (
                Screen::Ready,
                [None, Some("ENS is not deployed on hoodi"), None]
            )
        );
        app.health(101, 1);
        assert_eq!(app.resolve_request(now + RESOLVE_DEBOUNCE), None);

        let mut direct = ready(Network::Hoodi);
        submit(&mut direct, "1", "alice.eth", Ok(FEE));
        assert_eq!(
            (direct.screen, errors(&direct)),
            (
                Screen::Ready,
                [None, Some("ENS is not deployed on hoodi"), None]
            )
        );
    }

    fn errors(app: &App) -> [Option<&str>; 3] {
        [
            app.form.amount_error.as_deref(),
            app.form.to_error.as_deref(),
            app.form.fee_error.as_deref(),
        ]
    }

    #[test]
    fn losing_every_state_peer_while_sending_pauses_the_form_after_it() {
        let mut app = ready(Network::Sepolia);
        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        app.health(101, 0);
        assert_eq!(app.screen, Screen::Sending);
        app.sent(Ok(TxHash::ZERO));
        app.tracked(Tracked::Receipt { success: false });
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Paused);
        press(&mut app, KeyCode::Enter);
        assert_eq!(press(&mut app, KeyCode::Char('y')), None);
        assert_eq!(
            (app.screen, app.form.amount.as_str()),
            (Screen::Paused, "1")
        );
        app.health(102, 1);
        assert_eq!(app.screen, Screen::Ready);
    }

    #[test]
    fn each_field_says_why_it_cannot_be_sent_and_keeps_its_input() {
        let checksum = "0x7f02C3E3c98b133055B8B348B2Ac625669Ed295d";
        for (asset, amount, to, expected) in [
            (
                Asset::Eth,
                "1",
                checksum,
                [
                    None,
                    Some(
                        "the checksum does not match; check the address, or type it all lowercase",
                    ),
                    None,
                ],
            ),
            (
                Asset::Eth,
                "1",
                "0x0000000000000000000000000000000000000000",
                [None, Some("refusing to send to the zero address"), None],
            ),
            (
                Asset::Eth,
                "1",
                "0x123",
                [None, Some("expected 0x followed by 40 hex digits"), None],
            ),
            (
                Asset::Eth,
                "",
                "",
                [
                    Some("enter an amount"),
                    Some("enter the recipient's address"),
                    None,
                ],
            ),
            (
                Asset::Token(TKN),
                "0.0000001",
                BOB,
                [Some("TKN has at most 6 decimals"), None, None],
            ),
            (
                Asset::Token(TKN),
                "0",
                BOB,
                [Some("the amount must be more than 0"), None, None],
            ),
            (
                Asset::Token(TKN),
                "1.6",
                BOB,
                [Some("more than your balance of 1.50 TKN"), None, None],
            ),
            (
                Asset::Eth,
                "3.1",
                BOB,
                [Some("more than your balance of 3.00 ETH"), None, None],
            ),
            (
                Asset::Eth,
                "3",
                BOB,
                [
                    Some(
                        "the amount plus the max fee 0.00005775 ETH is more than your balance of 3.00 ETH",
                    ),
                    None,
                    None,
                ],
            ),
            (
                Asset::Eth,
                "1.2.3",
                BOB,
                [Some("not a decimal amount"), None, None],
            ),
        ] {
            let mut app = ready(Network::Sepolia);
            app.form.asset = asset;
            submit(&mut app, amount, to, Ok(FEE));
            assert_eq!(
                (app.screen, errors(&app)),
                (Screen::Ready, expected),
                "{amount} to {to}"
            );
            assert_eq!(
                (app.form.amount.as_str(), app.form.to.as_str()),
                (amount, to)
            );
        }
    }

    const WEIHAN: Address = address!("0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7");

    fn name(text: &str) -> EnsName {
        EnsName::parse(text).unwrap()
    }

    #[test]
    fn the_recipient_is_an_address_or_a_lowercased_ascii_name() {
        let parsed = |text: &str| match parse_recipient(text) {
            Ok(Recipient::Address(address)) => Ok(address.to_checksum(None)),
            Ok(Recipient::Name(name)) => Ok(name.to_string()),
            Err(reason) => Err(reason),
        };
        let malformed = "expected 0x followed by 40 hex digits, or a name like name.eth";
        for (text, expected) in [
            ("WeiHan.eth", Ok("weihan.eth")),
            ("_dmarc.weihan.eth", Ok("_dmarc.weihan.eth")),
            ("w-1.eth", Ok("w-1.eth")),
            ("weihan", Err(malformed)),
            ("a..eth", Err(malformed)),
            ("weihan.eth.", Err(malformed)),
            ("ab--c.eth", Err(malformed)),
            ("a_b.eth", Err(malformed)),
            ("wei han.eth", Err(malformed)),
            (
                "wéi.eth",
                Err(
                    "chibi takes names in plain letters, digits and hyphens; paste the address for others",
                ),
            ),
            ("", Err("enter the recipient's address")),
            (
                "0x0000000000000000000000000000000000000b0b",
                Ok("0x0000000000000000000000000000000000000B0b"),
            ),
            ("0x123", Err("expected 0x followed by 40 hex digits")),
            ("0xweihan.eth", Err("expected 0x followed by 40 hex digits")),
            (
                "0x0000000000000000000000000000000000000000",
                Err("refusing to send to the zero address"),
            ),
            (
                "0x7f02C3E3c98b133055B8B348B2Ac625669Ed295d",
                Err("the checksum does not match; check the address, or type it all lowercase"),
            ),
        ] {
            assert_eq!(
                parsed(text),
                expected.map(str::to_owned).map_err(str::to_owned),
                "{text}"
            );
        }
    }

    #[test]
    fn a_typed_name_is_resolved_once_and_a_stale_answer_is_ignored() {
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        app.key_at(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE), t0);
        app.key_at(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), t0);
        for c in "alice.eth".chars() {
            app.key_at(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), t0);
        }
        assert_eq!(app.resolve_request(t0), None);
        let t1 = t0 + RESOLVE_DEBOUNCE;
        let (alice_id, alice) = app.resolve_request(t1).unwrap();
        assert_eq!(alice, name("alice.eth"));
        assert_eq!(app.resolve_request(t1), None);
        assert_eq!(
            app.resolution(),
            &ResolveState::InFlight {
                id: alice_id,
                name: name("alice.eth"),
                head: 100,
            }
        );

        for _ in 0.."alice.eth".len() {
            app.key_at(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), t1);
        }
        for c in "WeiHan.eth".chars() {
            app.key_at(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), t1);
        }
        let t2 = t1 + RESOLVE_DEBOUNCE;
        let (weihan_id, weihan) = app.resolve_request(t2).unwrap();
        assert_eq!(weihan, name("weihan.eth"));
        assert_eq!(app.resolve_request(t2), None);
        app.resolved(alice_id, Ok(BOB.parse().unwrap()), t2);
        assert_eq!(
            app.resolution(),
            &ResolveState::InFlight {
                id: weihan_id,
                name: name("weihan.eth"),
                head: 100,
            }
        );
        assert_eq!(app.estimate_request(t2 + QUOTE_DEBOUNCE), None);

        app.key_at(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), t2);
        assert_eq!(
            (app.screen, errors(&app)),
            (
                Screen::Ready,
                [None, Some("waiting for weihan.eth to resolve"), None]
            )
        );

        app.resolved(weihan_id, Ok(WEIHAN), t2);
        assert_eq!(
            app.resolution(),
            &ResolveState::Resolved {
                name: name("weihan.eth"),
                address: WEIHAN,
            }
        );
        assert_eq!(errors(&app), [None, None, None]);
        assert_eq!(app.resolve_request(t2), None);
        app.health_at(101, 1, 1, t2);
        assert_eq!(app.resolve_request(t2), None);
        let draft = Draft {
            asset: Asset::Eth,
            to: WEIHAN,
            amount: eth(1_000),
        };
        let (quote_id, quote) = app.estimate_request(t2).unwrap();
        assert_eq!(quote, Quote::Exact(draft));
        app.estimated(quote_id, Ok(Quoted { draft, fee: FEE }));

        app.key_at(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), t2);
        assert_eq!(app.screen, Screen::Review);
        assert_eq!(
            app.review,
            Some(Review {
                draft,
                name: Some(name("weihan.eth")),
                fee: FEE,
                refused: None,
            })
        );
        assert_eq!(
            press(&mut app, KeyCode::Char('y')),
            Some(Action::Send(draft, FEE))
        );
    }

    #[test]
    fn a_failed_name_says_why_and_is_asked_again_at_the_next_head() {
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        app.key_at(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE), t0);
        app.key_at(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), t0);
        for c in "nobody.eth".chars() {
            app.key_at(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), t0);
        }
        let t1 = t0 + RESOLVE_DEBOUNCE;
        let (id, nobody) = app.resolve_request(t1).unwrap();
        assert_eq!(nobody, name("nobody.eth"));
        app.resolved(id, Err("nobody.eth is not registered".to_owned()), t1);
        assert_eq!(
            app.resolution(),
            &ResolveState::Failed {
                name: name("nobody.eth"),
                head: 100,
                reason: "nobody.eth is not registered".to_owned(),
            }
        );
        assert_eq!(app.resolve_request(t1), None);
        app.key_at(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), t1);
        assert_eq!(
            (app.screen, errors(&app)),
            (
                Screen::Ready,
                [None, Some("nobody.eth is not registered"), None]
            )
        );
        app.health_at(101, 1, 1, t1);
        let (id, nobody) = app.resolve_request(t1).unwrap();
        assert_eq!(nobody, name("nobody.eth"));

        app.key_at(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE), t1);
        app.resolved(id, Ok(WEIHAN), t1);
        assert!(matches!(app.resolution(), ResolveState::Debouncing { .. }));
        for _ in 0.."nobody.ethx".len() {
            app.key_at(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), t1);
        }
        app.paste(BOB, t1);
        assert_eq!(app.resolve_request(t1), None);
        assert_eq!(app.resolve, ResolveState::Idle);
    }

    #[test]
    fn an_older_answer_for_a_name_typed_again_is_ignored() {
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        app.key_at(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE), t0);
        app.key_at(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), t0);
        for c in "weihan.eth".chars() {
            app.key_at(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), t0);
        }
        let t1 = t0 + RESOLVE_DEBOUNCE;
        let (older, _) = app.resolve_request(t1).unwrap();
        app.key_at(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), t1);
        let t2 = t1 + RESOLVE_DEBOUNCE;
        assert!(app.resolve_request(t2).is_some());
        app.key_at(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE), t2);
        let t3 = t2 + RESOLVE_DEBOUNCE;
        let (newer, weihan) = app.resolve_request(t3).unwrap();
        assert_eq!(weihan, name("weihan.eth"));
        app.resolved(newer, Ok(WEIHAN), t3);
        app.resolved(older, Ok(BOB.parse().unwrap()), t3);
        assert_eq!(
            app.resolution(),
            &ResolveState::Resolved {
                name: name("weihan.eth"),
                address: WEIHAN,
            }
        );
    }

    #[test]
    fn a_name_resolved_to_a_token_contract_warns() {
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        app.form.asset = Asset::Token(TKN);
        app.form.field = Field::To;
        for c in "token.eth".chars() {
            app.key_at(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), t0);
        }
        let t1 = t0 + RESOLVE_DEBOUNCE;
        let (id, _) = app.resolve_request(t1).unwrap();
        app.resolved(id, Ok(TOKEN), t1);
        assert_eq!(
            app.to_warning().as_deref(),
            Some("this is the TKN contract itself; tokens sent to it are usually lost")
        );
    }

    #[test]
    fn q_and_l_type_into_the_to_field_and_ctrl_c_still_quits() {
        let mut app = ready(Network::Sepolia);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.form.field, Field::To);
        assert_eq!(press(&mut app, KeyCode::Char('q')), None);
        assert_eq!(press(&mut app, KeyCode::Char('l')), None);
        assert_eq!(
            (app.form.to.as_str(), app.log_drawer.is_open()),
            ("ql", false)
        );
        assert_eq!(
            app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::Quit)
        );
        press(&mut app, KeyCode::Up);
        assert_eq!(press(&mut app, KeyCode::Char('l')), None);
        assert!(app.log_drawer.is_open());
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
    }

    #[test]
    fn ctrl_w_on_the_to_field_clears_the_name_its_error_and_its_resolution() {
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        app.form.field = Field::To;
        for c in "nobody.eth".chars() {
            app.key_at(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), t0);
        }
        let t1 = t0 + RESOLVE_DEBOUNCE;
        let (id, _) = app.resolve_request(t1).unwrap();
        app.resolved(id, Err("nobody.eth is not registered".to_owned()), t1);
        app.key_at(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), t1);
        assert_eq!(errors(&app)[1], Some("nobody.eth is not registered"));
        assert_eq!(app.key_at(ctrl('w'), t1), None);
        assert_eq!(
            (app.form.to.as_str(), errors(&app)[1], app.resolution()),
            ("", None, &ResolveState::Idle)
        );
        assert_eq!(app.resolve_request(t1), None);
        assert_eq!(app.resolve, ResolveState::Idle);

        typed(&mut app, BOB);
        press(&mut app, KeyCode::Enter);
        app.form.to_error = Some("stale".to_owned());
        app.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!((app.form.to.as_str(), errors(&app)[1]), ("", None));
    }

    #[test]
    fn ctrl_h_is_backspace_on_the_to_field_and_the_password() {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        typed(&mut app, "pw");
        app.key(ctrl('h'));
        assert_eq!(app.password.as_str(), "p");

        let mut app = ready(Network::Sepolia);
        app.form.field = Field::To;
        typed(&mut app, "ab");
        app.key(ctrl('h'));
        assert_eq!(app.form.to.as_str(), "a");
    }

    #[test]
    fn a_reverting_or_unknown_fee_blocks_review() {
        let mut app = ready(Network::Sepolia);
        app.form.asset = Asset::Token(TKN);
        submit(
            &mut app,
            "1",
            BOB,
            Err("the transfer reverts: paused".to_owned()),
        );
        assert_eq!(
            (app.screen, errors(&app)),
            (
                Screen::Ready,
                [None, None, Some("the transfer reverts: paused")]
            )
        );

        let mut app = ready(Network::Sepolia);
        typed(&mut app, "1");
        app.form.field = Field::To;
        typed(&mut app, BOB);
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            errors(&app),
            [None, None, Some("waiting for the fee estimate")]
        );
    }

    #[test]
    fn max_sends_the_token_balance_or_the_eth_balance_less_the_max_fee() {
        let mut app = ready(Network::Sepolia);
        app.form.asset = Asset::Token(TKN);
        submit(&mut app, "max", BOB, Ok(FEE));
        assert_eq!(
            app.review.as_ref().map(|review| review.draft.amount),
            Some(U256::from(1_500_000))
        );

        let mut app = ready(Network::Sepolia);
        submit(&mut app, "max", BOB, Ok(FEE));
        assert_eq!(
            app.review.as_ref().map(|review| review.draft.amount),
            Some(U256::from(2_999_942_250_000_000_000u64))
        );

        let mut app = ready(Network::Sepolia);
        app.balances(Balances {
            eth: Some(U256::from(1_000)),
            tokens: Vec::new(),
            name: None,
        });
        let short =
            "your balance of 0.000000000000001 ETH does not cover the max fee 0.00005775 ETH";
        submit(&mut app, "max", BOB, Err(short.to_owned()));
        assert_eq!(
            (app.screen, errors(&app)),
            (Screen::Ready, [None, None, Some(short)])
        );

        let mut app = ready(Network::Sepolia);
        app.form.asset = Asset::Token(TKN);
        app.balances(Balances {
            eth: Some(eth(3_000)),
            tokens: Vec::new(),
            name: None,
        });
        submit(&mut app, "max", BOB, Ok(FEE));
        assert_eq!(errors(&app), [Some("you hold no TKN"), None, None]);
    }

    #[test]
    fn a_token_sent_to_its_own_contract_warns_without_blocking() {
        let mut app = ready(Network::Sepolia);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.form.field, Field::Token);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.form.asset, Asset::Token(TKN));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.form.asset, Asset::Eth);
        press(&mut app, KeyCode::Left);
        assert_eq!(app.form.asset, Asset::Token(TKN));
        submit(
            &mut app,
            "1",
            "0x00000000000000000000000000000000000070c3",
            Ok(FEE),
        );
        assert_eq!(
            app.to_warning().as_deref(),
            Some("this is the TKN contract itself; tokens sent to it are usually lost")
        );
        assert_eq!(app.screen, Screen::Review);
    }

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

    /// The form holding 3 ETH, 25 USDC and 0.5 WETH, with the token list opened on WETH.
    fn picking() -> App {
        let mut app = ready(Network::Sepolia);
        app.balances(Balances {
            eth: Some(eth(3_000)),
            tokens: vec![(USDC, U256::from(25_000_000)), (WETH, eth(500))],
            name: None,
        });
        app.form.asset = Asset::Token(WETH);
        app.form.field = Field::Token;
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        app
    }

    fn picker_ref(app: &App) -> Option<&Picker> {
        match &app.overlay {
            Overlay::TokenPicker(picker) => Some(picker),
            Overlay::None | Overlay::History(_) | Overlay::Receive(_) | Overlay::Help { .. } => {
                None
            }
        }
    }

    fn picker(app: &App) -> Option<(&str, usize)> {
        let assets = app.assets();
        picker_ref(app).map(|picker| {
            (
                picker.filter.as_str(),
                picker.position(&picker.matches(&assets)),
            )
        })
    }

    #[test]
    fn enter_on_the_token_row_opens_the_list_on_the_current_token_and_the_arrows_wrap() {
        let mut app = picking();
        assert_eq!(
            (app.screen, app.form.field, picker(&app)),
            (Screen::Ready, Field::Token, Some(("", 2)))
        );
        press(&mut app, KeyCode::Down);
        assert_eq!(picker(&app), Some(("", 0)));
        press(&mut app, KeyCode::Down);
        assert_eq!(picker(&app), Some(("", 1)));
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        assert_eq!(picker(&app), Some(("", 2)));
        assert_eq!(app.form.asset, Asset::Token(WETH));
    }

    #[test]
    fn typing_filters_by_symbol_or_name_and_enter_picks_and_moves_to_the_amount() {
        let mut app = picking();
        typed(&mut app, "us");
        let assets = app.assets();
        let matches = picker_ref(&app).map(|p| p.matches(&assets));
        assert_eq!(matches, Some(vec![Asset::Token(USDC)]));
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(
            (app.form.asset, app.form.field, picker(&app), app.screen),
            (Asset::Token(USDC), Field::Amount, None, Screen::Ready)
        );

        app.form.field = Field::Token;
        press(&mut app, KeyCode::Enter);
        typed(&mut app, "WRAPPED");
        press(&mut app, KeyCode::Backspace);
        typed(&mut app, "d");
        assert_eq!(picker(&app), Some(("WRAPPEd", 0)));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.form.asset, Asset::Token(WETH));
    }

    #[test]
    fn esc_closes_the_list_unchanged_and_q_and_l_type_into_its_filter() {
        let mut app = picking();
        assert_eq!(press(&mut app, KeyCode::Char('q')), None);
        assert_eq!(press(&mut app, KeyCode::Char('l')), None);
        assert_eq!(
            (picker(&app), app.log_drawer.is_open()),
            (Some(("ql", 0)), false)
        );
        press(&mut app, KeyCode::Down);
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(
            (app.form.asset, app.form.field, picker(&app), app.screen),
            (Asset::Token(WETH), Field::Token, None, Screen::Ready)
        );
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
    }

    #[test]
    fn ctrl_u_empties_the_filter_and_highlights_the_first_of_every_asset() {
        let mut app = picking();
        typed(&mut app, "us");
        assert_eq!(picker(&app), Some(("us", 0)));
        assert_eq!(app.key(ctrl('u')), None);
        let assets = app.assets();
        let picker = picker_ref(&app).unwrap();
        assert_eq!(picker.filter.as_str(), "");
        assert_eq!(picker.matches(&assets), assets);
        assert_eq!(picker.highlighted, Asset::Eth);
    }

    #[test]
    fn ctrl_letters_type_nothing_in_any_text_field() {
        let keys = |app: &mut App| {
            for c in ['w', 'u', 'x'] {
                assert_eq!(app.key(ctrl(c)), None);
            }
        };
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        keys(&mut app);
        assert_eq!((app.screen, app.password.as_str()), (Screen::Unlock, ""));

        let mut app = setting_up(None);
        for screen in [
            Screen::Confirm,
            Screen::Import,
            Screen::Existing,
            Screen::Password,
            Screen::WatchAddress,
        ] {
            app.screen = screen;
            keys(&mut app);
            assert_eq!(app.screen, screen);
        }
        app.setup.entry = Entry::Again;
        app.screen = Screen::Password;
        keys(&mut app);
        let setup = &app.setup;
        assert_eq!(
            [
                setup.input.as_str(),
                setup.path.as_str(),
                setup.address.as_str(),
                setup.again.as_str(),
                app.password.as_str(),
            ],
            [""; 5]
        );

        let mut app = ready(Network::Sepolia);
        for field in [Field::Token, Field::Amount, Field::To] {
            app.form.field = field;
            keys(&mut app);
        }
        assert_eq!((app.form.amount.as_str(), app.form.to.as_str()), ("", ""));
        assert!(!app.log_drawer.is_open());

        let mut app = picking();
        keys(&mut app);
        assert_eq!(
            (picker(&app), app.log_drawer.is_open()),
            (Some(("", 2)), false)
        );
        assert_eq!(app.key(ctrl('c')), Some(Action::Quit));
    }

    #[test]
    fn a_refresh_dropping_the_highlighted_token_highlights_the_first_match() {
        let mut app = picking();
        app.balances(Balances {
            eth: Some(eth(3_000)),
            tokens: vec![(USDC, U256::from(25_000_000))],
            name: None,
        });
        assert_eq!(picker(&app), Some(("", 0)));
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.form.asset, picker(&app)), (Asset::Eth, None));
    }

    #[test]
    fn picking_another_token_clears_the_previous_fee_error() {
        let mut app = picking();
        press(&mut app, KeyCode::Esc);
        app.form.asset = Asset::Eth;
        app.form.fee_error = Some("execution reverted".to_owned());
        press(&mut app, KeyCode::Enter);
        typed(&mut app, "us");
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            (app.form.asset, app.form.fee_error),
            (Asset::Token(USDC), None)
        );
    }

    #[test]
    fn enter_does_nothing_when_no_token_matches() {
        let mut app = picking();
        typed(&mut app, "dai");
        press(&mut app, KeyCode::Down);
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(
            (app.form.asset, picker(&app), app.screen),
            (Asset::Token(WETH), Some(("dai", 0)), Screen::Ready)
        );
    }

    #[test]
    fn enter_on_the_amount_row_still_reviews() {
        let mut app = ready(Network::Sepolia);
        submit(&mut app, "1", BOB, Ok(FEE));
        app.screen = Screen::Ready;
        app.review = None;
        app.form.field = Field::Amount;
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.screen, picker(&app)), (Screen::Review, None));
    }

    #[test]
    fn leaving_the_form_closes_the_list() {
        let mut app = picking();
        typed(&mut app, "us");
        app.health(101, 0);
        assert_eq!((app.screen, picker(&app)), (Screen::Paused, None));
        app.health(102, 1);
        assert_eq!(
            (app.screen, picker(&app), app.form.asset),
            (Screen::Ready, None, Asset::Token(WETH))
        );

        submit(&mut app, "0.1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        app.sent(Ok(TxHash::ZERO));
        press(&mut app, KeyCode::Enter);
        app.form.field = Field::Token;
        press(&mut app, KeyCode::Enter);
        assert_eq!(picker(&app), Some(("", 2)));
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.key(ctrl_c), None);
        assert!(app.notice.is_some());
        assert_eq!((app.screen, picker(&app)), (Screen::Ready, None));
    }

    #[test]
    fn a_sent_transfer_is_tracked_to_its_verified_receipt() {
        let hash = b256!("0x1111111111111111111111111111111111111111111111111111111111111111");
        let mut app = ready(Network::Sepolia);
        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.tracking(), None);
        app.sent(Ok(hash));
        assert_eq!(app.tracking(), Some(hash));
        app.tracked(Tracked::Pending);
        app.health(109, 1);
        assert!(!app.sending.as_ref().unwrap().still_pending());
        app.health(110, 1);
        assert!(app.sending.as_ref().unwrap().still_pending());

        assert_eq!(press(&mut app, KeyCode::Char('q')), None);
        assert_eq!(
            app.notice.as_ref().map(|n| n.text.as_str()),
            Some(
                "a transfer is still pending; chibi's outbox rebroadcasts it on the next run. press q again to quit"
            )
        );
        app.tracked(Tracked::Included);
        app.tracked(Tracked::Receipt { success: true });
        assert_eq!(
            app.sending.as_ref().map(|s| &s.state),
            Some(&SendState::Succeeded)
        );
        assert_eq!(app.tracking(), None);
        press(&mut app, KeyCode::Enter);
        assert_eq!((app.screen, app.form.amount.as_str()), (Screen::Ready, ""));
        press(&mut app, KeyCode::Up);
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
    }

    #[test]
    fn balances_refresh_on_a_new_head_on_new_held_pinned_keys_and_while_eth_is_unproven() {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        app.unlocked(Ok(SENDER));
        let now = Instant::now();
        app.startup(Startup::Serving, now);
        app.tick(now + EXCITED_FOR);
        assert!(app.balances_request(100, 3));
        assert!(!app.balances_request(100, 3));
        app.refreshed(vec![(SENDER, Balances::default())]);
        assert!(app.balances_request(100, 3));
        app.refreshed(vec![(
            SENDER,
            Balances {
                eth: Some(eth(3_000)),
                tokens: Vec::new(),
                name: None,
            },
        )]);
        assert!(!app.balances_request(100, 3));
        assert!(app.balances_request(100, 5));
        app.refreshed(vec![(
            SENDER,
            Balances {
                eth: Some(eth(3_000)),
                tokens: vec![(TKN, U256::from(1_500_000))],
                name: None,
            },
        )]);
        assert_eq!(app.assets(), [Asset::Eth, Asset::Token(TKN)]);
        assert!(!app.balances_request(100, 5));
        assert!(app.balances_request(101, 5));
        app.refreshed(Vec::new());
        assert_eq!(app.balance(Asset::Token(TKN)), Some(U256::from(1_500_000)));
        assert!(!app.balances_request(101, 5));
    }

    #[test]
    fn tokens_are_unproven_until_seeded_and_every_pinned_key_is_held() {
        let mut app = ready(Network::Sepolia);
        assert!(app.tokens_unproven());
        app.pinned(5, 5, false);
        assert!(app.tokens_unproven());
        app.pinned(3, 5, true);
        assert!(app.tokens_unproven());
        app.pinned(5, 5, true);
        assert!(!app.tokens_unproven());
    }

    #[test]
    fn a_replaced_or_dropped_transfer_stops_tracking_and_quits_without_a_warning() {
        let hash = b256!("0x2222222222222222222222222222222222222222222222222222222222222222");
        let mut app = ready(Network::Sepolia);
        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        app.sent(Ok(hash));
        app.tracked(Tracked::Pending);
        app.tracked(Tracked::Dropped);
        assert_eq!(
            (app.sending.as_ref().map(|s| &s.state), app.tracking()),
            (Some(&SendState::Dropped), None)
        );
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
        assert_eq!(app.notice, None);
    }

    #[test]
    fn the_quit_warning_ends_with_its_transfer_after_quitting_is_disarmed() {
        let mut app = ready(Network::Sepolia);
        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        app.sent(Ok(b256!(
            "0x5555555555555555555555555555555555555555555555555555555555555555"
        )));
        app.tracked(Tracked::Pending);
        assert_eq!(press(&mut app, KeyCode::Char('q')), None);
        press(&mut app, KeyCode::Char('l'));
        app.tracked(Tracked::Receipt { success: true });
        assert_eq!(
            (app.notice.as_ref().map(|n| n.text.as_str()), app.quit_armed),
            (None, false)
        );
    }

    #[test]
    fn the_quit_warning_ends_with_a_rejected_send() {
        let mut app = ready(Network::Sepolia);
        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(press(&mut app, KeyCode::Char('q')), None);
        assert_eq!(
            app.notice.as_ref().map(|n| n.text.as_str()),
            Some(QUIT_WARNING)
        );
        app.sent(Err("nonce too low".to_owned()));
        assert_eq!(
            (app.notice.as_ref().map(|n| n.text.as_str()), app.quit_armed),
            (None, false)
        );
    }

    #[test]
    fn the_quit_warning_ends_with_its_pending_transfer() {
        let mut app = ready(Network::Sepolia);
        for hash in [
            b256!("0x3333333333333333333333333333333333333333333333333333333333333333"),
            b256!("0x4444444444444444444444444444444444444444444444444444444444444444"),
        ] {
            submit(&mut app, "1", BOB, Ok(FEE));
            press(&mut app, KeyCode::Char('y'));
            app.sent(Ok(hash));
            app.tracked(Tracked::Pending);
            assert_eq!(press(&mut app, KeyCode::Char('q')), None);
            assert_eq!(
                app.notice.as_ref().map(|n| n.text.as_str()),
                Some(
                    "a transfer is still pending; chibi's outbox rebroadcasts it on the next run. press q again to quit"
                )
            );
            app.tracked(Tracked::Receipt { success: true });
            assert_eq!(
                (app.notice.as_ref().map(|n| n.text.as_str()), app.quit_armed),
                (None, false)
            );
            press(&mut app, KeyCode::Enter);
        }

        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        app.sent(Ok(b256!(
            "0x5555555555555555555555555555555555555555555555555555555555555555"
        )));
        app.notice = Some(Notice::persistent(
            NoticeKind::Success,
            "saved the keystore",
        ));
        app.tracked(Tracked::Receipt { success: true });
        assert_eq!(
            app.notice.as_ref().map(|n| n.text.as_str()),
            Some("saved the keystore")
        );
    }

    #[test]
    fn a_failed_receipt_or_a_refused_submission_keeps_the_form() {
        let mut app = ready(Network::Sepolia);
        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        app.sent(Ok(TxHash::ZERO));
        app.tracked(Tracked::Receipt { success: false });
        assert_eq!(
            app.sending.as_ref().map(|s| &s.state),
            Some(&SendState::Failed)
        );
        press(&mut app, KeyCode::Esc);
        assert_eq!((app.screen, app.form.amount.as_str()), (Screen::Ready, "1"));

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('y'));
        app.sent(Err("invalid transaction: nonce too low".to_owned()));
        assert_eq!(
            app.sending.as_ref().map(|s| &s.state),
            Some(&SendState::Rejected(
                "invalid transaction: nonce too low".to_owned()
            ))
        );
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
    }

    #[test]
    fn l_toggles_the_log_pane_and_ctrl_c_quits() {
        let mut app = ready(Network::Sepolia);
        press(&mut app, KeyCode::Char('l'));
        assert!(app.log_drawer.is_open());
        press(&mut app, KeyCode::Char('l'));
        assert!(!app.log_drawer.is_open());
        assert_eq!(
            app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Some(Action::Quit)
        );
    }

    const ANVIL: Address = address!("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266");
    const ANVIL_PHRASE: &str = "test test test test test test test test test test test junk";
    const ANVIL_KEY: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";

    fn setting_up(home: Option<std::path::PathBuf>) -> App {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        app.setup(home);
        app
    }

    fn phrase_words(app: &App) -> Vec<String> {
        app.setup
            .phrase
            .as_ref()
            .expect("a generated phrase")
            .split(' ')
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn the_setup_menu_moves_with_the_arrows_and_esc_quits() {
        let mut app = setting_up(None);
        assert_eq!(app.screen, Screen::Menu);
        assert_eq!(app.setup.choice, Choice::Create);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.setup.choice, Choice::Import);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.setup.choice, Choice::Existing);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.setup.choice, Choice::Watch);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.setup.choice, Choice::Create);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.setup.choice, Choice::Watch);
        assert_eq!(press(&mut app, KeyCode::Char('q')), None);
        assert_eq!(app.screen, Screen::Menu);
        assert_eq!(press(&mut app, KeyCode::Esc), Some(Action::Quit));
    }

    #[test]
    fn creating_backs_up_and_confirms_the_phrase_then_asks_the_password_twice() {
        let mut app = setting_up(None);
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(app.screen, Screen::Backup);
        let words = phrase_words(&app);
        assert_eq!(words.len(), 12);
        assert!(matches!(
            wallet::parse(&words.join(" ")),
            Ok(Secret::Phrase(_))
        ));

        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Confirm);
        let [first, second] = app.setup.asked;
        assert_ne!(first, second);
        assert!(first < 12 && second < 12);
        assert_eq!(app.setup.asking, 0);

        let wrong = if words[first] == "zoo" {
            "abandon"
        } else {
            "zoo"
        };
        typed(&mut app, wrong);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Confirm);
        assert_eq!(app.setup.asking, 0);
        assert_eq!(
            app.setup.error,
            Some(format!(
                "that is not word {}; check what you wrote down",
                first + 1
            ))
        );
        assert!(app.setup.input.is_empty());

        typed(&mut app, &words[first]);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Confirm);
        assert_eq!(app.setup.asking, 1);
        assert_eq!(app.setup.error, None);
        typed(&mut app, &words[second]);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Password);
        assert!(app.setup.phrase.is_none());
        assert_eq!(app.setup.entry, Entry::First);

        typed(&mut app, "password1");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.setup.entry, Entry::Again);
        typed(&mut app, "password2");
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(
            app.setup.error.as_deref(),
            Some("the passwords do not match; enter them again")
        );
        assert_eq!(app.setup.entry, Entry::First);
        assert!(app.password.is_empty() && app.setup.again.is_empty());

        typed(&mut app, "short");
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.setup.error.as_deref(),
            Some("a password needs at least 8 characters")
        );
        assert_eq!(app.setup.entry, Entry::First);
        assert!(app.password.is_empty());

        typed(&mut app, "password1");
        press(&mut app, KeyCode::Enter);
        typed(&mut app, "password1");
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Action::Save));
        assert!(app.setup.saving);
        assert_eq!(app.setup.error, None);
        assert!(app.setup.again.is_empty());
        let Some(Secret::Phrase(phrase)) = app.take_secret() else {
            panic!("the confirmed phrase is the secret");
        };
        assert_eq!(phrase.as_str(), words.join(" "));
        assert_eq!(app.take_password().as_str(), "password1");
        assert_eq!(press(&mut app, KeyCode::Enter), None);

        let path = std::path::PathBuf::from(
            "/cfg/keystores/0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266.json",
        );
        app.saved(ANVIL, &path);
        assert_eq!(app.screen, Screen::Waiting);
        assert_eq!(app.sender, Some(ANVIL));
        assert_eq!(
            app.notice.as_ref().map(|n| n.text.as_str()),
            Some(
                "saved the keystore for 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 to /cfg/keystores/0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266.json"
            )
        );
    }

    #[test]
    fn a_wallet_saved_to_an_unwritable_config_still_goes_on_and_says_how_to_start() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "network = \"mainnet\"\n").unwrap();
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o400)).unwrap();
        let secret =
            wallet::parse("test test test test test test test test test test test junk").unwrap();
        let Ok(wallet::Saved::Unrecorded(signer, path, reason)) =
            wallet::save(&secret, "password1", &config)
        else {
            panic!("the keystore is written but the config is read-only");
        };
        let mut app = setting_up(None);
        app.unrecorded(signer.address(), &path, &config, &reason);
        assert_eq!(app.screen, Screen::Waiting);
        assert_eq!(app.sender, Some(ANVIL));
        assert_eq!(
            app.notice.as_ref().map(|n| n.text.as_str()),
            Some(
                format!(
                    "saved your wallet {ANVIL} to {}, but could not record it in {}: {reason}. start with --keystore {} next time.",
                    path.display(),
                    config.display(),
                    path.display()
                )
                .as_str()
            )
        );
    }

    #[test]
    fn esc_from_the_backup_or_the_confirmation_discards_the_phrase() {
        let mut app = setting_up(None);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Backup);
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.screen, Screen::Menu);
        assert!(app.setup.phrase.is_none());

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Confirm);
        typed(&mut app, "abc");
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.screen, Screen::Menu);
        assert!(app.setup.phrase.is_none());
        assert!(app.setup.input.is_empty());
    }

    #[test]
    fn import_tells_a_key_from_a_phrase_and_says_what_it_expected() {
        for (text, key) in [
            (ANVIL_KEY, true),
            (&ANVIL_KEY[2..], true),
            (ANVIL_PHRASE, false),
            (
                "  Test test TEST test test test test test test test test junk ",
                false,
            ),
        ] {
            let mut app = setting_up(None);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.screen, Screen::Import);
            typed(&mut app, text);
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.screen, Screen::Password, "{text}");
            assert!(app.setup.input.is_empty());
            match app.take_secret() {
                Some(Secret::Key(_)) => assert!(key, "{text}"),
                Some(Secret::Phrase(phrase)) => {
                    assert!(!key, "{text}");
                    assert_eq!(phrase.as_str(), ANVIL_PHRASE);
                }
                None => panic!("no secret for {text}"),
            }
        }

        for (text, expected) in [
            (
                "test test test test test test test test test test test test",
                "the recovery phrase's checksum does not match; check the words and their order",
            ),
            (
                "test test test",
                "a recovery phrase has 12 or 24 words; this has 3",
            ),
            (
                "test test test test test test test test test test test chibi",
                "word 12 is not in the English BIP-39 word list",
            ),
            (
                "0xac0974bec39a17e36ba4a6b4d238ff944bacb478",
                "expected a private key (64 hex digits) or a recovery phrase (12 or 24 words)",
            ),
            (
                "0x0000000000000000000000000000000000000000000000000000000000000000",
                "this is not a valid private key",
            ),
        ] {
            let mut app = setting_up(None);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            typed(&mut app, text);
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.screen, Screen::Import, "{text}");
            assert_eq!(app.setup.error.as_deref(), Some(expected), "{text}");
            assert!(app.setup.input.is_empty());
            assert!(app.take_secret().is_none());
            assert_eq!(press(&mut app, KeyCode::Esc), None);
            assert_eq!(app.screen, Screen::Menu);
        }
    }

    #[test]
    fn an_existing_keystore_must_be_a_file_and_goes_to_unlock() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key.json");
        std::fs::write(&key, "{}").unwrap();
        let missing = dir.path().join("missing.json");
        let mut app = setting_up(Some(dir.path().to_owned()));
        app.setup.choice = Choice::Existing;
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Existing);

        typed(&mut app, &missing.display().to_string());
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(app.screen, Screen::Existing);
        assert_eq!(
            app.setup.error,
            Some(format!("no file at {}", missing.display()))
        );

        app.setup.path.clear();
        typed(&mut app, "key.json");
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(
            app.setup.error.as_deref(),
            Some("enter an absolute path, or one starting with ~/")
        );

        app.setup.path.clear();
        typed(&mut app, "~/key.json");
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Action::Open(key)));
        assert_eq!(app.screen, Screen::Unlock);
        assert_eq!(app.setup.error, None);
    }

    #[test]
    fn a_kept_keystore_asks_its_password_and_a_failed_save_says_why() {
        let path = std::path::PathBuf::from("/cfg/keystores/a.json");
        let mut app = setting_up(None);
        app.kept(ANVIL, &path);
        assert_eq!(app.screen, Screen::Unlock);
        assert_eq!(
            app.notice.as_ref().map(|n| n.text.as_str()),
            Some(
                "a keystore for 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266 is already at /cfg/keystores/a.json and was not overwritten; enter its password"
            )
        );

        let mut app = setting_up(None);
        app.save_failed("disk full");
        assert_eq!(app.screen, Screen::Menu);
        assert_eq!(
            app.setup.error.as_deref(),
            Some("cannot save the keystore: disk full")
        );
    }

    #[test]
    fn up_and_down_move_between_the_two_password_fields() {
        let mut app = setting_up(None);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        typed(
            &mut app,
            "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        );
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Password);

        typed(&mut app, "short");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.setup.entry, Entry::First);
        assert_eq!(
            app.setup.error.as_deref(),
            Some("a password needs at least 8 characters")
        );

        typed(&mut app, "long enough");
        press(&mut app, KeyCode::Down);
        assert_eq!(app.setup.entry, Entry::Again);
        typed(&mut app, "long");
        press(&mut app, KeyCode::Up);
        assert_eq!(app.setup.entry, Entry::First);
        assert_eq!(app.setup.again.as_str(), "");
        assert_eq!(app.password.as_str(), "long enough");

        press(&mut app, KeyCode::Down);
        typed(&mut app, "long enough");
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Action::Save));
    }

    fn watching_setup(addresses: &[Address]) -> App {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        app.watch_list(addresses);
        app.setup(None);
        app
    }

    #[test]
    fn the_menu_offers_watching_last_and_starts_on_it_only_when_something_is_watched() {
        assert_eq!(
            Choice::ALL,
            [
                Choice::Create,
                Choice::Import,
                Choice::Existing,
                Choice::Watch
            ]
        );
        assert_eq!(
            Choice::Watch.label(),
            "just watch balances, without a wallet"
        );
        assert_eq!(watching_setup(&[]).setup.choice, Choice::Create);
        assert_eq!(watching_setup(&[WEIHAN]).setup.choice, Choice::Watch);
    }

    #[test]
    fn choosing_to_watch_what_the_run_watches_starts_the_node_without_a_wallet() {
        let mut app = watching_setup(&[WEIHAN, SENDER]);
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Action::Watch));
        assert_eq!(app.screen, Screen::Waiting);
        assert_eq!(app.sender, None);
        assert_eq!(
            app.watched,
            [(WEIHAN, Balances::default()), (SENDER, Balances::default())]
        );
    }

    #[test]
    fn choosing_to_watch_nothing_asks_for_an_address_and_says_what_it_expected() {
        let mut app = watching_setup(&[]);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.setup.choice, Choice::Watch);
        assert_eq!(press(&mut app, KeyCode::Enter), None);
        assert_eq!(app.screen, Screen::WatchAddress);
        for (text, expected) in [
            ("", "enter the address to watch"),
            (
                "weihan.eth",
                "enter the address; names resolve only once the node runs",
            ),
            ("0x1234", "expected 0x followed by 40 hex digits"),
            (
                "0x3499Ddf9E66b53Ca484554d5309Bf32521AAE5a7",
                "the checksum does not match; check the address, or type it all lowercase",
            ),
            (
                "0x0000000000000000000000000000000000000000",
                "refusing to watch the zero address",
            ),
        ] {
            app.setup.address.clear();
            typed(&mut app, text);
            assert_eq!(press(&mut app, KeyCode::Enter), None, "{text}");
            assert_eq!(app.setup.error.as_deref(), Some(expected), "{text}");
            assert_eq!(app.screen, Screen::WatchAddress);
            assert_eq!(app.setup.address.as_str(), text);
        }
        app.setup.address.clear();
        typed(&mut app, "0x3499ddf9e66b53ca484554d5309bf32521aae5a7");
        assert_eq!(
            press(&mut app, KeyCode::Enter),
            Some(Action::Record(WEIHAN))
        );
        assert_eq!(app.screen, Screen::Waiting);
        assert_eq!(app.sender, None);
        assert_eq!(app.watched, [(WEIHAN, Balances::default())]);
        assert_eq!(app.setup.error, None);
    }

    #[test]
    fn esc_on_the_address_prompt_returns_to_the_menu() {
        let mut app = watching_setup(&[]);
        app.setup.choice = Choice::Watch;
        press(&mut app, KeyCode::Enter);
        typed(&mut app, "0x12");
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.screen, Screen::Menu);
        assert_eq!(app.setup.choice, Choice::Watch);
        assert_eq!(app.setup.address.as_str(), "");
        assert_eq!(press(&mut app, KeyCode::Esc), Some(Action::Quit));
    }

    #[test]
    fn an_address_the_config_cannot_record_is_watched_for_this_run() {
        let mut app = watching_setup(&[]);
        app.setup.choice = Choice::Watch;
        press(&mut app, KeyCode::Enter);
        typed(&mut app, "0x3499ddf9e66b53ca484554d5309bf32521aae5a7");
        press(&mut app, KeyCode::Enter);
        app.unrecorded_address(
            WEIHAN,
            Path::new("/etc/chibi/config.toml"),
            "the file is read-only",
        );
        assert_eq!(app.screen, Screen::Waiting);
        assert_eq!(
            app.notice.as_ref().map(|n| n.text.as_str()),
            Some(
                "watching 0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7 for this run; could not add it to /etc/chibi/config.toml: the file is read-only. add \"0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7\" to addresses in that file to keep watching it"
            )
        );
    }

    #[test]
    fn tab_on_unlock_wipes_the_password_and_watches_instead() {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        app.watch_list(&[WEIHAN]);
        typed(&mut app, "half a password");
        assert_eq!(press(&mut app, KeyCode::Tab), Some(Action::Watch));
        assert!(app.password.is_empty());
        assert_eq!(app.screen, Screen::Waiting);
        assert_eq!(app.sender, None);

        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        typed(&mut app, "half a password");
        assert_eq!(press(&mut app, KeyCode::Tab), None);
        assert!(app.password.is_empty());
        assert_eq!(app.screen, Screen::WatchAddress);
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.screen, Screen::Unlock);
    }

    /// Watching WEIHAN and SENDER, serving with a state peer.
    fn watching() -> App {
        let mut app = watching_setup(&[WEIHAN, SENDER]);
        press(&mut app, KeyCode::Enter);
        let now = Instant::now();
        app.startup(Startup::Serving, now);
        app.tick(now + EXCITED_FOR);
        app.health(100, 1);
        app
    }

    #[test]
    fn serving_while_watching_shows_the_watched_balances_and_q_quits() {
        let mut app = watching();
        assert_eq!(app.screen, Screen::Watching);
        app.health(101, 0);
        assert_eq!(app.screen, Screen::Paused);
        app.health(102, 1);
        assert_eq!(app.screen, Screen::Watching);
        assert_eq!(press(&mut app, KeyCode::Char('l')), None);
        assert!(app.log_drawer.is_open());
        assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Action::Quit));
    }

    #[test]
    fn watching_never_asks_for_an_estimate_a_resolution_or_a_send() {
        let mut app = watching();
        for code in [
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Char('y'),
            KeyCode::Char('1'),
            KeyCode::Tab,
        ] {
            assert_eq!(press(&mut app, code), None);
        }
        app.form.amount.set("1");
        app.form.to.set("weihan.eth");
        assert_eq!(app.resolve_request(Instant::now() + RESOLVE_DEBOUNCE), None);
        app.form.to.set(BOB);
        assert_eq!(app.estimate_request(Instant::now() + QUOTE_DEBOUNCE), None);
        assert_eq!(app.screen, Screen::Watching);
    }

    #[test]
    fn every_watched_address_refreshes_until_its_eth_is_proven() {
        let mut app = watching();
        let held = |eth: Option<U256>| Balances {
            eth,
            tokens: Vec::new(),
            name: None,
        };
        assert!(app.balances_request(100, 3));
        app.refreshed(vec![(SENDER, held(Some(eth(1_000))))]);
        assert_eq!(
            app.watched,
            [(WEIHAN, held(None)), (SENDER, held(Some(eth(1_000))))]
        );
        assert!(app.balances_request(100, 3));
        app.refreshed(vec![
            (SENDER, held(Some(eth(1_000)))),
            (WEIHAN, held(Some(eth(2_000)))),
        ]);
        assert_eq!(
            app.watched,
            [
                (WEIHAN, held(Some(eth(2_000)))),
                (SENDER, held(Some(eth(1_000))))
            ]
        );
        assert!(!app.balances_request(100, 3));
        assert!(app.balances_request(101, 3));
    }

    #[test]
    fn a_repeated_address_is_watched_once_and_stops_refreshing_once_proven() {
        let mut app = watching_setup(&[WEIHAN, SENDER, WEIHAN, SENDER]);
        let held = Balances {
            eth: Some(eth(2_000)),
            tokens: Vec::new(),
            name: None,
        };
        assert_eq!(
            app.watched,
            [(WEIHAN, Balances::default()), (SENDER, Balances::default())]
        );
        assert!(app.balances_request(100, 3));
        app.refreshed(vec![(WEIHAN, held.clone()), (SENDER, held.clone())]);
        assert_eq!(app.watched, [(WEIHAN, held.clone()), (SENDER, held)]);
        assert!(!app.balances_request(100, 3));
    }

    fn with_history(mut app: App) -> App {
        app.history = Some(HistoryCache::default());
        app
    }

    fn history_open(app: &App) -> bool {
        app.history_shown()
    }

    /// The entry of block `number`, with three detail lines.
    fn entry(number: u64) -> activity::Entry {
        activity::Entry {
            key: activity::EntryKey {
                number,
                at: chibi_core::history::At::Tx(0),
                nth: 0,
            },
            hash: Some(TxHash::with_last_byte(u8::try_from(number % 256).unwrap())),
            counterparty: Some(parse_address(BOB).unwrap()),
            cells: activity::Cells {
                block: number.to_string(),
                ..activity::Cells::default()
            },
            warning: false,
            detail: (0..3)
                .map(|n| activity::DetailLine::Text(format!("line {n}")))
                .collect(),
        }
    }

    /// Entries of blocks `newest` down to `oldest`.
    fn history_of(newest: u64, oldest: u64) -> HistoryLines {
        HistoryLines {
            coverage: "history since block 100 · gaps: none · no sends found".to_owned(),
            entries: (oldest..=newest).rev().map(entry).collect(),
        }
    }

    fn history_lines(entries: u64) -> HistoryLines {
        history_of(entries, 1)
    }

    fn selected(app: &App) -> Option<usize> {
        app.history.as_ref().map(|pane| pane.selected)
    }

    #[test]
    fn h_opens_and_closes_the_history_pane_on_ready_and_watching_and_esc_closes_it() {
        for mut app in [
            with_history(ready(Network::Sepolia)),
            with_history(watching()),
        ] {
            let screen = app.screen;
            assert_eq!(press(&mut app, KeyCode::Char('h')), None);
            assert!(history_open(&app) && app.history_shown(), "{screen:?}");
            assert_eq!(press(&mut app, KeyCode::Char('h')), None);
            assert!(!history_open(&app) && !app.history_shown(), "{screen:?}");
            press(&mut app, KeyCode::Char('h'));
            assert_eq!(press(&mut app, KeyCode::Esc), None);
            assert!(!history_open(&app), "{screen:?}");
            assert_eq!(app.screen, screen);
        }
    }

    #[test]
    fn h_types_into_the_to_field_instead_of_opening_history() {
        let mut app = with_history(ready(Network::Sepolia));
        app.form.field = Field::To;
        assert_eq!(press(&mut app, KeyCode::Char('h')), None);
        assert_eq!((app.form.to.as_str(), history_open(&app)), ("h", false));
        assert!(!app.history_shown());
    }

    #[test]
    fn without_history_h_does_nothing_on_ready_but_types_into_the_to_field() {
        let mut app = ready(Network::Sepolia);
        let form = app.form.clone();
        assert_eq!(press(&mut app, KeyCode::Char('h')), None);
        assert_eq!(app.form, form);
        assert!(app.history.is_none() && !app.history_shown());
        app.form.field = Field::To;
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.form.to.as_str(), "h");
    }

    #[test]
    fn up_and_down_move_the_history_selection_and_stop_at_the_ends() {
        let mut app = with_history(watching());
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.history_request(false), Some(WEIHAN));
        app.history_read(WEIHAN, Some(history_lines(3)));
        press(&mut app, KeyCode::Up);
        assert_eq!(selected(&app), Some(0));
        for _ in 0..5 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(selected(&app), Some(2));
        press(&mut app, KeyCode::Up);
        assert_eq!(selected(&app), Some(1));
        assert_eq!(app.watch_selected, 0);
    }

    #[test]
    fn the_selection_stays_on_its_entry_across_a_refresh_and_on_its_index_once_it_is_gone() {
        let mut app = with_history(watching());
        press(&mut app, KeyCode::Char('h'));
        app.history_request(false);
        app.history_read(WEIHAN, Some(history_of(13, 10)));
        press(&mut app, KeyCode::Down);
        assert_eq!(selected(&app), Some(1));

        app.history_request(true);
        app.history_read(WEIHAN, Some(history_of(14, 10)));
        assert_eq!(selected(&app), Some(2));

        app.history_request(true);
        let mut gone = history_of(14, 10);
        gone.entries.remove(2);
        app.history_read(WEIHAN, Some(gone));
        assert_eq!(selected(&app), Some(2));

        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        app.history_request(true);
        app.history_read(WEIHAN, Some(history_of(2, 1)));
        assert_eq!(selected(&app), Some(1));
    }

    #[test]
    fn history_is_read_on_the_send_form_and_the_watch_screen_with_the_pane_closed() {
        let mut app = with_history(ready(Network::Sepolia));
        app.form.field = Field::To;
        assert_eq!(app.history_request(false), Some(SENDER));
        app.history_read(SENDER, Some(history_lines(1)));
        assert_eq!(app.history_request(false), None);
        assert_eq!(app.history_request(true), Some(SENDER));

        let mut app = with_history(watching());
        assert!(!history_open(&app));
        assert_eq!(app.history_request(false), Some(WEIHAN));
        app.history_read(WEIHAN, Some(history_lines(1)));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.history_request(false), Some(SENDER));

        let mut app = with_history(ready(Network::Sepolia));
        submit(&mut app, "1", BOB, Ok(FEE));
        assert_eq!(app.screen, Screen::Review);
        assert_eq!(app.history_request(true), None);
    }

    #[test]
    fn history_is_read_for_the_account_in_view() {
        let mut app = with_history(watching());
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.history_request(false), Some(WEIHAN));
        assert_eq!(app.history_request(true), None);
        app.history_read(WEIHAN, Some(history_lines(2)));
        assert_eq!(app.history_request(false), None);
        assert_eq!(app.history_request(true), Some(WEIHAN));
        app.history_read(WEIHAN, None);
        assert_eq!(
            app.history.as_ref().and_then(|pane| pane.read.clone()),
            Some((WEIHAN, history_lines(2)))
        );
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.history_request(false), Some(SENDER));

        let mut app = with_history(ready(Network::Sepolia));
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.history_request(false), Some(SENDER));
        assert_eq!(ready(Network::Sepolia).history_request(true), None);
    }

    fn mode(app: &App) -> Option<HistoryView> {
        app.history_view()
    }

    #[test]
    fn enter_opens_the_selected_entrys_details_esc_or_backspace_goes_back_and_h_closes() {
        let mut app = with_history(watching());
        press(&mut app, KeyCode::Char('h'));
        app.history_request(false);
        app.history_read(
            WEIHAN,
            Some(HistoryLines {
                coverage: String::new(),
                entries: Vec::new(),
            }),
        );
        press(&mut app, KeyCode::Enter);
        assert_eq!(mode(&app), Some(HistoryView::List));

        app.history_request(true);
        app.history_read(WEIHAN, Some(history_lines(3)));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert_eq!(mode(&app), Some(HistoryView::Detail { first: 0 }));
        press(&mut app, KeyCode::Esc);
        assert_eq!(
            (mode(&app), selected(&app)),
            (Some(HistoryView::List), Some(1))
        );
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(
            (mode(&app), selected(&app)),
            (Some(HistoryView::List), Some(1))
        );
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(mode(&app), None);
        assert_eq!(app.watch_selected, 0);
    }

    #[test]
    fn enter_opens_no_details_while_the_account_in_view_is_still_being_read() {
        let mut app = with_history(watching());
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.history_request(false), Some(WEIHAN));
        app.history_read(WEIHAN, Some(history_lines(2)));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.history_account(), Some(SENDER));
        press(&mut app, KeyCode::Enter);
        assert_eq!(mode(&app), Some(HistoryView::List));
    }

    #[test]
    fn opening_the_history_pane_selects_the_newest_entry() {
        let mut app = with_history(watching());
        press(&mut app, KeyCode::Char('h'));
        app.history_request(false);
        app.history_read(WEIHAN, Some(history_of(12, 10)));
        press(&mut app, KeyCode::Down);
        assert_eq!(selected(&app), Some(1));
        press(&mut app, KeyCode::Char('h'));
        app.history_request(true);
        app.history_read(WEIHAN, Some(history_of(13, 10)));
        assert_eq!(selected(&app), Some(2));
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(selected(&app), Some(0));
    }

    #[test]
    fn details_stay_open_across_a_refresh_until_their_entry_is_gone() {
        let mut app = with_history(watching());
        press(&mut app, KeyCode::Char('h'));
        app.history_request(false);
        app.history_read(WEIHAN, Some(history_of(12, 10)));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        app.history_request(true);
        app.history_read(WEIHAN, Some(history_of(13, 10)));
        assert_eq!(
            (mode(&app), selected(&app)),
            (Some(HistoryView::Detail { first: 0 }), Some(2))
        );
        app.history_request(true);
        app.history_read(WEIHAN, Some(history_of(13, 11)));
        assert_eq!(
            (mode(&app), selected(&app)),
            (Some(HistoryView::Detail { first: 0 }), Some(2))
        );
        app.history_request(true);
        app.history_read(WEIHAN, Some(history_of(14, 13)));
        assert_eq!(
            (mode(&app), selected(&app)),
            (Some(HistoryView::List), Some(1))
        );
    }

    /// A history-on app on Sending, its transfer's receipt verified, so Enter or Esc on the
    /// screen itself clears the form and goes back to it.
    fn sent_transfer() -> App {
        let mut app = with_history(ready(Network::Sepolia));
        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        app.sent(Ok(TxHash::ZERO));
        app.tracked(Tracked::Receipt { success: true });
        assert_eq!(app.screen, Screen::Sending);
        app
    }

    #[test]
    fn the_history_list_and_details_over_a_sent_transfer_take_every_key_until_closed() {
        let mut app = sent_transfer();
        let (form, sending) = (app.form.clone(), app.sending.clone());
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.history_request(false), Some(SENDER));
        app.history_read(SENDER, Some(history_lines(2)));
        press(&mut app, KeyCode::Enter);
        assert_eq!(mode(&app), Some(HistoryView::Detail { first: 0 }));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(mode(&app), Some(HistoryView::List));
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(mode(&app), None);
        assert_eq!(
            (app.screen, &app.form, &app.sending),
            (Screen::Sending, &form, &sending)
        );
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Ready);
    }

    #[test]
    fn esc_over_a_sent_transfer_closes_only_the_history_list_or_details() {
        let mut app = sent_transfer();
        let (form, sending) = (app.form.clone(), app.sending.clone());
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.history_request(false), Some(SENDER));
        app.history_read(SENDER, Some(history_lines(2)));
        press(&mut app, KeyCode::Esc);
        assert_eq!(mode(&app), None);
        assert_eq!(
            (app.screen, &app.form, &app.sending),
            (Screen::Sending, &form, &sending)
        );
        press(&mut app, KeyCode::Char('h'));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        assert_eq!(mode(&app), Some(HistoryView::List));
        press(&mut app, KeyCode::Esc);
        assert_eq!(mode(&app), None);
        assert_eq!(
            (app.screen, &app.form, &app.sending),
            (Screen::Sending, &form, &sending)
        );
    }

    #[test]
    fn enter_on_an_empty_history_list_over_a_sent_transfer_does_nothing() {
        let mut app = sent_transfer();
        let (form, sending) = (app.form.clone(), app.sending.clone());
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.history_request(false), Some(SENDER));
        app.history_read(
            SENDER,
            Some(HistoryLines {
                coverage: String::new(),
                entries: Vec::new(),
            }),
        );
        press(&mut app, KeyCode::Enter);
        assert_eq!(mode(&app), Some(HistoryView::List));
        assert_eq!(
            (app.screen, &app.form, &app.sending),
            (Screen::Sending, &form, &sending)
        );
    }

    #[test]
    fn h_does_not_open_history_on_review() {
        let mut app = with_history(ready(Network::Sepolia));
        submit(&mut app, "1", BOB, Ok(FEE));
        assert_eq!(app.screen, Screen::Review);
        press(&mut app, KeyCode::Char('h'));
        assert!(!history_open(&app));
    }

    #[test]
    fn uppercase_max_and_review_y_n_are_accepted() {
        let mut app = ready(Network::Sepolia);
        submit(&mut app, "MAX", BOB, Ok(FEE));
        assert_eq!(app.screen, Screen::Review);
        let review = app.review.as_ref().expect("MAX submits to review");
        assert_eq!(review.draft.amount, eth(3_000) - FEE.max_cost());
        assert_eq!(press(&mut app, KeyCode::Char('N')), None);
        assert_eq!(app.screen, Screen::Ready);

        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Review);
        assert!(matches!(
            press(&mut app, KeyCode::Char('Y')),
            Some(Action::Send(..))
        ));
        assert_eq!(app.screen, Screen::Sending);
    }

    #[test]
    fn cursor_navigation_and_mid_string_editing_work_in_to_and_password_fields() {
        let mut app = ready(Network::Sepolia);
        app.form.field = Field::To;
        typed(&mut app, "wei.eth");
        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        typed(&mut app, "han");
        assert_eq!(app.form.to.as_str(), "weihan.eth");
        press(&mut app, KeyCode::Delete);
        assert_eq!(app.form.to.as_str(), "weihaneth");
        press(&mut app, KeyCode::Char('.'));
        assert_eq!(app.form.to.as_str(), "weihan.eth");
        app.key(ctrl('a'));
        app.key(ctrl('k'));
        assert_eq!(app.form.to.as_str(), "");

        typed(&mut app, "alpha beta");
        app.key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        app.key(ctrl('d'));
        assert_eq!(app.form.to.as_str(), "alpha eta");
        app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL));
        typed(&mut app, "!");
        assert_eq!(app.form.to.as_str(), "alpha eta!");

        let mut unlock = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        typed(&mut unlock, "one two");
        unlock.key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL));
        unlock.key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
        press(&mut unlock, KeyCode::Char('3'));
        assert_eq!(unlock.password.as_str(), "one two3");
        press(&mut unlock, KeyCode::Left);
        press(&mut unlock, KeyCode::Backspace);
        assert_eq!(unlock.password.as_str(), "one tw3");
        unlock.key(ctrl('a'));
        press(&mut unlock, KeyCode::Delete);
        assert_eq!(unlock.password.as_str(), "ne tw3");
        unlock.key(ctrl('e'));
        press(&mut unlock, KeyCode::Char('!'));
        assert_eq!(unlock.password.as_str(), "ne tw3!");
    }

    #[test]
    fn paste_handles_multiline_import_phrases_form_fields_and_picker() {
        let now = Instant::now();
        let mut setup = setting_up(None);
        setup.screen = Screen::Import;
        setup.paste(
            "test test test test\ntest test test test\r\ntest test test junk\n",
            now,
        );
        assert_eq!(press(&mut setup, KeyCode::Enter), None);
        assert_eq!(setup.screen, Screen::Password);
        assert!(setup.setup.error.is_none());

        setup.paste("hunter22\r\n", now);
        assert_eq!(press(&mut setup, KeyCode::Enter), None);
        setup.paste("hunter22\n", now);
        assert_eq!(press(&mut setup, KeyCode::Enter), Some(Action::Save));

        let mut app = ready(Network::Sepolia);
        app.form.amount_error = Some("stale".to_owned());
        app.paste("  1.25 ETH\n", now);
        assert_eq!(app.form.amount.as_str(), "1.25");
        assert_eq!(app.form.amount_error, None);

        app.form.field = Field::To;
        app.form.to_error = Some("stale".to_owned());
        app.paste(&format!("{BOB}\r\n"), now);
        assert_eq!(app.form.to.as_str(), BOB);
        assert_eq!(app.form.to_error, None);

        app.form.field = Field::Token;
        press(&mut app, KeyCode::Enter);
        app.paste("tk\n", now);
        let picker = picker_ref(&app).unwrap();
        assert_eq!(picker.filter.as_str(), "tk");
        assert_eq!(picker.highlighted, Asset::Token(TKN));
        press(&mut app, KeyCode::Esc);

        let mut hist = with_history(ready(Network::Sepolia));
        press(&mut hist, KeyCode::Char('h'));
        hist.paste("123", now);
        assert_eq!(hist.form.amount.as_str(), "");
    }

    #[test]
    fn erc20_transfer_refuses_when_eth_balance_cannot_cover_max_fee_or_is_unproven() {
        let mut app = ready(Network::Sepolia);
        app.form.asset = Asset::Token(TKN);
        app.balances(Balances {
            eth: Some(U256::from(1_000)),
            tokens: vec![(TKN, U256::from(1_500_000))],
            name: None,
        });
        submit(&mut app, "1", BOB, Ok(FEE));
        assert_eq!(app.screen, Screen::Ready);
        assert_eq!(
            errors(&app),
            [
                Some(
                    "your ETH balance of 0.000000000000001 ETH does not cover the max fee 0.00005775 ETH"
                ),
                None,
                None
            ]
        );

        let mut max_app = ready(Network::Sepolia);
        max_app.form.asset = Asset::Token(TKN);
        max_app.balances(Balances {
            eth: Some(U256::from(1_000)),
            tokens: vec![(TKN, U256::from(1_500_000))],
            name: None,
        });
        submit(&mut max_app, "max", BOB, Ok(FEE));
        assert_eq!(max_app.screen, Screen::Ready);
        assert_eq!(
            errors(&max_app),
            [
                Some(
                    "your ETH balance of 0.000000000000001 ETH does not cover the max fee 0.00005775 ETH"
                ),
                None,
                None
            ]
        );

        let mut unproven = ready(Network::Sepolia);
        unproven.form.asset = Asset::Token(TKN);
        unproven.balances(Balances {
            eth: None,
            tokens: vec![(TKN, U256::from(1_500_000))],
            name: None,
        });
        submit(&mut unproven, "1", BOB, Ok(FEE));
        assert_eq!(unproven.screen, Screen::Ready);
        assert_eq!(
            errors(&unproven),
            [
                Some("your ETH balance for gas is not proven yet"),
                None,
                None
            ]
        );
    }

    #[test]
    fn esc_on_unlock_returns_to_existing_when_opened_via_setup() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key.json");
        std::fs::write(&key, "{}").unwrap();
        let mut app = setting_up(Some(dir.path().to_owned()));
        app.setup.choice = Choice::Existing;
        press(&mut app, KeyCode::Enter);
        typed(&mut app, "~/key.json");
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Action::Open(key)));
        assert_eq!(app.screen, Screen::Unlock);
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.screen, Screen::Existing);
    }

    #[test]
    fn rapid_typing_debounces_quotes_and_ens_and_drops_stale_completions() {
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        app.form.field = Field::To;
        app.paste(BOB, t0);
        app.form.field = Field::Amount;
        app.key_at(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE), t0);
        assert_eq!(app.next_deadline(true), Some(t0 + QUOTE_DEBOUNCE));
        assert!(app.is_estimating());
        assert_eq!(app.estimate_request(t0 + Duration::from_millis(249)), None);

        let t1 = t0 + Duration::from_millis(100);
        app.key_at(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE), t1);
        app.key_at(KeyEvent::new(KeyCode::Char('5'), KeyModifiers::NONE), t1);
        assert_eq!(app.next_deadline(true), Some(t1 + QUOTE_DEBOUNCE));
        assert_eq!(app.estimate_request(t0 + QUOTE_DEBOUNCE), None);

        let t2 = t1 + QUOTE_DEBOUNCE;
        let (first_id, first_quote) = app.estimate_request(t2).unwrap();
        assert_eq!(
            first_quote,
            Quote::Exact(Draft {
                asset: Asset::Eth,
                to: parse_address(BOB).unwrap(),
                amount: eth(1_500),
            })
        );

        app.key_at(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), t2);
        app.key_at(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE), t2);
        let t3 = t2 + QUOTE_DEBOUNCE;
        let (second_id, second_quote) = app.estimate_request(t3).unwrap();
        assert_ne!(first_id, second_id);
        let stale_draft = Draft {
            asset: Asset::Eth,
            to: parse_address(BOB).unwrap(),
            amount: eth(1_500),
        };
        app.estimated(
            first_id,
            Ok(Quoted {
                draft: stale_draft,
                fee: FEE,
            }),
        );
        assert!(matches!(
            app.quote,
            QuoteState::InFlight { id, .. } if id == second_id
        ));
        assert_eq!(app.fee(), None);

        let fresh_draft = match second_quote {
            Quote::Exact(draft) => draft,
            Quote::MaxEth { .. } => unreachable!(),
        };
        app.estimated(
            second_id,
            Ok(Quoted {
                draft: fresh_draft,
                fee: FEE,
            }),
        );
        assert_eq!(app.fee(), Some(Ok(&FEE)));
        assert!(!app.is_estimating());

        app.key_at(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE), t3);
        app.key_at(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE), t3);
        assert_eq!(app.estimate_request(t3), None);
        app.key_at(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), t3);
        assert!(app.estimate_request(t3).is_some());
    }

    #[test]
    fn zero_over_balance_and_unproven_amounts_never_request_a_quote() {
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        app.form.field = Field::To;
        app.paste(BOB, t0);
        app.form.field = Field::Amount;

        for bad in ["0", "0.000", "3.1", "999"] {
            app.form.amount.clear();
            app.paste(bad, t0);
            assert_eq!(app.quote, QuoteState::Idle, "{bad}");
            assert!(!app.is_estimating(), "{bad}");
            assert_eq!(app.estimate_request(t0 + QUOTE_DEBOUNCE), None, "{bad}");
        }

        app.balances_at(
            Balances {
                eth: None,
                tokens: Vec::new(),
                name: None,
            },
            t0,
        );
        app.form.amount.clear();
        app.paste("1", t0);
        assert_eq!(app.quote, QuoteState::Idle);
        assert!(!app.is_estimating());
        assert_eq!(app.estimate_request(t0 + QUOTE_DEBOUNCE), None);
    }

    #[test]
    fn head_advance_keeps_previous_fee_displayed_while_refreshing_in_flight() {
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        app.form.field = Field::Amount;
        app.paste("1", t0);
        app.form.field = Field::To;
        app.paste(BOB, t0);
        let (first_id, first_quote) = app.estimate_request(t0).unwrap();
        let draft = match first_quote {
            Quote::Exact(draft) => draft,
            Quote::MaxEth { .. } => unreachable!(),
        };
        app.estimated(first_id, Ok(Quoted { draft, fee: FEE }));
        assert_eq!(app.fee(), Some(Ok(&FEE)));

        let t1 = t0 + Duration::from_secs(12);
        app.health_at(101, 1, 1, t1);
        assert_eq!(app.fee(), Some(Ok(&FEE)));
        assert!(!app.is_estimating());

        let (second_id, second_quote) = app.estimate_request(t1).unwrap();
        assert_ne!(first_id, second_id);
        assert_eq!(second_quote, first_quote);
        assert_eq!(app.fee(), Some(Ok(&FEE)));
        assert!(!app.is_estimating());

        let updated = Fee {
            max_fee_per_gas: 3_000_000_000,
            ..FEE
        };
        app.estimated(
            second_id,
            Ok(Quoted {
                draft,
                fee: updated,
            }),
        );
        assert_eq!(app.fee(), Some(Ok(&updated)));
    }

    #[test]
    fn unlocking_and_saving_ignore_all_keys_except_ctrl_c() {
        let mut app = App::new(Network::Sepolia, SEPOLIA_ID, REGISTRY, false);
        typed(&mut app, "hunter2");
        assert_eq!(press(&mut app, KeyCode::Enter), Some(Action::Unlock));
        assert!(app.unlocking);
        for key in [
            KeyCode::Esc,
            KeyCode::Tab,
            KeyCode::Enter,
            KeyCode::Char('x'),
            KeyCode::Backspace,
        ] {
            assert_eq!(press(&mut app, key), None, "{key:?}");
        }
        assert_eq!(app.screen, Screen::Unlock);
        assert_eq!(app.key(ctrl('c')), Some(Action::Quit));

        let mut setup = setting_up(None);
        setup.screen = Screen::Password;
        setup.setup.saving = true;
        for key in [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('a')] {
            assert_eq!(press(&mut setup, key), None, "{key:?}");
        }
        assert_eq!(setup.screen, Screen::Password);
        assert_eq!(setup.key(ctrl('c')), Some(Action::Quit));
    }

    #[test]
    fn t_returns_to_sending_from_ready_and_paused_but_types_in_to_and_picker() {
        let hash = b256!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        assert_eq!(press(&mut app, KeyCode::Char('t')), None);
        assert_eq!(app.screen, Screen::Ready);

        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        app.sent_at(Ok(hash), t0);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Ready);

        app.form.field = Field::To;
        app.form.to.clear();
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.screen, Screen::Ready);
        assert_eq!(app.form.to.as_str(), "t");

        app.form.field = Field::Token;
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.screen, Screen::Ready);
        assert_eq!(picker_ref(&app).map(|p| p.filter.as_str()), Some("t"));
        press(&mut app, KeyCode::Esc);

        app.form.field = Field::Amount;
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.screen, Screen::Sending);

        app.health_at(101, 4, 0, t0);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.screen, Screen::Paused);
        press(&mut app, KeyCode::Char('t'));
        assert_eq!(app.screen, Screen::Sending);
    }

    #[test]
    fn background_settlement_emits_one_expiring_toast_and_esc_dismisses_persistent_notice() {
        let hash = b256!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        app.sent_at(Ok(hash), t0);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.screen, Screen::Ready);

        let t1 = t0 + Duration::from_secs(12);
        app.tracked_at(Tracked::Receipt { success: true }, t1);
        let notice = app.notice.clone().expect("settlement toast");
        assert_eq!(notice.kind, NoticeKind::Success);
        assert_eq!(notice.expires_at, Some(t1 + TOAST_DURATION));
        assert_eq!(app.next_deadline(true), Some(t1 + TOAST_DURATION));

        let t2 = t1 + Duration::from_secs(1);
        app.tracked_at(Tracked::Receipt { success: true }, t2);
        assert_eq!(app.notice.as_ref(), Some(&notice));

        app.poll_timers(t1 + TOAST_DURATION - Duration::from_millis(1));
        assert!(app.notice.is_some());
        app.poll_timers(t1 + TOAST_DURATION);
        assert_eq!(app.notice, None);

        let mut failed = ready(Network::Sepolia);
        submit(&mut failed, "1", BOB, Ok(FEE));
        press(&mut failed, KeyCode::Char('y'));
        failed.sent_at(Ok(hash), t0);
        press(&mut failed, KeyCode::Esc);
        failed.tracked_at(Tracked::Receipt { success: false }, t1);
        assert_eq!(
            failed.notice.as_ref().map(|n| n.kind),
            Some(NoticeKind::Error)
        );

        let mut dropped = ready(Network::Sepolia);
        submit(&mut dropped, "1", BOB, Ok(FEE));
        press(&mut dropped, KeyCode::Char('y'));
        dropped.sent_at(Ok(hash), t0);
        press(&mut dropped, KeyCode::Esc);
        dropped.tracked_at(Tracked::Dropped, t1);
        assert_eq!(
            dropped.notice.as_ref().map(|n| n.kind),
            Some(NoticeKind::Warn)
        );

        app.notice = Some(Notice::persistent(NoticeKind::Warn, "config is read-only"));
        assert_eq!(app.next_deadline(true), None);
        app.poll_timers(t1 + Duration::from_secs(60));
        assert!(app.notice.is_some());
        assert_eq!(press(&mut app, KeyCode::Esc), None);
        assert_eq!(app.notice, None);
    }

    #[test]
    fn receive_modal_copies_address_rpc_and_ens_with_shortcuts_and_cursor() {
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        app.telemetry.rpc_url = Some("http://127.0.0.1:8545".to_owned());
        app.balances_at(
            Balances {
                name: Some("weihan.eth".to_owned()),
                ..app.balances.clone()
            },
            t0,
        );

        app.key_at(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), t0);
        assert_eq!(
            app.overlay,
            Overlay::Receive(ReceiveModal {
                account: SENDER,
                ens_name: Some("weihan.eth".to_owned()),
                selected: 0,
            })
        );

        app.key_at(KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE), t0);
        assert_eq!(
            app.pending_clipboard,
            Some(ClipboardWrite {
                seq: 1,
                text: SENDER.to_checksum(None),
            })
        );
        assert_eq!(
            app.notice.as_ref().map(|n| (n.kind, n.text.as_str())),
            Some((NoticeKind::Success, "copied address"))
        );

        app.key_at(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE), t0);
        assert_eq!(
            app.pending_clipboard,
            Some(ClipboardWrite {
                seq: 2,
                text: "http://127.0.0.1:8545".to_owned(),
            })
        );

        app.key_at(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE), t0);
        assert_eq!(
            app.pending_clipboard,
            Some(ClipboardWrite {
                seq: 3,
                text: "weihan.eth".to_owned(),
            })
        );

        app.key_at(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), t0);
        app.key_at(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), t0);
        assert_eq!(
            app.pending_clipboard,
            Some(ClipboardWrite {
                seq: 4,
                text: "http://127.0.0.1:8545".to_owned(),
            })
        );

        app.key_at(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), t0);
        assert_eq!(app.overlay, Overlay::None);
    }

    #[test]
    fn help_modal_opens_with_question_mark_and_f1_including_from_to_field_and_scrolls() {
        let mut app = ready(Network::Sepolia);
        app.form.field = Field::To;
        press(&mut app, KeyCode::Char('?'));
        assert_eq!(app.form.to.as_str(), "?");
        assert_eq!(app.overlay, Overlay::None);

        press(&mut app, KeyCode::F(1));
        assert_eq!(app.overlay, Overlay::Help { scroll: 0 });
        app.set_help_end(15);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.overlay, Overlay::Help { scroll: 1 });
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.overlay, Overlay::Help { scroll: 11 });
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.overlay, Overlay::Help { scroll: 15 });
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.overlay, Overlay::Help { scroll: 0 });
        press(&mut app, KeyCode::F(1));
        assert_eq!(app.overlay, Overlay::None);

        app.form.field = Field::Amount;
        press(&mut app, KeyCode::Char('?'));
        assert_eq!(app.overlay, Overlay::Help { scroll: 0 });
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.overlay, Overlay::None);
    }

    #[test]
    fn log_drawer_scrolls_preserves_offset_on_unfocus_and_unfocuses_when_overlay_opens() {
        let mut app = ready(Network::Sepolia);
        assert_eq!(app.log_drawer, LogDrawer::Closed);

        press(&mut app, KeyCode::Char('L'));
        assert_eq!(
            app.log_drawer,
            LogDrawer::Open {
                offset_from_bottom: 0,
                focused: true,
            }
        );
        app.set_log_end(990);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.log_drawer.offset_from_bottom(), 1);
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.log_drawer.offset_from_bottom(), 11);
        press(&mut app, KeyCode::Home);
        assert_eq!(app.log_drawer.offset_from_bottom(), 990);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.log_drawer.offset_from_bottom(), 989);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.log_drawer.offset_from_bottom(), 979);

        press(&mut app, KeyCode::Esc);
        assert_eq!(
            app.log_drawer,
            LogDrawer::Open {
                offset_from_bottom: 979,
                focused: false,
            }
        );

        press(&mut app, KeyCode::Char('L'));
        assert!(app.log_drawer.is_focused());
        press(&mut app, KeyCode::Char('?'));
        assert_eq!(app.overlay, Overlay::Help { scroll: 0 });
        assert_eq!(
            app.log_drawer,
            LogDrawer::Open {
                offset_from_bottom: 979,
                focused: false,
            }
        );
        press(&mut app, KeyCode::Esc);

        press(&mut app, KeyCode::Char('L'));
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.log_drawer.offset_from_bottom(), 0);
        app.key(ctrl('l'));
        assert_eq!(app.log_drawer, LogDrawer::Closed);
    }

    #[test]
    fn watching_cursor_updates_history_account_copy_and_receive() {
        let addrs: Vec<Address> = (1..=15).map(Address::with_last_byte).collect();
        let mut app = with_history(watching_setup(&addrs));
        press(&mut app, KeyCode::Enter);
        let t0 = Instant::now();
        app.startup(Startup::Serving, t0);
        app.tick(t0 + EXCITED_FOR);
        app.health(100, 1);

        assert_eq!(app.watch_selected, 0);
        assert_eq!(app.history_account(), Some(addrs[0]));
        assert_eq!(app.history_request(false), Some(addrs[0]));
        app.history_read(addrs[0], Some(history_lines(2)));

        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.watch_selected, 1);
        assert_eq!(app.history_account(), Some(addrs[1]));
        assert_eq!(app.history_request(false), Some(addrs[1]));
        app.history_read(addrs[1], Some(history_lines(1)));

        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.watch_selected, 11);
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.watch_selected, 14);
        assert_eq!(app.history_account(), Some(addrs[14]));

        app.key_at(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE), t0);
        assert_eq!(
            app.pending_clipboard.as_ref().map(|w| w.text.as_str()),
            Some(addrs[14].to_checksum(None).as_str())
        );
        app.key_at(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), t0);
        assert_eq!(
            app.overlay,
            Overlay::Receive(ReceiveModal {
                account: addrs[14],
                ens_name: None,
                selected: 0,
            })
        );
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.watch_selected, 0);
    }

    #[test]
    fn history_opens_while_paused_and_supports_vim_and_page_navigation() {
        let mut app = with_history(ready(Network::Sepolia));
        app.health(101, 0);
        assert_eq!(app.screen, Screen::Paused);

        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.overlay, Overlay::History(HistoryView::List));
        assert_eq!(app.history_request(false), Some(SENDER));
        app.history_read(SENDER, Some(history_lines(25)));

        press(&mut app, KeyCode::Char('j'));
        assert_eq!(selected(&app), Some(1));
        press(&mut app, KeyCode::PageDown);
        assert_eq!(selected(&app), Some(11));
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(selected(&app), Some(24));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(selected(&app), Some(0));

        press(&mut app, KeyCode::Enter);
        app.set_detail_end(20);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.overlay,
            Overlay::History(HistoryView::Detail { first: 1 })
        );
        press(&mut app, KeyCode::PageDown);
        assert_eq!(
            app.overlay,
            Overlay::History(HistoryView::Detail { first: 11 })
        );
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(
            app.overlay,
            Overlay::History(HistoryView::Detail { first: 20 })
        );
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(
            app.overlay,
            Overlay::History(HistoryView::Detail { first: 0 })
        );
    }

    #[test]
    fn detail_c_e_s_shortcuts_work_and_bait_or_watch_mode_blocks_s() {
        let t0 = Instant::now();
        let hash = b256!("0x1111111111111111111111111111111111111111111111111111111111111111");
        let friend = parse_address(BOB).unwrap();
        let mut normal = entry(10);
        normal.hash = Some(hash);
        normal.counterparty = Some(friend);

        let mut bait = entry(9);
        bait.hash = Some(hash);
        bait.warning = true;
        bait.counterparty = None;

        let mut app = with_history(ready(Network::Sepolia));
        app.form.amount_error = Some("stale".to_owned());
        app.form.to_error = Some("stale".to_owned());
        app.form.fee_error = Some("stale".to_owned());
        press(&mut app, KeyCode::Char('h'));
        app.history_request(false);
        app.history_read(
            SENDER,
            Some(HistoryLines {
                coverage: "history".to_owned(),
                entries: vec![normal.clone(), bait],
            }),
        );

        app.key_at(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE), t0);
        assert_eq!(
            app.pending_clipboard.as_ref().map(|w| w.text.as_str()),
            Some(hash.to_string().as_str())
        );

        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(!app.can_send_to_counterparty());
        app.key_at(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), t0);
        assert_eq!(
            app.overlay,
            Overlay::History(HistoryView::Detail { first: 0 })
        );
        assert_eq!(app.form.to.as_str(), "");

        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Enter);
        assert!(app.can_send_to_counterparty());

        app.key_at(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE), t0);
        assert_eq!(
            app.pending_clipboard.as_ref().map(|w| w.text.as_str()),
            Some(app.explorer.tx_url(hash).as_str())
        );

        app.key_at(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), t0);
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.screen, Screen::Ready);
        assert_eq!(app.form.to.as_str(), friend.to_checksum(None));
        assert_eq!(app.form.field, Field::Amount);
        assert_eq!(errors(&app), [None, None, None]);

        let mut watch = with_history(watching());
        press(&mut watch, KeyCode::Char('h'));
        watch.history_request(false);
        watch.history_read(
            WEIHAN,
            Some(HistoryLines {
                coverage: "history".to_owned(),
                entries: vec![normal],
            }),
        );
        press(&mut watch, KeyCode::Enter);
        assert!(!watch.can_send_to_counterparty());
        watch.key_at(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), t0);
        assert_eq!(
            watch.overlay,
            Overlay::History(HistoryView::Detail { first: 0 })
        );
        assert_eq!(watch.screen, Screen::Watching);
    }

    #[test]
    fn sending_c_copies_hash_and_e_copies_explorer_only_when_verified() {
        let t0 = Instant::now();
        let hash = b256!("0x2222222222222222222222222222222222222222222222222222222222222222");
        let mut app = ready(Network::Sepolia);
        submit(&mut app, "1", BOB, Ok(FEE));
        press(&mut app, KeyCode::Char('y'));
        app.sent_at(Ok(hash), t0);
        assert_eq!(app.screen, Screen::Sending);

        app.key_at(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE), t0);
        assert_eq!(
            app.pending_clipboard.as_ref().map(|w| w.text.as_str()),
            Some(hash.to_string().as_str())
        );
        let seq = app.pending_clipboard.as_ref().unwrap().seq;
        app.key_at(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE), t0);
        assert_eq!(app.pending_clipboard.as_ref().unwrap().seq, seq);

        app.tracked_at(Tracked::Receipt { success: true }, t0);
        app.key_at(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE), t0);
        assert_eq!(
            app.pending_clipboard.as_ref().map(|w| w.text.as_str()),
            Some(app.explorer.tx_url(hash).as_str())
        );
    }

    #[test]
    fn history_detail_s_is_blocked_while_transfer_is_signing() {
        let t0 = Instant::now();
        let hash = b256!("0x3333333333333333333333333333333333333333333333333333333333333333");
        let friend = address!("0x000000000000000000000000000000000000cafe");
        let mut normal = entry(10);
        normal.hash = Some(hash);
        normal.counterparty = Some(friend);

        let mut app = with_history(ready(Network::Sepolia));
        submit(&mut app, "1", BOB, Ok(FEE));
        assert!(matches!(
            press(&mut app, KeyCode::Char('y')),
            Some(Action::Send(..))
        ));
        assert_eq!(app.screen, Screen::Sending);
        assert_eq!(
            app.sending.as_ref().map(|s| &s.state),
            Some(&SendState::Signing)
        );

        press(&mut app, KeyCode::Char('h'));
        app.history_request(false);
        app.history_read(
            SENDER,
            Some(HistoryLines {
                coverage: "history".to_owned(),
                entries: vec![normal],
            }),
        );
        press(&mut app, KeyCode::Enter);
        assert!(!app.can_send_to_counterparty());
        app.key_at(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), t0);
        assert_eq!(app.screen, Screen::Sending);
        assert_eq!(
            app.overlay,
            Overlay::History(HistoryView::Detail { first: 0 })
        );
        assert_eq!(app.form.to.as_str(), BOB);

        app.sent_at(Ok(hash), t0);
        assert!(app.can_send_to_counterparty());
        app.key_at(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE), t0);
        assert_eq!(app.screen, Screen::Ready);
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(app.form.to.as_str(), friend.to_checksum(None));
    }

    #[test]
    fn next_deadline_ignores_debounces_until_node_is_ready_and_clears_on_quit() {
        let mut app = ready(Network::Sepolia);
        let t0 = Instant::now();
        app.form.field = Field::To;
        app.paste(BOB, t0);
        app.form.field = Field::Amount;
        app.paste("1", t0);
        assert_eq!(app.next_deadline(true), Some(t0));
        assert_eq!(app.next_deadline(false), None);

        app.form.field = Field::To;
        app.form.to.clear();
        app.paste("alice.eth", t0);
        assert_eq!(app.next_deadline(true), Some(t0));
        assert_eq!(app.next_deadline(false), None);

        app.notice = Some(Notice::toast(NoticeKind::Success, "copied", t0));
        assert_eq!(app.next_deadline(false), Some(t0 + TOAST_DURATION));
        app.notice = None;

        assert_eq!(
            app.key_at(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), t0),
            Some(Action::Quit)
        );
        assert_eq!(app.quote, QuoteState::Idle);
        assert_eq!(app.resolve, ResolveState::Idle);
        assert_eq!(app.next_deadline(true), None);
        assert_eq!(app.next_deadline(false), None);
    }
}
