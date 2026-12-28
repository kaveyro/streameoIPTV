//! Free space for recordings.

use std::path::Path;

/// What recordings are assumed to take: a good HD channel sends about
/// 8 Mbit/s. Most send less, UHD more.
const BYTES_PER_SECOND: u64 = 1_000_000;
/// Below this a drive counts as full.
const FULL: u64 = 50 * 1024 * 1024;

/// Roughly the size of a recording of `seconds`.
pub fn recording_size(seconds: i64) -> u64 {
    seconds.max(0) as u64 * BYTES_PER_SECOND
}

pub fn is_full(path: &Path) -> bool {
    free_space(path).is_some_and(|free| free < FULL)
}

/// Bytes the user may still write where `path` is or will be created; None
/// when the system does not tell.
pub fn free_space(path: &Path) -> Option<u64> {
    let existing = path.ancestors().find(|p| p.exists())?;
    free_space_of(existing)
}

#[cfg(target_os = "windows")]
fn free_space_of(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    // It wants a folder.
    let dir = if dir.is_dir() { dir } else { dir.parent()? };
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn free_space_of(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::statvfs(path.as_ptr(), &mut stat) } == 0;
    // The types differ between the systems.
    ok.then(|| stat.f_bavail as u64 * stat.f_frsize as u64)
}

#[cfg(test)]
mod test_disk {
    use super::*;

    #[test]
    fn test_free_space_of_a_folder_not_created_yet() {
        let dir = std::env::temp_dir()
            .join("streameo-no-such-folder")
            .join("rec");
        assert!(free_space(&dir).is_some_and(|free| free > 0));
        assert_eq!(recording_size(3_600), 3_600_000_000);
        assert_eq!(recording_size(-5), 0);
    }
}
