//! Lightweight PVR: records scheduled EPG programs in the background.
//!
//! A tokio task (started from the app setup hook) wakes up when something is
//! due, at least every 30 seconds (5 while something records), starts an ffmpeg `-c copy` capture for
//! every due recording and reaps finished ones. Programmes rarely keep to the
//! minute, so a recording starts a little early and ends a little late (see
//! [`padded_window`]). Child process handles are kept in a module-level map
//! so an active recording can be cancelled from a tauri command.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

use anyhow::{Context, Result, anyhow};
use chrono::Local;
use serde_json::json;
use tauri::{AppHandle, Emitter};
use tauri_plugin_notification::NotificationExt;

use crate::{
    log::log,
    native_strings::text,
    recording_files::{self, Output, reason},
    settings::{get_default_record_path, get_settings},
    sql,
    types::{Channel, ScheduledRecording},
    utils::{get_bin, sanitize},
};

pub const STATUS_PENDING: u8 = 0;
pub const STATUS_RECORDING: u8 = 1;
pub const STATUS_DONE: u8 = 2;
pub const STATUS_FAILED: u8 = 3;

const FFMPEG_BIN_NAME: &str = "ffmpeg";
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;
const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// While something records: what a dropped stream costs until it is noticed
/// is missing in the recording.
const RECORDING_INTERVAL: Duration = Duration::from_secs(5);
/// If ffmpeg exits on its own more than this many seconds before the scheduled
/// end, the recording is considered failed instead of done (stream died,
/// wrong URL, ...). Within the tolerance it is just `-t` finishing early.
const EARLY_EXIT_TOLERANCE_SECS: i64 = 60;

/// A capture whose stream dropped is started again this often at most (every
/// two minutes in the end, so for about two hours).
const MAX_RESTARTS: u32 = 60;
/// A capture whose file does not grow for this long has lost its stream, even
/// though ffmpeg still waits for it.
const STALL_SECS: i64 = 45;
/// Missing more than this of a programme makes a recording incomplete.
const INCOMPLETE_SECS: i64 = 30;
/// Missed recordings are reported this long after the start at the earliest:
/// the frontend sends the translated texts first.
const MISSED_DELAY: Duration = Duration::from_secs(15);
/// The computer does not go to standby while a recording is due within this
/// time. For later ones it is woken up.
const STAY_AWAKE_SECS: i64 = 2 * 3600;
/// The computer wakes up this long before a recording starts.
const WAKE_EARLY_SECS: i64 = 90;
/// Longest possible lead of a recording (see `settings`).
const MAX_LEAD_SECS: i64 = 3600;
/// How long no recording starts after an update was prepared. If the update
/// fails and the app stays open, they go on after that.
const UPDATE_HOLD_SECS: i64 = 180;

struct ActiveRecording {
    child: Child,
    /// When the capture ends, the time after the programme included.
    end_timestamp: i64,
    /// The file ffmpeg writes, so the recordings view can tell it is not
    /// finished yet (and refuse to delete it).
    output: PathBuf,
    source_id: Option<i64>,
    recording: ScheduledRecording,
    /// Starts after the stream dropped so far.
    restarts: u32,
    /// Seconds of the programme missing so far.
    lost: i64,
    /// An earlier file of this recording holds something.
    recorded: bool,
    /// Why something is missing so far.
    reason: Option<&'static str>,
    /// What ffmpeg says about problems.
    messages: Output,
    /// Size of the file, and when it last grew.
    size: u64,
    grown_at: i64,
}

/// A capture waiting to start again after its stream dropped.
struct Retry {
    recording: ScheduledRecording,
    restarts: u32,
    at: i64,
    /// Seconds missing before this drop, and when the stream dropped.
    lost: i64,
    dropped_at: i64,
    recorded: bool,
    /// Why the stream dropped.
    reason: &'static str,
}

static RETRIES: LazyLock<Mutex<HashMap<i64, Retry>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_retries() -> Result<std::sync::MutexGuard<'static, HashMap<i64, Retry>>> {
    RETRIES
        .lock()
        .map_err(|_| anyhow!("recording retries mutex poisoned"))
}

struct Started {
    child: Child,
    messages: Output,
    output: PathBuf,
    source_id: Option<i64>,
    max_streams: Option<usize>,
}

/// Files of finished recordings that are being joined.
static JOINING: LazyLock<Mutex<Vec<PathBuf>>> = LazyLock::new(|| Mutex::new(Vec::new()));

/// Child handles of currently running ffmpeg captures, keyed by
/// scheduled_recordings.id. std Mutex is fine: it is only held for short,
/// non-async critical sections.
static ACTIVE: LazyLock<Mutex<HashMap<i64, ActiveRecording>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Set once the app quits: no recording starts after the running ones were
/// stopped.
static EXITING: AtomicBool = AtomicBool::new(false);

/// No recording starts before this time (an update is being installed).
static HOLD_UNTIL: AtomicI64 = AtomicI64::new(0);

/// Whether no recording may start right now.
fn on_hold() -> bool {
    EXITING.load(Ordering::SeqCst) || now() < HOLD_UNTIL.load(Ordering::SeqCst)
}

/// Wakes the scheduler loop before its next poll: "record from now" on a
/// running programme should not wait up to 30 seconds to start.
static WAKE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Starts the background scheduler loop. Called once from the tauri setup hook.
pub fn start(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let started = Instant::now();
        if let Ok(dir) = crate::recordings::recording_dir() {
            recording_files::remove_leftovers(&dir);
        }
        // What the last run was recording goes on, if the programme does.
        if let Err(e) = sql::recover_scheduled_recordings(now()) {
            log(format!("{:?}", e.context("recording scheduler recovery")));
        }
        loop {
            let wait = tick(&app, started.elapsed() >= MISSED_DELAY).unwrap_or_else(|e| {
                log(format!("{:?}", e.context("recording scheduler tick")));
                POLL_INTERVAL
            });
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = WAKE.notified() => {}
            }
        }
    });
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Validates and persists a new scheduled recording (status pending).
pub fn schedule(
    channel_id: i64,
    title: Option<String>,
    start_timestamp: i64,
    end_timestamp: i64,
) -> Result<()> {
    if end_timestamp <= start_timestamp {
        return Err(anyhow!("Recording end must be after its start"));
    }
    // A start in the past is fine (partial recording), an end in the past is not.
    if end_timestamp <= now() {
        return Err(anyhow!("Cannot schedule a recording that already ended"));
    }
    sql::add_scheduled_recording(&ScheduledRecording {
        id: None,
        channel_id,
        title,
        start_timestamp,
        end_timestamp,
        status: STATUS_PENDING,
        error: None,
        channel_name: None,
    })?;
    // It may be due already (a running programme recorded "from now") or be
    // the next one to wake up for.
    schedule_changed();
    Ok(())
}

/// Makes the scheduler look at the schedule again.
pub fn schedule_changed() {
    WAKE.notify_one();
}

/// When a recording of the programme `start..end` runs: `lead` seconds longer
/// before and `trail` after it.
///
/// Except where that would cost another programme: when the source allows
/// `max_streams` connections and `others` (the programmes recorded from the
/// same source) need them, the extra time ends where theirs begins.
fn padded_window(
    (start, end): (i64, i64),
    others: &[(i64, i64)],
    (lead, trail): (i64, i64),
    max_streams: Option<usize>,
) -> (i64, i64) {
    let (mut from, mut until) = (start - lead, end + trail);
    let Some(max) = max_streams.filter(|m| *m > 0) else {
        return (from, until);
    };
    let before: Vec<i64> = others
        .iter()
        .filter(|(s, e)| *s < start && *e > from)
        .map(|(_, e)| *e)
        .collect();
    if before.len() >= max {
        let free = before.iter().filter(|e| **e <= start).max();
        from = free.copied().unwrap_or(start).clamp(from, start);
    }
    let after: Vec<i64> = others
        .iter()
        .filter(|(s, e)| *e > end && *s - lead < until)
        .map(|(s, _)| *s)
        .collect();
    if after.len() >= max {
        let next = after.iter().filter(|s| **s >= end).min();
        until = next.map_or(end, |s| s - lead).clamp(end, until);
    }
    (from, until)
}

/// The files recordings need right now: those being written, and the parts
/// being joined.
pub fn active_outputs() -> Vec<PathBuf> {
    let mut files = running_outputs();
    if let Ok(joining) = JOINING.lock() {
        files.extend(joining.iter().cloned());
    }
    files
}

fn running_outputs() -> Vec<PathBuf> {
    lock_active()
        .map(|mut active| {
            active
                .values_mut()
                // ffmpeg ended (its -t limit) but the next tick has not
                // reaped it yet: the file is complete.
                .filter_map(|r| matches!(r.child.try_wait(), Ok(None)).then(|| r.output.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// How many recordings run right now, also those waiting to go on after
/// their stream dropped.
pub fn active_count() -> usize {
    running_outputs().len() + lock_retries().map(|r| r.len()).unwrap_or(0)
}

/// Stops every running recording when the app quits: ffmpeg is a plain child
/// process and would otherwise keep writing on its own. The rows go back to
/// pending, so the next start records what is left of a programme that still
/// runs (and fails the ones that ended meanwhile).
pub fn stop_all_for_exit() {
    EXITING.store(true, Ordering::SeqCst);
    stop_all();
}

/// Stops them for an update, which restarts the app in a moment.
pub fn stop_for_update() {
    HOLD_UNTIL.store(now() + UPDATE_HOLD_SECS, Ordering::SeqCst);
    stop_all();
}

fn stop_all() {
    let Ok(mut active) = lock_active() else {
        return;
    };
    let waiting: Vec<i64> = lock_retries()
        .map(|mut r| r.drain().map(|(id, _)| id).collect())
        .unwrap_or_default();
    for (id, mut recording) in active.drain() {
        let _ = recording.child.kill();
        let _ = recording.child.wait();
        let _ = sql::set_scheduled_recording_status(id, STATUS_PENDING)
            .map_err(|e| log(format!("{:?}", e)));
    }
    for id in waiting {
        let _ = sql::set_scheduled_recording_status(id, STATUS_PENDING)
            .map_err(|e| log(format!("{:?}", e)));
    }
}

/// Whether `path` is one of the files a running recording writes. Compared
/// canonically where possible: the folder setting may be spelled differently
/// (case, separators) from the path the folder listing produced.
pub fn is_active_output(path: &Path, active: &[PathBuf]) -> bool {
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let path = canonical(path);
    active.iter().any(|a| canonical(a) == path)
}

/// Cancels a scheduled recording: kills ffmpeg if it is currently running,
/// then deletes the row. Any partial file recorded so far is kept.
pub fn cancel(id: i64) -> Result<()> {
    lock_retries()?.remove(&id);
    if let Some(mut active) = lock_active()?.remove(&id) {
        let _ = active.child.kill();
        let _ = active.child.wait();
    }
    join_files(id);
    sql::delete_scheduled_recording(id)
}

/// The files a recording has so far, without empty ones.
fn recorded_files(id: i64) -> Vec<PathBuf> {
    sql::get_recording_files(id)
        .unwrap_or_else(|e| {
            log(format!("{e:?}"));
            Vec::new()
        })
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 0))
        .collect()
}

/// Joins the files of a recording that is over, in the background: that
/// copies everything once.
fn join_files(id: i64) {
    let parts = recorded_files(id);
    if parts.len() < 2 {
        return;
    }
    if let Ok(mut joining) = JOINING.lock() {
        joining.extend(parts.iter().cloned());
    }
    std::thread::spawn(move || {
        recording_files::join(&parts);
        if let Ok(mut joining) = JOINING.lock() {
            joining.retain(|p| !parts.contains(p));
        }
    });
}

fn lock_active() -> Result<std::sync::MutexGuard<'static, HashMap<i64, ActiveRecording>>> {
    ACTIVE
        .lock()
        .map_err(|_| anyhow!("active recordings mutex poisoned"))
}

/// One scheduler iteration: reap finished captures, then start due ones.
/// Returns how long to wait for the next one.
fn tick(app: &AppHandle, report_missed: bool) -> Result<Duration> {
    let current = now();
    reap_finished(app, current)?;
    retry_dropped(app, current)?;
    if report_missed {
        for title in sql::expire_missed_recordings(current)? {
            notify(app, "recording_missed", title.as_deref());
        }
    }
    let pending = sql::get_pending_recordings(current, i64::MAX)?;
    let padding = crate::settings::get_recording_padding();
    let mut next: Option<i64> = None;
    for (recording, source_id) in &pending {
        let id = recording.id.context("scheduled recording without id")?;
        if recording.start_timestamp > current + MAX_LEAD_SECS {
            // Sorted by start: neither this one nor any after it is due.
            next = Some(
                next.unwrap_or(i64::MAX)
                    .min(recording.start_timestamp - padding.0),
            );
            break;
        }
        if lock_retries()?.contains_key(&id) {
            continue;
        }
        let (start, end) = window_of(recording, *source_id, &pending, padding)?;
        if start > current {
            next = Some(next.unwrap_or(i64::MAX).min(start));
            continue;
        }
        // Recorded "from now on", the beginning is not missing.
        let asked = sql::get_recording_created(id)?.unwrap_or(0);
        let lost = (current - recording.start_timestamp.max(asked)).max(0);
        // Part of it is there when the app was closed meanwhile.
        let recorded = !recorded_files(id).is_empty();
        match launch(recording, current, end, 0, (lost, recorded, reason::MISSED)) {
            Ok(Some(source)) => {
                sql::set_scheduled_recording_status(id, STATUS_RECORDING)?;
                notify_started(app, recording);
                warn_player(app, recording, source);
                warn_space(app, recording, end - current);
            }
            Ok(None) => {}
            Err(e) => {
                let why = if crate::utils::is_missing(&e, FFMPEG_BIN_NAME) {
                    reason::NO_FFMPEG
                } else {
                    reason::UNKNOWN
                };
                log(format!(
                    "{:?}",
                    e.context(format!("failed to start scheduled recording {id}"))
                ));
                finish(app, id, outcome(i64::MAX, 0, recorded), why);
            }
        }
    }
    shorten_running(&pending, padding)?;
    keep_awake(current, next);
    let wait = wait_until(next_event(next)?, current);
    let recording = !lock_active()?.is_empty();
    Ok(if recording {
        wait.min(RECORDING_INTERVAL)
    } else {
        wait
    })
}

/// [`padded_window`] of a recording among the pending and running ones.
fn window_of(
    recording: &ScheduledRecording,
    source_id: Option<i64>,
    pending: &[(ScheduledRecording, Option<i64>)],
    padding: (i64, i64),
) -> Result<(i64, i64)> {
    let programme = (recording.start_timestamp, recording.end_timestamp);
    let max_streams = source_id
        .and_then(|id| sql::get_source_from_id(id).ok())
        .map(|s| s.stream_limit());
    let mut others: Vec<(i64, i64)> = pending
        .iter()
        .filter(|(r, source)| *source == source_id && r.id != recording.id)
        .map(|(r, _)| (r.start_timestamp, r.end_timestamp))
        .collect();
    others.extend(
        lock_active()?
            .values()
            .filter(|a| a.source_id == source_id && a.recording.id != recording.id)
            .map(|a| (a.recording.start_timestamp, a.recording.end_timestamp)),
    );
    Ok(padded_window(programme, &others, padding, max_streams))
}

/// A recording scheduled meanwhile may need the connection a running one
/// only keeps for the time after its programme.
fn shorten_running(
    pending: &[(ScheduledRecording, Option<i64>)],
    padding: (i64, i64),
) -> Result<()> {
    let running: Vec<(i64, ScheduledRecording, Option<i64>)> = lock_active()?
        .iter()
        .map(|(id, a)| (*id, a.recording.clone(), a.source_id))
        .collect();
    for (id, recording, source_id) in running {
        let (_, end) = window_of(&recording, source_id, pending, padding)?;
        if let Some(active) = lock_active()?.get_mut(&id) {
            active.end_timestamp = active.end_timestamp.min(end);
        }
    }
    Ok(())
}

/// The next time something has to happen: a start, an end or a retry.
fn next_event(next_start: Option<i64>) -> Result<Option<i64>> {
    let ends = lock_active()?.values().map(|a| a.end_timestamp).min();
    let retry = lock_retries()?.values().map(|r| r.at).min();
    Ok([next_start, ends, retry].into_iter().flatten().min())
}

fn wait_until(event: Option<i64>, current: i64) -> Duration {
    let seconds = event.map_or(i64::MAX, |at| at - current).max(1);
    POLL_INTERVAL.min(Duration::from_secs(seconds as u64))
}

/// A sleeping computer records nothing.
fn keep_awake(current: i64, next_start: Option<i64>) {
    let busy =
        lock_active().is_ok_and(|a| !a.is_empty()) || lock_retries().is_ok_and(|r| !r.is_empty());
    if busy || next_start.is_some_and(|at| at - current <= STAY_AWAKE_SECS) {
        crate::wake::stay_awake();
    }
    crate::wake::wake_at(
        next_start
            .map(|at| at - WAKE_EARLY_SECS)
            .filter(|at| *at > current),
    );
}

/// Spawns ffmpeg for `recording` until `end` and registers it, under one
/// lock: quitting in between would otherwise leave an ffmpeg nobody stops.
/// `(lost, recorded, reason)`: see [`ActiveRecording`]. `Ok(None)` when it runs
/// already or none may start; else the source and its stream limit.
fn launch(
    recording: &ScheduledRecording,
    current: i64,
    end: i64,
    restarts: u32,
    (lost, recorded, reason): (i64, bool, &'static str),
) -> Result<Option<(Option<i64>, Option<usize>)>> {
    let id = recording.id.context("scheduled recording without id")?;
    let mut active = lock_active()?;
    if active.contains_key(&id) || on_hold() {
        return Ok(None);
    }
    let started = start_recording(recording, current, end)?;
    let source = (started.source_id, started.max_streams);
    let output = started.output.to_string_lossy().to_string();
    active.insert(
        id,
        ActiveRecording {
            child: started.child,
            end_timestamp: end,
            output: started.output,
            source_id: started.source_id,
            recording: recording.clone(),
            restarts,
            lost,
            recorded,
            reason: (lost > 0).then_some(reason),
            messages: started.messages,
            size: 0,
            grown_at: current,
        },
    );
    // Not while everybody waits for the running recordings.
    drop(active);
    let _ = sql::add_recording_file(id, &output).map_err(|e| log(format!("{e:?}")));
    Ok(Some(source))
}

/// The embedded player streams from the source this recording just took a
/// connection of, and the provider allows no more: say so in the player.
fn warn_player(
    app: &AppHandle,
    recording: &ScheduledRecording,
    (source_id, max_streams): (Option<i64>, Option<usize>),
) {
    let (Some(source_id), Some(max)) = (source_id, max_streams) else {
        return;
    };
    if crate::player::playing_source() != Some(source_id) {
        return;
    }
    let recordings = lock_active()
        .map(|a| {
            a.values()
                .filter(|r| r.source_id == Some(source_id))
                .count()
        })
        .unwrap_or(0);
    if exceeds_limit(recordings, max) {
        let title = recording.title.clone().unwrap_or_default();
        let _ = app.emit("recording-source-busy", json!({ "title": title }));
    }
}

/// The drive may be full before this recording ends: say so while there is
/// time to do something about it.
fn warn_space(app: &AppHandle, recording: &ScheduledRecording, seconds: i64) {
    let free = crate::recordings::recording_dir()
        .ok()
        .and_then(|dir| crate::disk::free_space(&dir));
    if free.is_some_and(|free| free < crate::disk::recording_size(seconds)) {
        notify(app, "recording_low_space", recording.title.as_deref());
    }
}

/// Recordings on a source plus the player's own stream above its limit.
fn exceeds_limit(recordings: usize, max_streams: usize) -> bool {
    recordings + 1 > max_streams
}

/// Why a capture ended early.
fn drop_reason(messages: &str, output: &Path, size: u64) -> &'static str {
    recording_files::reason_of(messages).unwrap_or_else(|| {
        if crate::disk::is_full(output) {
            reason::DISK_FULL
        } else if size == 0 {
            reason::NO_DATA
        } else {
            reason::NETWORK
        }
    })
}

/// What a capture that ended by itself means.
#[derive(Debug, PartialEq)]
enum Ended {
    /// `-t` ran out: complete.
    Done,
    /// The stream dropped while the programme still runs: record on.
    Restart,
    /// Dropped too often.
    Failed,
}

/// `programme_end` is when the programme ends, `end` when its recording does.
fn ended(current: i64, programme_end: i64, end: i64, restarts: u32) -> Ended {
    if current >= programme_end.min(end - EARLY_EXIT_TOLERANCE_SECS) {
        Ended::Done
    } else if restarts < MAX_RESTARTS {
        Ended::Restart
    } else {
        Ended::Failed
    }
}

/// How a recording turned out, for the schedule and the notification.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Outcome {
    Complete,
    /// There is something to watch, but parts are missing.
    Incomplete,
    Failed,
}

/// `size`: bytes in the last file; `recorded`: an earlier one has some, too.
fn outcome(lost: i64, size: u64, recorded: bool) -> Outcome {
    if size == 0 && !recorded {
        Outcome::Failed
    } else if lost > INCOMPLETE_SECS || size == 0 {
        Outcome::Incomplete
    } else {
        Outcome::Complete
    }
}

/// Seconds before the next attempt: 5, 10, 20, ... then every 2 minutes.
fn restart_delay(restarts: u32) -> i64 {
    (5_i64 << restarts.min(5)).min(120)
}

/// Checks every active ffmpeg process: kill it once its end time passed or
/// its file stopped growing, and settle the ones that exited. A capture whose
/// stream dropped while the programme runs is retried into a new file.
fn reap_finished(app: &AppHandle, current: i64) -> Result<()> {
    let mut finished: Vec<(i64, Outcome, &'static str)> = Vec::new();
    let mut dropped: Vec<(i64, Retry)> = Vec::new();
    {
        let mut active = lock_active()?;
        for (id, recording) in active.iter_mut() {
            let size = std::fs::metadata(&recording.output).map_or(0, |m| m.len());
            if size > recording.size {
                recording.size = size;
                recording.grown_at = current;
            }
            let stalled = current - recording.grown_at >= STALL_SECS;
            let exited = match recording.child.try_wait() {
                Ok(Some(_)) => true,
                // Still running: stop it once the end time has passed
                // (belt and braces on top of ffmpeg's own -t limit).
                Ok(None) if stalled || current >= recording.end_timestamp => {
                    let _ = recording.child.kill();
                    let _ = recording.child.wait();
                    true
                }
                Ok(None) => false,
                Err(e) => {
                    log(format!("failed to poll recording {id}: {e:?}"));
                    let _ = recording.child.kill();
                    true
                }
            };
            if !exited {
                continue;
            }
            let programme_end = recording.recording.end_timestamp;
            let messages = recording.messages.text();
            let reason = drop_reason(&messages, &recording.output, size);
            if size == 0 {
                // Nothing to watch, and one more would come with every retry.
                let _ = std::fs::remove_file(&recording.output);
            }
            // What a stream that hung before the end did not deliver.
            let missing = if stalled {
                (current.min(programme_end) - recording.grown_at).max(0)
            } else {
                0
            };
            match ended(
                current,
                programme_end,
                recording.end_timestamp,
                recording.restarts,
            ) {
                Ended::Done => finished.push((
                    *id,
                    outcome(recording.lost + missing, size, recording.recorded),
                    recording.reason.unwrap_or(reason),
                )),
                Ended::Failed => {
                    finished.push((*id, outcome(i64::MAX, size, recording.recorded), reason))
                }
                Ended::Restart => {
                    log(format!(
                        "recording {id}: the stream {} ({reason}), retrying (attempt {}) {}",
                        if stalled { "stalled" } else { "dropped" },
                        recording.restarts + 1,
                        messages.replace('\n', " | ")
                    ));
                    dropped.push((
                        *id,
                        Retry {
                            recording: recording.recording.clone(),
                            restarts: recording.restarts + 1,
                            at: current + restart_delay(recording.restarts),
                            lost: recording.lost,
                            recorded: recording.recorded || size > 0,
                            dropped_at: if stalled { recording.grown_at } else { current },
                            reason,
                        },
                    ));
                }
            }
        }
        for id in finished
            .iter()
            .map(|(id, _, _)| id)
            .chain(dropped.iter().map(|(id, _)| id))
        {
            active.remove(id);
        }
    }
    lock_retries()?.extend(dropped);
    for (id, outcome, reason) in finished {
        finish(app, id, outcome, reason);
    }
    Ok(())
}

/// Starts the retries that are due; a programme that ended meanwhile is
/// incomplete.
fn retry_dropped(app: &AppHandle, current: i64) -> Result<()> {
    let due: Vec<(i64, Retry)> = {
        let mut retries = lock_retries()?;
        let ids: Vec<i64> = retries
            .iter()
            .filter(|(_, r)| r.at <= current)
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| retries.remove(&id).map(|r| (id, r)))
            .collect()
    };
    for (id, retry) in due {
        if current >= retry.recording.end_timestamp - EARLY_EXIT_TOLERANCE_SECS {
            finish(app, id, outcome(i64::MAX, 0, retry.recorded), retry.reason);
            continue;
        }
        // Cancelled while it waited (the row is gone or no longer running):
        // nothing to record any more.
        if sql::get_scheduled_recording_status(id).ok().flatten() != Some(STATUS_RECORDING) {
            continue;
        }
        let (_, trail) = crate::settings::get_recording_padding();
        let start = retry.recording.start_timestamp;
        let lost = retry.lost + (current - retry.dropped_at.max(start)).max(0);
        let launched = launch(
            &retry.recording,
            current,
            // Shortened again right away if another recording needs that time.
            retry.recording.end_timestamp + trail,
            retry.restarts,
            (lost, retry.recorded, retry.reason),
        );
        if matches!(launched, Ok(None)) && on_hold() {
            // Quitting: stop_all_for_exit no longer sees this one.
            let _ = sql::set_scheduled_recording_status(id, STATUS_PENDING);
        }
        if let Err(e) = launched {
            log(format!(
                "{:?}",
                e.context(format!("retrying recording {id}"))
            ));
            if retry.restarts < MAX_RESTARTS {
                lock_retries()?.insert(
                    id,
                    Retry {
                        at: current + restart_delay(retry.restarts),
                        restarts: retry.restarts + 1,
                        ..retry
                    },
                );
            } else {
                finish(app, id, outcome(i64::MAX, 0, retry.recorded), retry.reason);
            }
        }
    }
    Ok(())
}

/// `why`: see [`reason`], for one that is not complete.
fn finish(app: &AppHandle, id: i64, outcome: Outcome, why: &str) {
    let error = match outcome {
        Outcome::Complete => None,
        Outcome::Incomplete => Some(format!("{}:{why}", reason::INCOMPLETE)),
        Outcome::Failed => Some(why.to_string()),
    };
    let _ = sql::set_scheduled_recording_error(id, error.as_deref())
        .map_err(|e| log(format!("{:?}", e)));
    let (status, key) = match outcome {
        Outcome::Complete => (STATUS_DONE, "recording_finished"),
        Outcome::Incomplete => (STATUS_FAILED, "recording_incomplete"),
        Outcome::Failed => (STATUS_FAILED, "recording_failed"),
    };
    // The row may have been deleted by a concurrent cancel; ignore errors.
    let _ = sql::set_scheduled_recording_status(id, status).map_err(|e| log(format!("{:?}", e)));
    join_files(id);
    let title = sql::get_scheduled_recording_title(id).ok().flatten();
    notify(app, key, title.as_deref());
}

/// Spawns ffmpeg for one due recording:
/// `ffmpeg -y [header args] -i <url> -t <remaining secs> -c copy <output>.ts`
fn start_recording(recording: &ScheduledRecording, current: i64, end: i64) -> Result<Started> {
    let channel = sql::get_channel_by_id(recording.channel_id)?;
    let url = crate::mpv::channel_stream_url(&channel)?;
    let remaining_secs = (end - current).max(1);
    let output = get_output_path(recording, &channel)?;
    let mut command = Command::new(get_bin(FFMPEG_BIN_NAME));
    command.args(["-y", "-nostdin", "-hide_banner", "-nostats"]);
    command.args(["-loglevel", "error"]);
    let source = channel
        .source_id
        .and_then(|id| sql::get_source_from_id(id).ok());
    let headers = sql::get_channel_headers_by_id(recording.channel_id)?;
    command.args(crate::utils::ffmpeg_input_args(
        headers,
        source.as_ref(),
        &url,
    ));
    #[cfg(target_os = "windows")]
    command.creation_flags(CREATE_NO_WINDOW);
    let mut child = command
        .arg("-i")
        .arg(url)
        .arg("-t")
        .arg(remaining_secs.to_string())
        .arg("-c")
        .arg("copy")
        .arg(&output)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| crate::utils::friendly_spawn_error(FFMPEG_BIN_NAME, e))?;
    crate::children::guard_std(&child);
    Ok(Started {
        messages: Output::collect(child.stderr.take()),
        child,
        output: PathBuf::from(output),
        source_id: channel.source_id,
        max_streams: source.map(|s| s.stream_limit()),
    })
}

/// `<recording_path>/<sanitized title or channel name>-<yyyyMMdd-HHmm>.ts`,
/// falling back to the same default directory the manual record feature uses.
fn get_output_path(recording: &ScheduledRecording, channel: &Channel) -> Result<String> {
    let settings = get_settings()?;
    let dir = match settings.recording_path {
        Some(path) => path,
        None => get_default_record_path()?,
    };
    let name = recording
        .title
        .clone()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| channel.name.clone());
    let name = sanitize(name);
    let timestamp = Local::now().format("%Y%m%d-%H%M");
    let path = unused_path(&PathBuf::from(dir), &format!("{name}-{timestamp}"), |p| {
        p.exists()
    });
    Ok(path.to_string_lossy().to_string())
}

/// `<dir>/<stem>.ts`, or `<stem>-2.ts`, `-3`, ... when it exists: a recording
/// that resumes after a restart within the same minute must not overwrite
/// (ffmpeg -y) the part recorded before.
fn unused_path(dir: &Path, stem: &str, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let first = dir.join(format!("{stem}.ts"));
    if !exists(&first) {
        return first;
    }
    (2..)
        .map(|n| dir.join(format!("{stem}-{n}.ts")))
        .find(|p| !exists(p))
        .expect("an unused file name")
}

fn notify_started(app: &AppHandle, recording: &ScheduledRecording) {
    notify(app, "recording_started", recording.title.as_deref());
}

fn notify(app: &AppHandle, key: &str, title: Option<&str>) {
    let fallback = text("scheduled_program", &[]);
    let title = title.filter(|t| !t.trim().is_empty()).unwrap_or(&fallback);
    let _ = app
        .notification()
        .builder()
        .title(text(key, &[("title", title)]))
        .show()
        .map_err(|e| log(format!("failed to show recording notification: {e:?}")));
}

#[cfg(test)]
mod test_recording_scheduler {
    use super::*;

    #[test]
    fn test_dropped_stream_restarts_while_the_programme_runs() {
        assert_eq!(ended(1_000, 5_000, 5_000, 0), Ended::Restart);
        assert_eq!(ended(1_000, 5_000, 5_000, MAX_RESTARTS), Ended::Failed);
        // Within the tolerance before the end: -t simply ran out.
        assert_eq!(ended(4_950, 5_000, 5_000, 0), Ended::Done);
        // The time after the programme is a bonus, not worth a new file.
        assert_eq!(ended(5_000, 5_000, 5_300, 0), Ended::Done);
        assert_eq!(ended(4_990, 5_000, 5_300, 0), Ended::Restart);
        assert_eq!(restart_delay(0), 5);
        assert_eq!(restart_delay(1), 10);
        assert_eq!(restart_delay(9), 120);
    }

    #[test]
    fn test_outcome_tells_the_truth() {
        assert_eq!(outcome(0, 1, false), Outcome::Complete);
        assert_eq!(outcome(INCOMPLETE_SECS, 1, true), Outcome::Complete);
        assert_eq!(outcome(600, 1, false), Outcome::Incomplete);
        // Nothing written at all.
        assert_eq!(outcome(0, 0, false), Outcome::Failed);
        assert_eq!(outcome(0, 0, true), Outcome::Incomplete);
    }

    #[test]
    fn test_padding_gives_way_to_other_recordings() {
        let padding = (120, 300);
        let window =
            |programme, others: &[(i64, i64)], max| padded_window(programme, others, padding, max);
        assert_eq!(window((1_000, 2_000), &[], Some(1)), (880, 2_300));
        // Back to back on one connection: each keeps its programme.
        assert_eq!(
            window((1_000, 2_000), &[(2_000, 3_000)], Some(1)),
            (880, 2_000)
        );
        assert_eq!(
            window((2_000, 3_000), &[(1_000, 2_000)], Some(1)),
            (2_000, 3_300)
        );
        // A gap in between is shared, the next one's start comes first.
        assert_eq!(
            window((1_000, 2_000), &[(2_200, 3_000)], Some(1)),
            (880, 2_080)
        );
        assert_eq!(
            window((2_200, 3_000), &[(1_000, 2_000)], Some(1)),
            (2_080, 3_300)
        );
        // Room for both, or no limit known.
        assert_eq!(
            window((1_000, 2_000), &[(2_000, 3_000)], Some(2)),
            (880, 2_300)
        );
        assert_eq!(
            window((1_000, 2_000), &[(2_000, 3_000)], None),
            (880, 2_300)
        );
    }

    #[test]
    fn test_waits_for_the_next_event_at_most_the_interval() {
        assert_eq!(wait_until(None, 100), POLL_INTERVAL);
        assert_eq!(wait_until(Some(107), 100), Duration::from_secs(7));
        assert_eq!(wait_until(Some(90), 100), Duration::from_secs(1));
        assert_eq!(wait_until(Some(900), 100), POLL_INTERVAL);
    }

    #[test]
    fn test_player_warning_only_above_the_limit() {
        // One recording plus the player on a two-stream account fit.
        assert!(!exceeds_limit(1, 2));
        assert!(exceeds_limit(1, 1));
        assert!(exceeds_limit(2, 2));
    }

    #[test]
    fn test_output_path_never_overwrites() {
        let dir = Path::new("rec");
        let taken = [
            dir.join("News-20261003-2015.ts"),
            dir.join("News-20261003-2015-2.ts"),
        ];
        assert_eq!(
            unused_path(dir, "News-20261003-2015", |p| taken.iter().any(|t| t == p)),
            dir.join("News-20261003-2015-3.ts")
        );
        assert_eq!(
            unused_path(dir, "Film-20261003-2015", |p| taken.iter().any(|t| t == p)),
            dir.join("Film-20261003-2015.ts")
        );
    }

    #[test]
    fn test_active_output_matching() {
        let dir = std::env::temp_dir().join("streameo-test-active-output");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("show-20260101-2000.ts");
        std::fs::write(&file, b"x").unwrap();
        let other = dir.join("other.ts");
        // The same file spelled another way (a `.` component) still matches.
        let spelled = dir.join(".").join("show-20260101-2000.ts");
        assert!(is_active_output(&file, &[spelled]));
        assert!(!is_active_output(&other, std::slice::from_ref(&file)));
        assert!(!is_active_output(&file, &[]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
