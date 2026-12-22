//! The diagnostics file attached to feedback when the user ticks "Include my
//! setup for troubleshooting". Release builds write no log, so without this a
//! field report carries nothing about what actually happened.
//!
//! Counts, versions, exe paths and log lines only. Never window titles: on a
//! work PC those are email subjects and document names.

use std::fmt::Write;
use tauri::Manager;

pub fn report(app: &tauri::AppHandle) -> String {
    let (groups, browser) = {
        let state = app.state::<crate::AppState>();
        let cfg = state.0.lock().unwrap_or_else(|e| e.into_inner());
        let groups: Vec<crate::config::Group> = cfg.groups.iter().filter(|g| !g.hidden).cloned().collect();
        (groups, cfg.preferred_browser.clone())
    };

    let mut out = String::new();
    let _ = writeln!(out, "TakeOff {} diagnostics\n", env!("CARGO_PKG_VERSION"));

    let _ = writeln!(out, "== SYSTEM ==");
    let _ = writeln!(out, "OS: {}", os_version());
    let _ = writeln!(out, "TakeOff running as administrator: {}", yes_no(is_elevated()));
    let _ = writeln!(out, "Started by Windows at login: {}", yes_no(crate::launched_by_autostart()));
    let monitors = app.available_monitors().unwrap_or_default();
    let _ = writeln!(out, "Monitors: {}", monitors.len());
    for (i, m) in monitors.iter().enumerate() {
        let (p, s) = (m.position(), m.size());
        let _ = writeln!(out, "  {}: {}x{} at ({}, {}), scale {}%",
            i + 1, s.width, s.height, p.x, p.y, (m.scale_factor() * 100.0).round());
    }
    #[cfg(target_os = "windows")]
    {
        let desktops = crate::virtual_desktop::get_virtual_desktops();
        let current = crate::virtual_desktop::get_current_virtual_desktop_guid();
        let current_idx = current.and_then(|c| desktops.iter().position(|d| d.guid == c));
        let _ = writeln!(out, "Virtual desktops: {} (current: {})", desktops.len(),
            current_idx.map_or("unreadable".to_string(), |i| format!("Desktop {}", i + 1)));
    }

    let _ = writeln!(out, "\n== CLOSE BUTTON MATCHING ==");
    out.push_str(&crate::closer::diagnostics(&groups, browser.as_deref()));

    let lines = crate::debug_log::recent_lines();
    let _ = writeln!(out, "\n== RECENT ACTIVITY (this run, last {} lines) ==", lines.len());
    for l in lines { let _ = writeln!(out, "{l}"); }
    out
}

fn yes_no(b: bool) -> &'static str { if b { "yes" } else { "no" } }

/// "Windows 11 24H2 (build 26100.4061)". RtlGetVersion, because GetVersionEx
/// lies to unmanifested callers, and the registry's ProductName still says
/// "Windows 10" on Windows 11.
#[cfg(target_os = "windows")]
fn os_version() -> String {
    #[repr(C)]
    struct OsVersionInfo { size: u32, major: u32, minor: u32, build: u32, platform: u32, csd: [u16; 128] }
    #[link(name = "ntdll")]
    extern "system" { fn RtlGetVersion(info: *mut OsVersionInfo) -> i32; }
    let mut v = OsVersionInfo { size: std::mem::size_of::<OsVersionInfo>() as u32, major: 0, minor: 0, build: 0, platform: 0, csd: [0; 128] };
    unsafe { RtlGetVersion(&mut v); }
    let name = if v.major == 10 && v.build >= 22000 { "Windows 11".to_string() }
        else if v.major == 10 { "Windows 10".to_string() }
        else { format!("Windows {}.{}", v.major, v.minor) };
    const KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let release = reg_string(KEY, "DisplayVersion").map(|r| format!(" {r}")).unwrap_or_default();
    let ubr = reg_dword(KEY, "UBR").map(|u| format!(".{u}")).unwrap_or_default();
    format!("{name}{release} (build {}{ubr})", v.build)
}

#[cfg(target_os = "linux")]
fn os_version() -> String {
    let distro = std::fs::read_to_string("/etc/os-release").ok()
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string())))
        .unwrap_or_else(|| "Linux".into());
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into());
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into());
    format!("{distro}, session {session}, desktop {desktop}")
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn os_version() -> String { std::env::consts::OS.to_string() }

#[cfg(target_os = "windows")]
extern "system" {
    fn RegGetValueW(hkey: isize, subkey: *const u16, value: *const u16, flags: u32,
        kind: *mut u32, data: *mut std::ffi::c_void, size: *mut u32) -> i32;
}
#[cfg(target_os = "windows")]
const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as i32 as isize;
#[cfg(target_os = "windows")]
fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }

#[cfg(target_os = "windows")]
fn reg_string(key: &str, value: &str) -> Option<String> {
    const RRF_RT_REG_SZ: u32 = 0x2;
    let mut buf = [0u16; 128];
    let mut size = (buf.len() * 2) as u32;
    let rc = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, wide(key).as_ptr(), wide(value).as_ptr(),
        RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) };
    if rc != 0 { return None; }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end])).filter(|s| !s.is_empty())
}

#[cfg(target_os = "windows")]
fn reg_dword(key: &str, value: &str) -> Option<u32> {
    const RRF_RT_REG_DWORD: u32 = 0x10;
    let mut v = 0u32;
    let mut size = 4u32;
    let rc = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, wide(key).as_ptr(), wide(value).as_ptr(),
        RRF_RT_REG_DWORD, std::ptr::null_mut(), (&mut v as *mut u32).cast(), &mut size) };
    (rc == 0).then_some(v)
}

/// An elevated TakeOff can't be told apart from a normal one by looking, but it
/// changes what it can close and place, so it is worth knowing.
#[cfg(target_os = "windows")]
fn is_elevated() -> bool {
    use std::ffi::c_void;
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
        fn GetTokenInformation(token: *mut c_void, class: u32, info: *mut c_void, len: u32, ret: *mut u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }
    const TOKEN_QUERY: u32 = 0x8;
    const TOKEN_ELEVATION: u32 = 20;
    unsafe {
        let mut token: *mut c_void = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 { return false; }
        let mut elevated = 0u32;
        let mut ret = 0u32;
        let ok = GetTokenInformation(token, TOKEN_ELEVATION, (&mut elevated as *mut u32).cast(), 4, &mut ret) != 0;
        CloseHandle(token);
        ok && elevated != 0
    }
}

#[cfg(not(target_os = "windows"))]
fn is_elevated() -> bool {
    extern "C" { fn geteuid() -> u32; }
    unsafe { geteuid() == 0 }
}
