//! The headless command runners behind hank's clap CLI: `snapshot`, `doctor`,
//! and `reset`, plus the startup version gate and the shared row formatter.
//!
//! Every runner takes an injected `&impl BdClient`, `&Paths`, and explicit
//! `&mut impl Write` sinks — no process spawning, no XDG reads, no hidden clock —
//! so the whole surface is unit-tested against `FakeBdClient` and driven
//! end-to-end by the gated integration suite against the real `BdCli`. `main` is
//! the only caller that resolves real paths and wires stdout/stderr.

use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::time::SystemTime;

use crate::bd::{BdClient, BdError, BdVersion};
use crate::config::{Config, Paths, RepoEntry};
use crate::hub::{self, HubError, hub_dir};
use crate::refresh::{HubLock, RefreshError};
use crate::snapshot::{self, Row, StatusFilter};

/// The minimum bd the version gate accepts.
const MIN_BD_VERSION: (u64, u64, u64) = (1, 1, 0);
/// The bd `schema_version` hank's `--json` parsing is written against.
const REQUIRED_SCHEMA: i64 = 1;

/// A fatal command failure. `Ok(())` maps to exit 0 in `main`; any `Err` prints
/// `error: <e>` to stderr and exits nonzero.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    /// The startup version gate rejected the installed bd. The message is
    /// actionable and printed verbatim.
    #[error("{0}")]
    VersionGate(String),
    /// Hub lifecycle failed fatally (e.g. init).
    #[error(transparent)]
    Hub(#[from] HubError),
    /// Refresh failed fatally (sync/lock/io, including hub contention).
    #[error(transparent)]
    Refresh(#[from] RefreshError),
    /// A `bd` read (version/ready) failed fatally.
    #[error(transparent)]
    Bd(#[from] BdError),
    /// A roster edit was rejected with an actionable, printed-verbatim message
    /// (e.g. `repos add` on a directory that is not a beads repo).
    #[error("{0}")]
    Roster(String),
    /// Writing to an output sink failed.
    #[error("writing output: {0}")]
    Io(#[from] std::io::Error),
}

/// Format one snapshot row for display: `[<repo>] P<priority> <id> <title>`.
///
/// Pure `Row → String`; Slice 9's ready-list view reuses it so the headless and
/// TUI renderings of a row never drift.
///
/// bd-sourced fields (repo name, id, title) are [`sanitize`]d: they are attacker-
/// influenceable data (an issue title in a federated repo you don't control), and
/// this string is written straight to a terminal. Left raw, a title carrying
/// newlines or ANSI/OSC escapes could forge extra rows or drive the terminal
/// (cursor moves, or an OSC 52 clipboard write). JSON output is unaffected —
/// serde escapes control characters on its own.
pub fn format_row(row: &Row) -> String {
    format!("[{}] {}", sanitize(&row.repo_name), format_row_body(row))
}

/// Format the repo-independent body of a row: `P<priority> <id> <title>`, with
/// bd-sourced `id`/`title` [`sanitize`]d. Shared with Slice 9's TUI view, which
/// draws the repo in a group header instead of inline — so the headless
/// (`hank snapshot`) and TUI renderings of a row can never drift.
pub fn format_row_body(row: &Row) -> String {
    format!(
        "P{} {} {}",
        row.issue.priority,
        sanitize(&row.issue.id),
        sanitize(&row.issue.title),
    )
}

/// Replace every control character (C0/C1, DEL, and the line breaks that would
/// let a value span rows) with the Unicode replacement character, so bd-sourced
/// text cannot inject terminal-control sequences into human-readable output.
///
/// `pub(crate)` so the TUI view can neutralize the same bd-sourced text (repo
/// names, ids, titles) it renders straight into the terminal buffer.
pub(crate) fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '\u{FFFD}' } else { c })
        .collect()
}

/// Accept a bd version iff `schema_version == 1` and `version >= 1.1.0`.
/// On rejection returns an actionable message naming both the requirement and
/// what was found.
pub fn version_gate(v: &BdVersion) -> Result<(), String> {
    let version_ok = parse_version(&v.version).is_some_and(|got| got >= MIN_BD_VERSION);
    let schema_ok = v.schema_version == REQUIRED_SCHEMA;
    if version_ok && schema_ok {
        return Ok(());
    }
    let (maj, min, pat) = MIN_BD_VERSION;
    Err(format!(
        "hank requires bd >= {maj}.{min}.{pat} with schema_version {REQUIRED_SCHEMA}, \
         but found bd {} (schema_version {}). Upgrade bd \
         (https://github.com/gastownhall/beads).",
        v.version, v.schema_version,
    ))
}

/// Parse the leading `major.minor.patch` of a version string into a comparable
/// tuple, ignoring any `-pre`/`+build` suffix. Requires all three numeric
/// components — an incomplete or non-numeric version (`1.1`, `2`, `x`) yields
/// `None` and fails the gate closed, since the gate exists to refuse a bd whose
/// schema hank cannot vouch for.
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let core = s.split(['-', '+']).next().unwrap_or(s);
    let mut parts = core.split('.');
    let major = parts.next()?.trim().parse().ok()?;
    let minor = parts.next()?.trim().parse().ok()?;
    let patch = parts.next()?.trim().parse().ok()?;
    Some((major, minor, patch))
}

/// `ensure_hub → refresh → fetch → print`. See `plans/slices/slice-6.md` for the
/// full control flow (per-repo errors degrade with a warning; hub contention and
/// sync/hub/read failures are fatal). `status` picks which
/// issues to print (see [`snapshot::read_issues`]).
pub fn run_snapshot(
    roster: &Config,
    bd: &impl BdClient,
    paths: &Paths,
    status: StatusFilter,
    json: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), CliError> {
    snapshot_for_roster(Some(roster), bd, paths, status, json, out, err)
}

pub fn run_committed_snapshot(
    bd: &impl BdClient,
    paths: &Paths,
    status: StatusFilter,
    json: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), CliError> {
    snapshot_for_roster(None, bd, paths, status, json, out, err)
}

fn snapshot_for_roster(
    roster: Option<&Config>,
    bd: &impl BdClient,
    paths: &Paths,
    status: StatusFilter,
    json: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), CliError> {
    version_gate(&bd.version()?).map_err(CliError::VersionGate)?;
    let mut progress = hub::RefreshProgress::default();
    let result = hub::refresh_and_read(
        bd,
        paths,
        hub::RefreshRequest {
            roster,
            previous: None,
            only: None,
            status,
            check_compatibility: &mut || Ok(()),
            observe_roster: &|_| {},
            before_export: &|_| {},
        },
        &mut progress,
    );
    for warning in progress.warnings {
        writeln!(err, "warning: {}", sanitize(&warning))?;
    }
    if let Some(outcome) = &progress.outcome {
        for warning in outcome.warnings() {
            writeln!(err, "warning: {}", sanitize(&warning))?;
        }
    }
    let read = result?;
    let outcome = progress.outcome.expect("a hub read follows a sync");
    let mut snapshot = snapshot::attribute(read.issues?, &outcome.prefix_map, outcome.synced_at);
    snapshot.status = status;

    if json {
        serde_json::to_writer_pretty(&mut *out, &snapshot)
            .map_err(|e| CliError::Io(std::io::Error::other(e)))?;
        writeln!(out)?;
    } else {
        for row in &snapshot.rows {
            writeln!(out, "{}", format_row(row))?;
        }
    }
    Ok(())
}

/// Report environment health: bd version + gate status, config/hub paths, and
/// per-repo roster existence + prefix + events-journal state. Deliberately **not** version-gated.
///
/// Doctor loads the roster itself (rather than being handed one) precisely so a
/// malformed config becomes a *reported* diagnostic instead of an error that
/// aborts the command before it can diagnose anything — the config being broken
/// is one of the things you run doctor to discover.
pub fn run_doctor(bd: &impl BdClient, paths: &Paths, out: &mut impl Write) -> Result<(), CliError> {
    // Doctor is the diagnostic you run *because* something is wrong, so it never
    // gates: it reports the version and whether the gate would pass, and tolerates
    // bd being absent entirely.
    match bd.version() {
        Ok(v) => {
            write!(
                out,
                "bd version: {} (schema {})",
                v.version, v.schema_version
            )?;
            match version_gate(&v) {
                Ok(()) => writeln!(out, "  gate: OK")?,
                Err(msg) => writeln!(out, "  gate: FAIL — {msg}")?,
            }
        }
        Err(e) => writeln!(out, "bd version: ERROR {e}")?,
    }

    let config_file = paths.config_file();
    writeln!(out, "config: {}", config_file.display())?;
    let hub = hub_dir(paths);
    let initialized = hub.join(".beads").join("embeddeddolt").is_dir();
    writeln!(
        out,
        "hub: {} ({})",
        hub.display(),
        if initialized {
            "initialized"
        } else {
            "not created yet"
        },
    )?;

    // Load the roster here so a missing or malformed config is a reported line,
    // not a failure that would defeat doctor's whole purpose.
    match load_roster(paths) {
        Ok(roster) => {
            writeln!(out, "roster ({} repos):", roster.repos.len())?;
            for entry in &roster.repos {
                // Both the path (from config) and the prefix (from repo metadata)
                // are repo/config-influenceable and go to a terminal, so apply the
                // same control-char sanitizer format_row uses.
                let shown = sanitize(&entry.path.display().to_string());
                if entry.path.exists() {
                    let prefix = bd
                        .issue_prefix(&entry.path)
                        .unwrap_or_else(|_| "?".to_string());
                    // Live refresh follows only repos with the journal on;
                    // a failed or unparseable read counts as off. An
                    // `unwatched` repo is one live refresh won't turn on.
                    let journal = match bd.events_journal_enabled(&entry.path) {
                        Ok(true) => "on",
                        Ok(false) | Err(_) => "off",
                    };
                    let journal = if entry.unwatched {
                        format!("{journal} (unwatched)")
                    } else {
                        journal.to_string()
                    };
                    writeln!(
                        out,
                        "  {}  OK  [prefix: {}]  journal: {journal}",
                        shown,
                        sanitize(&prefix)
                    )?;
                } else {
                    writeln!(out, "  {}  MISSING", shown)?;
                }
            }
        }
        Err(e) => writeln!(out, "roster: ERROR reading {}: {e}", config_file.display())?,
    }
    Ok(())
}

/// Load the roster from `<config>/config.toml`, treating an absent file as an
/// empty roster (first run) while surfacing a present-but-invalid file as an
/// error. Shared by `main`'s snapshot path (where a bad config is fatal) and
/// `run_doctor` (where it is reported, not fatal). Relative entries are
/// absolutized against the config directory here so every lower-level consumer
/// operates on the same repository regardless of the process CWD.
pub fn load_roster(paths: &Paths) -> Result<Config, CliError> {
    let config_file = paths.config_file();
    // `Path::exists` collapses "absent" and "present but unreadable" (permission
    // error, dangling symlink) into the same `false`, which would silently
    // downgrade a broken config to an empty first-run roster. Distinguish with
    // `symlink_metadata`: only a genuine `NotFound` is first-run; anything else is
    // attempted so a real error surfaces per this function's contract.
    match std::fs::symlink_metadata(config_file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        _ => {
            let mut roster =
                Config::load(config_file).map_err(|e| CliError::Io(std::io::Error::other(e)))?;
            for entry in &mut roster.repos {
                let expanded = expand_tilde(&entry.path);
                entry.path = store_path(&paths.resolve_roster_path(&expanded));
            }
            Ok(roster)
        }
    }
}

/// Delete the hub dir (rebuilt on the next snapshot/launch) and report.
///
/// Also clears the on-disk snapshot cache: a reset discards the hub's state,
/// and a cache left behind would otherwise let the very next launch paint
/// rows from the just-discarded hub for up to [`crate::cache::MAX_AGE`].
pub fn run_reset(paths: &Paths, out: &mut impl Write) -> Result<(), CliError> {
    let hub = hub_dir(paths);
    let existed = match hub::reset_lifecycle(paths) {
        Err(HubError::Lock(error)) => return Err(error.into()),
        result => result?,
    };
    if existed {
        writeln!(out, "hub reset: removed {}", hub.display())?;
    } else {
        writeln!(out, "hub reset: nothing to remove ({})", hub.display())?;
    }
    Ok(())
}

/// Expand a leading `~` / `~/…` to `$HOME`. clap passes `~` through literally, so
/// callers must expand it explicitly. Anything else (no leading `~`, `~user`, or an
/// unresolvable home) is returned unchanged.
fn expand_tilde(p: &Path) -> PathBuf {
    let Ok(rest) = p.strip_prefix("~") else {
        return p.to_path_buf();
    };
    match dirs::home_dir() {
        Some(home) => home.join(rest),
        None => p.to_path_buf(),
    }
}

/// The canonical, absolute key a roster entry is compared and stored under: expand
/// `~`, then canonicalize. Used both when storing a new entry and when normalizing
/// existing entries for comparison, so `add`/`remove`/`discover` all match on the
/// same key regardless of how a path was spelled (relative, aliased, `~`).
///
/// When the target itself is gone from disk (e.g. `remove` of a deleted repo, which
/// is exactly when you want to remove it), `canonicalize` fails; the fallback
/// canonicalizes the *parent* and rejoins the final component, so a repo added as
/// `./repo` and stored as its resolved absolute path still matches after deletion —
/// the parent's symlinks are resolved the same way the original store did. Only when
/// even the parent is unresolvable does it fall back to a plain cwd-absolutized (then
/// expanded) path.
///
/// Limitation: a repo added *through a symlink* is stored under the symlink's
/// target; if that symlink later dangles, this fallback resolves to the link path,
/// not the stored target, so `remove` by the original link spelling no longer
/// matches. Removing it by the canonical path shown in `hank repos list` still works.
fn store_path(p: &Path) -> PathBuf {
    let expanded = expand_tilde(p);
    if let Ok(canonical) = std::fs::canonicalize(&expanded) {
        return canonical;
    }
    let parent_canonical = expanded
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .zip(expanded.file_name())
        .and_then(|(parent, name)| Some(std::fs::canonicalize(parent).ok()?.join(name)));
    if let Some(parent_canonical) = parent_canonical {
        return parent_canonical;
    }
    std::path::absolute(&expanded).unwrap_or(expanded)
}

/// Save a mutated roster, mapping the config layer's `anyhow` error into the CLI's
/// `Io` variant (the same bridge `load_roster` uses).
fn save_roster(roster: &Config, paths: &Paths) -> Result<(), CliError> {
    roster
        .save(paths.config_file())
        .map_err(|e| CliError::Io(std::io::Error::other(e)))
}

/// Serialize the complete roster load/mutate/save transaction. This lock is
/// independent of the hub lock; remove takes the hub lock first when available.
fn lock_roster(paths: &Paths) -> Result<crate::config::RosterLock, CliError> {
    crate::config::RosterLock::acquire(paths.config_file())
        .map_err(|e| CliError::Io(std::io::Error::other(e)))
}

/// `hank repos add <path>`: canonicalize and append a beads repo to the roster.
///
/// Rejects a directory without a `.beads/` subdir (naming the path and pointing at
/// `bd init`); a path already present (by canonical form) is reported and left as a
/// single entry rather than duplicated.
///
/// With live refresh on (`watch = true`), the new repo's events journal is
/// turned on too (see [`enable_journal_for_added`]).
pub fn run_repos_add(
    bd: &impl BdClient,
    paths: &Paths,
    path: &Path,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let expanded = expand_tilde(path);
    if !expanded.join(".beads").is_dir() {
        return Err(CliError::Roster(format!(
            "not a beads repo: {} has no .beads directory — run `bd init` there first",
            sanitize(&expanded.display().to_string()),
        )));
    }
    let canonical = store_path(path);
    let _roster_lock = lock_roster(paths)?;
    let mut roster = load_roster(paths)?;
    // Normalize each existing entry too, not just the new path: a hand-edited
    // config.toml may hold relative or symlink-aliased entries, and adding the same
    // repo by its canonical spelling must still dedupe (mirrors ensure_hub, which
    // normalizes both sides before comparing).
    if roster
        .repos
        .iter()
        .any(|r| store_path(&r.path) == canonical)
    {
        writeln!(
            out,
            "already in the roster: {}",
            sanitize(&canonical.display().to_string())
        )?;
        return Ok(());
    }
    roster.repos.push(RepoEntry::new(canonical.clone()));
    save_roster(&roster, paths)?;
    writeln!(
        out,
        "added {} to the roster",
        sanitize(&canonical.display().to_string())
    )?;
    enable_journal_for_added(bd, &roster, std::slice::from_ref(&canonical), out)
}

/// `hank repos remove <path>`: drop the entry naming `path` from the roster, then
/// prune it from the hub so its issues disappear without a `hank reset`. Removing
/// an entry that is not present is a friendly no-op (idempotent), not an error.
///
/// Matching normalizes both the input and each stored entry through `store_path`, so
/// a repo added by one spelling is removed by another (relative or `~`), and a repo
/// directly added and since deleted still matches via the parent-canonicalize
/// fallback. A raw path-string equality is kept as a last resort. The one gap is a
/// repo added via a now-dangling symlink (see `store_path`); remove it by the
/// canonical path from `hank repos list`.
///
/// The hub is pruned by the same match whether or not the roster held the entry, so
/// re-running `remove` finishes a prune that an earlier run could not (e.g. while
/// another hank held the hub lock).
pub fn run_repos_remove(
    bd: &impl BdClient,
    paths: &Paths,
    path: &Path,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let canonical = store_path(path);
    let expanded = expand_tilde(path);
    let matches = |p: &Path| store_path(p) == canonical || p == expanded;
    // Take the hub lock before the roster lock. If the hub is busy, this
    // invocation can update the roster but must defer all hub changes.
    let hub_lock = HubLock::try_acquire(&hub_dir(paths));
    let roster_lock = lock_roster(paths)?;
    let tracked = !hub::tracked_repos_matching(paths, matches)?.is_empty();
    let (hub_lock, deferred) = match hub_lock {
        Ok(lock) => {
            let deferred = lock.is_none();
            (lock, deferred)
        }
        // An untracked repo can be removed without writing to the data directory.
        Err(_) if !tracked => (None, false),
        Err(error) => return Err(error.into()),
    };
    if tracked {
        version_gate(&bd.version()?).map_err(CliError::VersionGate)?;
    }
    let mut roster = load_roster(paths)?;
    let before = roster.repos.len();
    roster
        .repos
        .retain(|r| store_path(&r.path) != canonical && r.path != path);
    let removed = roster.repos.len() != before;
    if removed {
        save_roster(&roster, paths)?;
    }

    let pruned = if hub_lock.is_some() && tracked {
        hub::prune_repos(bd, paths, matches)
    } else {
        Ok(Vec::new())
    };
    drop(roster_lock);
    drop(hub_lock);

    let name = sanitize(&expanded.display().to_string());
    if removed {
        writeln!(out, "removed {name} from the roster")?;
    } else {
        writeln!(out, "not in the roster: {name}")?;
    }
    if deferred {
        writeln!(
            out,
            "note: another hank is refreshing the hub; re-run this command to drop the repo from the hub",
        )?;
    }
    for repo in pruned? {
        writeln!(
            out,
            "dropped {} from the hub",
            sanitize(&repo.display().to_string())
        )?;
    }
    Ok(())
}

/// `hank repos list`: print the roster, one path per line, or a guiding hint when it
/// is empty.
pub fn run_repos_list(paths: &Paths, out: &mut impl Write) -> Result<(), CliError> {
    let roster = load_roster(paths)?;
    if roster.repos.is_empty() {
        writeln!(
            out,
            "roster is empty; add repos with `hank repos add <path>`"
        )?;
        return Ok(());
    }
    writeln!(out, "roster ({} repos):", roster.repos.len())?;
    for entry in &roster.repos {
        writeln!(out, "  {}", sanitize(&entry.path.display().to_string()))?;
    }
    Ok(())
}

/// `hank repos discover <root>`: scan `<root>/*/.beads` one level deep. Lists the new
/// beads repos found (those not already in the roster); with `add`, appends them.
///
/// Preview-first by design (see slice-7 plan): a bare `discover` mutates nothing, so
/// the user sees what a scan turned up before opting into the change with `--add`.
pub fn run_repos_discover(
    bd: &impl BdClient,
    paths: &Paths,
    root: &Path,
    add: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let root = expand_tilde(root);
    // A preview remains read-only, including when there is no config yet.
    let _roster_lock = if add { Some(lock_roster(paths)?) } else { None };
    let mut roster = load_roster(paths)?;
    // Normalize stored entries so a candidate already in the roster under a different
    // spelling (relative/aliased/`~`, e.g. a hand-edited config) is still skipped.
    let known: std::collections::HashSet<PathBuf> =
        roster.repos.iter().map(|r| store_path(&r.path)).collect();

    // One level deep: a child directory is a candidate iff it holds `.beads/`.
    let mut found: Vec<PathBuf> = Vec::new();
    let entries = std::fs::read_dir(&root).map_err(|e| {
        CliError::Roster(format!(
            "cannot scan {}: {e}",
            sanitize(&root.display().to_string())
        ))
    })?;
    for entry in entries {
        let child = entry.map_err(CliError::Io)?.path();
        if child.join(".beads").is_dir() {
            let canonical = store_path(&child);
            if !known.contains(&canonical) && !found.contains(&canonical) {
                found.push(canonical);
            }
        }
    }
    found.sort();

    if found.is_empty() {
        writeln!(
            out,
            "no new beads repos found under {}",
            sanitize(&root.display().to_string())
        )?;
        return Ok(());
    }

    if add {
        for path in &found {
            roster.repos.push(RepoEntry::new(path.clone()));
        }
        save_roster(&roster, paths)?;
        writeln!(
            out,
            "added {} repo(s) from {}:",
            found.len(),
            sanitize(&root.display().to_string())
        )?;
        for path in &found {
            writeln!(out, "  {}", sanitize(&path.display().to_string()))?;
        }
        enable_journal_for_added(bd, &roster, &found, out)?;
    } else {
        writeln!(
            out,
            "found {} beads repo(s) under {}:",
            found.len(),
            sanitize(&root.display().to_string())
        )?;
        for path in &found {
            writeln!(out, "  {}", sanitize(&path.display().to_string()))?;
        }
        writeln!(out, "re-run with --add to add them")?;
    }
    Ok(())
}

/// The minimum bd whose events journal live refresh can follow.
const MIN_EVENTS_BD_VERSION: (u64, u64, u64) = (1, 3, 0);

/// Whether `bd` is new enough to have an events journal, with an actionable
/// message when it is not.
fn events_gate(bd: &impl BdClient) -> Result<(), String> {
    let v = bd.version().map_err(|e| e.to_string())?;
    version_gate(&v)?;
    if parse_version(&v.version).is_some_and(|got| got >= MIN_EVENTS_BD_VERSION) {
        return Ok(());
    }
    let (maj, min, pat) = MIN_EVENTS_BD_VERSION;
    Err(format!(
        "live refresh needs bd >= {maj}.{min}.{pat} for the events journal, but found bd {}",
        v.version
    ))
}

/// The file `bd config set events-journal` edits in `repo`, for the line that
/// announces the write before it happens.
fn journal_config_file(repo: &Path) -> String {
    sanitize(
        &repo
            .join(".beads")
            .join("config.yaml")
            .display()
            .to_string(),
    )
}

/// After `repos add`/`discover --add`: with live refresh on, turn on the
/// events journal in each newly added repo so it is followed without a manual
/// step. Never fails the add: a bd that is too old or a failed write is a
/// printed note, and the TUI's watcher retries the enable on its next launch.
fn enable_journal_for_added(
    bd: &impl BdClient,
    roster: &Config,
    added: &[PathBuf],
    out: &mut impl Write,
) -> Result<(), CliError> {
    if !roster.watch || added.is_empty() {
        return Ok(());
    }
    if let Err(reason) = events_gate(bd) {
        writeln!(
            out,
            "note: events journal not turned on: {}",
            sanitize(&reason)
        )?;
        return Ok(());
    }
    for repo in added {
        match bd.set_events_journal(repo, true) {
            Ok(()) => writeln!(
                out,
                "live refresh is on: turned on the events journal in {} (`hank repos unwatch` undoes it)",
                journal_config_file(repo)
            )?,
            Err(e) => writeln!(
                out,
                "note: couldn't turn on the events journal in {}: {}",
                sanitize(&repo.display().to_string()),
                sanitize(&e.to_string())
            )?,
        }
    }
    Ok(())
}

/// `hank repos watch|unwatch <path>` (or `--all` with `path` `None`): turn the
/// events journal on or off in roster repos, so live refresh follows them or
/// stops. This edits each repo's git-tracked `.beads/config.yaml` through bd,
/// so every write is announced first and read back after.
///
/// `unwatch` also marks the roster entry `unwatched`, which stops live refresh
/// from turning the journal back on; `watch` clears it. The roster is saved
/// before bd runs, so a running TUI, which re-reads it before turning a
/// journal on, already sees the opt-out. A path that is not on the roster is
/// refused.
pub fn run_repos_watch(
    bd: &impl BdClient,
    paths: &Paths,
    path: Option<&Path>,
    on: bool,
    out: &mut impl Write,
) -> Result<(), CliError> {
    let _roster_lock = lock_roster(paths)?;
    let mut roster = load_roster(paths)?;
    let selected: Vec<usize> = match path {
        Some(path) => {
            let canonical = store_path(path);
            let expanded = expand_tilde(path);
            let found: Vec<usize> = roster
                .repos
                .iter()
                .enumerate()
                .filter(|(_, r)| store_path(&r.path) == canonical || r.path == expanded)
                .map(|(index, _)| index)
                .collect();
            if found.is_empty() {
                return Err(CliError::Roster(format!(
                    "not in the roster: {} — add it with `hank repos add` first",
                    sanitize(&expanded.display().to_string())
                )));
            }
            found
        }
        None => (0..roster.repos.len()).collect(),
    };
    if selected.is_empty() {
        writeln!(
            out,
            "roster is empty; add repos with `hank repos add <path>`"
        )?;
        return Ok(());
    }
    if on {
        events_gate(bd).map_err(CliError::VersionGate)?;
    } else {
        version_gate(&bd.version()?).map_err(CliError::VersionGate)?;
    }

    let mut changed = false;
    for &index in &selected {
        let entry = &mut roster.repos[index];
        if entry.unwatched == on {
            entry.unwatched = !on;
            changed = true;
        }
    }
    if changed {
        save_roster(&roster, paths)?;
    }

    let state = if on { "on" } else { "off" };
    for &index in &selected {
        let repo = &roster.repos[index].path;
        writeln!(
            out,
            "turning the events journal {state} in {}",
            journal_config_file(repo)
        )?;
        bd.set_events_journal(repo, on)?;
        match bd.events_journal_enabled(repo) {
            Ok(now) if now == on => {}
            Ok(_) => writeln!(
                out,
                "warning: bd still reports the events journal {} in {}",
                if on { "off" } else { "on" },
                sanitize(&repo.display().to_string())
            )?,
            Err(e) => writeln!(
                out,
                "warning: couldn't read the events journal setting back: {}",
                sanitize(&e.to_string())
            )?,
        }
    }
    if on {
        writeln!(
            out,
            "live refresh (`hank --watch` or `watch = true`) follows {} repo(s) from their next refresh",
            selected.len()
        )?;
    } else {
        writeln!(
            out,
            "live refresh will leave {} repo(s) alone until `hank repos watch`",
            selected.len()
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bd::{BdErrorKind, Call, FakeBdClient, Issue};
    use crate::config::RepoEntry;
    use crate::refresh::HubLock;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Run a process-global-state test alone in a child test harness. A mutex
    /// around mutators cannot protect unrelated subprocess tests that inherit cwd
    /// or read HOME while the mutator's temporary directories are being removed.
    /// Returns true in the parent, where the calling test should return early.
    fn run_isolated(test_name: &str) -> bool {
        const CHILD_TEST: &str = "HANK_ISOLATED_TEST";
        let test_name = format!("cli::tests::{test_name}");
        if std::env::var(CHILD_TEST).as_deref() == Ok(test_name.as_str()) {
            return false;
        }
        let original_dir = std::env::current_dir().unwrap();
        let original_home = std::env::var_os("HOME");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test_name, "--nocapture", "--test-threads=1"])
            .env(CHILD_TEST, &test_name)
            .output()
            .expect("start isolated test harness");
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("1 passed;"),
            "isolated {test_name} failed or did not run:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert_eq!(std::env::current_dir().unwrap(), original_dir);
        assert_eq!(std::env::var_os("HOME"), original_home);
        true
    }

    fn version(v: &str, schema: i64) -> BdVersion {
        BdVersion {
            version: v.to_string(),
            schema_version: schema,
            build: None,
            commit: None,
            branch: None,
        }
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

    /// A repo dir under `base` with a seeded `.beads/metadata.json` prefix, so
    /// refresh/doctor can read a real prefix while bd itself stays faked.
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

    fn roster(paths: &[&Path]) -> Config {
        Config {
            watch: false,
            repos: paths
                .iter()
                .map(|p| RepoEntry::new(p.to_path_buf()))
                .collect(),
        }
    }

    fn row(repo_name: &str, id: &str, priority: i64, title: &str) -> Row {
        Row {
            issue: issue(id, priority, title),
            repo_id: None,
            repo_name: repo_name.to_string(),
            attribution_generation: None,
        }
    }

    #[test]
    fn format_row_matches_spec() {
        let r = row("ra", "ra-2hc", 1, "Ready task one");
        assert_eq!(format_row(&r), "[ra] P1 ra-2hc Ready task one");
    }

    #[test]
    fn format_row_neutralizes_terminal_control_chars() {
        // A hostile title: an OSC 52 clipboard-write escape plus a newline that
        // would otherwise forge a second row.
        let r = row("ra", "ra-2hc", 1, "pwn\u{1b}]52;c;aGk=\u{07}\nfake row");
        let line = format_row(&r);
        assert!(
            !line.contains('\u{1b}') && !line.contains('\n') && !line.contains('\u{07}'),
            "no raw control chars survive: {line:?}"
        );
        assert!(
            line.starts_with("[ra] P1 ra-2hc "),
            "the row prefix is intact: {line:?}"
        );
    }

    #[test]
    fn version_gate_accepts_supported() {
        assert!(version_gate(&version("1.1.0", 1)).is_ok());
        assert!(version_gate(&version("1.2.0", 1)).is_ok());
        assert!(version_gate(&version("2.0.0", 1)).is_ok());
    }

    #[test]
    fn version_gate_rejects_old_version() {
        let msg = version_gate(&version("1.0.0", 1)).expect_err("too old");
        assert!(msg.contains("1.1.0"), "names the requirement: {msg}");
        assert!(msg.contains("1.0.0"), "names what was found: {msg}");
    }

    #[test]
    fn version_gate_rejects_wrong_schema() {
        let msg = version_gate(&version("1.1.0", 2)).expect_err("wrong schema");
        assert!(
            msg.to_lowercase().contains("schema"),
            "message mentions schema: {msg}"
        );
    }

    #[test]
    fn version_gate_rejects_incomplete_version() {
        // Fail closed: an incomplete or non-numeric version must not be trusted
        // even though its numeric prefix would compare >= the minimum.
        for bad in ["1.1", "2", "1.x.0", "", "v1.1.0"] {
            assert!(
                version_gate(&version(bad, 1)).is_err(),
                "incomplete/non-numeric version {bad:?} must fail the gate"
            );
        }
    }

    #[test]
    fn snapshot_prints_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let bd = FakeBdClient::new().with_ready(vec![issue("ra-2hc", 1, "Ready task one")]);
        let mut out = Vec::new();
        let mut err = Vec::new();

        run_snapshot(
            &roster(&[&ra]),
            &bd,
            &paths,
            StatusFilter::Ready,
            false,
            &mut out,
            &mut err,
        )
        .expect("ok");

        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains("[ra] P1 ra-2hc Ready task one"),
            "human row present: {stdout:?}"
        );
    }

    #[test]
    fn snapshot_releases_hub_lock_before_writing_output() {
        struct LockCheckingWriter {
            hub: PathBuf,
            lock_was_available: bool,
        }

        impl Write for LockCheckingWriter {
            fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
                self.lock_was_available |= HubLock::try_acquire(&self.hub)
                    .expect("lock check")
                    .is_some();
                Ok(buffer.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let bd = FakeBdClient::new().with_ready(vec![issue("ra-2hc", 1, "Ready task one")]);
        let mut out = LockCheckingWriter {
            hub: hub_dir(&paths),
            lock_was_available: false,
        };
        let mut err = LockCheckingWriter {
            hub: hub_dir(&paths),
            lock_was_available: false,
        };
        let missing = tmp.path().join("missing-repo");

        run_snapshot(
            &roster(&[&ra, &missing]),
            &bd,
            &paths,
            StatusFilter::Ready,
            false,
            &mut out,
            &mut err,
        )
        .expect("ok");

        assert!(
            out.lock_was_available && err.lock_was_available,
            "snapshot output must not retain the completed refresh lock"
        );
    }

    #[test]
    fn snapshot_json_emits_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let bd = FakeBdClient::new().with_ready(vec![issue("ra-2hc", 1, "Ready task one")]);
        let mut out = Vec::new();
        let mut err = Vec::new();

        run_snapshot(
            &roster(&[&ra]),
            &bd,
            &paths,
            StatusFilter::Ready,
            true,
            &mut out,
            &mut err,
        )
        .expect("ok");

        // stdout must be clean JSON (no warning leaked in).
        let v: serde_json::Value =
            serde_json::from_slice(&out).expect("stdout parses as JSON snapshot");
        assert_eq!(
            v["rows"][0]["issue"]["id"].as_str(),
            Some("ra-2hc"),
            "serialized snapshot exposes the row's issue id: {v}"
        );
        assert!(v.get("fetched_at").is_some(), "fetch time serialized: {v}");
    }

    #[test]
    fn snapshot_status_prints_that_list() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let mut claimed = issue("ra-wip", 1, "Claimed task");
        claimed.status = "in_progress".into();
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-2hc", 1, "Ready task one")])
            .with_list_status("in_progress", vec![claimed]);

        let mut out = Vec::new();
        let mut err = Vec::new();
        run_snapshot(
            &roster(&[&ra]),
            &bd,
            &paths,
            StatusFilter::InProgress,
            false,
            &mut out,
            &mut err,
        )
        .expect("ok");
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("ra-wip"), "{text}");
        assert!(
            !text.contains("ra-2hc"),
            "the ready list is not printed: {text}"
        );

        let mut out = Vec::new();
        run_snapshot(
            &roster(&[&ra]),
            &bd,
            &paths,
            StatusFilter::InProgress,
            true,
            &mut out,
            &mut err,
        )
        .expect("ok");
        let v: serde_json::Value = serde_json::from_slice(&out).expect("JSON snapshot");
        assert_eq!(v["status"], "in_progress", "{v}");
        assert_eq!(v["rows"][0]["issue"]["id"], "ra-wip", "{v}");
    }

    #[test]
    fn snapshot_surfaces_per_repo_warnings_without_aborting() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        let bd = FakeBdClient::new()
            .with_ready(vec![issue("ra-2hc", 1, "Ready task one")])
            .with_export_err(
                rb.clone(),
                BdError {
                    command: "bd export".into(),
                    stderr: "disk full".into(),
                    kind: BdErrorKind::NonZeroExit { code: Some(1) },
                },
            );
        let mut out = Vec::new();
        let mut err = Vec::new();

        run_snapshot(
            &roster(&[&ra, &rb]),
            &bd,
            &paths,
            StatusFilter::Ready,
            false,
            &mut out,
            &mut err,
        )
        .expect("ok");

        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        assert!(
            stdout.contains("ra-2hc"),
            "healthy rows still printed: {stdout:?}"
        );
        assert!(
            stderr.contains("rb"),
            "the failed repo is warned about on err: {stderr:?}"
        );
    }

    #[test]
    fn snapshot_already_refreshing_declines_without_touching_the_hub() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        // Pre-hold the hub lock so refresh declines.
        let hub = hub_dir(&paths);
        fs::create_dir_all(&hub).unwrap();
        let _held = HubLock::try_acquire(&hub).unwrap().expect("acquired lock");

        let bd = FakeBdClient::new().with_ready(vec![issue("ra-2hc", 1, "Ready task one")]);
        let mut out = Vec::new();
        let mut err = Vec::new();

        let error = run_snapshot(
            &roster(&[&ra]),
            &bd,
            &paths,
            StatusFilter::Ready,
            false,
            &mut out,
            &mut err,
        )
        .expect_err("declines while another process owns the hub");
        assert!(
            matches!(error, CliError::Refresh(RefreshError::AlreadyRefreshing)),
            "{error:?}"
        );
        assert!(out.is_empty());
        assert_eq!(bd.calls(), vec![crate::bd::Call::Version]);
    }

    #[test]
    fn snapshot_holds_one_hub_lock_from_init_through_ready() {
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

        run_snapshot(
            &roster(&[&ra]),
            &bd,
            &paths,
            StatusFilter::Ready,
            false,
            &mut Vec::new(),
            &mut Vec::new(),
        )
        .unwrap();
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
    fn snapshot_version_gate_failure_is_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let bd = FakeBdClient::new().with_version(version("1.0.0", 1));
        let mut out = Vec::new();
        let mut err = Vec::new();

        let e = run_snapshot(
            &roster(&[&ra]),
            &bd,
            &paths,
            StatusFilter::Ready,
            false,
            &mut out,
            &mut err,
        )
        .expect_err("gate is fatal");
        assert!(matches!(e, CliError::VersionGate(_)), "got {e:?}");
        assert!(out.is_empty(), "no snapshot printed when the gate fails");
    }

    #[test]
    fn snapshot_sync_failure_is_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let bd = FakeBdClient::new().with_repo_sync_err(BdError {
            command: "bd repo sync".into(),
            stderr: "boom".into(),
            kind: BdErrorKind::NonZeroExit { code: Some(1) },
        });
        let mut out = Vec::new();
        let mut err = Vec::new();

        let e = run_snapshot(
            &roster(&[&ra]),
            &bd,
            &paths,
            StatusFilter::Ready,
            false,
            &mut out,
            &mut err,
        )
        .expect_err("sync failure is fatal");
        assert!(
            matches!(e, CliError::Refresh(RefreshError::Sync(_))),
            "got {e:?}"
        );
    }

    #[test]
    #[allow(non_snake_case)] // name mirrors the `MISSING` marker under test
    fn doctor_lists_missing_repo_as_MISSING() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let gone = tmp.path().join("gone");
        // Doctor loads the roster from the config file itself, so persist one.
        roster(&[&ra, &gone]).save(paths.config_file()).unwrap();
        let bd = FakeBdClient::new(); // default version 1.1.0 / schema 1
        let mut out = Vec::new();

        run_doctor(&bd, &paths, &mut out).expect("ok");

        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("1.1.0"), "bd version reported: {stdout}");
        assert!(
            stdout.contains(&paths.config_file().display().to_string()),
            "config path reported: {stdout}"
        );
        assert!(
            stdout.contains(&hub_dir(&paths).display().to_string()),
            "hub path reported: {stdout}"
        );
        assert!(
            stdout.contains("ra"),
            "existing repo prefix reported: {stdout}"
        );
        assert!(
            stdout.contains("MISSING"),
            "absent repo flagged MISSING: {stdout}"
        );
    }

    #[test]
    fn doctor_reports_journal_on_or_off_per_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        // `load_roster` stores canonical paths (`store_path`). On macOS a
        // tempfile under `/var` prints and is queried as `/private/var`, so
        // the fake's journal map and the line lookup must use that form too.
        let on = seed_repo(tmp.path(), "ron", "ron").canonicalize().unwrap();
        let off = seed_repo(tmp.path(), "roff", "roff")
            .canonicalize()
            .unwrap();
        let broken = seed_repo(tmp.path(), "rbad", "rbad")
            .canonicalize()
            .unwrap();
        roster(&[&on, &off, &broken])
            .save(paths.config_file())
            .unwrap();
        let bd = FakeBdClient::new()
            .with_events_journal(&on, true)
            .with_events_journal(&off, false)
            .with_events_journal_err(
                &broken,
                BdError {
                    command: "bd config get events-journal --json".into(),
                    stderr: "boom".into(),
                    kind: BdErrorKind::Parse,
                },
            );
        let mut out = Vec::new();

        run_doctor(&bd, &paths, &mut out).expect("ok");

        let stdout = String::from_utf8(out).unwrap();
        let line = |repo: &Path| {
            let shown = repo.display().to_string();
            stdout
                .lines()
                .find(|l| l.trim_start().starts_with(&format!("{shown}  ")))
                .unwrap_or_else(|| panic!("no roster line for {shown}: {stdout}"))
                .to_string()
        };
        assert!(line(&on).ends_with("journal: on"), "{stdout}");
        assert!(line(&off).ends_with("journal: off"), "{stdout}");
        assert!(
            line(&broken).ends_with("journal: off"),
            "an unreadable setting reads as off: {stdout}"
        );
    }

    #[test]
    fn doctor_reports_gate_status() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ok = FakeBdClient::new().with_version(version("1.1.0", 1));
        let bad = FakeBdClient::new().with_version(version("1.0.0", 1));

        // No config file present: doctor loads an empty roster and still runs.
        let mut out_ok = Vec::new();
        run_doctor(&ok, &paths, &mut out_ok).expect("ok");
        assert!(
            String::from_utf8(out_ok).unwrap().contains("gate: OK"),
            "supported bd shows gate: OK"
        );

        let mut out_bad = Vec::new();
        run_doctor(&bad, &paths, &mut out_bad).expect("ok");
        assert!(
            String::from_utf8(out_bad).unwrap().contains("gate: FAIL"),
            "old bd shows gate: FAIL"
        );
    }

    #[test]
    fn doctor_reports_malformed_config_without_failing() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        // A present-but-invalid config must be reported, not abort doctor.
        let config_file = paths.config_file();
        fs::create_dir_all(config_file.parent().unwrap()).unwrap();
        fs::write(config_file, "this is not = valid toml [[[").unwrap();
        let bd = FakeBdClient::new();
        let mut out = Vec::new();

        run_doctor(&bd, &paths, &mut out).expect("doctor still succeeds");

        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("1.1.0"), "version still reported: {stdout}");
        assert!(
            stdout.contains("roster: ERROR"),
            "malformed config surfaced as a reported line: {stdout}"
        );
    }

    #[test]
    fn load_roster_absent_is_empty_but_invalid_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        // No config file: a genuine first run yields an empty roster.
        assert_eq!(load_roster(&paths).unwrap(), Config::default());

        // Present but malformed: surfaced as an error, never silently empty.
        let config_file = paths.config_file();
        fs::create_dir_all(config_file.parent().unwrap()).unwrap();
        fs::write(config_file, "not = [valid").unwrap();
        assert!(load_roster(&paths).is_err(), "invalid config must error");
    }

    #[test]
    fn load_roster_absolutizes_relative_entries_at_the_config_boundary() {
        if run_isolated("load_roster_absolutizes_relative_entries_at_the_config_boundary") {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let config_dir = paths
            .config_file()
            .parent()
            .expect("config file has a parent");
        let repo = seed_repo(config_dir, "repo", "repo");
        let launch_dir = tmp.path().join("elsewhere");
        fs::create_dir_all(&launch_dir).unwrap();
        Config {
            watch: false,
            repos: vec![RepoEntry::new(PathBuf::from("repo"))],
        }
        .save(paths.config_file())
        .unwrap();

        let previous_dir = std::env::current_dir().unwrap();
        std::env::set_current_dir(launch_dir).unwrap();
        let loaded = load_roster(&paths);
        std::env::set_current_dir(previous_dir).unwrap();

        assert_eq!(
            loaded.unwrap().repos[0].path,
            fs::canonicalize(repo).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_roster_dangling_symlink_errors_not_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let config_file = paths.config_file();
        fs::create_dir_all(config_file.parent().unwrap()).unwrap();
        // A config symlink to a nonexistent target: `Path::exists()` is false, but
        // it is not a first run — the misconfiguration must surface, not be masked.
        std::os::unix::fs::symlink(tmp.path().join("nowhere.toml"), config_file).unwrap();
        assert!(!config_file.exists(), "precondition: dangling symlink");

        assert!(
            load_roster(&paths).is_err(),
            "a dangling config symlink must error, not read as empty"
        );
    }

    #[test]
    fn reset_removes_hub_and_reports() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let hub = hub_dir(&paths);
        fs::create_dir_all(hub.join(".beads")).unwrap();
        fs::write(hub.join(".beads").join("marker"), "x").unwrap();
        let mut out = Vec::new();

        run_reset(&paths, &mut out).expect("ok");

        assert!(!hub.exists(), "hub dir removed");
        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains(&hub.display().to_string()),
            "reset reports the removed path: {stdout}"
        );
    }

    #[test]
    fn reset_clears_the_snapshot_cache() {
        // A launch right after `hank reset` must not paint rows from the
        // just-discarded hub, so reset clears the cache alongside it.
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let hub = hub_dir(&paths);
        fs::create_dir_all(&hub).unwrap();
        crate::cache::save(
            paths.cache_file(),
            &crate::snapshot::Snapshot {
                rows: Vec::new(),
                fetched_at: SystemTime::now(),
                status: crate::snapshot::StatusFilter::Ready,
            },
            &Config::default(),
        )
        .expect("seed cache");
        let saved = crate::app::UiState {
            repository: crate::app::RepoFilter::Only("repo-a".into()),
            status: StatusFilter::InProgress,
        };
        crate::ui_state::save(paths.ui_state_file(), &saved).expect("seed UI state");
        let mut out = Vec::new();

        run_reset(&paths, &mut out).expect("ok");

        assert!(
            !paths.cache_file().exists(),
            "reset removes the snapshot cache along with the hub"
        );
        assert_eq!(
            crate::ui_state::load(paths.ui_state_file()),
            saved,
            "reset preserves the user's repository view and status"
        );
    }

    #[cfg(unix)]
    #[test]
    fn reset_reports_removed_for_dangling_hub_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let hub = hub_dir(&paths);
        fs::create_dir_all(hub.parent().unwrap()).unwrap();
        // A dangling symlink: `exists()` is false, but reset removes it, so the
        // report must say "removed", not "nothing to remove".
        std::os::unix::fs::symlink(tmp.path().join("nowhere"), &hub).unwrap();
        let mut out = Vec::new();

        run_reset(&paths, &mut out).expect("ok");

        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains("removed") && !stdout.contains("nothing to remove"),
            "a removed dangling symlink is reported as removed: {stdout}"
        );
        assert!(
            fs::symlink_metadata(&hub).is_err(),
            "the dangling symlink was actually removed"
        );
    }

    /// Load the persisted roster back from disk to assert on what was saved.
    fn reload(paths: &Paths) -> Config {
        Config::load(paths.config_file()).unwrap()
    }

    #[test]
    fn roster_mutations_wait_for_the_lock_and_reload_the_latest_config() {
        use fs2::FileExt;
        use std::sync::mpsc;
        use std::time::Duration;

        for command in ["add", "remove", "discover", "watch", "unwatch"] {
            let tmp = tempfile::tempdir().unwrap();
            let paths = Paths::with_base(tmp.path());
            let root = tmp.path().join("sources");
            let ra = seed_repo(&root, "ra", "ra").canonicalize().unwrap();
            let concurrent = seed_repo(tmp.path(), "concurrent", "concurrent")
                .canonicalize()
                .unwrap();
            let mut initial = Config::default();
            if !matches!(command, "add" | "discover") {
                initial.repos.push(RepoEntry::new(ra.clone()));
                initial.repos[0].unwatched = command == "watch";
            }
            initial.save(paths.config_file()).unwrap();

            // Model another process holding the roster transaction open. Its
            // later save must be observed by the waiting CLI command.
            let held = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(paths.config_file().with_file_name(".config.toml.lock"))
                .unwrap();
            held.lock_exclusive().unwrap();
            let (started_tx, started_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let worker_paths = paths.clone();
            let worker_ra = ra.clone();
            let worker = std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                let bd = events_bd();
                let mut out = Vec::new();
                let result = match command {
                    "add" => run_repos_add(&bd, &worker_paths, &worker_ra, &mut out),
                    "remove" => run_repos_remove(&bd, &worker_paths, &worker_ra, &mut out),
                    "discover" => run_repos_discover(&bd, &worker_paths, &root, true, &mut out),
                    _ => run_repos_watch(
                        &bd,
                        &worker_paths,
                        Some(&worker_ra),
                        command == "watch",
                        &mut out,
                    ),
                };
                done_tx.send(result).unwrap();
            });
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(
                matches!(
                    done_rx.recv_timeout(Duration::from_millis(100)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ),
                "{command} must wait until the previous roster transaction ends"
            );
            initial.repos.push(RepoEntry::new(concurrent.clone()));
            initial.watch = true;
            initial.save(paths.config_file()).unwrap();
            drop(held);

            done_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap();
            worker.join().unwrap();
            let saved = reload(&paths);
            assert!(
                saved.watch,
                "{command} preserves a concurrent settings change"
            );
            assert!(
                saved.repos.iter().any(|entry| entry.path == concurrent),
                "{command} preserves the concurrent addition: {saved:?}"
            );
            let target = saved.repos.iter().find(|entry| entry.path == ra);
            match command {
                "remove" => assert!(target.is_none()),
                "watch" | "unwatch" => assert_eq!(target.unwrap().unwatched, command == "unwatch"),
                _ => assert!(target.is_some()),
            }
        }
    }

    #[test]
    fn add_appends_and_dedupes() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let mut out = Vec::new();

        run_repos_add(&FakeBdClient::new(), &paths, &ra, &mut out).expect("add ok");
        assert_eq!(reload(&paths).repos.len(), 1, "one entry after first add");
        assert!(
            String::from_utf8(out).unwrap().contains("added"),
            "first add reports success"
        );

        // Adding the same path again must not duplicate it.
        let mut out2 = Vec::new();
        run_repos_add(&FakeBdClient::new(), &paths, &ra, &mut out2).expect("second add ok");
        assert_eq!(
            reload(&paths).repos.len(),
            1,
            "duplicate add does not grow the roster"
        );
        assert!(
            String::from_utf8(out2)
                .unwrap()
                .contains("already in the roster"),
            "duplicate add is reported, not silent"
        );
    }

    #[test]
    fn add_rejects_dir_without_beads() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let plain = tmp.path().join("not-a-repo");
        fs::create_dir_all(&plain).unwrap();
        let mut out = Vec::new();

        let e = run_repos_add(&FakeBdClient::new(), &paths, &plain, &mut out)
            .expect_err("rejects non-repo");
        let msg = match &e {
            CliError::Roster(m) => m.clone(),
            other => panic!("expected Roster error, got {other:?}"),
        };
        assert!(
            msg.contains(&plain.display().to_string()),
            "error names the offending path: {msg}"
        );
        assert!(msg.contains("bd init"), "error hints at `bd init`: {msg}");
        // A rejected add writes no config.
        assert!(
            std::fs::symlink_metadata(paths.config_file()).is_err(),
            "rejected add persists nothing"
        );
    }

    #[test]
    fn remove_by_path() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        run_repos_add(&FakeBdClient::new(), &paths, &ra, &mut Vec::new()).unwrap();
        run_repos_add(&FakeBdClient::new(), &paths, &rb, &mut Vec::new()).unwrap();

        let mut out = Vec::new();
        run_repos_remove(&FakeBdClient::new(), &paths, &ra, &mut out).expect("remove ok");

        let remaining = reload(&paths);
        assert_eq!(remaining.repos.len(), 1, "one entry left");
        assert!(
            remaining.repos[0].path.ends_with("rb"),
            "the untouched repo remains: {:?}",
            remaining.repos
        );
        assert!(
            String::from_utf8(out).unwrap().contains("removed"),
            "removal is reported"
        );
    }

    /// Seed an initialized hub (as `bd init` + `bd repo add` leave it) tracking
    /// `additional`, stored verbatim.
    fn seed_hub(paths: &Paths, additional: &[&Path]) -> PathBuf {
        let hub = hub_dir(paths);
        let beads = hub.join(".beads");
        fs::create_dir_all(beads.join("embeddeddolt")).unwrap();
        let mut yaml = String::from("repos:\n  primary: \".\"\n  additional:\n");
        for p in additional {
            yaml.push_str(&format!("    - \"{}\"\n", p.display()));
        }
        fs::write(beads.join("config.yaml"), yaml).unwrap();
        hub
    }

    #[test]
    fn remove_prunes_the_repo_from_the_hub() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        run_repos_add(&FakeBdClient::new(), &paths, &ra, &mut Vec::new()).unwrap();
        run_repos_add(&FakeBdClient::new(), &paths, &rb, &mut Vec::new()).unwrap();
        let (ra, rb) = (ra.canonicalize().unwrap(), rb.canonicalize().unwrap());
        let hub = seed_hub(&paths, &[&ra, &rb]);
        fs::create_dir_all(paths.cache_file().parent().unwrap()).unwrap();
        fs::write(paths.cache_file(), "{}").unwrap();
        let bd = FakeBdClient::new();

        let mut out = Vec::new();
        run_repos_remove(&bd, &paths, &ra, &mut out).expect("remove ok");

        assert_eq!(bd.calls(), vec![Call::Version, Call::RepoRemove(hub, ra)]);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("dropped"), "the prune is reported: {out}");
        assert!(!out.contains("hank reset"), "no reset hint: {out}");
        assert!(!paths.cache_file().exists(), "stale snapshot cache cleared");
    }

    #[test]
    fn remove_skips_the_hub_when_it_was_never_built() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        run_repos_add(&FakeBdClient::new(), &paths, &ra, &mut Vec::new()).unwrap();
        let bd = FakeBdClient::new();

        run_repos_remove(&bd, &paths, &ra, &mut Vec::new()).expect("remove ok");

        assert!(bd.calls().is_empty(), "no bd call: {:?}", bd.calls());
    }

    #[test]
    fn remove_untracked_repo_when_hub_lock_cannot_be_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "ra", "ra");
        let bd = FakeBdClient::new();
        run_repos_add(&bd, &paths, &repo, &mut std::io::sink()).unwrap();
        // A directory at the lock path reliably prevents opening the sidecar,
        // including when the tests run with elevated filesystem permissions.
        fs::create_dir_all(paths.data_dir().join(".hank.lock")).unwrap();

        run_repos_remove(&bd, &paths, &repo, &mut std::io::sink()).unwrap();

        assert!(reload(&paths).repos.is_empty());
        assert!(bd.calls().is_empty());
    }

    #[test]
    fn remove_rerun_finishes_a_prune_after_the_roster_entry_is_gone() {
        // A first remove dropped the roster entry but could not prune (e.g. the hub
        // was locked); re-running must still drop the repo from the hub.
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra").canonicalize().unwrap();
        let hub = seed_hub(&paths, &[&ra]);
        let bd = FakeBdClient::new();

        let mut out = Vec::new();
        run_repos_remove(&bd, &paths, &ra, &mut out).expect("remove ok");

        assert_eq!(bd.calls(), vec![Call::Version, Call::RepoRemove(hub, ra)]);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("not in the roster"), "{out}");
        assert!(out.contains("dropped"), "{out}");
    }

    #[test]
    fn remove_defers_the_prune_while_another_hank_holds_the_hub_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        run_repos_add(&FakeBdClient::new(), &paths, &ra, &mut Vec::new()).unwrap();
        let hub = seed_hub(&paths, &[&ra.canonicalize().unwrap()]);
        let _held = HubLock::try_acquire(&hub).unwrap().expect("lock free");
        let bd = FakeBdClient::new();

        let mut out = Vec::new();
        run_repos_remove(&bd, &paths, &ra, &mut out).expect("a busy hub is not fatal");

        assert!(
            !bd.calls().iter().any(|c| matches!(c, Call::RepoRemove(..))),
            "hub untouched: {:?}",
            bd.calls()
        );
        assert!(reload(&paths).repos.is_empty(), "roster still updated");
        assert!(
            String::from_utf8(out).unwrap().contains("re-run"),
            "says how to finish the prune"
        );
    }

    #[test]
    fn remove_gates_bd_before_changing_anything() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        run_repos_add(&FakeBdClient::new(), &paths, &ra, &mut Vec::new()).unwrap();
        seed_hub(&paths, &[&ra.canonicalize().unwrap()]);
        let hub = hub_dir(&paths);
        let bd = FakeBdClient::new()
            .with_version(version("1.0.0", 1))
            .with_call_hook(move |call| {
                if matches!(call, Call::Version) {
                    assert!(HubLock::try_acquire(&hub).unwrap().is_none());
                }
            });

        let result = run_repos_remove(&bd, &paths, &ra, &mut Vec::new());

        assert!(
            matches!(result, Err(CliError::VersionGate(_))),
            "{result:?}"
        );
        assert_eq!(bd.calls(), vec![Call::Version], "no hub mutation");
        assert_eq!(reload(&paths).repos.len(), 1, "roster unchanged");
    }

    #[test]
    fn remove_surfaces_a_failed_prune() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        run_repos_add(&FakeBdClient::new(), &paths, &ra, &mut Vec::new()).unwrap();
        seed_hub(&paths, &[&ra.canonicalize().unwrap()]);
        let bd = FakeBdClient::new().with_repo_remove_err(BdError {
            command: "bd repo remove".into(),
            stderr: "boom".into(),
            kind: BdErrorKind::NonZeroExit { code: Some(1) },
        });

        let result = run_repos_remove(&bd, &paths, &ra, &mut Vec::new());

        assert!(matches!(result, Err(CliError::Hub(_))), "{result:?}");
    }

    #[test]
    fn remove_missing_is_friendly() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ghost = tmp.path().join("never-added");
        let mut out = Vec::new();

        run_repos_remove(&FakeBdClient::new(), &paths, &ghost, &mut out)
            .expect("missing remove is not fatal");
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("not in the roster"),
            "removing an absent entry is reported, not an error"
        );
    }

    #[test]
    fn list_prints_roster() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());

        // Empty roster: the hint, not a bare blank.
        let mut empty = Vec::new();
        run_repos_list(&paths, &mut empty).expect("list ok");
        assert!(
            String::from_utf8(empty)
                .unwrap()
                .contains("roster is empty"),
            "empty roster prints a guiding hint"
        );

        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        run_repos_add(&FakeBdClient::new(), &paths, &ra, &mut Vec::new()).unwrap();
        run_repos_add(&FakeBdClient::new(), &paths, &rb, &mut Vec::new()).unwrap();

        let mut out = Vec::new();
        run_repos_list(&paths, &mut out).expect("list ok");
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("roster (2 repos)"), "count shown: {stdout}");
        assert!(
            stdout.contains(&ra.canonicalize().unwrap().display().to_string())
                && stdout.contains(&rb.canonicalize().unwrap().display().to_string()),
            "both roster paths listed: {stdout}"
        );
    }

    /// A discovery tree: `<root>/{x/.beads, y/.beads, z}` — z has no `.beads`.
    fn discovery_tree(base: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let root = base.join("scan-root");
        let x = seed_repo(&root, "x", "x");
        let y = seed_repo(&root, "y", "y");
        fs::create_dir_all(root.join("z")).unwrap();
        (root, x, y)
    }

    #[test]
    fn discover_finds_beads_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let (root, x, y) = discovery_tree(tmp.path());
        let mut out = Vec::new();

        run_repos_discover(&FakeBdClient::new(), &paths, &root, false, &mut out)
            .expect("discover ok");

        let stdout = String::from_utf8(out).unwrap();
        assert!(
            stdout.contains(&x.canonicalize().unwrap().display().to_string()),
            "finds x: {stdout}"
        );
        assert!(
            stdout.contains(&y.canonicalize().unwrap().display().to_string()),
            "finds y: {stdout}"
        );
        assert!(
            !stdout.contains("/z\n") && !stdout.ends_with("/z"),
            "skips z: {stdout}"
        );
        // Default discover is preview-only: nothing persisted.
        assert!(
            std::fs::symlink_metadata(paths.config_file()).is_err(),
            "discover without --add mutates nothing"
        );
        assert!(
            !paths.config_file().parent().unwrap().exists(),
            "a discovery preview creates no config directory or lock"
        );
    }

    #[test]
    fn discover_skips_already_added() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let (root, x, y) = discovery_tree(tmp.path());
        run_repos_add(&FakeBdClient::new(), &paths, &x, &mut Vec::new()).unwrap();

        let mut out = Vec::new();
        run_repos_discover(&FakeBdClient::new(), &paths, &root, false, &mut out)
            .expect("discover ok");

        let stdout = String::from_utf8(out).unwrap();
        assert!(
            !stdout.contains(&x.canonicalize().unwrap().display().to_string()),
            "an already-rostered repo is not re-offered: {stdout}"
        );
        assert!(
            stdout.contains(&y.canonicalize().unwrap().display().to_string()),
            "the new repo is still offered: {stdout}"
        );
    }

    #[test]
    fn discover_add_persists() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let (root, x, y) = discovery_tree(tmp.path());
        let mut out = Vec::new();

        run_repos_discover(&FakeBdClient::new(), &paths, &root, true, &mut out)
            .expect("discover --add ok");

        let saved: Vec<PathBuf> = reload(&paths).repos.into_iter().map(|r| r.path).collect();
        assert!(
            saved.contains(&x.canonicalize().unwrap())
                && saved.contains(&y.canonicalize().unwrap()),
            "both discovered repos persisted (canonical): {saved:?}"
        );
        assert!(
            String::from_utf8(out).unwrap().contains("added"),
            "add mode reports what it added"
        );
    }

    #[test]
    fn remove_after_repo_deleted_still_matches() {
        if run_isolated("remove_after_repo_deleted_still_matches") {
            return;
        }
        // The remove-after-deletion case: add a repo (stored canonical), delete it
        // from disk, then remove it by its original relative spelling from the parent.
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let repo = seed_repo(tmp.path(), "doomed", "dm");
        run_repos_add(&FakeBdClient::new(), &paths, &repo, &mut Vec::new()).unwrap();
        fs::remove_dir_all(&repo).unwrap();

        // Remove by a relative path resolved from the parent dir (repo is gone).
        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();
        let mut out = Vec::new();
        let result = run_repos_remove(&FakeBdClient::new(), &paths, Path::new("doomed"), &mut out);
        std::env::set_current_dir(prev).unwrap();
        result.expect("remove ok");

        assert!(
            reload(&paths).repos.is_empty(),
            "the stale entry was removed"
        );
        assert!(
            String::from_utf8(out).unwrap().contains("removed"),
            "deleted repo removed by its original relative spelling"
        );
    }

    #[test]
    fn add_dedupes_against_relative_hand_edited_entry() {
        if run_isolated("add_dedupes_against_relative_hand_edited_entry") {
            return;
        }
        // A config a user hand-edited to hold a relative entry: adding the same repo
        // by its canonical absolute path must dedupe against it, not duplicate.
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let config_dir = paths
            .config_file()
            .parent()
            .expect("config file has a parent");
        let repo = seed_repo(config_dir, "r", "r");
        let launch_dir = tmp.path().join("elsewhere");
        fs::create_dir_all(&launch_dir).unwrap();
        // Persist a roster whose entry is relative to the config directory.
        Config {
            watch: false,
            repos: vec![RepoEntry::new(PathBuf::from("r"))],
        }
        .save(paths.config_file())
        .unwrap();

        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(launch_dir).unwrap();
        let mut out = Vec::new();
        // Add by the canonical absolute path.
        let result = run_repos_add(
            &FakeBdClient::new(),
            &paths,
            &repo.canonicalize().unwrap(),
            &mut out,
        );
        std::env::set_current_dir(prev).unwrap();
        result.expect("add ok");

        assert_eq!(
            reload(&paths).repos.len(),
            1,
            "aliased hand-edited entry is deduped, not duplicated"
        );
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("already in the roster"),
            "the pre-existing aliased entry is recognized"
        );
    }

    #[test]
    fn discover_skips_relative_hand_edited_entry() {
        if run_isolated("discover_skips_relative_hand_edited_entry") {
            return;
        }
        // discover must also normalize stored entries: an already-added repo spelled
        // relatively in the config should not be re-offered.
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let (root, x, _y) = discovery_tree(tmp.path());
        // Hand-edited roster: x stored relative to the config directory, which
        // is one level below the injected base.
        let rel_x = PathBuf::from("..").join(x.strip_prefix(tmp.path()).expect("x is under base"));
        Config {
            watch: false,
            repos: vec![RepoEntry::new(rel_x)],
        }
        .save(paths.config_file())
        .unwrap();

        let prev = std::env::current_dir().unwrap();
        std::env::set_current_dir(tmp.path()).unwrap();
        let mut out = Vec::new();
        let result = run_repos_discover(&FakeBdClient::new(), &paths, &root, false, &mut out);
        std::env::set_current_dir(prev).unwrap();
        result.expect("discover ok");

        assert!(
            !String::from_utf8(out)
                .unwrap()
                .contains(&x.canonicalize().unwrap().display().to_string()),
            "an already-rostered repo (relative spelling) is not re-offered"
        );
    }

    #[test]
    fn add_expands_tilde_and_canonicalizes() {
        if run_isolated("add_expands_tilde_and_canonicalizes") {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        // Point HOME at a tempdir holding a seeded repo, then add it via `~/r`.
        let home = tmp.path().join("home");
        let r = seed_repo(&home, "r", "r");
        let prev = std::env::var_os("HOME");
        // SAFETY: this child harness runs only this test; HOME is restored below.
        unsafe { std::env::set_var("HOME", &home) };
        let mut out = Vec::new();
        let result = run_repos_add(&FakeBdClient::new(), &paths, Path::new("~/r"), &mut out);
        match prev {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        result.expect("tilde add ok");

        let stored = &reload(&paths).repos[0].path;
        assert!(stored.is_absolute(), "stored path is absolute: {stored:?}");
        assert!(
            !stored.to_string_lossy().contains('~'),
            "tilde expanded, not stored literally: {stored:?}"
        );
        assert_eq!(
            stored,
            &r.canonicalize().unwrap(),
            "stored path is the canonical repo path"
        );
    }

    #[test]
    fn snapshot_warnings_are_sanitized() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        // A roster path carrying terminal-control bytes: it does not exist, so
        // ensure_hub emits a "does not exist" warning that echoes the raw path.
        let hostile = tmp.path().join("evil\u{1b}]52;c;x\u{07}\nforged");
        let bd = FakeBdClient::new().with_ready(vec![issue("ra-2hc", 1, "t")]);
        let mut out = Vec::new();
        let mut err = Vec::new();

        run_snapshot(
            &roster(&[&hostile]),
            &bd,
            &paths,
            StatusFilter::Ready,
            false,
            &mut out,
            &mut err,
        )
        .expect("ok");

        let stderr = String::from_utf8(err).unwrap();
        assert!(
            !stderr.contains('\u{1b}') && !stderr.contains('\u{07}'),
            "warning output carries no raw terminal-control bytes: {stderr:?}"
        );
    }

    /// A bd new enough for the events journal.
    fn events_bd() -> FakeBdClient {
        FakeBdClient::new().with_version(version("1.3.0", 1))
    }

    fn journal_writes(bd: &FakeBdClient) -> Vec<(PathBuf, bool)> {
        bd.calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::SetEventsJournal(repo, on) => Some((repo, on)),
                _ => None,
            })
            .collect()
    }

    fn save_watch_roster(paths: &Paths, repos: &[&Path], watch: bool) {
        let mut config = roster(repos);
        config.watch = watch;
        config.save(paths.config_file()).unwrap();
    }

    #[test]
    fn repos_watch_turns_the_journal_on_and_names_the_file_it_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra").canonicalize().unwrap();
        let mut config = roster(&[&ra]);
        config.repos[0].unwatched = true;
        config.save(paths.config_file()).unwrap();
        let bd = events_bd();
        let mut out = Vec::new();

        run_repos_watch(&bd, &paths, Some(ra.as_path()), true, &mut out).expect("watch ok");

        assert_eq!(journal_writes(&bd), [(ra.clone(), true)]);
        assert!(
            !reload(&paths).repos[0].unwatched,
            "watch clears the opt-out"
        );
        let stdout = String::from_utf8(out).unwrap();
        let file = ra.join(".beads").join("config.yaml");
        assert!(
            stdout.contains(&format!(
                "turning the events journal on in {}",
                file.display()
            )),
            "{stdout}"
        );
        assert!(
            !stdout.contains("warning"),
            "the setting read back on: {stdout}"
        );
    }

    #[test]
    fn repos_unwatch_turns_the_journal_off_and_records_the_opt_out() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra").canonicalize().unwrap();
        let rb = seed_repo(tmp.path(), "rb", "rb").canonicalize().unwrap();
        save_watch_roster(&paths, &[&ra, &rb], true);
        let bd = events_bd().with_events_journal(&ra, true);

        run_repos_watch(&bd, &paths, Some(ra.as_path()), false, &mut Vec::new())
            .expect("unwatch ok");

        assert_eq!(journal_writes(&bd), [(ra.clone(), false)]);
        let saved = reload(&paths);
        assert!(saved.repos[0].unwatched, "{saved:?}");
        assert!(!saved.repos[1].unwatched, "only the named repo opts out");
    }

    #[test]
    fn repos_watch_refuses_a_path_not_on_the_roster() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let stranger = seed_repo(tmp.path(), "stranger", "st");
        save_watch_roster(&paths, &[&ra], true);
        let bd = events_bd();

        let error = run_repos_watch(&bd, &paths, Some(stranger.as_path()), true, &mut Vec::new())
            .expect_err("refused");

        assert!(
            matches!(&error, CliError::Roster(msg) if msg.contains("not in the roster")),
            "{error}"
        );
        assert!(
            journal_writes(&bd).is_empty(),
            "bd never touched the stranger"
        );
    }

    #[test]
    fn repos_watch_all_covers_every_roster_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra").canonicalize().unwrap();
        let rb = seed_repo(tmp.path(), "rb", "rb").canonicalize().unwrap();
        save_watch_roster(&paths, &[&ra, &rb], false);
        let bd = events_bd();

        run_repos_watch(&bd, &paths, None, true, &mut Vec::new()).expect("watch --all ok");

        assert_eq!(journal_writes(&bd), [(ra, true), (rb, true)]);
    }

    #[test]
    fn repos_watch_needs_a_bd_with_the_events_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        save_watch_roster(&paths, &[&ra], true);
        let bd = FakeBdClient::new().with_version(version("1.2.0", 1));

        let error = run_repos_watch(&bd, &paths, Some(ra.as_path()), true, &mut Vec::new())
            .expect_err("gated");

        assert!(
            matches!(&error, CliError::VersionGate(msg) if msg.contains("1.3.0")),
            "{error}"
        );
        assert!(journal_writes(&bd).is_empty());
    }

    #[test]
    fn repos_watch_fails_when_bd_cannot_write_the_setting() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra").canonicalize().unwrap();
        save_watch_roster(&paths, &[&ra], true);
        let bd = events_bd().with_set_events_journal_err(BdError {
            command: "bd config set events-journal true".into(),
            stderr: "read-only".into(),
            kind: BdErrorKind::NonZeroExit { code: Some(1) },
        });

        let error = run_repos_watch(&bd, &paths, Some(ra.as_path()), true, &mut Vec::new())
            .expect_err("a failed write fails the command");

        assert!(matches!(error, CliError::Bd(_)), "{error}");
    }

    #[test]
    fn repos_add_turns_the_journal_on_only_with_live_refresh_on() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");

        let bd = events_bd();
        run_repos_add(&bd, &paths, &ra, &mut Vec::new()).unwrap();
        assert!(journal_writes(&bd).is_empty(), "watch off: hands off");

        let mut config = reload(&paths);
        config.watch = true;
        config.save(paths.config_file()).unwrap();
        let mut out = Vec::new();
        run_repos_add(&bd, &paths, &rb, &mut out).unwrap();

        let rb = rb.canonicalize().unwrap();
        assert_eq!(journal_writes(&bd), [(rb.clone(), true)]);
        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("turned on the events journal"), "{stdout}");
        assert!(
            stdout.contains(&rb.join(".beads").join("config.yaml").display().to_string()),
            "{stdout}"
        );
    }

    #[test]
    fn repos_add_with_live_refresh_never_fails_on_the_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra");
        let rb = seed_repo(tmp.path(), "rb", "rb");
        Config {
            repos: Vec::new(),
            watch: true,
        }
        .save(paths.config_file())
        .unwrap();

        let old_bd = FakeBdClient::new().with_version(version("1.2.0", 1));
        let mut out = Vec::new();
        run_repos_add(&old_bd, &paths, &ra, &mut out).expect("old bd: still added");
        assert!(journal_writes(&old_bd).is_empty());
        assert!(String::from_utf8(out).unwrap().contains("note:"));

        let failing = events_bd().with_set_events_journal_err(BdError {
            command: "bd config set events-journal true".into(),
            stderr: "boom".into(),
            kind: BdErrorKind::NonZeroExit { code: Some(1) },
        });
        let mut out = Vec::new();
        run_repos_add(&failing, &paths, &rb, &mut out).expect("failed write: still added");
        assert!(String::from_utf8(out).unwrap().contains("note:"));
        assert_eq!(reload(&paths).repos.len(), 2);
    }

    #[test]
    fn discover_add_turns_the_journal_on_for_each_new_repo_with_live_refresh_on() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let (root, x, y) = discovery_tree(tmp.path());
        Config {
            repos: Vec::new(),
            watch: true,
        }
        .save(paths.config_file())
        .unwrap();
        let bd = events_bd();

        run_repos_discover(&bd, &paths, &root, true, &mut Vec::new()).expect("discover --add");

        let mut written: Vec<PathBuf> = journal_writes(&bd).into_iter().map(|(p, _)| p).collect();
        written.sort();
        assert_eq!(
            written,
            [x.canonicalize().unwrap(), y.canonicalize().unwrap()]
        );
    }

    #[test]
    fn doctor_marks_unwatched_repos() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_base(tmp.path());
        let ra = seed_repo(tmp.path(), "ra", "ra").canonicalize().unwrap();
        let mut config = roster(&[&ra]);
        config.repos[0].unwatched = true;
        config.save(paths.config_file()).unwrap();
        let mut out = Vec::new();

        run_doctor(&FakeBdClient::new(), &paths, &mut out).expect("ok");

        let stdout = String::from_utf8(out).unwrap();
        assert!(stdout.contains("journal: off (unwatched)"), "{stdout}");
    }
}
