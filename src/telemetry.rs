use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::{Arc, Mutex};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};
use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS,
};
use windows::Win32::System::Power::{CallNtPowerInformation, ProcessorInformation};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::SystemInformation::{
    GetLogicalProcessorInformation, GetSystemInfo, GetTickCount64, GlobalMemoryStatusEx,
    RelationProcessorCore, MEMORYSTATUSEX, SYSTEM_INFO, SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
};
use windows::Win32::System::Threading::{
    GetProcessIoCounters, GetProcessTimes, GetSystemTimes, OpenProcess, IO_COUNTERS,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
};
use winreg::enums::HKEY_LOCAL_MACHINE;
use winreg::RegKey;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const HISTORY_CAP: usize = 180;
const DRIVE_FIXED: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessorPowerInformation {
    number: u32,
    max_mhz: u32,
    current_mhz: u32,
    mhz_limit: u32,
    max_idle_state: u32,
    current_idle_state: u32,
}

/// Layout of `SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION` (ntdll); the
/// `windows` crate only exposes it behind a non-enabled WDK feature.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessorPerformanceInformation {
    idle_time: i64,
    kernel_time: i64,
    user_time: i64,
    reserved1: [i64; 2],
    reserved2: u32,
}

#[link(name = "ntdll")]
extern "system" {
    fn NtQuerySystemInformation(
        system_information_class: i32,
        system_information: *mut std::ffi::c_void,
        system_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

/// Per-logical-processor (idle, kernel, user) counters in 100ns units via
/// `SystemProcessorPerformanceInformation` (class 8). Empty on failure.
fn read_processor_performance(logical_cores: usize) -> Vec<(u64, u64, u64)> {
    let mut buf = vec![
        ProcessorPerformanceInformation::default();
        logical_cores.max(1)
    ];
    let mut returned: u32 = 0;
    let status = unsafe {
        NtQuerySystemInformation(
            8,
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            (buf.len() * std::mem::size_of::<ProcessorPerformanceInformation>()) as u32,
            &mut returned,
        )
    };
    if status != 0 {
        return Vec::new();
    }
    let count = ((returned as usize) / std::mem::size_of::<ProcessorPerformanceInformation>())
        .min(buf.len());
    buf[..count]
        .iter()
        .map(|p| {
            (
                p.idle_time.max(0) as u64,
                p.kernel_time.max(0) as u64,
                p.user_time.max(0) as u64,
            )
        })
        .collect()
}

/// Busy % per core between two counter samples. KernelTime includes idle
/// time (same convention as `GetSystemTimes`). A missing/failed previous
/// sample yields 0% for every current core ("unknown yet"), not a spike.
fn per_core_percent(
    prev: &[(u64, u64, u64)],
    cur: &[(u64, u64, u64)],
) -> Vec<f32> {
    if prev.len() != cur.len() {
        return vec![0.0; cur.len()];
    }
    prev.iter()
        .zip(cur)
        .map(|(p, c)| {
            let d_idle = c.0.saturating_sub(p.0);
            let total = c.1.saturating_sub(p.1).saturating_add(c.2.saturating_sub(p.2));
            if total == 0 {
                0.0
            } else {
                (((total.saturating_sub(d_idle)) as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
                    as f32
            }
        })
        .collect()
}

/// Physical core count: one `RelationProcessorCore` entry per core in
/// `GetLogicalProcessorInformation`. Falls back to the logical count.
fn read_physical_cores(logical_cores: usize) -> usize {
    let mut buf = vec![SYSTEM_LOGICAL_PROCESSOR_INFORMATION::default(); 512];
    let mut len = (buf.len() * std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>()) as u32;
    let rc = unsafe { GetLogicalProcessorInformation(Some(buf.as_mut_ptr()), &mut len) };
    if rc.is_err() {
        return logical_cores.max(1);
    }
    let count = ((len as usize) / std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>())
        .min(buf.len());
    let physical = buf[..count]
        .iter()
        .filter(|info| info.Relationship == RelationProcessorCore)
        .count();
    if physical == 0 {
        logical_cores.max(1)
    } else {
        physical.min(logical_cores.max(1))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessMetric {
    pub pid: u32,
    pub name: String,
    pub cpu_pct: f32,
    pub ram_mb: f32,
    pub disk_kbps: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskVolumeInfo {
    pub mount: String,
    pub name: String,
    pub fs: String,
    pub total_gb: f64,
    pub free_gb: f64,
    pub used_pct: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhysicalDiskTemp {
    pub friendly_name: String,
    pub temp_c: Option<f32>,
    pub wear_pct: Option<u32>,
    pub health: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GpuTelemetry {
    pub name: String,
    pub temp_c: Option<f32>,
    pub load_pct: Option<f32>,
    pub core_mhz: Option<f32>,
    pub mem_mhz: Option<f32>,
    pub fan_pct: Option<f32>,
    pub power_w: Option<f32>,
    pub vram_used_mb: Option<f32>,
    pub vram_total_mb: Option<f32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SensorRow {
    pub id: String,
    pub group: String,
    pub name: String,
    pub unit: String,
    pub value: f64,
    pub min: f64,
    pub max: f64,
    #[serde(skip)]
    pub history: VecDeque<[f64; 2]>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TelemetrySnapshot {
    pub computer_name: String,
    pub os_version: String,
    pub uptime_secs: u64,
    pub cpu_brand: String,
    pub cpu_physical_cores: usize,
    pub cpu_logical_cores: usize,
    pub cpu_total_pct: f32,
    pub cpu_freq_mhz: u64,
    /// True when `cpu_freq_mhz` is an actual measured clock (from MSI
    /// Afterburner/AIDA64); false means it is only the nominal base
    /// frequency reported by Windows APIs on HWP systems.
    pub cpu_freq_actual: bool,
    pub cpu_per_core_pct: Vec<f32>,
    pub cpu_temp_c: Option<f32>,
    pub ram_used_gb: f64,
    pub ram_total_gb: f64,
    pub ram_pct: f32,
    pub swap_used_gb: f64,
    pub swap_total_gb: f64,
    pub gpu: GpuTelemetry,
    pub net_rx_kbps: f64,
    pub net_tx_kbps: f64,
    pub disk_io_kbps: f64,
    pub volumes: Vec<DiskVolumeInfo>,
    pub physical_disks: Vec<PhysicalDiskTemp>,
    pub top_cpu: Vec<ProcessMetric>,
    pub top_ram: Vec<ProcessMetric>,
    pub top_disk: Vec<ProcessMetric>,
    pub bottleneck: String,
    pub main_villain: String,
    pub sensors: Vec<SensorRow>,
    pub tick_secs: f64,
}

#[derive(Default, Clone)]
struct SlowProbeCache {
    gpu: GpuTelemetry,
    cpu_temp_c: Option<f32>,
    cpu_clock_mhz: Option<f32>,
    physical_disks: Vec<PhysicalDiskTemp>,
}

#[derive(Clone, Copy, Default)]
struct PrevProcSample {
    cpu_100ns: u64,
    io_bytes: u64,
}

pub struct TelemetryEngine {
    computer_name: String,
    os_version: String,
    cpu_brand: String,
    cpu_physical_cores: usize,
    cpu_logical_cores: usize,
    prev_per_core: Vec<(u64, u64, u64)>,
    updated_sensors: HashSet<String>,
    sensor_absent: HashMap<String, u32>,
    prev_idle: u64,
    prev_kernel: u64,
    prev_user: u64,
    prev_rx_bytes: u64,
    prev_tx_bytes: u64,
    prev_procs: HashMap<u32, PrevProcSample>,
    sensors: HashMap<String, SensorRow>,
    sensor_order: Vec<String>,
    slow_cache: Arc<Mutex<SlowProbeCache>>,
    tick_counter: f64,
}

fn ft_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

fn read_cpu_brand_reg() -> String {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    hklm.open_subkey(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0")
        .and_then(|k| k.get_value::<String, _>("ProcessorNameString"))
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "CPU".into())
}

fn read_os_name_reg() -> String {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    hklm.open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion")
        .and_then(|k| k.get_value::<String, _>("ProductName"))
        .unwrap_or_else(|_| "Windows".into())
}

fn read_system_times() -> (u64, u64, u64) {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        let _ = GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user));
    }
    (ft_to_u64(idle), ft_to_u64(kernel), ft_to_u64(user))
}

fn read_net_bytes() -> (u64, u64) {
    let mut table_ptr: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    let mut rx = 0u64;
    let mut tx = 0u64;
    unsafe {
        if GetIfTable2(&mut table_ptr).is_ok() && !table_ptr.is_null() {
            let num = (*table_ptr).NumEntries as usize;
            let rows = std::slice::from_raw_parts((*table_ptr).Table.as_ptr(), num);
            for r in rows {
                // Skip software loopback (Type 24)
                if r.Type != 24 {
                    rx = rx.saturating_add(r.InOctets);
                    tx = tx.saturating_add(r.OutOctets);
                }
            }
            FreeMibTable(table_ptr as *const _);
        }
    }
    (rx, tx)
}

fn read_cpu_freq_mhz(logical_cores: usize) -> u64 {
    let count = logical_cores.max(1);
    let mut buf = vec![ProcessorPowerInformation::default(); count];
    let bytes = (count * std::mem::size_of::<ProcessorPowerInformation>()) as u32;
    let rc = unsafe {
        CallNtPowerInformation(
            ProcessorInformation,
            None,
            0,
            Some(buf.as_mut_ptr() as *mut _),
            bytes,
        )
    };
    if rc.0 == 0 && !buf.is_empty() {
        // Peak reported current clock across cores (core 0 alone is often
        // parked/idle). On Intel HWP firmware this is still only the
        // nominal base frequency — actual clock comes from the external
        // monitors' shared memory when available (see probe_cpu_sources).
        let cur = buf.iter().map(|p| p.current_mhz).max().unwrap_or(0);
        if cur > 0 {
            cur as u64
        } else {
            buf.iter().map(|p| p.max_mhz).max().unwrap_or(0) as u64
        }
    } else {
        0
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn read_volumes() -> Vec<DiskVolumeInfo> {
    let mut out = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if (mask & (1 << i)) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let mount = format!("{}:\\", letter);
        let w = to_wide(&mount);
        let dt = unsafe { GetDriveTypeW(PCWSTR(w.as_ptr())) };
        if dt != DRIVE_FIXED {
            continue;
        }
        let mut free_avail = 0u64;
        let mut total_bytes = 0u64;
        let mut total_free = 0u64;
        unsafe {
            if GetDiskFreeSpaceExW(
                PCWSTR(w.as_ptr()),
                Some(&mut free_avail),
                Some(&mut total_bytes),
                Some(&mut total_free),
            )
            .is_err()
            {
                continue;
            }
        }
        let mut vol_name = [0u16; 128];
        let mut fs_name = [0u16; 64];
        unsafe {
            let _ = GetVolumeInformationW(
                PCWSTR(w.as_ptr()),
                Some(&mut vol_name),
                None,
                None,
                None,
                Some(&mut fs_name),
            );
        }
        let vname = String::from_utf16_lossy(&vol_name)
            .trim_end_matches('\0')
            .to_string();
        let fs = String::from_utf16_lossy(&fs_name)
            .trim_end_matches('\0')
            .to_string();
        let total_gb = total_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        let free_gb = free_avail as f64 / (1024.0 * 1024.0 * 1024.0);
        let used_pct = if total_gb > 0.0 {
            (((total_gb - free_gb) / total_gb) * 100.0) as f32
        } else {
            0.0
        };
        out.push(DiskVolumeInfo {
            mount,
            name: vname,
            fs,
            total_gb,
            free_gb,
            used_pct,
        });
    }
    out
}

impl TelemetryEngine {
    pub fn new() -> Self {
        let mut sys_info = SYSTEM_INFO::default();
        unsafe { GetSystemInfo(&mut sys_info) };
        let cpu_logical_cores = (sys_info.dwNumberOfProcessors as usize).max(1);
        let (prev_idle, prev_kernel, prev_user) = read_system_times();
        let (prev_rx_bytes, prev_tx_bytes) = read_net_bytes();
        let slow_cache = Arc::new(Mutex::new(SlowProbeCache::default()));

        let slow_ref = slow_cache.clone();
        // Publish each probe as soon as it finishes: probe_gpu is fast
        // (nvidia-smi) while the PowerShell probes take seconds — batching
        // all three behind one lock made the GPU tile sit on "detecting…"
        // for most of the first cycle.
        std::thread::spawn(move || loop {
            let gpu = probe_gpu();
            if let Ok(mut g) = slow_ref.lock() {
                g.gpu = gpu;
            }
            let (cpu_temp, cpu_clock) = probe_cpu_sources();
            if cpu_temp.is_some() || cpu_clock.is_some() {
                if let Ok(mut g) = slow_ref.lock() {
                    if cpu_temp.is_some() {
                        g.cpu_temp_c = cpu_temp;
                    }
                    if cpu_clock.is_some() {
                        g.cpu_clock_mhz = cpu_clock;
                    }
                }
            }
            let pdisks = probe_physical_disks();
            if !pdisks.is_empty() {
                if let Ok(mut g) = slow_ref.lock() {
                    g.physical_disks = pdisks;
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(3));
        });

        Self {
            computer_name: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into()),
            os_version: read_os_name_reg(),
            cpu_brand: read_cpu_brand_reg(),
            cpu_physical_cores: read_physical_cores(cpu_logical_cores),
            cpu_logical_cores,
            prev_per_core: read_processor_performance(cpu_logical_cores),
            updated_sensors: HashSet::new(),
            sensor_absent: HashMap::new(),
            prev_idle,
            prev_kernel,
            prev_user,
            prev_rx_bytes,
            prev_tx_bytes,
            prev_procs: HashMap::new(),
            sensors: HashMap::new(),
            sensor_order: Vec::new(),
            slow_cache,
            tick_counter: 0.0,
        }
    }

    pub fn poll(&mut self, dt_secs: f64) -> TelemetrySnapshot {
        let dt = dt_secs.max(0.1);
        self.tick_counter += dt;
        self.updated_sensors.clear();

        // Per-core busy % (counters double as the next poll's baseline).
        let cur_per_core = read_processor_performance(self.cpu_logical_cores);
        let cpu_per_core_pct = per_core_percent(&self.prev_per_core, &cur_per_core);
        if !cur_per_core.is_empty() {
            self.prev_per_core = cur_per_core;
        }

        // CPU total %
        let (idle, kernel, user) = read_system_times();
        let d_idle = idle.saturating_sub(self.prev_idle);
        let d_kernel = kernel.saturating_sub(self.prev_kernel);
        let d_user = user.saturating_sub(self.prev_user);
        self.prev_idle = idle;
        self.prev_kernel = kernel;
        self.prev_user = user;
        let total_sys = d_kernel.saturating_add(d_user);
        let cpu_total_pct = if total_sys > 0 {
            (((total_sys.saturating_sub(d_idle)) as f64 / total_sys as f64) * 100.0)
                .clamp(0.0, 100.0) as f32
        } else {
            0.0
        };
        let nt_freq_mhz = read_cpu_freq_mhz(self.cpu_logical_cores);


        // RAM + Pagefile
        let mut mem = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        unsafe { let _ = GlobalMemoryStatusEx(&mut mem); }
        let ram_total_gb = mem.ullTotalPhys as f64 / (1024.0 * 1024.0 * 1024.0);
        let ram_avail_gb = mem.ullAvailPhys as f64 / (1024.0 * 1024.0 * 1024.0);
        let ram_used_gb = (ram_total_gb - ram_avail_gb).max(0.0);
        let ram_pct = mem.dwMemoryLoad as f32;
        let swap_total_gb = mem.ullTotalPageFile as f64 / (1024.0 * 1024.0 * 1024.0);
        let swap_avail_gb = mem.ullAvailPageFile as f64 / (1024.0 * 1024.0 * 1024.0);
        let swap_used_gb = (swap_total_gb - swap_avail_gb).max(0.0);

        // Network RX / TX
        let (rx_now, tx_now) = read_net_bytes();
        let net_rx_kbps = (rx_now.saturating_sub(self.prev_rx_bytes) as f64 / 1024.0) / dt;
        let net_tx_kbps = (tx_now.saturating_sub(self.prev_tx_bytes) as f64 / 1024.0) / dt;
        self.prev_rx_bytes = rx_now;
        self.prev_tx_bytes = tx_now;

        let volumes = read_volumes();
        let slow = self.slow_cache.lock().map(|g| g.clone()).unwrap_or_default();
        let cpu_temp_c = slow.cpu_temp_c;
        // Prefer the driver-backed actual clock; fall back to the nominal
        // NtPowerInformation frequency (flagged as not-actual in the UI).
        let (cpu_freq_mhz, cpu_freq_actual) = match slow.cpu_clock_mhz {
            Some(c) if (300.0..=9000.0).contains(&c) => (c.round() as u64, true),
            _ => (nt_freq_mhz, false),
        };

        // Processes -> Villains (CPU, RAM, Disk I/O)
        let mut procs = Vec::new();
        let mut new_prev_procs = HashMap::new();
        let mut total_disk_io_kbps = 0.0f64;
        let sys_100ns_total = (total_sys as f64).max(1.0);

        unsafe {
            if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
                let mut pe = PROCESSENTRY32W {
                    dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                    ..Default::default()
                };
                if Process32FirstW(snap, &mut pe).is_ok() {
                    loop {
                        let pid = pe.th32ProcessID;
                        if pid > 0 {
                            let name_end = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                            let pname = String::from_utf16_lossy(&pe.szExeFile[..name_end]);
                            if let Ok(hp) = OpenProcess(
                                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ,
                                false,
                                pid,
                            ) {
                                let (cpu_100ns, ram_mb, io_bytes) = sample_process(hp);
                                let _ = CloseHandle(hp);
                                let prev = self.prev_procs.get(&pid).copied().unwrap_or_default();
                                let d_cpu = cpu_100ns.saturating_sub(prev.cpu_100ns);
                                let d_io = io_bytes.saturating_sub(prev.io_bytes);
                                let cpu_pct = if self.prev_procs.contains_key(&pid) {
                                    ((d_cpu as f64 / sys_100ns_total) * 100.0).clamp(0.0, 100.0) as f32
                                } else {
                                    0.0
                                };
                                let disk_kbps = if self.prev_procs.contains_key(&pid) {
                                    (d_io as f64 / 1024.0) / dt
                                } else {
                                    0.0
                                };
                                total_disk_io_kbps += disk_kbps;
                                new_prev_procs.insert(pid, PrevProcSample { cpu_100ns, io_bytes });
                                procs.push(ProcessMetric {
                                    pid,
                                    name: pname,
                                    cpu_pct,
                                    ram_mb,
                                    disk_kbps: disk_kbps as f32,
                                });
                            }
                        }
                        if Process32NextW(snap, &mut pe).is_err() {
                            break;
                        }
                    }
                }
                let _ = CloseHandle(snap);
            }
        }
        self.prev_procs = new_prev_procs;

        let mut top_cpu = procs.clone();
        top_cpu.sort_by(|a, b| b.cpu_pct.total_cmp(&a.cpu_pct));
        top_cpu.truncate(5);

        let mut top_ram = procs.clone();
        top_ram.sort_by(|a, b| b.ram_mb.total_cmp(&a.ram_mb));
        top_ram.truncate(5);

        let mut top_disk = procs;
        top_disk.sort_by(|a, b| b.disk_kbps.total_cmp(&a.disk_kbps));
        top_disk.truncate(5);

        let (bottleneck, main_villain) = detect_bottleneck(
            cpu_total_pct,
            ram_pct,
            slow.gpu.load_pct.unwrap_or(0.0),
            total_disk_io_kbps,
            net_rx_kbps + net_tx_kbps,
            top_cpu.first(),
            top_ram.first(),
            top_disk.first(),
        );

        let t = self.tick_counter;
        self.push_sensor("cpu.total", "CPU", "Загрузка CPU", "%", cpu_total_pct as f64, t);
        self.push_sensor("cpu.clock", "CPU", "Частота CPU", "MHz", cpu_freq_mhz as f64, t);
        if let Some(ct) = cpu_temp_c {
            self.push_sensor("cpu.temp", "CPU", "Температура CPU", "°C", ct as f64, t);
        }
        self.push_sensor("ram.pct", "Память", "Загрузка RAM", "%", ram_pct as f64, t);
        self.push_sensor("ram.used", "Память", "Использовано RAM", "GB", ram_used_gb, t);
        if let Some(gt) = slow.gpu.temp_c {
            self.push_sensor("gpu.temp", "GPU", "Температура GPU", "°C", gt as f64, t);
        }
        if let Some(gl) = slow.gpu.load_pct {
            self.push_sensor("gpu.load", "GPU", "Загрузка GPU", "%", gl as f64, t);
        }
        if let Some(gc) = slow.gpu.core_mhz {
            self.push_sensor("gpu.clock", "GPU", "Частота ядра GPU", "MHz", gc as f64, t);
        }
        if let Some(gp) = slow.gpu.power_w {
            self.push_sensor("gpu.power", "GPU", "Мощность GPU", "W", gp as f64, t);
        }
        if let Some(gf) = slow.gpu.fan_pct {
            self.push_sensor("gpu.fan", "GPU", "Вентилятор GPU", "%", gf as f64, t);
        }
        self.push_sensor("disk.io", "Диски", "Активность дисков (I/O)", "KB/s", total_disk_io_kbps, t);
        for pd in &slow.physical_disks {
            if let Some(dt_c) = pd.temp_c {
                self.push_sensor(
                    &format!("disk.temp.{}", pd.friendly_name),
                    "Диски",
                    &format!("Темп. {}", pd.friendly_name),
                    "°C",
                    dt_c as f64,
                    t,
                );
            }
        }
        self.push_sensor("net.rx", "Сеть", "Входящий трафик (RX)", "KB/s", net_rx_kbps, t);
        self.push_sensor("net.tx", "Сеть", "Исходящий трафик (TX)", "KB/s", net_tx_kbps, t);

        // Drop sensors whose source stopped reporting (e.g. a GPU field or
        // disk temperature that disappears) instead of showing their last
        // value as current forever. A few missed polls are tolerated so a
        // transient probe failure does not reset min/max/history.
        const ABSENT_LIMIT: u32 = 3;
        for id in self.sensor_order.clone() {
            if self.updated_sensors.contains(&id) {
                self.sensor_absent.remove(&id);
            } else {
                *self.sensor_absent.entry(id).or_insert(0) += 1;
            }
        }
        self.sensors
            .retain(|id, _| self.sensor_absent.get(id).copied().unwrap_or(0) < ABSENT_LIMIT);
        self.sensor_order
            .retain(|id| self.sensor_absent.get(id).copied().unwrap_or(0) < ABSENT_LIMIT);
        let removed_sensors: Vec<String> = self
            .sensor_absent
            .keys()
            .filter(|id| !self.sensors.contains_key(id.as_str()))
            .cloned()
            .collect();
        for id in removed_sensors {
            self.sensor_absent.remove(&id);
        }

        let sensors: Vec<SensorRow> = self
            .sensor_order
            .iter()
            .filter_map(|id| self.sensors.get(id).cloned())
            .collect();

        TelemetrySnapshot {
            computer_name: self.computer_name.clone(),
            os_version: self.os_version.clone(),
            uptime_secs: unsafe { GetTickCount64() } / 1000,
            cpu_brand: self.cpu_brand.clone(),
            cpu_physical_cores: self.cpu_physical_cores,
            cpu_logical_cores: self.cpu_logical_cores,
            cpu_total_pct,
            cpu_freq_mhz,
            cpu_freq_actual,
            cpu_per_core_pct,
            cpu_temp_c,
            ram_used_gb,
            ram_total_gb,
            ram_pct,
            swap_used_gb,
            swap_total_gb,
            gpu: slow.gpu,
            net_rx_kbps,
            net_tx_kbps,
            disk_io_kbps: total_disk_io_kbps,
            volumes,
            physical_disks: slow.physical_disks,
            top_cpu,
            top_ram,
            top_disk,
            bottleneck,
            main_villain,
            sensors,
            tick_secs: self.tick_counter,
        }
    }

    fn push_sensor(&mut self, id: &str, group: &str, name: &str, unit: &str, value: f64, t: f64) {
        self.updated_sensors.insert(id.to_string());
        if let Some(row) = self.sensors.get_mut(id) {
            row.value = value;
            if value < row.min {
                row.min = value;
            }
            if value > row.max {
                row.max = value;
            }
            if row.history.len() >= HISTORY_CAP {
                row.history.pop_front();
            }
            row.history.push_back([t, value]);
        } else {
            let mut hist = VecDeque::with_capacity(HISTORY_CAP);
            hist.push_back([t, value]);
            self.sensor_order.push(id.to_string());
            self.sensors.insert(
                id.to_string(),
                SensorRow {
                    id: id.to_string(),
                    group: group.to_string(),
                    name: name.to_string(),
                    unit: unit.to_string(),
                    value,
                    min: value,
                    max: value,
                    history: hist,
                },
            );
        }
    }

    pub fn reset_min_max(&mut self) {
        for s in self.sensors.values_mut() {
            s.min = s.value;
            s.max = s.value;
        }
    }
}

unsafe fn sample_process(hp: HANDLE) -> (u64, f32, u64) {
    let mut create = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kern = FILETIME::default();
    let mut user = FILETIME::default();
    let _ = GetProcessTimes(hp, &mut create, &mut exit, &mut kern, &mut user);
    let cpu_100ns = ft_to_u64(kern).saturating_add(ft_to_u64(user));

    let mut pmc = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    let _ = GetProcessMemoryInfo(hp, &mut pmc, pmc.cb);
    let ram_mb = pmc.WorkingSetSize as f32 / (1024.0 * 1024.0);

    let mut io = IO_COUNTERS::default();
    let _ = GetProcessIoCounters(hp, &mut io);
    let io_bytes = io.ReadTransferCount.saturating_add(io.WriteTransferCount);
    (cpu_100ns, ram_mb, io_bytes)
}

#[allow(clippy::too_many_arguments)] // flat metric bundle, one call site + tests
pub fn detect_bottleneck(
    cpu_pct: f32,
    ram_pct: f32,
    gpu_pct: f32,
    disk_io_kbps: f64,
    net_kbps: f64,
    top_cpu: Option<&ProcessMetric>,
    top_ram: Option<&ProcessMetric>,
    top_disk: Option<&ProcessMetric>,
) -> (String, String) {
    if cpu_pct >= 85.0 {
        let v = top_cpu
            .map(|p| format!("{} (PID {}, {:.1}% CPU)", p.name, p.pid, p.cpu_pct))
            .unwrap_or_else(|| "—".into());
        return ("CPU".into(), v);
    }
    if ram_pct >= 88.0 {
        let v = top_ram
            .map(|p| format!("{} (PID {}, {:.0} MB)", p.name, p.pid, p.ram_mb))
            .unwrap_or_else(|| "—".into());
        return ("RAM".into(), v);
    }
    if gpu_pct >= 90.0 {
        return ("GPU".into(), "3D / CUDA нагрузка".into());
    }
    if disk_io_kbps >= 80_000.0 {
        let v = top_disk
            .map(|p| format!("{} (PID {}, {:.1} MB/s)", p.name, p.pid, p.disk_kbps / 1024.0))
            .unwrap_or_else(|| "—".into());
        return ("Диск I/O".into(), v);
    }
    if net_kbps >= 25_000.0 {
        return ("Сеть".into(), format!("{:.1} MB/s", net_kbps / 1024.0));
    }
    let leader = top_cpu
        .filter(|p| p.cpu_pct >= 3.0)
        .map(|p| format!("{} ({:.1}% CPU)", p.name, p.cpu_pct))
        .unwrap_or_else(|| "Система в простое".into());
    ("Нет узкого места".into(), leader)
}

pub fn parse_nvidia_smi_csv(line: &str) -> Option<GpuTelemetry> {
    let parts: Vec<&str> = line.trim().split(',').map(|s| s.trim()).collect();
    if parts.len() < 9 {
        return None;
    }
    let pf = |s: &str| -> Option<f32> { s.parse::<f32>().ok() };
    Some(GpuTelemetry {
        name: parts[0].to_string(),
        temp_c: pf(parts[1]),
        load_pct: pf(parts[2]),
        core_mhz: pf(parts[3]),
        mem_mhz: pf(parts[4]),
        fan_pct: pf(parts[5]),
        power_w: pf(parts[6]),
        vram_used_mb: pf(parts[7]),
        vram_total_mb: pf(parts[8]),
    })
}

fn probe_gpu() -> GpuTelemetry {
    if let Ok(out) = Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,temperature.gpu,utilization.gpu,clocks.current.graphics,clocks.current.memory,fan.speed,power.draw,memory.used,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Some(first) = txt.lines().next() {
                if let Some(g) = parse_nvidia_smi_csv(first) {
                    return g;
                }
            }
        }
    }
    let script = "(Get-CimInstance Win32_VideoController | Select-Object -First 1 -ExpandProperty Name)";
    if let Ok(out) = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !name.is_empty() {
            return GpuTelemetry {
                name,
                ..Default::default()
            };
        }
    }
    GpuTelemetry::default()
}

/// Read-only view over a named shared memory section published by another
/// hardware monitor (MSI Afterburner / AIDA64). Unmaps and closes on drop.
/// `bytes == 0` maps the whole section (used for the NUL-terminated AIDA64
/// XML text, mirroring the SDK sample's `CString` precache).
struct SharedMemoryView {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

impl SharedMemoryView {
    fn open(name: &str, bytes: usize) -> Option<Self> {
        let wide = to_wide(name);
        let handle = unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(wide.as_ptr())) }.ok()?;
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, bytes) };
        if view.Value.is_null() {
            let _ = unsafe { CloseHandle(handle) };
            return None;
        }
        Some(Self { handle, view })
    }

    fn bytes(&self, len: usize) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.view.Value as *const u8, len) }
    }

    fn cstr_bytes(&self, cap: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for i in 0..cap {
            let b = unsafe { *(self.view.Value as *const u8).add(i) };
            if b == 0 {
                break;
            }
            out.push(b);
        }
        out
    }
}

impl Drop for SharedMemoryView {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

fn valid_temp(v: f32) -> bool {
    v.is_finite() && (5.0..=130.0).contains(&v)
}

// --- MSI Afterburner shared memory ("MAHMSharedMemory") -------------------
// Layout per SDK Include/MAHMSharedMemory.h: 32-byte header, then entries of
// 5 x[MAX_PATH] char arrays + 3 floats + 3 DWORDs = 1324 bytes minimum.
const MAHM_HEADER_SIZE: usize = 32;
const MAHM_ENTRY_MIN_SIZE: usize = 1324;
const MAHM_CPU_TEMP_SRC_ID: u32 = 0x80;
const MAHM_MAX_TOTAL: usize = 8 * 1024 * 1024;

fn le_u32(buf: &[u8], off: usize) -> Option<u32> {
    let s = buf.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn le_f32(buf: &[u8], off: usize) -> Option<f32> {
    le_u32(buf, off).map(f32::from_bits)
}

/// Validate the MAHM header and return the total bytes to map:
/// headerSize + numEntries * entrySize, with sanity caps on every field
/// before anything trusts them for a mapping size.
fn mahm_total_size(buf: &[u8]) -> Option<usize> {
    if le_u32(buf, 0)? != u32::from_le_bytes(*b"MAHM") {
        return None;
    }
    if le_u32(buf, 4)? >> 16 < 2 {
        return None;
    }
    let header_size = le_u32(buf, 8)? as usize;
    if !(MAHM_HEADER_SIZE..=4096).contains(&header_size) {
        return None;
    }
    let num_entries = le_u32(buf, 12)? as usize;
    let entry_size = le_u32(buf, 16)? as usize;
    if num_entries > 2048 || !(MAHM_ENTRY_MIN_SIZE..=8192).contains(&entry_size) {
        return None;
    }
    let total = header_size.checked_add(num_entries.checked_mul(entry_size)?)?;
    (total <= MAHM_MAX_TOTAL).then_some(total)
}

fn fixed_cstr(buf: &[u8], off: usize, len: usize) -> String {
    match buf.get(off..off + len) {
        Some(s) => {
            let end = s.iter().position(|&b| b == 0).unwrap_or(s.len());
            String::from_utf8_lossy(&s[..end]).into_owned()
        }
        None => String::new(),
    }
}

const MAHM_CPU_CLOCK_SRC_ID: u32 = 0xA0;

fn valid_clock_mhz(v: f32) -> bool {
    v.is_finite() && (300.0..=9000.0).contains(&v)
}

/// Extract (CPU temperature °C, CPU clock MHz) from a MAHM buffer by source
/// id (`CPU_TEMPERATURE` / `CPU_CLOCK`), falling back to name matches.
/// Clock is the max over per-core clock entries (the boost peak). FLT_MAX
/// and out-of-range readings are rejected.
fn parse_afterburner_sources(buf: &[u8]) -> (Option<f32>, Option<f32>) {
    if mahm_total_size(buf).is_none() {
        return (None, None);
    }
    let (Some(header_size), Some(num_entries), Some(entry_size)) =
        (le_u32(buf, 8), le_u32(buf, 12), le_u32(buf, 16))
    else {
        return (None, None);
    };
    let (header_size, num_entries, entry_size) =
        (header_size as usize, num_entries as usize, entry_size as usize);
    let mut temp: Option<f32> = None;
    let mut temp_fallback: Option<f32> = None;
    let mut clock: Option<f32> = None;
    let mut clock_fallback: Option<f32> = None;
    for i in 0..num_entries {
        let off = header_size + i * entry_size;
        if off + MAHM_ENTRY_MIN_SIZE > buf.len() {
            break;
        }
        let Some(data) = le_f32(buf, off + 1300) else {
            continue;
        };
        let src_id = le_u32(buf, off + 1320).unwrap_or(u32::MAX);
        if src_id == MAHM_CPU_TEMP_SRC_ID && valid_temp(data) && temp.is_none() {
            temp = Some(data);
            continue;
        }
        if src_id == MAHM_CPU_CLOCK_SRC_ID && valid_clock_mhz(data) {
            clock = Some(clock.map_or(data, |c| c.max(data)));
            continue;
        }
        // Name-based fallbacks (only used when the ids above are absent).
        let name = fixed_cstr(buf, off, 260).to_lowercase();
        let localized = fixed_cstr(buf, off + 520, 260).to_lowercase();
        let named_cpu = name.contains("cpu") || localized.contains("cpu");
        if temp_fallback.is_none()
            && valid_temp(data)
            && named_cpu
            && ((name.contains("temp")) || localized.contains("темпер"))
        {
            temp_fallback = Some(data);
        }
        if valid_clock_mhz(data)
            && named_cpu
            && (name.contains("clock")
                || name.contains("frequency")
                || localized.contains("частот"))
        {
            clock_fallback = Some(clock_fallback.map_or(data, |c: f32| c.max(data)));
        }
    }
    (temp.or(temp_fallback), clock.or(clock_fallback))
}

#[cfg(test)]
fn parse_afterburner_cpu_temp(buf: &[u8]) -> Option<f32> {
    parse_afterburner_sources(buf).0
}

fn probe_afterburner_sources() -> Option<(Option<f32>, Option<f32>)> {
    let header_view = SharedMemoryView::open("MAHMSharedMemory", MAHM_HEADER_SIZE)?;
    let total = mahm_total_size(header_view.bytes(MAHM_HEADER_SIZE))?;
    drop(header_view);
    let view = SharedMemoryView::open("MAHMSharedMemory", total)?;
    Some(parse_afterburner_sources(view.bytes(total)))
}

// --- AIDA64 shared memory ("AIDA64_SensorValues", XML-ish text) ------------

fn parse_leading_f32(s: &str) -> Option<f32> {
    let cleaned: String = s
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | ','))
        .collect();
    cleaned.replace(',', ".").parse::<f32>().ok()
}

/// Extract (CPU temperature °C, CPU clock MHz) from AIDA64's
/// `<sensor><id>..</id>...` blocks. Temperature best match wins: id `TCPU`
/// first, then `TCPU*`, then a CPU-temperature label (per-core labels
/// deprioritised below the package reading). Clock: id containing `clk`
/// for CPU sources, or a CPU clock/frequency label; max wins on ties
/// (per-core boost peak).
fn parse_aida_cpu_sources(text: &str) -> (Option<f32>, Option<f32>) {
    let lower = text.to_lowercase();
    let mut best_temp: Option<(u32, f32)> = None;
    let mut best_clock: Option<(u32, f32)> = None;
    let mut pos = 0usize;
    while pos < lower.len() {
        let Some(rel) = lower[pos..].find("<sensor") else {
            break;
        };
        let start = pos + rel;
        let end = lower[start..]
            .find("</sensor>")
            .map(|e| start + e)
            .unwrap_or(lower.len());
        let block = &lower[start..end];
        let tag = |name: &str| -> Option<String> {
            let open = format!("<{name}>");
            let s = block.find(&open)?;
            let after = &block[s + open.len()..];
            let e = after.find(&format!("</{name}>"))?;
            Some(after[..e].trim().to_string())
        };
        if let Some(v) = tag("value").and_then(|s| parse_leading_f32(&s)) {
            let id = tag("id").unwrap_or_default();
            let label = tag("label").unwrap_or_default();
            let is_cpu = label.contains("cpu") || label.contains("процессор");
            let is_temp = label.contains("temp") || label.contains("темпер");
            if valid_temp(v) {
                let prio = if id == "tcpu" {
                    0
                } else if id.starts_with("tcpu") {
                    1
                } else if is_cpu && is_temp && !label.contains("core") {
                    2
                } else if is_cpu && is_temp {
                    3
                } else {
                    u32::MAX
                };
                if prio < 4 && best_temp.is_none_or(|(bp, _)| prio < bp) {
                    best_temp = Some((prio, v));
                }
            }
            let is_clock_label = label.contains("clock")
                || label.contains("frequency")
                || label.contains("частот");
            if valid_clock_mhz(v) {
                let prio = if id.contains("cpuclk") || id.contains("coreclk") {
                    0
                } else if is_cpu && is_clock_label {
                    1
                } else if is_clock_label && id.starts_with("cpu") {
                    2
                } else {
                    u32::MAX
                };
                let better = match best_clock {
                    None => true,
                    Some((bp, bv)) => prio < bp || (prio == bp && v > bv),
                };
                if prio < 3 && better {
                    best_clock = Some((prio, v));
                }
            }
        }
        if end >= lower.len() {
            break;
        }
        pos = end + "</sensor>".len();
    }
    (
        best_temp.map(|(_, v)| v),
        best_clock.map(|(_, v)| v),
    )
}

#[cfg(test)]
fn parse_aida_cpu_temp(text: &str) -> Option<f32> {
    parse_aida_cpu_sources(text).0
}

fn probe_aida64_sources() -> Option<(Option<f32>, Option<f32>)> {
    let view = SharedMemoryView::open("AIDA64_SensorValues", 0)?;
    let bytes = view.cstr_bytes(1024 * 1024);
    if bytes.is_empty() {
        return None;
    }
    Some(parse_aida_cpu_sources(&String::from_utf8_lossy(&bytes)))
}

/// CPU (temperature, clock) sources, cheapest/most reliable first: MSI
/// Afterburner and AIDA64 publish driver-backed readings through shared
/// memory (no PowerShell spawn). WMI `MSAcpi_ThermalZoneTemperature` is
/// the last resort for temperature — on most desktops it only answers
/// when elevated, and its zone may not be the CPU package at all. (Actual
/// clock frequency likewise only exists via those drivers; plain Windows
/// APIs on Intel HWP systems report the nominal/base frequency.)
fn probe_cpu_sources() -> (Option<f32>, Option<f32>) {
    if let Some(s) = probe_afterburner_sources() {
        if s.0.is_some() || s.1.is_some() {
            return s;
        }
    }
    if let Some(s) = probe_aida64_sources() {
        if s.0.is_some() || s.1.is_some() {
            return s;
        }
    }
    (probe_wmi_cpu_temp(), None)
}

fn probe_wmi_cpu_temp() -> Option<f32> {
    let script = "$t = Get-CimInstance -Namespace root/wmi -ClassName MSAcpi_ThermalZoneTemperature -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty CurrentTemperature; if ($t) { [math]::Round(($t / 10) - 273.15, 1) }";
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().replace(',', ".");
    let val = s.parse::<f32>().ok()?;
    if val > 5.0 && val < 130.0 {
        Some(val)
    } else {
        None
    }
}

fn probe_physical_disks() -> Vec<PhysicalDiskTemp> {
    let script = r#"
Get-PhysicalDisk -ErrorAction SilentlyContinue | ForEach-Object {
    $rel = $_ | Get-StorageReliabilityCounter -ErrorAction SilentlyContinue
    $t = if ($rel -and $rel.Temperature -gt 0) { $rel.Temperature } else { -1 }
    $w = if ($rel -and $null -ne $rel.Wear) { $rel.Wear } else { -1 }
    "$($_.FriendlyName)|$($_.HealthStatus)|$t|$w"
}
"#;
    let Ok(out) = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return Vec::new();
    };
    let mut list = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let p: Vec<&str> = line.trim().split('|').collect();
        if p.len() == 4 {
            let t_raw = p[2].parse::<f32>().unwrap_or(-1.0);
            let w_raw = p[3].parse::<i32>().unwrap_or(-1);
            list.push(PhysicalDiskTemp {
                friendly_name: p[0].to_string(),
                health: p[1].to_string(),
                temp_c: if t_raw > 0.0 && t_raw < 120.0 { Some(t_raw) } else { None },
                wear_pct: if w_raw >= 0 { Some(w_raw as u32) } else { None },
            });
        }
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvidia_smi_csv_line() {
        let g = parse_nvidia_smi_csv("NVIDIA GeForce RTX 4070, 52, 34, 2100, 10501, 40, 85.4, 3200, 12288")
            .expect("parsed");
        assert_eq!(g.name, "NVIDIA GeForce RTX 4070");
        assert_eq!(g.temp_c, Some(52.0));
        assert_eq!(g.load_pct, Some(34.0));
        assert_eq!(g.vram_total_mb, Some(12288.0));
    }

    #[test]
    fn per_core_percent_computes_busy_share() {
        // (idle, kernel, user); kernel includes idle.
        let prev = [(1_000, 2_000, 1_000), (0, 1_000, 1_000)];
        let cur = [(1_500, 2_600, 1_400), (2_000, 3_000, 1_000)];
        let pct = per_core_percent(&prev, &cur);
        assert_eq!(pct.len(), 2);
        // Core 0: busy = (600+400) - 500 idle = 500 of 1000 -> 50%.
        assert!((pct[0] - 50.0).abs() < 0.01, "got {}", pct[0]);
        // Core 1: everything went to idle -> 0%.
        assert_eq!(pct[1], 0.0);
    }

    #[test]
    fn per_core_percent_unknown_baseline_is_zero_not_spike() {
        let cur = [(100, 200, 100), (50, 50, 50)];
        assert_eq!(per_core_percent(&[], &cur), vec![0.0, 0.0]);
        assert!(per_core_percent(&cur, &[]).is_empty());
    }

    #[test]
    fn afterburner_parser_finds_cpu_temp_by_src_id() {
        fn put_u32(buf: &mut [u8], off: usize, v: u32) {
            buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        fn put_f32(buf: &mut [u8], off: usize, v: f32) {
            buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        fn put_str(buf: &mut [u8], off: usize, s: &str) {
            buf[off..off + s.len()].copy_from_slice(s.as_bytes());
        }
        let entry = MAHM_ENTRY_MIN_SIZE;
        let mut buf = vec![0u8; MAHM_HEADER_SIZE + 2 * entry];
        put_u32(&mut buf, 0, u32::from_le_bytes(*b"MAHM"));
        put_u32(&mut buf, 4, 0x0002_0000);
        put_u32(&mut buf, 8, MAHM_HEADER_SIZE as u32);
        put_u32(&mut buf, 12, 2);
        put_u32(&mut buf, 16, entry as u32);
        // Entry 0: GPU temperature (id 0x00) must be ignored.
        let e0 = MAHM_HEADER_SIZE;
        put_str(&mut buf, e0, "GPU temperature");
        put_f32(&mut buf, e0 + 1300, 55.0);
        put_u32(&mut buf, e0 + 1320, 0x00);
        // Entry 1: CPU temperature by src id.
        let e1 = MAHM_HEADER_SIZE + entry;
        put_str(&mut buf, e1, "CPU temperature");
        put_f32(&mut buf, e1 + 1300, 57.5);
        put_u32(&mut buf, e1 + 1320, MAHM_CPU_TEMP_SRC_ID);
        assert_eq!(parse_afterburner_cpu_temp(&buf), Some(57.5));

        // CPU clock by src id 0xA0 (entry 0 repurposed as the clock entry).
        put_f32(&mut buf, e0 + 1300, 4400.0);
        put_u32(&mut buf, e0 + 1320, 0xA0);
        assert_eq!(
            parse_afterburner_sources(&buf),
            (Some(57.5), Some(4400.0))
        );

        // FLT_MAX (unavailable) is rejected even with the right id.
        put_f32(&mut buf, e1 + 1300, f32::MAX);
        assert_eq!(parse_afterburner_cpu_temp(&buf), None);

        // Name fallback when the id is unknown.
        put_f32(&mut buf, e1 + 1300, 61.0);
        put_u32(&mut buf, e1 + 1320, 0xFFFF_FFFF);
        assert_eq!(parse_afterburner_cpu_temp(&buf), Some(61.0));

        // Bad signature / truncated buffer.
        put_u32(&mut buf, 0, 0xDEAD);
        assert_eq!(parse_afterburner_cpu_temp(&buf), None);
        assert_eq!(parse_afterburner_cpu_temp(&buf[..16]), None);
    }

    #[test]
    fn aida_parser_prefers_tcpu_and_parses_comma_decimal() {
        let xml = "<sensor><id>TGPU1</id><label>GPU Temperature</label><value>48.0</value></sensor>\
                   <sensor><id>TCPU1</id><label>CPU Core #1</label><value>44.0</value></sensor>\
                   <sensor><id>TCPU</id><label>CPU Temperature</label><value>52,5</value></sensor>\
                   <sensor><id>CPUCLK</id><label>CPU Clock</label><value>4200</value></sensor>";
        assert_eq!(parse_aida_cpu_temp(xml), Some(52.5));
        assert_eq!(parse_aida_cpu_sources(xml).1, Some(4200.0));

        // Label-based fallback (no TCPU id present).
        let xml = "<sensor><id>XYZ</id><label>CPU Temperature</label><value>66.5</value></sensor>";
        assert_eq!(parse_aida_cpu_temp(xml), Some(66.5));

        // Out-of-range and unrelated sensors are ignored.
        let xml = "<sensor><id>TCPU</id><label>CPU Temperature</label><value>999</value></sensor>\
                   <sensor><id>TFAN</id><label>Chassis Fan</label><value>900</value></sensor>";
        assert_eq!(parse_aida_cpu_temp(xml), None);
        assert_eq!(parse_aida_cpu_temp(""), None);
    }

    #[test]
    #[ignore = "manual diagnostic: prints raw counter deltas"]
    fn debug_counter_deltas() {
        let (i1, k1, u1) = read_system_times();
        let p1 = read_processor_performance(12);
        std::thread::sleep(std::time::Duration::from_millis(600));
        let (i2, k2, u2) = read_system_times();
        let p2 = read_processor_performance(12);
        eprintln!(
            "AGG dIdle={} dKernel={} dUser={}",
            i2.saturating_sub(i1),
            k2.saturating_sub(k1),
            u2.saturating_sub(u1)
        );
        eprintln!("PERCORE len={} pct={:?}", p2.len(), per_core_percent(&p1, &p2));
        if let (Some(a), Some(b)) = (p1.first(), p2.first()) {
            eprintln!(
                "CORE0 prev={:?} cur={:?}",
                a, b
            );
        }
    }

    #[test]
    fn bottleneck_detects_cpu_villain() {
        let p = ProcessMetric {
            pid: 42,
            name: "ffmpeg.exe".into(),
            cpu_pct: 92.5,
            ram_mb: 400.0,
            disk_kbps: 10.0,
        };
        let (bn, vil) = detect_bottleneck(95.0, 40.0, 10.0, 100.0, 10.0, Some(&p), None, None);
        assert_eq!(bn, "CPU");
        assert!(vil.contains("ffmpeg.exe"));
    }
}
