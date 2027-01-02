//! The terminal runtime: the event loop that turns the pure Slice 8 [`App`] core
//! into a running TUI. A crossterm event thread and a refresh worker thread both
//! feed one `mpsc` channel of [`Msg`]; the UI thread `recv`s each message, calls
//! [`App::reduce`], executes the returned [`Effect`]s, and redraws via
//! [`crate::app::view::draw`]. Terminal setup/teardown installs a panic hook that
//! restores the terminal (the session-tui pattern). See `plans/slices/slice-9.md`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{self, Stdout, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crossterm::event::{self, Event, KeyEvent};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::app::{App, Effect, Msg, RefreshScope, RepoSync, RepoSyncOutcome, context, keys, view};
use crate::bd::{BdCli, BdClient, BdError, RepoSyncReport};
use crate::cache;
use crate::cli::{CliError, load_roster, run_doctor, sanitize, version_gate};
use crate::config::{Config, Paths};
use crate::hub::{self, hub_dir};
use crate::refresh::{self, AttributionGeneration, HubGenerationToken, RefreshError};
use crate::snapshot::{self, Row, Snapshot, StatusFilter};
use crate::ui_state;
use crate::watch::{BdJournal, Report, WatchList, Watcher};

/// How long the event thread blocks on `event::poll` before re-checking the stop
/// flag, so a quit is observed promptly without a busy loop.
const INPUT_POLL: Duration = Duration::from_millis(100);

/// How long the UI thread waits for a message before redrawing anyway, so the
/// status bar's last-refreshed age advances while the user is idle.
const TICK: Duration = Duration::from_secs(1);

/// The most characters of a copied command/block shown in the status-bar
/// confirmation before it is truncated with an ellipsis.
const COPY_SUMMARY_MAX: usize = 72;

type Tui = Terminal<CrosstermBackend<Stdout>>;

#[derive(Debug, Clone, Default)]
pub struct PipelineMetrics {
    pub total: Duration,
    pub version: Duration,
    pub reconcile: Duration,
    pub source_wall: Duration,
    pub sync: Duration,
    pub ready: Duration,
    pub calls: OperationCounts,
    pub sync_report: Option<RepoSyncReport>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct OperationCounts {
    pub version: usize,
    pub export: usize,
    pub issue_prefix: usize,
    pub repo_sync: usize,
    pub ready: usize,
    pub search: usize,
}

#[derive(Default)]
pub(crate) struct RuntimeRefreshState {
    compatibility: OnceLock<Result<(), String>>,
    hub_access: RwLock<HubGenerationState>,
    // Detail tokens start at one. Zero means there is no pending detail pane.
    pending_detail: AtomicU64,
    maps: Mutex<HashMap<AttributionGeneration, Arc<refresh::PrefixMap>>>,
    /// The `--watch` watcher, if live refresh is on. Each refresh hands it the
    /// roster it reloaded, so a repo added mid-session gets a follower too.
    watcher: OnceLock<Watcher>,
    startup_watch: StartupWatch,
    diagnostics: StartupDiagnostics,
}

/// Hold startup journal batches until the full refresh completes. An export
/// covers only batches delivered before it begins. Late replay may cause an
/// extra refresh, but an event racing an export can never be discarded.
#[derive(Default)]
struct StartupWatch {
    inner: Mutex<StartupWatchState>,
}

#[derive(Default)]
struct StartupWatchState {
    active: bool,
    pending: BTreeSet<PathBuf>,
    covered: BTreeSet<PathBuf>,
    full: bool,
}

impl StartupWatch {
    fn hold(&self, scope: RefreshScope) -> Option<RefreshScope> {
        let state = self.inner.lock().expect("startup watch poisoned");
        if !state.active {
            return Some(scope);
        }
        None
    }

    fn observe(&self, report: &Report) {
        let mut state = self.inner.lock().expect("startup watch poisoned");
        if !state.active {
            return;
        }
        match report {
            Report::Changed { repo, .. } => {
                state.pending.insert(repo.clone());
            }
            Report::Rebaseline { .. } => state.full = true,
            Report::Warning(_) => {}
        }
    }

    fn before_export(&self, repo: &Path) {
        let mut state = self.inner.lock().expect("startup watch poisoned");
        if state.active && state.pending.remove(repo) {
            state.covered.insert(repo.to_path_buf());
        }
    }

    fn finish(&self, successful: bool) -> Option<RefreshScope> {
        let mut state = self.inner.lock().expect("startup watch poisoned");
        if !state.active {
            return None;
        }
        state.active = false;
        let covered = std::mem::take(&mut state.covered);
        if !successful {
            state.pending.extend(covered);
        }
        if state.full {
            return Some(RefreshScope::Full);
        }
        let repos = std::mem::take(&mut state.pending);
        (!repos.is_empty()).then_some(RefreshScope::Repos(repos))
    }
}

struct StartupDiagnostics {
    enabled: AtomicBool,
    started: Instant,
    samples: Mutex<serde_json::Map<String, serde_json::Value>>,
}

impl Default for StartupDiagnostics {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            started: Instant::now(),
            samples: Mutex::default(),
        }
    }
}

impl StartupDiagnostics {
    fn record(&self, key: &str, value: serde_json::Value) {
        if self.enabled.load(Ordering::Relaxed) {
            self.samples
                .lock()
                .expect("diagnostics poisoned")
                .insert(key.into(), value);
        }
    }

    fn elapsed_ms(&self) -> f64 {
        self.started.elapsed().as_secs_f64() * 1000.0
    }

    fn refresh(&self, metrics: &PipelineMetrics, success: bool) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let mut samples = self.samples.lock().expect("diagnostics poisoned");
        samples.entry("initial_refresh".to_string()).or_insert_with(|| serde_json::json!({
            "completed_ms": self.elapsed_ms(), "success": success,
            "pipeline_ms": metrics.total.as_secs_f64() * 1000.0,
            "version_ms": metrics.version.as_secs_f64() * 1000.0,
            "reconcile_ms": metrics.reconcile.as_secs_f64() * 1000.0,
            "exports_ms": metrics.source_wall.as_secs_f64() * 1000.0,
            "sync_ms": metrics.sync.as_secs_f64() * 1000.0,
            "read_ms": metrics.ready.as_secs_f64() * 1000.0,
            "calls": {"version": metrics.calls.version, "export": metrics.calls.export,
                "prefix": metrics.calls.issue_prefix, "sync": metrics.calls.repo_sync, "read": metrics.calls.ready}
        }));
    }
}

#[derive(Debug, Clone)]
struct VerifiedAttribution {
    generation: AttributionGeneration,
    hub_token: HubGenerationToken,
    candidate: refresh::AttributionCandidate,
}

#[derive(Debug, Default)]
struct HubGenerationState {
    next_generation: u64,
    current_hub: Option<VerifiedAttribution>,
}

impl RuntimeRefreshState {
    // Serialize local hub workers before they attempt the cross-process lock.
    fn lock_hub_worker(&self) -> std::sync::RwLockWriteGuard<'_, HubGenerationState> {
        self.hub_access
            .write()
            .expect("hub generation state poisoned")
    }

    fn map_for(&self, generation: AttributionGeneration) -> Option<Arc<refresh::PrefixMap>> {
        self.maps
            .lock()
            .expect("attribution map registry poisoned")
            .get(&generation)
            .cloned()
    }

    fn register_map(&self, generation: AttributionGeneration, map: Arc<refresh::PrefixMap>) {
        self.maps
            .lock()
            .expect("attribution map registry poisoned")
            .insert(generation, map);
    }

    /// Follow any `roster` repo the watcher (if running) doesn't follow yet.
    fn watch_roster(&self, paths: &Paths, roster: &Config) {
        if let Some(watcher) = self.watcher.get() {
            watcher.follow(watch_list(paths, roster));
        }
    }

    fn prune(&self, retained: &HashSet<AttributionGeneration>) {
        let Ok(hub) = self.hub_access.try_read() else {
            return;
        };
        let current = hub.current_hub.as_ref().map(|current| current.generation);
        self.maps
            .lock()
            .expect("attribution map registry poisoned")
            .retain(|generation, _| Some(*generation) == current || retained.contains(generation));
    }
}

/// What the UI thread consumes from its one channel: a **raw** key event from the
/// input thread, or an app [`Msg`] from a background worker.
///
/// Keys arrive raw (not pre-decoded) so [`keys::map_key`] runs on the UI thread
/// against the app's *live* search-input focus. Because the channel preserves
/// order, a `/` that opens the search editor is reduced before the next key is
/// decoded — so a pasted `/query` burst can never decode `query`'s characters as
/// commands (e.g. `q` quitting) the way a producer-thread decoder racing an
/// asynchronously-published mode flag could.
#[derive(Debug)]
pub(crate) enum Incoming {
    /// A raw key press/repeat, decoded on the UI thread against live app state.
    Key(KeyEvent),
    /// An app message from a background worker (refresh / detail / search).
    Msg(Msg),
    /// A row-bearing result whose immutable attribution map must be registered
    /// before the app can retain those rows.
    AttributedMsg {
        msg: Msg,
        generation: AttributionGeneration,
        map: Arc<refresh::PrefixMap>,
    },
}

impl From<Msg> for Incoming {
    fn from(msg: Msg) -> Self {
        Incoming::Msg(msg)
    }
}

/// Launch the interactive TUI (bare `hank`). Sets up the terminal, runs the event
/// loop, and always restores the terminal before returning — even on error, so a
/// failure never leaves the user's terminal wedged. `roster` is the launch roster,
/// used to validate the on-disk cache that paints the first frame and to pick the
/// repos a `watch` [`Watcher`] starts following; every refresh re-reads
/// `config.toml` (see [`reloading_refresh_worker`]) and the watcher follows any
/// repo added since. With `watch`, the watcher follows each repo's events
/// journal and refreshes just the repos that change.
pub fn run(paths: &Paths, roster: Config, watch: bool) -> Result<(), CliError> {
    run_with_diagnostics(paths, roster, watch, None)
}

/// Write opt-in startup measurements after restoring the terminal. No
/// diagnostic output is interleaved with the TUI or normal command output.
pub fn run_with_diagnostics(
    paths: &Paths,
    roster: Config,
    watch: bool,
    output: Option<&Path>,
) -> Result<(), CliError> {
    let state = Arc::new(RuntimeRefreshState::default());
    state
        .diagnostics
        .enabled
        .store(output.is_some(), Ordering::Relaxed);
    let mut terminal = setup_terminal().map_err(CliError::Io)?;
    let loop_result = event_loop(&mut terminal, paths, &roster, watch, &state);
    let restore_result = restore_terminal(&mut terminal);
    let diagnostic_result = (|| -> io::Result<()> {
        if let Some(output) = output {
            let samples = state
                .diagnostics
                .samples
                .lock()
                .expect("diagnostics poisoned");
            let bytes = serde_json::to_vec_pretty(&*samples).map_err(io::Error::other)?;
            std::fs::write(output, bytes)?;
        }
        Ok(())
    })();
    loop_result?;
    restore_result.map_err(CliError::Io)?;
    diagnostic_result.map_err(CliError::Io)?;
    Ok(())
}

/// The UI thread: spawn the input + initial-refresh producers, then consume
/// messages, reduce, execute effects, and redraw until the app is done.
fn event_loop(
    terminal: &mut Tui,
    paths: &Paths,
    roster: &Config,
    watch: bool,
    refresh_state: &Arc<RuntimeRefreshState>,
) -> Result<(), CliError> {
    let (tx, rx) = mpsc::channel::<Incoming>();
    let stop = Arc::new(AtomicBool::new(false));

    let input_handle = {
        let tx = tx.clone();
        let stop = Arc::clone(&stop);
        thread::spawn(move || input_thread(&tx, &stop))
    };

    // Cached rows paint immediately, retaining their original age, before the real refresh
    // below has a chance to land, so launch never sits in `Loading` behind a
    // slow `bd ready` when yesterday's rows would do. `hydrate_from_cache`
    // (unlike `reduce(Msg::RefreshCompleted { .. })`) leaves `stale` alone,
    // so the born-stale in-flight guard the constructor reserves for the launch
    // refresh below stays armed the whole time. A missing/corrupt
    // cache is a silent no-op: the app stays `Loading` exactly as before
    // this existed.
    let cache_started = Instant::now();
    let (mut app, cache_reason) = initial_app_with_reason(paths, roster, SystemTime::now());
    refresh_state.diagnostics.record(
        "cache_load_ms",
        serde_json::json!(cache_started.elapsed().as_secs_f64() * 1000.0),
    );
    // In-flight background workers (refresh *and* detail), tracked so shutdown can
    // wait for the running bd subprocess to finish and release the hub lock —
    // never orphaning a child that would keep mutating the hub after hank's lock
    // has dropped. Finished handles are pruned on each new spawn so the vec cannot
    // grow across a long session (the Slice 8 guard bounds live refresh workers to
    // one; detail fetches are short and pruned likewise).
    let mut worker_handles: Vec<thread::JoinHandle<()>> = Vec::new();
    refresh_state
        .diagnostics
        .record("cache", serde_json::json!(cache_reason));
    // Installed before the launch refresh is spawned, so a repo that joins the
    // roster between `main` loading it and that refresh reloading it is still
    // handed to the watcher; later refreshes add repos that join mid-session.
    // Anything the watcher reports queues behind the launch refresh: the app is
    // born stale, holding the in-flight slot until that refresh completes.
    if watch {
        app.set_watching(true);
        refresh_state
            .startup_watch
            .inner
            .lock()
            .expect("startup watch poisoned")
            .active = true;
        let tx = tx.clone();
        let state = Arc::clone(refresh_state);
        let observed_state = Arc::clone(refresh_state);
        let watcher = Watcher::start_observed(
            Arc::new(BdJournal::new()),
            watch_list(paths, roster),
            paths.events_checkpoints_file().to_path_buf(),
            roster_allows(paths.clone()),
            move |msg| {
                let msg = match msg {
                    Msg::WatchChanged(scope) => {
                        state.startup_watch.hold(scope).map(Msg::WatchChanged)
                    }
                    msg => Some(msg),
                };
                if let Some(msg) = msg {
                    let _ = tx.send(msg.into());
                }
            },
            move |report| observed_state.startup_watch.observe(report),
        );
        // Only ever set here, so this cannot already hold a watcher.
        let _ = refresh_state.watcher.set(watcher);
    }

    // The App is born stale; launch immediately kicks off the first refresh.
    worker_handles.push(spawn_refresh(
        &tx,
        paths,
        Arc::clone(refresh_state),
        RefreshScope::Full,
        app.status(),
    ));

    // Run the render/reduce loop, then join threads *unconditionally* — for a
    // clean quit and for every error return alike — so a terminal write failure
    // can never detach the input thread or an in-flight worker (which would
    // orphan its bd subprocess while our process exits and drops the hub lock).
    let result = ui_loop(
        terminal,
        &rx,
        &tx,
        &mut app,
        &mut worker_handles,
        paths,
        refresh_state,
    );
    refresh_state.pending_detail.store(0, Ordering::Relaxed);
    stop.store(true, Ordering::SeqCst);
    if let Some(watcher) = refresh_state.watcher.get() {
        watcher.stop();
    }
    let _ = input_handle.join();
    for handle in worker_handles {
        let _ = handle.join();
    }
    result
}

/// Restore persisted UI preferences before hydrating cached rows, preserving
/// the app's born-stale launch-refresh guard.
#[cfg(test)]
fn initial_app(paths: &Paths, roster: &Config, now: SystemTime) -> App {
    initial_app_with_reason(paths, roster, now).0
}

fn initial_app_with_reason(paths: &Paths, roster: &Config, now: SystemTime) -> (App, &'static str) {
    let mut app = App::with_ui_state(ui_state::load(paths.ui_state_file()));
    let (snapshot, mut reason) = cache::load_diagnostic(paths.cache_file(), now, roster, true);
    if let Some(snapshot) = snapshot {
        if snapshot.status != app.status() {
            reason = "status";
        }
        app.hydrate_from_cache(snapshot);
    }
    (app, reason)
}

/// The render/reduce loop, factored out so [`event_loop`] can join its threads
/// whether this returns `Ok` (a `q` quit) or `Err` (a terminal draw failure).
#[allow(clippy::too_many_arguments)]
fn ui_loop(
    terminal: &mut Tui,
    rx: &Receiver<Incoming>,
    tx: &Sender<Incoming>,
    app: &mut App,
    worker_handles: &mut Vec<thread::JoinHandle<()>>,
    paths: &Paths,
    refresh_state: &Arc<RuntimeRefreshState>,
) -> Result<(), CliError> {
    draw(terminal, app)?;
    refresh_state.diagnostics.record(
        "first_frame_ms",
        serde_json::json!(refresh_state.diagnostics.elapsed_ms()),
    );
    // Redraw on every message and on every idle tick, so the staleness age keeps
    // advancing even while no messages arrive. `Disconnected` cannot occur while
    // the caller still holds `tx`, but is handled defensively as a clean exit.
    loop {
        let mut refreshed = false;
        match rx.recv_timeout(TICK) {
            Ok(incoming) => {
                // Decode a raw key against the app's *current* search focus (so a
                // pasted `/query` burst can't run `query` as commands); worker
                // messages pass through. An unmapped key yields no message.
                let msg = match incoming {
                    Incoming::Key(key) => keys::map_key(key, app.input_context()),
                    Incoming::Msg(msg) => Some(msg),
                    Incoming::AttributedMsg {
                        msg,
                        generation,
                        map,
                    } => {
                        refresh_state.register_map(generation, map);
                        Some(msg)
                    }
                };
                if let Some(msg) = msg {
                    refreshed = matches!(&msg, Msg::RefreshCompleted { snapshot: Some(snapshot), .. } if snapshot.status == app.status());
                    let effects = app.reduce(msg);
                    refresh_state
                        .pending_detail
                        .store(app.pending_detail_token().unwrap_or(0), Ordering::Relaxed);
                    for effect in effects {
                        execute_effect(effect, tx, worker_handles, paths, refresh_state);
                    }
                    refresh_state.prune(&app.attribution_generations());
                    if app.is_done() {
                        return Ok(());
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        draw(terminal, app)?;
        if refreshed && refresh_state.diagnostics.enabled.load(Ordering::Relaxed) {
            refresh_state
                .diagnostics
                .samples
                .lock()
                .expect("diagnostics poisoned")
                .entry("first_refreshed_frame_ms")
                .or_insert_with(|| serde_json::json!(refresh_state.diagnostics.elapsed_ms()));
        }
    }
}

/// Perform one [`Effect`] by spawning the matching background worker, tracking
/// its handle for shutdown. The single dispatch point for every effect `reduce`
/// returns — Slice 11's `Effect::Search` slots in as one more arm with no change
/// to [`ui_loop`]. Finished handles are pruned first so the vec stays bounded.
fn execute_effect(
    effect: Effect,
    tx: &Sender<Incoming>,
    worker_handles: &mut Vec<thread::JoinHandle<()>>,
    paths: &Paths,
    refresh_state: &Arc<RuntimeRefreshState>,
) {
    worker_handles.retain(|h| !h.is_finished());
    let handle = match effect {
        Effect::Refresh { scope, status } => {
            spawn_refresh(tx, paths, Arc::clone(refresh_state), scope, status)
        }
        Effect::LoadStatus { status, token } => {
            spawn_status_load(tx, paths, status, token, Arc::clone(refresh_state))
        }
        Effect::FetchDetail { id, token } => {
            spawn_detail(tx, paths, id, token, Arc::clone(refresh_state))
        }
        Effect::Search { query, token } => {
            spawn_search(tx, paths, query, token, Arc::clone(refresh_state))
        }
        Effect::Copy {
            row,
            markdown,
            token,
        } => {
            let map = row
                .attribution_generation
                .and_then(|generation| refresh_state.map_for(generation));
            spawn_copy(
                tx,
                paths,
                *row,
                markdown,
                token,
                map,
                Arc::clone(refresh_state),
            )
        }
        // Not a worker: write the OSC 52 escape here, on the UI thread that owns
        // the tty, so it can never interleave with a ratatui draw. Returns without
        // a handle to track.
        Effect::WriteClipboard(payload) => {
            write_clipboard(&payload);
            return;
        }
        // Detached on purpose: a sleeping retry must not hold up shutdown, and
        // its send simply fails once the UI loop is gone.
        Effect::RetryWatch { scope, after } => {
            let tx = tx.clone();
            thread::spawn(move || {
                thread::sleep(after);
                let _ = tx.send(Msg::WatchChanged(scope).into());
            });
            return;
        }
        Effect::CheckHealth { token } => spawn_health(tx, paths, token),
        Effect::PersistUiState(state) => {
            let result = ui_state::save(paths.ui_state_file(), &state)
                .map_err(|error| sanitize(&format!("couldn't save view settings: {error}")));
            let _ = tx.send(Msg::UiStatePersisted { state, result }.into());
            return;
        }
        // The reducer has already committed to this action. Executing claim,
        // close, or priority belongs to the BdClient slice; doing it here
        // would write issue data before that slice exists.
        Effect::Triage(_) => return,
    };
    worker_handles.push(handle);
}

/// Render the current state with a fresh `now` for the staleness age.
fn draw(terminal: &mut Tui, app: &mut App) -> Result<(), CliError> {
    let mut detail_max_scroll = None;
    terminal
        .draw(|frame| {
            detail_max_scroll = view::draw(frame, app, SystemTime::now());
        })
        .map_err(CliError::Io)?;
    if let Some(max_scroll) = detail_max_scroll {
        let effects = app.reduce(Msg::DetailScrollBounds { max_scroll });
        debug_assert!(effects.is_empty());
    }
    Ok(())
}

/// Spawn a background refresh worker that reports over `tx`, returning its join
/// handle so the event loop can wait for it on shutdown. Clones the paths into
/// the thread and builds a fresh [`BdCli`] (stateless); the worker reads the
/// roster itself.
fn spawn_refresh(
    tx: &Sender<Incoming>,
    paths: &Paths,
    state: Arc<RuntimeRefreshState>,
    scope: RefreshScope,
    status: StatusFilter,
) -> thread::JoinHandle<()> {
    let tx = tx.clone();
    let paths = paths.clone();
    thread::spawn(move || reloading_refresh_worker(&BdCli::new(), paths, tx, state, scope, status))
}

/// Reload the roster inside the hub transaction so a queued refresh sees
/// roster edits and prunes that completed while it was waiting.
fn reloading_refresh_worker(
    bd: &impl BdClient,
    paths: Paths,
    tx: Sender<Incoming>,
    state: Arc<RuntimeRefreshState>,
    scope: RefreshScope,
    status: StatusFilter,
) {
    refresh_worker_for_roster(bd, None, paths, tx, state, scope, status);
}

/// The watcher's view of `roster`: [`watched_repos`] plus the repos marked
/// `unwatched`, normalized the same way, whose journal it must not turn on.
fn watch_list(paths: &Paths, roster: &Config) -> WatchList {
    WatchList {
        repos: watched_repos(paths, roster),
        opted_out: roster
            .repos
            .iter()
            .filter(|entry| entry.unwatched)
            .map(|entry| refresh::normalize_path(&paths.resolve_roster_path(&entry.path)))
            .collect(),
    }
}

/// The watcher's last word before turning a journal on: reload the roster
/// from disk, so a `hank repos unwatch` saved since the last refresh is
/// honored. An unreadable roster allows nothing.
fn roster_allows(paths: Paths) -> impl Fn(&Path) -> bool + Send + Sync + 'static {
    move |repo: &Path| {
        load_roster(&paths).is_ok_and(|roster| watch_list(&paths, &roster).allows(repo))
    }
}

/// The resolved, deduplicated roster paths the watcher follows, normalized the
/// same way a scoped refresh matches them.
fn watched_repos(paths: &Paths, roster: &Config) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    roster
        .repos
        .iter()
        .map(|entry| refresh::normalize_path(&paths.resolve_roster_path(&entry.path)))
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

/// The refresh worker body: announce the start, run the pipeline, cache a
/// successful snapshot to disk (best-effort — a write failure never blocks
/// delivery), then send exactly one atomic completion. Owned args so it moves
/// cleanly into a thread; unit-tested directly with a [`crate::bd::FakeBdClient`]
/// and a channel.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn refresh_worker(
    bd: impl BdClient,
    roster: Config,
    paths: Paths,
    tx: Sender<Incoming>,
) {
    refresh_worker_for_roster(
        &bd,
        Some(&roster),
        paths,
        tx,
        Arc::new(RuntimeRefreshState::default()),
        RefreshScope::Full,
        StatusFilter::Ready,
    );
}

#[cfg(test)]
fn refresh_worker_with_state(
    bd: &impl BdClient,
    roster: Config,
    paths: Paths,
    tx: Sender<Incoming>,
    state: Arc<RuntimeRefreshState>,
    scope: RefreshScope,
    status: StatusFilter,
) {
    refresh_worker_for_roster(bd, Some(&roster), paths, tx, state, scope, status);
}

fn refresh_worker_for_roster(
    bd: &impl BdClient,
    roster: Option<&Config>,
    paths: Paths,
    tx: Sender<Incoming>,
    state: Arc<RuntimeRefreshState>,
    scope: RefreshScope,
    status: StatusFilter,
) {
    let _ = tx.send(Msg::RefreshStarted.into());
    let only = match scope {
        RefreshScope::Full => None,
        RefreshScope::Repos(repos) => Some(repos.into_iter().collect::<HashSet<_>>()),
    };
    let mut metrics = PipelineMetrics::default();
    let mut syncs = None;
    let (verified, warnings) = gather_verified_snapshot(
        bd,
        roster,
        &paths,
        &state,
        only.as_ref(),
        status,
        &mut metrics,
        &mut syncs,
    );
    let caught_up = verified.is_some()
        && syncs.as_ref().is_some_and(|(_, repos)| {
            repos
                .iter()
                .all(|repo| !matches!(repo.outcome, RepoSyncOutcome::Failed(_)))
        });
    let pending_watch = state.startup_watch.finish(caught_up);
    state.diagnostics.refresh(&metrics, verified.is_some());
    let snapshot = verified.map(|read| {
        let _ = hub::save_snapshot(&paths, &read.snapshot, &read.roster, &read.map, &read.token);
        read.snapshot
    });
    if let Some((synced_at, repos)) = syncs {
        let _ = tx.send(Msg::RepoSyncs { synced_at, repos }.into());
    }
    let _ = tx.send(Msg::RefreshCompleted { snapshot, warnings }.into());
    if let Some(scope) = pending_watch {
        let _ = tx.send(Msg::WatchChanged(scope).into());
    }
}

/// Each repo's part in a synced refresh, as the app's [`RepoSync`]: a missing
/// roster path or the repo's first error (sanitized, with a count of the rest)
/// is a failure; otherwise it exported cleanly or was carried over.
fn repo_syncs(repos: &[refresh::RepoRefresh]) -> Vec<RepoSync> {
    repos
        .iter()
        .map(|repo| {
            let outcome = if !repo.path.exists() {
                RepoSyncOutcome::Failed("repo path is missing".to_string())
            } else if let Some(first) = repo.errors.first() {
                let mut message = sanitize(&first.to_string());
                if repo.errors.len() > 1 {
                    message.push_str(&format!(" (+{} more)", repo.errors.len() - 1));
                }
                RepoSyncOutcome::Failed(message)
            } else if repo.carried {
                RepoSyncOutcome::Carried
            } else {
                RepoSyncOutcome::Exported
            };
            RepoSync {
                path: repo.path.clone(),
                prefix: repo.prefix.clone(),
                outcome,
            }
        })
        .collect()
}

/// Spawn the health panel's `hank doctor` run, reporting over `tx`.
fn spawn_health(tx: &Sender<Incoming>, paths: &Paths, token: u64) -> thread::JoinHandle<()> {
    let tx = tx.clone();
    let paths = paths.clone();
    thread::spawn(move || health_worker(&BdCli::new(), &paths, &tx, token))
}

/// Run `hank doctor` into a buffer and send its output back for the health
/// panel. Doctor itself tolerates a missing bd or a broken roster, so only an
/// output failure reaches the panel as an error.
fn health_worker(bd: &impl BdClient, paths: &Paths, tx: &Sender<Incoming>, token: u64) {
    let mut out = Vec::new();
    let report = match run_doctor(bd, paths, &mut out) {
        Ok(()) => Ok(String::from_utf8_lossy(&out).into_owned()),
        Err(error) => Err(sanitize(&format!("hank doctor failed: {error}"))),
    };
    let _ = tx.send(Msg::HealthReport { token, report }.into());
}

/// Spawn a background detail worker that reports over `tx`, returning its join
/// handle so the event loop can wait for it on shutdown. Clones the paths into
/// the thread and builds a fresh [`BdCli`] (stateless).
fn spawn_detail(
    tx: &Sender<Incoming>,
    paths: &Paths,
    id: String,
    token: u64,
    state: Arc<RuntimeRefreshState>,
) -> thread::JoinHandle<()> {
    let tx = tx.clone();
    let paths = paths.clone();
    thread::spawn(move || detail_worker(BdCli::new(), paths, id, token, tx, &state))
}

/// Fetch detail if the pane still needs this request after the hub becomes
/// available. Echo the token so the reducer can discard a late response.
/// Owned args so it moves cleanly into a thread; unit-tested directly with a
/// [`crate::bd::FakeBdClient`] and a channel.
pub(crate) fn detail_worker(
    bd: impl BdClient,
    paths: Paths,
    id: String,
    token: u64,
    tx: Sender<Incoming>,
    state: &RuntimeRefreshState,
) {
    let detail = {
        let _worker = state.lock_hub_worker();
        if state.pending_detail.load(Ordering::Relaxed) != token {
            return;
        }
        gather_detail(&bd, &paths, &id)
    };
    let _ = tx.send(Msg::DetailReady { token, detail }.into());
}

/// Run `bd show <id>` against the hub while holding the lifecycle read lock.
/// Cached rows can be opened before the first verified refresh. Errors become
/// sanitized messages for the pane.
pub(crate) fn gather_detail(bd: &impl BdClient, paths: &Paths, id: &str) -> Result<String, String> {
    hub::read_locked(paths, |hub| bd.show(hub, id))
        .map_err(|error| sanitize(&format!("couldn't load {id}: {error}")))
}

fn spawn_search(
    tx: &Sender<Incoming>,
    paths: &Paths,
    query: String,
    token: u64,
    state: Arc<RuntimeRefreshState>,
) -> thread::JoinHandle<()> {
    let tx = tx.clone();
    let paths = paths.clone();
    thread::spawn(move || search_worker_with_state(BdCli::new(), paths, query, token, tx, state))
}

fn search_worker_with_state(
    bd: impl BdClient,
    paths: Paths,
    query: String,
    token: u64,
    tx: Sender<Incoming>,
    state: Arc<RuntimeRefreshState>,
) {
    match gather_search_with_state(&bd, &paths, &query, &state) {
        Ok((rows, blocked, verified)) => {
            let _ = tx.send(Incoming::AttributedMsg {
                msg: Msg::SearchResults {
                    token,
                    rows: Ok(rows),
                    blocked,
                },
                generation: verified.generation,
                map: Arc::clone(&verified.candidate.prefix_map),
            });
        }
        Err(message) => {
            let _ = tx.send(
                Msg::SearchResults {
                    token,
                    rows: Err(message),
                    blocked: BTreeSet::new(),
                }
                .into(),
            );
        }
    }
}

/// Search the verified hub. Also returns which results `bd blocked` reports,
/// so the results' status filter agrees with the ready list's blocked view.
fn gather_search_with_state(
    bd: &impl BdClient,
    paths: &Paths,
    query: &str,
    state: &RuntimeRefreshState,
) -> Result<(Vec<Row>, BTreeSet<String>, VerifiedAttribution), String> {
    let ((issues, blocked), verified) = with_verified_hub(paths, state, "search", |hub| {
        let issues = bd.search(hub, query)?;
        let blocked = bd.blocked(hub)?;
        Ok((issues, blocked))
    })?;
    let blocked = blocked
        .into_iter()
        .map(|issue| issue.id)
        .filter(|id| issues.iter().any(|issue| &issue.id == id))
        .collect();
    let rows = snapshot::attribute_with_generation(
        issues,
        &verified.candidate.prefix_map,
        SystemTime::now(),
        verified.generation,
    )
    .rows;
    Ok((rows, blocked, verified))
}

/// Run `read` against the hub the last verified refresh synced, holding the
/// hub lock and checking no other hank has replaced that hub since. `action`
/// names the read in error messages.
fn with_verified_hub<T>(
    paths: &Paths,
    state: &RuntimeRefreshState,
    action: &str,
    read: impl FnOnce(&Path) -> Result<T, BdError>,
) -> Result<(T, VerifiedAttribution), String> {
    let generation_state = state.lock_hub_worker();
    let verified = generation_state
        .current_hub
        .clone()
        .ok_or_else(|| format!("{action} unavailable until a verified refresh completes"))?;
    let value = hub::read_verified(paths, &verified.hub_token, action, read)?;
    Ok((value, verified))
}

/// Spawn a worker that reads the ready list's rows for `status` from the
/// verified hub, reporting over `tx`.
fn spawn_status_load(
    tx: &Sender<Incoming>,
    paths: &Paths,
    status: StatusFilter,
    token: u64,
    state: Arc<RuntimeRefreshState>,
) -> thread::JoinHandle<()> {
    let tx = tx.clone();
    let paths = paths.clone();
    thread::spawn(move || status_load_worker(&BdCli::new(), &paths, status, token, &tx, &state))
}

/// Read `status`'s issues from the verified hub (no export or sync) and send
/// one [`Msg::StatusLoaded`] echoing `token`.
fn status_load_worker(
    bd: &impl BdClient,
    paths: &Paths,
    status: StatusFilter,
    token: u64,
    tx: &Sender<Incoming>,
    state: &RuntimeRefreshState,
) {
    let action = format!("{status} list");
    match with_verified_hub(paths, state, &action, |hub| {
        snapshot::read_issues(bd, hub, status)
    }) {
        Ok((issues, verified)) => {
            let rows = snapshot::attribute_with_generation(
                issues,
                &verified.candidate.prefix_map,
                SystemTime::now(),
                verified.generation,
            )
            .rows;
            let _ = tx.send(Incoming::AttributedMsg {
                msg: Msg::StatusLoaded {
                    token,
                    rows: Ok(rows),
                },
                generation: verified.generation,
                map: Arc::clone(&verified.candidate.prefix_map),
            });
        }
        Err(message) => {
            let _ = tx.send(
                Msg::StatusLoaded {
                    token,
                    rows: Err(message),
                }
                .into(),
            );
        }
    }
}

/// Spawn a background copy worker that reports over `tx`, returning its join
/// handle so the event loop can wait for it on shutdown. Clones the roster and
/// paths into the thread and builds a fresh [`BdCli`] (stateless).
fn spawn_copy(
    tx: &Sender<Incoming>,
    paths: &Paths,
    row: Row,
    markdown: bool,
    token: u64,
    map: Option<Arc<refresh::PrefixMap>>,
    state: Arc<RuntimeRefreshState>,
) -> thread::JoinHandle<()> {
    let tx = tx.clone();
    let paths = paths.clone();
    thread::spawn(move || {
        let (payload, summary) =
            build_copy_with_map(&BdCli::new(), &paths, &row, markdown, map, &state);
        let _ = tx.send(
            Msg::Copied {
                token,
                payload,
                summary,
            }
            .into(),
        );
    })
}

fn build_copy_with_map(
    bd: &impl BdClient,
    paths: &Paths,
    row: &Row,
    markdown: bool,
    map: Option<Arc<refresh::PrefixMap>>,
    state: &RuntimeRefreshState,
) -> (String, String) {
    let payload = if markdown {
        let _worker = state.lock_hub_worker();
        // Lock failure and `bd show` failure both keep the cached row.
        let issue = hub::read_locked(paths, |hub| bd.show_issue(hub, &row.issue.id))
            .unwrap_or_else(|_| row.issue.clone());
        context::markdown_block(&issue, &row.repo_name)
    } else {
        let repo = map
            .as_deref()
            .and_then(|prefix_map| prefix_map.repo_for(&row.issue.id))
            .and_then(|entry| entry.path.is_dir().then(|| entry.path.clone()));
        context::shell_command(repo.as_deref(), &hub_dir(paths), &row.issue.id)
    };
    let summary = context::summarize(&payload, COPY_SUMMARY_MAX);
    (payload, summary)
}

/// Write `payload` to the terminal clipboard via an OSC 52 escape. Called only on
/// the UI thread (which owns the tty), so the sequence can never interleave with
/// a ratatui draw. Best-effort: a terminal that ignores OSC 52 simply drops it,
/// and a write failure is non-fatal (the status bar still confirms the attempt).
fn write_clipboard(payload: &str) {
    let seq = context::osc52(payload);
    let mut out = io::stdout();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

/// Run `ensure_hub → refresh → fetch` and return the fresh snapshot (or `None`
/// on any fatal failure, keeping the caller's last-good rows) plus the warnings
/// to surface. Deliberately fatal-tolerant, unlike the fail-fast CLI
/// [`crate::cli::run_snapshot`]: the TUI degrades and stays interactive. All
/// warnings are [`sanitize`]d (they embed bd stderr / paths and reach a
/// terminal).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn gather_snapshot(
    bd: &impl BdClient,
    roster: &Config,
    paths: &Paths,
) -> (Option<Snapshot>, Vec<String>) {
    gather_snapshot_with_state(bd, roster, paths, &RuntimeRefreshState::default())
}

fn gather_snapshot_with_state(
    bd: &impl BdClient,
    roster: &Config,
    paths: &Paths,
    state: &RuntimeRefreshState,
) -> (Option<Snapshot>, Vec<String>) {
    gather_snapshot_measured(bd, roster, paths, state).0
}

pub(crate) fn gather_snapshot_measured(
    bd: &impl BdClient,
    roster: &Config,
    paths: &Paths,
    state: &RuntimeRefreshState,
) -> ((Option<Snapshot>, Vec<String>), PipelineMetrics) {
    let mut metrics = PipelineMetrics::default();
    let result = gather_snapshot_with_metrics(bd, roster, paths, state, None, &mut metrics);
    (result, metrics)
}

fn gather_snapshot_with_metrics(
    bd: &impl BdClient,
    roster: &Config,
    paths: &Paths,
    state: &RuntimeRefreshState,
    only: Option<&HashSet<PathBuf>>,
    metrics: &mut PipelineMetrics,
) -> (Option<Snapshot>, Vec<String>) {
    let (verified, warnings) = gather_verified_snapshot(
        bd,
        Some(roster),
        paths,
        state,
        only,
        StatusFilter::Ready,
        metrics,
        &mut None,
    );
    (verified.map(|read| read.snapshot), warnings)
}

struct SnapshotRead {
    snapshot: Snapshot,
    token: HubGenerationToken,
    roster: Config,
    map: Arc<refresh::PrefixMap>,
}

/// [`gather_snapshot_with_metrics`], also returning the hub generation token
/// the snapshot was read under, so a caller can tell whether that hub is still
/// current before persisting the snapshot. Once the hub sync succeeds, `syncs`
/// receives its time and each repo's part in it (see [`Msg::RepoSyncs`]).
/// `status` picks the issues the snapshot holds.
#[allow(clippy::too_many_arguments)]
fn gather_verified_snapshot(
    bd: &impl BdClient,
    roster: Option<&Config>,
    paths: &Paths,
    state: &RuntimeRefreshState,
    only: Option<&HashSet<PathBuf>>,
    status: StatusFilter,
    metrics: &mut PipelineMetrics,
    syncs: &mut Option<(SystemTime, Vec<RepoSync>)>,
) -> (Option<SnapshotRead>, Vec<String>) {
    let total_started = std::time::Instant::now();
    let mut warnings = Vec::new();

    // Keep the in-process lock order consistent with reads: generation first,
    // then the cross-process lock. Hold both through reconciliation and fetch.
    let mut generation_state = state.lock_hub_worker();
    let mut progress = hub::RefreshProgress::default();
    let result = hub::refresh_and_read(
        bd,
        paths,
        hub::RefreshRequest {
            roster,
            previous: generation_state
                .current_hub
                .as_ref()
                .map(|verified| (&verified.hub_token, &verified.candidate)),
            only,
            status,
            check_compatibility: &mut || {
                let uncached = state.compatibility.get().is_none();
                let started = Instant::now();
                let compatibility = state.compatibility.get_or_init(|| match bd.version() {
                    Ok(version) => version_gate(&version).map_err(|message| sanitize(&message)),
                    Err(error) => Err(sanitize(&format!("bd version check failed: {error}"))),
                });
                metrics.version = started.elapsed();
                metrics.calls.version = usize::from(uncached);
                compatibility.clone().map_err(CliError::VersionGate)
            },
            observe_roster: &|roster| state.watch_roster(paths, roster),
            before_export: &|repo| state.startup_watch.before_export(repo),
        },
        &mut progress,
    );
    warnings.extend(progress.warnings.iter().map(|warning| sanitize(warning)));
    metrics.reconcile = progress.reconcile;
    metrics.ready = progress.read;
    if let Some(outcome) = progress.outcome {
        warnings.extend(outcome.warnings().iter().map(|warning| sanitize(warning)));
        *syncs = Some((outcome.synced_at, repo_syncs(&outcome.repos)));
        metrics.source_wall = outcome.metrics.source_wall;
        metrics.sync = outcome.metrics.sync;
        metrics.calls.export = outcome.metrics.export_calls;
        metrics.calls.issue_prefix = outcome.metrics.issue_prefix_calls;
        metrics.calls.repo_sync = 1;
        metrics.sync_report = Some(outcome.sync_report);
    }
    metrics.total = total_started.elapsed();
    let read = match result {
        Ok(read) => read,
        Err(error) => {
            if progress.retired {
                generation_state.current_hub = None;
            }
            match &error {
                CliError::VersionGate(message) => warnings.push(message.clone()),
                CliError::Refresh(RefreshError::AlreadyRefreshing) => {
                    // Subscriptions can use a committed roster even when
                    // this attempt cannot reconcile it with the hub.
                    if state.watcher.get().is_some()
                        && let Ok(committed) = load_roster(paths)
                    {
                        state.watch_roster(paths, &committed);
                    }
                    warnings.push(
                        "another hank is refreshing this hub; keeping the current view".into(),
                    );
                }
                CliError::Roster(message) => {
                    state.diagnostics.record(
                        "initial_refresh",
                        serde_json::json!({"success": false, "error": "roster"}),
                    );
                    warnings.push(sanitize(message));
                }
                _ => warnings.push(sanitize(&format!("refresh failed: {error}"))),
            }
            return (None, warnings);
        }
    };
    metrics.calls.ready = 1;
    generation_state.next_generation += 1;
    let generation = AttributionGeneration::new(generation_state.next_generation);
    let map = Arc::clone(&read.candidate.prefix_map);
    state.register_map(generation, Arc::clone(&map));
    generation_state.current_hub = Some(VerifiedAttribution {
        generation,
        hub_token: read.token.clone(),
        candidate: read.candidate,
    });
    match read.issues {
        Ok(issues) => {
            let synced_at = read.synced_at;
            let mut snapshot =
                snapshot::attribute_with_generation(issues, &map, synced_at, generation);
            snapshot.status = status;
            (
                Some(SnapshotRead {
                    snapshot,
                    token: read.token,
                    roster: read.roster,
                    map,
                }),
                warnings,
            )
        }
        Err(error) => {
            warnings.push(sanitize(&format!("reading {status} list failed: {error}")));
            (None, warnings)
        }
    }
}

#[cfg(test)]
fn ensure_reconciled_locked(
    bd: &impl BdClient,
    paths: &Paths,
    roster: &Config,
    lock: &refresh::HubLock,
) -> Result<Vec<String>, crate::hub::HubError> {
    hub::reconcile_locked(
        bd,
        paths,
        roster,
        lock,
        hub::reconcile_witness(paths, roster)?,
    )
}

/// The crossterm event producer: forward **raw** key presses until told to stop
/// (the UI thread decodes them against live app state). Polls with a timeout so
/// the stop flag is observed even while idle. On a terminal read/poll failure it
/// sends `Quit` before exiting, so the UI thread — which holds its own sender and
/// would otherwise block on `recv` forever with no producer left — always has a
/// path to a clean shutdown.
fn input_thread(tx: &Sender<Incoming>, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        match event::poll(INPUT_POLL) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) => {
                    if tx.send(Incoming::Key(key)).is_err() {
                        return; // UI thread gone.
                    }
                }
                Ok(_) => {} // non-key event (resize, mouse): ignored
                Err(_) => {
                    let _ = tx.send(Msg::Quit.into()); // can't read input: quit cleanly
                    return;
                }
            },
            Ok(false) => {} // timeout: loop and re-check the stop flag
            Err(_) => {
                let _ = tx.send(Msg::Quit.into());
                return;
            }
        }
    }
}

/// Enter raw mode + the alternate screen and install the restoring panic hook.
///
/// Rolls back each step if a later one fails, so a partial setup never returns
/// `Err` while leaving the terminal in raw mode or the alternate screen (the
/// caller has no `Tui` to restore in that case).
fn setup_terminal() -> io::Result<Tui> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(e) = execute!(stdout, EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(e);
    }
    set_panic_hook();
    match Terminal::new(CrosstermBackend::new(stdout)) {
        Ok(terminal) => Ok(terminal),
        Err(e) => {
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
            let _ = disable_raw_mode();
            Err(e)
        }
    }
}

/// Leave the alternate screen, disable raw mode, and show the cursor.
///
/// Best-effort: every step is attempted even if an earlier one fails (cleanup
/// matters most precisely when a terminal op is failing), and the first error is
/// returned once all three have run.
fn restore_terminal(terminal: &mut Tui) -> io::Result<()> {
    let raw = disable_raw_mode();
    let screen = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let cursor = terminal.show_cursor();
    raw.and(screen).and(cursor)
}

/// Chain a terminal-restoring step before the default panic hook, so a panic
/// mid-render leaves the user with a usable terminal instead of a wedged one.
fn set_panic_hook() {
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        original(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::UiState;
    use crate::bd::{BdErrorKind, FakeBdClient, Issue};
    use crate::config::RepoEntry;
    use crate::refresh::HubLock;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Receive the next app message a worker sent, unwrapping the [`Incoming`]
    /// channel envelope (workers only ever send `Incoming::Msg`). Skips the
    /// per-repo [`Msg::RepoSyncs`] report a synced refresh sends ahead of its
    /// completion; [`recv_any`] sees it.
    fn recv_msg(rx: &Receiver<Incoming>) -> Msg {
        loop {
            match recv_any(rx) {
                Msg::RepoSyncs { .. } => continue,
                msg => return msg,
            }
        }
    }

    fn recv_any(rx: &Receiver<Incoming>) -> Msg {
        match rx.recv().expect("a worker message") {
            Incoming::Msg(msg) => msg,
            Incoming::AttributedMsg { msg, .. } => msg,
            Incoming::Key(key) => panic!("workers never send keys, got {key:?}"),
        }
    }

    /// macOS can briefly retain an advisory flock after the refresh owner has
    /// returned. Production correctly asks the user to retry; tests that need
    /// the post-refresh state wait a bounded interval and still fail on a real
    /// lock leak.
    fn search_after_completed_refresh(
        bd: &impl BdClient,
        paths: &Paths,
        query: &str,
        state: &RuntimeRefreshState,
    ) -> Result<(Vec<Row>, VerifiedAttribution), String> {
        for _ in 0..100 {
            match gather_search_with_state(bd, paths, query, state) {
                Err(error) if error.contains("another hank is refreshing") => {
                    thread::sleep(Duration::from_millis(1));
                }
                result => return result.map(|(rows, _, verified)| (rows, verified)),
            }
        }
        Err("completed refresh lock remained held for 100 ms".to_string())
    }

    fn issue(id: &str, priority: i64, title: &str) -> Issue {
        Issue {
            id: id.to_string(),
            title: title.to_string(),
            status: "open".into(),
            priority,
            description: None,
            issue_type: None,
            owner: None,
            labels: Vec::new(),
            created_at: None,
            created_by: None,
            updated_at: Some("2026-07-11T00:00:00Z".into()),
            dependency_count: None,
            dependent_count: None,
            comment_count: None,
        }
    }

    /// A repo dir under `base` with a seeded `.beads/metadata.json` prefix.
    fn seed_repo(base: &Path, name: &str, prefix: &str) -> PathBuf {
        let repo = base.join(name);
        let beads = repo.join(".beads");
        fs::create_dir_all(&beads).unwrap();
        fs::write(
            beads.join("metadata.json"),
            format!(r#"{{"database":"dolt","dolt_database":"{prefix}"}}"#),
        )
        .unwrap();
        repo
    }

    fn seed_initialized_hub(paths: &Paths, additional: &[&Path]) {
        let beads = hub_dir(paths).join(".beads");
        fs::create_dir_all(beads.join("embeddeddolt")).unwrap();
        let mut yaml = String::from("repos:\n  primary: \".\"\n  additional:\n");
        for repo in additional {
            yaml.push_str(&format!("    - \"{}\"\n", repo.display()));
        }
        fs::write(beads.join("config.yaml"), yaml).unwrap();
    }

    fn roster(paths: &[&Path]) -> Config {
        Config {
            watch: false,
            repos: paths
                .iter()
                .map(|p| RepoEntry::new(p.to_path_buf()))
                .collect(),
        }
    }

    fn bd_err() -> BdError {
        BdError {
            command: "bd repo sync".into(),
            stderr: "boom".into(),
            kind: BdErrorKind::NonZeroExit { code: Some(1) },
        }
    }

    fn catchup() -> StartupWatch {
        StartupWatch {
            inner: Mutex::new(StartupWatchState {
                active: true,
                ..Default::default()
            }),
        }
    }

    fn journal_change(repo: &str) -> Report {
        Report::Changed {
            repo: PathBuf::from(repo),
            checkpoint: crate::watch::Checkpoint {
                seq: 1,
                ts: "t1".into(),
            },
        }
    }

    #[test]
    fn startup_exports_cover_earlier_events_but_retain_racing_changes() {
        let gate = catchup();
        gate.observe(&journal_change("/a"));
        gate.observe(&journal_change("/b"));
        gate.before_export(Path::new("/a"));
        gate.observe(&journal_change("/a")); // committed after a's export began
        gate.before_export(Path::new("/b"));
        assert!(
            gate.hold(RefreshScope::Repos(
                [PathBuf::from("/a"), PathBuf::from("/b")].into()
            ))
            .is_none()
        );
        assert_eq!(
            gate.finish(true),
            Some(RefreshScope::Repos([PathBuf::from("/a")].into()))
        );
        let later = RefreshScope::Repos([PathBuf::from("/c")].into());
        assert_eq!(gate.hold(later.clone()), Some(later));
    }

    #[test]
    fn startup_catchup_is_retried_if_export_sync_or_read_failed() {
        let gate = catchup();
        gate.observe(&journal_change("/a"));
        gate.before_export(Path::new("/a"));
        assert_eq!(
            gate.finish(false),
            Some(RefreshScope::Repos([PathBuf::from("/a")].into()))
        );
    }

    #[test]
    fn startup_truncation_remains_a_full_refresh_and_late_replay_is_safe() {
        let gate = catchup();
        gate.observe(&Report::Rebaseline { repo: "/a".into() });
        gate.before_export(Path::new("/a"));
        assert_eq!(gate.finish(true), Some(RefreshScope::Full));
        // A debounced batch delivered after completion is conservatively kept.
        assert_eq!(gate.hold(RefreshScope::Full), Some(RefreshScope::Full));
    }

    #[test]
    fn startup_worker_covers_backlog_and_retries_an_event_during_export() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "ra");
        let state = Arc::new(RuntimeRefreshState::default());
        state.startup_watch.inner.lock().unwrap().active = true;
        state.startup_watch.observe(&Report::Changed {
            repo: refresh::normalize_path(&repo),
            checkpoint: crate::watch::Checkpoint {
                seq: 1,
                ts: "t1".into(),
            },
        });
        let racing_state = Arc::clone(&state);
        let bd = FakeBdClient::new()
            .with_export_content(&repo, b"{\"id\":\"ra-1\"}\n".to_vec())
            .with_call_hook(move |call| {
                if let crate::bd::Call::Export(repo, _) = call {
                    racing_state.startup_watch.observe(&Report::Changed {
                        repo: refresh::normalize_path(repo),
                        checkpoint: crate::watch::Checkpoint {
                            seq: 2,
                            ts: "t2".into(),
                        },
                    });
                }
            });
        let (tx, rx) = mpsc::channel();
        refresh_worker_with_state(
            &bd,
            roster(&[&repo]),
            paths,
            tx,
            state,
            RefreshScope::Full,
            StatusFilter::Ready,
        );
        let messages: Vec<_> = rx.into_iter().collect();
        assert!(messages.iter().any(|incoming| matches!(
            incoming,
            Incoming::Msg(Msg::RefreshCompleted {
                snapshot: Some(_),
                ..
            })
        )));
        assert!(
            matches!(messages.last(), Some(Incoming::Msg(Msg::WatchChanged(RefreshScope::Repos(repos)))) if repos.contains(&refresh::normalize_path(&repo)))
        );
    }

    #[test]
    fn startup_diagnostics_keep_initial_phase_timings_and_counts() {
        let diagnostics = StartupDiagnostics::default();
        diagnostics.enabled.store(true, Ordering::Relaxed);
        let metrics = PipelineMetrics {
            source_wall: Duration::from_millis(20),
            calls: OperationCounts {
                export: 3,
                issue_prefix: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        diagnostics.refresh(&metrics, true);
        diagnostics.refresh(&PipelineMetrics::default(), false);
        let samples = diagnostics.samples.lock().unwrap();
        assert_eq!(samples["initial_refresh"]["exports_ms"], 20.0);
        assert_eq!(samples["initial_refresh"]["calls"]["export"], 3);
        assert_eq!(samples["initial_refresh"]["success"], true);
    }

    #[test]
    fn startup_restores_repo_view_before_cache_hydration() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let roster = Config::default();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        ui_state::save(
            paths.ui_state_file(),
            &UiState {
                repository: crate::app::RepoFilter::Only("rb".into()),
                status: StatusFilter::Ready,
            },
        )
        .unwrap();
        cache::save(
            paths.cache_file(),
            &Snapshot {
                rows: vec![
                    Row {
                        issue: issue("a-1", 1, "A"),
                        repo_id: Some("ra".into()),
                        repo_name: "repo-a".into(),
                        attribution_generation: None,
                    },
                    Row {
                        issue: issue("b-1", 1, "B"),
                        repo_id: Some("rb".into()),
                        repo_name: "repo-b".into(),
                        attribution_generation: None,
                    },
                ],
                fetched_at: now - Duration::from_secs(60),
                status: crate::snapshot::StatusFilter::Ready,
            },
            &roster,
        )
        .unwrap();

        let app = initial_app(&paths, &roster, now);

        assert_eq!(app.repo_view(), &crate::app::RepoFilter::Only("rb".into()));
        assert_eq!(
            app.filtered_rows()
                .iter()
                .map(|row| row.issue.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b-1"]
        );
        assert!(app.is_stale());
    }

    #[test]
    fn startup_skips_a_cache_of_another_status() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let roster = Config::default();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        ui_state::save(
            paths.ui_state_file(),
            &UiState {
                status: StatusFilter::InProgress,
                ..UiState::default()
            },
        )
        .unwrap();
        cache::save(
            paths.cache_file(),
            &Snapshot {
                rows: vec![Row {
                    issue: issue("a-1", 1, "A"),
                    repo_id: Some("ra".into()),
                    repo_name: "repo-a".into(),
                    attribution_generation: None,
                }],
                fetched_at: now - Duration::from_secs(60),
                status: StatusFilter::Ready,
            },
            &roster,
        )
        .unwrap();

        let app = initial_app(&paths, &roster, now);

        assert_eq!(app.status(), StatusFilter::InProgress);
        assert!(app.rows().is_empty(), "cached ready rows are not shown");
        assert_eq!(app.view_mode(), crate::app::ViewMode::Loading);
    }

    #[test]
    fn persist_ui_state_effect_writes_state_and_reports_completion() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let (tx, rx) = mpsc::channel();
        let mut handles = Vec::new();
        let state = UiState {
            repository: crate::app::RepoFilter::Only("repo-b".into()),
            status: StatusFilter::Blocked,
        };
        fs::create_dir_all(paths.data_dir()).unwrap();
        fs::write(paths.cache_file(), b"cache sentinel").unwrap();

        execute_effect(
            Effect::PersistUiState(state.clone()),
            &tx,
            &mut handles,
            &paths,
            &Arc::new(RuntimeRefreshState::default()),
        );

        assert!(
            handles.is_empty(),
            "the atomic preference write is synchronous"
        );
        assert_eq!(
            recv_msg(&rx),
            Msg::UiStatePersisted {
                state: state.clone(),
                result: Ok(())
            }
        );
        assert_eq!(ui_state::load(paths.ui_state_file()), state);
        assert_eq!(
            fs::read(paths.cache_file()).unwrap(),
            b"cache sentinel",
            "repository preference writes do not rewrite the snapshot cache"
        );
    }

    #[test]
    fn persist_ui_state_failure_is_reported_without_aborting() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("hank"), "not a directory").unwrap();
        let paths = Paths::with_base(tmp.path());
        let (tx, rx) = mpsc::channel();
        let mut handles = Vec::new();
        let state = UiState {
            repository: crate::app::RepoFilter::Only("repo-b".into()),
            ..UiState::default()
        };

        execute_effect(
            Effect::PersistUiState(state.clone()),
            &tx,
            &mut handles,
            &paths,
            &Arc::new(RuntimeRefreshState::default()),
        );

        match recv_msg(&rx) {
            Msg::UiStatePersisted {
                state: attempted,
                result: Err(message),
            } => {
                assert_eq!(attempted, state);
                assert!(message.contains("couldn't save view settings"));
                assert!(!message.chars().any(char::is_control));
            }
            other => panic!("expected non-fatal persistence result, got {other:?}"),
        }
    }

    #[test]
    fn refresh_task_sends_started_then_completed() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let bd = FakeBdClient::new().with_ready(vec![issue("ra-1", 1, "Ready one")]);
        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || refresh_worker(bd, roster(&[&ra]), paths, tx));

        // Exactly: RefreshStarted, then one RefreshCompleted carrying the rows.
        assert_eq!(recv_msg(&rx), Msg::RefreshStarted);
        match recv_msg(&rx) {
            Msg::RefreshCompleted { snapshot, .. } => {
                let snap = snapshot.expect("a snapshot on success");
                assert!(
                    snap.rows.iter().any(|r| r.issue.id == "ra-1"),
                    "the ready row flows through: {:?}",
                    snap.rows
                );
            }
            other => panic!("expected RefreshCompleted, got {other:?}"),
        }
        // The worker's `tx` drops when it returns, closing the channel: no third
        // message, so the two-message lifecycle is exact (no sleeps needed).
        assert!(
            rx.recv().is_err(),
            "exactly one completion, then the channel closes"
        );
        handle.join().unwrap();
    }

    /// Run one production refresh (roster reloaded from `config.toml`) and
    /// return its completion plus every bd call it made.
    fn reloading_refresh(
        bd: FakeBdClient,
        paths: &Paths,
        state: &Arc<RuntimeRefreshState>,
    ) -> (Option<Snapshot>, Vec<String>, Vec<crate::bd::Call>) {
        let (tx, rx) = mpsc::channel();
        reloading_refresh_worker(
            &bd,
            paths.clone(),
            tx,
            Arc::clone(state),
            RefreshScope::Full,
            StatusFilter::Ready,
        );
        assert_eq!(recv_msg(&rx), Msg::RefreshStarted);
        match recv_msg(&rx) {
            Msg::RefreshCompleted { snapshot, warnings } => (snapshot, warnings, bd.calls()),
            other => panic!("expected RefreshCompleted, got {other:?}"),
        }
    }

    fn repo_adds(calls: &[crate::bd::Call]) -> Vec<PathBuf> {
        calls
            .iter()
            .filter_map(|call| match call {
                crate::bd::Call::RepoAdd(_, repo) => Some(repo.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn queued_refresh_reads_the_roster_after_waiting_for_the_hub() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "ra", "ra");
        roster(&[&repo]).save(paths.config_file()).unwrap();
        let state = Arc::new(RuntimeRefreshState::default());
        let held = state.lock_hub_worker();
        let worker_state = Arc::clone(&state);
        let worker_paths = paths.clone();
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let bd = FakeBdClient::new();
            reloading_refresh_worker(
                &bd,
                worker_paths,
                tx,
                worker_state,
                RefreshScope::Full,
                StatusFilter::Ready,
            );
            bd.calls()
        });

        assert_eq!(recv_msg(&rx), Msg::RefreshStarted);
        Config::default().save(paths.config_file()).unwrap();
        drop(held);

        assert!(matches!(
            recv_msg(&rx),
            Msg::RefreshCompleted {
                snapshot: Some(_),
                ..
            }
        ));
        assert!(repo_adds(&worker.join().unwrap()).is_empty());
    }

    #[test]
    fn refresh_rereads_the_roster_so_a_removed_repo_stays_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        // rb is still on disk; only the roster and hub dropped it.
        seed_repo(tmp.path(), "rb", "rb");
        let state = Arc::new(RuntimeRefreshState::default());
        // The TUI launched with both repos; `hank repos remove rb` then ran in
        // another terminal, rewriting the roster and pruning rb from the hub.
        roster(&[&ra]).save(paths.config_file()).unwrap();
        seed_initialized_hub(&paths, &[&ra]);

        let bd = FakeBdClient::new().with_ready(vec![issue("ra-1", 1, "Ready one")]);
        let (snapshot, _warnings, calls) = reloading_refresh(bd, &paths, &state);

        assert!(snapshot.is_some(), "the refresh still succeeds");
        assert_eq!(
            repo_adds(&calls),
            Vec::<PathBuf>::new(),
            "the removed repo is not re-added to the hub: {calls:?}"
        );
        assert!(
            !calls.iter().any(
                |call| matches!(call, crate::bd::Call::Export(repo, _) if repo.ends_with("rb"))
            ),
            "the removed repo is no longer exported: {calls:?}"
        );
        let current = crate::cli::load_roster(&paths).unwrap();
        assert!(
            cache::load(paths.cache_file(), SystemTime::now(), &current).is_some(),
            "the cache is keyed by the reloaded roster, so the next launch hits it"
        );
    }

    #[test]
    fn refresh_rereads_the_roster_so_an_added_repo_is_picked_up() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        let state = Arc::new(RuntimeRefreshState::default());
        seed_initialized_hub(&paths, &[&ra]);
        // `hank repos add rb` ran in another terminal after launch.
        roster(&[&ra, &rb]).save(paths.config_file()).unwrap();

        let bd = FakeBdClient::new().with_ready(vec![
            issue("ra-1", 1, "Ready one"),
            issue("rb-1", 2, "Ready two"),
        ]);
        let (snapshot, _warnings, calls) = reloading_refresh(bd, &paths, &state);

        let adds = repo_adds(&calls);
        assert!(
            adds.len() == 1 && adds[0].ends_with("rb"),
            "the newly added repo joins the hub: {calls:?}"
        );
        let snapshot = snapshot.expect("a snapshot on success");
        let rb_row = snapshot
            .rows
            .iter()
            .find(|row| row.issue.id == "rb-1")
            .expect("rb's ready row is listed");
        assert_eq!(
            rb_row.repo_name, "rb",
            "rb's rows are attributed through the reloaded roster's prefix map"
        );
    }

    /// A journal whose follows stay open until the watcher stops, reporting
    /// each repo it is asked to follow.
    struct ParkedJournal(Mutex<Sender<PathBuf>>);

    impl crate::watch::JournalSource for ParkedJournal {
        fn probe(&self, _repo: &Path, _since: u64) -> crate::watch::ProbeOutput {
            crate::watch::ProbeOutput {
                success: true,
                ..Default::default()
            }
        }

        fn follow(
            &self,
            repo: &Path,
            _since: u64,
            stop: &AtomicBool,
            _on_line: &mut dyn FnMut(&str),
        ) {
            let _ = self.0.lock().unwrap().send(repo.to_path_buf());
            while !stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
        }

        fn interrupt(&self) {}

        fn set_journal(&self, _repo: &Path, _on: bool) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn watch_list_carries_the_roster_opt_outs() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        let mut config = roster(&[&ra, &rb]);
        config.repos[1].unwatched = true;

        let list = watch_list(&paths, &config);

        assert_eq!(list.repos, watched_repos(&paths, &config), "both followed");
        assert_eq!(list.opted_out.len(), 1, "{list:?}");
        assert!(list.opted_out.iter().all(|p| p.ends_with("rb")), "{list:?}");
    }

    #[test]
    fn roster_allows_reads_the_opt_out_saved_on_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        let mut config = roster(&[&ra, &rb]);
        let followed = watched_repos(&paths, &config);
        config.save(paths.config_file()).unwrap();
        let allows = roster_allows(paths.clone());
        assert!(followed.iter().all(|repo| allows(repo)), "{followed:?}");

        // `hank repos unwatch rb` saved the roster; no refresh has run since.
        config.repos[1].unwatched = true;
        config.save(paths.config_file()).unwrap();

        assert!(allows(&followed[0]), "ra is still allowed");
        assert!(!allows(&followed[1]), "rb's opt-out is read from disk");
        fs::write(paths.config_file(), "not = [valid").unwrap();
        assert!(!allows(&followed[0]), "an unreadable roster allows nothing");
    }

    #[test]
    fn refresh_hands_a_repo_added_after_launch_to_the_watcher() {
        refresh_updates_watcher_subscriptions(false);
    }

    #[test]
    fn contended_refresh_hands_a_new_repo_to_the_watcher() {
        refresh_updates_watcher_subscriptions(true);
    }

    fn refresh_updates_watcher_subscriptions(contended: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        let state = Arc::new(RuntimeRefreshState::default());
        seed_initialized_hub(&paths, &[&ra]);
        let launch = roster(&[&ra]);
        let (tx, follows) = mpsc::channel();
        let watcher = Watcher::start(
            Arc::new(ParkedJournal(Mutex::new(tx))),
            watched_repos(&paths, &launch),
            paths.events_checkpoints_file().to_path_buf(),
            |_| true,
            |_| {},
        );
        assert!(state.watcher.set(watcher).is_ok());
        let next = || follows.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(next().ends_with("ra"), "the launch roster is followed");
        // `hank repos add rb` ran in another terminal after launch.
        roster(&[&ra, &rb]).save(paths.config_file()).unwrap();

        let lock = contended.then(|| refresh::acquire_hub_lock(&paths).unwrap());
        let bd = FakeBdClient::new().with_ready(vec![issue("ra-1", 1, "Ready one")]);
        let (snapshot, warnings, calls) = reloading_refresh(bd, &paths, &state);

        assert_eq!(snapshot.is_some(), !contended, "{warnings:?}");
        if contended {
            assert!(calls.is_empty(), "{calls:?}");
        }
        drop(lock);
        assert!(next().ends_with("rb"), "the added repo is followed too");
        state.watcher.get().unwrap().stop();
        assert!(
            follows.try_recv().is_err(),
            "ra keeps its one follower: no duplicate on reload"
        );
    }

    #[test]
    fn refresh_with_an_unreadable_roster_keeps_the_view_and_skips_bd() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let config_file = paths.config_file();
        fs::create_dir_all(config_file.parent().unwrap()).unwrap();
        fs::write(config_file, "not = [valid").unwrap();
        let state = Arc::new(RuntimeRefreshState::default());

        let (snapshot, warnings, calls) = reloading_refresh(FakeBdClient::new(), &paths, &state);

        assert!(
            snapshot.is_none(),
            "no snapshot, so the last-good rows stay"
        );
        assert!(
            warnings.iter().any(|warning| warning.contains("roster")),
            "the bad roster is reported: {warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.chars().any(char::is_control)),
            "warnings are sanitized: {warnings:?}"
        );
        assert!(
            calls.is_empty(),
            "no bd call runs against a bad roster: {calls:?}"
        );
    }

    #[test]
    fn refresh_task_caches_a_successful_snapshot_to_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let cache_file = paths.cache_file().to_path_buf();
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let bd = FakeBdClient::new().with_ready(vec![issue("ra-1", 1, "Ready one")]);
        let cfg = roster(&[&ra]);
        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || refresh_worker(bd, cfg, paths, tx));
        assert_eq!(recv_msg(&rx), Msg::RefreshStarted);
        let snapshot = match recv_msg(&rx) {
            Msg::RefreshCompleted { snapshot, .. } => snapshot.expect("a snapshot on success"),
            other => panic!("expected RefreshCompleted, got {other:?}"),
        };
        handle.join().unwrap();

        let cached = crate::cache::load(&cache_file, SystemTime::now(), &roster(&[&ra]))
            .expect("a fresh cache hit");
        assert!(
            snapshot
                .rows
                .iter()
                .all(|row| row.attribution_generation.is_some()),
            "live rows retain in-process provenance"
        );
        assert!(
            cached
                .rows
                .iter()
                .all(|row| row.attribution_generation.is_none()),
            "disk cache never claims an in-process attribution generation"
        );
        let mut serializable_snapshot = snapshot;
        for row in &mut serializable_snapshot.rows {
            row.attribution_generation = None;
        }
        assert_eq!(
            cached, serializable_snapshot,
            "the cache preserves every serialized snapshot field"
        );
    }

    #[test]
    fn reset_declines_until_refresh_finishes_reading_then_clears_the_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let cache_file = paths.cache_file().to_path_buf();
        let ra = seed_repo(tmp.path(), "ra", "ra");
        // A reset cannot delete the synced hub while ready is still reading it.
        let reset_paths = paths.clone();
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "Ready one")])
            .with_call_hook(move |call| {
                if matches!(call, crate::bd::Call::Ready(_)) {
                    assert!(matches!(
                        crate::cli::run_reset(&reset_paths, &mut io::sink()),
                        Err(CliError::Refresh(RefreshError::AlreadyRefreshing))
                    ));
                }
            });
        let cfg = roster(&[&ra]);
        let (tx, rx) = mpsc::channel();

        let worker_paths = paths.clone();
        let handle = thread::spawn(move || refresh_worker(bd, cfg, worker_paths, tx));
        assert_eq!(recv_msg(&rx), Msg::RefreshStarted);
        assert!(matches!(recv_msg(&rx), Msg::RefreshCompleted { .. }));
        handle.join().unwrap();

        assert!(
            cache_file.exists(),
            "the completed refresh may cache its snapshot"
        );
        crate::cli::run_reset(&paths, &mut io::sink()).unwrap();

        assert!(
            !cache_file.exists(),
            "a reset after the refresh removes its derived cache"
        );
    }

    #[test]
    fn a_synced_refresh_reports_each_repo_before_completing() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        let missing = tmp.path().join("gone");
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "t")])
            .with_export_err(&rb, bd_err());
        let cfg = roster(&[&ra, &rb, &missing]);
        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || refresh_worker(bd, cfg, paths, tx));
        assert_eq!(recv_any(&rx), Msg::RefreshStarted);
        let repos = match recv_any(&rx) {
            Msg::RepoSyncs { repos, .. } => repos,
            other => panic!("expected RepoSyncs before the completion, got {other:?}"),
        };
        assert!(matches!(recv_any(&rx), Msg::RefreshCompleted { .. }));
        handle.join().unwrap();

        let outcome = |path: &Path| {
            repos
                .iter()
                .find(|repo| repo.path == path)
                .map(|repo| repo.outcome.clone())
                .unwrap_or_else(|| panic!("{} reported: {repos:?}", path.display()))
        };
        assert_eq!(outcome(ra.as_path()), RepoSyncOutcome::Exported);
        match outcome(rb.as_path()) {
            RepoSyncOutcome::Failed(message) => {
                assert!(message.contains("export failed"), "{message}");
                assert!(!message.chars().any(char::is_control), "sanitized");
            }
            other => panic!("rb's export failed, got {other:?}"),
        }
        assert_eq!(
            outcome(missing.as_path()),
            RepoSyncOutcome::Failed("repo path is missing".into())
        );
        assert_eq!(
            repos.iter().find(|repo| repo.path == ra).unwrap().prefix,
            Some("ra".into())
        );
    }

    #[test]
    fn a_failed_sync_sends_no_repo_report() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let bd = FakeBdClient::new().with_repo_sync_err(bd_err());
        let cfg = roster(&[&ra]);
        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || refresh_worker(bd, cfg, paths, tx));
        assert_eq!(recv_any(&rx), Msg::RefreshStarted);
        assert!(matches!(
            recv_any(&rx),
            Msg::RefreshCompleted { snapshot: None, .. }
        ));
        handle.join().unwrap();
    }

    #[test]
    fn health_worker_sends_doctor_output_for_its_token() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let (tx, rx) = mpsc::channel();

        health_worker(&FakeBdClient::new(), &paths, &tx, 7);

        match recv_any(&rx) {
            Msg::HealthReport {
                token: 7,
                report: Ok(output),
            } => assert!(output.contains("bd version"), "{output}"),
            other => panic!("expected the doctor report, got {other:?}"),
        }
    }

    #[test]
    fn gather_snapshot_collects_repo_warnings() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let missing = tmp.path().join("gone");
        let bd = FakeBdClient::new().with_ready(vec![issue("ra-1", 1, "t")]);

        let (snapshot, warnings) = gather_snapshot(&bd, &roster(&[&ra, &missing]), &paths);

        let snap = snapshot.expect("healthy repo still yields a snapshot");
        assert!(
            snap.rows.iter().any(|r| r.issue.id == "ra-1"),
            "the healthy repo's rows appear"
        );
        assert!(
            warnings.iter().any(|w| w.contains("gone")),
            "the missing roster path is warned about: {warnings:?}"
        );
    }

    #[test]
    fn gather_snapshot_none_on_fatal_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let bd = FakeBdClient::new().with_repo_sync_err(bd_err());

        let (snapshot, warnings) = gather_snapshot(&bd, &roster(&[&ra]), &paths);

        assert!(
            snapshot.is_none(),
            "a fatal sync failure yields no snapshot"
        );
        assert!(
            warnings.iter().any(|w| w.contains("refresh failed")),
            "the fatal refresh is surfaced: {warnings:?}"
        );
    }

    fn detail() -> String {
        "○ ra-1 [TASK] · Blocked task\n\nDEPENDENCIES\n  → ra-z70: Blocker task".into()
    }

    #[test]
    fn detail_worker_skips_request_superseded_while_hub_is_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let state = RuntimeRefreshState::default();
        let held = state.lock_hub_worker();
        state.pending_detail.store(1, Ordering::Relaxed);
        let bd = FakeBdClient::new().with_call_hook(|call| panic!("unexpected bd call: {call:?}"));
        let (tx, rx) = mpsc::channel();

        thread::scope(|scope| {
            scope.spawn(|| detail_worker(bd, paths, "ra-1".into(), 1, tx, &state));
            state.pending_detail.store(2, Ordering::Relaxed);
            drop(held);
        });

        assert!(rx.recv().is_err());
    }

    #[test]
    fn detail_worker_sends_ready_for_id() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let state = Arc::new(RuntimeRefreshState::default());
        state.pending_detail.store(7, Ordering::Relaxed);
        let read_state = Arc::clone(&state);
        let reset_paths = paths.clone();
        let bd = FakeBdClient::new()
            .with_show(detail())
            .with_call_hook(move |call| {
                if matches!(call, crate::bd::Call::Show(..)) {
                    assert!(read_state.hub_access.try_read().is_err());
                    assert!(matches!(
                        crate::cli::run_reset(&reset_paths, &mut io::sink()),
                        Err(CliError::Refresh(RefreshError::AlreadyRefreshing))
                    ));
                }
            });
        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || detail_worker(bd, paths, "ra-1".into(), 7, tx, &state));

        match recv_msg(&rx) {
            Msg::DetailReady { token, detail } => {
                assert_eq!(token, 7, "the request token is echoed back");
                let d = detail.expect("a detail on success");
                assert!(d.contains("ra-z70"));
            }
            other => panic!("expected DetailReady, got {other:?}"),
        }
        // The worker's tx drops on return: exactly one message, then closed.
        assert!(rx.recv().is_err(), "exactly one DetailReady, then closed");
        handle.join().unwrap();
    }

    #[test]
    fn detail_worker_maps_error() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let bd = FakeBdClient::new().with_show_err(bd_err());
        let (tx, rx) = mpsc::channel();

        let state = RuntimeRefreshState::default();
        state.pending_detail.store(1, Ordering::Relaxed);
        let handle = thread::spawn(move || detail_worker(bd, paths, "ra-1".into(), 1, tx, &state));

        match recv_msg(&rx) {
            Msg::DetailReady { token, detail } => {
                assert_eq!(token, 1);
                let msg = detail.expect_err("a message on failure");
                assert!(
                    msg.contains("boom") || msg.to_lowercase().contains("fail"),
                    "the failure is surfaced: {msg}"
                );
            }
            other => panic!("expected DetailReady, got {other:?}"),
        }
        handle.join().unwrap();
    }

    /// Run the real search worker against a state that has completed one refresh,
    /// retrying while macOS still holds the refresh's advisory flock.
    fn run_search_worker(
        make_bd: impl Fn() -> FakeBdClient,
        paths: &Paths,
        state: &Arc<RuntimeRefreshState>,
        token: u64,
    ) -> Msg {
        for _ in 0..100 {
            let (tx, rx) = mpsc::channel();
            search_worker_with_state(
                make_bd(),
                paths.clone(),
                "foo".into(),
                token,
                tx,
                Arc::clone(state),
            );
            let msg = recv_msg(&rx);
            assert!(rx.recv().is_err(), "exactly one SearchResults, then closed");
            match &msg {
                Msg::SearchResults { rows: Err(e), .. }
                    if e.contains("another hank is refreshing") =>
                {
                    thread::sleep(Duration::from_millis(1));
                }
                _ => return msg,
            }
        }
        panic!("hub lock never released");
    }

    #[test]
    fn search_worker_sends_attributed_results_for_token() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let make_bd = || {
            FakeBdClient::new()
                .with_ready(vec![issue("ra-1", 1, "ready")])
                .with_search(vec![issue("ra-1", 1, "Found one")])
                .with_export_content(&ra, b"{\"id\":\"ra-1\"}\n".to_vec())
        };
        let state = Arc::new(RuntimeRefreshState::default());
        assert!(
            gather_snapshot_with_state(&make_bd(), &roster(&[&ra]), &paths, &state)
                .0
                .is_some()
        );

        match run_search_worker(make_bd, &paths, &state, 7) {
            Msg::SearchResults { token, rows, .. } => {
                assert_eq!(token, 7, "the request token is echoed back");
                let rows = rows.expect("results on success");
                let found = rows
                    .iter()
                    .find(|r| r.issue.id == "ra-1")
                    .expect("row present");
                assert_eq!(
                    found.repo_name, "ra",
                    "results are attributed via the verified map"
                );
            }
            other => panic!("expected SearchResults, got {other:?}"),
        }
    }

    #[test]
    fn search_worker_maps_bd_error() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let make_bd = || {
            FakeBdClient::new()
                .with_ready(vec![issue("ra-1", 1, "ready")])
                .with_search_err(bd_err())
                .with_export_content(&ra, b"{\"id\":\"ra-1\"}\n".to_vec())
        };
        let state = Arc::new(RuntimeRefreshState::default());
        assert!(
            gather_snapshot_with_state(&make_bd(), &roster(&[&ra]), &paths, &state)
                .0
                .is_some()
        );

        match run_search_worker(make_bd, &paths, &state, 3) {
            Msg::SearchResults { token, rows, .. } => {
                assert_eq!(token, 3);
                let msg = rows.expect_err("a message on failure");
                assert!(
                    msg.to_lowercase().contains("search failed") || msg.contains("boom"),
                    "the failure is surfaced: {msg}"
                );
            }
            other => panic!("expected SearchResults, got {other:?}"),
        }
    }

    #[test]
    fn search_worker_reports_which_results_bd_blocked_names() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let make_bd = || {
            FakeBdClient::new()
                .with_ready(vec![issue("ra-1", 1, "ready")])
                .with_search(vec![issue("ra-1", 1, "hit"), issue("ra-2", 1, "hit")])
                // ra-9 is blocked but not a result, so it is left out.
                .with_blocked(vec![issue("ra-2", 1, "waits"), issue("ra-9", 1, "waits")])
                .with_export_content(&ra, b"{\"id\":\"ra-1\"}\n".to_vec())
        };
        let state = Arc::new(RuntimeRefreshState::default());
        assert!(
            gather_snapshot_with_state(&make_bd(), &roster(&[&ra]), &paths, &state)
                .0
                .is_some()
        );

        match run_search_worker(make_bd, &paths, &state, 4) {
            Msg::SearchResults { rows, blocked, .. } => {
                assert_eq!(rows.expect("results").len(), 2);
                assert_eq!(blocked, BTreeSet::from(["ra-2".to_string()]));
            }
            other => panic!("expected SearchResults, got {other:?}"),
        }
    }

    /// Run the status-load worker, retrying while a just-finished refresh
    /// still holds the hub lock (as [`run_search_worker`] does).
    fn run_status_load(
        bd: &FakeBdClient,
        paths: &Paths,
        state: &RuntimeRefreshState,
        status: StatusFilter,
        token: u64,
    ) -> Msg {
        for _ in 0..100 {
            let (tx, rx) = mpsc::channel();
            status_load_worker(bd, paths, status, token, &tx, state);
            drop(tx);
            let msg = recv_msg(&rx);
            assert!(rx.recv().is_err(), "exactly one StatusLoaded, then closed");
            match &msg {
                Msg::StatusLoaded { rows: Err(e), .. }
                    if e.contains("another hank is refreshing") =>
                {
                    thread::sleep(Duration::from_millis(1));
                }
                _ => return msg,
            }
        }
        panic!("hub lock never released");
    }

    #[test]
    fn status_load_reads_the_verified_hub_without_exporting() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let mut claimed = issue("ra-2", 1, "claimed");
        claimed.status = "in_progress".into();
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "ready")])
            .with_list_status("in_progress", vec![claimed])
            .with_export_content(&ra, b"{\"id\":\"ra-1\"}\n".to_vec());
        let state = RuntimeRefreshState::default();

        match run_status_load(&bd, &paths, &state, StatusFilter::InProgress, 1) {
            Msg::StatusLoaded { token, rows } => {
                assert_eq!(token, 1);
                let message = rows.expect_err("no verified hub yet");
                assert!(
                    message.contains("in_progress list unavailable"),
                    "{message}"
                );
            }
            other => panic!("expected StatusLoaded, got {other:?}"),
        }

        assert!(
            gather_snapshot_with_state(&bd, &roster(&[&ra]), &paths, &state)
                .0
                .is_some()
        );
        let exports_before = bd
            .calls()
            .iter()
            .filter(|call| matches!(call, crate::bd::Call::Export(..)))
            .count();

        match run_status_load(&bd, &paths, &state, StatusFilter::InProgress, 2) {
            Msg::StatusLoaded { token, rows } => {
                assert_eq!(token, 2, "the request token is echoed back");
                let rows = rows.expect("rows on success");
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].issue.id, "ra-2");
                assert_eq!(rows[0].repo_name, "ra", "attributed via the verified map");
                assert!(rows[0].attribution_generation.is_some());
            }
            other => panic!("expected StatusLoaded, got {other:?}"),
        }
        let exports_after = bd
            .calls()
            .iter()
            .filter(|call| matches!(call, crate::bd::Call::Export(..)))
            .count();
        assert_eq!(
            exports_before, exports_after,
            "a status load exports nothing"
        );
    }

    #[test]
    fn refresh_reads_and_caches_the_requested_status() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let mut flagged = issue("ra-3", 1, "flagged");
        flagged.status = "blocked".into();
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "ready")])
            .with_blocked(vec![issue("ra-2", 1, "waits")])
            .with_list_status("blocked", vec![flagged]);
        let cfg = roster(&[&ra]);
        let (tx, rx) = mpsc::channel();

        let worker_paths = paths.clone();
        let handle = thread::spawn(move || {
            refresh_worker_with_state(
                &bd,
                cfg,
                worker_paths,
                tx,
                Arc::new(RuntimeRefreshState::default()),
                RefreshScope::Full,
                StatusFilter::Blocked,
            )
        });
        let snapshot = loop {
            match recv_any(&rx) {
                Msg::RefreshCompleted { snapshot, .. } => break snapshot.expect("a snapshot"),
                _ => continue,
            }
        };
        handle.join().unwrap();

        assert_eq!(snapshot.status, StatusFilter::Blocked);
        let mut ids: Vec<&str> = snapshot.rows.iter().map(|r| r.issue.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["ra-2", "ra-3"]);
        let cached =
            cache::load(paths.cache_file(), SystemTime::now(), &roster(&[&ra])).expect("cached");
        assert_eq!(cached.status, StatusFilter::Blocked);
    }

    fn copy_row(repo_name: &str, id: &str) -> Row {
        Row {
            issue: issue(id, 1, "Ready one"),
            repo_id: None,
            repo_name: repo_name.to_string(),
            attribution_generation: None,
        }
    }

    #[test]
    fn tui_session_reuses_version_and_verified_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "ready")])
            .with_export_content(&ra, b"{\"id\":\"ra-1\"}\n".to_vec());
        let state = RuntimeRefreshState::default();

        assert!(
            gather_snapshot_with_state(&bd, &roster(&[&ra]), &paths, &state)
                .0
                .is_some()
        );
        assert!(
            gather_snapshot_with_state(&bd, &roster(&[&ra]), &paths, &state)
                .0
                .is_some()
        );
        let calls = bd.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| matches!(call, crate::bd::Call::Version))
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| matches!(call, crate::bd::Call::IssuePrefix(path) if path == &ra))
                .count(),
            1,
            "the warm refresh revalidates the cached prefix from its fresh export"
        );
    }

    #[test]
    fn watcher_scoped_refresh_exports_only_the_changed_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "a"), issue("rb-1", 1, "b")])
            .with_export_content(&ra, b"{\"id\":\"ra-1\"}\n".to_vec())
            .with_export_content(&rb, b"{\"id\":\"rb-1\"}\n".to_vec());
        let config = roster(&[&ra, &rb]);
        let state = RuntimeRefreshState::default();
        assert!(
            gather_snapshot_with_state(&bd, &config, &paths, &state)
                .0
                .is_some()
        );
        let before = bd.calls().len();

        let only: HashSet<PathBuf> = watched_repos(&paths, &config)
            .into_iter()
            .filter(|path| path.ends_with("rb"))
            .collect();
        let mut metrics = PipelineMetrics::default();
        let (snapshot, warnings) =
            gather_snapshot_with_metrics(&bd, &config, &paths, &state, Some(&only), &mut metrics);

        let snapshot = snapshot.expect("scoped refresh succeeds");
        assert!(warnings.is_empty(), "{warnings:?}");
        let exports: Vec<_> = bd.calls()[before..]
            .iter()
            .filter_map(|call| match call {
                crate::bd::Call::Export(repo, _) => Some(repo.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(exports, vec![rb.clone()]);
        assert!(
            snapshot.rows.iter().all(|row| row.repo_id.is_some()),
            "the quiet repo's rows keep their attribution"
        );
    }

    #[test]
    fn watcher_refresh_reexports_all_repos_after_another_session_syncs() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        let config = roster(&[&ra, &rb]);
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "a"), issue("rb-1", 1, "b")])
            .with_export_content(&ra, b"{\"id\":\"ra-1\"}\n".to_vec())
            .with_export_content(&rb, b"{\"id\":\"rb-1\"}\n".to_vec());
        let watcher = RuntimeRefreshState::default();
        let other = RuntimeRefreshState::default();
        for state in [&watcher, &other] {
            assert!(
                gather_snapshot_with_state(&bd, &config, &paths, state)
                    .0
                    .is_some()
            );
        }

        let mut metrics = PipelineMetrics::default();
        let scope = HashSet::from([refresh::normalize_path(&ra)]);
        let result = gather_snapshot_with_metrics(
            &bd,
            &config,
            &paths,
            &watcher,
            Some(&scope),
            &mut metrics,
        );
        assert!(result.0.is_some(), "{:?}", result.1);
        assert_eq!(metrics.calls.export, 2);
    }

    #[test]
    fn malformed_generation_widens_a_scoped_refresh_and_allows_full_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        let config = roster(&[&ra, &rb]);
        let bd = FakeBdClient::new();
        let state = RuntimeRefreshState::default();
        assert!(
            gather_snapshot_with_state(&bd, &config, &paths, &state)
                .0
                .is_some()
        );
        let scope = HashSet::from([refresh::normalize_path(&ra)]);

        for only in [Some(&scope), None] {
            fs::write(refresh::hub_generation_path(&paths), [0xff]).unwrap();
            let mut metrics = PipelineMetrics::default();
            let result =
                gather_snapshot_with_metrics(&bd, &config, &paths, &state, only, &mut metrics);
            assert!(result.0.is_some(), "{:?}", result.1);
            assert_eq!(metrics.calls.export, 2);
        }
    }

    #[test]
    fn reset_wins_over_a_late_cache_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "ra");
        let config = roster(&[&repo]);
        let bd = FakeBdClient::new().with_ready(vec![issue("ra-1", 1, "ready")]);
        let (read, warnings) = gather_verified_snapshot(
            &bd,
            Some(&config),
            &paths,
            &RuntimeRefreshState::default(),
            None,
            StatusFilter::Ready,
            &mut PipelineMetrics::default(),
            &mut None,
        );
        let read = read.unwrap_or_else(|| panic!("{warnings:?}"));

        crate::cli::run_reset(&paths, &mut io::sink()).unwrap();
        hub::save_snapshot(&paths, &read.snapshot, &read.roster, &read.map, &read.token).unwrap();

        assert!(!paths.cache_file().exists());
    }

    #[test]
    fn missing_repo_becoming_present_invalidates_reconcile_witness() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        seed_initialized_hub(&paths, &[]);
        let repo = tmp.path().join("later");
        let config = roster(&[&repo]);
        let bd = FakeBdClient::new();
        let lock = refresh::acquire_hub_lock(&paths).unwrap();

        let first = ensure_reconciled_locked(&bd, &paths, &config, &lock).unwrap();
        let second = ensure_reconciled_locked(&bd, &paths, &config, &lock).unwrap();
        assert_eq!(first, second);
        assert!(first[0].contains("does not exist"));
        assert!(
            bd.calls().is_empty(),
            "stable missing state skips reconcile"
        );

        fs::create_dir_all(&repo).unwrap();
        ensure_reconciled_locked(&bd, &paths, &config, &lock).unwrap();
        let canonical_repo = fs::canonicalize(&repo).unwrap();

        assert!(
            bd.calls()
                .iter()
                .any(|call| matches!(call, crate::bd::Call::RepoAdd(_, actual) if actual == &canonical_repo)),
            "missing→present reachability invalidates the retained witness"
        );
    }

    #[test]
    fn external_hub_reset_and_roster_drift_invalidate_reconcile_witness() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "ra");
        let config = roster(&[&repo]);
        seed_initialized_hub(&paths, &[&repo]);
        let bd = FakeBdClient::new();
        let lock = refresh::acquire_hub_lock(&paths).unwrap();
        ensure_reconciled_locked(&bd, &paths, &config, &lock).unwrap();
        assert!(bd.calls().is_empty());

        seed_initialized_hub(&paths, &[]);
        ensure_reconciled_locked(&bd, &paths, &config, &lock).unwrap();
        let canonical_repo = fs::canonicalize(&repo).unwrap();
        assert!(bd.calls().iter().any(
            |call| matches!(call, crate::bd::Call::RepoAdd(_, actual) if actual == &canonical_repo)
        ));

        fs::remove_dir_all(hub_dir(&paths)).unwrap();
        ensure_reconciled_locked(&bd, &paths, &config, &lock).unwrap();
        assert!(
            bd.calls()
                .iter()
                .any(|call| matches!(call, crate::bd::Call::Init(..)))
        );
    }

    #[test]
    fn tui_session_caches_incompatible_version_result() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let config = roster(&[&ra]);
        let state = RuntimeRefreshState::default();
        let failing = FakeBdClient::new().with_version_err(bd_err());

        assert!(
            gather_snapshot_with_state(&failing, &config, &paths, &state)
                .0
                .is_none()
        );

        let recovered = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "ready")])
            .with_export_content(&ra, b"{\"id\":\"ra-1\"}\n".to_vec());
        assert!(
            gather_snapshot_with_state(&recovered, &config, &paths, &state)
                .0
                .is_none(),
            "compatibility is a session invariant; recovery requires a restart"
        );
        assert!(
            recovered
                .calls()
                .iter()
                .all(|call| !matches!(call, crate::bd::Call::Version)),
            "the cached failure avoids another version subprocess"
        );
    }

    #[test]
    fn tui_session_keeps_authoritative_prefixes_for_search_attribution() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        let config = roster(&[&ra, &rb]);
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("rb-1", 1, "ready")])
            .with_search(vec![issue("rb-1", 1, "found")])
            .with_export_content(&ra, b"{\"id\":\"ra-1\"}\n".to_vec())
            .with_export_content(&rb, Vec::new());
        let state = RuntimeRefreshState::default();

        assert!(
            gather_snapshot_with_state(&bd, &config, &paths, &state)
                .0
                .is_some()
        );
        let rows = search_after_completed_refresh(&bd, &paths, "found", &state)
            .expect("search succeeds")
            .0;

        assert_eq!(
            rows[0].repo_name, "rb",
            "an authoritative prefix remains available even when its export was not reusable"
        );
    }

    #[test]
    fn search_after_refresh_uses_current_generation_without_prefix_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "ra");
        let config = roster(&[&repo]);
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "ready")])
            .with_search(vec![issue("ra-1", 1, "found")])
            .with_export_content(&repo, b"{\"id\":\"ra-1\"}\n".to_vec());
        let state = RuntimeRefreshState::default();
        let snapshot = gather_snapshot_with_state(&bd, &config, &paths, &state)
            .0
            .expect("refresh");
        let generation = snapshot.rows[0]
            .attribution_generation
            .expect("fresh rows are stamped");
        let prefix_calls_before = bd
            .calls()
            .iter()
            .filter(|call| matches!(call, crate::bd::Call::IssuePrefix(_)))
            .count();

        let _other_reader = HubLock::try_acquire_read(&hub_dir(&paths))
            .unwrap()
            .unwrap();
        let (rows, _, _) = gather_search_with_state(&bd, &paths, "found", &state).unwrap();

        assert_eq!(rows[0].attribution_generation, Some(generation));
        assert_eq!(
            bd.calls()
                .iter()
                .filter(|call| matches!(call, crate::bd::Call::IssuePrefix(_)))
                .count(),
            prefix_calls_before
        );
    }

    #[test]
    fn old_ready_row_copied_after_refresh_uses_old_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "old");
        let config = roster(&[&repo]);
        let state = RuntimeRefreshState::default();
        let first_bd = FakeBdClient::new()
            .with_issue_prefix(repo.clone(), "old")
            .with_ready(vec![issue("old-1", 1, "old")])
            .with_export_content(&repo, b"{\"id\":\"old-1\"}\n".to_vec());
        let old_row = gather_snapshot_with_state(&first_bd, &config, &paths, &state)
            .0
            .unwrap()
            .rows
            .remove(0);

        let second_bd = FakeBdClient::new()
            .with_issue_prefix(repo.clone(), "new")
            .with_ready(vec![issue("new-1", 1, "new")])
            .with_export_content(&repo, b"{\"id\":\"new-1\"}\n".to_vec());
        assert!(
            gather_snapshot_with_state(&second_bd, &config, &paths, &state)
                .0
                .is_some()
        );

        let old_map = state
            .map_for(old_row.attribution_generation.unwrap())
            .expect("old visible generation retained");
        let (payload, _) = build_copy_with_map(
            &FakeBdClient::new(),
            &paths,
            &old_row,
            false,
            Some(old_map),
            &RuntimeRefreshState::default(),
        );

        assert_eq!(payload, format!("cd {} && bd show old-1", repo.display()));
    }

    #[test]
    fn copied_row_falls_back_to_hub_after_source_disappears() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "old");
        let config = roster(&[&repo]);
        let state = RuntimeRefreshState::default();
        let bd = FakeBdClient::new()
            .with_issue_prefix(repo.clone(), "old")
            .with_ready(vec![issue("old-1", 1, "old")])
            .with_export_content(&repo, b"{\"id\":\"old-1\"}\n".to_vec());
        let row = gather_snapshot_with_state(&bd, &config, &paths, &state)
            .0
            .unwrap()
            .rows
            .remove(0);
        let map = state
            .map_for(row.attribution_generation.unwrap())
            .expect("visible generation retained");
        fs::remove_dir_all(&repo).unwrap();

        let (payload, _) = build_copy_with_map(
            &FakeBdClient::new(),
            &paths,
            &row,
            false,
            Some(map),
            &RuntimeRefreshState::default(),
        );

        assert_eq!(
            payload,
            format!("bd -C {} show old-1", hub_dir(&paths).display())
        );
    }

    #[test]
    fn search_rejects_mismatched_external_hub_token() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "ra");
        let config = roster(&[&repo]);
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "ready")])
            .with_search(vec![issue("ra-1", 1, "found")])
            .with_export_content(&repo, b"{\"id\":\"ra-1\"}\n".to_vec());
        let state = RuntimeRefreshState::default();
        assert!(
            gather_snapshot_with_state(&bd, &config, &paths, &state)
                .0
                .is_some()
        );
        fs::write(hub_dir(&paths).join(".hank-generation"), "external").unwrap();

        let error = search_after_completed_refresh(&bd, &paths, "found", &state)
            .expect_err("a stale local map must fail closed");

        assert!(error.contains("refresh required"), "{error}");
        assert!(
            bd.calls()
                .iter()
                .all(|call| !matches!(call, crate::bd::Call::Search(..))),
            "the marker is verified before reading the changed hub"
        );
    }

    #[test]
    fn search_rejects_hub_advanced_by_stateless_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "ra");
        let config = roster(&[&repo]);
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "ready")])
            .with_search(vec![issue("ra-1", 1, "found")])
            .with_export_content(&repo, b"{\"id\":\"ra-1\"}\n".to_vec());
        let state = RuntimeRefreshState::default();
        assert!(
            gather_snapshot_with_state(&bd, &config, &paths, &state)
                .0
                .is_some()
        );

        refresh::run(&bd, &config, &paths).expect("another hank refresh");
        let error = search_after_completed_refresh(&bd, &paths, "found", &state)
            .expect_err("the stateless refresh must advance the marker");

        assert!(error.contains("refresh required"), "{error}");
    }

    #[test]
    fn ready_failure_advances_hub_generation_but_preserves_old_map() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "ra");
        let config = roster(&[&repo]);
        let state = RuntimeRefreshState::default();
        let first_bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "ready")])
            .with_export_content(&repo, b"{\"id\":\"ra-1\"}\n".to_vec());
        let old_snapshot = gather_snapshot_with_state(&first_bd, &config, &paths, &state)
            .0
            .unwrap();
        let old_generation = old_snapshot.rows[0].attribution_generation.unwrap();

        let second_bd = FakeBdClient::new()
            .with_ready_err(bd_err())
            .with_search(vec![issue("ra-1", 1, "found")])
            .with_export_content(&repo, b"{\"id\":\"ra-1\"}\n".to_vec());
        assert!(
            gather_snapshot_with_state(&second_bd, &config, &paths, &state)
                .0
                .is_none()
        );
        let current_generation = state
            .hub_access
            .read()
            .unwrap()
            .current_hub
            .as_ref()
            .unwrap()
            .generation;

        assert_ne!(current_generation, old_generation);
        assert!(state.map_for(old_generation).is_some());
        let rows = search_after_completed_refresh(&second_bd, &paths, "found", &state)
            .unwrap()
            .0;
        assert_eq!(rows[0].attribution_generation, Some(current_generation));
    }

    #[test]
    fn marker_publish_failure_clears_current_hub_and_keeps_old_map() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "ra");
        let config = roster(&[&repo]);
        let state = RuntimeRefreshState::default();
        let first_bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "ready")])
            .with_export_content(&repo, b"{\"id\":\"ra-1\"}\n".to_vec());
        let old_generation = gather_snapshot_with_state(&first_bd, &config, &paths, &state)
            .0
            .unwrap()
            .rows[0]
            .attribution_generation
            .unwrap();
        let reader = RuntimeRefreshState::default();
        assert!(
            gather_snapshot_with_state(&first_bd, &config, &paths, &reader)
                .0
                .is_some()
        );
        let marker = hub_dir(&paths).join(".hank-generation");
        let second_bd = FakeBdClient::new()
            .with_export_content(&repo, b"{\"id\":\"ra-1\"}\n".to_vec())
            .with_call_hook(move |call| {
                if matches!(call, crate::bd::Call::RepoSync(_)) {
                    assert!(!marker.exists(), "retire before mutating the hub");
                    fs::create_dir(&marker).unwrap();
                }
            });
        let (snapshot, warnings) = gather_snapshot_with_state(&second_bd, &config, &paths, &state);

        assert!(snapshot.is_none());
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("generation marker"))
        );
        assert!(state.hub_access.read().unwrap().current_hub.is_none());
        assert!(state.map_for(old_generation).is_some());
        fs::remove_dir(hub_dir(&paths).join(".hank-generation")).unwrap();
        let error = search_after_completed_refresh(&first_bd, &paths, "found", &reader)
            .expect_err("the other session must reject its retired generation");
        assert!(error.contains("refresh required"), "{error}");
        assert!(
            !first_bd
                .calls()
                .iter()
                .any(|call| matches!(call, crate::bd::Call::Search(..)))
        );
    }

    #[test]
    fn sync_failure_retires_current_hub_generation_and_keeps_old_map() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "ra");
        let config = roster(&[&repo]);
        let state = RuntimeRefreshState::default();
        let first_bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "ready")])
            .with_export_content(&repo, b"{\"id\":\"ra-1\"}\n".to_vec());
        let old_generation = gather_snapshot_with_state(&first_bd, &config, &paths, &state)
            .0
            .unwrap()
            .rows[0]
            .attribution_generation
            .unwrap();
        let failing = FakeBdClient::new()
            .with_repo_sync_err(bd_err())
            .with_export_content(&repo, b"{\"id\":\"ra-1\"}\n".to_vec());

        assert!(
            gather_snapshot_with_state(&failing, &config, &paths, &state)
                .0
                .is_none()
        );
        assert!(state.hub_access.read().unwrap().current_hub.is_none());
        assert!(refresh::read_hub_generation(&paths).unwrap().is_none());
        assert!(state.map_for(old_generation).is_some());
    }

    #[test]
    fn generation_pruning_retains_current_and_explicit_references() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "ra");
        let config = roster(&[&repo]);
        let state = RuntimeRefreshState::default();
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-1", 1, "ready")])
            .with_export_content(&repo, b"{\"id\":\"ra-1\"}\n".to_vec());
        let first = gather_snapshot_with_state(&bd, &config, &paths, &state)
            .0
            .unwrap()
            .rows[0]
            .attribution_generation
            .unwrap();
        let second = gather_snapshot_with_state(&bd, &config, &paths, &state)
            .0
            .unwrap()
            .rows[0]
            .attribution_generation
            .unwrap();
        let current = gather_snapshot_with_state(&bd, &config, &paths, &state)
            .0
            .unwrap()
            .rows[0]
            .attribution_generation
            .unwrap();

        state.prune(&HashSet::from([first]));

        assert!(state.map_for(first).is_some());
        assert!(state.map_for(current).is_some());
        assert!(state.map_for(second).is_none());
    }

    #[test]
    fn cached_row_without_generation_uses_hub_copy_fallback_without_prefix_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let row = copy_row("repo", "ra-1");
        let bd = FakeBdClient::new();

        let (payload, _) = build_copy_with_map(
            &bd,
            &paths,
            &row,
            false,
            None,
            &RuntimeRefreshState::default(),
        );

        assert_eq!(
            payload,
            format!("bd -C {} show ra-1", hub_dir(&paths).display())
        );
        assert!(bd.calls().is_empty());
    }

    #[test]
    fn nested_source_panic_sends_one_fatal_completion_without_panicking_outer_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "repo", "ra");
        let bd = FakeBdClient::new().with_call_hook(|call| {
            if matches!(call, crate::bd::Call::Export(..)) {
                panic!("injected nested panic");
            }
        });
        let (tx, rx) = mpsc::channel();
        let worker_paths = paths.clone();
        let handle = thread::spawn(move || refresh_worker(bd, roster(&[&repo]), worker_paths, tx));

        assert_eq!(recv_msg(&rx), Msg::RefreshStarted);
        match recv_msg(&rx) {
            Msg::RefreshCompleted { snapshot, warnings } => {
                assert!(snapshot.is_none());
                assert!(
                    warnings
                        .iter()
                        .any(|warning| warning.contains("worker panicked"))
                );
            }
            other => panic!("expected fatal completion, got {other:?}"),
        }
        assert!(rx.recv().is_err(), "exactly one terminal completion");
        assert!(
            handle.join().is_ok(),
            "the outer refresh worker does not panic"
        );
        assert!(
            HubLock::try_acquire(&hub_dir(&paths)).unwrap().is_some(),
            "nested workers joined and released the hub lock"
        );
    }

    #[test]
    fn detail_and_markdown_copy_decline_a_busy_hub() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let writer = HubLock::try_acquire(&hub_dir(&paths)).unwrap().unwrap();
        let mut fresh = issue("ra-1", 2, "Should not be read");
        fresh.description = Some("live description".into());
        let bd = FakeBdClient::new()
            .with_show(detail())
            .with_show_issue(fresh);
        let row = copy_row("session-tui", "ra-1");
        let state = RuntimeRefreshState::default();
        // Keep the writer locked until the worker returns or the deadline
        // expires, so a blocking acquisition fails the test promptly.
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let detail = gather_detail(&bd, &paths, &row.issue.id);
            let (payload, _) = build_copy_with_map(&bd, &paths, &row, true, None, &state);
            let (command, _) = build_copy_with_map(&bd, &paths, &row, false, None, &state);
            tx.send((detail, payload, command, bd.calls())).ok();
        });
        let result = rx.recv_timeout(Duration::from_secs(5));
        drop(writer);
        handle.join().unwrap();
        let (detail, payload, command, calls) = result.expect("reads must decline a busy hub");
        assert!(detail.unwrap_err().contains("refreshing"));
        assert!(
            payload.contains("Ready one"),
            "expected cached row: {payload}"
        );
        assert!(!payload.contains("Should not be read") && !payload.contains("live description"));
        assert!(command.contains("show ra-1"), "{command}");
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[test]
    fn markdown_copy_refreshes_the_row_from_bd_show() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let mut fresh = issue("ra-1", 2, "Renamed after snapshot");
        fresh.description = Some("Current description from bd show --json".into());
        let state = Arc::new(RuntimeRefreshState::default());
        let read_state = Arc::clone(&state);
        let reset_paths = paths.clone();
        let bd = FakeBdClient::new()
            .with_show_issue(fresh)
            .with_call_hook(move |call| {
                if matches!(call, crate::bd::Call::ShowIssue(..)) {
                    assert!(read_state.hub_access.try_read().is_err());
                    assert!(matches!(
                        crate::cli::run_reset(&reset_paths, &mut io::sink()),
                        Err(CliError::Refresh(RefreshError::AlreadyRefreshing))
                    ));
                }
            });

        // The row intentionally carries stale cached metadata. Markdown copy
        // refreshes it when requested instead of disagreeing with a freshly
        // loaded native detail pane.
        let row = copy_row("session-tui", "ra-1");
        let (payload, _) = build_copy_with_map(&bd, &paths, &row, true, None, &state);
        assert!(
            payload.contains("Renamed after snapshot"),
            "fresh markdown title: {payload:?}"
        );
        assert!(
            payload.contains("Current description from bd show --json"),
            "fresh markdown description: {payload:?}"
        );
        assert!(payload.contains("ra-1"), "markdown id: {payload:?}");
        assert!(
            payload.contains("session-tui"),
            "markdown repo: {payload:?}"
        );
    }

    #[test]
    fn pasted_query_keys_never_run_commands() {
        // Regression for the autoreview finding: a pasted `/qk` burst must open
        // search and type "qk" — never quit on `q` or move the list on `k`.
        // Decoding each raw key against the app's *live* focus (as `ui_loop`
        // does) guarantees this; a producer-side decoder reading an
        // asynchronously-published mode flag could map `q` to Quit before the
        // `/` was reduced. Here we drive the exact decode-then-reduce seam.
        use crossterm::event::{KeyCode, KeyModifiers};

        let mut app = App::new();
        app.reduce(Msg::RefreshCompleted {
            snapshot: Some(Snapshot {
                rows: Vec::new(),
                fetched_at: SystemTime::now(),
                status: crate::snapshot::StatusFilter::Ready,
            }),
            warnings: Vec::new(),
        });

        for code in [KeyCode::Char('/'), KeyCode::Char('q'), KeyCode::Char('k')] {
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            // Mirror the UI loop: decode against the current focus, then reduce.
            if let Some(msg) = keys::map_key(key, app.input_context()) {
                app.reduce(msg);
            }
        }

        assert!(
            !app.is_done(),
            "the pasted 'q' typed into the query, not quit"
        );
        assert_eq!(
            app.search_query(),
            Some("qk"),
            "the whole burst after '/' became the query text"
        );
    }

    #[test]
    fn gather_snapshot_none_when_refresh_declined() {
        // Another hank holds the lock: gather must NOT fetch a mis-attributed
        // snapshot; it returns None so the caller keeps its last-good rows.
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let hub = hub_dir(&paths);
        fs::create_dir_all(&hub).unwrap();
        let _held = HubLock::try_acquire(&hub)
            .unwrap()
            .expect("acquired the lock");
        let bd = FakeBdClient::new().with_ready(vec![issue("ra-1", 1, "t")]);

        let (snapshot, warnings) = gather_snapshot(&bd, &roster(&[&ra]), &paths);

        assert!(
            snapshot.is_none(),
            "a declined refresh yields no snapshot, so last-good rows are kept"
        );
        assert!(
            warnings
                .iter()
                .any(|w| w.to_lowercase().contains("refreshing")),
            "the lock contention is surfaced: {warnings:?}"
        );
    }

    #[test]
    fn tui_refresh_holds_one_hub_lock_from_init_through_ready() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let hub = hub_dir(&paths);
        let bd = FakeBdClient::new().with_call_hook(move |call| {
            if !matches!(call, crate::bd::Call::Version) {
                assert!(
                    HubLock::try_acquire(&hub).unwrap().is_none(),
                    "hub operation escaped the lifecycle lock: {call:?}"
                );
            }
        });

        let (snapshot, warnings) = gather_snapshot(&bd, &roster(&[&ra]), &paths);
        assert!(snapshot.is_some(), "{warnings:?}");
        assert!(
            bd.calls()
                .iter()
                .any(|call| matches!(call, crate::bd::Call::Init(..)))
        );
        assert!(
            bd.calls()
                .iter()
                .any(|call| matches!(call, crate::bd::Call::Ready(..)))
        );
    }

    #[test]
    fn detail_and_markdown_copy_hold_hub_lock_before_verified_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let hub = hub_dir(&paths);
        assert!(
            refresh::read_hub_generation(&paths).unwrap().is_none(),
            "a cached row is readable before any refresh publishes a generation"
        );
        let mut fresh = issue("ra-1", 2, "Fresh title");
        fresh.description = Some("Current description".into());
        let bd = FakeBdClient::new()
            .with_show(detail())
            .with_show_issue(fresh)
            .with_call_hook(move |call| {
                if matches!(
                    call,
                    crate::bd::Call::Show(..) | crate::bd::Call::ShowIssue(..)
                ) {
                    assert!(
                        HubLock::try_acquire(&hub).unwrap().is_none(),
                        "hub read escaped the lifecycle lock: {call:?}"
                    );
                }
            });

        let loaded =
            gather_detail(&bd, &paths, "ra-1").expect("detail works before a verified refresh");
        assert!(loaded.contains("ra-z70"), "{loaded}");

        let row = copy_row("session-tui", "ra-1");
        let (payload, _) = build_copy_with_map(
            &bd,
            &paths,
            &row,
            true,
            None,
            &RuntimeRefreshState::default(),
        );
        assert!(payload.contains("Fresh title"), "{payload}");
        assert!(payload.contains("Current description"), "{payload}");
        assert!(
            refresh::read_hub_generation(&paths).unwrap().is_none(),
            "the locked read does not publish a hub generation"
        );
    }
}
