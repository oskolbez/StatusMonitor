# StatusMonitor

A unified Windows system monitor in a single native executable: hardware
telemetry, sensors and charts, top processes, disk/network activity, a
filesystem watcher for all fixed drives, Plug-and-Play (PnP) device event
monitoring, and wireless HID/Bluetooth battery levels — with a system-tray
icon, a compact mini-widget, overheat protection, CSV logging, and an
optional localhost JSON endpoint.

> **Platform:** Windows 10/11, x64 only.
> **UI language:** the in-app labels are in Russian; this README is in English.

## Features

### Overview (`src/main.rs`, `src/telemetry.rs`)

- **CPU** — total and per-core load (via `GetSystemTimes` and
  `NtQuerySystemInformation` / `SystemProcessorPerformanceInformation`),
  brand string and OS name from the registry, physical/logical core counts,
  uptime, and frequency. The nominal frequency comes from
  `CallNtPowerInformation`; an actual measured clock is used when an
  external monitor (below) provides one.
- **GPU** — name, temperature, load, core/memory clocks, fan speed, power
  draw, and VRAM used/total. Primary source is `nvidia-smi`; without it,
  only the adapter name is read (via WMI `Win32_VideoController`).
- **RAM** — used/total RAM and commit (RAM + pagefile) from
  `GlobalMemoryStatusEx`.
- **Volumes and physical disks** — fixed volumes with filesystem type,
  free/total space and usage bars; physical-disk health, wear, and
  temperature where available (via PowerShell `Get-PhysicalDisk` /
  `Get-StorageReliabilityCounter`).
- **Network** — aggregate RX/TX throughput (loopback excluded) from
  `GetIfTable2`.
- **Top processes** — top 5 by CPU, RAM, and disk I/O, sampled with the
  ToolHelp process snapshot plus per-process times, memory, and I/O
  counters.
- **Bottleneck detection** — a banner names the likely bottleneck
  (CPU ≥ 85%, RAM ≥ 88%, GPU ≥ 90%, disk I/O ≥ ~80 MB/s, network ≥ ~25 MB/s)
  and the leading process ("main villain").
- KPI tiles with sparklines for CPU, GPU, RAM, and disk/network activity.

### Sensors & charts

- Every metric becomes a **sensor row** (id, group, name, unit, current /
  min / max, short history) shown in a table with min/max reset.
- Selectable sensors are plotted on a chart. When sensors with different
  units are mixed, each series is normalised individually; with a single
  unit a shared scale is used.
- Sensors whose source stops reporting are dropped after a few missed
  polls instead of displaying a stale value forever.
- **CPU temperature / actual clock sources**, in priority order:
  1. **MSI Afterburner** shared memory (`MAHMSharedMemory`) — by source id,
     with a label-based fallback.
  2. **AIDA64** shared memory (`AIDA64_SensorValues`) — `TCPU` first, then
     other CPU temperature/clock sensors.
  3. **WMI fallback** — `MSAcpi_ThermalZoneTemperature` via PowerShell.
     On many desktops this only answers when running as administrator, and
     the zone may not be the CPU package. If no source is available the UI
     says so explicitly instead of showing a fake reading.

### Files (`src/file_mon.rs`)

- Watches **every fixed drive** recursively with `ReadDirectoryChangesW`
  (created / deleted / modified / renamed, with file size when available).
  A supervisor thread attaches watchers to drives added after startup and
  retires watchers for removed drives.
- Per-kind filters, text search by path, pause/resume, clear, and export
  to CSV. Noisy paths are skipped (`$Recycle.Bin`, `System Volume
  Information`, `*.tmp`, and StatusMonitor's own log). Duplicate
  "modified" events inside one kernel batch are collapsed.
- Keeps the most recent 1,500 events in memory.

### PnP devices (`src/device_pnp.rs`)

- Listens for `WM_DEVICECHANGE` on a hidden window
  (`RegisterDeviceNotification`, all interface classes), covering device
  interfaces and logical volumes.
- Resolves friendly name, manufacturer, and device class from the
  registry (`SYSTEM\CurrentControlSet\Enum\…`), cleaning up INF indirect
  strings, and extracts hardware/instance IDs from device paths.
- **Debouncing:** identical events within 1.5 s are deduplicated; devices
  connecting ≥ 3 times within 60 s are flagged as flapping, with a
  per-session reconnect counter.
- Events are appended to `device_events.log` next to the executable
  (rotated at 2 MB, keeping two backups).
- **Enable/disable a device** from the UI via `pnputil.exe`
  (`/enable-device` / `/disable-device`). When not running elevated, the
  action goes through a UAC (`runas`) prompt; when already elevated,
  `pnputil` runs directly and its real exit code is reported.

### Battery (`src/hid_battery.rs`)

- Enumerates HID endpoints and Bluetooth devices
  (`DEVPKEY_Bluetooth_Battery`, so any Bluetooth device Windows reports a
  percentage for is shown generically).
- Built-in probes for specific hardware (matched by VID/PID):
  - **K98Pro keyboard** (VID `0x3151`, PID `0x5026`) — vendor HID feature
    report `0xF7` returns the charge percentage (and a sleep state).
  - **M-Esport / Bloody mouse** (VID `0x1956`, PID `0x3001` wireless /
    `0x3002` wired) — presence and wired-charging state; the 2.4 GHz
    dongle exposes no percentage.
  - **Graphite 2 headset** (VID `0x4C4A`, PID `0x4155`) — presence over
    2.4 GHz, or the real percentage when connected over Bluetooth.
- Polling interval (1–30 min, default 5) and a low-battery threshold
  (5–50%, default 20%) are configurable; the lowest device percentage is
  shown in the tray tooltip and the mini-widget. Polling runs on a worker
  thread and can never wedge the UI.

### Tray, mini-widget, and window behaviour

- System-tray icon with a live tooltip (CPU %, CPU temp, RAM %, lowest
  battery), a menu (Show/Hide, Mini-widget, Exit), and double-click to
  toggle visibility. Closing the window hides it to the tray; use the
  tray menu to exit.
- **Mini-widget** — a small always-on-top window summarising CPU/GPU/RAM,
  disk/network rates, bottleneck, and lowest battery.

### Overheat protection (optional, off by default)

- When enabled, the maximum of CPU/GPU temperature is compared against a
  threshold (60–110 °C, default 90 °C). On breach a command of your choice
  can be run once (`cmd.exe /C …`), and optional automatic shutdown fires
  after 30 s (`shutdown.exe /s /t 5`) with a cancellable banner.

### Logging, web endpoint, settings

- **CSV sensor log** — appends semicolon-separated rows to
  `statusmonitor_log.csv` next to the executable (configurable interval,
  1–300 s). Missing sensors are written as empty fields, not fake zeroes.
- **HTTP JSON endpoint** (optional, off by default) — serves the current
  telemetry snapshot as JSON at `http://127.0.0.1:8085/data.json`.
  It binds to loopback only and sends no CORS headers.
- **Settings** are stored in `statusmonitor_config.json` next to the
  executable and saved atomically (temp file + `MoveFileExW` replace) only
  when changed. Corrupt or hand-edited files fall back to defaults, and
  out-of-range values are clamped, so a bad config cannot crash startup.
  Persisted settings include °C/°F display, always-on-top, poll interval
  (250–5,000 ms), active tab, overheat options, CSV/web toggles, file
  filters, battery interval/threshold, and plotted sensors.

## Runtime files

All are written **next to the executable**, so run it from a writable
folder (not `C:\Program Files` unless elevated):

| File | Purpose |
| --- | --- |
| `statusmonitor_config.json` | Settings (auto-saved) |
| `statusmonitor_log.csv` | Optional periodic sensor log |
| `file_events_export.csv` | File-event export from the Files tab |
| `device_events.log` (+ `.1`, `.2`) | PnP event log (rotated) |

## Requirements

- Windows 10/11 x64.
- Optional, for richer data:
  - `nvidia-smi` on `PATH` (NVIDIA driver) for GPU telemetry.
  - MSI Afterburner **or** AIDA64 running, for CPU temperature/actual clock.
  - Administrator rights for some WMI temperature readings and for
    enabling/disabling PnP devices without a UAC prompt.
  - PowerShell (`powershell.exe`, built into Windows) for the WMI/storage
    fallbacks.

## Build

Uses the `x86_64-pc-windows-gnullvm` Rust target (LLVM-MinGW):

```powershell
cargo +stable-x86_64-pc-windows-gnullvm build --release --offline
cargo +stable-x86_64-pc-windows-gnullvm test --offline
```

The release binary is produced at `target\release\StatusMonitor.exe`.
It is a native `eframe`/`egui` application — there is no webview or
bundled UI assets folder; the interface is built entirely in code.

> `--offline` assumes the crates are already in your local cargo cache
> (`Cargo.lock` pins exact versions). Drop `--offline` for a networked
> first build.

## Project structure

```
Cargo.toml            package manifest (binary: StatusMonitor)
Cargo.lock            pinned dependencies
src/
  main.rs             GUI, tray, settings, overheat/CSV/web wiring
  telemetry.rs        CPU/RAM/GPU/disk/net/process sensors, bottleneck logic
  file_mon.rs         ReadDirectoryChangesW file watcher (all fixed drives)
  device_pnp.rs       WM_DEVICECHANGE monitor + pnputil enable/disable
  hid_battery.rs      HID + Bluetooth battery polling
  web_server.rs       optional loopback JSON endpoint (127.0.0.1:8085)
```

## Notes & limitations

- Windows-only, x64-only; several probes depend on the optional external
  tools listed above and degrade gracefully (the UI shows "—"/"no data"
  rather than invented values).
- The built-in HID battery probes target the specific VID/PID devices
  listed above; other Bluetooth devices are still covered generically.
- The JSON endpoint exposes host/process telemetry on loopback — that is
  why it is off by default.

## License

MIT — see [LICENSE](LICENSE). Copyright (c) 2026 StatusMonitor contributors.
