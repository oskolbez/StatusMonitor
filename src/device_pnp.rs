use chrono::Local;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
    RegisterDeviceNotificationW, TranslateMessage, UnregisterDeviceNotification,
    DEVICE_NOTIFY_ALL_INTERFACE_CLASSES, DEVICE_NOTIFY_WINDOW_HANDLE, MSG, WM_DEVICECHANGE,
    WNDCLASSW, WS_OVERLAPPED,
};
use winreg::enums::HKEY_LOCAL_MACHINE;
use winreg::RegKey;

const DBT_DEVICEARRIVAL: usize = 0x8000;
const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;
const DBT_DEVTYP_VOLUME: u32 = 0x0002;
const DBT_DEVTYP_DEVICEINTERFACE: u32 = 0x0005;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Maximum size of `device_events.log` before it is rotated.
const LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Number of rotated backups to keep (`device_events.log.1`, `.2`, ...).
const LOG_BACKUPS: usize = 2;
/// Ignore repeated events for the same device within this window.
const DEDUP_WINDOW: Duration = Duration::from_millis(1500);
/// Sliding window used to detect device flapping.
const FLAP_WINDOW: Duration = Duration::from_secs(60);

#[repr(C)]
struct DevBroadcastHdr {
    dbch_size: u32,
    dbch_devicetype: u32,
    dbch_reserved: u32,
}

#[repr(C)]
struct DevBroadcastVolume {
    dbcv_size: u32,
    dbcv_devicetype: u32,
    dbcv_reserved: u32,
    dbcv_unitmask: u32,
    dbcv_flags: u16,
}

#[repr(C)]
struct DevBroadcastDeviceInterfaceW {
    dbcc_size: u32,
    dbcc_devicetype: u32,
    dbcc_reserved: u32,
    dbcc_classguid: [u8; 16],
    dbcc_name: [u16; 1],
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceEvent {
    pub id: u64,
    pub time: String,
    pub date: String,
    pub event_type: String, // "Connected" | "Disconnected"
    pub name: String,
    pub manufacturer: String,
    pub dev_class: String,
    pub hw_id: String,
    pub instance_id: String,
    pub path: String,
    pub reconnect_count: usize,
    pub recent_flaps_60s: usize,
    pub is_flapping: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PnpActionResult {
    pub ok: bool,
    pub needs_admin: bool,
    pub message: String,
}

/// (friendly name, manufacturer, class) from the Enum registry key.
type RegistryLookup = (Option<String>, Option<String>, Option<String>);

struct MonitorRuntime {
    next_id: u64,
    last_dedup: HashMap<(String, String), Instant>,
    session_counts: HashMap<String, usize>,
    recent_window: HashMap<String, VecDeque<Instant>>,
    reg_cache: HashMap<String, RegistryLookup>,
    log_path: PathBuf,
    last_cleanup: Instant,
}

static RUNTIME: OnceLock<Mutex<MonitorRuntime>> = OnceLock::new();
/// Kept outside the runtime mutex so the callback can run without holding the lock.
static CALLBACK: OnceLock<Box<dyn Fn(DeviceEvent) + Send + Sync>> = OnceLock::new();

pub fn translate_class(raw: &str) -> String {
    match raw {
        "Mouse" => "Мышь / Устройство ввода",
        "Keyboard" => "Клавиатура",
        "HIDClass" => "Устройство ввода (HID)",
        "Media" | "AudioEndpoint" => "Аудио / Медиа",
        "DiskDrive" => "Накопитель (Диск)",
        "Volume" => "Том (Дисковый раздел)",
        "USB" => "USB контроллер / устройство",
        "Bluetooth" => "Bluetooth устройство",
        "Net" => "Сетевой адаптер",
        "Display" | "Monitor" => "Дисплей / Графика",
        "Image" | "Camera" => "Камера / Сканер",
        "Printer" => "Принтер / Сканер",
        "WPD" | "WPD / Portable Device" => "Портативное устройство (WPD)",
        "Ports" => "COM / LPT порт",
        other => other,
    }
    .to_string()
}

/// Strip Windows INF indirect resource prefixes like `@usb.inf,%usb\composite.devicedesc%;USB Composite Device`.
pub fn clean_inf_string(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.starts_with('@') {
        if let Some(pos) = trimmed.rfind(';') {
            let after = trimmed[pos + 1..].trim();
            if !after.is_empty() {
                return after.to_string();
            }
        }
    }
    trimmed.to_string()
}

/// Convert `\\?\USB#VID_1234&PID_5678#serial#{guid}` into `USB\VID_1234&PID_5678\serial`.
pub fn extract_instance_id(dev_path: &str) -> String {
    let stripped = dev_path
        .trim_start_matches(r"\\?\")
        .trim_start_matches(r"\??\");
    let parts: Vec<&str> = stripped.split('#').collect();
    if parts.len() >= 3 {
        let mut instance_parts = Vec::new();
        for p in &parts {
            if p.starts_with('{') && p.ends_with('}') {
                break;
            }
            if !p.is_empty() {
                instance_parts.push(*p);
            }
        }
        if instance_parts.len() >= 2 {
            return instance_parts.join("\\");
        }
    }
    String::new()
}

/// Extract VID_XXXX&PID_XXXX or VEN_...&PROD_... or fallback token.
pub fn extract_hw_id(dev_path: &str) -> String {
    let upper = dev_path.to_ascii_uppercase();
    // Look for VID_XXXX&PID_XXXX or VEN_XXXX&DEV_XXXX
    for (k1, k2) in [("VID_", "&PID_"), ("VEN_", "&DEV_")] {
        if let Some(i) = upper.find(k1) {
            let rest = &upper[i..];
            if let Some(j) = rest.find(k2) {
                let end = j + k2.len() + 4;
                // `.get` (not indexing): a malformed path whose 4 chars after
                // the marker are not on a char boundary must not panic.
                if let Some(s) = rest.get(..end) {
                    return s.to_string();
                }
            }
        }
    }
    // Look for VEN_...&PROD_...
    if let Some(i) = upper.find("VEN_") {
        let rest = &upper[i..];
        if let Some(j) = rest.find("&PROD_") {
            let after_prod = &rest[j + 6..];
            let prod_len = after_prod
                .find(['&', '#', '\\'])
                .unwrap_or(after_prod.len());
            return rest[..j + 6 + prod_len].to_string();
        }
    }
    let parts: Vec<&str> = dev_path.split('#').collect();
    if parts.len() >= 3 && parts[2].len() > 3 {
        return parts[2].to_ascii_uppercase();
    }
    if parts.len() >= 2 && parts[1].len() > 3 {
        return parts[1].to_ascii_uppercase();
    }
    "N/A".to_string()
}

/// Decode `DBT_DEVTYP_VOLUME` unitmask into drive letters like `E:, F:`.
pub fn decode_drive_letters(unitmask: u32) -> String {
    let mut letters = Vec::new();
    for bit in 0..26u32 {
        if (unitmask & (1 << bit)) != 0 {
            let ch = (b'A' + bit as u8) as char;
            letters.push(format!("{ch}:"));
        }
    }
    letters.join(", ")
}

fn lookup_registry_device(instance_id: &str) -> RegistryLookup {
    if instance_id.is_empty() {
        return (None, None, None);
    }
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let subkey_path = format!(r"SYSTEM\CurrentControlSet\Enum\{instance_id}");
    let Ok(key) = hklm.open_subkey(&subkey_path) else {
        return (None, None, None);
    };

    let friendly: Option<String> = key
        .get_value::<String, _>("FriendlyName")
        .ok()
        .map(|s| clean_inf_string(&s))
        .filter(|s| !s.is_empty());

    let desc: Option<String> = key
        .get_value::<String, _>("DeviceDesc")
        .ok()
        .map(|s| clean_inf_string(&s))
        .filter(|s| !s.is_empty());

    let mfg: Option<String> = key
        .get_value::<String, _>("Mfg")
        .ok()
        .map(|s| clean_inf_string(&s))
        .filter(|s| !s.is_empty());

    let class: Option<String> = key
        .get_value::<String, _>("Class")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    (friendly.or(desc), mfg, class)
}

fn normalize_dedup_id(hw_id: &str, name: &str) -> String {
    if hw_id.is_empty() || hw_id == "N/A" {
        return name.to_ascii_uppercase();
    }
    let mut s = hw_id.to_ascii_uppercase();
    for marker in ["&MI_", "&REV_"] {
        if let Some(pos) = s.find(marker) {
            s.truncate(pos);
        }
    }
    s
}

fn backup_log_path(log_path: &Path, index: usize) -> PathBuf {
    PathBuf::from(format!("{}.{}", log_path.display(), index))
}

/// Rotate the log once it grows past `LOG_MAX_BYTES`, keeping `LOG_BACKUPS` files.
fn rotate_log_if_needed(log_path: &Path) {
    let Ok(meta) = std::fs::metadata(log_path) else {
        return;
    };
    if meta.len() < LOG_MAX_BYTES {
        return;
    }
    if LOG_BACKUPS == 0 {
        let _ = std::fs::remove_file(log_path);
        return;
    }
    for i in (1..LOG_BACKUPS).rev() {
        let from = backup_log_path(log_path, i);
        let to = backup_log_path(log_path, i + 1);
        if from.exists() {
            let _ = std::fs::remove_file(&to);
            let _ = std::fs::rename(&from, &to);
        }
    }
    let first_backup = backup_log_path(log_path, 1);
    let _ = std::fs::remove_file(&first_backup);
    let _ = std::fs::rename(log_path, first_backup);
}

fn append_log(log_path: &Path, evt: &DeviceEvent) {
    rotate_log_if_needed(log_path);
    let line = format!(
        "[{} {}] [{}] {} | Class: {} | ID: {} | Instance: {}\n",
        evt.date,
        evt.time,
        evt.event_type.to_ascii_uppercase(),
        evt.name,
        evt.dev_class,
        evt.hw_id,
        evt.instance_id
    );
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Registry lookup with a short-lived cache: the mutex is never held during
/// the (potentially slow) registry access.
fn cached_registry_lookup(
    instance_id: &str,
    dev_path: &str,
) -> RegistryLookup {
    let cache_key = if !instance_id.is_empty() {
        instance_id.to_string()
    } else {
        dev_path.to_string()
    };
    if let Some(rt_lock) = RUNTIME.get() {
        if let Ok(rt) = rt_lock.lock() {
            if let Some(cached) = rt.reg_cache.get(&cache_key) {
                return cached.clone();
            }
        }
    }
    let result = lookup_registry_device(instance_id);
    // Only cache positive results: an all-`None` lookup usually means the
    // Enum key/driver was not populated yet at arrival time, and caching
    // that forever would pin the generic fallback name for the session.
    if result.0.is_some() || result.1.is_some() || result.2.is_some() {
        if let Some(rt_lock) = RUNTIME.get() {
            if let Ok(mut rt) = rt_lock.lock() {
                rt.reg_cache.insert(cache_key, result.clone());
            }
        }
    }
    result
}

/// Returns true when an identical event arrived inside the dedup window.
fn should_skip_duplicate(last_seen: Option<Instant>, now: Instant, window: Duration) -> bool {
    matches!(last_seen, Some(prev) if now.duration_since(prev) < window)
}

/// Periodically drop dedup/flap bookkeeping that can no longer affect a
/// decision, so the maps stay proportional to recently-seen devices instead
/// of every device ever seen this session. `session_counts` (the reconnect
/// counters shown to the user) is intentionally kept for the whole session.
fn prune_runtime_maps(rt: &mut MonitorRuntime, now: Instant) {
    rt.last_dedup
        .retain(|_, seen_at| now.checked_duration_since(*seen_at).is_none_or(|d| d <= Duration::from_secs(60)));
    rt.recent_window.values_mut().for_each(|queue| {
        while let Some(front) = queue.front() {
            if now.checked_duration_since(*front).is_none_or(|d| d > FLAP_WINDOW) {
                queue.pop_front();
            } else {
                break;
            }
        }
    });
    rt.recent_window.retain(|_, queue| !queue.is_empty());
    rt.last_cleanup = now;
}

/// Record a flap timestamp, prune entries older than `window`, return the count.
fn record_flap(queue: &mut VecDeque<Instant>, now: Instant, window: Duration) -> usize {
    queue.push_back(now);
    while let Some(front) = queue.front() {
        if now.duration_since(*front) > window {
            queue.pop_front();
        } else {
            break;
        }
    }
    queue.len()
}

fn process_raw_event(
    event_type: &str,
    dev_path: String,
    volume_letters: Option<String>,
) {
    let Some(rt_lock) = RUNTIME.get() else {
        return;
    };

    let mut name = "Устройство PnP / USB".to_string();
    let mut manufacturer = "—".to_string();
    let mut dev_class = "Общее PnP".to_string();
    let hw_id;
    let instance_id;

    if let Some(letters) = volume_letters {
        name = if letters.is_empty() {
            "Логический том".to_string()
        } else {
            format!("Логический диск ({letters})")
        };
        dev_class = "Том (Дисковый раздел)".to_string();
        hw_id = if letters.is_empty() {
            "VOLUME".to_string()
        } else {
            letters
        };
        instance_id = String::new();
    } else {
        hw_id = extract_hw_id(&dev_path);
        instance_id = extract_instance_id(&dev_path);

        let upper = dev_path.to_ascii_uppercase();
        if upper.contains("USB") {
            dev_class = "USB контроллер / устройство".to_string();
        } else if upper.contains("HID") {
            dev_class = "Устройство ввода (HID)".to_string();
        } else if upper.contains("AUDIO") || upper.contains("MMDEVAPI") {
            dev_class = "Аудио / Медиа".to_string();
        } else if upper.contains("STORAGE") || upper.contains("DISK") {
            dev_class = "Накопитель (Диск)".to_string();
        } else if upper.contains("DISPLAY") {
            dev_class = "Дисплей / Графика".to_string();
        } else if upper.contains("BTH") {
            dev_class = "Bluetooth устройство".to_string();
        }

        // Registry lookup happens outside the runtime lock.
        let (reg_name, reg_mfg, reg_class) = cached_registry_lookup(&instance_id, &dev_path);

        if let Some(rn) = reg_name {
            name = rn;
        } else if upper.contains("WPDBUSENUM") {
            name = "USB накопитель / картридер (WPD)".to_string();
            dev_class = "Портативное устройство (WPD)".to_string();
        } else {
            let parts: Vec<&str> = dev_path.split('#').collect();
            if parts.len() >= 2 && !parts[1].is_empty() {
                name = parts[1].replace('_', " ");
            }
        }

        if let Some(rm) = reg_mfg {
            manufacturer = rm;
        }
        if let Some(rc) = reg_class {
            dev_class = translate_class(&rc);
        }
    }

    let now_inst = Instant::now();
    let now_dt = Local::now();

    // Keep the lock scope short: no registry lookups or callbacks in here.
    let (evt, log_path) = {
        let Ok(mut rt) = rt_lock.lock() else {
            return;
        };

        if now_inst.duration_since(rt.last_cleanup) >= Duration::from_secs(60) {
            prune_runtime_maps(&mut rt, now_inst);
        }

        // Deduplicate rapid multi-interface sub-device bursts (< DEDUP_WINDOW)
        let dedup_key = (event_type.to_string(), normalize_dedup_id(&hw_id, &name));
        if should_skip_duplicate(rt.last_dedup.get(&dedup_key).copied(), now_inst, DEDUP_WINDOW) {
            return;
        }
        rt.last_dedup.insert(dedup_key, now_inst);

        // Track total reconnects + sliding flapping window
        let device_key = if !instance_id.is_empty() {
            instance_id.to_ascii_uppercase()
        } else if hw_id != "N/A" {
            hw_id.clone()
        } else {
            name.to_ascii_uppercase()
        };

        let reconnect_count = {
            let entry = rt.session_counts.entry(device_key.clone()).or_insert(0);
            *entry += 1;
            *entry
        };

        let recent_flaps_60s = {
            let queue = rt.recent_window.entry(device_key).or_default();
            record_flap(queue, now_inst, FLAP_WINDOW)
        };

        rt.next_id += 1;
        let evt = DeviceEvent {
            id: rt.next_id,
            time: now_dt.format("%H:%M:%S%.3f").to_string(),
            date: now_dt.format("%Y-%m-%d").to_string(),
            event_type: event_type.to_string(),
            name,
            manufacturer,
            dev_class,
            hw_id,
            instance_id,
            path: dev_path,
            reconnect_count,
            recent_flaps_60s,
            is_flapping: recent_flaps_60s >= 3,
        };
        (evt, rt.log_path.clone())
    };

    append_log(&log_path, &evt);
    if let Some(callback) = CALLBACK.get() {
        callback(evt);
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_DEVICECHANGE && (wparam == DBT_DEVICEARRIVAL || wparam == DBT_DEVICEREMOVECOMPLETE)
    {
        let event_type = if wparam == DBT_DEVICEARRIVAL {
            "Connected"
        } else {
            "Disconnected"
        };

        if lparam != 0 {
            // Read dbch_size first and never form references/slices beyond
            // it: the name scan is capped by the actual broadcast size,
            // not by an assumed NUL within 1024 chars.
            let broadcast_size = unsafe { *(lparam as *const u32) } as usize;
            if broadcast_size >= std::mem::size_of::<DevBroadcastHdr>() {
                let hdr = unsafe { &*(lparam as *const DevBroadcastHdr) };
                if hdr.dbch_devicetype == DBT_DEVTYP_DEVICEINTERFACE {
                    // dbcc_name is variable-length and lives after the fixed header.
                    let name_offset = std::mem::offset_of!(DevBroadcastDeviceInterfaceW, dbcc_name);
                    if broadcast_size >= name_offset {
                        let max_chars = ((broadcast_size - name_offset) / 2).min(1024);
                        let ptr = (lparam as usize + name_offset) as *const u16;
                        let mut len = 0usize;
                        unsafe {
                            while len < max_chars && *ptr.add(len) != 0 {
                                len += 1;
                            }
                            let slice = std::slice::from_raw_parts(ptr, len);
                            let dev_path = String::from_utf16_lossy(slice);
                            process_raw_event(event_type, dev_path, None);
                        }
                    }
                } else if hdr.dbch_devicetype == DBT_DEVTYP_VOLUME
                    && broadcast_size >= std::mem::size_of::<DevBroadcastVolume>()
                {
                    let vol = unsafe { &*(lparam as *const DevBroadcastVolume) };
                    let letters = decode_drive_letters(vol.dbcv_unitmask);
                    process_raw_event(event_type, format!("Volume ({letters})"), Some(letters));
                }
            }
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

pub fn start_win32_monitor<F>(log_path: PathBuf, on_event: F)
where
    F: Fn(DeviceEvent) + Send + Sync + 'static,
{
    let _ = CALLBACK.set(Box::new(on_event));
    let _ = RUNTIME.set(Mutex::new(MonitorRuntime {
        next_id: 0,
        last_dedup: HashMap::new(),
        session_counts: HashMap::new(),
        recent_window: HashMap::new(),
        reg_cache: HashMap::new(),
        log_path,
        last_cleanup: Instant::now(),
    }));

    std::thread::spawn(|| unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = to_wide("DeviceMonitorWin32Listener");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }

        let dbi = DevBroadcastDeviceInterfaceW {
            dbcc_size: std::mem::size_of::<DevBroadcastDeviceInterfaceW>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE,
            dbcc_reserved: 0,
            dbcc_classguid: [0u8; 16],
            dbcc_name: [0u16; 1],
        };

        let h_notify = RegisterDeviceNotificationW(
            hwnd,
            &dbi as *const _ as *const _,
            DEVICE_NOTIFY_WINDOW_HANDLE | DEVICE_NOTIFY_ALL_INTERFACE_CLASSES,
        );

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !h_notify.is_null() {
            UnregisterDeviceNotification(h_notify);
        }
    });
}

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

/// Enable or disable a PnP device via `pnputil.exe`, returning honest status.
pub fn run_pnputil(instance_id: &str, disable: bool, elevated: bool) -> PnpActionResult {
    let target = instance_id.trim();
    if target.is_empty() {
        return PnpActionResult {
            ok: false,
            needs_admin: false,
            message: "У этого события нет Instance ID (например, логический том).".to_string(),
        };
    }
    if target.contains('"') {
        return PnpActionResult {
            ok: false,
            needs_admin: false,
            message: "Некорректный Instance ID устройства.".to_string(),
        };
    }

    let flag = if disable {
        "/disable-device"
    } else {
        "/enable-device"
    };

    // Elevation routing: an already-elevated process runs pnputil directly
    // (and gets its real exit code); only a non-elevated process goes
    // through ShellExecute("runas") to get a UAC prompt. (Previously these
    // branches were swapped: admins got a redundant UAC prompt and
    // non-admins ran pnputil directly to fail with access denied.)
    if !elevated {
        let verb = to_wide("runas");
        let file = to_wide("pnputil.exe");
        let params = to_wide(&format!("{flag} \"{target}\""));
        let res = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                params.as_ptr(),
                std::ptr::null(),
                0, // SW_HIDE
            )
        };
        if (res as isize) > 32 {
            return PnpActionResult {
                ok: true,
                needs_admin: false,
                message: if disable {
                    "Команда отключения отправлена с правами администратора.".to_string()
                } else {
                    "Команда включения отправлена с правами администратора.".to_string()
                },
            };
        }
        return PnpActionResult {
            ok: false,
            needs_admin: true,
            message: "Запрос прав администратора отменён.".to_string(),
        };
    }

    let output = Command::new("pnputil.exe")
        .args([flag, target])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    match output {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let combined = if !stdout.is_empty() { stdout } else { stderr };
            if out.status.success() {
                PnpActionResult {
                    ok: true,
                    needs_admin: false,
                    message: if disable {
                        "Устройство отключено в Windows.".to_string()
                    } else {
                        "Устройство включено в Windows.".to_string()
                    },
                }
            } else {
                // Only reached with elevation already held, so an access
                // denied here is about the device itself, not about UAC.
                let code = out.status.code().unwrap_or(-1);
                PnpActionResult {
                    ok: false,
                    needs_admin: false,
                    message: format!("pnputil вернул код {code}: {combined}"),
                }
            }
        }
        Err(e) => PnpActionResult {
            ok: false,
            needs_admin: false,
            message: format!("Не удалось запустить pnputil: {e}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_instance_and_hw_id_from_usb_path() {
        let p = r"\\?\USB#VID_046D&PID_C547#5&1a2b3c4d&0&2#{a5dcbf10-6530-11d2-901f-00c04fb951ed}";
        assert_eq!(
            extract_instance_id(p),
            r"USB\VID_046D&PID_C547\5&1a2b3c4d&0&2"
        );
        assert_eq!(extract_hw_id(p), "VID_046D&PID_C547");
    }

    #[test]
    fn cleans_inf_indirect_names() {
        assert_eq!(
            clean_inf_string(r"@usb.inf,%usb\composite.devicedesc%;USB Composite Device"),
            "USB Composite Device"
        );
        assert_eq!(clean_inf_string("Logitech G Pro X"), "Logitech G Pro X");
    }

    #[test]
    fn decodes_volume_unitmask() {
        assert_eq!(decode_drive_letters(0b100), "C:");
        assert_eq!(decode_drive_letters((1 << 4) | (1 << 5)), "E:, F:");
    }

    #[test]
    fn device_interface_name_offset_matches_win32_abi() {
        // DWORD size + DWORD type + DWORD reserved + GUID (16 bytes) = 28.
        assert_eq!(
            std::mem::offset_of!(DevBroadcastDeviceInterfaceW, dbcc_name),
            28
        );
    }

    #[test]
    fn dedup_window_uses_injected_time() {
        let t0 = Instant::now();
        let window = Duration::from_millis(1500);

        assert!(!should_skip_duplicate(None, t0, window));
        assert!(should_skip_duplicate(
            Some(t0),
            t0 + Duration::from_millis(500),
            window
        ));
        assert!(!should_skip_duplicate(
            Some(t0),
            t0 + Duration::from_millis(1500),
            window
        ));
    }

    #[test]
    fn flap_window_prunes_old_events() {
        let t0 = Instant::now();
        let window = Duration::from_secs(60);
        let mut queue = VecDeque::new();

        assert_eq!(record_flap(&mut queue, t0, window), 1);
        assert_eq!(
            record_flap(&mut queue, t0 + Duration::from_secs(10), window),
            2
        );
        assert_eq!(
            record_flap(&mut queue, t0 + Duration::from_secs(20), window),
            3
        );
        // A jump of 100s makes every earlier entry older than the 60s window.
        assert_eq!(
            record_flap(&mut queue, t0 + Duration::from_secs(100), window),
            1
        );
    }

    #[test]
    fn prune_drops_stale_dedup_and_flap_entries_but_keeps_session_counts() {
        let now = Instant::now();
        let old = now - Duration::from_secs(300);
        let mut rt = MonitorRuntime {
            next_id: 0,
            last_dedup: HashMap::new(),
            session_counts: HashMap::new(),
            recent_window: HashMap::new(),
            reg_cache: HashMap::new(),
            log_path: PathBuf::new(),
            last_cleanup: old,
        };
        rt.last_dedup.insert(("Connected".into(), "OLD".into()), old);
        rt.last_dedup.insert(("Connected".into(), "NEW".into()), now);
        rt.session_counts.insert("OLD".into(), 7);
        rt.recent_window
            .insert("OLD".into(), VecDeque::from([old, old]));
        rt.recent_window.insert("NEW".into(), VecDeque::from([now]));

        prune_runtime_maps(&mut rt, now);

        assert!(!rt.last_dedup.contains_key(&("Connected".into(), "OLD".into())));
        assert!(rt.last_dedup.contains_key(&("Connected".into(), "NEW".into())));
        assert!(!rt.recent_window.contains_key("OLD"));
        assert!(rt.recent_window.contains_key("NEW"));
        assert_eq!(rt.session_counts.get("OLD"), Some(&7));
        assert_eq!(rt.last_cleanup, now);
    }

    #[test]
    fn rotates_log_when_size_limit_is_reached() {
        let dir = std::env::temp_dir().join(format!(
            "devmon_rotate_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("device_events.log");
        let big = vec![b'x'; LOG_MAX_BYTES as usize + 1];

        std::fs::write(&log_path, &big).unwrap();
        rotate_log_if_needed(&log_path);
        assert!(!log_path.exists());
        assert!(backup_log_path(&log_path, 1).exists());

        std::fs::write(&log_path, &big).unwrap();
        rotate_log_if_needed(&log_path);
        assert!(backup_log_path(&log_path, 1).exists());
        assert!(backup_log_path(&log_path, 2).exists());

        // Small files are left alone.
        std::fs::write(&log_path, b"small").unwrap();
        rotate_log_if_needed(&log_path);
        assert!(log_path.exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
