//! Lightweight PVR: records scheduled EPG programs in the background.
//!
//! A tokio task (started from the app setup hook) wakes up when something is
//! due, at least every 30 seconds, starts an ffmpeg `-c copy` capture for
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
}

static RETRIES: LazyLock<Mutex<HashMap<i64, Retry>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn lock_retries() -> Result<std::sync::MutexGuard<'static, HashMap<i64, Retry>>> {
    RETRIES
        .lock()
        .map_err(|_| anyhow!("recording retries mutex poisoned"))
}

struct Started {
    child: Child,
    output: PathBuf,
    source_id: Option<i64>,
    max_streams: Option<u8>,
}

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
        channel_name: None,
    })?;
    // It may be due already (a running programme recorded "from now") or be
    // the next one to wake up for.
    WAKE.notify_one();
    Ok(())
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
    max_streams: Option<u8>,
) -> (i64, i64) {
    let (mut from, mut until) = (start - lead, end + trail);
    let Some(max) = max_streams.map(usize::from).filter(|m| *m > 0) else {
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

/// The files running recordings are writing right now.
pub fn active_outputs() -> Vec<PathBuf> {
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
    active_outputs().len() + lock_retries().map(|r| r.len()).unwrap_or(0)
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
    sql::delete_scheduled_recording(id)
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
        let lost = (current - recording.start_timestamp).max(0);
        match launch(recording, current, end, 0, (lost, false)) {
            Ok(Some(source)) => {
                sql::set_scheduled_recording_status(id, STATUS_RECORDING)?;
                notify_started(app, recording);
                warn_player(app, recording, source);
            }
            Ok(None) => {}
            Err(e) => {
                log(format!(
                    "{:?}",
                    e.context(format!("failed to start scheduled recording {id}"))
                ));
                finish(app, id, Outcome::Failed);
            }
        }
    }
    shorten_running(&pending, padding)?;
    keep_awake(current, next);
    Ok(wait_until(next_event(next)?, current))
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
        .and_then(|s| s.max_streams);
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
/// `(lost, recorded)`: see [`ActiveRecording`]. `Ok(None)` when it runs
/// already or none may start; else the source and its stream limit.
fn launch(
    recording: &ScheduledRecording,
    current: i64,
    end: i64,
    restarts: u32,
    (lost, recorded): (i64, bool),
) -> Result<Option<(Option<i64>, Option<u8>)>> {
    let id = recording.id.context("scheduled recording without id")?;
    let mut active = lock_active()?;
    if active.contains_key(&id) || on_hold() {
        return Ok(None);
    }
    let started = start_recording(recording, current, end)?;
    let source = (started.source_id, started.max_streams);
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
            size: 0,
            grown_at: current,
        },
    );
    Ok(Some(source))
}

/// The embedded player streams from the source this recording just took a
/// connection of, and the provider allows no more: say so in the player.
fn warn_player(
    app: &AppHandle,
    recording: &ScheduledRecording,
    (source_id, max_streams): (Option<i64>, Option<u8>),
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

/// Recordings on a source plus the player's own stream above its limit.
fn exceeds_limit(recordings: usize, max_streams: u8) -> bool {
    recordings + 1 > usize::from(max_streams)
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
    let mut finished: Vec<(i64, Outcome)> = Vec::new();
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
                )),
                Ended::Failed => finished.push((*id, outcome(i64::MAX, size, recording.recorded))),
                Ended::Restart => {
                    log(format!(
                        "recording {id}: the stream {}, retrying (attempt {})",
                        if stalled { "stalled" } else { "dropped" },
                        recording.restarts + 1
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
                        },
                    ));
                }
            }
        }
        for id in finished
            .iter()
            .map(|(id, _)| id)
            .chain(dropped.iter().map(|(id, _)| id))
        {
            active.remove(id);
        }
    }
    lock_retries()?.extend(dropped);
    for (id, outcome) in finished {
        finish(app, id, outcome);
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
            finish(app, id, outcome(i64::MAX, 0, retry.recorded));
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
            (lost, retry.recorded),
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
                finish(app, id, outcome(i64::MAX, 0, retry.recorded));
            }
        }
    }
    Ok(())
}

fn finish(app: &AppHandle, id: i64, outcome: Outcome) {
    let (status, key) = match outcome {
        Outcome::Complete => (STATUS_DONE, "recording_finished"),
        Outcome::Incomplete => (STATUS_FAILED, "recording_incomplete"),
        Outcome::Failed => (STATUS_FAILED, "recording_failed"),
    };
    // The row may have been deleted by a concurrent cancel; ignore errors.
    let _ = sql::set_scheduled_recording_status(id, status).map_err(|e| log(format!("{:?}", e)));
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
    command.arg("-y");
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
    let child = command
        .arg("-i")
        .arg(url)
        .arg("-t")
        .arg(remaining_secs.to_string())
        .arg("-c")
        .arg("copy")
        .arg(&output)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| crate::utils::friendly_spawn_error(FFMPEG_BIN_NAME, e))?;
    crate::children::guard_std(&child);
    Ok(Started {
        child,
        output: PathBuf::from(output),
        source_id: channel.source_id,
        max_streams: source.and_then(|s| s.max_streams),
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
