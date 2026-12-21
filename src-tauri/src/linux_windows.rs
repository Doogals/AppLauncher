//! Which window belongs to which item on Linux: placing windows after a launch,
//! Close All / Close Group, and Capture Current. The raw calls are in x11.rs.

use crate::capture::CapturedWindow;
use crate::closer::CloseOptions;
use crate::config::{Group, Item, ItemType};
use crate::linux;
use crate::x11::{self, Rect, Win};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

// ── Workspaces as saved in the config ───────────────────────────────────────

// Windows names a desktop with a 16-byte GUID, so that is what the config and the
// editor hold. Linux workspaces only have a number; it goes in the same 16 bytes.
const MARK: &[u8; 12] = b"takeoff-ws-\x01";

pub fn desktop_id(index: u32) -> Vec<u8> { [MARK.as_slice(), &index.to_le_bytes()].concat() }

pub fn desktop_index(id: &[u8]) -> Option<u32> {
    id.strip_prefix(MARK.as_slice())?.try_into().ok().map(u32::from_le_bytes)
}

// ── What an item's windows look like ────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct Identity {
    /// Lowercase names the app may go by: window class or program name.
    names: Vec<String>,
    exe: Option<PathBuf>,
    /// Steam games: anything running from here.
    dir: Option<PathBuf>,
}

/// Programs that run other programs: seeing one says nothing about which app it is.
fn is_wrapper(name: &str) -> bool {
    ["python", "java", "wine", "perl", "ruby", "electron"].iter().any(|p| name.starts_with(p))
        || matches!(name, "env" | "sh" | "bash" | "dash" | "zsh" | "node" | "flatpak" | "bwrap" | "snap" | "gjs" | "gjs-console" | "mono" | "sudo" | "pkexec" | "nohup")
}

fn base_name(path: &str) -> String { path.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_lowercase() }

impl Identity {
    fn program(path: &str) -> Identity {
        let mut names: Vec<String> = Vec::new();
        let mut add = |n: String| if !n.is_empty() && !is_wrapper(&n) && !names.contains(&n) { names.push(n) };
        if path.ends_with(".desktop") {
            let id = base_name(path).trim_end_matches(".desktop").to_string();
            add(id.rsplit(['.', '_']).next().unwrap_or("").to_string());
            if let Some(e) = linux::read_desktop_entry(Path::new(path)) {
                add(e.wm_class.to_lowercase());
                // The first word that is a program, past "env GTK_X=1 ...".
                let words = e.exec.split_whitespace().map(|w| w.trim_matches('"'));
                if let Some(p) = words.take_while(|w| !w.starts_with(['-', '%'])).map(base_name)
                    .find(|w| !w.contains('=') && !is_wrapper(w)) { add(p); }
            }
            add(id);
            return Identity { names, ..Default::default() };
        }
        add(base_name(path));
        // Debian's x-terminal-emulator is a link to the real one.
        if let Ok(real) = std::fs::canonicalize(path) {
            add(base_name(&real.to_string_lossy()).trim_end_matches(".wrapper").to_string());
        }
        Identity { names, exe: Some(PathBuf::from(path)), dir: None }
    }

    fn of(item: &Item, preferred_browser: Option<&str>) -> Identity {
        let handler = |mime: &str| linux::default_app(mime).map(|p| Identity::program(&p)).unwrap_or_default();
        let path = item.path.as_deref().unwrap_or("");
        match item.item_type {
            ItemType::App => Identity::program(path),
            ItemType::File if linux::is_program_file(path) => Identity::program(path),
            ItemType::File => linux::file_type(path).map(|m| handler(&m)).unwrap_or_default(),
            ItemType::Folder => handler("inode/directory"),
            ItemType::Url => match item.path.as_deref().or(preferred_browser) {
                Some(b) => Identity::program(b),
                None => handler("x-scheme-handler/https"),
            },
            ItemType::Script => linux::terminal_program().map(|p| Identity::program(&p)).unwrap_or_default(),
            ItemType::Steam => {
                let id = item.value.as_deref().unwrap_or("");
                // Windows games run through Proton, whose program is the same for all.
                Identity { names: vec![format!("steam_app_{id}")], exe: None, dir: crate::steam::game_install_dir(id) }
            }
            ItemType::Uwp => Identity::default(),
        }
    }

    /// The group buttons ask every second. The answer needs files and helper
    /// programs, so it is kept for a minute.
    fn cached(item: &Item, preferred_browser: Option<&str>) -> Identity {
        static CACHE: Mutex<Option<HashMap<String, (Instant, Identity)>>> = Mutex::new(None);
        let key = format!("{:?}|{:?}|{:?}|{:?}", item.item_type, item.path, item.value, preferred_browser);
        let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let map = guard.get_or_insert_with(HashMap::new);
        map.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(60));
        map.entry(key).or_insert_with(|| (Instant::now(), Identity::of(item, preferred_browser))).1.clone()
    }

    fn matches(&self, w: &Win) -> bool {
        let known = |n: &str| !n.is_empty() && self.names.iter().any(|m| m == n);
        if known(&w.class) || known(&w.instance) { return true; }
        let Some(exe) = exe_of(w.pid) else { return false };
        known(&base_name(&exe.to_string_lossy())) || self.exe.as_ref() == Some(&exe)
            || self.dir.as_ref().map_or(false, |d| exe.starts_with(d))
    }
}

fn exe_of(pid: u32) -> Option<PathBuf> {
    if pid == 0 { return None; }
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

// ── Launching and placing ───────────────────────────────────────────────────

/// How long an app may take to show its window, or replace its splash screen.
const WATCH: Duration = Duration::from_secs(60);

/// An item that was started and whose window we are looking for.
struct Expected {
    /// From item_key().
    key: String,
    identity: Identity,
    /// The process we started. Its children share its process group.
    pid: Option<u32>,
    rect: Option<Rect>,
    desktop: Option<u32>,
    started: Instant,
    window: Option<(u32, Instant)>,
}

impl Expected {
    fn wants_placing(&self) -> bool { self.rect.is_some() || self.desktop.is_some() }
}

/// One list for all launches: a new window goes to the item it fits, whichever
/// item was started last. Placing per item is how one app takes another's spot.
#[derive(Default)]
struct Watch { known: HashSet<u32>, expected: Vec<Expected>, running: bool }

static WATCHING: Mutex<Option<Watch>> = Mutex::new(None);
/// Windows TakeOff opened: (group and item, window, its process). Both numbers are
/// compared, since X reuses window numbers.
static OPENED: Mutex<Vec<(String, u32, u32)>> = Mutex::new(Vec::new());

fn item_key(group: &str, item: &Item) -> String {
    format!("{group}|{:?}|{:?}|{:?}", item.item_type, item.path, item.value)
}

fn with_watch<T>(f: impl FnOnce(&mut Watch) -> T) -> T {
    f(WATCHING.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Watch::default))
}

/// Call before starting anything: windows already open are never touched.
pub fn begin_launch() {
    let open = x11::open_ids();
    with_watch(|w| {
        // Not the ones an earlier launch has yet to match up.
        let pending = w.expected.iter().any(|e| e.window.is_none());
        if !pending { w.known.extend(open); }
    });
}

/// Starts an item with `start` and places its window. Waits a few seconds for it
/// when it has a saved place; slower apps are finished in the background.
pub fn launch(group: &str, item: &Item, preferred_browser: Option<&str>, start: impl FnOnce() -> Result<u32, String>) -> Result<(), String> {
    let identity = Identity::of(item, preferred_browser);
    let rect = match (item.launch_x, item.launch_y) {
        (Some(x), Some(y)) => Some(Rect { x, y, w: item.launch_width.unwrap_or(0) as i32, h: item.launch_height.unwrap_or(0) as i32 }),
        _ => None,
    };
    let desktop = item.launch_virtual_desktop.as_deref().and_then(desktop_index);
    let started = Instant::now();
    let pid = start()?;
    let expected = Expected { key: item_key(group, item), identity, pid: Some(pid), rect, desktop, started, window: None };
    let wait = expected.wants_placing();
    with_watch(|w| {
        w.expected.push(expected);
        if !w.running {
            w.running = true;
            std::thread::spawn(watch_loop);
        }
    });
    while wait && started.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(100));
        if with_watch(|w| w.expected.iter().find(|e| e.started == started).map_or(true, |e| e.window.is_some())) { break; }
    }
    Ok(())
}

fn watch_loop() {
    loop {
        std::thread::sleep(Duration::from_millis(150));
        let wins = x11::app_windows();
        let open = x11::open_ids();
        let done = with_watch(|w| {
            assign(w, &wins, &open);
            for e in &w.expected { keep_in_place(e); }
            w.expected.retain(|e| e.started.elapsed() < WATCH);
            w.known.retain(|id| open.contains(id));
            w.running = !w.expected.is_empty();
            !w.running
        });
        if done { return; }
    }
}

fn assign(watch: &mut Watch, wins: &[Win], open: &HashSet<u32>) {
    for e in &mut watch.expected {
        // A splash screen that closed: look for the real window.
        if e.window.map_or(false, |(id, _)| !open.contains(&id)) { e.window = None; }
    }
    let ours = std::process::id();
    for w in wins {
        let expected = &mut watch.expected;
        if w.pid == ours || watch.known.contains(&w.id) || expected.iter().any(|e| e.window.map_or(false, |x| x.0 == w.id)) { continue; }

        let process_group = if w.pid == 0 { -1 } else { unsafe { libc::getpgid(w.pid as i32) } };
        let we_started = |e: &Expected| e.pid.map_or(false, |p| p as i32 == process_group);
        let fits: Vec<bool> = expected.iter().map(|e| we_started(e) || e.identity.matches(w)).collect();
        let waiting: Vec<usize> = (0..expected.len()).filter(|&i| expected[i].window.is_none()).collect();

        let mut found = waiting.iter().copied().find(|&i| we_started(&expected[i]))
            .or_else(|| waiting.iter().copied().find(|&i| fits[i]));
        // Nobody recognises it. If exactly one item is still waiting for a window it
        // needs placed, and has had time to be recognised, it is almost surely that.
        if found.is_none() && !fits.contains(&true) {
            let mut places = waiting.iter().copied().filter(|&i| expected[i].wants_placing());
            if let (Some(only), None) = (places.next(), places.next()) {
                if expected[only].started.elapsed() > Duration::from_millis(1500) { found = Some(only); }
            }
        }
        if let Some(i) = found {
            let e = &mut expected[i];
            e.window = Some((w.id, Instant::now()));
            OPENED.lock().unwrap_or_else(|e| e.into_inner()).push((e.key.clone(), w.id, w.pid));
            crate::debug_log::write_debug_log(&format!(
                "PLACE window {:#x} class={} title=\"{}\" -> {:?} workspace={:?}", w.id, w.class, w.title, e.rect, e.desktop
            ));
        }
    }
}

/// Many apps restore their own size just after opening, so ask again for a moment.
fn keep_in_place(e: &Expected) {
    let Some((id, since)) = e.window else { return };
    if since.elapsed() > Duration::from_millis(2000) { return; }
    if let Some(d) = e.desktop {
        if x11::window_desktop(id) != Some(d) {
            if d >= x11::desktops().len() as u32 { x11::set_desktop_count(d + 1); }
            x11::move_to_desktop(id, d);
        }
    }
    if let (Some(mut want), Some(now)) = (e.rect, x11::rect(id)) {
        if want.w <= 0 || want.h <= 0 { (want.w, want.h) = (now.w, now.h); }
        let near = |a: i32, b: i32, by: i32| (a - b).abs() <= by;
        // Terminals only resize in whole characters, hence the slack in size.
        let there = near(want.x, now.x, 2) && near(want.y, now.y, 2) && near(want.w, now.w, 24) && near(want.h, now.h, 32);
        if !there { x11::place(id, want); }
    }
}

// ── Close All and Close Group ───────────────────────────────────────────────

/// They also draw the desktop, so they are asked to close but never killed.
const FILE_MANAGERS: &[&str] = &[
    "nemo", "nautilus", "org.gnome.nautilus", "caja", "thunar", "dolphin", "org.kde.dolphin", "pcmanfm", "pcmanfm-qt",
];

/// The desktop itself. Its windows are never touched.
const DESKTOP_PROGRAMS: &[&str] = &[
    "cinnamon", "gnome-shell", "plasmashell", "kwin_x11", "kwin_wayland", "mutter", "muffin", "marco", "metacity", "openbox", "xfwm4",
    "mate-panel", "xfce4-panel", "xfdesktop", "nemo-desktop", "caja-desktop", "lxqt-panel", "budgie-panel", "xfce4-notifyd", "xorg", "xwayland",
    "polkit-gnome-authentication-agent-1", "polkit-mate-authentication-agent-1",
];

fn is_takeoff(w: &Win) -> bool {
    w.pid == std::process::id() || exe_of(w.pid).map_or(false, |e| matches!(base_name(&e.to_string_lossy()).as_str(), "applauncher" | "takeoff"))
}

fn is_any(w: &Win, names: &[&str]) -> bool {
    names.contains(&w.class.as_str()) || names.contains(&w.instance.as_str())
        || exe_of(w.pid).map_or(false, |e| names.contains(&base_name(&e.to_string_lossy()).as_str()))
}

/// `desktops` empty = all. With some chosen, a window whose workspace is unknown
/// or "all of them" is left alone.
fn closable(desktops: &[Vec<u8>]) -> Vec<Win> {
    x11::app_windows().into_iter()
        .filter(|w| !is_takeoff(w) && !is_any(w, DESKTOP_PROGRAMS) && on_desktop(w, desktops)).collect()
}

fn on_desktop(w: &Win, desktops: &[Vec<u8>]) -> bool {
    desktops.is_empty() || w.desktop.map_or(false, |d| desktops.iter().any(|x| desktop_index(x) == Some(d)))
}

/// Does the title say this window shows that file or folder?
fn title_names(title: &str, path: &str, home: &str, is_file: bool) -> bool {
    // Editors mark unsaved changes in front of the name.
    let title = title.to_lowercase().replace(" — ", " - ").replace(" – ", " - ");
    let title = title.trim_start_matches(['*', '●', '•', ' ']);
    let path = path.trim_end_matches('/').to_lowercase();
    let name = base_name(&path);
    if name.is_empty() { return false; }
    // "Notes.txt - Editor", "Documents - Dolphin", "Report - LibreOffice Writer".
    let parts: Vec<&str> = title.split(" - ").map(str::trim).collect();
    if !is_file && parts[0] == name { return true; }
    let starts = |with: &str| title.strip_prefix(with)
        .map_or(false, |rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '.' || c == '/'));
    let short = path.strip_prefix(&home.to_lowercase()).filter(|_| !home.is_empty()).map(|p| format!("~{p}"));
    if starts(&path) || short.map_or(false, |s| starts(&s)) { return true; }
    // Exactly two parts, or "Report - final - Writer" would pass for "Report".
    let stem = name.rsplit_once('.').map(|(s, _)| s);
    is_file && (starts(&name) || (parts.len() == 2 && Some(parts[0]) == stem))
}

/// Sure = the program is this item and nothing else, so force kill may end it.
/// Shared = this window is the item's, but its program has the user's other work.
#[derive(PartialEq, Clone, Copy)]
enum Fit { Sure, Shared }

fn fit(item: &Item, w: &Win, group: &str, preferred_browser: Option<&str>) -> Option<Fit> {
    let id = Identity::cached(item, preferred_browser);
    let key = item_key(group, item);
    let opened = OPENED.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(k, win, pid)| *k == key && *win == w.id && *pid == w.pid);
    if !id.matches(w) { return opened.then_some(Fit::Shared); }
    let path = item.path.as_deref().unwrap_or("");
    let named = |is_file| title_names(&w.title, path, &dirs::home_dir().unwrap_or_default().to_string_lossy(), is_file);
    let (yes, how) = match item.item_type {
        ItemType::App if linux::is_terminal_app(path) => (item.command_file_path.is_none() || opened, Fit::Shared),
        ItemType::App if id.names.iter().any(|n| FILE_MANAGERS.contains(&n.as_str())) => (true, Fit::Shared),
        ItemType::App | ItemType::Steam => (true, Fit::Sure),
        ItemType::File if linux::is_program_file(path) => (true, Fit::Sure),
        // A PDF open in a browser is one tab among others: only ours is safe.
        ItemType::File => (opened || (!linux::is_browser_window(&w.class) && named(true)), Fit::Shared),
        ItemType::Folder => (opened || named(false), Fit::Shared),
        ItemType::Url | ItemType::Script => (opened, Fit::Shared),
        ItemType::Uwp => (false, Fit::Shared),
    };
    yes.then_some(how)
}

pub fn close_all(opts: &CloseOptions) -> usize {
    close_windows(closable(&opts.desktops).into_iter().map(|w| (w, true)).collect(), opts.force)
}

pub fn close_group(group: &Group, opts: &CloseOptions, preferred_browser: Option<&str>) -> usize {
    let targets = closable(&opts.desktops).into_iter().filter_map(|w| {
        let fits: Vec<Fit> = group.items.iter().filter_map(|i| fit(i, &w, &group.id, preferred_browser)).collect();
        (!fits.is_empty()).then(|| (w, fits.contains(&Fit::Sure)))
    }).collect();
    close_windows(targets, opts.force)
}

/// Same matching as close_group, or the button would offer a close that does nothing.
pub fn open_groups(groups: &[Group], preferred_browser: Option<&str>) -> Vec<String> {
    if groups.iter().all(|g| g.items.is_empty()) { return vec![]; }
    let wins = closable(&[]);
    groups.iter().filter(|g| {
        let wins: Vec<&Win> = wins.iter().filter(|w| on_desktop(w, &g.close_desktops)).collect();
        let candidates: Vec<Vec<usize>> = crate::closer::window_items(&g.items).into_iter().map(|item| {
            (0..wins.len()).filter(|&i| fit(item, wins[i], &g.id, preferred_browser).is_some()).collect()
        }).collect();
        !candidates.is_empty() && crate::closer::each_gets_its_own(&candidates)
    }).map(|g| g.id.clone()).collect()
}

#[cfg(debug_assertions)]
pub fn preview_all(opts: &CloseOptions) -> Vec<String> {
    closable(&opts.desktops).iter().map(|w| format!("{} | {}", w.class, w.title)).collect()
}

fn close_windows(targets: Vec<(Win, bool)>, force: bool) -> usize {
    for (w, _) in &targets { x11::close(w.id); }
    let left = || {
        let open = x11::open_ids();
        targets.iter().filter(|(w, _)| open.contains(&w.id)).collect::<Vec<_>>()
    };
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(if force { 2000 } else { 1200 }) && !left().is_empty() {
        std::thread::sleep(Duration::from_millis(150));
    }
    if force {
        let pids: HashSet<u32> = left().iter()
            .filter(|(w, sure)| *sure && w.pid > 1 && !is_any(w, FILE_MANAGERS) && !is_any(w, DESKTOP_PROGRAMS))
            .map(|(w, _)| w.pid).collect();
        for pid in &pids { unsafe { libc::kill(*pid as i32, libc::SIGKILL); } }
        if !pids.is_empty() { std::thread::sleep(Duration::from_millis(400)); }
    }
    targets.len() - left().len()
}

// ── Capture Current ─────────────────────────────────────────────────────────

pub fn capture_open_windows() -> Vec<CapturedWindow> {
    let apps: Vec<_> = linux::get_installed_apps().into_iter().map(|a| (Identity::program(&a.path), a)).collect();
    closable(&[]).into_iter().map(|w| {
        let app = apps.iter().find(|(id, _)| id.matches(&w)).map(|(_, a)| a);
        let exe = exe_of(w.pid).filter(|e| e.is_file() && !is_wrapper(&base_name(&e.to_string_lossy())));
        let path = app.map(|a| a.path.clone()).or_else(|| exe.map(|e| e.to_string_lossy().into_owned()));
        let r = x11::rect(w.id);
        CapturedWindow {
            hwnd: w.id.to_string(),
            display_name: app.map(|a| a.name.clone())
                .or_else(|| path.as_ref().and_then(|p| p.rsplit('/').next()).map(String::from)).unwrap_or_else(|| w.title.clone()),
            kind: if path.is_some() { "app" } else { "unknown" }.into(),
            blocked_reason: path.is_none().then(|| "TakeOff can't tell which app this window belongs to.".into()),
            is_browser: linux::is_browser_window(&w.class),
            path: path.unwrap_or_default(),
            title: w.title,
            launch_x: r.map(|r| r.x),
            launch_y: r.map(|r| r.y),
            launch_width: r.map(|r| r.w.max(1) as u32),
            launch_height: r.map(|r| r.h.max(1) as u32),
            launch_virtual_desktop: w.desktop.map(desktop_id),
        }
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(id: u32, class: &str) -> Win {
        Win { id, pid: 0, title: String::new(), class: class.into(), instance: String::new(), desktop: Some(0) }
    }
    fn expect(name: &str, ago_ms: u64, place: bool) -> Expected {
        Expected {
            key: "test".into(), identity: Identity { names: vec![name.into()], ..Default::default() }, pid: None,
            rect: place.then_some(Rect { x: 0, y: 0, w: 1, h: 1 }), desktop: None,
            started: Instant::now().checked_sub(Duration::from_millis(ago_ms)).unwrap(), window: None,
        }
    }
    fn ids(wins: &[Win]) -> HashSet<u32> { wins.iter().map(|w| w.id).collect() }

    #[test]
    fn workspaces_survive_being_saved() {
        assert_eq!(desktop_id(3).len(), 16);
        assert_eq!(desktop_index(&desktop_id(3)), Some(3));
        assert_eq!(desktop_index(&[0u8; 16]), None);
    }

    #[test]
    fn a_slow_app_keeps_its_place() {
        let mut w = Watch { expected: vec![expect("slow", 3000, true), expect("fast", 2000, true)], ..Default::default() };
        let wins = [win(1, "fast"), win(2, "slow")];
        assign(&mut w, &wins[..1], &ids(&wins[..1]));
        assert_eq!((w.expected[0].window.map(|x| x.0), w.expected[1].window.map(|x| x.0)), (None, Some(1)));
        assign(&mut w, &wins, &ids(&wins));
        assert_eq!(w.expected[0].window.map(|x| x.0), Some(2));
    }

    #[test]
    fn a_splash_screen_hands_over_to_the_real_window() {
        let mut w = Watch { expected: vec![expect("office", 100, true)], ..Default::default() };
        for id in [1, 2] {
            let wins = [win(id, "office")];
            assign(&mut w, &wins, &ids(&wins));
            assert_eq!(w.expected[0].window.map(|x| x.0), Some(id));
        }
    }

    #[test]
    fn unknown_windows_are_only_taken_when_there_is_no_doubt() {
        let wins = [win(1, "mystery")];
        let after = |e: Vec<Expected>, known: &[u32]| {
            let mut w = Watch { expected: e, known: known.iter().copied().collect(), running: false };
            assign(&mut w, &wins, &ids(&wins));
            w.expected.iter().filter(|e| e.window.is_some()).count()
        };
        assert_eq!(after(vec![expect("a", 3000, true)], &[]), 1);
        assert_eq!(after(vec![expect("a", 3000, true)], &[1]), 0, "was already open");
        assert_eq!(after(vec![expect("a", 100, true)], &[]), 0, "too soon to say");
        assert_eq!(after(vec![expect("a", 3000, true), expect("b", 3000, true)], &[]), 0, "could be either");
        assert_eq!(after(vec![expect("a", 3000, false)], &[]), 0, "nothing to place");
    }

    #[test]
    fn titles_name_only_their_own_file() {
        let file = |title: &str, path: &str| title_names(title, path, "/home/d", true);
        let folder = |title: &str, path: &str| title_names(title, path, "/home/d", false);
        assert!(file("report.odt — LibreOffice Writer", "/home/d/report.odt"));
        assert!(file("Report - LibreOffice Writer", "/home/d/report.odt"));
        assert!(file("*notes.txt (~/work) - gedit", "/home/d/work/notes.txt"));
        assert!(file("~/work/notes.txt - Mousepad", "/home/d/work/notes.txt"));
        assert!(!file("report.odt.bak - Writer", "/home/d/report.odt"));
        assert!(!file("old report.odt - Writer", "/home/d/report.odt"));
        assert!(!file("report - final - Writer", "/home/d/report.odt"));
        assert!(folder("Documents - Thunar", "/home/d/Documents"));
        assert!(folder("Documents", "/home/d/Documents/"));
        assert!(!folder("Documents old - Thunar", "/home/d/Documents"));
    }
}
