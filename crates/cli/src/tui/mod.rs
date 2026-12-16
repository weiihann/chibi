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
use std::io;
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

use self::app::{Action, App, Balances, CAT_FRAME, HistoryLines, HistoryPane, RequestId};
use self::transfer::{Quote, Quoted, UnlockError};
use self::view::View;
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
    pub fn tail(&self, count: usize) -> Vec<String> {
        let lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines
            .iter()
            .skip(lines.len().saturating_sub(count))
            .cloned()
            .collect()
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

/// Draws the latest view until every sender is dropped, then restores the terminal. Runs on
/// its own thread, so a terminal whose writes block stalls only this thread.
fn render<B: Backend>(
    mut terminal: Restoring<B>,
    mut views: watch::Receiver<View>,
    runtime: &Handle,
) -> Result<(), B::Error> {
    loop {
        let latest = views.borrow_and_update().clone();
        terminal.terminal.draw(|frame| view::draw(frame, latest))?;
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
    Estimated(Box<(Quote, u64, Result<Quoted, String>)>),
    Resolved(RequestId, Result<Address, String>),
    Sent(Result<TxHash, String>),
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
    app.history = node_config.watch.history.then(HistoryPane::default);
    let data_dir = node_config.data_dir.clone();
    if wallet == Wallet::Setup {
        app.setup(process_env("HOME").map(PathBuf::from));
    }
    let terminal = open(init, restore).wrap_err("cannot open the terminal UI")?;
    (app.width, app.height) = crossterm::terminal::size().unwrap_or_default();
    let (input_tx, input) = mpsc::unbounded_channel();
    let reader = thread::spawn(move || read_input(&input_tx));
    let (views, latest) = watch::channel(View::new(&app, Vec::new(), Instant::now()));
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
    /// its details end on that screen, so the next key scrolls them against what is drawn.
    fn draw(&mut self) -> eyre::Result<()> {
        let logs = if self.app.logs {
            self.logs.tail(usize::from(view::LOG_PANE_LINES))
        } else {
            Vec::new()
        };
        let now = Instant::now();
        self.app.shown(now);
        self.app.set_detail_end(view::detail_end(&self.app));
        self.views
            .send(View::new(&self.app, logs, now))
            .map_err(|_| eyre::eyre!("the terminal UI stopped drawing"))
    }

    /// Unlocks the named keystore, or sets up a wallet, until a signer is ready, or watches
    /// without one. A new keystore or watched address is recorded in the config file at
    /// `config`. `None` when the user quits first.
    async fn session(&mut self, wallet: Wallet, config: &Path) -> eyre::Result<Option<Session>> {
        let mut keystore = match wallet {
            Wallet::Keystore(path) => Some(path),
            Wallet::Setup => None,
        };
        let shutdown = run::shutdown_signal();
        tokio::pin!(shutdown);
        loop {
            self.draw()?;
            let event = tokio::select! {
                event = self.input.recv() => event,
                _ = &mut shutdown => return Ok(None),
                () = self.views.closed() => eyre::bail!("the terminal UI stopped drawing"),
            };
            let key = match event {
                None => return Ok(None),
                Some(Event::Resize(width, height)) => {
                    (self.app.width, self.app.height) = (width, height);
                    continue;
                }
                Some(Event::Paste(text)) => {
                    self.app.paste(&text, Instant::now());
                    continue;
                }
                Some(Event::Key(key)) => key,
                Some(Event::FocusGained | Event::FocusLost | Event::Mouse(_)) => continue,
            };
            match self.app.key(key) {
                Some(Action::Unlock) => {
                    let Some(path) = keystore.clone() else {
                        eyre::bail!("the TUI asked to unlock with no keystore");
                    };
                    self.draw()?;
                    let password = self.app.take_password();
                    let (unlocked, password) = tokio::task::spawn_blocking(move || {
                        (transfer::unlock(&path, &password), password)
                    })
                    .await?;
                    self.app.return_password(password);
                    match unlocked {
                        Ok(signer) => {
                            self.app.unlocked(Ok(signer.address()));
                            return Ok(Some(Session::Wallet(Arc::new(signer))));
                        }
                        Err(UnlockError::WrongPassword) => {
                            self.app
                                .unlocked(Err(UnlockError::WrongPassword.to_string()));
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
                Some(Action::Open(path)) => keystore = Some(path),
                Some(Action::Save) => {
                    let Some(secret) = self.app.take_secret() else {
                        eyre::bail!("the TUI asked to save with no wallet to save");
                    };
                    self.draw()?;
                    let password = self.app.take_password();
                    let target = config.to_owned();
                    let (saved, password) = tokio::task::spawn_blocking(move || {
                        (wallet::save(&secret, &password, &target), password)
                    })
                    .await?;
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
                tokio::select! {
                    joined = &mut serving => {
                        return Ok(match joined {
                            Ok(served) => served,
                            Err(err) => Err(err).wrap_err("the node task failed"),
                        });
                    }
                    changed = startup.changed(), if startup_open => match changed {
                        Ok(()) => self.app.startup(*startup.borrow_and_update(), Instant::now()),
                        Err(_) => startup_open = false,
                    },
                    started = &mut node_rx, if node_pending => {
                        node_pending = false;
                        if quit.is_some() {
                            node = started.ok();
                        }
                    }
                    Some(event) = self.input.recv() => {
                        match event {
                            Event::Resize(width, height) => {
                                (self.app.width, self.app.height) = (width, height);
                            }
                            Event::Paste(text) => {
                                self.app.paste(&text, Instant::now());
                            }
                            Event::Key(key) => match self.app.key(key) {
                                Some(Action::Quit) => {
                                    if let Some(quit) = quit.take() {
                                        let _ = quit.send(());
                                        self.app.notice = Some("shutting down...".to_owned());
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
                        Ok(Done::Balances(balances)) => self.app.refreshed(balances),
                        Ok(Done::History(account, lines)) => self.app.history_read(account, lines),
                        Ok(Done::Estimated(estimated)) => {
                            let (quote, head, quoted) = *estimated;
                            self.app.estimated(quote, head, quoted);
                        }
                        Ok(Done::Resolved(id, resolved)) => self.app.resolved(id, resolved),
                        Ok(Done::Sent(sent)) => self.app.sent(sent),
                        Err(err) if err.is_cancelled() => {}
                        Err(err) => return Err(err).wrap_err("a TUI task failed"),
                    },
                    _ = frames.tick(), if self.app.cat().is_some() => {}
                    _ = ticks.tick() => {
                        self.app.tick(Instant::now());
                        if let Some(node) = &node {
                            let health = node.health();
                            self.app.health(health.head.number, health.state_peers);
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
                                self.app.tracked(tracked);
                            }
                        }
                    }
                }
                let Session::Wallet(signer) = &session else {
                    continue;
                };
                if let (Some(node), Some(resolver), Some((name, id))) =
                    (&node, resolver, self.app.resolve_request())
                {
                    let node = node.clone();
                    let from = signer.address();
                    tasks.spawn(async move {
                        let resolved = transfer::resolve(&node, resolver, from, &name).await;
                        Done::Resolved(id, resolved)
                    });
                }
                if let (Some(node), Some(quote)) = (&node, self.app.estimate_request()) {
                    let node = node.clone();
                    let from = signer.address();
                    let head = self.app.head;
                    tasks.spawn(async move {
                        let quoted = transfer::quote(&node, from, &quote)
                            .await
                            .map_err(|err| err.to_string());
                        Done::Estimated(Box::new((quote, head, quoted)))
                    });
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
    use std::io::Write as _;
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
        let (views, latest) = watch::channel(View::new(&app, Vec::new(), Instant::now()));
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
        let (views, latest) = watch::channel(View::new(&app, Vec::new(), Instant::now()));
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
        };
        tokio::time::timeout(
            Duration::from_secs(5),
            ui.drive(node_task, Session::Wallet(Arc::new(signer)), dir.path()),
        )
        .await
        .expect("the UI ends while the terminal blocks")
        .unwrap();
        assert_eq!(ui.app.notice.as_deref(), Some("shutting down..."));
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
            let (views, latest) = watch::channel(View::new(&app, Vec::new(), Instant::now()));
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
        let (views, _latest) = watch::channel(View::new(&app, Vec::new(), Instant::now()));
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

        let (views, _latest) = watch::channel(View::new(&app, Vec::new(), now));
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
}
