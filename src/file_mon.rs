use chrono::Local;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDriveTypeW, GetLogicalDrives, ReadDirectoryChangesW, FILE_ACTION_ADDED,
    FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME,
    FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
    FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};

const DRIVE_FIXED: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOpKind {
    Created,
    Deleted,
    Modified,
    Renamed,
}

impl FileOpKind {
    pub fn label(self) -> &'static str {
        match self {
            FileOpKind::Created => "Создан",
            FileOpKind::Deleted => "Удалён",
            FileOpKind::Modified => "Изменён",
            FileOpKind::Renamed => "Переименован",
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileEvent {
    pub time: String,
    pub kind: FileOpKind,
    pub drive: String,
    pub path: String,
    pub size_bytes: Option<u64>,
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

pub fn list_fixed_drives() -> Vec<String> {
    let mut drives = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if (mask & (1 << i)) != 0 {
            let letter = (b'A' + i as u8) as char;
            let root = format!("{}:\\", letter);
            let w = to_wide(&root);
            let dt = unsafe { GetDriveTypeW(PCWSTR(w.as_ptr())) };
            if dt == DRIVE_FIXED {
                drives.push(root);
            }
        }
    }
    drives
}

/// Supervisor loop: (re)spawn a watcher for every fixed drive that is not
/// currently watched, so drives attached after startup (USB HDDs, new
/// partitions) get monitored without a restart. A watcher that died (drive
/// removed, handle open failed) is dropped from the map and retried on a
/// later pass; `watch_drive` itself exits when its drive disappears.
pub fn start_file_monitors(tx: Sender<FileEvent>, paused: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut watchers: HashMap<String, JoinHandle<()>> = HashMap::new();
        loop {
            watchers.retain(|_, handle| !handle.is_finished());
            for drive in list_fixed_drives() {
                if !watchers.contains_key(&drive) {
                    let tx_d = tx.clone();
                    let paused_d = paused.clone();
                    let drive_key = drive.clone();
                    let handle = std::thread::spawn(move || {
                        watch_drive(&drive, tx_d, paused_d);
                    });
                    watchers.insert(drive_key, handle);
                }
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    });
}

fn watch_drive(drive: &str, tx: Sender<FileEvent>, paused: Arc<AtomicBool>) {
    let w = to_wide(drive);
    let handle: HANDLE = unsafe {
        match CreateFileW(
            PCWSTR(w.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        }
    };
    if handle == INVALID_HANDLE_VALUE {
        return;
    }

    let mut buf = vec![0u8; 64 * 1024];
    let mut disconnected = false;
    let mut consecutive_errors: u32 = 0;

    loop {
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            ReadDirectoryChangesW(
                handle,
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE,
                Some(&mut bytes_returned),
                None,
                None,
            )
            .is_ok()
        };
        if !ok || bytes_returned == 0 {
            consecutive_errors += 1;
            // ~5 s of failing reads on a drive that is no longer listed:
            // it was removed, so exit (the supervisor frees the slot and
            // will watch it again if it is re-attached) instead of
            // retrying a dead handle forever.
            if consecutive_errors >= 25 && !list_fixed_drives().iter().any(|d| d == drive) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        consecutive_errors = 0;
        if paused.load(Ordering::Relaxed) {
            continue;
        }

        // One ReadDirectoryChangesW batch arrives pre-coalesced by the
        // kernel, but a single file write still tends to repeat as several
        // MODIFIED entries; collapse repeats within the batch.
        let mut batch_seen_modified: HashSet<String> = HashSet::new();
        let header_size = std::mem::size_of::<FILE_NOTIFY_INFORMATION>();
        let mut offset = 0usize;
        loop {
            if offset.checked_add(header_size).is_none_or(|end| end > bytes_returned as usize) {
                break;
            }
            let info = unsafe { &*(buf.as_ptr().add(offset) as *const FILE_NOTIFY_INFORMATION) };
            let name_len_chars = (info.FileNameLength as usize) / 2;
            // The name must lie inside the returned bytes, not just start
            // inside them.
            let name_end = offset
                .checked_add(header_size)
                .and_then(|o| o.checked_add(name_len_chars * 2));
            if name_end.is_none_or(|end| end > bytes_returned as usize) {
                break;
            }
            let name_slice =
                unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), name_len_chars) };
            let rel = String::from_utf16_lossy(name_slice);
            let full = PathBuf::from(drive).join(&rel);
            let full_str = full.to_string_lossy().into_owned();

            // Skip noisy Windows/temp/log self-writes
            let low = full_str.to_lowercase();
            let skip = low.contains("\\$recycle.bin\\")
                || low.contains("\\system volume information\\")
                || low.ends_with(".tmp")
                || low.contains("statusmonitor_log");

            if !skip {
                let kind = match info.Action {
                    FILE_ACTION_ADDED => Some(FileOpKind::Created),
                    FILE_ACTION_REMOVED => Some(FileOpKind::Deleted),
                    FILE_ACTION_MODIFIED => Some(FileOpKind::Modified),
                    FILE_ACTION_RENAMED_OLD_NAME | FILE_ACTION_RENAMED_NEW_NAME => {
                        Some(FileOpKind::Renamed)
                    }
                    _ => None,
                };
                if let Some(k) = kind {
                    let duplicate_modified = k == FileOpKind::Modified
                        && !batch_seen_modified.insert(full_str.clone());
                    if !duplicate_modified {
                        let size_bytes = if k != FileOpKind::Deleted {
                            std::fs::metadata(&full).ok().filter(|m| m.is_file()).map(|m| m.len())
                        } else {
                            None
                        };
                        if tx
                            .send(FileEvent {
                                time: Local::now().format("%H:%M:%S").to_string(),
                                kind: k,
                                drive: drive.trim_end_matches('\\').to_string(),
                                path: full_str,
                                size_bytes,
                            })
                            .is_err()
                        {
                            disconnected = true;
                            break;
                        }
                    }
                }
            }

            if info.NextEntryOffset == 0 {
                break;
            }
            // A zero/too-small or out-of-buffer step would re-read the same
            // entry forever and flood the channel; stop this batch instead.
            let next = info.NextEntryOffset as usize;
            if next < header_size
                || offset.checked_add(next).is_none_or(|end| end > bytes_returned as usize)
            {
                break;
            }
            offset += next;
        }
        if disconnected {
            break;
        }
    }
    unsafe {
        let _ = CloseHandle(handle);
    }
}
