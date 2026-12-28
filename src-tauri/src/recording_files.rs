//! What happens around a recording's files: why ffmpeg gave up, and one file
//! out of the parts a stream that dropped left behind.

use std::{
    collections::VecDeque,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{ChildStderr, Command, Stdio},
    sync::{Arc, Mutex},
};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

use anyhow::{Context, Result, ensure};

use crate::{
    disk,
    log::{info, log},
    utils::get_bin,
};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;
/// Lines of ffmpeg's output kept to find out what went wrong.
const KEPT_LINES: usize = 20;
/// Extension of a file being put together: no media file to any part of the
/// app, and recognizable when a crash leaves one behind.
const JOINING: &str = "joining";
/// Space left free when parts are joined (they exist twice meanwhile).
const JOIN_RESERVE: u64 = 500 * 1024 * 1024;

/// Why a recording failed, as stored with it (the frontend has the texts).
pub mod reason {
    /// The app was closed, or the computer off or asleep.
    pub const MISSED: &str = "missed";
    /// There is a file, but parts are missing.
    pub const INCOMPLETE: &str = "incomplete";
    pub const DISK_FULL: &str = "disk_full";
    pub const DENIED: &str = "denied";
    pub const NOT_FOUND: &str = "not_found";
    pub const BUSY: &str = "busy";
    pub const SERVER: &str = "server";
    pub const NETWORK: &str = "network";
    /// Connected, but nothing came.
    pub const NO_DATA: &str = "no_data";
    pub const NO_FFMPEG: &str = "no_ffmpeg";
    pub const UNKNOWN: &str = "unknown";
}

/// The last lines ffmpeg printed.
#[derive(Clone, Default)]
pub struct Output(Arc<Mutex<VecDeque<String>>>);

impl Output {
    /// Collects them on a thread of its own: a full pipe would stop ffmpeg.
    pub fn collect(stderr: Option<ChildStderr>) -> Self {
        let output = Self::default();
        if let Some(stderr) = stderr {
            let lines = output.0.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).split(b'\n').map_while(|l| l.ok()) {
                    let Ok(mut lines) = lines.lock() else { return };
                    if lines.len() == KEPT_LINES {
                        lines.pop_front();
                    }
                    lines.push_back(String::from_utf8_lossy(&line).trim().to_string());
                }
            });
        }
        output
    }

    pub fn text(&self) -> String {
        self.0
            .lock()
            .map(|l| l.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }
}

/// What ffmpeg's messages mean; None when they say nothing known.
pub fn reason_of(output: &str) -> Option<&'static str> {
    let text = output.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| text.contains(n));
    // "Server returned 403 Forbidden", "HTTP error 458".
    let status = |codes: &[&str]| {
        codes
            .iter()
            .any(|c| has(&[&format!("http error {c}"), &format!("server returned {c}")]))
    };
    if has(&["no space left", "not enough space", "disk full"]) {
        Some(reason::DISK_FULL)
    } else if status(&["401", "403"]) {
        Some(reason::DENIED)
    } else if status(&["404", "410"]) {
        Some(reason::NOT_FOUND)
    } else if status(&["429", "458", "509"]) {
        // 458 is what Xtream panels send above the connection limit.
        Some(reason::BUSY)
    } else if status(&["5"]) {
        Some(reason::SERVER)
    } else if has(&[
        "connection",
        "timed out",
        "failed to resolve",
        "network",
        "unreachable",
        "i/o error",
        "error number -138",
        "error number -110",
    ]) {
        Some(reason::NETWORK)
    } else if has(&["invalid data", "does not contain any stream", "end of file"]) {
        Some(reason::NO_DATA)
    } else {
        None
    }
}

/// Makes one file of the parts, under the name of the first. They stay as
/// they are when anything is in the way.
pub fn join(parts: &[PathBuf]) {
    match try_join(parts) {
        Ok(true) => info(format!("joined {} parts of a recording", parts.len())),
        Ok(false) => {}
        Err(e) => log(format!(
            "{:?}",
            e.context("joining the parts of a recording")
        )),
    }
}

fn try_join(parts: &[PathBuf]) -> Result<bool> {
    let [first, rest @ ..] = parts else {
        return Ok(false);
    };
    if rest.is_empty() {
        return Ok(false);
    }
    let mut total = 0;
    for part in parts {
        total += std::fs::metadata(part)
            .with_context(|| format!("part {}", part.display()))?
            .len();
    }
    if disk::free_space(first).is_some_and(|free| free < total + JOIN_RESERVE) {
        info("not enough space to join the parts of a recording".to_string());
        return Ok(false);
    }
    let joined = with_suffix(first, JOINING);
    let list = with_suffix(first, "list");
    std::fs::write(&list, concat_list(parts))?;
    let result = run_concat(&list, &joined);
    let _ = std::fs::remove_file(&list);
    let result = result.and_then(|()| {
        // The container's own share differs a little, the video must be there.
        let size = std::fs::metadata(&joined)?.len();
        ensure!(
            size >= total / 10 * 9,
            "the result is too small ({size} of {total} bytes)"
        );
        // Replaces the first part in one step.
        std::fs::rename(&joined, first)?;
        Ok(())
    });
    if let Err(e) = result {
        let _ = std::fs::remove_file(&joined);
        return Err(e);
    }
    for part in rest {
        if let Err(e) = std::fs::remove_file(part) {
            log(format!("could not remove {}: {e}", part.display()));
        }
    }
    Ok(true)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    PathBuf::from(name)
}

/// The list ffmpeg's concat reads. A quote ends the quoted text, is escaped
/// outside of it, and starts it again.
fn concat_list(parts: &[PathBuf]) -> String {
    parts
        .iter()
        .map(|p| format!("file '{}'\n", p.to_string_lossy().replace('\'', r"'\''")))
        .collect()
}

fn run_concat(list: &Path, output: &Path) -> Result<()> {
    let mut command = Command::new(get_bin("ffmpeg"));
    #[cfg(target_os = "windows")]
    command.creation_flags(CREATE_NO_WINDOW);
    let mut child = command
        .args(["-y", "-nostdin", "-hide_banner", "-nostats"])
        .args(["-loglevel", "error", "-f", "concat", "-safe", "0", "-i"])
        .arg(list)
        .args(["-c", "copy", "-f", "mpegts"])
        .arg(output)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| crate::utils::friendly_spawn_error("ffmpeg", e))?;
    crate::children::guard_std(&child);
    let messages = Output::collect(child.stderr.take());
    let status = child.wait()?;
    ensure!(status.success(), "ffmpeg failed: {}", messages.text());
    Ok(())
}

/// Removes what a crash while joining left in the recording folder (the
/// parts are all still there then).
pub fn remove_leftovers(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|e| e.path()) {
        let name = path.to_string_lossy();
        if name.ends_with(".ts.joining") || name.ends_with(".ts.list") {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod test_recording_files {
    use super::*;

    #[test]
    fn test_reasons() {
        let of = |text| reason_of(text);
        assert_eq!(
            of(
                "[http @ 0] HTTP error 403 Forbidden\nError opening input files: Server returned 403 Forbidden (access denied)"
            ),
            Some(reason::DENIED)
        );
        assert_eq!(of("[http @ 0] HTTP error 458 "), Some(reason::BUSY));
        assert_eq!(of("Server returned 404 Not Found"), Some(reason::NOT_FOUND));
        assert_eq!(of("HTTP error 503 Unavailable"), Some(reason::SERVER));
        assert_eq!(
            of("Error writing trailer: No space left on device"),
            Some(reason::DISK_FULL)
        );
        assert_eq!(
            of("[tcp @ 0] Failed to resolve hostname x: No such host"),
            Some(reason::NETWORK)
        );
        assert_eq!(
            of("Invalid data found when processing input"),
            Some(reason::NO_DATA)
        );
        assert_eq!(of("something else"), None);
        assert_eq!(of(""), None);
    }

    #[test]
    fn test_concat_list_quotes_names() {
        assert_eq!(
            concat_list(&[PathBuf::from("a/It's.ts"), PathBuf::from("b.ts")]),
            "file 'a/It'\\''s.ts'\nfile 'b.ts'\n"
        );
    }

    /// `cargo test -- --ignored join_with_ffmpeg`, with ffmpeg on the PATH.
    #[test]
    #[ignore = "needs ffmpeg"]
    fn test_join_with_ffmpeg() {
        let dir = std::env::temp_dir().join(format!("streameo-join-{} it's", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let parts: Vec<PathBuf> = ["Schöne Welt 1.ts", "Schöne Welt 2.ts", "Schöne Welt 3.ts"]
            .iter()
            .map(|name| dir.join(name))
            .collect();
        for part in &parts {
            let made = Command::new("ffmpeg")
                .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i"])
                .args(["testsrc=duration=4:size=640x360:rate=25", "-f", "lavfi"])
                .args(["-i", "sine=duration=4", "-shortest"])
                .arg(part)
                .status()
                .unwrap();
            assert!(made.success());
        }
        assert!(try_join(&parts).unwrap());
        let left = std::fs::read_dir(&dir).unwrap().count();
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(&parts[0])
            .output()
            .unwrap();
        let seconds: f64 = String::from_utf8_lossy(&probe.stdout)
            .trim()
            .parse()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(left, 1);
        assert!((11.0..13.5).contains(&seconds), "{seconds}");
    }

    #[test]
    fn test_parts_stay_when_one_is_missing() {
        let dir = std::env::temp_dir().join(format!("streameo-test-join-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("a.ts");
        std::fs::write(&first, b"x").unwrap();
        assert!(!try_join(std::slice::from_ref(&first)).unwrap());
        assert!(try_join(&[first.clone(), dir.join("b.ts")]).is_err());
        assert!(first.exists());
        std::fs::write(dir.join("c.ts.joining"), b"x").unwrap();
        remove_leftovers(&dir);
        assert!(first.exists());
        assert!(!dir.join("c.ts.joining").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
