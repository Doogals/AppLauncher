use crate::config::{AppConfig, Item, ItemType};
use tauri::Emitter;
use std::collections::HashMap;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

// Set to true by abort_launch command; checked between steps; cleared on exit.
static ABORT_LAUNCH: AtomicBool = AtomicBool::new(false);

pub fn request_abort() {
    ABORT_LAUNCH.store(true, Ordering::SeqCst);
}

fn check_abort() -> bool {
    ABORT_LAUNCH.load(Ordering::SeqCst)
}

// Tracks the most recent "placer generation" for each HWND (by usize address).
// When apply_window_placement claims a window it stores a generation counter.
// The background re-apply thread checks that it is still the current owner
// before re-applying — if a later item has since claimed the same HWND the
// re-apply is skipped rather than overwriting the newer placement.
static CLAIM_GEN: AtomicU64 = AtomicU64::new(0);
static CLAIMS: OnceLock<Mutex<HashMap<usize, u64>>> = OnceLock::new();

#[cfg(target_os = "windows")]
fn claims() -> &'static Mutex<HashMap<usize, u64>> {
    CLAIMS.get_or_init(|| Mutex::new(HashMap::new()))
}

// Every HWND already selected by an item's placer during the current launch.
// Without this, two items can independently select the SAME new window: the
// first positions it, the second re-positions it to different coordinates, and
// one item ends up with no positioning at all. Cleared at the start of every
// launch_group so stale entries from a previous launch never block a match.
static CLAIMED_HWNDS: OnceLock<Mutex<std::collections::HashSet<usize>>> = OnceLock::new();

#[cfg(target_os = "windows")]
fn claimed_hwnds() -> &'static Mutex<std::collections::HashSet<usize>> {
    CLAIMED_HWNDS.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

#[cfg(target_os = "windows")]
fn clear_claimed_hwnds() {
    claimed_hwnds().lock().unwrap().clear();
}

#[cfg(target_os = "windows")]
fn is_claimed(hwnd: usize) -> bool {
    claimed_hwnds().lock().unwrap().contains(&hwnd)
}

// Marks an HWND as taken. Returns false if another item already claimed it,
// in which case the caller must keep looking rather than steal it.
#[cfg(target_os = "windows")]
fn try_claim_hwnd(hwnd: usize) -> bool {
    claimed_hwnds().lock().unwrap().insert(hwnd)
}

// ── Watches: which item is still waiting for which window ────────────────────
//
// THE PLACEMENT MIX-UP BUG. Items with no PID/exe hint (Store apps, files,
// folders) fall back to "take any new window". When an EARLIER item was slow —
// its window appeared only after the next item had launched — that fallback
// grabbed the slow app's window and moved it to the later item's spot.
//
// Every placer now registers a Watch describing what it is waiting for, and
// holds it until it has finished (including the splash-screen settle below).
// The any-new fallbacks skip any window that matches ANOTHER live watch, so a
// window can only ever be taken by the item it actually belongs to.
#[derive(Clone)]
struct Watch {
    id: u64,
    pid: Option<u32>,
    exe: Option<String>,
    aumid: Option<String>,
}

static WATCH_ID: AtomicU64 = AtomicU64::new(1);
static WATCHES: OnceLock<Mutex<Vec<Watch>>> = OnceLock::new();

fn watches() -> &'static Mutex<Vec<Watch>> {
    WATCHES.get_or_init(|| Mutex::new(Vec::new()))
}

/// Removes its watch when dropped, so an early return can never leave a stale
/// watch blocking windows forever.
struct WatchGuard(u64);

impl Drop for WatchGuard {
    fn drop(&mut self) {
        watches().lock().unwrap().retain(|w| w.id != self.0);
    }
}

fn add_watch(pid: Option<u32>, exe: Option<String>, aumid: Option<String>) -> WatchGuard {
    let id = WATCH_ID.fetch_add(1, Ordering::SeqCst);
    watches().lock().unwrap().push(Watch { id, pid, exe, aumid });
    WatchGuard(id)
}

/// Lets the splash settle widen what a watch follows (e.g. the exe of the
/// window actually found, for items that launched with no hint at all).
fn update_watch_exe(id: u64, exe: Option<String>) {
    if let Some(w) = watches().lock().unwrap().iter_mut().find(|w| w.id == id) {
        if w.exe.is_none() { w.exe = exe; }
    }
}

/// True when `h` matches what some OTHER live watch is waiting for.
#[cfg(target_os = "windows")]
fn belongs_to_other_watch(h: usize, my_id: u64) -> bool {
    let others: Vec<Watch> = watches().lock().unwrap().iter()
        .filter(|w| w.id != my_id).cloned().collect();
    if others.is_empty() { return false; }
    let pid = get_hwnd_pid(h);
    let exe = if others.iter().any(|w| w.exe.is_some()) { get_hwnd_exe(h) } else { None };
    let aumid = if others.iter().any(|w| w.aumid.is_some()) { aumid_for_hwnd(h) } else { None };
    others.iter().any(|w| {
        w.pid.map_or(false, |p| p == pid)
            || (w.exe.is_some() && w.exe == exe)
            || (w.aumid.is_some() && aumid.as_deref().map(|a| a.eq_ignore_ascii_case(w.aumid.as_deref().unwrap())).unwrap_or(false))
    })
}

// ── Windows TakeOff opened, per group (used by Close Group) ──────────────────
//
// Browsers and Explorer are shared with the user's other work, so Close Group
// may only close the windows TakeOff itself placed for that group. Recorded
// whenever a placer settles on a window. In-memory only: forgotten on restart.
static CURRENT_LAUNCH_GROUP: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static GROUP_WINDOWS: OnceLock<Mutex<HashMap<String, Vec<usize>>>> = OnceLock::new();

fn current_launch_group() -> &'static Mutex<Option<String>> {
    CURRENT_LAUNCH_GROUP.get_or_init(|| Mutex::new(None))
}

fn group_windows() -> &'static Mutex<HashMap<String, Vec<usize>>> {
    GROUP_WINDOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_group_window(group: &Option<String>, hwnd: usize) {
    if let Some(g) = group {
        let mut map = group_windows().lock().unwrap();
        let list = map.entry(g.clone()).or_default();
        if !list.contains(&hwnd) { list.push(hwnd); }
    }
}

/// Windows TakeOff placed for this group during this run of the app.
pub(crate) fn windows_opened_for_group(group_id: &str) -> Vec<usize> {
    group_windows().lock().unwrap().get(group_id).cloned().unwrap_or_default()
}

/// Launches in progress. The widget's Close buttons are frozen meanwhile: a
/// button that flipped to Close halfway through would turn an impatient second
/// click on Launch into closing everything.
static LAUNCHING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn is_launching() -> bool {
    LAUNCHING.load(Ordering::SeqCst) > 0
}

struct LaunchingGuard;
impl LaunchingGuard {
    fn new() -> Self { LAUNCHING.fetch_add(1, Ordering::SeqCst); LaunchingGuard }
}
impl Drop for LaunchingGuard {
    fn drop(&mut self) { LAUNCHING.fetch_sub(1, Ordering::SeqCst); }
}

/// Placed items record their own windows. Items with no saved position are never
/// followed, so without this a website, folder or terminal among them could not
/// be recognised later. Takes at most one new window per such item.
#[cfg(target_os = "windows")]
fn record_unplaced_windows(group: &crate::config::Group, preferred_browser: Option<String>, before: std::collections::HashSet<usize>) {
    let mut waiting: Vec<Item> = crate::closer::window_items(&group.items).into_iter()
        .filter(|i| i.launch_x.is_none() && !matches!(i.item_type, ItemType::Uwp | ItemType::Steam))
        .cloned().collect();
    if waiting.is_empty() { return; }
    let gid = Some(group.id.clone());
    std::thread::spawn(move || {
        for _ in 0..40 {
            for h in collect_visible_hwnds() {
                if before.contains(&h) || !is_real_app_window(h) { continue; }
                if group_windows().lock().unwrap().values().any(|l| l.contains(&h)) { continue; }
                if belongs_to_other_watch(h, 0) { continue; }
                let Some(exe) = get_hwnd_exe(h) else { continue };
                if let Some(i) = waiting.iter().position(|it| crate::closer::could_host(it, preferred_browser.as_deref(), &exe)) {
                    record_group_window(&gid, h);
                    waiting.remove(i);
                }
            }
            if waiting.is_empty() { return; }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    });
}

// ── Snapshot-based window positioning (Windows only) ─────────────────────────
//
// Snapshot all visible HWNDs before launch, then poll for any new HWND that
// appears afterward. This works for Store/packaged apps where the launched
// process is an activator and the real window lives in a hosted process —
// PID-matching fundamentally breaks for those, but a new HWND is always new.

#[cfg(target_os = "windows")]
fn collect_visible_hwnds() -> std::collections::HashSet<usize> {
    extern "system" {
        fn EnumWindows(callback: unsafe extern "system" fn(*mut std::ffi::c_void, isize) -> i32, data: isize) -> i32;
        fn IsWindowVisible(hwnd: *mut std::ffi::c_void) -> i32;
    }

    unsafe extern "system" fn cb(hwnd: *mut std::ffi::c_void, data: isize) -> i32 {
        let set = &mut *(data as *mut std::collections::HashSet<usize>);
        if IsWindowVisible(hwnd) != 0 {
            set.insert(hwnd as usize);
        }
        1
    }

    let mut set = std::collections::HashSet::new();
    unsafe { EnumWindows(cb, &mut set as *mut _ as isize); }
    set
}

// Returns (width, height) of the window's outer rect.
#[cfg(target_os = "windows")]
fn window_size(hwnd: usize) -> (i32, i32) {
    extern "system" {
        fn GetWindowRect(hwnd: *mut std::ffi::c_void, rect: *mut [i32; 4]) -> i32;
    }
    let mut r = [0i32; 4];
    unsafe {
        if GetWindowRect(hwnd as *mut _, &mut r) == 0 {
            return (0, 0);
        }
    }
    (r[2] - r[0], r[3] - r[1])
}

// Rejects windows that are technically "visible" per IsWindowVisible but are
// not real application frames. EnumWindows surfaces a great deal of junk:
//   - WS_EX_TOOLWINDOW palettes, tooltips and helper frames
//   - DWM-cloaked windows — every packaged/UWP app creates these, they report
//     IsWindowVisible = TRUE while being completely invisible on screen
//   - zero/near-zero size shims created during process startup
//   - untitled windows (transient shell and IME artifacts)
// Without this filter the any-new-window fallback frequently grabs one of the
// above, positions it, and the real window is never touched.
#[cfg(target_os = "windows")]
fn is_real_app_window(hwnd: usize) -> bool {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmGetWindowAttribute(
            hwnd: *mut std::ffi::c_void,
            attr: u32,
            value: *mut std::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    extern "system" {
        fn GetWindowLongPtrW(hwnd: *mut std::ffi::c_void, index: i32) -> isize;
        fn GetWindowTextLengthW(hwnd: *mut std::ffi::c_void) -> i32;
    }
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
    const DWMWA_CLOAKED: u32 = 14;

    unsafe {
        if GetWindowLongPtrW(hwnd as *mut _, GWL_EXSTYLE) & WS_EX_TOOLWINDOW != 0 {
            return false;
        }
        let mut cloaked: u32 = 0;
        let hr = DwmGetWindowAttribute(
            hwnd as *mut _,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        if hr == 0 && cloaked != 0 {
            return false;
        }
        if GetWindowTextLengthW(hwnd as *mut _) == 0 {
            return false;
        }
    }
    let (w, h) = window_size(hwnd);
    w >= 50 && h >= 50
}

// Candidate windows for a launch match, in Z-order (topmost first) and with
// junk filtered out.
//
// This deliberately returns a Vec, NOT a HashSet. collect_visible_hwnds returns
// a HashSet, and iterating one yields a DIFFERENT order on every run because
// Rust seeds its hasher randomly per process. Any selection made by iterating
// that set — including the any-new-window fallback and every .find() tier — was
// therefore picking an arbitrary window whenever an app produced more than one
// (splash + main frame, cloaked shim + real window). That is the single biggest
// cause of "the layout works sometimes but not always". EnumWindows enumerates
// top-level windows in Z-order, so preserving its order gives a stable,
// meaningful ranking with the most recently surfaced window first.
#[cfg(target_os = "windows")]
pub(crate) fn enumerate_candidate_windows() -> Vec<usize> {
    extern "system" {
        fn EnumWindows(callback: unsafe extern "system" fn(*mut std::ffi::c_void, isize) -> i32, data: isize) -> i32;
        fn IsWindowVisible(hwnd: *mut std::ffi::c_void) -> i32;
    }

    unsafe extern "system" fn cb(hwnd: *mut std::ffi::c_void, data: isize) -> i32 {
        let list = &mut *(data as *mut Vec<usize>);
        if IsWindowVisible(hwnd) != 0 {
            list.push(hwnd as usize);
        }
        1
    }

    let mut list: Vec<usize> = Vec::new();
    unsafe { EnumWindows(cb, &mut list as *mut _ as isize); }
    list.retain(|&h| is_real_app_window(h));
    list
}

// Picks the best window among equally-valid matches. Prefers the one that
// currently holds the foreground (a freshly launched app almost always takes
// it), then falls back to the largest by area — a real application frame is
// bigger than any leftover helper window that survived the filter.
#[cfg(target_os = "windows")]
fn pick_best(candidates: &[usize]) -> Option<usize> {
    if candidates.is_empty() {
        return None;
    }
    let fg = get_foreground_hwnd();
    if fg != 0 && candidates.contains(&fg) {
        return Some(fg);
    }
    candidates
        .iter()
        .copied()
        .max_by_key(|&h| {
            let (w, ht) = window_size(h);
            (w as i64) * (ht as i64)
        })
}

/// Full path of the exe backing `hwnd`, e.g. `C:\Program Files\...\Code.exe`.
///
/// Sibling of `exe_name_for_hwnd`, which lowercases and keeps only the filename
/// because it exists for matching. Capture needs the real path — it is what
/// gets launched.
///
/// Returns None for processes we cannot open. In practice that means elevated
/// ones: `PROCESS_QUERY_LIMITED_INFORMATION` still fails against a higher
/// integrity level from a medium-integrity caller. Callers should surface that
/// as "couldn't identify" rather than silently dropping the window.
#[cfg(target_os = "windows")]
pub(crate) fn exe_path_for_hwnd(hwnd_usize: usize) -> Option<String> {
    extern "system" {
        fn GetWindowThreadProcessId(hwnd: *mut std::ffi::c_void, pid: *mut u32) -> u32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn QueryFullProcessImageNameW(process: *mut std::ffi::c_void, flags: u32, name: *mut u16, size: *mut u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd_usize as *mut _, &mut pid);
        if pid == 0 { return None; }
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() { return None; }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 { return None; }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// AUMID (`PackageFamilyName!AppId`) of the packaged app backing `hwnd`, or
/// None if the process isn't packaged.
///
/// This is what makes Store apps capturable. Their exe lives under
/// `WindowsApps\` and cannot be launched directly — `shell:AppsFolder\<AUMID>`
/// is the only way in — and the AUMID is not derivable from the exe path. But
/// `GetApplicationUserModelId` hands it straight back for any packaged process,
/// using the same handle we already open for the exe path.
///
/// Returns `APPMODEL_ERROR_NO_APPLICATION` (15703) for ordinary desktop apps,
/// which is the expected, non-exceptional answer for most windows.
#[cfg(target_os = "windows")]
fn aumid_for_pid(pid: u32) -> Option<String> {
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn GetApplicationUserModelId(
            process: *mut std::ffi::c_void,
            length: *mut u32,
            id: *mut u16,
        ) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const ERROR_SUCCESS: i32 = 0;

    if pid == 0 { return None; }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() { return None; }

        // Length is in characters INCLUDING the null terminator, and is an
        // in/out parameter — it must start as the buffer capacity.
        let mut len: u32 = 512;
        let mut buf = vec![0u16; len as usize];
        let rc = GetApplicationUserModelId(handle, &mut len, buf.as_mut_ptr());
        CloseHandle(handle);

        if rc != ERROR_SUCCESS { return None; }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if end == 0 { return None; }
        Some(String::from_utf16_lossy(&buf[..end]))
    }
}

/// Child windows of `hwnd`, direct and nested.
#[cfg(target_os = "windows")]
pub(crate) fn child_windows(hwnd_usize: usize) -> Vec<usize> {
    extern "system" {
        fn EnumChildWindows(
            parent: *mut std::ffi::c_void,
            callback: unsafe extern "system" fn(*mut std::ffi::c_void, isize) -> i32,
            data: isize,
        ) -> i32;
    }
    unsafe extern "system" fn cb(hwnd: *mut std::ffi::c_void, data: isize) -> i32 {
        let list = &mut *(data as *mut Vec<usize>);
        list.push(hwnd as usize);
        1
    }
    let mut list: Vec<usize> = Vec::new();
    unsafe { EnumChildWindows(hwnd_usize as *mut _, cb, &mut list as *mut _ as isize); }
    list
}

/// AUMID (`PackageFamilyName!AppId`) of the packaged app backing `hwnd`, or
/// None if nothing packaged is behind it.
///
/// This is what makes Store apps capturable. Their exe lives under
/// `WindowsApps\` and cannot be launched directly — `shell:AppsFolder\<AUMID>`
/// is the only way in — and the AUMID is not derivable from the exe path.
///
/// Two cases, because Windows hosts UWP windows two different ways:
///
/// 1. **The app owns its own window** (Windows Terminal, Claude, most modern
///    MSIX apps). Asking its own process is enough.
/// 2. **`ApplicationFrameHost.exe` owns the window** (Calculator, Photos,
///    Settings — the older UWP model). The frame host is not packaged, so
///    asking it returns nothing. The real app lives in a child `CoreWindow`
///    belonging to a *different* process, so we walk the children for a
///    foreign PID and ask that one instead. No COM required, unlike the
///    `SHGetPropertyStoreForWindow` route to the same answer.
#[cfg(target_os = "windows")]
pub(crate) fn aumid_for_hwnd(hwnd_usize: usize) -> Option<String> {
    let own_pid = get_hwnd_pid(hwnd_usize);
    if let Some(aumid) = aumid_for_pid(own_pid) {
        return aumid.into();
    }

    for child in child_windows(hwnd_usize) {
        let child_pid = get_hwnd_pid(child);
        // Same PID means it is just a control on the same window — only a
        // different process can be the hosted app.
        if child_pid == 0 || child_pid == own_pid {
            continue;
        }
        if let Some(aumid) = aumid_for_pid(child_pid) {
            return Some(aumid);
        }
    }
    None
}

/// Window title, or None if it has none.
#[cfg(target_os = "windows")]
pub(crate) fn window_title(hwnd_usize: usize) -> Option<String> {
    extern "system" {
        fn GetWindowTextW(hwnd: *mut std::ffi::c_void, text: *mut u16, max: i32) -> i32;
    }
    unsafe {
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(hwnd_usize as *mut _, buf.as_mut_ptr(), buf.len() as i32);
        if n <= 0 { return None; }
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

/// Restored position and size as `(x, y, width, height)` in physical pixels.
///
/// **Uses `GetWindowPlacement`, not `GetWindowRect`, and that matters.** A
/// minimized window's `GetWindowRect` reports roughly `-32000, -32000`; saving
/// that as an item's launch position would park it permanently off-screen.
/// `rcNormalPosition` is the restored rect, which is the arrangement the user
/// actually means to capture.
///
/// Note `rcNormalPosition` is in workspace coordinates, which differ from screen
/// coordinates only when the taskbar is on the top or left edge of the primary
/// monitor. Accepted: the layout editor lets anyone nudge a window afterwards.
#[cfg(target_os = "windows")]
pub(crate) fn window_placement(hwnd_usize: usize) -> Option<(i32, i32, u32, u32)> {
    #[repr(C)]
    struct Point { x: i32, y: i32 }
    #[repr(C)]
    struct Rect { left: i32, top: i32, right: i32, bottom: i32 }
    #[repr(C)]
    struct WindowPlacement {
        length: u32,
        flags: u32,
        show_cmd: u32,
        min_position: Point,
        max_position: Point,
        normal_position: Rect,
    }
    extern "system" {
        fn GetWindowPlacement(hwnd: *mut std::ffi::c_void, wp: *mut WindowPlacement) -> i32;
    }
    unsafe {
        let mut wp = WindowPlacement {
            length: std::mem::size_of::<WindowPlacement>() as u32,
            flags: 0,
            show_cmd: 0,
            min_position: Point { x: 0, y: 0 },
            max_position: Point { x: 0, y: 0 },
            normal_position: Rect { left: 0, top: 0, right: 0, bottom: 0 },
        };
        if GetWindowPlacement(hwnd_usize as *mut _, &mut wp) == 0 {
            return None;
        }
        let r = &wp.normal_position;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || h <= 0 { return None; }
        Some((r.left, r.top, w as u32, h as u32))
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn get_hwnd_pid(hwnd_usize: usize) -> u32 {
    extern "system" {
        fn GetWindowThreadProcessId(hwnd: *mut std::ffi::c_void, pid: *mut u32) -> u32;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd_usize as *mut _, &mut pid); }
    pid
}

// Returns the lowercase exe filename of the process that owns hwnd.
// Used as a fallback when PID matching fails (e.g. Store apps that host their
// window in a different process than the one we spawned).
#[cfg(target_os = "windows")]
fn get_hwnd_exe(hwnd_usize: usize) -> Option<String> {
    extern "system" {
        fn GetWindowThreadProcessId(hwnd: *mut std::ffi::c_void, pid: *mut u32) -> u32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn QueryFullProcessImageNameW(process: *mut std::ffi::c_void, flags: u32, name: *mut u16, size: *mut u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd_usize as *mut _, &mut pid);
        if pid == 0 { return None; }
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() { return None; }
        let mut buf = [0u16; 1024];
        let mut len = 1024u32;
        QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&full)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_ascii_lowercase())
    }
}

#[cfg(target_os = "windows")]
fn get_foreground_hwnd() -> usize {
    extern "system" { fn GetForegroundWindow() -> *mut std::ffi::c_void; }
    unsafe { GetForegroundWindow() as usize }
}

// Searches for a new visible HWND (not in `before`) using a four-tier strategy:
//   1. PID match  — works for regular apps (Command::spawn gives the right PID)
//   2. Exe match  — works for Store apps whose window lives in a hosted process
//   3. Any new    — last-resort on the final poll only
//   4. Foreground changed to already-open window — handles files already open in an app
#[cfg(target_os = "windows")]
fn poll_for_new_window(
    before: &std::collections::HashSet<usize>,
    preferred_pid: Option<u32>,
    preferred_exe: Option<&str>,
    preferred_aumid: Option<&str>,
    watch_id: u64,
    fg_before: usize,
    polls: usize,
    allow_any_new: bool,
) -> Option<usize> {
    use std::thread;
    use std::time::Duration;

    // Selects `h` unless another item's placer already took it. Returning None
    // keeps the caller searching the remaining candidates instead of two items
    // fighting over one window.
    fn take(h: usize, why: &str, poll: usize) -> Option<usize> {
        if try_claim_hwnd(h) {
            crate::debug_log::write_debug_log(&format!(
                "LAUNCH HWND 0x{:X} found ({}) poll={}", h, why, poll
            ));
            Some(h)
        } else {
            crate::debug_log::write_debug_log(&format!(
                "LAUNCH HWND 0x{:X} skipped ({}) — already claimed by an earlier item", h, why
            ));
            None
        }
    }

    for i in 0..polls {
        // Honour an abort request immediately — don't wait for the full poll budget.
        if check_abort() { return None; }
        thread::sleep(Duration::from_millis(300));

        // Ordered (Z-order, topmost first) and filtered — see enumerate_candidate_windows.
        // Windows already claimed by an earlier item are dropped here rather than at
        // selection time, so a tier whose best candidate happens to be taken still
        // considers the remaining ones instead of falling through to the next tier.
        let new_hwnds: Vec<usize> = enumerate_candidate_windows()
            .into_iter()
            .filter(|h| !before.contains(h) && !is_claimed(*h))
            .collect();

        if !new_hwnds.is_empty() {
            // Tier 1: PID
            if let Some(pid) = preferred_pid {
                let matches: Vec<usize> = new_hwnds.iter().copied()
                    .filter(|&h| get_hwnd_pid(h) == pid).collect();
                if let Some(h) = pick_best(&matches) {
                    if let Some(h) = take(h, "PID match", i) { return Some(h); }
                }
            }
            // Tier 1.5: console-app proxy — cmd.exe and powershell.exe don't own their window;
            // conhost.exe (or Windows Terminal) creates it on their behalf. Match that instead.
            let is_console_app = preferred_exe.map_or(false, |e| {
                matches!(e, "cmd.exe" | "powershell.exe" | "pwsh.exe")
            });
            if is_console_app {
                let matches: Vec<usize> = new_hwnds.iter().copied().filter(|&h| {
                    matches!(get_hwnd_exe(h).as_deref(), Some("conhost.exe") | Some("windowsterminal.exe"))
                }).collect();
                if let Some(h) = pick_best(&matches) {
                    if let Some(h) = take(h, "console-host proxy", i) { return Some(h); }
                }
            }
            // Tier 2: exe name (handles Store apps with hosted window process)
            if let Some(exe) = preferred_exe {
                let matches: Vec<usize> = new_hwnds.iter().copied()
                    .filter(|&h| get_hwnd_exe(h).as_deref() == Some(exe)).collect();
                if let Some(h) = pick_best(&matches) {
                    if let Some(h) = take(h, "exe match", i) { return Some(h); }
                }
            }
            // Tier 2.5: Store app identity. Gives packaged apps a real match
            // instead of relying on "any new window".
            if let Some(aumid) = preferred_aumid {
                let matches: Vec<usize> = new_hwnds.iter().copied().filter(|&h| {
                    aumid_for_hwnd(h).map_or(false, |a| a.eq_ignore_ascii_case(aumid))
                }).collect();
                if let Some(h) = pick_best(&matches) {
                    if let Some(h) = take(h, "AUMID match", i) { return Some(h); }
                }
            }
            // Everything below is a guess, so it must never take a window that
            // another item in flight is waiting for (see Watch).
            let unowned: Vec<usize> = new_hwnds.iter().copied()
                .filter(|&h| !belongs_to_other_watch(h, watch_id))
                .collect();
            // Tier 3: any new window — only when the caller allows it.
            // Disabled entirely for the Phase 2 background pass: by the time that
            // runs the next item has already launched, so "any new window" is
            // overwhelmingly likely to be THAT item's window, which would then be
            // dragged to this item's coordinates.
            // Items with no PID/exe hint (File/Folder via open::that) have no specific
            // match to wait for — accept after 2 polls (600ms grace) so a brief
            // transient window doesn't get grabbed on the very first poll.
            // Items with hints that haven't matched yet: last poll only (true last resort).
            if allow_any_new {
                let tier3_ready = if preferred_pid.is_none() && preferred_exe.is_none() && preferred_aumid.is_none() {
                    i >= 2
                } else if preferred_pid.is_none() && preferred_exe.is_none() {
                    // AUMID only: give the identity match 3s before guessing, in
                    // case an app's window reports a different AUMID.
                    i >= 10
                } else {
                    i == polls - 1
                };
                if tier3_ready {
                    if let Some(h) = pick_best(&unowned) {
                        if let Some(h) = take(h, "any-new fallback", i) { return Some(h); }
                    }
                }
            }
        }
        // Tier 4: no new window appeared, but the foreground changed to a window that was
        // already open before launch — the shell focused an existing instance rather than
        // creating a new one. Only for shell-launched items (no spawned PID), starting
        // at poll ≥ 1 (≥600ms) so any transient launcher-window focus has settled. With
        // an exe hint (a file's handler app) the focused window must be that app's.
        if allow_any_new && preferred_pid.is_none() && fg_before != 0 && i >= 1 {
            let fg_now = get_foreground_hwnd();
            if fg_now != fg_before && fg_now != 0 && before.contains(&fg_now) && is_real_app_window(fg_now)
                && !is_claimed(fg_now) && !belongs_to_other_watch(fg_now, watch_id)
                && (preferred_exe.is_none() || get_hwnd_exe(fg_now).as_deref() == preferred_exe) {
                if let Some(h) = take(fg_now, "already-open foreground fallback", i) { return Some(h); }
            }
        }
    }
    None
}

// Positions the window immediately and re-applies after short delays to handle apps
// that reset their own position after initialization.
//
// Desktop targeting is handled entirely upstream by switch-before-launch in
// launch_group. A per-window corrective move used to run here as well, but it
// fell back to simulating the OS "move window to adjacent desktop" shortcut,
// which acts on whatever window holds the FOREGROUND rather than on the HWND
// passed to it. Running from the delayed re-apply thread (+1s / +3s) that was
// frequently a LATER item's window, which then got dragged to the wrong
// desktop. `_virtual_desktop` is retained on the signature so the corrective
// step can be reintroduced later without touching every call site.
#[cfg(target_os = "windows")]
fn apply_window_placement(found: usize, x: i32, y: i32, w: Option<u32>, h: Option<u32>, _virtual_desktop: Option<Vec<u8>>) -> usize {
    use std::thread;
    use std::time::Duration;

    // Walk up to the root-owner window. The PID-matched HWND may be an inner/embedded window
    // (e.g., a conhost pseudo-window inside Windows Terminal). GA_ROOTOWNER (3) follows both
    // the parent and owner chains to find the actual top-level visible frame.
    extern "system" {
        fn GetAncestor(hwnd: *mut std::ffi::c_void, flags: u32) -> *mut std::ffi::c_void;
        fn IsWindowVisible(hwnd: *mut std::ffi::c_void) -> i32;
    }
    let target = unsafe {
        let root = GetAncestor(found as *mut _, 3 /* GA_ROOTOWNER */);
        if !root.is_null() && IsWindowVisible(root) != 0 && root as usize != found {
            crate::debug_log::write_debug_log(&format!(
                "LAUNCH GetAncestor: 0x{:X} → root 0x{:X} (using root)", found, root as usize
            ));
            root as usize
        } else {
            found
        }
    };

    // Claim this HWND with a unique generation counter. The background re-apply
    // thread checks the counter before each re-apply — if a later item claimed
    // the same HWND in the meantime the re-apply is skipped to avoid overwriting
    // a correct placement made by the subsequent item.
    let gen = CLAIM_GEN.fetch_add(1, Ordering::SeqCst);
    claims().lock().unwrap().insert(target, gen);

    place_window(target as *mut _, x, y, w, h);
    crate::debug_log::write_debug_log(&format!(
        "LAUNCH window HWND 0x{:X} positioned at ({}, {}) {}x{}",
        target, x, y,
        w.unwrap_or(0), h.unwrap_or(0)
    ));
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(1000));
        if !check_abort() && claims().lock().unwrap().get(&target) == Some(&gen) {
            place_window(target as *mut _, x, y, w, h);
        }
        thread::sleep(Duration::from_millis(2000));
        if !check_abort() && claims().lock().unwrap().get(&target) == Some(&gen) {
            place_window(target as *mut _, x, y, w, h);
        }
    });
    target
}

// Lowercase exe name of the app Windows opens this file with — the file itself
// for programs. None when unknown, or when it is a shared host that would match
// unrelated windows.
#[cfg(target_os = "windows")]
pub(crate) fn handler_exe_for(path: &str) -> Option<String> {
    let p = std::path::Path::new(path);
    let ext = p.extension()?.to_string_lossy().to_ascii_lowercase();
    if ext == "exe" {
        return p.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase());
    }
    if matches!(ext.as_str(), "lnk" | "url" | "bat" | "cmd" | "ps1" | "vbs") {
        return None; // shortcuts and scripts: the window comes from something else
    }
    #[link(name = "shlwapi")]
    extern "system" {
        fn AssocQueryStringW(flags: u32, str: u32, assoc: *const u16, extra: *const u16, out: *mut u16, out_len: *mut u32) -> i32;
    }
    const ASSOCSTR_EXECUTABLE: u32 = 2;
    let dotted: Vec<u16> = format!(".{}", ext).encode_utf16().chain(std::iter::once(0)).collect();
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let hr = unsafe { AssocQueryStringW(0, ASSOCSTR_EXECUTABLE, dotted.as_ptr(), std::ptr::null(), buf.as_mut_ptr(), &mut len) };
    if hr != 0 { return None; }
    let full = String::from_utf16_lossy(&buf[..(len as usize).saturating_sub(1)]);
    let exe = std::path::Path::new(&full).file_name()?.to_string_lossy().to_ascii_lowercase();
    if is_shared_host(&exe) || exe == "rundll32.exe" || exe == "openwith.exe" { None } else { Some(exe) }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn handler_exe_for(_path: &str) -> Option<String> {
    None
}

// A borderless popup with no title bar: the shape of a splash screen
// (Outlook, OneNote, Office in general, many games and launchers).
#[cfg(target_os = "windows")]
fn looks_like_splash(hwnd: usize) -> bool {
    extern "system" { fn GetWindowLongPtrW(hwnd: *mut std::ffi::c_void, index: i32) -> isize; }
    const GWL_STYLE: i32 = -16;
    const WS_CAPTION: isize = 0x00C0_0000;
    let style = unsafe { GetWindowLongPtrW(hwnd as *mut _, GWL_STYLE) };
    style & WS_CAPTION != WS_CAPTION
}

#[cfg(target_os = "windows")]
fn window_alive(hwnd: usize) -> bool {
    extern "system" {
        fn IsWindow(hwnd: *mut std::ffi::c_void) -> i32;
        fn IsWindowVisible(hwnd: *mut std::ffi::c_void) -> i32;
    }
    unsafe { IsWindow(hwnd as *mut _) != 0 && IsWindowVisible(hwnd as *mut _) != 0 }
}

// Processes that host windows for many unrelated things: following "the same
// exe" through them would wander off to some other window.
#[cfg(target_os = "windows")]
fn is_shared_host(exe: &str) -> bool {
    matches!(exe, "explorer.exe" | "applicationframehost.exe" | "conhost.exe" | "windowsterminal.exe")
}

// SPLASH SCREENS. Outlook, OneNote and friends show a small splash window
// first; the real window replaces it a few seconds later. The placer used to
// find the splash, position it, and consider the job done — so the real window
// opened wherever the app liked, and worse, it was an unclaimed new window that
// the NEXT item's any-new fallback could grab.
//
// After placing, keep following the item: if the placed window disappears, or
// it is a borderless splash and a proper titled window from the same app shows
// up, move the placement onto that window. The item's Watch is held for the
// whole time, so no other item can take the real window in the meantime.
#[cfg(target_os = "windows")]
fn settle_after_splash(
    mut placed: usize,
    before: &std::collections::HashSet<usize>,
    pid: Option<u32>,
    exe: Option<String>,
    aumid: Option<String>,
    group: &Option<String>,
    x: i32, y: i32, w: Option<u32>, h: Option<u32>,
    virtual_desktop: Option<Vec<u8>>,
) {
    use std::time::{Duration, Instant};

    let start = Instant::now();
    // A titled window that is still there after 6s is the real thing. A
    // splash-shaped one gets 40s for its successor (Outlook can take 20s+ cold).
    let quiet = Duration::from_secs(6);
    let limit = Duration::from_secs(40);

    let matches_item = |c: usize| -> bool {
        pid.map_or(false, |p| get_hwnd_pid(c) == p)
            || (exe.is_some() && get_hwnd_exe(c) == exe)
            || aumid.as_deref().map_or(false, |a| {
                aumid_for_hwnd(c).map_or(false, |got| got.eq_ignore_ascii_case(a))
            })
    };

    while start.elapsed() < limit && !check_abort() {
        let alive = window_alive(placed);
        let splash = alive && looks_like_splash(placed);
        if alive && !splash && start.elapsed() >= quiet {
            break;
        }
        if !alive || splash {
            let candidates: Vec<usize> = enumerate_candidate_windows().into_iter()
                .filter(|&c| c != placed && !before.contains(&c) && !is_claimed(c) && matches_item(c))
                .collect();
            let titled: Vec<usize> = candidates.iter().copied().filter(|&c| !looks_like_splash(c)).collect();
            // A titled successor always wins. If the splash closed and only
            // borderless windows are left, the app is simply frameless (Discord,
            // Spotify): take one of those.
            let pick = pick_best(&titled).or_else(|| if !alive { pick_best(&candidates) } else { None });
            if let Some(next) = pick {
                if try_claim_hwnd(next) {
                    crate::debug_log::write_debug_log(&format!(
                        "LAUNCH splash 0x{:X} -> real window 0x{:X} after {}ms",
                        placed, next, start.elapsed().as_millis()
                    ));
                    placed = apply_window_placement(next, x, y, w, h, virtual_desktop.clone());
                    record_group_window(group, placed);
                    if !looks_like_splash(placed) { break; }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

// Phase 1 runs synchronously on the caller's thread, blocking until the window appears.
// This is "launch confirmation": the next item is not launched (and no desktop switch happens)
// until the current item's window has been found. Fast apps exit at poll=0 (~300ms).
// Cold-start Windows Terminal takes 5-6s — with 50 polls × 300ms = 15s ceiling, even
// slow apps are confirmed before we switch away for the next item.
// Phase 2 is a background safety net for slower apps, up to ~60s in total.
// Both phases hold the item's Watch, and so does the splash settle that follows.
#[cfg(target_os = "windows")]
fn position_window_by_snapshot(
    before: std::collections::HashSet<usize>,
    preferred_pid: Option<u32>,
    preferred_exe: Option<String>,
    preferred_aumid: Option<String>,
    fg_before: usize,
    x: i32, y: i32, w: Option<u32>, h: Option<u32>,
    virtual_desktop: Option<Vec<u8>>,
) {
    use std::thread;

    let watch = add_watch(preferred_pid, preferred_exe.clone(), preferred_aumid.clone());
    let group = current_launch_group().lock().unwrap().clone();
    let has_hint = preferred_pid.is_some() || preferred_exe.is_some() || preferred_aumid.is_some();

    // --- Phase 1: synchronous — wait for launch confirmation ---
    // Items with no hint (File/Folder/Script-open) rely on tier-3 any-new,
    // which fires at poll ≥ 2 (600ms). If nothing appears by poll 10 (3s) the file
    // likely opened inside an existing app window (e.g. tabbed Notepad) — bail early.
    // Items with a hint (App/Script-run/Store) keep 50 polls (15s) for slow cold-start apps.
    // Shell-launched items with only an exe hint (a file's handler app) also get
    // the short wait: the file may open as a tab in a window that already exists,
    // and holding up the whole launch 15s for that would be worse. If their app is
    // just slow, phase 2 still places it in the background.
    let phase1_polls = if preferred_pid.is_some() || preferred_aumid.is_some() { 50 } else { 10 };
    if let Some(found) = poll_for_new_window(&before, preferred_pid, preferred_exe.as_deref(), preferred_aumid.as_deref(), watch.0, fg_before, phase1_polls, true) {
        let placed = apply_window_placement(found, x, y, w, h, virtual_desktop.clone());
        record_group_window(&group, placed);
        // Hint-less items: follow the exe of the window that was found, so a
        // splash -> real window handover can still be recognised.
        let mut exe = preferred_exe.clone();
        if !has_hint {
            exe = get_hwnd_exe(placed).filter(|e| !is_shared_host(e));
            update_watch_exe(watch.0, exe.clone());
        }
        thread::spawn(move || {
            let _watch = watch;
            settle_after_splash(placed, &before, preferred_pid, exe, preferred_aumid, &group, x, y, w, h, virtual_desktop);
        });
        return;
    }

    // --- Phase 2: background fallback for slow apps ---
    // Only for items with a hint, and ONLY via a real match (allow_any_new = false).
    // By the time this thread runs the next item has already launched, so an
    // any-new match here would almost always grab THAT item's window.
    if !has_hint {
        return;
    }
    thread::spawn(move || {
        let _watch = &watch;
        // 150 × 300ms = 45s more, ~60s in total with phase 1.
        if let Some(found) = poll_for_new_window(&before, preferred_pid, preferred_exe.as_deref(), preferred_aumid.as_deref(), watch.0, fg_before, 150, false) {
            let placed = apply_window_placement(found, x, y, w, h, virtual_desktop.clone());
            record_group_window(&group, placed);
            settle_after_splash(placed, &before, preferred_pid, preferred_exe, preferred_aumid, &group, x, y, w, h, virtual_desktop);
        }
    });
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct PointI32 { x: i32, y: i32 }

#[cfg(target_os = "windows")]
#[repr(C)]
struct RectI32 { left: i32, top: i32, right: i32, bottom: i32 }

#[cfg(target_os = "windows")]
#[repr(C)]
struct WindowPlacement {
    length: u32,
    flags: u32,
    show_cmd: u32,
    pt_min_position: PointI32,
    pt_max_position: PointI32,
    rc_normal_position: RectI32,
}

#[cfg(target_os = "windows")]
fn place_window(hwnd: *mut std::ffi::c_void, x: i32, y: i32, w: Option<u32>, h: Option<u32>) {
    extern "system" {
        fn SetWindowPos(
            hwnd: *mut std::ffi::c_void,
            insert: *mut std::ffi::c_void,
            x: i32, y: i32, cx: i32, cy: i32,
            flags: u32,
        ) -> i32;
        fn IsZoomed(hwnd: *mut std::ffi::c_void) -> i32;
        fn SetWindowPlacement(hwnd: *mut std::ffi::c_void, placement: *const WindowPlacement) -> i32;
    }

    // Browsers (and some other apps) remember their last window state per profile —
    // if the browser was last closed maximized, every new window opens maximized
    // too, regardless of --new-window. A plain SetWindowPos below can't override
    // this: while WS_MAXIMIZE is set, Windows keeps rendering the window full-screen
    // no matter what rect you pass it. Clear the maximized state first via
    // SetWindowPlacement, which can set both the show state and the restored rect
    // in one atomic call. (Deliberately not ShowWindow(SW_RESTORE) + SetWindowPos as
    // two separate calls — that sequence is what triggers the Windows 11 snap/restore
    // tracking bug described below, where the window reverts to its pre-snap position
    // on a later call.)
    if let (Some(cw), Some(ch)) = (w, h) {
        let is_maximized = unsafe { IsZoomed(hwnd) != 0 };
        if is_maximized {
            const SW_SHOWNORMAL: u32 = 1;
            let placement = WindowPlacement {
                length: std::mem::size_of::<WindowPlacement>() as u32,
                flags: 0,
                show_cmd: SW_SHOWNORMAL,
                pt_min_position: PointI32 { x: 0, y: 0 },
                pt_max_position: PointI32 { x: 0, y: 0 },
                rc_normal_position: RectI32 { left: x, top: y, right: x + cw as i32, bottom: y + ch as i32 },
            };
            unsafe { SetWindowPlacement(hwnd, &placement); }
            crate::debug_log::write_debug_log(&format!(
                "LAUNCH window HWND 0x{:X} was maximized — restored via SetWindowPlacement to ({}, {}) {}x{}",
                hwnd as usize, x, y, cw, ch
            ));
            return;
        }
    }

    // Do NOT call ShowWindow before SetWindowPos.
    // poll_for_new_window already verifies IsWindowVisible, so the window is visible.
    // Any ShowWindow call (SW_RESTORE or SW_SHOWNOACTIVATE) before SetWindowPos triggers
    // Windows 11's snap/restore tracking when the saved height exceeds the screen height,
    // causing the window to revert to its pre-snap position on subsequent calls.
    // SWP_FRAMECHANGED forces the window to recalculate its frame, clearing snap state.
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;
    unsafe {
        match (w, h) {
            (Some(cw), Some(ch)) => {
                SetWindowPos(hwnd, std::ptr::null_mut(), x, y, cw as i32, ch as i32, SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
            }
            _ => {
                SetWindowPos(hwnd, std::ptr::null_mut(), x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn set_cursor_to_monitor_center(monitor_idx: u32) {
    extern "system" {
        fn EnumDisplayMonitors(
            hdc: *mut std::ffi::c_void,
            clip: *const std::ffi::c_void,
            callback: unsafe extern "system" fn(
                *mut std::ffi::c_void,
                *mut std::ffi::c_void,
                *mut [i32; 4],
                isize,
            ) -> i32,
            data: isize,
        ) -> i32;
        fn SetCursorPos(x: i32, y: i32) -> i32;
    }

    struct MonitorTarget {
        idx: u32,
        current: u32,
        x: i32,
        y: i32,
        found: bool,
    }

    unsafe extern "system" fn cb(
        _hmon: *mut std::ffi::c_void,
        _hdc: *mut std::ffi::c_void,
        rect: *mut [i32; 4],
        data: isize,
    ) -> i32 {
        let target = &mut *(data as *mut MonitorTarget);
        if target.current == target.idx {
            let r = &*rect;
            target.x = r[0] + (r[2] - r[0]) / 2;
            target.y = r[1] + (r[3] - r[1]) / 2;
            target.found = true;
        }
        target.current += 1;
        1
    }

    let mut target = MonitorTarget { idx: monitor_idx, current: 0, x: 0, y: 0, found: false };
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            cb,
            &mut target as *mut _ as isize,
        );
        if target.found {
            SetCursorPos(target.x, target.y);
        }
    }
}

/// Which shell a terminal item targets — drives both the generated script's
/// extension and how it gets launched with an attached command file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalShell {
    Cmd,
    PowerShell,
    #[cfg(target_os = "linux")]
    Bash,
}

impl TerminalShell {
    pub fn script_extension(&self) -> &'static str {
        match self {
            TerminalShell::Cmd => "bat",
            TerminalShell::PowerShell => "ps1",
            #[cfg(target_os = "linux")]
            TerminalShell::Bash => "sh",
        }
    }
}

/// Classifies a path as a known terminal shell (cmd.exe / powershell.exe /
/// pwsh.exe), or None for anything else. Used both at launch time (to decide
/// how to invoke an attached command file) and from the frontend's "Edit
/// Command Line" flow (to decide the right script extension / detect whether
/// a linked file already matches and can be used as-is).
pub fn terminal_shell_kind(path: &str) -> Option<TerminalShell> {
    #[cfg(target_os = "linux")]
    if crate::linux::is_terminal_app(path) { return Some(TerminalShell::Bash); }
    let name = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();
    match name.as_str() {
        "cmd.exe" => Some(TerminalShell::Cmd),
        "powershell.exe" | "pwsh.exe" => Some(TerminalShell::PowerShell),
        _ => None,
    }
}

#[cfg(not(target_os = "linux"))]
fn is_chromium_based(path: &str) -> bool {
    let name = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();
    matches!(name.as_str(),
        "chrome.exe" | "msedge.exe" | "brave.exe" | "chromium.exe" |
        "vivaldi.exe" | "opera.exe" | "operagx.exe" | "arc.exe" | "thorium.exe"
    )
}

fn collect_browser_urls(
    items: &[Item],
    preferred_browser: Option<&str>,
) -> (HashMap<String, Vec<String>>, Vec<String>) {
    let mut browser_urls: HashMap<String, Vec<String>> = HashMap::new();
    let mut fallback_urls: Vec<String> = Vec::new();

    for item in items {
        if let ItemType::Url = &item.item_type {
            if item.launch_x.is_some() || item.launch_virtual_desktop.is_some() { continue; }

            let url_list: Vec<String> = if !item.urls.is_empty() {
                item.urls.clone()
            } else if let Some(v) = &item.value {
                vec![v.clone()]
            } else {
                continue;
            };

            let browser = item.path.as_deref().or(preferred_browser);
            match browser {
                Some(b) => browser_urls.entry(b.to_string()).or_default().extend(url_list),
                None => fallback_urls.extend(url_list),
            }
        }
    }
    (browser_urls, fallback_urls)
}

// Opens every URL as its own tab.
//
// Chromium-based browsers (Edge, Chrome, Brave, …) do NOT reliably honour a
// multi-URL command line when an instance is already running: the second
// process hands its command line to the existing instance, which opens one tab
// and then navigates THAT SAME TAB through the remaining URLs. The visible
// result is a blank tab plus a single tab showing whichever URL came last.
// Passing --new-window doesn't help — the hand-off happens before the flag is
// considered. Spawning one invocation per URL is the only approach that
// reliably yields one tab per URL, running or not.
//
// Non-Chromium browsers (Firefox et al.) handle a multi-URL command line
// correctly, so they keep the single-invocation path.
#[cfg(target_os = "linux")]
fn open_urls_in_browser(browser: &str, urls: &[String]) -> Result<(), String> {
    crate::linux::open_in_browser(browser, urls).map(|_| ())
}

/// Opens a file, folder or address with whatever the user has set for it.
pub(crate) fn open_target(target: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    return crate::linux::open_path(target).map(|_| ());
    #[cfg(not(target_os = "linux"))]
    return open::that(target).map_err(|e| format!("Failed to open '{}': {}", target, e));
}

#[cfg(not(target_os = "linux"))]
fn open_urls_in_browser(browser: &str, urls: &[String]) -> Result<(), String> {
    if urls.is_empty() {
        return Ok(());
    }
    if !is_chromium_based(browser) {
        Command::new(browser)
            .args(urls)
            .spawn()
            .map_err(|e| format!("Failed to open URLs in '{}': {}", browser, e))?;
        return Ok(());
    }

    Command::new(browser)
        .arg(&urls[0])
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to open URLs in '{}': {}", browser, e))?;
    open_extra_tabs(browser, &urls[1..]);
    Ok(())
}

// Opens `urls` as additional tabs in the browser window that was just launched.
// The initial pause lets a cold-starting browser finish coming up — handing it
// more URLs before its window exists gets them dropped. Failures are logged and
// skipped rather than aborting: losing one tab shouldn't fail the whole launch.
#[cfg(not(target_os = "linux"))]
fn open_extra_tabs(browser: &str, urls: &[String]) {
    use std::thread;
    use std::time::Duration;

    if urls.is_empty() {
        return;
    }
    thread::sleep(Duration::from_millis(1200));
    for url in urls {
        if let Err(e) = Command::new(browser)
            .arg(url)
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            crate::debug_log::write_debug_log(&format!(
                "LAUNCH extra tab '{}' failed in '{}': {}", url, browser, e
            ));
        }
        thread::sleep(Duration::from_millis(400));
    }
}

#[cfg(target_os = "windows")]
fn shell_execute_runas(path: &str, parameters: Option<&str>) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    #[repr(C)]
    struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: *mut std::ffi::c_void,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: *mut std::ffi::c_void,
        lp_id_list: *mut std::ffi::c_void,
        lp_class: *const u16,
        h_key_class: *mut std::ffi::c_void,
        dw_hot_key: u32,
        _union_padding: u32,
        h_monitor: *mut std::ffi::c_void,
        h_process: *mut std::ffi::c_void,
    }

    extern "system" {
        fn ShellExecuteExW(info: *mut ShellExecuteInfoW) -> i32;
    }

    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
    const SW_SHOWNORMAL: i32 = 1;

    let verb = to_wide("runas");
    let file = to_wide(path);
    // Kept alive through the ShellExecuteExW call below, same as verb/file.
    let params_wide = parameters.map(to_wide);

    let mut info = ShellExecuteInfoW {
        cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
        f_mask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: std::ptr::null_mut(),
        lp_verb: verb.as_ptr(),
        lp_file: file.as_ptr(),
        lp_parameters: params_wide.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
        lp_directory: std::ptr::null(),
        n_show: SW_SHOWNORMAL,
        h_inst_app: std::ptr::null_mut(),
        lp_id_list: std::ptr::null_mut(),
        lp_class: std::ptr::null(),
        h_key_class: std::ptr::null_mut(),
        dw_hot_key: 0,
        _union_padding: 0,
        h_monitor: std::ptr::null_mut(),
        h_process: std::ptr::null_mut(),
    };

    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok == 0 {
        Err(format!(
            "Failed to launch '{}' as administrator (user may have cancelled UAC prompt)",
            path
        ))
    } else {
        Ok(())
    }
}

/// Launches a path/URI via ShellExecuteExW with the plain "open" verb — used
/// for packaged/MSIX apps via a shell:AppsFolder\<AUMID> URI, since
/// Command::spawn() (CreateProcess) can't resolve shell namespace paths.
#[cfg(target_os = "windows")]
fn shell_execute_open(path: &str) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    #[repr(C)]
    struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: *mut std::ffi::c_void,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: *mut std::ffi::c_void,
        lp_id_list: *mut std::ffi::c_void,
        lp_class: *const u16,
        h_key_class: *mut std::ffi::c_void,
        dw_hot_key: u32,
        _union_padding: u32,
        h_monitor: *mut std::ffi::c_void,
        h_process: *mut std::ffi::c_void,
    }

    extern "system" {
        fn ShellExecuteExW(info: *mut ShellExecuteInfoW) -> i32;
    }

    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
    const SW_SHOWNORMAL: i32 = 1;

    let verb = to_wide("open");
    let file = to_wide(path);

    let mut info = ShellExecuteInfoW {
        cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
        f_mask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: std::ptr::null_mut(),
        lp_verb: verb.as_ptr(),
        lp_file: file.as_ptr(),
        lp_parameters: std::ptr::null(),
        lp_directory: std::ptr::null(),
        n_show: SW_SHOWNORMAL,
        h_inst_app: std::ptr::null_mut(),
        lp_id_list: std::ptr::null_mut(),
        lp_class: std::ptr::null(),
        h_key_class: std::ptr::null_mut(),
        dw_hot_key: 0,
        _union_padding: 0,
        h_monitor: std::ptr::null_mut(),
        h_process: std::ptr::null_mut(),
    };

    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok == 0 {
        Err(format!("Failed to launch packaged app '{}'", path))
    } else {
        Ok(())
    }
}

/// Short hex rendering of a virtual desktop GUID, for debug logging.
/// First 4 bytes are plenty to tell desktops apart while staying readable.
fn guid_hex(guid: &[u8]) -> String {
    if guid.is_empty() {
        return "<empty>".to_string();
    }
    guid.iter().take(4).map(|b| format!("{:02x}", b)).collect::<String>()
}

fn emit_progress(app: &Option<tauri::AppHandle>, msg: &str) {
    if let Some(h) = app {
        let _ = h.emit("launch-progress", msg);
    }
}

fn item_display_name(item: &Item) -> String {
    match &item.item_type {
        ItemType::Steam => item.path.clone().unwrap_or_else(|| "Steam Game".to_string()),
        ItemType::Url => item.value.clone()
            .or_else(|| item.urls.first().cloned())
            .unwrap_or_else(|| "URL".to_string()),
        _ => item.path.clone()
            .and_then(|p| std::path::Path::new(&p).file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string()))
            .or_else(|| item.value.clone())
            .unwrap_or_else(|| "Item".to_string()),
    }
}

pub fn launch_group(group_id: &str, config: &AppConfig) -> Result<(), String> {
    launch_group_inner(group_id, config, None)
}

pub fn launch_group_with_handle(group_id: &str, config: &AppConfig, app: tauri::AppHandle) -> Result<(), String> {
    launch_group_inner(group_id, config, Some(app))
}

/// Linux: windows are moved to their workspace after opening, so unlike Windows
/// there are no desktop batches and no switching the user's view around.
#[cfg(target_os = "linux")]
fn launch_items(group: &crate::config::Group, config: &AppConfig, app: &Option<tauri::AppHandle>) {
    let preferred = config.preferred_browser.as_deref();
    crate::linux_windows::begin_launch();
    let tabbed = |i: &Item| i.item_type == ItemType::Url && i.launch_x.is_none() && i.launch_virtual_desktop.is_none();
    let run = |name: String, item: &Item| {
        emit_progress(app, &format!("Launching {}…", name));
        crate::debug_log::write_debug_log(&format!("LAUNCH item type={:?} path={:?}", item.item_type, item.path));
        let started = crate::linux_windows::launch(&group.id, item, preferred, || crate::linux::start_item(item, preferred));
        if let Err(e) = started {
            crate::debug_log::write_debug_log(&format!("LAUNCH item failed: {}", e));
            emit_progress(app, &format!("Skipped {} — {}", name, e));
        }
    };
    for item in group.items.iter().filter(|i| !tabbed(i)) {
        if check_abort() {
            ABORT_LAUNCH.store(false, Ordering::SeqCst);
            emit_progress(app, "Launch aborted.");
            return;
        }
        run(item_display_name(item), item);
    }
    // Websites with no place of their own open as tabs of one window per browser.
    let mut browsers: Vec<Item> = Vec::new();
    for item in group.items.iter().filter(|i| tabbed(i)) {
        let urls = if item.urls.is_empty() { item.value.iter().cloned().collect() } else { item.urls.clone() };
        match browsers.iter_mut().find(|b| b.path == item.path) {
            Some(b) => b.urls.extend(urls),
            None => browsers.push(Item { urls, ..item.clone() }),
        }
    }
    for item in &browsers {
        run(format!("{} website{}", item.urls.len(), if item.urls.len() == 1 { "" } else { "s" }), item);
    }
}

#[cfg_attr(target_os = "linux", allow(unreachable_code))]
fn launch_group_inner(group_id: &str, config: &AppConfig, app: Option<tauri::AppHandle>) -> Result<(), String> {
    let group = config
        .groups
        .iter()
        .find(|g| g.id == group_id)
        .ok_or_else(|| format!("Group '{}' not found", group_id))?;
    crate::debug_log::write_debug_log(&format!(
        "LAUNCH group \"{}\" ({} items)", group.name, group.items.len()
    ));

    // Reset per-launch window ownership. Without this, HWNDs claimed during an
    // earlier launch would still be marked as taken and would block a legitimate
    // match on this one.
    #[cfg(target_os = "windows")]
    clear_claimed_hwnds();
    *current_launch_group().lock().unwrap() = Some(group_id.to_string());
    let _launching = LaunchingGuard::new();
    #[cfg(target_os = "linux")]
    {
        launch_items(group, config, &app);
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    let windows_before = collect_visible_hwnds();

    // Read current desktop once and track it manually throughout the launch sequence.
    // Re-reading from the registry mid-sequence returns stale data — the registry lags
    // behind keyboard-simulated switches, causing wrong step counts on the 3rd+ item.
    #[cfg(target_os = "windows")]
    let needs_vd = group.items.iter().any(|i| i.launch_virtual_desktop.is_some());
    #[cfg(target_os = "windows")]
    let original_desktop: Option<Vec<u8>> = if needs_vd {
        crate::virtual_desktop::get_current_virtual_desktop_guid()
    } else {
        None
    };
    #[cfg(target_os = "windows")]
    let mut current_desktop: Vec<u8> = original_desktop.clone().unwrap_or_default();

    // Windows: when at least one item has an explicit desktop target, build ordered batches
    // (grouped by target GUID, first-appearance order) and execute each batch with a single
    // desktop switch. Items with no explicit target are folded into the Desktop-1 batch.
    // When no items have explicit targets (needs_vd = false), fall through to the sequential
    // path below — identical to pre-batch behavior, no VD switches.
    #[cfg(target_os = "windows")]
    if needs_vd {
        let desktop_1_guid: Vec<u8> = {
            let desktops = crate::virtual_desktop::get_virtual_desktops();
            desktops.into_iter().next().map(|d| d.guid).unwrap_or_default()
        };
        let mut batches: Vec<(Vec<u8>, Vec<&Item>)> = Vec::new();
        for item in &group.items {
            // URL items without a position or explicit desktop skip the batch loop entirely;
            // they are collected into the multi-tab batch at the end of launch_group.
            let in_batch = !matches!(item.item_type, ItemType::Url)
                || item.launch_x.is_some()
                || item.launch_virtual_desktop.is_some();
            if !in_batch { continue; }
            let target = item.launch_virtual_desktop.clone()
                .unwrap_or_else(|| desktop_1_guid.clone());
            match batches.iter_mut().find(|(guid, _)| *guid == target) {
                Some(batch) => batch.1.push(item),
                None => batches.push((target, vec![item])),
            }
        }
        // Track GUID remaps: old GUID → new GUID (for deleted desktops we recreate).
        let mut guid_remaps: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();

        for (target_guid, items) in &batches {
            if check_abort() {
                ABORT_LAUNCH.store(false, Ordering::SeqCst);
                emit_progress(&app, "Launch aborted.");
                return Ok(());
            }
            // Resolve the actual target: if this GUID was remapped earlier, use the new one.
            let resolved_guid = guid_remaps.get(target_guid).cloned().unwrap_or_else(|| target_guid.clone());

            // Check whether the target desktop still exists; create one if it doesn't.
            let effective_guid = {
                let desktops = crate::virtual_desktop::get_virtual_desktops();
                let exists = desktops.iter().any(|d| d.guid.as_slice() == resolved_guid.as_slice());

                // Diagnostic for the "target desktop missing" case. Resolution
                // failing when the user demonstrably picked a live desktop means
                // the saved GUID and the registry's GUIDs disagree, and the only
                // way to tell WHY is to see both.
                if !exists {
                    crate::debug_log::write_debug_log(&format!(
                        "LAUNCH GUID MISMATCH: wanted {} | saved_index={:?} | {} desktop(s) present: [{}]",
                        guid_hex(&resolved_guid),
                        items.iter().find_map(|i| i.launch_desktop_index),
                        desktops.len(),
                        desktops.iter()
                            .map(|d| guid_hex(&d.guid))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }

                if exists {
                    resolved_guid.clone()
                } else if let Some(target_desktop) = items.iter()
                    .find_map(|i| i.launch_desktop_index)
                    .and_then(|idx| desktops.get(idx as usize))
                {
                    // GUID no longer matches anything — this does NOT necessarily mean
                    // the desktop was deleted. Windows can regenerate virtual desktop
                    // GUIDs across reboots / Explorer restarts even when the desktop
                    // count and order haven't changed at all. Fall back to "whatever
                    // desktop is currently at the saved position" before assuming
                    // deletion and creating a brand new desktop (which used to happen
                    // every single launch, piling up extra desktops each time).
                    crate::debug_log::write_debug_log(&format!(
                        "LAUNCH target GUID missing — falling back to desktop at saved position {}",
                        target_desktop.index
                    ));
                    target_desktop.guid.clone()
                } else if items.iter().find_map(|i| i.launch_desktop_index).is_none() {
                    // No GUID match AND no saved position. Nothing indicates
                    // WHICH desktop was wanted, so creating one is a guess — and
                    // a costly one, since it repeats on every launch and piles
                    // up desktops.
                    //
                    // Fall back to the desktop the user was on when they hit
                    // Launch, NOT the current one. "Current" is wherever the
                    // previous batch happened to leave us, which is an artefact
                    // of processing order — an unresolvable item would get
                    // dragged along behind whichever item was handled before it.
                    let fallback = original_desktop.clone().unwrap_or_else(|| current_desktop.clone());
                    crate::debug_log::write_debug_log(&format!(
                        "LAUNCH target desktop unresolvable and no saved position — using starting desktop {}",
                        guid_hex(&fallback)
                    ));
                    emit_progress(&app, "Saved desktop not found - launching on your starting desktop");
                    fallback
                } else {
                    // A position WAS saved but is now out of range: positive
                    // evidence a desktop that used to exist has been removed.
                    // Recreating is the right call here.
                    crate::debug_log::write_debug_log("LAUNCH saved desktop position no longer exists — creating new desktop");
                    emit_progress(&app, "Creating missing desktop…");
                    match crate::virtual_desktop::create_virtual_desktop() {
                        Some(new_guid) => {
                            crate::debug_log::write_debug_log("LAUNCH new desktop created");
                            // Record remap so subsequent items targeting the same missing GUID land here too
                            guid_remaps.insert(target_guid.clone(), new_guid.clone());
                            // Win+Ctrl+D CREATES the desktop and SWITCHES to it, so we
                            // are already standing on it. Record that here — otherwise
                            // current_desktop still names the old desktop, the check
                            // below sees a difference, and it fires arrow presses
                            // measured from a stale origin that walk us straight off
                            // the desktop we just arrived on.
                            current_desktop = new_guid.clone();
                            new_guid
                        }
                        None => {
                            crate::debug_log::write_debug_log("LAUNCH failed to create desktop — launching on current");
                            current_desktop.clone()
                        }
                    }
                }
            };

            if effective_guid.as_slice() != current_desktop.as_slice() {
                let desktop_name = {
                    let desktops = crate::virtual_desktop::get_virtual_desktops();
                    desktops.iter()
                        .find(|d| d.guid.as_slice() == effective_guid.as_slice())
                        .map(|d| if d.name.is_empty() { format!("Desktop {}", d.index + 1) } else { d.name.clone() })
                        .unwrap_or_else(|| "desktop".to_string())
                };
                emit_progress(&app, &format!("Switching to {}…", desktop_name));
                crate::debug_log::write_debug_log(&format!(
                    "LAUNCH batch switching desktop ({} item(s))", items.len()
                ));
                let mut switched = crate::virtual_desktop::switch_virtual_desktop(&current_desktop, &effective_guid);

                // A failed switch leaves us on an UNKNOWN desktop — some steps of
                // the chord may have landed before it stalled. Recording the
                // target anyway (which is what used to happen) meant every later
                // batch counted its arrow presses from a position we were never
                // actually at, so the error compounded and items scattered across
                // the wrong desktops.
                //
                // Re-read the real position from the registry and retry once from
                // there. A single retry covers the common cause: a transient stall
                // under load, or a keypress the shell dropped.
                if !switched {
                    crate::debug_log::write_debug_log("LAUNCH batch desktop switch failed — re-reading actual desktop");
                    match crate::virtual_desktop::get_current_virtual_desktop_guid() {
                        Some(actual) => {
                            current_desktop = actual;
                            if current_desktop.as_slice() != effective_guid.as_slice() {
                                crate::debug_log::write_debug_log("LAUNCH retrying desktop switch from actual position");
                                switched = crate::virtual_desktop::switch_virtual_desktop(&current_desktop, &effective_guid);
                            } else {
                                // The switch actually completed after the poll gave up.
                                switched = true;
                            }
                        }
                        None => {
                            crate::debug_log::write_debug_log("LAUNCH could not read current desktop — launching wherever we are");
                        }
                    }
                }

                if switched {
                    current_desktop = effective_guid.clone();
                } else {
                    // Still not there. Launch anyway rather than dropping the
                    // user's items, but leave current_desktop reflecting reality
                    // so the NEXT batch is measured from a true origin.
                    if let Some(actual) = crate::virtual_desktop::get_current_virtual_desktop_guid() {
                        current_desktop = actual;
                    }
                    crate::debug_log::write_debug_log("LAUNCH proceeding on current desktop — target unreachable");
                    emit_progress(&app, "Could not switch desktop - launching here");
                }
            }
            for item in items {
                if check_abort() {
                    ABORT_LAUNCH.store(false, Ordering::SeqCst);
                    emit_progress(&app, "Launch aborted.");
                    return Ok(());
                }
                emit_progress(&app, &format!("Launching {}…", item_display_name(item)));
                crate::debug_log::write_debug_log(&format!(
                    "LAUNCH item type={:?} path=\"{}\"",
                    item.item_type,
                    item.path.as_deref().or(item.value.as_deref()).unwrap_or("?")
                ));
                // One bad item (e.g. a url-type item that somehow ended up with no
                // actual URL) used to silently abort every item after it via `?`.
                // Log and move on instead — the rest of the group still launches.
                if let Err(e) = launch_item(item, &config.preferred_browser) {
                    crate::debug_log::write_debug_log(&format!("LAUNCH item failed: {}", e));
                    emit_progress(&app, &format!("Skipped {} — {}", item_display_name(item), e));
                }
            }
        }
    }

    // Sequential fallback — two cases:
    // (a) Windows + needs_vd = false: no desktop targets, launch items in order, no switching.
    // (b) Non-Windows: desktop targeting not supported, always sequential.
    #[cfg(target_os = "windows")]
    if !needs_vd {
        for item in &group.items {
            if check_abort() {
                ABORT_LAUNCH.store(false, Ordering::SeqCst);
                emit_progress(&app, "Launch aborted.");
                return Ok(());
            }
            if !matches!(item.item_type, ItemType::Url) {
                emit_progress(&app, &format!("Launching {}…", item_display_name(item)));
                crate::debug_log::write_debug_log(&format!(
                    "LAUNCH item type={:?} path=\"{}\"",
                    item.item_type,
                    item.path.as_deref().or(item.value.as_deref()).unwrap_or("?")
                ));
                // One bad item (e.g. a url-type item that somehow ended up with no
                // actual URL) used to silently abort every item after it via `?`.
                // Log and move on instead — the rest of the group still launches.
                if let Err(e) = launch_item(item, &config.preferred_browser) {
                    crate::debug_log::write_debug_log(&format!("LAUNCH item failed: {}", e));
                    emit_progress(&app, &format!("Skipped {} — {}", item_display_name(item), e));
                }
            }
        }
        for item in &group.items {
            if matches!(item.item_type, ItemType::Url)
                && (item.launch_x.is_some() || item.launch_virtual_desktop.is_some())
            {
                emit_progress(&app, &format!("Launching {}…", item_display_name(item)));
                // One bad item (e.g. a url-type item that somehow ended up with no
                // actual URL) used to silently abort every item after it via `?`.
                // Log and move on instead — the rest of the group still launches.
                if let Err(e) = launch_item(item, &config.preferred_browser) {
                    crate::debug_log::write_debug_log(&format!("LAUNCH item failed: {}", e));
                    emit_progress(&app, &format!("Skipped {} — {}", item_display_name(item), e));
                }
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        for item in &group.items {
            if !matches!(item.item_type, ItemType::Url) {
                emit_progress(&app, &format!("Launching {}…", item_display_name(item)));
                crate::debug_log::write_debug_log(&format!(
                    "LAUNCH item type={:?} path=\"{}\"",
                    item.item_type,
                    item.path.as_deref().or(item.value.as_deref()).unwrap_or("?")
                ));
                // One bad item (e.g. a url-type item that somehow ended up with no
                // actual URL) used to silently abort every item after it via `?`.
                // Log and move on instead — the rest of the group still launches.
                if let Err(e) = launch_item(item, &config.preferred_browser) {
                    crate::debug_log::write_debug_log(&format!("LAUNCH item failed: {}", e));
                    emit_progress(&app, &format!("Skipped {} — {}", item_display_name(item), e));
                }
            }
        }
        for item in &group.items {
            if matches!(item.item_type, ItemType::Url)
                && (item.launch_x.is_some() || item.launch_virtual_desktop.is_some())
            {
                emit_progress(&app, &format!("Launching {}…", item_display_name(item)));
                // One bad item (e.g. a url-type item that somehow ended up with no
                // actual URL) used to silently abort every item after it via `?`.
                // Log and move on instead — the rest of the group still launches.
                if let Err(e) = launch_item(item, &config.preferred_browser) {
                    crate::debug_log::write_debug_log(&format!("LAUNCH item failed: {}", e));
                    emit_progress(&app, &format!("Skipped {} — {}", item_display_name(item), e));
                }
            }
        }
    }

    // Batch remaining URL items (no position, no target desktop) for multi-tab launch.
    let (browser_urls, fallback_urls) =
        collect_browser_urls(&group.items, config.preferred_browser.as_deref());

    // Restore original desktop -- but only if something is actually about to
    // launch there (the untargeted URL batch below). Previously this ran
    // unconditionally after every batch, including when it was the LAST step
    // with nothing left to launch anywhere. That needless switch-away raced
    // against Windows still finishing the prior item's own desktop
    // assignment -- harmless for a fast-starting browser whose window
    // commits to its desktop before the switch fires, but a slower-starting
    // one (extensions/Shields init, etc.) could lose that race and end up
    // pulled back to the original desktop along with the switch. Skipping
    // this entirely when there's nothing left removes the race altogether.
    #[cfg(target_os = "windows")]
    if !browser_urls.is_empty() || !fallback_urls.is_empty() {
        if let Some(ref orig) = original_desktop {
            if orig.as_slice() != current_desktop.as_slice() {
                crate::virtual_desktop::switch_virtual_desktop(&current_desktop, orig);
            }
        }
    }

    if !browser_urls.is_empty() || !fallback_urls.is_empty() {
        let url_count = browser_urls.values().map(|v| v.len()).sum::<usize>() + fallback_urls.len();
        emit_progress(&app, &format!("Opening {} URL{}…", url_count, if url_count == 1 { "" } else { "s" }));
    }

    for (browser, urls) in &browser_urls {
        open_urls_in_browser(browser, urls)?;
    }

    for url in &fallback_urls {
        open_target(url)?;
    }

    #[cfg(target_os = "windows")]
    record_unplaced_windows(group, config.preferred_browser.clone(), windows_before);

    Ok(())
}

#[cfg(target_os = "linux")]
pub fn launch_item(item: &Item, preferred_browser: &Option<String>) -> Result<(), String> {
    crate::linux::start_item(item, preferred_browser.as_deref()).map(|_| ())
}

#[cfg(not(target_os = "linux"))]
pub fn launch_item(item: &Item, preferred_browser: &Option<String>) -> Result<(), String> {
    match &item.item_type {
        ItemType::App => {
            let path = item.path.as_ref().ok_or("App item is missing a path")?;

            // If run_as_admin is requested, use ShellExecuteExW with "runas" verb
            // to trigger UAC elevation. This bypasses Command::spawn() entirely —
            // including the attached-command-file handling below, so it needs its
            // own copy of that logic to avoid silently dropping the script when
            // both run_as_admin and an attached command file are set together.
            #[cfg(target_os = "windows")]
            if item.run_as_admin {
                let params = match (terminal_shell_kind(path), item.command_file_path.as_deref()) {
                    (Some(shell), Some(script)) if std::path::Path::new(script).is_file() => {
                        Some(match shell {
                            TerminalShell::Cmd => format!("/k \"{}\"", script),
                            TerminalShell::PowerShell => format!("-NoExit -File \"{}\"", script),
                        })
                    }
                    _ => None,
                };
                // Snapshot before elevation so we can apply saved position afterward.
                // ShellExecuteExW doesn't return a PID we can use directly, but we
                // know the exe filename, so tier-2 (exe match) handles it.
                let before = if item.launch_x.is_some() { Some(collect_visible_hwnds()) } else { None };
                shell_execute_runas(path, params.as_deref())?;
                if let (Some(before), Some(x), Some(y)) = (before, item.launch_x, item.launch_y) {
                    let exe = std::path::Path::new(path)
                        .file_name().and_then(|n| n.to_str())
                        .map(|s| s.to_ascii_lowercase());
                    position_window_by_snapshot(before, None, exe, None, 0, x, y, item.launch_width, item.launch_height, item.launch_virtual_desktop.clone());
                }
                return Ok(());
            }

            // Multi-tab: if tab_count > 1, launch via Windows Terminal (wt.exe).
            // Each tab gets its own profile and optional command script. Falls back
            // to single-window launch below if wt.exe isn't installed.
            #[cfg(target_os = "windows")]
            if item.tab_count > 1 {
                if let Some(shell) = terminal_shell_kind(path) {
                    let profile = match shell {
                        TerminalShell::Cmd => "Command Prompt",
                        TerminalShell::PowerShell => "Windows PowerShell",
                    };
                    // Build the flat argument list for wt.exe.
                    // wt syntax: wt -p "Profile" [cmd] [; new-tab -p "Profile" [cmd]] ...
                    let mut wt_args: Vec<String> = Vec::new();
                    // Collect script paths: tab 1 = command_file_path, tabs 2+ = extra_tab_scripts.
                    let mut scripts: Vec<Option<&str>> = vec![item.command_file_path.as_deref()];
                    for s in &item.extra_tab_scripts {
                        scripts.push(s.as_deref());
                    }
                    let tab_count = item.tab_count as usize;
                    for i in 0..tab_count {
                        if i > 0 {
                            wt_args.push(";".to_string());
                            wt_args.push("new-tab".to_string());
                        }
                        wt_args.push("-p".to_string());
                        wt_args.push(profile.to_string());
                        let script_opt = scripts.get(i).copied().flatten();
                        match (shell, script_opt) {
                            (TerminalShell::Cmd, Some(s)) if std::path::Path::new(s).is_file() => {
                                wt_args.push("cmd".to_string());
                                wt_args.push("/k".to_string());
                                wt_args.push(s.to_string());
                            }
                            (TerminalShell::PowerShell, Some(s)) if std::path::Path::new(s).is_file() => {
                                wt_args.push("powershell".to_string());
                                wt_args.push("-NoExit".to_string());
                                wt_args.push("-File".to_string());
                                wt_args.push(s.to_string());
                            }
                            _ => {} // no script — opens the profile's default shell
                        }
                    }
                    if Command::new("wt").args(&wt_args).spawn().is_ok() {
                        return Ok(());
                    }
                    // wt.exe not found or spawn failed — fall through to single-window launch.
                }
            }

            let mut cmd = Command::new(path);
            // Terminal items (cmd.exe/powershell.exe/pwsh.exe) with an attached command
            // file via "Edit Command Line" launch the script directly instead of treating
            // item.value as plain args — /k and -NoExit both drop into an interactive
            // prompt once the script finishes, so the window stays open and usable exactly
            // like launching the bare shell normally would. Falls back to the normal
            // args-from-value behavior if no script is attached, or the file's gone missing
            // since it was set (e.g. deleted externally) — never aborts the launch over it.
            let used_command_file = match (terminal_shell_kind(path), item.command_file_path.as_deref()) {
                (Some(shell), Some(script)) if std::path::Path::new(script).is_file() => {
                    match shell {
                        TerminalShell::Cmd => { cmd.args(["/k", script]); }
                        TerminalShell::PowerShell => { cmd.args(["-NoExit", "-File", script]); }
                    }
                    true
                }
                _ => false,
            };
            if !used_command_file {
                if let Some(args) = &item.value {
                    if !args.is_empty() {
                        cmd.args(args.split_whitespace());
                    }
                }
            }
            // CREATE_NEW_CONSOLE ensures console apps (cmd.exe, powershell.exe, etc.) always
            // get their own visible window. Without this, they inherit the parent console in
            // dev mode (npm run tauri dev has a terminal) and open silently there instead.
            // GUI subsystem apps ignore this flag, so it's safe to set unconditionally.
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
                cmd.creation_flags(CREATE_NEW_CONSOLE);
            }
            // NOTE: the child's stderr is deliberately left inherited.
            //
            // It was briefly redirected to NUL to quieten Chrome's internal
            // chatter, which was a mistake: release builds set
            // windows_subsystem = "windows" and have no console at all, so that
            // output never reaches users anyway. Silencing it only removed
            // information from dev builds — the one place it is visible and
            // useful when diagnosing why an app misbehaved after launch.
            #[cfg(target_os = "windows")]
            let before = if item.launch_x.is_some() { Some(collect_visible_hwnds()) } else { None };
            let child = cmd.spawn().map_err(|e| format!("Failed to launch app '{}': {}", path, e))?;
            #[cfg(target_os = "windows")]
            if let (Some(before), Some(x), Some(y)) = (before, item.launch_x, item.launch_y) {
                let exe = std::path::Path::new(path)
                    .file_name().and_then(|n| n.to_str())
                    .map(|s| s.to_ascii_lowercase());
                position_window_by_snapshot(before, Some(child.id()), exe, None, 0, x, y, item.launch_width, item.launch_height, item.launch_virtual_desktop.clone());
            }
        }
        ItemType::Uwp => {
            // Packaged/MSIX apps (Claude, ChatGPT, Windows Copilot, etc.) don't
            // have a real exe path Command::spawn() can launch — `path` holds
            // the AUMID instead, activated via the shell:AppsFolder namespace.
            let aumid = item.path.as_ref().ok_or("Packaged app item is missing an AUMID")?;
            #[cfg(target_os = "windows")]
            {
                let uri = format!("shell:AppsFolder\\{}", aumid);
                // Snapshot before launch so we can apply saved position afterward.
                // ShellExecuteExW doesn't give us a usable PID (the activator process
                // exits immediately and the real window lives in a hosted process), so
                // we rely on the any-new-window fallback (tier-3) — same approach as
                // File/Folder items.
                let before = if item.launch_x.is_some() { Some(collect_visible_hwnds()) } else { None };
                let fg_before = if item.launch_x.is_some() { get_foreground_hwnd() } else { 0 };
                shell_execute_open(&uri)?;
                if let (Some(before), Some(x), Some(y)) = (before, item.launch_x, item.launch_y) {
                    position_window_by_snapshot(before, None, None, Some(aumid.clone()), fg_before, x, y, item.launch_width, item.launch_height, item.launch_virtual_desktop.clone());
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                return Err("Packaged apps are only supported on Windows".to_string());
            }
        }
        ItemType::File | ItemType::Folder => {
            let path = item.path.as_ref().ok_or("Item is missing a path")?;
            #[cfg(target_os = "windows")]
            let before = if item.launch_x.is_some() { Some(collect_visible_hwnds()) } else { None };
            #[cfg(target_os = "windows")]
            let fg_before = if item.launch_x.is_some() { get_foreground_hwnd() } else { 0 };
            open::that(path).map_err(|e| format!("Failed to open '{}': {}", path, e))?;
            #[cfg(target_os = "windows")]
            if let (Some(before), Some(x), Some(y)) = (before, item.launch_x, item.launch_y) {
                // Files: the app that opens them, so a slow app can still be
                // recognised (and placed) after the short wait. Folders stay
                // hint-less: Explorer hosts every folder window and the desktop.
                let handler = if item.item_type == ItemType::File { handler_exe_for(path) } else { None };
                position_window_by_snapshot(before, None, handler, None, fg_before, x, y, item.launch_width, item.launch_height, item.launch_virtual_desktop.clone());
            }
        }
        ItemType::Url => {
            // A single URL item can carry several URLs (multiple bookmarks ticked
            // in the editor). Every path below must open ALL of them — previously
            // only urls[0] was used and the rest were silently dropped for items
            // with a saved position or a target desktop.
            let url_list: Vec<String> = if !item.urls.is_empty() {
                item.urls.clone()
            } else {
                vec![item.value.clone().ok_or("URL item is missing a value")?]
            };
            let url: &str = &url_list[0];
            let extra_urls: &[String] = &url_list[1..];
            let browser = item.path.as_deref().or(preferred_browser.as_deref());

            if let (Some(bp), Some(x), Some(y)) = (browser, item.launch_x, item.launch_y) {
                if is_chromium_based(bp) {
                    // On Windows: use snapshot + SetWindowPos instead of --window-position flags.
                    // Chromium flags are ignored when the browser is already running (the new
                    // process hands off to the existing instance and exits), so SetWindowPos
                    // is the only reliable approach.
                    #[cfg(target_os = "windows")]
                    {
                        let before = collect_visible_hwnds();
                        let child = Command::new(bp)
                            .args(["--new-window", url])
                            .stderr(std::process::Stdio::null())
                            .spawn()
                            .map_err(|e| format!("Failed to open URL: {}", e))?;
                        let exe = std::path::Path::new(bp)
                            .file_name().and_then(|n| n.to_str())
                            .map(|s| s.to_ascii_lowercase());
                        position_window_by_snapshot(before, Some(child.id()), exe, None, 0, x, y, item.launch_width, item.launch_height, item.launch_virtual_desktop.clone());
                        // Positioning is synchronous (Phase 1), so the new window
                        // exists and holds focus — the remaining URLs land in it as tabs.
                        open_extra_tabs(bp, extra_urls);
                        return Ok(());
                    }
                    // Non-Windows: fall through to the flag-based launch below
                    #[cfg(not(target_os = "windows"))]
                    {
                        let mut args: Vec<String> = vec![
                            "--new-window".to_string(),
                            format!("--window-position={},{}", x, y),
                        ];
                        if let (Some(w), Some(h)) = (item.launch_width, item.launch_height) {
                            args.push(format!("--window-size={},{}", w, h));
                        }
                        args.push(url.to_string());
                        Command::new(bp)
                            .args(&args)
                            .stderr(std::process::Stdio::null())
                            .spawn()
                            .map_err(|e| format!("Failed to open URL: {}", e))?;
                        return Ok(());
                    }
                }
            }

            // Non-Chromium fallback.
            // If a position is saved and a specific browser is set (e.g. Firefox),
            // use snapshot + exe-match positioning just like the Chromium path.
            match browser {
                Some(bp) => {
                    #[cfg(target_os = "windows")]
                    if item.launch_x.is_some() {
                        let before = collect_visible_hwnds();
                        let child = Command::new(bp).arg(url).spawn()
                            .map_err(|e| format!("Failed to open URL in browser: {}", e))?;
                        let exe = std::path::Path::new(bp)
                            .file_name().and_then(|n| n.to_str())
                            .map(|s| s.to_ascii_lowercase());
                        if let (Some(x), Some(y)) = (item.launch_x, item.launch_y) {
                            position_window_by_snapshot(before, Some(child.id()), exe, None, 0, x, y, item.launch_width, item.launch_height, item.launch_virtual_desktop.clone());
                        }
                        open_extra_tabs(bp, extra_urls);
                        return Ok(());
                    }
                    open_urls_in_browser(bp, &url_list)?;
                }
                None => {
                    for u in &url_list {
                        open::that(u).map_err(|e| format!("Failed to open URL '{}': {}", u, e))?;
                    }
                }
            }
        }
        ItemType::Script => {
            let path = item.path.as_ref().ok_or("Script item is missing a path")?;

            if !item.run_in_terminal {
                #[cfg(target_os = "windows")]
                let before = if item.launch_x.is_some() { Some(collect_visible_hwnds()) } else { None };
                #[cfg(target_os = "windows")]
                let fg_before = if item.launch_x.is_some() { get_foreground_hwnd() } else { 0 };
                open::that(path).map_err(|e| format!("Failed to open script '{}': {}", path, e))?;
                #[cfg(target_os = "windows")]
                if let (Some(before), Some(x), Some(y)) = (before, item.launch_x, item.launch_y) {
                    position_window_by_snapshot(before, None, None, None, fg_before, x, y, item.launch_width, item.launch_height, item.launch_virtual_desktop.clone());
                }
                return Ok(());
            }

            // run_in_terminal = true: execute via cmd/powershell in its own console window.
            // CREATE_NEW_CONSOLE ensures the script always gets its own window regardless of
            // whether the parent process has a console (e.g. dev mode vs production build).
            #[cfg(target_os = "windows")]
            let before = if item.launch_x.is_some() { Some(collect_visible_hwnds()) } else { None };
            #[cfg(target_os = "windows")]
            const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
            let child = if path.to_lowercase().ends_with(".ps1") {
                #[cfg(target_os = "windows")]
                {
                    use std::os::windows::process::CommandExt;
                    Command::new("powershell")
                        .args(["-ExecutionPolicy", "Bypass", "-File", path])
                        .creation_flags(CREATE_NEW_CONSOLE)
                        .spawn()
                        .map_err(|e| format!("Failed to run PowerShell script: {}", e))?
                }
                #[cfg(not(target_os = "windows"))]
                Command::new("powershell")
                    .args(["-ExecutionPolicy", "Bypass", "-File", path])
                    .spawn()
                    .map_err(|e| format!("Failed to run PowerShell script: {}", e))?
            } else {
                #[cfg(target_os = "windows")]
                {
                    use std::os::windows::process::CommandExt;
                    Command::new("cmd")
                        .args(["/K", path])
                        .creation_flags(CREATE_NEW_CONSOLE)
                        .spawn()
                        .map_err(|e| format!("Failed to run script '{}': {}", path, e))?
                }
                #[cfg(not(target_os = "windows"))]
                Command::new("cmd")
                    .args(["/C", path])
                    .spawn()
                    .map_err(|e| format!("Failed to run script '{}': {}", path, e))?
            };
            #[cfg(target_os = "windows")]
            if let (Some(before), Some(x), Some(y)) = (before, item.launch_x, item.launch_y) {
                let launcher_exe = if path.to_lowercase().ends_with(".ps1") {
                    Some("powershell.exe".to_string())
                } else {
                    Some("cmd.exe".to_string())
                };
                position_window_by_snapshot(before, Some(child.id()), launcher_exe, None, 0, x, y, item.launch_width, item.launch_height, item.launch_virtual_desktop.clone());
            }
        }
        ItemType::Steam => {
            let appid = item.value.as_ref().ok_or("Steam item is missing appid")?;

            // Move cursor to chosen monitor center before launch.
            // Most Steam games open on whichever monitor the cursor is on at launch time.
            #[cfg(target_os = "windows")]
            if let Some(monitor_idx) = item.launch_desktop {
                set_cursor_to_monitor_center(monitor_idx);
            }

            open::that(format!("steam://rungameid/{}", appid))
                .map_err(|e| format!("Failed to launch Steam game '{}': {}", appid, e))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, Group, Item, ItemType};

    fn make_config_with_group(items: Vec<Item>) -> (AppConfig, String) {
        let mut config = AppConfig::default();
        // ..Group::new(..) fills in every remaining field, so adding a new one
        // to the struct doesn't break this test the way `detached` and `hidden` did.
        let group = Group {
            id: "group-1".to_string(),
            name: "Test".to_string(),
            icon: "🧪".to_string(),
            items,
            ..Group::new("Test", "🧪")
        };
        let id = group.id.clone();
        config.groups.push(group);
        (config, id)
    }

    #[test]
    fn test_launch_group_not_found_returns_error() {
        let config = AppConfig::default();
        let result = launch_group("nonexistent-id", &config);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not found"));
    }

    #[test]
    fn test_launch_item_app_missing_path_returns_error() {
        let item = Item { item_type: ItemType::App, path: None, value: None, display_name: None, urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true, run_as_admin: false, launch_virtual_desktop: None, launch_desktop_index: None, launch_desktop: None, launch_x: None, launch_y: None, launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![] };
        let result = launch_item(&item, &None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("missing a path"));
    }

    #[test]
    fn test_launch_item_url_missing_value_returns_error() {
        let item = Item { item_type: ItemType::Url, path: None, value: None, display_name: None, urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true, run_as_admin: false, launch_virtual_desktop: None, launch_desktop_index: None, launch_desktop: None, launch_x: None, launch_y: None, launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![] };
        let result = launch_item(&item, &None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("missing a value"));
    }

    #[test]
    fn test_launch_item_script_missing_path_returns_error() {
        let item = Item { item_type: ItemType::Script, path: None, value: None, display_name: None, urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true, run_as_admin: false, launch_virtual_desktop: None, launch_desktop_index: None, launch_desktop: None, launch_x: None, launch_y: None, launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![] };
        let result = launch_item(&item, &None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("missing a path"));
    }

    #[test]
    fn test_launch_group_with_empty_items_succeeds() {
        let (config, id) = make_config_with_group(vec![]);
        let result = launch_group(&id, &config);
        assert!(result.is_ok());
    }

    #[test]
    fn test_url_items_with_same_browser_are_batched() {
        let items = vec![
            Item { item_type: ItemType::Url, path: Some("chrome.exe".to_string()), value: Some("https://a.com".to_string()), display_name: None, urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true, run_as_admin: false, launch_virtual_desktop: None, launch_desktop_index: None, launch_desktop: None, launch_x: None, launch_y: None, launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![] },
            Item { item_type: ItemType::Url, path: Some("chrome.exe".to_string()), value: Some("https://b.com".to_string()), display_name: None, urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true, run_as_admin: false, launch_virtual_desktop: None, launch_desktop_index: None, launch_desktop: None, launch_x: None, launch_y: None, launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![] },
            Item { item_type: ItemType::Url, path: Some("firefox.exe".to_string()), value: Some("https://c.com".to_string()), display_name: None, urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true, run_as_admin: false, launch_virtual_desktop: None, launch_desktop_index: None, launch_desktop: None, launch_x: None, launch_y: None, launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![] },
        ];
        let (map, fallback) = collect_browser_urls(&items, None);
        assert_eq!(map["chrome.exe"].len(), 2);
        assert_eq!(map["firefox.exe"].len(), 1);
        assert!(fallback.is_empty());
    }

    #[test]
    fn test_url_items_fall_back_to_preferred_browser() {
        let items = vec![
            Item { item_type: ItemType::Url, path: None, value: Some("https://x.com".to_string()), display_name: None, urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true, run_as_admin: false, launch_virtual_desktop: None, launch_desktop_index: None, launch_desktop: None, launch_x: None, launch_y: None, launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![] },
        ];
        let (map, fallback) = collect_browser_urls(&items, Some("edge.exe"));
        assert_eq!(map["edge.exe"].len(), 1);
        assert!(fallback.is_empty());
    }

    #[test]
    fn test_url_items_with_no_browser_go_to_fallback() {
        let items = vec![
            Item { item_type: ItemType::Url, path: None, value: Some("https://y.com".to_string()), display_name: None, urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true, run_as_admin: false, launch_virtual_desktop: None, launch_desktop_index: None, launch_desktop: None, launch_x: None, launch_y: None, launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![] },
        ];
        let (map, fallback) = collect_browser_urls(&items, None);
        assert!(map.is_empty());
        assert_eq!(fallback.len(), 1);
    }

    #[test]
    fn test_collect_browser_urls_uses_urls_field_when_populated() {
        let items = vec![
            Item {
                item_type: ItemType::Url,
                path: Some("chrome.exe".into()),
                value: Some("https://old.com".into()),
                display_name: None,
                urls: vec!["https://a.com".into(), "https://b.com".into()],
                icon_data: None, browser_name: None, run_in_terminal: true,
                run_as_admin: false,
                launch_virtual_desktop: None,
                launch_desktop_index: None,
            launch_desktop: None, launch_x: None, launch_y: None,
                launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![],
            },
        ];
        let (map, fallback) = collect_browser_urls(&items, None);
        assert_eq!(map["chrome.exe"], vec!["https://a.com", "https://b.com"]);
        assert!(fallback.is_empty());
    }

    #[test]
    fn test_collect_browser_urls_falls_back_to_value_when_urls_empty() {
        let items = vec![
            Item {
                item_type: ItemType::Url,
                path: Some("firefox.exe".into()),
                value: Some("https://fallback.com".into()),
                display_name: None,
                urls: vec![],
                icon_data: None, browser_name: None, run_in_terminal: true,
                run_as_admin: false,
                launch_virtual_desktop: None,
                launch_desktop_index: None,
            launch_desktop: None, launch_x: None, launch_y: None,
                launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![],
            },
        ];
        let (map, fallback) = collect_browser_urls(&items, None);
        assert_eq!(map["firefox.exe"], vec!["https://fallback.com"]);
        assert!(fallback.is_empty());
    }

    #[test]
    fn test_launch_item_steam_missing_appid_returns_error() {
        let item = Item {
            item_type: ItemType::Steam,
            path: Some("Counter-Strike 2".into()),
            value: None, // missing appid
            display_name: None,
            urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true,
            run_as_admin: false,
            launch_virtual_desktop: None,
            launch_desktop_index: None,
            launch_desktop: None, launch_x: None, launch_y: None,
            launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![],
        };
        let result = launch_item(&item, &None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("missing appid"));
    }

    #[test]
    fn test_launch_item_app_missing_path_still_errors_with_run_as_admin() {
        let item = Item {
            item_type: ItemType::App,
            path: None, value: None,
            display_name: None,
            urls: vec![], icon_data: None, browser_name: None,
            run_in_terminal: true, run_as_admin: true,
            launch_virtual_desktop: None,
            launch_desktop_index: None,
            launch_desktop: None, launch_x: None, launch_y: None,
            launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![],
        };
        let result = launch_item(&item, &None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("missing a path"));
    }

    #[test]
    fn test_launch_item_script_missing_path_returns_error_regardless_of_run_flag() {
        let item = Item {
            item_type: ItemType::Script,
            path: None, value: None,
            display_name: None,
            urls: vec![], icon_data: None, browser_name: None,
            run_in_terminal: false,
            run_as_admin: false,
            launch_virtual_desktop: None,
            launch_desktop_index: None,
            launch_desktop: None, launch_x: None, launch_y: None,
            launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![],
        };
        let result = launch_item(&item, &None);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("missing a path"));
    }

    #[test]
    fn test_launch_item_app_with_virtual_desktop_field_no_crash() {
        let item = Item {
            item_type: ItemType::App,
            path: Some("C:\\nonexistent.exe".into()),
            value: None,
            display_name: None,
            urls: vec![], icon_data: None, browser_name: None,
            run_in_terminal: true, run_as_admin: false,
            launch_virtual_desktop: Some(vec![0u8; 16]),
            launch_desktop_index: None,
            launch_desktop: None, launch_x: None, launch_y: None,
            launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![],
        };
        let result = launch_item(&item, &None);
        assert!(result.is_err()); // nonexistent exe → error, not crash
    }
}