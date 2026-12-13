#![windows_subsystem = "windows"]

mod device_pnp;
mod file_mon;
mod hid_battery;
mod telemetry;
mod web_server;

use chrono::Local;
use device_pnp::{is_admin, run_pnputil, start_win32_monitor, DeviceEvent};
use eframe::egui::{self, Color32, RichText, Stroke, Vec2};
use file_mon::{start_file_monitors, FileEvent, FileOpKind};
use hid_battery::{poll_all_devices_safe, PollSnapshot};
use std::collections::{HashSet, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use serde::{Deserialize, Serialize};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use telemetry::{TelemetryEngine, TelemetrySnapshot};
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon as TrayIconData, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};
use web_server::start_web_server;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// Unslop Graphite Neutral Ramp + 1 Technical Accent
const BG_BASE: Color32 = Color32::from_rgb(18, 18, 22);
const BG_SURFACE: Color32 = Color32::from_rgb(25, 25, 31);
const BG_ELEVATED: Color32 = Color32::from_rgb(36, 36, 44);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(48, 48, 58);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(232, 233, 238);
const TEXT_MUTED: Color32 = Color32::from_rgb(138, 141, 155);
const ACCENT_BLUE: Color32 = Color32::from_rgb(122, 162, 247);
const ACCENT_GREEN: Color32 = Color32::from_rgb(115, 218, 165);
const ACCENT_RED: Color32 = Color32::from_rgb(240, 113, 120);
const ACCENT_YELLOW: Color32 = Color32::from_rgb(224, 175, 104);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Overview,
    Sensors,
    Files,
    Devices,
    Battery,
    Settings,
}

fn tab_name(tab: ActiveTab) -> &'static str {
    match tab {
        ActiveTab::Overview => "overview",
        ActiveTab::Sensors => "sensors",
        ActiveTab::Files => "files",
        ActiveTab::Devices => "devices",
        ActiveTab::Battery => "battery",
        ActiveTab::Settings => "settings",
    }
}

fn parse_tab(name: &str) -> ActiveTab {
    match name {
        "sensors" => ActiveTab::Sensors,
        "files" => ActiveTab::Files,
        "devices" => ActiveTab::Devices,
        "battery" => ActiveTab::Battery,
        "settings" => ActiveTab::Settings,
        _ => ActiveTab::Overview,
    }
}

/// User settings persisted next to the exe (`statusmonitor_config.json`).
/// Missing fields fall back to `Default` (container-level serde default),
/// out-of-range values are clamped in [`Settings::sanitized`] — a
/// hand-edited or corrupt file must never crash startup or produce absurd
/// runtime values (e.g. a 0 ms poll interval or a NaN overheat threshold).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    always_on_top: bool,
    use_fahrenheit: bool,
    poll_interval_ms: u64,
    tab: Option<String>,
    overheat_enabled: bool,
    overheat_threshold_c: f32,
    overheat_cmd: String,
    overheat_auto_shutdown: bool,
    csv_log_enabled: bool,
    csv_log_interval_secs: u64,
    web_enabled: bool,
    file_filter_created: bool,
    file_filter_deleted: bool,
    file_filter_modified: bool,
    file_filter_renamed: bool,
    batt_interval_mins: u32,
    batt_low_threshold: u8,
    /// `None` = use built-in defaults; `Some` (even empty) is exact.
    plotted_sensors: Option<Vec<String>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            always_on_top: false,
            use_fahrenheit: false,
            poll_interval_ms: 1000,
            tab: None,
            overheat_enabled: false,
            overheat_threshold_c: 90.0,
            overheat_cmd: String::new(),
            overheat_auto_shutdown: false,
            csv_log_enabled: false,
            csv_log_interval_secs: 10,
            web_enabled: false,
            file_filter_created: true,
            file_filter_deleted: true,
            file_filter_modified: true,
            file_filter_renamed: true,
            batt_interval_mins: 5,
            batt_low_threshold: 20,
            plotted_sensors: None,
        }
    }
}

impl Settings {
    fn sanitized(mut self) -> Self {
        self.poll_interval_ms = self.poll_interval_ms.clamp(250, 5000);
        self.csv_log_interval_secs = self.csv_log_interval_secs.clamp(1, 300);
        self.batt_interval_mins = self.batt_interval_mins.clamp(1, 30);
        self.batt_low_threshold = self.batt_low_threshold.clamp(5, 50);
        self.overheat_threshold_c = if self.overheat_threshold_c.is_finite() {
            self.overheat_threshold_c.clamp(60.0, 110.0)
        } else {
            90.0
        };
        self.overheat_cmd = self.overheat_cmd.chars().take(1024).collect();
        if let Some(list) = &mut self.plotted_sensors {
            let mut seen = HashSet::new();
            list.retain(|s| !s.is_empty() && s.len() <= 128 && seen.insert(s.clone()));
            list.truncate(64);
        }
        self
    }
}

fn settings_from_str(text: &str) -> Settings {
    // Windows editors (Notepad, PowerShell `Set-Content -Encoding utf8`)
    // commonly write a UTF-8 BOM, which serde_json rejects.
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    serde_json::from_str::<Settings>(text)
        .unwrap_or_default()
        .sanitized()
}

fn load_settings(path: &Path) -> Settings {
    match std::fs::read_to_string(path) {
        Ok(text) => settings_from_str(&text),
        Err(_) => Settings::default(),
    }
}

/// Write via a temp file + atomic replace (`MoveFileExW` with
/// REPLACE_EXISTING), so a crash mid-save cannot leave a truncated config.
fn save_settings_to(path: &Path, settings: &Settings) {
    use std::os::windows::ffi::OsStrExt;
    let Ok(text) = serde_json::to_string_pretty(settings) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_err() {
        return;
    }
    let wide = |p: &Path| -> Vec<u16> {
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    };
    let (tmp_w, dst_w) = (wide(&tmp), wide(path));
    let replaced = unsafe {
        windows::Win32::Storage::FileSystem::MoveFileExW(
            windows::core::PCWSTR(tmp_w.as_ptr()),
            windows::core::PCWSTR(dst_w.as_ptr()),
            windows::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING
                | windows::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH,
        )
        .is_ok()
    };
    if !replaced {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::rename(&tmp, path);
    }
}

struct StatusMonitorApp {
    exe_dir: PathBuf,
    settings_path: PathBuf,
    last_saved_settings: Settings,
    exit_requested: bool,
    tab: ActiveTab,
    mini_mode: bool,
    always_on_top: bool,
    always_on_top_before_mini: bool,
    use_fahrenheit: bool,
    poll_interval_ms: u64,

    // Telemetry (Core Temp + OHM + Moo0 Sys)
    engine: TelemetryEngine,
    snap: TelemetrySnapshot,
    last_poll: Instant,
    plotted_sensors: HashSet<String>,

    // Overheat protection (Core Temp)
    overheat_enabled: bool,
    overheat_threshold_c: f32,
    overheat_cmd: String,
    overheat_auto_shutdown: bool,
    overheat_active: bool,
    overheat_started_at: Option<Instant>,
    overheat_cmd_ran: bool,
    overheat_shutdown_fired: bool,
    overheat_shutdown_cancelled: bool,

    // CSV Logging (Core Temp / OHM)
    csv_log_enabled: bool,
    csv_log_interval_secs: u64,
    last_csv_log: Instant,

    // Web Server (OHM)
    web_enabled: Arc<AtomicBool>,
    web_port: u16,
    web_json: Arc<Mutex<String>>,

    // File Monitor (Moo0 FileMonitor)
    file_rx: Receiver<FileEvent>,
    file_events: VecDeque<FileEvent>,
    file_paused: Arc<AtomicBool>,
    file_filter_created: bool,
    file_filter_deleted: bool,
    file_filter_modified: bool,
    file_filter_renamed: bool,
    file_search: String,

    // PnP Device Monitor (DeviceMonitor)
    pnp_rx: Receiver<DeviceEvent>,
    pnp_events: VecDeque<DeviceEvent>,
    pnp_search: String,
    pnp_status: String,

    // Battery Monitor (DeviceBatteryMonitor)
    batt_snap: Option<PollSnapshot>,
    batt_rx: Receiver<PollSnapshot>,
    batt_tx: std::sync::mpsc::Sender<PollSnapshot>,
    batt_polling: bool,
    batt_interval_mins: u32,
    batt_low_threshold: u8,
    last_batt_poll: Instant,

    // System Tray
    _tray: Option<TrayIcon>,
    tray_menu_toggle_id: Option<tray_icon::menu::MenuId>,
    tray_menu_mini_id: Option<tray_icon::menu::MenuId>,
    tray_menu_exit_id: Option<tray_icon::menu::MenuId>,
    hidden_to_tray: bool,
    last_tray_tooltip: String,
}

impl StatusMonitorApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_style(&cc.egui_ctx);

        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));

        let settings_path = exe_dir.join("statusmonitor_config.json");
        let settings = load_settings(&settings_path);
        if settings.always_on_top {
            cc.egui_ctx
                .send_viewport_cmd(egui::ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        }

        let mut engine = TelemetryEngine::new();
        let snap = engine.poll(1.0);

        let plotted_sensors = match &settings.plotted_sensors {
            Some(list) => list.iter().cloned().collect(),
            None => {
                let mut defaults = HashSet::new();
                defaults.insert("cpu.total".to_string());
                defaults.insert("ram.pct".to_string());
                defaults.insert("gpu.load".to_string());
                defaults
            }
        };

        // File monitor
        let (file_tx, file_rx) = channel();
        let file_paused = Arc::new(AtomicBool::new(false));
        start_file_monitors(file_tx, file_paused.clone());

        // PnP monitor
        let (pnp_tx, pnp_rx) = channel();
        let pnp_log = exe_dir.join("device_events.log");
        start_win32_monitor(pnp_log, move |evt| {
            let _ = pnp_tx.send(evt);
        });

        // Battery monitor
        let (batt_tx, batt_rx) = channel();
        let btx_init = batt_tx.clone();
        std::thread::spawn(move || {
            let _ = btx_init.send(poll_all_devices_safe());
        });

        // Web server
        let web_enabled = Arc::new(AtomicBool::new(settings.web_enabled));
        let web_json = Arc::new(Mutex::new("{}".to_string()));
        let web_port = 8085u16;
        start_web_server(web_port, web_json.clone(), web_enabled.clone());

        // Tray icon
        let (tray_opt, id_toggle, id_mini, id_exit) = build_tray_icon();

        let mut app = Self {
            exe_dir,
            settings_path: settings_path.clone(),
            last_saved_settings: Settings::default(),
            exit_requested: false,
            tab: settings.tab.as_deref().map(parse_tab).unwrap_or(ActiveTab::Overview),
            mini_mode: false,
            always_on_top: settings.always_on_top,
            always_on_top_before_mini: false,
            use_fahrenheit: settings.use_fahrenheit,
            poll_interval_ms: settings.poll_interval_ms,
            engine,
            snap,
            last_poll: Instant::now(),
            plotted_sensors,
            overheat_enabled: settings.overheat_enabled,
            overheat_threshold_c: settings.overheat_threshold_c,
            overheat_cmd: settings.overheat_cmd,
            overheat_auto_shutdown: settings.overheat_auto_shutdown,
            overheat_active: false,
            overheat_started_at: None,
            overheat_cmd_ran: false,
            overheat_shutdown_fired: false,
            overheat_shutdown_cancelled: false,
            csv_log_enabled: settings.csv_log_enabled,
            csv_log_interval_secs: settings.csv_log_interval_secs,
            last_csv_log: Instant::now(),
            web_enabled,
            web_port,
            web_json,
            file_rx,
            file_events: VecDeque::with_capacity(1500),
            file_paused,
            file_filter_created: settings.file_filter_created,
            file_filter_deleted: settings.file_filter_deleted,
            file_filter_modified: settings.file_filter_modified,
            file_filter_renamed: settings.file_filter_renamed,
            file_search: String::new(),
            pnp_rx,
            pnp_events: VecDeque::with_capacity(500),
            pnp_search: String::new(),
            pnp_status: if is_admin() {
                "Права администратора активны".into()
            } else {
                "Обычные права (для отключения PnP потребуется UAC)".into()
            },
            batt_snap: None,
            batt_rx,
            batt_tx,
            batt_polling: true,
            batt_interval_mins: settings.batt_interval_mins,
            batt_low_threshold: settings.batt_low_threshold,
            last_batt_poll: Instant::now(),
            _tray: tray_opt,
            tray_menu_toggle_id: id_toggle,
            tray_menu_mini_id: id_mini,
            tray_menu_exit_id: id_exit,
            hidden_to_tray: false,
            last_tray_tooltip: String::new(),
        };
        // Baseline for change detection: the state as loaded/applied, so
        // merely starting the app does not rewrite the config file.
        app.last_saved_settings = app.current_settings();
        app
    }

    fn fmt_temp(&self, c: f32) -> String {
        if self.use_fahrenheit {
            format!("{:.1} °F", c * 1.8 + 32.0)
        } else {
            format!("{:.1} °C", c)
        }
    }

    fn current_settings(&self) -> Settings {
        // Sorted: HashSet iteration order must not make equal states
        // compare unequal (that would rewrite the file every frame).
        let mut plotted: Vec<String> = self.plotted_sensors.iter().cloned().collect();
        plotted.sort();
        Settings {
            // While mini mode forces always-on-top, the user's preference
            // is the pre-mini value.
            always_on_top: if self.mini_mode {
                self.always_on_top_before_mini
            } else {
                self.always_on_top
            },
            use_fahrenheit: self.use_fahrenheit,
            poll_interval_ms: self.poll_interval_ms,
            tab: Some(tab_name(self.tab).to_string()),
            overheat_enabled: self.overheat_enabled,
            overheat_threshold_c: self.overheat_threshold_c,
            overheat_cmd: self.overheat_cmd.clone(),
            overheat_auto_shutdown: self.overheat_auto_shutdown,
            csv_log_enabled: self.csv_log_enabled,
            csv_log_interval_secs: self.csv_log_interval_secs,
            web_enabled: self.web_enabled.load(Ordering::Relaxed),
            file_filter_created: self.file_filter_created,
            file_filter_deleted: self.file_filter_deleted,
            file_filter_modified: self.file_filter_modified,
            file_filter_renamed: self.file_filter_renamed,
            batt_interval_mins: self.batt_interval_mins,
            batt_low_threshold: self.batt_low_threshold,
            plotted_sensors: Some(plotted),
        }
    }

    /// Persist settings when (and only when) they changed since the last
    /// save. Called once per frame after background polling, so any UI
    /// mutation from the previous frame is captured — including the frame
    /// in which the user picks "Выход" in the tray.
    fn autosave_settings(&mut self) {
        let cur = self.current_settings();
        if cur != self.last_saved_settings {
            save_settings_to(&self.settings_path, &cur);
            self.last_saved_settings = cur;
        }
    }

    /// Window X / Alt+F4 hides to the tray instead of exiting (real exit is
    /// the tray menu item, see `exit_requested`); without a tray icon the
    /// close proceeds as before.
    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if self.exit_requested {
            return;
        }
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if close_requested && self._tray.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.set_hidden(ctx, true);
        }
    }

    fn trigger_battery_poll(&mut self) {
        if self.batt_polling {
            return;
        }
        self.batt_polling = true;
        let tx = self.batt_tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(poll_all_devices_safe());
        });
    }

    fn set_hidden(&mut self, ctx: &egui::Context, hidden: bool) {
        self.hidden_to_tray = hidden;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(!hidden));
        if !hidden {
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        // Tray menu events
        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if Some(&ev.id) == self.tray_menu_exit_id.as_ref() {
                // Real exit: opt out of the close-to-tray interception.
                self.exit_requested = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else if Some(&ev.id) == self.tray_menu_toggle_id.as_ref() {
                self.set_hidden(ctx, !self.hidden_to_tray);
            } else if Some(&ev.id) == self.tray_menu_mini_id.as_ref() {
                self.toggle_mini_mode(ctx);
            }
        }

        // Double-click on the tray icon toggles visibility, like most
        // tray-resident monitors (the menu item remains the discoverable path).
        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = ev
            {
                self.set_hidden(ctx, !self.hidden_to_tray);
            }
        }

        // Telemetry poll
        let elapsed = self.last_poll.elapsed();
        if elapsed >= Duration::from_millis(self.poll_interval_ms.max(250)) {
            let dt = elapsed.as_secs_f64();
            self.last_poll = Instant::now();
            self.snap = self.engine.poll(dt);

            if self.web_enabled.load(Ordering::Relaxed) {
                if let Ok(json) = serde_json::to_string_pretty(&self.snap) {
                    if let Ok(mut g) = self.web_json.lock() {
                        *g = json;
                    }
                }
            }

            // Core Temp Overheat Protection check
            if self.overheat_enabled {
                let max_t = self
                    .snap
                    .cpu_temp_c
                    .unwrap_or(0.0)
                    .max(self.snap.gpu.temp_c.unwrap_or(0.0));
                if max_t >= self.overheat_threshold_c {
                    if !self.overheat_active {
                        self.overheat_active = true;
                        self.overheat_started_at = Some(Instant::now());
                        self.overheat_cmd_ran = false;
                        self.overheat_shutdown_fired = false;
                        self.overheat_shutdown_cancelled = false;
                    }
                    if !self.overheat_cmd_ran && !self.overheat_cmd.trim().is_empty() {
                        self.overheat_cmd_ran = true;
                        let cmd_str = self.overheat_cmd.trim().to_string();
                        let _ = Command::new("cmd.exe")
                            .args(["/C", &cmd_str])
                            .creation_flags(CREATE_NO_WINDOW)
                            .spawn();
                    }
                    // `overheat_auto_shutdown` is the user's setting; the
                    // fired/cancelled latches are per-activation state.
                    // (Previously firing cleared the setting itself, and
                    // "cancel" in the banner silently rewrote it too.)
                    if self.overheat_auto_shutdown
                        && !self.overheat_shutdown_fired
                        && !self.overheat_shutdown_cancelled
                    {
                        if let Some(st) = self.overheat_started_at {
                            if st.elapsed() >= Duration::from_secs(30) {
                                self.overheat_shutdown_fired = true;
                                let _ = Command::new("shutdown.exe")
                                    .args(["/s", "/t", "5", "/c", "StatusMonitor: Перегрев"])
                                    .creation_flags(CREATE_NO_WINDOW)
                                    .spawn();
                            }
                        }
                    }
                } else {
                    self.overheat_active = false;
                    self.overheat_started_at = None;
                }
            } else {
                self.overheat_active = false;
            }

            // CSV logging
            if self.csv_log_enabled
                && self.last_csv_log.elapsed() >= Duration::from_secs(self.csv_log_interval_secs.max(1))
            {
                self.last_csv_log = Instant::now();
                self.append_csv_log();
            }

            // Update tray tooltip
            if let Some(tray) = &self._tray {
                let cpu_t = self
                    .snap
                    .cpu_temp_c
                    .map(|t| format!(" | {}", self.fmt_temp(t)))
                    .unwrap_or_default();
                let batt_t = self
                    .batt_snap
                    .as_ref()
                    .and_then(|b| b.lowest_percent())
                    .map(|p| format!(" | Bat {}%", p))
                    .unwrap_or_default();
                let tip = format!(
                    "StatusMonitor — CPU {:.0}%{} | RAM {:.0}%{}",
                    self.snap.cpu_total_pct, cpu_t, self.snap.ram_pct, batt_t
                );
                if tip != self.last_tray_tooltip {
                    let _ = tray.set_tooltip(Some(tip.clone()));
                    self.last_tray_tooltip = tip;
                }
            }
        }

        // File events
        while let Ok(fe) = self.file_rx.try_recv() {
            if self.file_events.len() >= 1500 {
                self.file_events.pop_back();
            }
            self.file_events.push_front(fe);
        }

        // PnP events
        while let Ok(pe) = self.pnp_rx.try_recv() {
            if self.pnp_events.len() >= 500 {
                self.pnp_events.pop_back();
            }
            self.pnp_events.push_front(pe);
        }

        // Battery events. A disconnected channel means no poll worker can
        // ever report; clear the flag (and restart the interval) instead of
        // leaving `batt_polling` stuck true with the refresh button dead.
        loop {
            match self.batt_rx.try_recv() {
                Ok(bs) => {
                    self.batt_snap = Some(bs);
                    self.batt_polling = false;
                    self.last_batt_poll = Instant::now();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if self.batt_polling {
                        self.batt_polling = false;
                        self.last_batt_poll = Instant::now();
                    }
                    break;
                }
            }
        }
        if !self.batt_polling
            && self.last_batt_poll.elapsed() >= Duration::from_secs(self.batt_interval_mins as u64 * 60)
        {
            self.trigger_battery_poll();
        }

        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn toggle_mini_mode(&mut self, ctx: &egui::Context) {
        self.mini_mode = !self.mini_mode;
        if self.mini_mode {
            // Preserve the user's "поверх всех окон" choice; mini mode
            // forces it on only while active and restores it on exit.
            // (Previously exiting mini silently cleared the setting.)
            self.always_on_top_before_mini = self.always_on_top;
            self.always_on_top = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(340.0, 220.0)));
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
        } else {
            self.always_on_top = self.always_on_top_before_mini;
            let lvl = if self.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(1240.0, 780.0)));
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(lvl));
        }
    }

    fn append_csv_log(&self) {
        let log_path = self.exe_dir.join("statusmonitor_log.csv");
        let need_header = !log_path.exists();
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
            if need_header {
                let _ = writeln!(f, "Timestamp;CPU%;CPU_MHz;CPU_TempC;RAM%;RAM_GB;GPU_Load%;GPU_TempC;Disk_KBps;Net_RX_KBps;Net_TX_KBps");
            }
            // Missing sensors are written as empty fields, not a fake 0.0
            // that a spreadsheet would happily chart as a real reading.
            fn opt(v: Option<f32>) -> String {
                v.map(|x| format!("{x:.1}")).unwrap_or_default()
            }
            let _ = writeln!(
                f,
                "{};{:.1};{};{};{:.1};{:.2};{};{};{:.1};{:.1};{:.1}",
                Local::now().format("%Y-%m-%d %H:%M:%S"),
                self.snap.cpu_total_pct,
                self.snap.cpu_freq_mhz,
                opt(self.snap.cpu_temp_c),
                self.snap.ram_pct,
                self.snap.ram_used_gb,
                opt(self.snap.gpu.load_pct),
                opt(self.snap.gpu.temp_c),
                self.snap.disk_io_kbps,
                self.snap.net_rx_kbps,
                self.snap.net_tx_kbps,
            );
        }
    }

    fn export_file_events_csv(&self) {
        let p = self.exe_dir.join("file_events_export.csv");
        let mut out = String::from("\u{FEFF}Время;Действие;Диск;Размер;Путь\r\n");
        for ev in &self.file_events {
            let sz = ev.size_bytes.map(|b| b.to_string()).unwrap_or_default();
            out.push_str(&format!("{};{};{};{};\"{}\"\r\n", ev.time, ev.kind.label(), ev.drive, sz, ev.path.replace('"', "\"\"")));
        }
        let _ = std::fs::write(p, out.as_bytes());
    }
}

impl eframe::App for StatusMonitorApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background(ctx);
        self.autosave_settings();
        self.handle_close_request(ctx);

        if self.mini_mode {
            self.draw_mini_mode(ctx);
            return;
        }

        // Top Navigation Bar
        egui::TopBottomPanel::top("top_nav")
            .frame(egui::Frame::none().fill(BG_SURFACE).inner_margin(egui::Margin::symmetric(12.0, 8.0)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("StatusMonitor").strong().size(17.0).color(TEXT_PRIMARY));
                    ui.add_space(14.0);
                    for (t, lbl) in [
                        (ActiveTab::Overview, "Обзор"),
                        (ActiveTab::Sensors, "Сенсоры и графики"),
                        (ActiveTab::Files, "Файлы"),
                        (ActiveTab::Devices, "Устройства PnP"),
                        (ActiveTab::Battery, "Батарея"),
                        (ActiveTab::Settings, "Настройки"),
                    ] {
                        let sel = self.tab == t;
                        let fill = if sel {
                            Color32::from_rgb(42, 52, 74)
                        } else {
                            Color32::from_rgb(32, 32, 42)
                        };
                        let stroke_col = if sel { ACCENT_BLUE } else { BORDER_SUBTLE };
                        let btn = egui::Button::new(
                            RichText::new(lbl)
                                .size(13.5)
                                .color(if sel { Color32::from_rgb(190, 210, 255) } else { TEXT_MUTED }),
                        )
                        .fill(fill)
                        .stroke(Stroke::new(1.0_f32, stroke_col))
                        .rounding(egui::Rounding::same(6.0));
                        if ui.add(btn).clicked() {
                            self.tab = t;
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Мини-виджет").clicked() {
                            self.toggle_mini_mode(ctx);
                        }
                        if ui.button("В трей").clicked() {
                            self.set_hidden(ctx, true);
                        }
                        ui.label(
                            RichText::new(format!(
                                "Uptime: {}",
                                fmt_uptime(self.snap.uptime_secs)
                            ))
                            .size(12.0)
                            .color(TEXT_MUTED),
                        );
                    });
                });
            });

        // Overheat alert banner (Core Temp)
        if self.overheat_active {
            egui::TopBottomPanel::top("overheat_alert")
                .frame(egui::Frame::none().fill(Color32::from_rgb(70, 24, 28)).inner_margin(8.0))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "ВНИМАНИЕ: Перегрев выше {:.0} °C",
                                self.overheat_threshold_c
                            ))
                            .strong()
                            .color(ACCENT_RED),
                        );
                        if self.overheat_auto_shutdown
                            && !self.overheat_shutdown_fired
                            && !self.overheat_shutdown_cancelled
                        {
                            if let Some(st) = self.overheat_started_at {
                                let rem = 30u64.saturating_sub(st.elapsed().as_secs());
                                ui.label(RichText::new(format!("Выключение через {} с", rem)).color(TEXT_PRIMARY));
                            }
                            if ui.button("Отменить выключение").clicked() {
                                self.overheat_shutdown_cancelled = true;
                            }
                        }
                    });
                });
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG_BASE).inner_margin(12.0))
            .show(ctx, |ui| match self.tab {
                ActiveTab::Overview => self.draw_overview(ui),
                ActiveTab::Sensors => self.draw_sensors(ui),
                ActiveTab::Files => self.draw_files(ui),
                ActiveTab::Devices => self.draw_devices(ui),
                ActiveTab::Battery => self.draw_battery(ui),
                ActiveTab::Settings => self.draw_settings(ui, ctx),
            });
    }
}

impl StatusMonitorApp {
    fn draw_mini_mode(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG_BASE).inner_margin(10.0))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("StatusMonitor").strong().size(13.0).color(TEXT_PRIMARY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Развернуть").clicked() {
                            self.toggle_mini_mode(ctx);
                        }
                    });
                });
                ui.separator();
                let gpu_t = self.snap.gpu.temp_c.map(|t| self.fmt_temp(t)).unwrap_or_else(|| "—".into());
                let gpu_l = self.snap.gpu.load_pct.map(|l| format!("{:.0}%", l)).unwrap_or_else(|| "—".into());

                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("CPU: {:.1}%  |  {} MHz{}  |  ", self.snap.cpu_total_pct, self.snap.cpu_freq_mhz, if self.snap.cpu_freq_actual { "" } else { " (база)" })).color(TEXT_PRIMARY));
                    match self.snap.cpu_temp_c {
                        Some(t) => {
                            ui.label(RichText::new(self.fmt_temp(t)).strong().color(temp_color(t)));
                        }
                        None => {
                            ui.label(RichText::new("темп. —").color(TEXT_MUTED));
                        }
                    }
                });
                ui.label(RichText::new(format!("GPU: {}  |  {}", gpu_l, gpu_t)).color(TEXT_PRIMARY));
                ui.label(RichText::new(format!("RAM: {:.1} / {:.1} GB ({:.0}%)", self.snap.ram_used_gb, self.snap.ram_total_gb, self.snap.ram_pct)).color(TEXT_PRIMARY));
                ui.label(RichText::new(format!("Диск: {:.0} KB/s  |  Сеть: ↓{:.0} ↑{:.0} KB/s", self.snap.disk_io_kbps, self.snap.net_rx_kbps, self.snap.net_tx_kbps)).size(11.5).color(TEXT_MUTED));
                ui.add_space(4.0);
                let bn_col = if self.snap.bottleneck == "Нет узкого места" { ACCENT_GREEN } else { ACCENT_YELLOW };
                ui.label(RichText::new(format!("Узкое место: {} ({})", self.snap.bottleneck, self.snap.main_villain)).size(11.5).color(bn_col));
                if let Some(low) = self.batt_snap.as_ref().and_then(|b| b.lowest_percent()) {
                    ui.label(RichText::new(format!("Мин. батарея периферии: {}%", low)).size(11.5).color(if low <= self.batt_low_threshold { ACCENT_RED } else { TEXT_MUTED }));
                }
            });
    }

    fn draw_overview(&self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            // Bottleneck & Villain banner (Moo0 SystemMonitor)
            card_frame(ui, |ui| {
                ui.horizontal(|ui| {
                    let bn_col = if self.snap.bottleneck == "Нет узкого места" {
                        ACCENT_GREEN
                    } else {
                        ACCENT_YELLOW
                    };
                    ui.label(RichText::new("●").size(13.0).color(bn_col));
                    ui.label(RichText::new("Узкое место:").size(13.0).color(TEXT_MUTED));
                    ui.label(RichText::new(&self.snap.bottleneck).size(13.0).strong().color(bn_col));
                    ui.label(RichText::new("главный процесс:").size(13.0).color(TEXT_MUTED));
                    ui.label(RichText::new(truncate_str(&self.snap.main_villain, 42)).size(13.0).strong().color(TEXT_PRIMARY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(format!("{} · {}", self.snap.computer_name, self.snap.os_version)).size(12.0).color(TEXT_MUTED));
                    });
                });
            });
            ui.add_space(10.0);

            // KPI tiles: big numbers, load bars, sparklines — scannable at a glance.
            // Gaps between tiles are add_space(10) PLUS egui's automatic
            // item_spacing (8) — budget both or the row overflows the window.
            let tile_w = ((ui.available_width() - 54.0) / 4.0).max(250.0);
            ui.horizontal_wrapped(|ui| {
                // CPU
                tile(ui, tile_w, |ui| {
                    kicker(ui, "ПРОЦЕССОР");
                    ui.horizontal(|ui| {
                        big_text(ui, &format!("{:.1}%", self.snap.cpu_total_pct), TEXT_PRIMARY);
                        ui.vertical(|ui| {
                            ui.label(RichText::new(format!("{} MHz{}", self.snap.cpu_freq_mhz, if self.snap.cpu_freq_actual { "" } else { " · база" })).size(13.0).color(TEXT_PRIMARY));
                            ui.label(RichText::new(format!("{} физ. · {} лог. ядра", self.snap.cpu_physical_cores, self.snap.cpu_logical_cores)).size(11.5).color(TEXT_MUTED));
                        });
                    });
                    quota_bar(ui, self.snap.cpu_total_pct / 100.0, load_color(self.snap.cpu_total_pct));
                    match self.snap.cpu_temp_c {
                        Some(t) => kv_row(ui, "Температура", &self.fmt_temp(t), temp_color(t)),
                        None => {
                            kv_row(ui, "Температура", "нет данных", TEXT_MUTED);
                            ui.label(RichText::new("источник: MSI Afterburner / AIDA64 (shared memory) или запуск от админа (WMI)").size(10.5).color(TEXT_MUTED));
                        }
                    }
                    sensor_spark(ui, &self.snap, "cpu.total", ACCENT_BLUE, Some(100.0));
                    ui.label(RichText::new(truncate_str(&self.snap.cpu_brand, 36)).size(11.0).color(TEXT_MUTED));
                    if !self.snap.cpu_per_core_pct.is_empty() {
                        ui.add_space(2.0);
                        ui.horizontal_wrapped(|ui| {
                            for (idx, &u) in self.snap.cpu_per_core_pct.iter().enumerate() {
                                ui.label(RichText::new(format!("C{}: {:.0}%", idx, u)).size(11.5).color(load_color(u)));
                            }
                        });
                    }
                });
                ui.add_space(10.0);

                // GPU
                tile(ui, tile_w, |ui| {
                    kicker(ui, "ВИДЕОКАРТА");
                    let gname = if self.snap.gpu.name.is_empty() { "Определение..." } else { &self.snap.gpu.name };
                    ui.label(RichText::new(truncate_str(gname, 38)).size(11.5).color(TEXT_MUTED));
                    ui.horizontal(|ui| {
                        big_text(ui, &self.snap.gpu.load_pct.map(|v| format!("{:.0}%", v)).unwrap_or_else(|| "—".into()), TEXT_PRIMARY);
                        ui.vertical(|ui| {
                            match self.snap.gpu.temp_c {
                                Some(t) => {
                                    ui.label(RichText::new(self.fmt_temp(t)).size(15.0).strong().color(temp_color(t)));
                                }
                                None => {
                                    ui.label(RichText::new("темп. —").size(12.5).color(TEXT_MUTED));
                                }
                            }
                            ui.label(RichText::new(self.snap.gpu.core_mhz.map(|v| format!("{:.0} MHz ядро", v)).unwrap_or_else(|| "— MHz".into())).size(11.5).color(TEXT_MUTED));
                        });
                    });
                    if let Some(l) = self.snap.gpu.load_pct {
                        quota_bar(ui, l / 100.0, load_color(l));
                    }
                    let vram = match (self.snap.gpu.vram_used_mb, self.snap.gpu.vram_total_mb) {
                        (Some(u), Some(tot)) => format!("{:.0} / {:.0} MB", u, tot),
                        _ => "—".into(),
                    };
                    kv_row(ui, "VRAM", &vram, TEXT_PRIMARY);
                    kv_row(ui, "Ядро / память", &format!("{} · {}", self.snap.gpu.core_mhz.map(|v| format!("{:.0} MHz", v)).unwrap_or_else(|| "—".into()), self.snap.gpu.mem_mhz.map(|v| format!("{:.0} MHz", v)).unwrap_or_else(|| "—".into())), TEXT_MUTED);
                    kv_row(ui, "Вентилятор", &self.snap.gpu.fan_pct.map(|v| format!("{:.0}%", v)).unwrap_or_else(|| "—".into()), TEXT_MUTED);
                    kv_row(ui, "Питание", &self.snap.gpu.power_w.map(|v| format!("{:.1} W", v)).unwrap_or_else(|| "—".into()), TEXT_MUTED);
                    sensor_spark(ui, &self.snap, "gpu.load", ACCENT_GREEN, Some(100.0));
                });
                ui.add_space(10.0);

                // RAM
                tile(ui, tile_w, |ui| {
                    kicker(ui, "ПАМЯТЬ");
                    ui.horizontal(|ui| {
                        big_text(ui, &format!("{:.1}", self.snap.ram_used_gb), TEXT_PRIMARY);
                        ui.label(RichText::new(format!("/ {:.1} GB", self.snap.ram_total_gb)).size(13.0).color(TEXT_MUTED));
                    });
                    quota_bar(ui, self.snap.ram_pct / 100.0, load_color(self.snap.ram_pct));
                    kv_row(ui, "Загрузка", &format!("{:.1}%", self.snap.ram_pct), TEXT_PRIMARY);
                    kv_row(ui, "Свободно", &format!("{:.1} GB", (self.snap.ram_total_gb - self.snap.ram_used_gb).max(0.0)), TEXT_MUTED);
                    kv_row(ui, "Коммит (RAM+файл)", &format!("{:.1} / {:.1} GB", self.snap.swap_used_gb, self.snap.swap_total_gb), TEXT_MUTED);
                    sensor_spark(ui, &self.snap, "ram.pct", Color32::from_rgb(187, 154, 247), Some(100.0));
                });
                ui.add_space(10.0);

                // Network + disk IO
                tile(ui, tile_w, |ui| {
                    kicker(ui, "СЕТЬ · ДИСКИ");
                    ui.horizontal(|ui| {
                        big_text(ui, &fmt_rate(self.snap.net_rx_kbps + self.snap.net_tx_kbps), TEXT_PRIMARY);
                        ui.vertical(|ui| {
                            ui.label(RichText::new(format!("↓ {}", fmt_rate(self.snap.net_rx_kbps))).size(12.0).color(ACCENT_GREEN));
                            ui.label(RichText::new(format!("↑ {}", fmt_rate(self.snap.net_tx_kbps))).size(12.0).color(ACCENT_BLUE));
                        });
                    });
                    kv_row(ui, "Диски I/O", &fmt_rate(self.snap.disk_io_kbps), TEXT_PRIMARY);
                    sensor_spark(ui, &self.snap, "disk.io", ACCENT_YELLOW, None);
                    ui.label(RichText::new("суммарная активность процессов диска").size(11.0).color(TEXT_MUTED));
                });
            });

            ui.add_space(10.0);

            // Volumes/physical disks + top processes
            let half_w = ((ui.available_width() - 18.0) * 0.5).max(260.0);
            ui.horizontal_wrapped(|ui| {
                tile(ui, half_w, |ui| {
                    kicker(ui, "НАКОПИТЕЛИ И ТОМА");
                    ui.add_space(4.0);
                    if self.snap.volumes.is_empty() {
                        ui.label(RichText::new("нет фиксированных томов").size(12.5).color(TEXT_MUTED));
                    }
                    for v in &self.snap.volumes {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&v.mount).size(13.0).strong().color(TEXT_PRIMARY));
                            ui.label(RichText::new(format!("{} · свободно {:.1} из {:.1} GB", v.fs, v.free_gb, v.total_gb)).size(12.0).color(TEXT_MUTED));
                        });
                        quota_bar(ui, v.used_pct / 100.0, if v.used_pct > 95.0 { ACCENT_RED } else if v.used_pct > 85.0 { ACCENT_YELLOW } else { ACCENT_BLUE });
                        ui.add_space(3.0);
                    }
                    if !self.snap.physical_disks.is_empty() {
                        ui.add_space(4.0);
                        kicker(ui, "ФИЗИЧЕСКИЕ ДИСКИ");
                        ui.add_space(2.0);
                        for pd in &self.snap.physical_disks {
                            let tcol = pd.temp_c.map(temp_color).unwrap_or(TEXT_MUTED);
                            let ttxt = pd.temp_c.map(|t| self.fmt_temp(t)).unwrap_or_else(|| "—".into());
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(truncate_str(&pd.friendly_name, 28)).size(12.5).color(TEXT_PRIMARY));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    ui.label(RichText::new(ttxt).size(12.5).strong().color(tcol));
                                });
                            });
                            let wear = pd.wear_pct.map(|w| format!("износ {}%", w)).unwrap_or_else(|| "износ —".into());
                            ui.label(RichText::new(format!("{} · {}", pd.health, wear)).size(11.0).color(TEXT_MUTED));
                        }
                    }
                });
                ui.add_space(10.0);

                tile(ui, half_w, |ui| {
                    kicker(ui, "ТОП ПРОЦЕССОВ");
                    ui.add_space(4.0);
                    // From the known tile width, not ui.available_width():
                    // inside a card frame that reports the outer scroll
                    // width, which made the columns overflow the tile.
                    // Column gaps are add_space(8) + item_spacing(8) each.
                    let col_w = ((half_w - 28.0 - 32.0) / 3.0).max(150.0);
                    let cpu_rows: Vec<(String, String)> = self.snap.top_cpu.iter()
                        .map(|p| (format!("{} ({})", p.name, p.pid), format!("{:.1}%", p.cpu_pct))).collect();
                    let ram_rows: Vec<(String, String)> = self.snap.top_ram.iter()
                        .map(|p| (format!("{} ({})", p.name, p.pid), format!("{:.0} MB", p.ram_mb))).collect();
                    let disk_rows: Vec<(String, String)> = self.snap.top_disk.iter()
                        .map(|p| (format!("{} ({})", p.name, p.pid), fmt_rate(p.disk_kbps as f64))).collect();
                    ui.horizontal(|ui| {
                        top_column(ui, col_w, "CPU", &cpu_rows);
                        ui.add_space(8.0);
                        top_column(ui, col_w, "RAM", &ram_rows);
                        ui.add_space(8.0);
                        top_column(ui, col_w, "ДИСК I/O", &disk_rows);
                    });
                    ui.add_space(8.0);
                    ui.separator();
                    // Plain labels, not kv_row: right-to-left rows inside
                    // this tile expanded it past the window edge (see
                    // top_column).
                    ui.label(RichText::new(format!("CPU топ-5: {:.1}%", self.snap.top_cpu.iter().map(|p| p.cpu_pct).sum::<f32>())).size(12.5).color(TEXT_MUTED));
                    ui.label(RichText::new(format!("RAM топ-5: {:.0} MB", self.snap.top_ram.iter().map(|p| p.ram_mb).sum::<f32>())).size(12.5).color(TEXT_MUTED));
                    ui.label(RichText::new(format!("Диск I/O топ-5: {}", fmt_rate(self.snap.top_disk.iter().map(|p| p.disk_kbps as f64).sum()))).size(12.5).color(TEXT_MUTED));
                });
            });
        });
    }

    fn draw_sensors(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Сенсоры и графики").size(16.0).strong().color(TEXT_PRIMARY));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Сбросить Min/Max").clicked() {
                    self.engine.reset_min_max();
                }
            });
        });
        if self.snap.cpu_temp_c.is_none() {
            ui.label(
                RichText::new("Температура CPU недоступна: запустите MSI Afterburner или AIDA64 (отдают сенсоры через shared memory) либо приложение от имени администратора (WMI-зона ACPI).")
                    .size(12.5)
                    .color(ACCENT_YELLOW),
            );
        }
        ui.add_space(6.0);

        let half_h = (ui.available_height() * 0.52).max(180.0);
        draw_sensor_plot(ui, &self.snap.sensors, &self.plotted_sensors, half_h);

        ui.add_space(8.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("sensor_table")
                .striped(true)
                .min_col_width(80.0)
                .show(ui, |ui| {
                    ui.label(RichText::new("График").strong().color(TEXT_MUTED));
                    ui.label(RichText::new("Группа").strong().color(TEXT_MUTED));
                    ui.label(RichText::new("Сенсор").strong().color(TEXT_MUTED));
                    ui.label(RichText::new("Мин").strong().color(TEXT_MUTED));
                    ui.label(RichText::new("Текущее").strong().color(TEXT_MUTED));
                    ui.label(RichText::new("Макс").strong().color(TEXT_MUTED));
                    ui.end_row();

                    for s in &self.snap.sensors {
                        let mut checked = self.plotted_sensors.contains(&s.id);
                        if ui.checkbox(&mut checked, "").changed() {
                            if checked {
                                self.plotted_sensors.insert(s.id.clone());
                            } else {
                                self.plotted_sensors.remove(&s.id);
                            }
                        }
                        ui.label(RichText::new(&s.group).size(12.0).color(TEXT_MUTED));
                        ui.label(RichText::new(&s.name).size(12.0).color(TEXT_PRIMARY));
                        ui.label(RichText::new(format!("{:.1} {}", s.min, s.unit)).size(12.0).color(TEXT_MUTED));
                        ui.label(RichText::new(format!("{:.1} {}", s.value, s.unit)).strong().size(12.0).color(ACCENT_BLUE));
                        ui.label(RichText::new(format!("{:.1} {}", s.max, s.unit)).size(12.0).color(TEXT_MUTED));
                        ui.end_row();
                    }
                });
        });
    }

    fn draw_files(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            let paused = self.file_paused.load(Ordering::Relaxed);
            if ui.button(if paused { "Продолжить" } else { "Пауза" }).clicked() {
                self.file_paused.store(!paused, Ordering::Relaxed);
            }
            if ui.button("Очистить").clicked() {
                self.file_events.clear();
            }
            if ui.button("Экспорт CSV").clicked() {
                self.export_file_events_csv();
            }
            ui.separator();
            ui.checkbox(&mut self.file_filter_created, "Создан");
            ui.checkbox(&mut self.file_filter_modified, "Изменён");
            ui.checkbox(&mut self.file_filter_deleted, "Удалён");
            ui.checkbox(&mut self.file_filter_renamed, "Переименован");
            ui.add(egui::TextEdit::singleline(&mut self.file_search).hint_text("Фильтр по пути").desired_width(240.0));
        });
        ui.add_space(6.0);

        let q = self.file_search.trim().to_lowercase();
        let filtered: Vec<&FileEvent> = self
            .file_events
            .iter()
            .filter(|e| match e.kind {
                FileOpKind::Created => self.file_filter_created,
                FileOpKind::Deleted => self.file_filter_deleted,
                FileOpKind::Modified => self.file_filter_modified,
                FileOpKind::Renamed => self.file_filter_renamed,
            })
            .filter(|e| q.is_empty() || e.path.to_lowercase().contains(&q))
            .collect();

        ui.label(RichText::new(format!("Событий: {}", filtered.len())).size(11.5).color(TEXT_MUTED));
        ui.add_space(4.0);

        let row_h = 22.0;
        egui::ScrollArea::vertical().show_rows(ui, row_h, filtered.len(), |ui, range| {
            for idx in range {
                let ev = filtered[idx];
                let col = match ev.kind {
                    FileOpKind::Created => ACCENT_GREEN,
                    FileOpKind::Deleted => ACCENT_RED,
                    FileOpKind::Modified => ACCENT_BLUE,
                    FileOpKind::Renamed => ACCENT_YELLOW,
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&ev.time).size(11.5).color(TEXT_MUTED));
                    ui.label(RichText::new(format!("{:<13}", ev.kind.label())).strong().size(11.5).color(col));
                    let sz = ev.size_bytes.map(|b| format!("({} B)", b)).unwrap_or_default();
                    ui.label(RichText::new(format!("{} {}", ev.path, sz)).size(11.5).color(TEXT_PRIMARY));
                });
            }
        });
    }

    fn draw_devices(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("События PnP / USB / Дребезг контактов").strong().color(TEXT_PRIMARY));
            ui.add(egui::TextEdit::singleline(&mut self.pnp_search).hint_text("Поиск устройства").desired_width(220.0));
            if ui.button("Очистить").clicked() {
                self.pnp_events.clear();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(&self.pnp_status).size(11.5).color(TEXT_MUTED));
            });
        });
        ui.add_space(6.0);

        let q = self.pnp_search.trim().to_lowercase();
        let mut action_pnp: Option<(String, bool)> = None;

        egui::ScrollArea::vertical().show(ui, |ui| {
            for ev in &self.pnp_events {
                if !q.is_empty()
                    && !ev.name.to_lowercase().contains(&q)
                    && !ev.dev_class.to_lowercase().contains(&q)
                    && !ev.hw_id.to_lowercase().contains(&q)
                {
                    continue;
                }
                card_frame(ui, |ui| {
                    ui.horizontal(|ui| {
                        let ev_col = if ev.event_type == "Connected" { ACCENT_GREEN } else { ACCENT_RED };
                        ui.label(RichText::new(&ev.time).size(11.5).color(TEXT_MUTED));
                        ui.label(RichText::new(&ev.event_type).strong().size(12.0).color(ev_col));
                        ui.label(RichText::new(&ev.name).strong().size(12.5).color(TEXT_PRIMARY));
                        if ev.is_flapping {
                            ui.label(RichText::new(format!("ДРЕБЕЗГ ({} за 60с)", ev.recent_flaps_60s)).strong().size(11.5).color(ACCENT_RED));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if !ev.instance_id.is_empty() {
                                if ui.small_button("Откл. PnP").clicked() {
                                    action_pnp = Some((ev.instance_id.clone(), true));
                                }
                                if ui.small_button("Вкл. PnP").clicked() {
                                    action_pnp = Some((ev.instance_id.clone(), false));
                                }
                            }
                        });
                    });
                    ui.label(RichText::new(format!("Класс: {}  |  Производитель: {}  |  ID: {}", ev.dev_class, ev.manufacturer, ev.instance_id)).size(11.0).color(TEXT_MUTED));
                });
                ui.add_space(4.0);
            }
        });

        if let Some((inst, disable)) = action_pnp {
            let res = run_pnputil(&inst, disable, is_admin());
            self.pnp_status = res.message;
        }
    }

    fn draw_battery(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Заряд беспроводных HID и Bluetooth устройств").strong().color(TEXT_PRIMARY));
            if ui.add_enabled(!self.batt_polling, egui::Button::new("Обновить сейчас")).clicked() {
                self.trigger_battery_poll();
            }
            if let Some(bs) = &self.batt_snap {
                ui.label(RichText::new(format!("Обновлено: {}", bs.updated_at)).size(11.5).color(TEXT_MUTED));
            }
        });
        ui.add_space(8.0);

        if let Some(bs) = &self.batt_snap {
            for dev in [&bs.keyboard, &bs.mouse, &bs.headset].into_iter().chain(bs.bluetooth_extras.iter()) {
                card_frame(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&dev.label).strong().size(13.0).color(TEXT_PRIMARY));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if let Some(p) = dev.percent {
                                let col = if p <= self.batt_low_threshold { ACCENT_RED } else { ACCENT_GREEN };
                                // Prefer the full status when it carries more
                                // than the bare percent ("85% (Сон)", "85% (BT)").
                                let txt = if dev.status.starts_with(&format!("{p}%")) {
                                    dev.status.clone()
                                } else {
                                    format!("{p}%")
                                };
                                ui.label(RichText::new(txt).strong().size(14.0).color(col));
                            } else {
                                ui.label(RichText::new(&dev.status).size(12.0).color(TEXT_MUTED));
                            }
                        });
                    });
                });
                ui.add_space(4.0);
            }
        } else {
            ui.label(RichText::new("Опрос устройств...").color(TEXT_MUTED));
        }
    }

    fn draw_settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            card_frame(ui, |ui| {
                ui.label(RichText::new("Общие настройки").strong().color(ACCENT_BLUE));
                ui.checkbox(&mut self.use_fahrenheit, "Отображать температуру в °F (иначе °C)");
                if ui.checkbox(&mut self.always_on_top, "Поверх всех окон").changed() {
                    let lvl = if self.always_on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
                    ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(lvl));
                }
                ui.horizontal(|ui| {
                    ui.label("Интервал опроса (мс):");
                    ui.add(egui::Slider::new(&mut self.poll_interval_ms, 250..=5000));
                });
                ui.horizontal(|ui| {
                    ui.label("Порог низкого заряда батареи (%):");
                    ui.add(egui::Slider::new(&mut self.batt_low_threshold, 5..=50));
                    ui.label("Интервал опроса батареи (мин):");
                    ui.add(egui::Slider::new(&mut self.batt_interval_mins, 1..=30));
                });
            });
            ui.add_space(8.0);

            card_frame(ui, |ui| {
                ui.label(RichText::new("Защита от перегрева (Core Temp)").strong().color(ACCENT_BLUE));
                ui.checkbox(&mut self.overheat_enabled, "Включить защиту от перегрева");
                ui.horizontal(|ui| {
                    ui.label("Порог срабатывания (°C):");
                    ui.add(egui::Slider::new(&mut self.overheat_threshold_c, 60.0..=110.0));
                });
                ui.horizontal(|ui| {
                    ui.label("Команда при перегреве:");
                    ui.add(egui::TextEdit::singleline(&mut self.overheat_cmd).hint_text("например: msg * Перегрев").desired_width(300.0));
                });
                ui.checkbox(&mut self.overheat_auto_shutdown, "Автовыключение ПК через 30с при перегреве");
            });
            ui.add_space(8.0);

            card_frame(ui, |ui| {
                ui.label(RichText::new("Логирование и Веб-сервер (OpenHardwareMonitor)").strong().color(ACCENT_BLUE));
                ui.checkbox(&mut self.csv_log_enabled, "Писать CSV-лог сенсоров (statusmonitor_log.csv)");
                ui.horizontal(|ui| {
                    ui.label("Интервал записи в CSV (сек):");
                    ui.add(egui::Slider::new(&mut self.csv_log_interval_secs, 1..=300));
                });
                let mut web_on = self.web_enabled.load(Ordering::Relaxed);
                if ui.checkbox(&mut web_on, format!("HTTP JSON-сервер на http://127.0.0.1:{}/data.json", self.web_port)).changed() {
                    self.web_enabled.store(web_on, Ordering::Relaxed);
                }
            });
        });
    }
}

fn card_frame(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none()
        .fill(BG_SURFACE)
        .rounding(8.0)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .inner_margin(12.0)
        .show(ui, add_contents);
}

/// Temperature colour scale: green < 70, yellow < 85, orange < 95, red above.
fn temp_color(t: f32) -> Color32 {
    if t >= 95.0 {
        ACCENT_RED
    } else if t >= 85.0 {
        Color32::from_rgb(240, 160, 90)
    } else if t >= 70.0 {
        ACCENT_YELLOW
    } else {
        ACCENT_GREEN
    }
}

fn load_color(pct: f32) -> Color32 {
    if pct >= 85.0 {
        ACCENT_RED
    } else if pct >= 60.0 {
        ACCENT_YELLOW
    } else {
        ACCENT_BLUE
    }
}

/// Human-readable rate from KB/s (KB → MB → GB, no 1024.0 KB/s noise).
fn fmt_rate(kbps: f64) -> String {
    if kbps >= 1024.0 * 1024.0 {
        format!("{:.2} GB/s", kbps / (1024.0 * 1024.0))
    } else if kbps >= 1024.0 {
        format!("{:.1} MB/s", kbps / 1024.0)
    } else {
        format!("{:.0} KB/s", kbps)
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn kicker(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(11.5).strong().color(TEXT_MUTED));
}

/// Fixed-width card used for the KPI tiles and the two-column rows.
fn tile(ui: &mut egui::Ui, width: f32, add_contents: impl FnOnce(&mut egui::Ui)) {
    ui.vertical(|ui| {
        ui.set_width(width);
        card_frame(ui, |ui| {
            ui.set_width((width - 28.0).max(140.0));
            add_contents(ui);
        });
    });
}

fn big_text(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.label(RichText::new(text).size(27.0).strong().color(color));
}

fn quota_bar(ui: &mut egui::Ui, frac: f32, color: Color32) {
    ui.add(
        egui::ProgressBar::new(frac.clamp(0.0, 1.0))
            .desired_width(ui.available_width())
            .desired_height(10.0)
            .fill(color)
            .animate(false),
    );
}

fn kv_row(ui: &mut egui::Ui, label: &str, value: &str, value_color: Color32) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).size(12.5).color(TEXT_MUTED));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(value).size(12.5).strong().color(value_color));
        });
    });
}

fn sparkline(
    ui: &mut egui::Ui,
    history: &VecDeque<[f64; 2]>,
    color: Color32,
    fixed_max: Option<f64>,
) {
    let height = 34.0;
    let width = ui.available_width().max(60.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.line_segment(
        [
            egui::pos2(rect.left(), rect.bottom() - 0.5),
            egui::pos2(rect.right(), rect.bottom() - 0.5),
        ],
        Stroke::new(1.0_f32, BORDER_SUBTLE),
    );
    if history.len() < 2 {
        return;
    }
    let maxv = fixed_max
        .unwrap_or_else(|| history.iter().map(|p| p[1]).fold(0.0f64, f64::max) * 1.15)
        .max(1.0);
    let n = history.len();
    let pts: Vec<egui::Pos2> = history
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let x = rect.left() + (i as f32 / (n - 1) as f32) * rect.width();
            let y = rect.bottom() - ((p[1] / maxv).clamp(0.0, 1.0) as f32) * rect.height();
            egui::pos2(x, y)
        })
        .collect();
    painter.add(egui::Shape::line(pts.clone(), Stroke::new(1.6_f32, color)));
    if let Some(last) = pts.last() {
        painter.circle_filled(*last, 2.5, color);
    }
}

fn sensor_spark(
    ui: &mut egui::Ui,
    snap: &TelemetrySnapshot,
    id: &str,
    color: Color32,
    fixed_max: Option<f64>,
) {
    match snap.sensors.iter().find(|s| s.id == id) {
        Some(s) => sparkline(ui, &s.history, color, fixed_max),
        None => {
            ui.allocate_exact_size(Vec2::new(ui.available_width().max(60.0), 34.0), egui::Sense::hover());
        }
    }
}

fn top_column(ui: &mut egui::Ui, width: f32, title: &str, rows: &[(String, String)]) {
    // Painted into an exactly-allocated rect. Widget layouts here kept
    // escaping the tile: Ui::set_width is a minimum, and right-to-left
    // rows grab the outer scroll width, silently widening the card past
    // the window edge. An exact allocation cannot overflow.
    let row_h = 20.0;
    let header_h = 20.0;
    let height = header_h + (rows.len().max(1) as f32) * row_h;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let font = egui::FontId::proportional(12.0);
    painter.text(
        egui::pos2(rect.left(), rect.top() + header_h * 0.5),
        egui::Align2::LEFT_CENTER,
        title,
        font.clone(),
        TEXT_MUTED,
    );
    if rows.is_empty() {
        painter.text(
            egui::pos2(rect.left(), rect.top() + header_h + row_h * 0.5),
            egui::Align2::LEFT_CENTER,
            "—",
            font,
            TEXT_MUTED,
        );
        return;
    }
    for (i, (name, val)) in rows.iter().enumerate() {
        let y = rect.top() + header_h + (i as f32) * row_h + row_h * 0.5;
        painter.text(
            egui::pos2(rect.left(), y),
            egui::Align2::LEFT_CENTER,
            truncate_str(name, 16),
            font.clone(),
            TEXT_PRIMARY,
        );
        painter.text(
            egui::pos2(rect.right(), y),
            egui::Align2::RIGHT_CENTER,
            val.as_str(),
            font.clone(),
            TEXT_PRIMARY,
        );
    }
}

fn draw_sensor_plot(
    ui: &mut egui::Ui,
    sensors: &[telemetry::SensorRow],
    plotted: &HashSet<String>,
    height: f32,
) {
    let palette = [
        ACCENT_BLUE,
        ACCENT_GREEN,
        ACCENT_YELLOW,
        ACCENT_RED,
        Color32::from_rgb(187, 154, 247),
        Color32::from_rgb(125, 207, 255),
    ];
    let avail_w = ui.available_width().max(200.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, height), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 6.0, BG_SURFACE);
    painter.rect_stroke(rect, 6.0, Stroke::new(1.0_f32, BORDER_SUBTLE));

    let pad = 28.0;
    let plot_rect = rect.shrink2(Vec2::new(pad, 20.0));
    if plot_rect.width() <= 10.0 || plot_rect.height() <= 10.0 {
        return;
    }

    // Subtle 4-row grid
    for i in 0..=4 {
        let y = plot_rect.top() + (i as f32 / 4.0) * plot_rect.height();
        painter.line_segment(
            [egui::pos2(plot_rect.left(), y), egui::pos2(plot_rect.right(), y)],
            Stroke::new(1.0_f32, Color32::from_rgb(32, 32, 40)),
        );
    }

    let active: Vec<&telemetry::SensorRow> = sensors
        .iter()
        .filter(|s| plotted.contains(&s.id) && s.history.len() >= 2)
        .collect();
    if active.is_empty() {
        painter.text(
            plot_rect.center(),
            egui::Align2::CENTER_CENTER,
            "Отметьте сенсоры ниже для отображения на графике",
            egui::FontId::proportional(12.5),
            TEXT_MUTED,
        );
        return;
    }

    // One shared scale only makes sense for a single unit: with mixed units
    // (MHz next to °C next to %) the largest-valued series flattened all
    // others against the bottom. Mixed selections are normalized per
    // sensor instead; the legend always shows the real current value.
    let mixed_units = {
        let mut units = HashSet::new();
        for s in &active {
            units.insert(s.unit.as_str());
        }
        units.len() > 1
    };
    let mut max_y = 100.0f64;
    let mut per_sensor_max: Vec<f64> = Vec::with_capacity(active.len());
    for s in &active {
        let mut m = 0.0f64;
        for &[_, v] in &s.history {
            if v > max_y {
                max_y = v;
            }
            if v > m {
                m = v;
            }
        }
        per_sensor_max.push((m * 1.1).max(1.0));
    }
    max_y = (max_y * 1.1).max(1.0);

    painter.text(
        egui::pos2(rect.left() + 8.0, plot_rect.top()),
        egui::Align2::LEFT_TOP,
        if mixed_units {
            "100%".to_string()
        } else {
            format!("{:.0}", max_y)
        },
        egui::FontId::proportional(10.5),
        TEXT_MUTED,
    );
    painter.text(
        egui::pos2(rect.left() + 8.0, plot_rect.bottom()),
        egui::Align2::LEFT_BOTTOM,
        "0",
        egui::FontId::proportional(10.5),
        TEXT_MUTED,
    );

    for (idx, s) in active.iter().enumerate() {
        let col = palette[idx % palette.len()];
        let n = s.history.len();
        let denom = if mixed_units {
            per_sensor_max.get(idx).copied().unwrap_or(max_y)
        } else {
            max_y
        };
        let mut pts = Vec::with_capacity(n);
        for (i, &[_, v]) in s.history.iter().enumerate() {
            let x = plot_rect.left() + (i as f32 / (n - 1).max(1) as f32) * plot_rect.width();
            let frac = (v / denom).clamp(0.0, 1.0) as f32;
            let y = plot_rect.bottom() - frac * plot_rect.height();
            pts.push(egui::pos2(x, y));
        }
        painter.add(egui::Shape::line(pts, Stroke::new(1.8_f32, col)));
        // Legend pill top-right stacked horizontally
        let lx = plot_rect.left() + 36.0 + (idx as f32) * 165.0;
        if lx + 140.0 < plot_rect.right() {
            painter.text(
                egui::pos2(lx, rect.top() + 5.0),
                egui::Align2::LEFT_TOP,
                format!("▪ {} ({:.1} {})", s.name, s.value, s.unit),
                egui::FontId::proportional(11.0),
                col,
            );
        }
    }
}

fn fmt_uptime(secs: u64) -> String {
    let d = secs / 86400;
    let h = (secs % 86400) / 3600;
    let m = (secs % 3600) / 60;
    if d > 0 {
        format!("{}д {:02}ч {:02}м", d, h, m)
    } else {
        format!("{:02}ч {:02}м", h, m)
    }
}

fn build_tray_icon() -> (
    Option<TrayIcon>,
    Option<tray_icon::menu::MenuId>,
    Option<tray_icon::menu::MenuId>,
    Option<tray_icon::menu::MenuId>,
) {
    let menu = Menu::new();
    let item_toggle = MenuItem::new("Показать / Скрыть", true, None);
    let item_mini = MenuItem::new("Мини-виджет", true, None);
    let item_exit = MenuItem::new("Выход", true, None);
    let id_t = item_toggle.id().clone();
    let id_m = item_mini.id().clone();
    let id_e = item_exit.id().clone();
    let _ = menu.append(&item_toggle);
    let _ = menu.append(&item_mini);
    let _ = menu.append(&item_exit);

    // 16x16 clean slate-blue icon
    let mut rgba = vec![0u8; 16 * 16 * 4];
    for y in 0..16 {
        for x in 0..16 {
            let i = (y * 16 + x) * 4;
            let border = x == 0 || y == 0 || x == 15 || y == 15;
            if border {
                rgba[i] = 48;
                rgba[i + 1] = 48;
                rgba[i + 2] = 58;
            } else if (4..=11).contains(&x) && (4..=11).contains(&y) {
                rgba[i] = 122;
                rgba[i + 1] = 162;
                rgba[i + 2] = 247;
            } else {
                rgba[i] = 25;
                rgba[i + 1] = 25;
                rgba[i + 2] = 31;
            }
            rgba[i + 3] = 255;
        }
    }
    let icon = TrayIconData::from_rgba(rgba, 16, 16).ok();
    let tray = icon.and_then(|ic| {
        TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("StatusMonitor")
            .with_icon(ic)
            .build()
            .ok()
    });
    (tray, Some(id_t), Some(id_m), Some(id_e))
}

fn setup_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    // Windows directory from %SystemRoot% (falling back to %SystemDrive%\Windows),
    // so no absolute drive letter is hardcoded.
    let win_dir = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("SystemDrive")
                .map(|d| PathBuf::from(d).join("Windows"))
        })
        .unwrap_or_else(|| PathBuf::from("Windows"));
    for p in [
        win_dir.join(r"Fonts\segoeui.ttf"),
        win_dir.join(r"Fonts\arial.ttf"),
    ] {
        if let Ok(bytes) = std::fs::read(p) {
            fonts.font_data.insert("win_ui".to_owned(), egui::FontData::from_owned(bytes));
            fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "win_ui".to_owned());
            fonts.families.entry(egui::FontFamily::Monospace).or_default().push("win_ui".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);

    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_SURFACE;
    visuals.panel_fill = BG_BASE;
    visuals.widgets.noninteractive.bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(48, 48, 58);
    visuals.widgets.active.bg_fill = Color32::from_rgb(60, 62, 76);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(122, 162, 247, 50);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT_BLUE);
    visuals.window_rounding = egui::Rounding::same(8.0);
    visuals.widgets.inactive.rounding = egui::Rounding::same(6.0);
    visuals.widgets.hovered.rounding = egui::Rounding::same(6.0);
    visuals.widgets.active.rounding = egui::Rounding::same(6.0);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 7.0);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    // Readable base sizes (the previous 11-12px explicit sizes everywhere
    // made the whole UI feel cramped and hard to scan).
    let body = egui::FontId::new(14.0, egui::FontFamily::Proportional);
    style.text_styles.insert(egui::TextStyle::Body, body.clone());
    style
        .text_styles
        .insert(egui::TextStyle::Button, egui::FontId::new(13.5, egui::FontFamily::Proportional));
    style
        .text_styles
        .insert(egui::TextStyle::Small, egui::FontId::new(12.0, egui::FontFamily::Proportional));
    ctx.set_style(style);
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("StatusMonitor")
            .with_inner_size([1240.0, 780.0])
            .with_min_inner_size([320.0, 200.0]),
        ..Default::default()
    };
    eframe::run_native(
        "StatusMonitor",
        options,
        Box::new(|cc| Ok(Box::new(StatusMonitorApp::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_or_empty_config_falls_back_to_defaults() {
        for text in ["", "not json", "{", "[]", "42"] {
            let s = settings_from_str(text);
            assert_eq!(s, Settings::default(), "input: {text:?}");
        }
    }

    #[test]
    fn partial_config_keeps_present_values_and_defaults_the_rest() {
        // UTF-8 BOM (written by Windows editors) must not break parsing.
        let bom = settings_from_str("\u{FEFF}{\"use_fahrenheit\":true}");
        assert!(bom.use_fahrenheit);
        let s = settings_from_str(r#"{"use_fahrenheit":true,"poll_interval_ms":2000}"#);
        assert!(s.use_fahrenheit);
        assert_eq!(s.poll_interval_ms, 2000);
        assert_eq!(s.csv_log_interval_secs, 10);
        assert!(s.file_filter_created);
        assert_eq!(s.plotted_sensors, None);
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        let s = settings_from_str(
            r#"{"poll_interval_ms":0,"csv_log_interval_secs":99999,
                "batt_interval_mins":0,"batt_low_threshold":250,
                "overheat_threshold_c":500.0}"#,
        );
        assert_eq!(s.poll_interval_ms, 250);
        assert_eq!(s.csv_log_interval_secs, 300);
        assert_eq!(s.batt_interval_mins, 1);
        assert_eq!(s.batt_low_threshold, 50);
        assert_eq!(s.overheat_threshold_c, 110.0);

        let neg = settings_from_str(r#"{"overheat_threshold_c":-40.0}"#);
        assert_eq!(neg.overheat_threshold_c, 60.0);
    }

    #[test]
    fn plotted_sensors_are_deduped_and_capped() {
        let s = settings_from_str(
            r#"{"plotted_sensors":["cpu.total","cpu.total","","ram.pct"]}"#,
        );
        assert_eq!(
            s.plotted_sensors,
            Some(vec!["cpu.total".to_string(), "ram.pct".to_string()])
        );
        // An explicit empty list stays empty (user unchecked everything).
        let s = settings_from_str(r#"{"plotted_sensors":[]}"#);
        assert_eq!(s.plotted_sensors, Some(vec![]));
    }

    #[test]
    fn tab_names_roundtrip() {
        for tab in [
            ActiveTab::Overview,
            ActiveTab::Sensors,
            ActiveTab::Files,
            ActiveTab::Devices,
            ActiveTab::Battery,
            ActiveTab::Settings,
        ] {
            assert_eq!(parse_tab(tab_name(tab)), tab);
        }
        assert_eq!(parse_tab("garbage"), ActiveTab::Overview);
    }

    #[test]
    fn save_then_load_roundtrips_through_disk() {
        let dir = std::env::temp_dir().join(format!(
            "statusmon_cfg_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("statusmonitor_config.json");

        let mut want = Settings {
            use_fahrenheit: true,
            poll_interval_ms: 1500,
            overheat_cmd: "msg * test".into(),
            batt_low_threshold: 33,
            plotted_sensors: Some(vec!["gpu.temp".into()]),
            ..Default::default()
        };
        save_settings_to(&path, &want);
        assert!(path.exists());
        assert!(!path.with_extension("json.tmp").exists());
        assert_eq!(load_settings(&path), want);

        // Overwrite replaces cleanly (atomic replace over existing file).
        want.poll_interval_ms = 3000;
        save_settings_to(&path, &want);
        assert_eq!(load_settings(&path), want);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
