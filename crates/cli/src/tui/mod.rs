//! `chibi wallet`: the node runs in-process, JSON-RPC keeps serving the wallet, and a
//! terminal UI sends ETH or a registry token from the user's keystore while a state peer is
//! connected.

pub mod app;
pub mod cat;
pub mod input;
pub mod theme;
pub mod transfer;
pub mod view;
pub mod wallet;

use std::collections::VecDeque;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use alloy_primitives::{Address, TxHash};
use alloy_signer_local::PrivateKeySigner;
use chibi_core::history::send_check;
use chibi_node::{History, Holding, Node, NodeConfig, NodeError, Peers, Startup, Token};
use crossterm::event::{self, Event, KeyEventKind};
use eyre::WrapErr;
use ratatui::Terminal;
use ratatui::backend::Backend;
use tokio::runtime::{Handle, Runtime};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::MissedTickBehavior;
use tracing_subscriber::fmt::MakeWriter;
use zeroize::{Zeroize, Zeroizing};

use self::app::{
    Action, App, Balances, CAT_FRAME, HistoryCache, HistoryLines, Notice, NoticeKind, QuoteId,
    ResolveId,
};
use self::transfer::{Quoted, UnlockError};
use self::view::{LogSnapshot, View};
use self::wallet::Saved;
use crate::activity::{NO_HISTORY, Owner, Reader, coverage_line, entries, unix_now};
use crate::config::process_env;
use crate::names::printable;
use crate::run::{self, STARTING, Served};
use crate::style::ColorProfile;

/// Log lines kept for the log pane.
const LOG_LINES: usize = 1_000;

/// Activities a history read loads, newest first, for the pane and the recent activity.
const HISTORY_ACTIVITIES: usize = 50;

/// How often the TUI animates the ASCII cats, reads the node's health, and tracks a sent
/// transfer.
const TICK: Duration = Duration::from_secs(1);

/// How long the key reader waits for input before checking whether the TUI has gone.
const KEY_POLL: Duration = Duration::from_millis(100);

/// How often the braille spinner ticks while scrypt unlocks or encrypts a keystore.
const SPINNER_TICK: Duration = Duration::from_millis(100);

/// How long the TUI waits at exit for the render thread to restore the terminal. A render
/// thread still blocked writing is left behind, so it cannot keep the process alive.
const RESTORE_WAIT: Duration = Duration::from_millis(500);

/// How often [`join_within`] checks whether its thread has ended.
const JOIN_POLL: Duration = Duration::from_millis(10);

/// The last [`LOG_LINES`] log lines. Under `chibi wallet` the tracing subscriber writes here
/// instead of stdout, which the UI owns.
#[derive(Clone, Debug, Default)]
pub struct LogBuffer(Arc<Mutex<VecDeque<String>>>);

impl LogBuffer {
    /// The newest `count` lines, oldest first.
    #[cfg(test)]
    pub fn tail(&self, count: usize) -> Vec<String> {
        self.window(count, 0).0
    }

    /// Returns `(visible_lines, total_lines, clamped_offset)` for a viewport of `visible` lines
    /// scrolled `offset_from_bottom` lines above the newest entry across all [`LOG_LINES`].
    pub fn window(&self, visible: usize, offset_from_bottom: usize) -> (Vec<String>, usize, usize) {
        let lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let total = lines.len();
        let max_offset = total.saturating_sub(visible);
        let clamped = offset_from_bottom.min(max_offset);
        let end = total.saturating_sub(clamped);
        let start = end.saturating_sub(visible);
        (lines.range(start..end).cloned().collect(), total, clamped)
    }

    fn push(&self, text: &str) {
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        for line in text.lines() {
            if lines.len() == LOG_LINES {
                lines.pop_front();
            }
            lines.push_back(line.to_owned());
        }
    }
}

impl<'a> MakeWriter<'a> for LogBuffer {
    type Writer = LogWriter;

    fn make_writer(&'a self) -> LogWriter {
        LogWriter {
            buffer: self.clone(),
            bytes: Vec::new(),
        }
    }
}

/// One log event being written; its lines reach the buffer when it is dropped.
#[derive(Debug)]
pub struct LogWriter {
    buffer: LogBuffer,
    bytes: Vec<u8>,
}

impl io::Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for LogWriter {
    fn drop(&mut self) {
        self.buffer.push(&String::from_utf8_lossy(&self.bytes));
    }
}

/// A terminal that `restore` puts back when dropped, including while a panic unwinds.
struct Restoring<B: Backend> {
    terminal: Terminal<B>,
    restore: fn(),
}

impl<B: Backend> Drop for Restoring<B> {
    fn drop(&mut self) {
        (self.restore)();
    }
}

/// Opens the terminal with `init`, restoring it with `restore` if `init` fails partway.
fn open<B: Backend, E>(
    init: impl FnOnce() -> Result<Terminal<B>, E>,
    restore: fn(),
) -> Result<Restoring<B>, E> {
    init()
        .map(|terminal| Restoring { terminal, restore })
        .inspect_err(|_| restore())
}

/// Opens the terminal with ratatui, enables bracketed paste, and replaces ratatui's panic
/// hook (which writes to stdout and can block behind the render thread) with one that only
/// leaves raw mode.
fn init() -> io::Result<ratatui::DefaultTerminal> {
    hook_releasing(
        || {
            let terminal = ratatui::try_init()?;
            crossterm::execute!(io::stdout(), crossterm::event::EnableBracketedPaste)?;
            Ok(terminal)
        },
        release_raw,
    )
}

/// Disables bracketed paste and restores the terminal on normal exit.
///
/// Never called from [`release_raw`] or the panic hook, because writing to stdout can block
/// behind a stalled render thread.
fn restore() {
    let _ = crossterm::execute!(io::stdout(), crossterm::event::DisableBracketedPaste);
    ratatui::restore();
}

/// Runs `open`, then replaces whatever panic hook it installed with one that calls `release`
/// and then the hook in place before `open`.
fn hook_releasing<T>(open: impl FnOnce() -> T, release: fn()) -> T {
    let previous = std::panic::take_hook();
    let opened = open();
    drop(std::panic::take_hook());
    std::panic::set_hook(Box::new(move |info| {
        release();
        previous(info);
    }));
    opened
}

/// Encodes `bytes` with the standard RFC 4648 base64 alphabet and `=` padding.
fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(char::from(TABLE[usize::from(b0 >> 2)]));
        out.push(char::from(
            TABLE[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
        ));
        out.push(if chunk.len() > 1 {
            char::from(TABLE[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(TABLE[usize::from(b2 & 0x3f)])
        } else {
            '='
        });
    }
    out
}

/// Standard unwrapped OSC-52 clipboard sequence for `text`.
fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64_encode(text.as_bytes()))
}

/// Draws the latest view until every sender is dropped, emitting any new OSC-52 clipboard write
/// directly to stdout once per sequence number, then restores the terminal. Runs on its own
/// thread, so a terminal whose writes block stalls only this thread.
fn render<B: Backend>(
    terminal: Restoring<B>,
    views: watch::Receiver<View>,
    runtime: &Handle,
) -> Result<(), B::Error> {
    render_with(terminal, views, runtime, |sequence| {
        let mut out = io::stdout().lock();
        out.write_all(sequence.as_bytes())?;
        out.flush()
    })
}

/// [`render`] with an injectable OSC-52 sink so tests can verify clipboard framing and
/// sequence-number deduplication without touching stdout.
fn render_with<B: Backend>(
    mut terminal: Restoring<B>,
    mut views: watch::Receiver<View>,
    runtime: &Handle,
    mut write_osc52: impl FnMut(&str) -> io::Result<()>,
) -> Result<(), B::Error> {
    let mut last_copied_seq = 0u64;
    loop {
        let latest = views.borrow_and_update().clone();
        let clipboard = latest
            .clipboard()
            .filter(|write| write.seq > last_copied_seq)
            .cloned();
        terminal.terminal.draw(|frame| view::draw(frame, latest))?;
        if let Some(write) = clipboard {
            last_copied_seq = write.seq;
            let _ = write_osc52(&osc52(&write.text));
        }
        if runtime.block_on(views.changed()).is_err() {
            return Ok(());
        }
    }
}

/// Joins `thread` if it ends within `wait`, else hands it back still running.
fn join_within<T>(
    thread: thread::JoinHandle<T>,
    wait: Duration,
) -> Result<thread::Result<T>, thread::JoinHandle<T>> {
    let deadline = Instant::now() + wait;
    while !thread.is_finished() {
        if Instant::now() >= deadline {
            return Err(thread);
        }
        thread::sleep(JOIN_POLL);
    }
    Ok(thread.join())
}

/// The render thread, joined for at most [`RESTORE_WAIT`] if a panic unwinds past it, so the
/// terminal is restored before the process exits. Declare it before the views sender, so the
/// sender drops first and the thread ends.
struct Renderer<T> {
    thread: Option<thread::JoinHandle<T>>,
    release_raw: fn(),
}

impl<T> Renderer<T> {
    /// Hands the thread to [`finish`] on the normal path.
    fn take(mut self) -> Option<thread::JoinHandle<T>> {
        self.thread.take()
    }
}

impl<T> Drop for Renderer<T> {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take()
            && thread::panicking()
            && join_within(thread, RESTORE_WAIT).is_err()
        {
            (self.release_raw)();
        }
    }
}

/// Joins the render thread for at most [`RESTORE_WAIT`]. One still blocked writing is left
/// behind with raw mode released by `release_raw`, which writes nothing to the terminal.
fn finish<E: std::error::Error + Send + Sync + 'static>(
    renderer: thread::JoinHandle<Result<(), E>>,
    release_raw: fn(),
) -> eyre::Result<()> {
    match join_within(renderer, RESTORE_WAIT) {
        Ok(Ok(rendered)) => rendered.wrap_err("cannot draw the terminal UI"),
        Ok(Err(_)) => Err(eyre::eyre!("the terminal UI panicked")),
        Err(_blocked) => {
            release_raw();
            tracing::warn!("the terminal still blocks its writes; it is left as last drawn");
            Ok(())
        }
    }
}

/// Leaves raw mode, a termios call that cannot block on stdout.
fn release_raw() {
    let _ = crossterm::terminal::disable_raw_mode();
}

/// What a background task finished.
enum Done {
    Balances(Vec<(Address, Balances)>),
    History(Address, Option<HistoryLines>),
    Estimated(QuoteId, Result<Quoted, String>),
    Resolved(ResolveId, Result<Address, String>),
    Sent(Result<TxHash, String>),
}

type UnlockJob = JoinHandle<(Result<PrivateKeySigner, UnlockError>, Zeroizing<String>)>;
type SaveJob = JoinHandle<(Result<Saved, wallet::SaveError>, Zeroizing<String>)>;

/// Background crypto work running inside [`Ui::session`] while input and rendering stay live.
enum SessionJob {
    Unlock { path: PathBuf, task: UnlockJob },
    Save(SaveJob),
}

enum SessionJobDone {
    Unlock(
        Result<(Result<PrivateKeySigner, UnlockError>, Zeroizing<String>), tokio::task::JoinError>,
    ),
    Save(Result<(Result<Saved, wallet::SaveError>, Zeroizing<String>), tokio::task::JoinError>),
}

/// Current instant from tokio's clock.
fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

/// Drives the braille spinner inside [`Ui::session_with`].
enum SpinnerClock {
    Interval(tokio::time::Interval),
    #[cfg(test)]
    Manual(mpsc::UnboundedReceiver<()>),
}

impl SpinnerClock {
    fn interval(period: Duration) -> Self {
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Self::Interval(interval)
    }

    fn reset(&mut self) {
        match self {
            Self::Interval(interval) => interval.reset(),
            #[cfg(test)]
            Self::Manual(_) => {}
        }
    }

    async fn tick(&mut self) {
        match self {
            Self::Interval(interval) => {
                interval.tick().await;
            }
            #[cfg(test)]
            Self::Manual(rx) => {
                if rx.recv().await.is_none() {
                    std::future::pending::<()>().await;
                }
            }
        }
    }
}

/// Where the key the TUI sends from comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wallet {
    /// The keystore `--keystore` or the config names.
    Keystore(PathBuf),
    /// None is named: set one up, saving it beside the config file.
    Setup,
}

/// How the run goes once the node starts: sending from a wallet, or only watching balances.
enum Session {
    /// Sends from this signer.
    Wallet(Arc<PrivateKeySigner>),
    /// Shows the watched addresses' balances; nothing is estimated, resolved or sent.
    Watch,
}

/// Unlocks or sets up the wallet, or chooses to watch without one, then runs the node under
/// the UI until the user quits, a signal arrives, or the node stops. `config` is the config
/// file a new keystore or watched address is recorded in.
pub fn run(
    runtime: &Runtime,
    mut node_config: NodeConfig,
    served: Served,
    wallet: Wallet,
    config: &Path,
    logs: &LogBuffer,
    logs_open: bool,
) -> eyre::Result<()> {
    let spec = node_config.network.spec();
    let mut app = App::new(node_config.network, spec.chain_id(), spec.tokens, logs_open);
    app.color_profile = ColorProfile::detect_tui(process_env);
    app.watch_list(&node_config.watch.addresses);
    app.history = node_config.watch.history.then(HistoryCache::default);
    let data_dir = node_config.data_dir.clone();
    let home = process_env("HOME").map(PathBuf::from);
    match &wallet {
        Wallet::Setup => app.setup(home),
        Wallet::Keystore(path) => {
            app.setup.home = home;
            app.keystore = Some(path.clone());
        }
    }
    let terminal = open(init, restore).wrap_err("cannot open the terminal UI")?;
    (app.width, app.height) = crossterm::terminal::size().unwrap_or_default();
    let (input_tx, input) = mpsc::unbounded_channel();
    let reader = thread::spawn(move || read_input(&input_tx));
    let (views, latest) = watch::channel(View::new(&app, LogSnapshot::default(), Instant::now()));
    let handle = runtime.handle().clone();
    let renderer = Renderer {
        thread: Some(thread::spawn(move || render(terminal, latest, &handle))),
        release_raw,
    };
    let mut ui = Ui {
        views,
        app,
        input,
        logs,
    };
    let result = runtime.block_on(async {
        let Some(session) = ui.session(wallet, config).await? else {
            return Ok(());
        };
        let watched = match &session {
            Session::Wallet(signer) => vec![signer.address()],
            Session::Watch => ui.app.watched.iter().map(|(address, _)| *address).collect(),
        };
        for address in watched {
            if !node_config.watch.addresses.contains(&address) {
                node_config.watch.addresses.push(address);
            }
        }
        let progress = watch::Sender::new(STARTING);
        let startup = progress.subscribe();
        let (quit, quit_rx) = oneshot::channel::<()>();
        let (node_tx, node) = oneshot::channel::<Node>();
        let shutdown = async move {
            tokio::select! {
                signal = run::shutdown_signal() => signal,
                _ = quit_rx => Ok("the TUI's quit key"),
            }
        };
        let rpc_url = served.url().to_owned();
        let task = tokio::spawn(run::serve(
            node_config,
            served,
            false,
            progress,
            shutdown,
            move |node: &Node| {
                let _ = node_tx.send(node.clone());
            },
        ));
        let node_task = NodeTask {
            task,
            startup,
            node,
            quit,
            rpc_url: Some(rpc_url),
        };
        ui.drive(node_task, session, &data_dir).await
    });
    drop(ui);
    let rendered = renderer
        .take()
        .map_or(Ok(()), |thread| finish(thread, release_raw));
    if reader.join().is_err() {
        tracing::warn!("the key reader panicked");
    }
    rendered.and(result)
}

/// Drops key-release events while forwarding presses, repeats, pastes, and resizes.
fn forward_event(event: Event) -> Option<Event> {
    if let Event::Key(key) = &event {
        match key.kind {
            KeyEventKind::Press | KeyEventKind::Repeat => {}
            KeyEventKind::Release => return None,
        }
    }
    Some(event)
}

/// Forwards terminal input until the UI drops its receiver.
fn read_input(input: &mpsc::UnboundedSender<Event>) {
    while !input.is_closed() {
        match event::poll(KEY_POLL) {
            Ok(false) => {}
            Ok(true) => match event::read() {
                Ok(event) => {
                    if let Some(event) = forward_event(event)
                        && input.send(event).is_err()
                    {
                        return;
                    }
                }
                Err(_) => return,
            },
            Err(_) => return,
        }
    }
}

/// The node's task as the UI sees it.
struct NodeTask<P: Peers> {
    /// `serve`, ending once the node has shut down.
    task: JoinHandle<eyre::Result<()>>,
    /// Its start-up progress.
    startup: watch::Receiver<Startup>,
    /// The node, once anchored.
    node: oneshot::Receiver<Node<P>>,
    /// Shuts the node down as a signal does.
    quit: oneshot::Sender<()>,
    /// The JSON-RPC URL advertised once the node anchors and serves.
    rpc_url: Option<String>,
}

/// The UI's state, its input and log, and the channel to the render thread.
struct Ui<'a> {
    views: watch::Sender<View>,
    app: App,
    input: mpsc::UnboundedReceiver<Event>,
    logs: &'a LogBuffer,
}

impl Ui<'_> {
    /// Hands the render thread the screen for the current state, and stores in the app where
    /// its scrollable overlays and log drawer end on that screen, so the next key scrolls them
    /// against what is drawn.
    fn draw(&mut self) -> eyre::Result<()> {
        let at = now();
        self.app.shown(at);
        let logs = if self.app.log_drawer.is_open() {
            let visible = view::log_visible_lines(&self.app);
            let (lines, total, offset_from_bottom) = self
                .logs
                .window(visible, self.app.log_drawer.offset_from_bottom());
            self.app.set_log_end(total.saturating_sub(visible));
            LogSnapshot {
                lines,
                total,
                offset_from_bottom,
            }
        } else {
            self.app.set_log_end(0);
            LogSnapshot::default()
        };
        self.app.set_detail_end(view::detail_end(&self.app));
        self.app.set_help_end(view::help_end(&self.app));
        self.views
            .send(View::new(&self.app, logs, at))
            .map_err(|_| eyre::eyre!("the terminal UI stopped drawing"))
    }

    /// Unlocks the named keystore, or sets up a wallet, until a signer is ready, or watches
    /// without one. A new keystore or watched address is recorded in the config file at
    /// `config`. `None` when the user quits first.
    async fn session(&mut self, wallet: Wallet, config: &Path) -> eyre::Result<Option<Session>> {
        self.session_with(
            wallet,
            config,
            SpinnerClock::interval(SPINNER_TICK),
            |path, password| {
                tokio::task::spawn_blocking(move || (transfer::unlock(&path, &password), password))
            },
        )
        .await
    }

    /// [`Ui::session`] with an injectable spinner clock and unlock task so tests can verify
    /// spinner ticks, resize, and Ctrl-C responsiveness without real sleeps.
    async fn session_with(
        &mut self,
        wallet: Wallet,
        config: &Path,
        mut spinner: SpinnerClock,
        spawn_unlock: impl Fn(PathBuf, Zeroizing<String>) -> UnlockJob,
    ) -> eyre::Result<Option<Session>> {
        let mut keystore = match wallet {
            Wallet::Keystore(path) => {
                if self.app.keystore.is_none() {
                    self.app.keystore = Some(path.clone());
                }
                Some(path)
            }
            Wallet::Setup => None,
        };
        let shutdown = run::shutdown_signal();
        tokio::pin!(shutdown);
        let mut job: Option<SessionJob> = None;
        loop {
            self.draw()?;
            tokio::select! {
                event = self.input.recv() => {
                    let key = match event {
                        None => return Ok(None),
                        Some(Event::Resize(width, height)) => {
                            (self.app.width, self.app.height) = (width, height);
                            continue;
                        }
                        Some(Event::Paste(mut text)) => {
                            self.app.paste(&text, now());
                            text.zeroize();
                            continue;
                        }
                        Some(Event::Key(key)) => key,
                        Some(Event::FocusGained | Event::FocusLost | Event::Mouse(_)) => continue,
                    };
                    match self.app.key_at(key, now()) {
                        Some(Action::Unlock) => {
                            let Some(path) = keystore.clone() else {
                                eyre::bail!("the TUI asked to unlock with no keystore");
                            };
                            let password = self.app.take_password();
                            spinner.reset();
                            let task = spawn_unlock(path.clone(), password);
                            job = Some(SessionJob::Unlock { path, task });
                        }
                        Some(Action::Open(path)) => keystore = Some(path),
                        Some(Action::Save) => {
                            let Some(secret) = self.app.take_secret() else {
                                eyre::bail!("the TUI asked to save with no wallet to save");
                            };
                            let password = self.app.take_password();
                            let target = config.to_owned();
                            spinner.reset();
                            let task = tokio::task::spawn_blocking(move || {
                                (wallet::save(&secret, &password, &target), password)
                            });
                            job = Some(SessionJob::Save(task));
                        }
                        Some(Action::Watch) => return Ok(Some(Session::Watch)),
                        Some(Action::Record(address)) => {
                            let target = config.to_owned();
                            let recorded = tokio::task::spawn_blocking(move || {
                                wallet::record_address(&target, address)
                            })
                            .await?;
                            if let Err(reason) = recorded {
                                self.app.unrecorded_address(address, config, &reason);
                            }
                            return Ok(Some(Session::Watch));
                        }
                        Some(Action::Quit) => return Ok(None),
                        Some(Action::Send(..)) | None => {}
                    }
                }
                finished = async {
                    match job.as_mut() {
                        Some(SessionJob::Unlock { task, .. }) => {
                            SessionJobDone::Unlock(task.await)
                        }
                        Some(SessionJob::Save(task)) => SessionJobDone::Save(task.await),
                        None => std::future::pending().await,
                    }
                }, if job.is_some() => {
                    let previous = job.take();
                    match finished {
                        SessionJobDone::Unlock(result) => {
                            let (unlocked, password) = result?;
                            self.app.return_password(password);
                            match unlocked {
                                Ok(signer) => {
                                    let address = signer.address();
                                    self.app.unlocked(Ok(address));
                                    if self.app.should_record_keystore()
                                        && let Some(SessionJob::Unlock { path, .. }) = previous
                                    {
                                        let target = config.to_owned();
                                        let record_path = path.clone();
                                        let recorded = tokio::task::spawn_blocking(move || {
                                            wallet::record_keystore(&target, &record_path)
                                        })
                                        .await?;
                                        if let Err(err) = recorded {
                                            self.app.unrecorded_keystore(
                                                address,
                                                &path,
                                                config,
                                                &err.reason(),
                                            );
                                        }
                                    }
                                    return Ok(Some(Session::Wallet(Arc::new(signer))));
                                }
                                Err(UnlockError::WrongPassword) => {
                                    self.app
                                        .unlock_failed("wrong password, try again".to_owned());
                                }
                                Err(err) => self.app.unlock_failed(err.to_string()),
                            }
                        }
                        SessionJobDone::Save(result) => {
                            let (saved, password) = result?;
                            self.app.return_password(password);
                            match saved {
                                Ok(Saved::Written(signer, path)) => {
                                    self.app.saved(signer.address(), &path);
                                    return Ok(Some(Session::Wallet(Arc::new(signer))));
                                }
                                Ok(Saved::Unrecorded(signer, path, reason)) => {
                                    self.app
                                        .unrecorded(signer.address(), &path, config, &reason);
                                    return Ok(Some(Session::Wallet(Arc::new(signer))));
                                }
                                Ok(Saved::Exists(address, path)) => {
                                    self.app.kept(address, &path);
                                    keystore = Some(path);
                                }
                                Err(err) => self.app.save_failed(&err.to_string()),
                            }
                        }
                    }
                }
                _ = spinner.tick(), if job.is_some() => {
                    self.app.tick_frame();
                }
                _ = &mut shutdown => return Ok(None),
                () = self.views.closed() => eyre::bail!("the terminal UI stopped drawing"),
            }
        }
    }

    /// Runs the UI until the node task ends. The render thread draws, so a terminal that
    /// blocks its writes stalls the screen but not this loop: quit keys and signals still
    /// shut the node down, and every [`Node`] handle the UI holds is dropped before it
    /// returns.
    async fn drive<P: Peers>(
        &mut self,
        node_task: NodeTask<P>,
        session: Session,
        data_dir: &Path,
    ) -> eyre::Result<()> {
        let NodeTask {
            task: mut serving,
            mut startup,
            node: mut node_rx,
            quit,
            mut rpc_url,
        } = node_task;
        let mut quit = Some(quit);
        let mut startup_open = true;
        let mut node: Option<Node<P>> = None;
        let mut node_pending = true;
        let mut tasks = JoinSet::new();
        let mut ticks = tokio::time::interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut frames = tokio::time::interval(CAT_FRAME);
        frames.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let resolver = self.app.ens_resolver;
        let ui: eyre::Result<eyre::Result<()>> = async {
            loop {
                self.draw()?;
                let deadline = self.app.next_deadline(node.is_some() && quit.is_some());
                tokio::select! {
                    joined = &mut serving => {
                        return Ok(match joined {
                            Ok(served) => served,
                            Err(err) => Err(err).wrap_err("the node task failed"),
                        });
                    }
                    changed = startup.changed(), if startup_open => match changed {
                        Ok(()) => self.app.startup(*startup.borrow_and_update(), now()),
                        Err(_) => startup_open = false,
                    },
                    started = &mut node_rx, if node_pending => {
                        node_pending = false;
                        if quit.is_some() {
                            node = started.ok();
                            if let Some(started_node) = &node {
                                self.app.telemetry.rpc_url = rpc_url.take();
                                let health = started_node.health();
                                self.app.health_at(
                                    health.head.number,
                                    health.peers,
                                    health.state_peers,
                                    now(),
                                );
                                self.app.pinned(
                                    health.pinned.held,
                                    health.pinned.total,
                                    health.seeded,
                                );
                            }
                        }
                    }
                    Some(event) = self.input.recv() => {
                        match event {
                            Event::Resize(width, height) => {
                                (self.app.width, self.app.height) = (width, height);
                            }
                            Event::Paste(text) => {
                                self.app.paste(&text, now());
                            }
                            Event::Key(key) => match self.app.key_at(key, now()) {
                                Some(Action::Quit) => {
                                    if let Some(quit) = quit.take() {
                                        let _ = quit.send(());
                                        self.app.notice = Some(Notice::persistent(
                                            NoticeKind::Info,
                                            "shutting down...",
                                        ));
                                        node = None;
                                        tasks.abort_all();
                                    }
                                }
                                Some(Action::Send(draft, fee)) => {
                                    if let (Some(node), Session::Wallet(signer)) = (node.clone(), &session) {
                                        let signer = Arc::clone(signer);
                                        tasks.spawn(async move {
                                            let sent = transfer::send(&node, &signer, &draft, &fee)
                                                .await
                                                .map_err(|err| err.to_string());
                                            Done::Sent(sent)
                                        });
                                    }
                                }
                                Some(
                                    Action::Unlock
                                    | Action::Save
                                    | Action::Open(_)
                                    | Action::Watch
                                    | Action::Record(_),
                                )
                                | None => {}
                            },
                            Event::FocusGained | Event::FocusLost | Event::Mouse(_) => {}
                        }
                    }
                    Some(finished) = tasks.join_next() => match finished {
                        Ok(Done::Balances(balances)) => self.app.refreshed_at(balances, now()),
                        Ok(Done::History(account, lines)) => self.app.history_read(account, lines),
                        Ok(Done::Estimated(id, quoted)) => self.app.estimated(id, quoted),
                        Ok(Done::Resolved(id, resolved)) => self.app.resolved(id, resolved, now()),
                        Ok(Done::Sent(sent)) => self.app.sent_at(sent, now()),
                        Err(err) if err.is_cancelled() => {}
                        Err(err) => return Err(err).wrap_err("a TUI task failed"),
                    },
                    () = async {
                        if let Some(due) = deadline {
                            tokio::time::sleep_until(tokio::time::Instant::from_std(due)).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    }, if deadline.is_some() => {
                        self.app.poll_timers(now());
                    }
                    _ = frames.tick(), if self.app.cat().is_some() => {}
                    _ = ticks.tick() => {
                        let at = now();
                        self.app.tick(at);
                        if let Some(node) = &node {
                            let health = node.health();
                            self.app.health_at(
                                health.head.number,
                                health.peers,
                                health.state_peers,
                                at,
                            );
                            self.app.pinned(
                                health.pinned.held,
                                health.pinned.total,
                                health.seeded,
                            );
                            let due = self.app.balances_request(health.head.number, health.pinned.held);
                            if due {
                                refresh_balances(node, self.app.registry, &mut tasks);
                            }
                            if let Some(account) = self.app.history_request(due) {
                                let reader = Reader {
                                    account,
                                    owner: Owner::of(account, self.app.sender),
                                    registry: self.app.registry,
                                    now: unix_now(),
                                    explorer: self.app.explorer,
                                };
                                refresh_history(data_dir, self.app.chain_id, reader, &mut tasks);
                            }
                            if let Some(hash) = self.app.tracking()
                                && let Some(tracked) = transfer::track(node, hash)
                            {
                                self.app.tracked_at(tracked, at);
                            }
                        }
                    }
                }
                if quit.is_some()
                    && let Some(account) = self.app.history_request(false)
                {
                    let reader = Reader {
                        account,
                        owner: Owner::of(account, self.app.sender),
                        registry: self.app.registry,
                        now: unix_now(),
                        explorer: self.app.explorer,
                    };
                    refresh_history(data_dir, self.app.chain_id, reader, &mut tasks);
                }
                if let (Some(node), Session::Wallet(signer)) = (&node, &session) {
                    let at = now();
                    if let Some(resolver) = resolver
                        && let Some((id, name)) = self.app.resolve_request(at)
                    {
                        let node = node.clone();
                        let from = signer.address();
                        tasks.spawn(async move {
                            let resolved = transfer::resolve(&node, resolver, from, &name).await;
                            Done::Resolved(id, resolved)
                        });
                    }
                    if let Some((id, quote)) = self.app.estimate_request(at) {
                        let node = node.clone();
                        let from = signer.address();
                        tasks.spawn(async move {
                            let quoted = transfer::quote(&node, from, &quote)
                                .await
                                .map_err(|err| err.to_string());
                            Done::Estimated(id, quoted)
                        });
                    }
                }
            }
        }
        .await;
        drop(node);
        tasks.shutdown().await;
        match ui {
            Ok(served) => served,
            Err(err) => {
                if let Some(quit) = quit.take() {
                    let _ = quit.send(());
                }
                if let Ok(Err(served)) = serving.await {
                    tracing::warn!(%served, "the node stopped with an error after the UI failed");
                }
                Err(err)
            }
        }
    }
}

/// Computes the display snapshot off the event loop and answers the balances of every
/// address it holds.
fn refresh_balances<P: Peers>(
    node: &Node<P>,
    registry: &'static [Token],
    tasks: &mut JoinSet<Done>,
) {
    let node = node.clone();
    tasks.spawn_blocking(move || {
        let snapshot = node.status().snapshot;
        let balances = snapshot
            .holdings
            .iter()
            .map(|holding| (holding.address, balances(holding, registry)))
            .collect();
        Done::Balances(balances)
    });
}

/// Reads the history of the account `reader` reads from `data_dir` off the event loop. A
/// failed read is logged and answered with no lines, so the wallet keeps its last ones.
fn refresh_history(
    data_dir: &Path,
    chain_id: u64,
    reader: Reader<'static>,
    tasks: &mut JoinSet<Done>,
) {
    let data_dir = data_dir.to_owned();
    tasks.spawn_blocking(move || {
        let account = reader.account;
        let lines = read_history(&data_dir, chain_id, &reader)
            .inspect_err(|err| tracing::warn!(%err, %account, "cannot read the account history"))
            .ok();
        Done::History(account, lines)
    });
}

/// The coverage line and the entries of the newest [`HISTORY_ACTIVITIES`] activities of the
/// account `reader` reads.
fn read_history(
    data_dir: &Path,
    chain_id: u64,
    reader: &Reader<'_>,
) -> Result<HistoryLines, NodeError> {
    let Some(history) = History::open(data_dir)? else {
        return Ok(HistoryLines {
            coverage: NO_HISTORY.to_owned(),
            entries: Vec::new(),
        });
    };
    let view = history.view(reader.account, HISTORY_ACTIVITIES, chain_id)?;
    let full = view.activities.len() == HISTORY_ACTIVITIES;
    Ok(HistoryLines {
        coverage: coverage_line(&view.coverage, &send_check(&view.coverage, chain_id)),
        entries: entries(&view.activities, full, reader),
    })
}

/// The ETH balance, every registry token held with a nonzero balance, and the primary name
/// if it prints as itself.
fn balances(holding: &Holding, registry: &[Token]) -> Balances {
    Balances {
        eth: holding.balance,
        tokens: registry
            .iter()
            .filter_map(|token| {
                holding
                    .tokens
                    .iter()
                    .find(|(symbol, _)| symbol == token.symbol)
                    .and_then(|(_, amount)| *amount)
                    .filter(|amount| !amount.is_zero())
                    .map(|amount| (*token, amount))
            })
            .collect(),
        name: holding.name.clone().filter(|name| printable(name)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc as std_mpsc;

    use alloy_primitives::{U256, address};
    use chibi_core::testing::{WorldAccount, eth};
    use chibi_node::fixture::Fixture;
    use chibi_node::{Disk, Network, Watchlist};
    use crossterm::event::KeyCode;
    use ratatui::backend::{ClearType, TestBackend, WindowSize};
    use ratatui::buffer::Cell;
    use ratatui::layout::{Position, Size};

    use super::*;

    /// A test terminal whose flush tells `entered`, then blocks until `release` is sent to,
    /// and fails once `release` is dropped.
    struct Stalled {
        screen: TestBackend,
        entered: std_mpsc::Sender<()>,
        release: std_mpsc::Receiver<()>,
    }

    impl Backend for Stalled {
        type Error = io::Error;

        fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            self.screen.draw(content).map_err(io::Error::other)
        }

        fn hide_cursor(&mut self) -> io::Result<()> {
            self.screen.hide_cursor().map_err(io::Error::other)
        }

        fn show_cursor(&mut self) -> io::Result<()> {
            self.screen.show_cursor().map_err(io::Error::other)
        }

        fn get_cursor_position(&mut self) -> io::Result<Position> {
            self.screen.get_cursor_position().map_err(io::Error::other)
        }

        fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
            self.screen
                .set_cursor_position(position)
                .map_err(io::Error::other)
        }

        fn clear(&mut self) -> io::Result<()> {
            self.screen.clear().map_err(io::Error::other)
        }

        fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
            self.screen
                .clear_region(clear_type)
                .map_err(io::Error::other)
        }

        fn size(&self) -> io::Result<Size> {
            self.screen.size().map_err(io::Error::other)
        }

        fn window_size(&mut self) -> io::Result<WindowSize> {
            self.screen.window_size().map_err(io::Error::other)
        }

        fn flush(&mut self) -> io::Result<()> {
            let _ = self.entered.send(());
            self.release
                .recv()
                .map_err(|_| io::Error::other("the terminal is gone"))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_renderer_that_fails_ends_the_unlock_prompt() {
        let (entered, _entered) = std_mpsc::channel();
        let (_, release) = std_mpsc::channel();
        let stalled = Stalled {
            screen: TestBackend::new(100, 30),
            entered,
            release,
        };
        let terminal = open(|| Terminal::new(stalled), || {}).unwrap();
        let app = App::new(Network::Sepolia, 11_155_111, &[], false);
        let (views, latest) =
            watch::channel(View::new(&app, LogSnapshot::default(), Instant::now()));
        let handle = Handle::current();
        let renderer = thread::spawn(move || render(terminal, latest, &handle));
        let (_input_tx, input) = mpsc::unbounded_channel();
        let logs = LogBuffer::default();
        let mut ui = Ui {
            views,
            app,
            input,
            logs: &logs,
        };
        let unlocked = tokio::time::timeout(
            Duration::from_secs(5),
            ui.session(
                Wallet::Keystore(PathBuf::from("/nonexistent")),
                Path::new("/nonexistent/config.toml"),
            ),
        )
        .await
        .expect("the prompt ends without input");
        assert!(unlocked.is_err());
        drop(ui);
        let err = finish(renderer, || {}).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "cannot draw the terminal UI: the terminal is gone"
        );
    }

    #[test]
    fn a_terminal_that_fails_to_open_is_restored() {
        static RESTORED: AtomicUsize = AtomicUsize::new(0);
        fn restored() {
            RESTORED.fetch_add(1, Ordering::SeqCst);
        }
        let failed = open::<TestBackend, _>(|| Err(io::Error::other("no tty")), restored);
        assert_eq!(
            failed.err().map(|err| err.to_string()).as_deref(),
            Some("no tty")
        );
        assert_eq!(RESTORED.load(Ordering::SeqCst), 1);

        let opened = open(|| Terminal::new(TestBackend::new(10, 2)), restored).unwrap();
        assert_eq!(RESTORED.load(Ordering::SeqCst), 1);
        drop(opened);
        assert_eq!(RESTORED.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn quitting_releases_the_node_while_the_terminal_blocks() {
        static RESTORED: AtomicUsize = AtomicUsize::new(0);
        static RAW_RELEASED: AtomicUsize = AtomicUsize::new(0);
        fn restored() {
            RESTORED.fetch_add(1, Ordering::SeqCst);
        }
        fn raw_released() {
            RAW_RELEASED.fetch_add(1, Ordering::SeqCst);
        }
        let signer = PrivateKeySigner::from_slice(&[0x42; 32]).unwrap();
        let sender = signer.address();
        let fixture = Fixture::genesis([(sender, WorldAccount::eoa(eth(3)))]);
        let dir = tempfile::tempdir().unwrap();
        let (node, follower) = Node::with_parts(
            Fixture::spec(&[]),
            fixture.peers(),
            fixture.heads(),
            Disk::open(dir.path()).unwrap(),
            &Watchlist {
                addresses: vec![sender],
                contracts: Vec::new(),
                history: false,
            },
        )
        .await
        .unwrap();

        let (entered_tx, entered) = std_mpsc::channel();
        let (release, release_rx) = std_mpsc::channel();
        let stalled = Stalled {
            screen: TestBackend::new(100, 30),
            entered: entered_tx,
            release: release_rx,
        };
        let terminal = open(|| Terminal::new(stalled), restored).unwrap();
        let mut app = App::new(Network::Sepolia, 11_155_111, &[], false);
        app.unlocked(Ok(sender));
        let (views, latest) =
            watch::channel(View::new(&app, LogSnapshot::default(), Instant::now()));
        let handle = Handle::current();
        let renderer = thread::spawn(move || render(terminal, latest, &handle));
        entered.recv_timeout(Duration::from_secs(5)).unwrap();

        let (input_tx, input) = mpsc::unbounded_channel();
        let logs = LogBuffer::default();
        let mut ui = Ui {
            views,
            app,
            input,
            logs: &logs,
        };
        let progress = watch::Sender::new(STARTING);
        let startup = progress.subscribe();
        let (quit, quit_rx) = oneshot::channel();
        let (node_tx, node_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = node_tx.send(node.clone());
            progress.send_replace(Startup::Serving);
            let _ = quit_rx.await;
            drop((node, follower));
            Ok(())
        });
        input_tx
            .send(Event::Key(KeyCode::Char('q').into()))
            .unwrap();
        let node_task = NodeTask {
            task,
            startup,
            node: node_rx,
            quit,
            rpc_url: Some("http://127.0.0.1:8545".to_owned()),
        };
        tokio::time::timeout(
            Duration::from_secs(5),
            ui.drive(node_task, Session::Wallet(Arc::new(signer)), dir.path()),
        )
        .await
        .expect("the UI ends while the terminal blocks")
        .unwrap();
        assert_eq!(
            ui.app.notice.as_ref().map(|n| n.text.as_str()),
            Some("shutting down...")
        );
        assert!(Disk::running(dir.path()).unwrap().is_none());

        drop(ui);
        finish(renderer, raw_released).unwrap();
        assert_eq!(RAW_RELEASED.load(Ordering::SeqCst), 1);
        assert_eq!(RESTORED.load(Ordering::SeqCst), 0);
        drop(release);
        let deadline = Instant::now() + Duration::from_secs(5);
        while RESTORED.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(JOIN_POLL);
        }
        assert_eq!(RESTORED.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_panic_restores_the_terminal_before_it_unwinds_further() {
        static RESTORED: AtomicUsize = AtomicUsize::new(0);
        fn restored() {
            RESTORED.fetch_add(1, Ordering::SeqCst);
        }
        let runtime = Runtime::new().unwrap();
        let terminal = open(|| Terminal::new(TestBackend::new(20, 5)), restored).unwrap();
        let handle = runtime.handle().clone();
        let unwound = std::panic::catch_unwind(move || {
            let app = App::new(Network::Sepolia, 11_155_111, &[], false);
            let (views, latest) =
                watch::channel(View::new(&app, LogSnapshot::default(), Instant::now()));
            let _renderer = Renderer {
                thread: Some(thread::spawn(move || render(terminal, latest, &handle))),
                release_raw: || {},
            };
            let _views = views;
            panic!("the control thread fails");
        });
        assert!(unwound.is_err());
        assert_eq!(RESTORED.load(Ordering::SeqCst), 1);
    }

    /// Set in the child process that the hook test runs, so it installs the hook and panics.
    const HOOK_CHILD: &str = "CHIBI_PANIC_HOOK_CHILD";

    #[test]
    fn the_panic_hook_releases_raw_mode_then_calls_the_previous_hook() {
        const NAME: &str = "the_panic_hook_releases_raw_mode_then_calls_the_previous_hook";
        if std::env::var_os(HOOK_CHILD).is_some() {
            std::panic::set_hook(Box::new(|_| eprintln!("hook: previous")));
            hook_releasing(
                || std::panic::set_hook(Box::new(|_| eprintln!("hook: ratatui"))),
                || eprintln!("hook: released"),
            );
            panic!("the child panics");
        }
        let module = module_path!().split_once("::").map_or("", |(_, rest)| rest);
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::{NAME}"), "--nocapture"])
            .env(HOOK_CHILD, "1")
            .output()
            .unwrap();
        assert!(!child.status.success());
        let stderr = String::from_utf8_lossy(&child.stderr);
        let hooks: Vec<&str> = stderr.lines().filter(|l| l.starts_with("hook: ")).collect();
        assert_eq!(hooks, ["hook: released", "hook: previous"], "{stderr}");
    }

    #[test]
    fn the_log_buffer_keeps_the_last_thousand_lines() {
        let buffer = LogBuffer::default();
        for n in 0..1_005 {
            writeln!(buffer.make_writer(), "line {n}").unwrap();
        }
        let tail = buffer.tail(2_000);
        assert_eq!(tail.len(), 1_000);
        assert_eq!(
            (tail[0].as_str(), tail[999].as_str()),
            ("line 5", "line 1004")
        );
        assert_eq!(buffer.tail(2), ["line 1003", "line 1004"]);
    }

    #[test]
    fn tracing_writes_to_the_log_buffer() {
        let buffer = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(buffer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || tracing::info!(peers = 3, "hello"));
        let tail = buffer.tail(5);
        assert_eq!(tail.len(), 1);
        assert!(
            tail[0].ends_with("INFO chibi::tui::tests: hello peers=3"),
            "{tail:?}"
        );
    }

    #[test]
    fn balances_list_registry_tokens_held_with_a_nonzero_balance_and_a_printable_name() {
        const fn token(symbol: &'static str) -> Token {
            Token {
                symbol,
                name: symbol,
                address: address!("0x00000000000000000000000000000000000070c3"),
                decimals: 6,
            }
        }
        let registry = [token("AAA"), token("BBB"), token("CCC"), token("DDD")];
        let holding = Holding {
            address: address!("0x17c5185167401ed00cf5f5b2fc97d9bbfdb7d025"),
            name: Some("weihan.eth".to_owned()),
            balance: Some(U256::from(7)),
            nonce: Some(0),
            tokens: vec![
                ("CCC".to_owned(), Some(U256::from(3))),
                ("BBB".to_owned(), Some(U256::ZERO)),
                ("DDD".to_owned(), None),
                ("AAA".to_owned(), Some(U256::from(1))),
            ],
        };
        assert_eq!(
            balances(&holding, &registry),
            Balances {
                eth: Some(U256::from(7)),
                tokens: vec![(registry[0], U256::from(1)), (registry[2], U256::from(3))],
                name: Some("weihan.eth".to_owned()),
            }
        );
        let spoofed = Holding {
            name: Some("\u{202e}hte.nahiew".to_owned()),
            ..holding
        };
        assert_eq!(balances(&spoofed, &registry).name, None);
    }

    #[test]
    fn history_reads_as_no_history_yet_before_anything_is_recorded() {
        let reader = Reader {
            account: address!("0x00000000000000000000000000000000000000aa"),
            owner: Owner::Watched,
            registry: &[],
            now: 0,
            explorer: Network::Sepolia.spec().explorer,
        };
        let empty = HistoryLines {
            coverage: "no history yet".to_owned(),
            entries: Vec::new(),
        };
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_history(dir.path(), 11_155_111, &reader).unwrap(),
            empty
        );
        drop(Disk::open(dir.path()).unwrap());
        assert_eq!(
            read_history(dir.path(), 11_155_111, &reader).unwrap(),
            empty
        );
    }

    #[test]
    fn forward_event_keeps_key_press_repeat_and_paste_and_drops_release() {
        let press = Event::Key(crossterm::event::KeyEvent::new_with_kind(
            KeyCode::Backspace,
            crossterm::event::KeyModifiers::NONE,
            KeyEventKind::Press,
        ));
        let repeat = Event::Key(crossterm::event::KeyEvent::new_with_kind(
            KeyCode::Backspace,
            crossterm::event::KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ));
        let release = Event::Key(crossterm::event::KeyEvent::new_with_kind(
            KeyCode::Backspace,
            crossterm::event::KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        let paste = Event::Paste("0xdeadbeef".to_owned());

        assert_eq!(forward_event(press.clone()), Some(press));
        assert_eq!(forward_event(repeat.clone()), Some(repeat));
        assert_eq!(forward_event(release), None);
        assert_eq!(forward_event(paste.clone()), Some(paste));
    }

    #[tokio::test]
    async fn session_forwards_bracketed_paste_to_the_unlock_prompt() {
        let app = App::new(Network::Sepolia, 11_155_111, &[], false);
        let (views, _latest) =
            watch::channel(View::new(&app, LogSnapshot::default(), Instant::now()));
        let (input_tx, input) = mpsc::unbounded_channel();
        let logs = LogBuffer::default();
        let mut ui = Ui {
            views,
            app,
            input,
            logs: &logs,
        };
        input_tx
            .send(Event::Paste("hunter2\r\n".to_owned()))
            .unwrap();
        drop(input_tx);
        let outcome = ui
            .session(
                Wallet::Keystore(PathBuf::from("/nonexistent")),
                Path::new("/nonexistent/config.toml"),
            )
            .await
            .unwrap();
        assert!(outcome.is_none());
        assert_eq!(ui.app.password.as_str(), "hunter2");
    }

    #[tokio::test]
    async fn drive_forwards_bracketed_paste_to_the_active_form_field() {
        let signer = PrivateKeySigner::from_slice(&[0x42; 32]).unwrap();
        let mut app = App::new(Network::Sepolia, 11_155_111, &[], false);
        app.unlocked(Ok(signer.address()));
        let now = Instant::now();
        app.startup(Startup::Serving, now);
        app.tick(now + app::EXCITED_FOR);
        app.health(100, 1);
        assert_eq!(app.screen, app::Screen::Ready);

        let (views, _latest) = watch::channel(View::new(&app, LogSnapshot::default(), now));
        let (input_tx, input) = mpsc::unbounded_channel();
        let logs = LogBuffer::default();
        let mut ui = Ui {
            views,
            app,
            input,
            logs: &logs,
        };
        let progress = watch::Sender::new(Startup::Serving);
        let startup = progress.subscribe();
        let (quit, quit_rx) = oneshot::channel();
        let (_node_tx, node_rx) = oneshot::channel::<Node<chibi_node::fixture::FixturePeers>>();
        let task = tokio::spawn(async move {
            let _ = quit_rx.await;
            Ok(())
        });
        input_tx.send(Event::Paste("0.25\n".to_owned())).unwrap();
        input_tx
            .send(Event::Key(KeyCode::Char('q').into()))
            .unwrap();
        let node_task = NodeTask {
            task,
            startup,
            node: node_rx,
            quit,
            rpc_url: None,
        };
        ui.drive(
            node_task,
            Session::Wallet(Arc::new(signer)),
            Path::new("/nonexistent"),
        )
        .await
        .unwrap();
        assert_eq!(ui.app.form.amount.as_str(), "0.25");
    }

    #[tokio::test]
    async fn a_corrupt_keystore_reports_its_error_inline_without_aborting_session() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("corrupt.json");
        std::fs::write(&bad, "{not valid keystore json").unwrap();
        let mut app = App::new(Network::Sepolia, 11_155_111, &[], false);
        app.setup(Some(dir.path().to_owned()));
        app.setup.choice = app::Choice::Existing;
        let (views, _latest) =
            watch::channel(View::new(&app, LogSnapshot::default(), Instant::now()));
        let (input_tx, input) = mpsc::unbounded_channel();
        let logs = LogBuffer::default();
        let mut ui = Ui {
            views,
            app,
            input,
            logs: &logs,
        };
        input_tx.send(Event::Key(KeyCode::Enter.into())).unwrap();
        input_tx
            .send(Event::Paste(bad.display().to_string()))
            .unwrap();
        input_tx.send(Event::Key(KeyCode::Enter.into())).unwrap();
        input_tx.send(Event::Paste("hunter2".to_owned())).unwrap();
        input_tx.send(Event::Key(KeyCode::Enter.into())).unwrap();
        let mut latest = ui.views.subscribe();
        let config_path = dir.path().join("config.toml");
        let (outcome, ()) = tokio::join!(ui.session(Wallet::Setup, &config_path), async {
            loop {
                latest.changed().await.unwrap();
                if format!("{:?}", *latest.borrow()).contains("cannot decrypt the keystore") {
                    break;
                }
            }
            drop(input_tx);
        });
        let outcome = outcome.expect("corrupt keystore must stay inline, not abort the TUI");
        assert!(outcome.is_none());
        assert_eq!(ui.app.screen, app::Screen::Unlock);
        assert!(
            ui.app
                .unlock_error
                .as_deref()
                .is_some_and(|err| err.contains("cannot decrypt the keystore")),
            "{:?}",
            ui.app.unlock_error
        );
    }

    #[tokio::test]
    async fn session_ticks_spinner_and_handles_ctrl_c_while_unlock_runs() {
        let app = App::new(Network::Sepolia, 11_155_111, &[], false);
        let (views, mut latest) = watch::channel(View::new(&app, LogSnapshot::default(), now()));
        let (input_tx, input) = mpsc::unbounded_channel();
        let (tick_tx, tick_rx) = mpsc::unbounded_channel();
        let logs = LogBuffer::default();
        let mut ui = Ui {
            views,
            app,
            input,
            logs: &logs,
        };
        let (gate_tx, gate_rx) = oneshot::channel::<()>();
        let gate = Arc::new(tokio::sync::Mutex::new(Some(gate_rx)));
        input_tx.send(Event::Paste("hunter2".to_owned())).unwrap();
        input_tx.send(Event::Key(KeyCode::Enter.into())).unwrap();

        let (outcome, ()) = tokio::join!(
            ui.session_with(
                Wallet::Keystore(PathBuf::from("/tmp/slow.json")),
                Path::new("/tmp/config.toml"),
                SpinnerClock::Manual(tick_rx),
                move |_path, password| {
                    let gate = Arc::clone(&gate);
                    tokio::spawn(async move {
                        if let Some(rx) = gate.lock().await.take() {
                            let _ = rx.await;
                        }
                        (Err(UnlockError::WrongPassword), password)
                    })
                },
            ),
            async {
                loop {
                    latest.changed().await.unwrap();
                    if format!("{:?}", *latest.borrow()).contains("⠋ unlocking...") {
                        break;
                    }
                }
                tick_tx.send(()).unwrap();
                input_tx.send(Event::Resize(96, 32)).unwrap();
                input_tx.send(Event::Key(KeyCode::Esc.into())).unwrap();
                input_tx
                    .send(Event::Key(KeyCode::Char('a').into()))
                    .unwrap();
                loop {
                    latest.changed().await.unwrap();
                    if format!("{:?}", *latest.borrow()).contains("⠙ unlocking...") {
                        break;
                    }
                }
                input_tx
                    .send(Event::Key(crossterm::event::KeyEvent::new(
                        KeyCode::Char('c'),
                        crossterm::event::KeyModifiers::CONTROL,
                    )))
                    .unwrap();
            }
        );
        drop(gate_tx);
        assert!(outcome.unwrap().is_none());
        assert_eq!((ui.app.width, ui.app.height), (96, 32));
        assert!(ui.app.frame >= 1, "spinner frame did not advance");
    }

    #[tokio::test]
    async fn opening_an_existing_keystore_persists_it_in_config_and_tolerates_read_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "network = \"sepolia\"\n").unwrap();
        let key_path = dir.path().join("existing.json");
        std::fs::write(&key_path, "{}").unwrap();
        let signer = PrivateKeySigner::from_slice(&[0x42; 32]).unwrap();
        let expected = signer.address();

        let mut app = App::new(Network::Sepolia, 11_155_111, &[], false);
        app.setup(Some(dir.path().to_owned()));
        app.setup.choice = app::Choice::Existing;
        let (views, _latest) = watch::channel(View::new(&app, LogSnapshot::default(), now()));
        let (input_tx, input) = mpsc::unbounded_channel();
        let (_tick_tx, tick_rx) = mpsc::unbounded_channel();
        let logs = LogBuffer::default();
        let mut ui = Ui {
            views,
            app,
            input,
            logs: &logs,
        };
        input_tx.send(Event::Key(KeyCode::Enter.into())).unwrap();
        input_tx
            .send(Event::Paste(key_path.display().to_string()))
            .unwrap();
        input_tx.send(Event::Key(KeyCode::Enter.into())).unwrap();
        input_tx.send(Event::Paste("hunter2".to_owned())).unwrap();
        input_tx.send(Event::Key(KeyCode::Enter.into())).unwrap();
        let cloned = signer.clone();
        let session = ui
            .session_with(
                Wallet::Setup,
                &config,
                SpinnerClock::Manual(tick_rx),
                move |_path, password| {
                    let signer = cloned.clone();
                    tokio::spawn(async move { (Ok(signer), password) })
                },
            )
            .await
            .unwrap();
        assert!(matches!(session, Some(Session::Wallet(s)) if s.address() == expected));
        assert_eq!(
            crate::config::Config::load(&config)
                .unwrap()
                .unwrap()
                .keystore,
            Some(key_path.clone())
        );

        let ro_config = dir.path().join("ro.toml");
        std::fs::write(&ro_config, "network = \"sepolia\"\n").unwrap();
        std::fs::set_permissions(&ro_config, std::fs::Permissions::from_mode(0o400)).unwrap();
        let mut app = App::new(Network::Sepolia, 11_155_111, &[], false);
        app.setup(Some(dir.path().to_owned()));
        app.setup.choice = app::Choice::Existing;
        let (views, _latest) = watch::channel(View::new(&app, LogSnapshot::default(), now()));
        let (input_tx, input) = mpsc::unbounded_channel();
        let (_tick_tx, tick_rx) = mpsc::unbounded_channel();
        let mut ui = Ui {
            views,
            app,
            input,
            logs: &logs,
        };
        input_tx.send(Event::Key(KeyCode::Enter.into())).unwrap();
        input_tx
            .send(Event::Paste(key_path.display().to_string()))
            .unwrap();
        input_tx.send(Event::Key(KeyCode::Enter.into())).unwrap();
        input_tx.send(Event::Paste("hunter2".to_owned())).unwrap();
        input_tx.send(Event::Key(KeyCode::Enter.into())).unwrap();
        let session = ui
            .session_with(
                Wallet::Setup,
                &ro_config,
                SpinnerClock::Manual(tick_rx),
                move |_path, password| {
                    let signer = signer.clone();
                    tokio::spawn(async move { (Ok(signer), password) })
                },
            )
            .await
            .unwrap();
        assert!(matches!(session, Some(Session::Wallet(s)) if s.address() == expected));
        assert!(
            ui.app
                .notice
                .as_ref()
                .is_some_and(|n| n.text.contains("could not record")),
            "{:?}",
            ui.app.notice
        );
    }

    #[test]
    fn base64_and_osc52_encode_rfc4648_vectors_unwrapped() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
            (
                "0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7",
                "MHgzNDk5ZGRmOUU2NmI1M0NhNDg0NTU0ZDUzMDlCZjMyNTIxQUFFNWE3",
            ),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), expected, "{input}");
        }
        let seq = osc52("foobar");
        assert_eq!(seq, "\x1b]52;c;Zm9vYmFy\x07");
        assert!(!seq.contains("\x1bPtmux;"));
    }

    #[test]
    fn render_emits_unwrapped_osc52_once_per_clipboard_sequence_number() {
        let runtime = Runtime::new().unwrap();
        let terminal = open(|| Terminal::new(TestBackend::new(80, 24)), || {}).unwrap();
        let mut app = App::new(Network::Sepolia, 11_155_111, &[], false);
        let t0 = Instant::now();
        let (views, latest) = watch::channel(View::new(&app, LogSnapshot::default(), t0));
        let (emitted_tx, emitted_rx) = std_mpsc::channel::<String>();
        let handle = runtime.handle().clone();
        let renderer = thread::spawn(move || {
            render_with(terminal, latest, &handle, |seq| {
                let _ = emitted_tx.send(seq.to_owned());
                Ok(())
            })
        });

        app.copy("0x1111".to_owned(), "address", t0);
        views
            .send(View::new(&app, LogSnapshot::default(), t0))
            .unwrap();
        assert_eq!(
            emitted_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "\x1b]52;c;MHgxMTEx\x07"
        );
        views
            .send(View::new(&app, LogSnapshot::default(), t0))
            .unwrap();

        app.copy("0x2222".to_owned(), "tx hash", t0);
        views
            .send(View::new(&app, LogSnapshot::default(), t0))
            .unwrap();
        assert_eq!(
            emitted_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "\x1b]52;c;MHgyMjIy\x07"
        );

        drop(views);
        renderer.join().unwrap().unwrap();
        assert!(emitted_rx.try_recv().is_err());
    }

    #[test]
    fn log_buffer_window_reaches_all_thousand_buffered_lines_and_clamps_offset() {
        let buffer = LogBuffer::default();
        for n in 0..1_005 {
            writeln!(buffer.make_writer(), "line {n}").unwrap();
        }
        let (lines, total, offset) = buffer.window(10, 0);
        assert_eq!((total, offset), (1_000, 0));
        assert_eq!(lines[0], "line 995");
        assert_eq!(lines[9], "line 1004");

        let (oldest, total, offset) = buffer.window(10, 5_000);
        assert_eq!((total, offset), (1_000, 990));
        assert_eq!(oldest[0], "line 5");
        assert_eq!(oldest[9], "line 14");

        let (mid, total, offset) = buffer.window(10, 500);
        assert_eq!((total, offset), (1_000, 500));
        assert_eq!(mid[0], "line 495");
        assert_eq!(mid[9], "line 504");
    }

    #[tokio::test]
    async fn drive_dispatches_history_immediately_on_watch_cursor_move_and_paused_h() {
        let dir = tempfile::tempdir().unwrap();
        drop(Disk::open(dir.path()).unwrap());
        let first = address!("0x3499ddf9E66b53Ca484554d5309Bf32521AAE5a7");
        let second = address!("0x17c5185167401ed00cf5f5b2fc97d9bbfdb7d025");
        let mut app = App::new(Network::Sepolia, 11_155_111, &[], false);
        app.watch_list(&[first, second]);
        app.history = Some(HistoryCache::default());
        app.setup(None);
        app.key_at(KeyCode::Enter.into(), now());
        app.startup(Startup::Serving, now());
        app.tick(now() + app::EXCITED_FOR);
        app.health_at(100, 1, 1, now());
        assert_eq!(app.screen, app::Screen::Watching);

        let (views, mut latest) = watch::channel(View::new(&app, LogSnapshot::default(), now()));
        let (input_tx, input) = mpsc::unbounded_channel();
        let logs = LogBuffer::default();
        let mut ui = Ui {
            views,
            app,
            input,
            logs: &logs,
        };
        let progress = watch::Sender::new(Startup::Serving);
        let startup = progress.subscribe();
        let (quit, quit_rx) = oneshot::channel();
        let (_node_tx, node_rx) = oneshot::channel::<Node<chibi_node::fixture::FixturePeers>>();
        let task = tokio::spawn(async move {
            let _ = quit_rx.await;
            Ok(())
        });
        let node_task = NodeTask {
            task,
            startup,
            node: node_rx,
            quit,
            rpc_url: None,
        };

        let (result, elapsed) =
            tokio::join!(ui.drive(node_task, Session::Watch, dir.path()), async {
                loop {
                    latest.changed().await.unwrap();
                    if format!("{:?}", *latest.borrow()).contains(&first.to_checksum(None))
                        && format!("{:?}", *latest.borrow()).contains("recent activity")
                    {
                        break;
                    }
                }
                let started = Instant::now();
                input_tx
                    .send(Event::Key(KeyCode::Char('j').into()))
                    .unwrap();
                input_tx
                    .send(Event::Key(KeyCode::Char('h').into()))
                    .unwrap();
                let second_hex = second.to_checksum(None);
                tokio::time::timeout(Duration::from_millis(500), async {
                    loop {
                        latest.changed().await.unwrap();
                        let rendered = format!("{:?}", *latest.borrow());
                        if rendered.contains(&second_hex) && rendered.contains("no history yet") {
                            break;
                        }
                    }
                })
                .await
                .expect("history must dispatch immediately without waiting for the 1 s tick");
                let elapsed = started.elapsed();
                input_tx
                    .send(Event::Key(KeyCode::Char('q').into()))
                    .unwrap();
                elapsed
            });
        result.unwrap();
        assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
        assert_eq!(ui.app.watch_selected, 1);
        assert_eq!(
            ui.app
                .history
                .as_ref()
                .and_then(|c| c.read.as_ref())
                .map(|(addr, _)| *addr),
            Some(second)
        );
    }

    #[tokio::test]
    async fn drive_keeps_requests_debouncing_while_node_is_none_and_dispatches_once_node_arrives() {
        let signer = PrivateKeySigner::from_slice(&[0x42; 32]).unwrap();
        let sender = signer.address();
        let bob = address!("0x0000000000000000000000000000000000000b0b");
        let fixture = Fixture::genesis([(sender, WorldAccount::eoa(eth(3)))]);
        let dir = tempfile::tempdir().unwrap();
        let (node, follower) = Node::with_parts(
            Fixture::spec(&[]),
            fixture.peers(),
            fixture.heads(),
            Disk::open(dir.path()).unwrap(),
            &Watchlist {
                addresses: vec![sender],
                contracts: Vec::new(),
                history: false,
            },
        )
        .await
        .unwrap();

        let ready_app = |t0: Instant| {
            let mut app = App::new(Network::Sepolia, 11_155_111, &[], false);
            app.unlocked(Ok(sender));
            app.startup(Startup::Serving, t0);
            app.tick(t0 + app::EXCITED_FOR);
            app.health_at(0, 1, 1, t0);
            app.balances_at(
                Balances {
                    eth: Some(eth(3)),
                    tokens: Vec::new(),
                    name: None,
                },
                t0,
            );
            assert_eq!(app.screen, app::Screen::Ready);
            app
        };

        let t0 = now();
        let app = ready_app(t0);
        let (views, mut latest) = watch::channel(View::new(&app, LogSnapshot::default(), t0));
        let (input_tx, input) = mpsc::unbounded_channel();
        let logs = LogBuffer::default();
        let mut ui = Ui {
            views,
            app,
            input,
            logs: &logs,
        };
        let progress = watch::Sender::new(Startup::Serving);
        let startup = progress.subscribe();
        let (quit, _quit_rx) = oneshot::channel();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (_node_tx, node_rx) = oneshot::channel::<Node<chibi_node::fixture::FixturePeers>>();
        let task = tokio::spawn(async move {
            let _ = stop_rx.await;
            Ok(())
        });
        let node_task = NodeTask {
            task,
            startup,
            node: node_rx,
            quit,
            rpc_url: None,
        };
        let (result, ()) = tokio::join!(
            ui.drive(
                node_task,
                Session::Wallet(Arc::new(signer.clone())),
                dir.path()
            ),
            async {
                input_tx.send(Event::Paste("1".to_owned())).unwrap();
                input_tx.send(Event::Key(KeyCode::Tab.into())).unwrap();
                input_tx.send(Event::Paste("alice.eth".to_owned())).unwrap();
                loop {
                    latest.changed().await.unwrap();
                    if format!("{:?}", *latest.borrow()).contains("resolving...") {
                        break;
                    }
                }
                let _ = stop_tx.send(());
            }
        );
        result.unwrap();
        assert!(
            matches!(ui.app.resolve, app::ResolveState::Debouncing { .. }),
            "ENS resolve must stay Debouncing while node is None: {:?}",
            ui.app.resolve
        );

        let (views, mut latest) = watch::channel(View::new(&ui.app, LogSnapshot::default(), now()));
        let (input_tx, input) = mpsc::unbounded_channel();
        let mut ui = Ui {
            views,
            app: ui.app,
            input,
            logs: &logs,
        };
        let progress = watch::Sender::new(Startup::Serving);
        let startup = progress.subscribe();
        let (quit, quit_rx) = oneshot::channel();
        let (node_tx, node_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = quit_rx.await;
            Ok(())
        });
        let node_task = NodeTask {
            task,
            startup,
            node: node_rx,
            quit,
            rpc_url: None,
        };
        let node_for_ens = node.clone();
        let (result, ()) = tokio::join!(
            ui.drive(
                node_task,
                Session::Wallet(Arc::new(signer.clone())),
                dir.path()
            ),
            async {
                let _ = node_tx.send(node_for_ens);
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        latest.changed().await.unwrap();
                        if !format!("{:?}", *latest.borrow()).contains("resolving...") {
                            break;
                        }
                    }
                })
                .await
                .expect("ENS request must dispatch and settle once node arrives");
                input_tx
                    .send(Event::Key(crossterm::event::KeyEvent::new(
                        KeyCode::Char('c'),
                        crossterm::event::KeyModifiers::CONTROL,
                    )))
                    .unwrap();
            }
        );
        result.unwrap();
        assert!(
            !matches!(
                ui.app.resolve,
                app::ResolveState::Debouncing { .. } | app::ResolveState::InFlight { .. }
            ),
            "ENS resolve should have settled after node arrived: {:?}",
            ui.app.resolve
        );

        let app = ready_app(now());
        let (views, mut latest) = watch::channel(View::new(&app, LogSnapshot::default(), now()));
        let (input_tx, input) = mpsc::unbounded_channel();
        let mut ui = Ui {
            views,
            app,
            input,
            logs: &logs,
        };
        let progress = watch::Sender::new(Startup::Serving);
        let startup = progress.subscribe();
        let (quit, quit_rx) = oneshot::channel();
        let (node_tx, node_rx) = oneshot::channel();
        let node_for_quote = node.clone();
        let task = tokio::spawn(async move {
            let _ = quit_rx.await;
            drop((node, follower));
            Ok(())
        });
        let node_task = NodeTask {
            task,
            startup,
            node: node_rx,
            quit,
            rpc_url: None,
        };
        let (result, ()) = tokio::join!(
            ui.drive(node_task, Session::Wallet(Arc::new(signer)), dir.path()),
            async {
                input_tx.send(Event::Paste("1".to_owned())).unwrap();
                input_tx.send(Event::Key(KeyCode::Tab.into())).unwrap();
                input_tx.send(Event::Paste(bob.to_checksum(None))).unwrap();
                loop {
                    latest.changed().await.unwrap();
                    if format!("{:?}", *latest.borrow()).contains("estimating...") {
                        break;
                    }
                }
                let _ = node_tx.send(node_for_quote);
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        latest.changed().await.unwrap();
                        if format!("{:?}", *latest.borrow()).contains("21000 gas") {
                            break;
                        }
                    }
                })
                .await
                .expect("quote must dispatch and settle once node arrives");
                input_tx
                    .send(Event::Key(crossterm::event::KeyEvent::new(
                        KeyCode::Char('c'),
                        crossterm::event::KeyModifiers::CONTROL,
                    )))
                    .unwrap();
            }
        );
        result.unwrap();
    }
}
