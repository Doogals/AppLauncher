//! Close All and Close Group.
//!
//! Closing is polite first: every target window gets WM_CLOSE, exactly what
//! clicking its X does, so apps save their state and can ask about unsaved
//! work. With `force` on, whatever is still open ~2s later has its process
//! terminated — which also kills any "save changes?" prompt, by design.
//!
//! Some processes are never killed whatever the setting, and some windows are
//! never touched at all (see PROTECTED_EXES and is_shell_window): killing
//! explorer.exe takes the taskbar with it, and the rest are Windows itself.

use crate::config::{Group, Item, ItemType};

#[derive(Debug, Clone)]
pub struct CloseOptions {
    pub force: bool,
    /// 16-byte GUIDs of the virtual desktops to act on. Empty = all of them.
    pub desktops: Vec<Vec<u8>>,
}

/// Windows processes. Their windows are left alone entirely.
const PROTECTED_EXES: &[&str] = &[
    "dwm.exe", "csrss.exe", "winlogon.exe", "sihost.exe", "lockapp.exe",
    "shellexperiencehost.exe", "startmenuexperiencehost.exe", "shellhost.exe",
    "searchhost.exe", "searchapp.exe", "searchui.exe", "textinputhost.exe",
    "systemsettingsbroker.exe",
];

/// TakeOff itself, under its binary name and its product name.
const TAKEOFF_EXES: &[&str] = &["applauncher.exe", "takeoff.exe"];

/// Processes that host windows for many unrelated things. Their windows may
/// be asked to close (a folder window, a Store app frame), but the process
/// itself is never terminated.
const NEVER_KILL_EXES: &[&str] = &["explorer.exe", "applicationframehost.exe", "conhost.exe"];

#[cfg(target_os = "windows")]
#[derive(Debug, Clone)]
struct Win {
    hwnd: usize,
    pid: u32,
    /// Lowercase full path of the owning exe; empty when it can't be read
    /// (elevated apps — and WM_CLOSE can't reach those either).
    exe_path: String,
    /// Lowercase file name of the owning exe.
    exe: String,
    /// Lowercase window title.
    title: String,
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Closes every app window on the chosen desktops. Returns how many closed.
pub fn close_all(opts: &CloseOptions) -> usize {
    #[cfg(target_os = "windows")]
    {
        let targets = app_windows(&opts.desktops);
        crate::debug_log::write_debug_log(&format!(
            "CLOSE ALL: {} windows, force={}", targets.len(), opts.force
        ));
        return close_windows(targets, |_| true, opts.force);
    }
    #[cfg(target_os = "linux")]
    return crate::linux_windows::close_all(opts);
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    { let _ = opts; 0 }
}

/// Closes the windows that belong to this group's items. Returns how many closed.
///
/// - App items: every window of that exe.
/// - Store apps: every window with that app's AUMID.
/// - Steam games: every window whose exe runs from the game's install folder.
/// - Files, folders and terminals: windows whose title names that item.
/// - Anything TakeOff itself opened for this group (the only way to recognise a
///   website's window).
///
/// The last two share their process with the user's other work, so they are
/// never force-killed.
///
/// `preferred_browser` is only needed on Linux: Windows recognises websites by the
/// windows it opened, without asking which browser they belong to.
pub fn close_group(group: &Group, opts: &CloseOptions, preferred_browser: Option<&str>) -> usize {
    #[cfg(target_os = "windows")]
    {
        let rules: Vec<Rule> = group.items.iter().filter_map(rule_for_item).collect();
        let titles: Vec<TitleRule> = group.items.iter().filter_map(title_rule_for_item).collect();
        let tracked = crate::launcher::windows_opened_for_group(&group.id);
        // The tracked list remembers every window ever launched for the group,
        // including items since removed from it. A tracked window only counts
        // if a CURRENT item could own it: without this, removing Copilot from a
        // group and closing the group still closed Copilot.
        let tracked_for_item = |w: &Win| tracked.contains(&w.hwnd)
            && group.items.iter().any(|i| could_host(i, preferred_browser, &w.exe));

        let mut targets = Vec::new();
        let mut owned_by_item = std::collections::HashSet::new();
        for w in app_windows(&opts.desktops) {
            if rules.iter().any(|r| r.matches(&w)) {
                owned_by_item.insert(w.hwnd);
                targets.push(w);
            } else if tracked_for_item(&w) || titles.iter().any(|t| t.matches(&w)) {
                targets.push(w);
            }
        }
        crate::debug_log::write_debug_log(&format!(
            "CLOSE GROUP \"{}\": {} windows ({} by item), force={}",
            group.name, targets.len(), owned_by_item.len(), opts.force
        ));
        return close_windows(targets, |w| owned_by_item.contains(&w.hwnd), opts.force);
    }
    #[cfg(target_os = "linux")]
    return crate::linux_windows::close_group(group, opts, preferred_browser);
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    { let _ = (group, opts, preferred_browser); 0 }
}

/// Ids of the groups whose items are ALL open right now, however they were
/// opened. The widget turns those groups' buttons into Close buttons, so this
/// must only count windows `close_group` would actually close: same matching,
/// same desktop choice. An item that can't be recognised counts as not open,
/// which leaves the button launching — the harmless way to be wrong.
pub fn open_groups(groups: &[Group], preferred_browser: Option<&str>) -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        if groups.iter().all(|g| g.items.is_empty()) { return vec![]; }
        let all = app_windows(&[]);
        return groups.iter().filter(|g| {
            if g.items.is_empty() { return false; }
            let tracked = crate::launcher::windows_opened_for_group(&g.id);
            let wins: Vec<&Win> = all.iter()
                .filter(|w| on_selected_desktop(w.hwnd, &g.close_desktops))
                .collect();
            let mut candidates = Vec::new();
            for item in window_items(&g.items) {
                let rule = rule_for_item(item);
                let title = title_rule_for_item(item);
                let found: Vec<usize> = wins.iter().enumerate().filter(|(_, w)| {
                    rule.as_ref().map_or(false, |r| r.matches(w))
                        || title.as_ref().map_or(false, |t| t.matches(w))
                        || (tracked.contains(&w.hwnd) && could_host(item, preferred_browser, &w.exe))
                }).map(|(i, _)| i).collect();
                if found.is_empty() { return false; }
                candidates.push(found);
            }
            each_gets_its_own(&candidates)
        }).map(|g| g.id.clone()).collect();
    }
    #[cfg(target_os = "linux")]
    return crate::linux_windows::open_groups(groups, preferred_browser);
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    { let _ = (groups, preferred_browser); vec![] }
}

/// A plain-text report of why each group's Close button is or isn't showing:
/// every item, how it is matched and which open windows matched it, then every
/// open window with what TakeOff can read about it. The debug log does not
/// exist in release builds, so this is the only way to see this on a user's PC.
/// Stays on the user's machine; nothing is sent.
pub fn diagnostics(groups: &[Group], preferred_browser: Option<&str>) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "TakeOff {} close diagnostics\n", env!("CARGO_PKG_VERSION"));
    #[cfg(target_os = "windows")]
    {
        let all = app_windows(&[]);
        let open = open_groups(groups, preferred_browser);
        for g in groups {
            let _ = writeln!(out, "GROUP \"{}\"  close button: {}", g.name,
                if open.contains(&g.id) { "SHOWING" } else { "not showing" });
            if !g.close_desktops.is_empty() {
                let _ = writeln!(out, "  limited to {} chosen desktop(s)", g.close_desktops.len());
            }
            let tracked = crate::launcher::windows_opened_for_group(&g.id);
            let _ = writeln!(out, "  windows TakeOff opened for this group: {:?}", tracked);
            let wins: Vec<&Win> = all.iter().filter(|w| on_selected_desktop(w.hwnd, &g.close_desktops)).collect();
            for item in &g.items {
                let counted = window_items(&g.items).iter().any(|i| std::ptr::eq(*i, item));
                let rule = rule_for_item(item);
                let title = title_rule_for_item(item);
                let rule_desc = match &rule {
                    Some(Rule::Exe(p)) => format!("exe = {p}"),
                    Some(Rule::Folder(d)) => format!("exe inside {d}"),
                    Some(Rule::Aumid(a)) => format!("Store app id = {a}"),
                    None => "none".into(),
                };
                let _ = writeln!(out, "  ITEM {:?} \"{}\"{}", item.item_type, item.display_name.as_deref().unwrap_or("-"),
                    if counted { "" } else { "  (shares a window, not counted)" });
                let _ = writeln!(out, "    path: {}", item.path.as_deref().unwrap_or("-"));
                let _ = writeln!(out, "    rule: {rule_desc}   title rule: {}", if title.is_some() { "yes" } else { "no" });
                let mut any = false;
                for w in &wins {
                    let how = if rule.as_ref().map_or(false, |r| r.matches(w)) { Some("rule") }
                        else if title.as_ref().map_or(false, |t| t.matches(w)) { Some("title") }
                        else if tracked.contains(&w.hwnd) && could_host(item, preferred_browser, &w.exe) { Some("opened by TakeOff") }
                        else { None };
                    if let Some(how) = how {
                        any = true;
                        let _ = writeln!(out, "    MATCH ({how}): {:#x} {}", w.hwnd, w.exe_path);
                    }
                }
                if !any { let _ = writeln!(out, "    NO MATCHING WINDOW"); }
            }
            let _ = writeln!(out);
        }
        let _ = writeln!(out, "OPEN WINDOWS ({})", all.len());
        for w in &all {
            let aumid = crate::launcher::aumid_for_hwnd(w.hwnd).unwrap_or_else(|| "-".into());
            let _ = writeln!(out, "  {:#x} pid {}  exe: {}", w.hwnd, w.pid,
                if w.exe_path.is_empty() { "(unreadable)" } else { &w.exe_path });
            let _ = writeln!(out, "      store id: {aumid}   title: {}", w.title);
        }
    }
    #[cfg(not(target_os = "windows"))]
    { let _ = (groups, preferred_browser); out.push_str("Only available on Windows.\n"); }
    out
}

/// The items that should each have a window. Websites with no saved position or
/// desktop all open as tabs of ONE window per browser, so they count once.
pub(crate) fn window_items(items: &[Item]) -> Vec<&Item> {
    let mut tabbed: Vec<Option<&str>> = Vec::new();
    items.iter().filter(|i| {
        if i.item_type != ItemType::Url || i.launch_x.is_some() || i.launch_virtual_desktop.is_some() {
            return true;
        }
        let browser = i.path.as_deref();
        if tabbed.contains(&browser) { return false; }
        tabbed.push(browser);
        true
    }).collect()
}

/// Can every item be given a DIFFERENT window? `candidates[i]` lists the windows
/// item i could be. Without this, one Command Prompt would satisfy a group that
/// holds two. (Bipartite matching by augmenting paths; lists are tiny.)
pub(crate) fn each_gets_its_own(candidates: &[Vec<usize>]) -> bool {
    fn place(i: usize, c: &[Vec<usize>], seen: &mut Vec<usize>, owner: &mut std::collections::HashMap<usize, usize>) -> bool {
        for &w in &c[i] {
            if seen.contains(&w) { continue; }
            seen.push(w);
            let free = match owner.get(&w).copied() {
                None => true,
                Some(other) => place(other, c, seen, owner),
            };
            if free { owner.insert(w, i); return true; }
        }
        false
    }
    let mut owner = std::collections::HashMap::new();
    (0..candidates.len()).all(|i| place(i, candidates, &mut Vec::new(), &mut owner))
}

const BROWSER_EXES: &[&str] = &[
    "chrome.exe", "msedge.exe", "brave.exe", "firefox.exe", "opera.exe", "operagx.exe",
    "vivaldi.exe", "arc.exe", "chromium.exe", "thorium.exe", "librewolf.exe", "waterfox.exe",
];
const TERMINAL_EXES: &[&str] = &[
    "windowsterminal.exe", "cmd.exe", "powershell.exe", "pwsh.exe", "conhost.exe",
];

fn file_name_lower(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase()
}

/// Whether a window TakeOff opened for the group, owned by `exe`, could be this
/// item's. Tracked windows are recorded per group, not per item, so this stops a
/// group's browser window from standing in for its missing document.
pub(crate) fn could_host(item: &Item, preferred_browser: Option<&str>, exe: &str) -> bool {
    match item.item_type {
        ItemType::Url => match item.path.as_deref().or(preferred_browser) {
            Some(b) => file_name_lower(b) == exe,
            None => BROWSER_EXES.contains(&exe),
        },
        ItemType::Folder => exe == "explorer.exe",
        ItemType::File => match item.path.as_deref().and_then(crate::launcher::handler_exe_for) {
            Some(h) => h == exe,
            None => !TERMINAL_EXES.contains(&exe),
        },
        ItemType::Script => !item.run_in_terminal || TERMINAL_EXES.contains(&exe),
        ItemType::App => item.path.as_deref().map_or(false, is_terminal_shell)
            && TERMINAL_EXES.contains(&exe),
        // Always recognised by their rule.
        ItemType::Uwp | ItemType::Steam => false,
    }
}

fn is_terminal_shell(path: &str) -> bool {
    crate::launcher::terminal_shell_kind(path).is_some()
}

/// Recognises an item by its window title, for items whose program also hosts
/// unrelated windows. All strings lowercase.
enum TitleRule {
    File { path: String, name: String, stem: String, handler: Option<String> },
    Folder { path: String, name: String },
    /// A cmd / PowerShell tab: Windows Terminal owns the window, not the shell.
    Shell(&'static [&'static str]),
}

fn title_rule_for_item(item: &Item) -> Option<TitleRule> {
    let path = item.path.as_deref()?;
    let trimmed = path.trim_end_matches(['\\', '/']);
    match item.item_type {
        ItemType::File => {
            let name = file_name_lower(trimmed);
            let (stem, ext) = name.rsplit_once('.')?;
            // The window belongs to whatever these point at, not to them.
            if matches!(ext, "exe" | "lnk" | "url") { return None; }
            Some(TitleRule::File {
                path: trimmed.to_lowercase(),
                stem: stem.to_string(),
                handler: crate::launcher::handler_exe_for(path),
                name: name.clone(),
            })
        }
        ItemType::Folder => Some(TitleRule::Folder { path: trimmed.to_lowercase(), name: file_name_lower(trimmed) }),
        ItemType::App => match file_name_lower(path).as_str() {
            "cmd.exe" => Some(TitleRule::Shell(&["command prompt", "cmd.exe"])),
            "powershell.exe" => Some(TitleRule::Shell(&["windows powershell", "powershell.exe"])),
            "pwsh.exe" => Some(TitleRule::Shell(&["powershell 7", "pwsh.exe"])),
            _ => None,
        },
        _ => None,
    }
}

impl TitleRule {
    /// `packaged`: is the window a Store app's (only asked when it matters)?
    fn matches_title(&self, title: &str, exe: &str, packaged: impl Fn() -> bool) -> bool {
        match self {
            TitleRule::File { path, name, stem, handler } => {
                // A PDF or HTML file open in a browser is one tab among the
                // user's others; closing that window would take them all.
                if BROWSER_EXES.contains(&exe) || exe == "explorer.exe" { return false; }
                // Editors mark unsaved changes in front of the name.
                let t = title.trim_start_matches(['*', '●', '•', ' ']);
                let named = t.contains(path.as_str())
                    || t.strip_prefix(name.as_str())
                        .map_or(false, |rest| !rest.starts_with(|c: char| c.is_alphanumeric()));
                match handler {
                    // "Report - Word": Office drops the extension when Windows
                    // hides them. Exactly two parts, or "Report - final - Word"
                    // would pass for "Report".
                    Some(h) => h == exe && (named || {
                        let parts: Vec<&str> = t.split(" - ").collect();
                        parts.len() == 2 && parts[0].trim() == stem
                    }),
                    // Windows names no handler for files opened by Store apps.
                    None => named && packaged(),
                }
            }
            TitleRule::Folder { path, name } => {
                if exe != "explorer.exe" { return false; }
                let t = title.strip_suffix(" - file explorer").unwrap_or(title).trim();
                !t.is_empty() && (t == name || t.trim_end_matches('\\') == path)
            }
            TitleRule::Shell(names) => exe == "windowsterminal.exe" && names.iter().any(|n| title.contains(n)),
        }
    }

    #[cfg(target_os = "windows")]
    fn matches(&self, w: &Win) -> bool {
        self.matches_title(&w.title, &w.exe, || crate::launcher::aumid_for_hwnd(w.hwnd).is_some())
    }
}

/// "exe — title" of every window Close All would act on. Debug server only.
#[cfg(debug_assertions)]
pub fn preview_all(opts: &CloseOptions) -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        return app_windows(&opts.desktops).iter().map(|w| format!("{} | {}", w.exe, w.title)).collect();
    }
    #[cfg(target_os = "linux")]
    return crate::linux_windows::preview_all(opts);
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    { let _ = opts; vec![] }
}

// ── Matching group items to windows ──────────────────────────────────────────

#[cfg(target_os = "windows")]
enum Rule {
    /// Exact exe path.
    Exe(String),
    /// Any exe inside this folder (lowercase, ends with '\').
    Folder(String),
    Aumid(String),
}

#[cfg(target_os = "windows")]
impl Rule {
    fn matches(&self, w: &Win) -> bool {
        match self {
            Rule::Exe(p) => exe_matches(p, &w.exe_path),
            Rule::Folder(dir) => !w.exe_path.is_empty() && w.exe_path.starts_with(dir.as_str()),
            Rule::Aumid(a) => crate::launcher::aumid_for_hwnd(w.hwnd)
                .map_or(false, |got| got.eq_ignore_ascii_case(a)),
        }
    }
}

/// Does a window owned by `window_exe` belong to an item launched as
/// `item_exe`? Both lowercase. Besides the exact path, a Store app's window
/// counts when its exe has the same name as the item's: many programs are
/// launched through a stub or alias that hands off to the real exe under
/// WindowsApps. Windows 11's `System32\notepad.exe` is one, so a Notepad item
/// never matched its own window.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn exe_matches(item_exe: &str, window_exe: &str) -> bool {
    if window_exe.is_empty() { return false; }
    if window_exe == item_exe { return true; }
    window_exe.contains("\\windowsapps\\")
        && !file_name_lower(item_exe).is_empty()
        && file_name_lower(item_exe) == file_name_lower(window_exe)
}

#[cfg(target_os = "windows")]
fn folder_rule(dir: &std::path::Path) -> Rule {
    // Steam's library paths come back with forward slashes; window exe paths
    // never have them, so without this a Steam game was never recognised.
    let mut d = dir.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
    if !d.ends_with('\\') { d.push('\\'); }
    Rule::Folder(d)
}

#[cfg(target_os = "windows")]
fn rule_for_item(item: &Item) -> Option<Rule> {
    match item.item_type {
        ItemType::App => {
            let path = item.path.as_ref()?;
            let p = std::path::Path::new(path);
            // Squirrel-installed apps (Discord, Teams classic, Slack) are
            // launched through Update.exe, but the window belongs to an exe in
            // a versioned subfolder next to it.
            if p.file_name()?.to_string_lossy().eq_ignore_ascii_case("update.exe") {
                return Some(folder_rule(p.parent()?));
            }
            Some(Rule::Exe(path.to_ascii_lowercase()))
        }
        ItemType::Uwp => item.path.clone().map(Rule::Aumid),
        ItemType::Steam => {
            let appid = item.value.as_ref()?;
            steam_dir_cached(appid).map(|d| folder_rule(&d))
        }
        // A program added as a file is still just that program.
        ItemType::File => {
            let path = item.path.as_ref()?.to_ascii_lowercase();
            path.ends_with(".exe").then(|| Rule::Exe(path))
        }
        // Shared processes: matched by title or by having been opened by TakeOff.
        ItemType::Url | ItemType::Folder | ItemType::Script => None,
    }
}

/// The open-group check runs every second; reading Steam's manifests from disk
/// that often would be silly, so an answer is kept for a minute.
#[cfg(target_os = "windows")]
fn steam_dir_cached(appid: &str) -> Option<std::path::PathBuf> {
    use std::{collections::HashMap, path::PathBuf, sync::Mutex, time::{Duration, Instant}};
    static CACHE: Mutex<Option<HashMap<String, (Instant, Option<PathBuf>)>>> = Mutex::new(None);
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    if let Some((at, dir)) = map.get(appid) {
        if at.elapsed() < Duration::from_secs(60) { return dir.clone(); }
    }
    let dir = crate::steam::game_install_dir(appid);
    map.insert(appid.to_string(), (Instant::now(), dir.clone()));
    dir
}

// ── Window enumeration ───────────────────────────────────────────────────────

/// Top-level app windows the user would think of as "open apps", on the chosen
/// desktops. Unlike the launcher's candidate list this includes windows on
/// OTHER virtual desktops, which Windows hides by cloaking them.
#[cfg(target_os = "windows")]
fn app_windows(desktops: &[Vec<u8>]) -> Vec<Win> {
    extern "system" {
        fn EnumWindows(callback: unsafe extern "system" fn(*mut std::ffi::c_void, isize) -> i32, data: isize) -> i32;
        fn IsWindowVisible(hwnd: *mut std::ffi::c_void) -> i32;
    }
    unsafe extern "system" fn cb(hwnd: *mut std::ffi::c_void, data: isize) -> i32 {
        let list = &mut *(data as *mut Vec<usize>);
        if IsWindowVisible(hwnd) != 0 { list.push(hwnd as usize); }
        1
    }
    let mut all: Vec<usize> = Vec::new();
    unsafe { EnumWindows(cb, &mut all as *mut _ as isize); }

    let our_pid = std::process::id();
    let mut out = Vec::new();
    for hwnd in all {
        if !is_user_facing(hwnd) || is_shell_window(hwnd) { continue; }
        let pid = crate::launcher::get_hwnd_pid(hwnd);
        if pid == 0 || pid == our_pid { continue; }
        let exe_path = exe_path_for_pid(pid).unwrap_or_default();
        let exe = exe_path.rsplit('\\').next().unwrap_or("").to_string();
        if PROTECTED_EXES.contains(&exe.as_str()) { continue; }
        // Every TakeOff, not just this process: an installed copy running
        // beside a dev build (both are applauncher.exe) must survive too.
        if TAKEOFF_EXES.contains(&exe.as_str()) { continue; }
        // Explorer: folder windows only, never the desktop or taskbar.
        if exe == "explorer.exe" && class_name(hwnd) != "CabinetWClass" { continue; }
        if !on_selected_desktop(hwnd, desktops) { continue; }
        out.push(Win { hwnd, pid, exe_path, exe, title: window_title(hwnd) });
    }
    out
}

/// A real, titled, unowned frame. Owned windows (dialogs, palettes) go away
/// with their owner, so closing them separately would only cause noise.
#[cfg(target_os = "windows")]
fn is_user_facing(hwnd: usize) -> bool {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmGetWindowAttribute(hwnd: *mut std::ffi::c_void, attr: u32, value: *mut std::ffi::c_void, size: u32) -> i32;
    }
    extern "system" {
        fn GetWindowLongPtrW(hwnd: *mut std::ffi::c_void, index: i32) -> isize;
        fn GetWindowTextLengthW(hwnd: *mut std::ffi::c_void) -> i32;
        fn GetWindow(hwnd: *mut std::ffi::c_void, cmd: u32) -> *mut std::ffi::c_void;
    }
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOOLWINDOW: isize = 0x80;
    const GW_OWNER: u32 = 4;
    const DWMWA_CLOAKED: u32 = 14;
    const DWM_CLOAKED_SHELL: u32 = 2;
    unsafe {
        if GetWindowLongPtrW(hwnd as *mut _, GWL_EXSTYLE) & WS_EX_TOOLWINDOW != 0 { return false; }
        if !GetWindow(hwnd as *mut _, GW_OWNER).is_null() { return false; }
        if GetWindowTextLengthW(hwnd as *mut _) == 0 { return false; }
        // Cloaked by the shell = sitting on another virtual desktop: keep it.
        // Cloaked any other way = an invisible helper window: skip it.
        let mut cloaked: u32 = 0;
        let hr = DwmGetWindowAttribute(hwnd as *mut _, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
        if hr == 0 && cloaked != 0 && cloaked != DWM_CLOAKED_SHELL { return false; }
    }
    true
}

#[cfg(target_os = "windows")]
fn window_title(hwnd: usize) -> String {
    extern "system" { fn GetWindowTextW(hwnd: *mut std::ffi::c_void, buf: *mut u16, max: i32) -> i32; }
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd as *mut _, buf.as_mut_ptr(), 512) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize]).to_lowercase()
}

#[cfg(target_os = "windows")]
fn class_name(hwnd: usize) -> String {
    extern "system" {
        fn GetClassNameW(hwnd: *mut std::ffi::c_void, buf: *mut u16, max: i32) -> i32;
    }
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd as *mut _, buf.as_mut_ptr(), 256) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

#[cfg(target_os = "windows")]
fn is_shell_window(hwnd: usize) -> bool {
    matches!(
        class_name(hwnd).as_str(),
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

/// When specific desktops are chosen, a window whose desktop can't be read
/// (pinned to all desktops, or unreadable) does NOT count: closing something
/// that may be on a desktop the user didn't pick is the worse mistake.
#[cfg(target_os = "windows")]
fn on_selected_desktop(hwnd: usize, desktops: &[Vec<u8>]) -> bool {
    if desktops.is_empty() { return true; }
    match crate::virtual_desktop::get_window_virtual_desktop(hwnd as *mut _) {
        // Windows answers with the all-zero GUID for windows that belong to no
        // particular desktop (Settings, some Explorer windows, tray-style
        // apps). That means "unknown", never "matches": a chosen-desktops
        // list containing zeros must not sweep them up.
        Some(guid) if guid.iter().all(|&b| b == 0) => false,
        Some(guid) => desktops.iter().any(|d| d == &guid),
        None => false,
    }
}

#[cfg(target_os = "windows")]
fn exe_path_for_pid(pid: u32) -> Option<String> {
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn QueryFullProcessImageNameW(process: *mut std::ffi::c_void, flags: u32, name: *mut u16, size: *mut u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() { return None; }
        let mut buf = [0u16; 1024];
        let mut len = 1024u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 { return None; }
        Some(String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase())
    }
}

// ── Closing ──────────────────────────────────────────────────────────────────

#[cfg(target_os = "windows")]
fn window_open(hwnd: usize) -> bool {
    extern "system" {
        fn IsWindow(hwnd: *mut std::ffi::c_void) -> i32;
        fn IsWindowVisible(hwnd: *mut std::ffi::c_void) -> i32;
    }
    unsafe { IsWindow(hwnd as *mut _) != 0 && IsWindowVisible(hwnd as *mut _) != 0 }
}

/// Sends WM_CLOSE to every target; with `force`, terminates the processes of
/// any (that `killable` allows) still open after a grace period.
#[cfg(target_os = "windows")]
fn close_windows(targets: Vec<Win>, killable: impl Fn(&Win) -> bool, force: bool) -> usize {
    use std::time::{Duration, Instant};
    extern "system" {
        fn PostMessageW(hwnd: *mut std::ffi::c_void, msg: u32, wparam: usize, lparam: isize) -> i32;
    }
    const WM_CLOSE: u32 = 0x0010;

    for w in &targets {
        unsafe { PostMessageW(w.hwnd as *mut _, WM_CLOSE, 0, 0); }
    }

    // Grace period. Without force there is nothing to do after it, but waiting
    // keeps the "Closing windows" popup up while apps are actually closing.
    let grace = if force { Duration::from_millis(2000) } else { Duration::from_millis(1200) };
    let start = Instant::now();
    while start.elapsed() < grace && targets.iter().any(|w| window_open(w.hwnd)) {
        std::thread::sleep(Duration::from_millis(150));
    }

    if force {
        let mut pids: Vec<u32> = Vec::new();
        for w in targets.iter().filter(|w| window_open(w.hwnd) && killable(w)) {
            for pid in kill_pids(w) {
                if !pids.contains(&pid) { pids.push(pid); }
            }
        }
        for pid in &pids {
            terminate(*pid);
        }
        if !pids.is_empty() {
            crate::debug_log::write_debug_log(&format!("CLOSE force-killed {} processes", pids.len()));
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    targets.iter().filter(|w| !window_open(w.hwnd)).count()
}

/// The process(es) to terminate for a window that would not close.
#[cfg(target_os = "windows")]
fn kill_pids(w: &Win) -> Vec<u32> {
    // Older Store apps live in a child CoreWindow of ApplicationFrameHost,
    // owned by a different process: that process is the app.
    if w.exe == "applicationframehost.exe" {
        return crate::launcher::child_windows(w.hwnd).into_iter()
            .map(crate::launcher::get_hwnd_pid)
            .filter(|&p| p != 0 && p != w.pid)
            .filter(|&p| {
                let exe = exe_path_for_pid(p).unwrap_or_default();
                let name = exe.rsplit('\\').next().unwrap_or("");
                !NEVER_KILL_EXES.contains(&name) && !PROTECTED_EXES.contains(&name)
            })
            .collect();
    }
    if NEVER_KILL_EXES.contains(&w.exe.as_str()) || w.exe_path.is_empty() {
        return vec![];
    }
    vec![w.pid]
}

#[cfg(target_os = "windows")]
fn terminate(pid: u32) {
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn TerminateProcess(process: *mut std::ffi::c_void, code: u32) -> i32;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    }
    const PROCESS_TERMINATE: u32 = 0x0001;
    if pid == std::process::id() { return; }
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if h.is_null() { return; }
        TerminateProcess(h, 1);
        CloseHandle(h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_items_cannot_share_one_window() {
        assert!(!each_gets_its_own(&[vec![0], vec![0]]));
        assert!(each_gets_its_own(&[vec![0, 1], vec![0]]));
        assert!(!each_gets_its_own(&[vec![0, 1], vec![0, 1], vec![0, 1]]));
    }

    #[test]
    fn stub_exes_match_their_store_app_window() {
        let real = r"c:\program files\windowsapps\microsoft.windowsnotepad_11.2609.11.0_x64__8wekyb3d8bbwe\notepad\notepad.exe";
        assert!(exe_matches(r"c:\windows\system32\notepad.exe", real));
        assert!(exe_matches(r"c:\tools\foo.exe", r"c:\tools\foo.exe"));
        // Same name, but neither is a Store app: two different programs.
        assert!(!exe_matches(r"c:\a\launcher.exe", r"c:\b\launcher.exe"));
        assert!(!exe_matches(r"c:\windows\system32\notepad.exe", ""));
    }

    #[test]
    fn file_titles_match_only_that_file() {
        let r = TitleRule::File {
            path: r"c:\docs\report.docx".into(), name: "report.docx".into(),
            stem: "report".into(), handler: Some("winword.exe".into()),
        };
        let m = |t: &str, e: &str| r.matches_title(t, e, || false);
        assert!(m("report.docx - word", "winword.exe"));
        assert!(m("*report.docx - word", "winword.exe"));
        assert!(m("report - word", "winword.exe"));
        assert!(!m("report - final - word", "winword.exe"));
        assert!(!m("old report.docx - word", "winword.exe"));
        assert!(!m("report.docx - visual studio code", "code.exe"));
        assert!(!m("report.docx - personal - edge", "msedge.exe"));
    }
}
