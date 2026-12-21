//! Everything TakeOff does differently on Linux, except window control (x11.rs).
//!
//! An installed app is identified by its `.desktop` file: that is the item's
//! `path`. It is the only thing that works the same for normal, Flatpak and Snap
//! apps, and it carries the name, icon and command line.

use crate::apps::InstalledApp;
use crate::config::{Item, ItemType};
use crate::browsers::BrowserInfo;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// ── .desktop files ──────────────────────────────────────────────────────────

#[derive(Debug, Default, Clone, PartialEq)]
pub struct DesktopEntry {
    pub name: String,
    pub exec: String,
    pub icon: String,
    pub wm_class: String,
    pub terminal: bool,
    pub browser: bool,
    /// Should appear in an app list (not hidden, right desktop, installed).
    pub listed: bool,
}

pub fn read_desktop_entry(path: &Path) -> Option<DesktopEntry> {
    let lang = std::env::var("LC_ALL").or_else(|_| std::env::var("LANG")).unwrap_or_default();
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    parse_desktop_entry(&std::fs::read_to_string(path).ok()?, &lang, &desktop)
}

fn parse_desktop_entry(text: &str, lang: &str, desktop: &str) -> Option<DesktopEntry> {
    let mut keys: HashMap<&str, &str> = HashMap::new();
    let mut in_section = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            // Later sections are right-click actions with their own Exec.
            if in_section { break; }
            in_section = line == "[Desktop Entry]";
        } else if in_section && !line.starts_with('#') {
            if let Some((k, v)) = line.split_once('=') {
                keys.entry(k.trim()).or_insert(v.trim());
            }
        }
    }
    let get = |k: &str| keys.get(k).copied().unwrap_or("");
    let is = |k: &str| get(k) == "true";
    if get("Type") != "Application" || get("Exec").is_empty() { return None; }

    // "pt_BR.UTF-8" tries pt_BR, then pt.
    let locale = lang.split(['.', '@']).next().unwrap_or("");
    let name = [locale, locale.split('_').next().unwrap_or("")].iter()
        .filter(|l| !l.is_empty())
        .find_map(|l| keys.get(format!("Name[{l}]").as_str()).copied())
        .unwrap_or(get("Name"));

    let on = |k: &str| get(k).split(';').any(|d| !d.is_empty() && desktop.split(':').any(|c| c == d));
    let try_exec = get("TryExec");
    Some(DesktopEntry {
        name: name.to_string(),
        exec: get("Exec").to_string(),
        icon: get("Icon").to_string(),
        wm_class: get("StartupWMClass").to_string(),
        terminal: is("Terminal"),
        browser: get("Categories").split(';').any(|c| c == "WebBrowser"),
        listed: !is("NoDisplay") && !is("Hidden") && !name.is_empty()
            && (get("OnlyShowIn").is_empty() || on("OnlyShowIn")) && !on("NotShowIn")
            && (try_exec.is_empty() || find_program(try_exec).is_some()),
    })
}

/// Splits an Exec line into arguments and fills in its field codes. `args` go
/// where the app asks for files or addresses, or at the end if it never does.
fn exec_to_argv(entry: &DesktopEntry, path: &Path, args: &[String]) -> Vec<String> {
    let mut words: Vec<(String, bool)> = Vec::new(); // (word, was quoted)
    let (mut word, mut quoted, mut started, mut in_quotes) = (String::new(), false, false, false);
    let mut chars = entry.exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => { in_quotes = !in_quotes; quoted = true; started = true; }
            '\\' => { if let Some(n) = chars.next() { word.push(n); started = true; } }
            c if c.is_whitespace() && !in_quotes => {
                if started { words.push((std::mem::take(&mut word), quoted)); }
                (quoted, started) = (false, false);
            }
            c => { word.push(c); started = true; }
        }
    }
    if started { words.push((word, quoted)); }

    let mut out = Vec::new();
    let mut placed = false;
    for (w, quoted) in words {
        match w.as_str() {
            "%f" | "%u" | "%F" | "%U" if !quoted => { if !placed { out.extend(args.iter().cloned()); placed = true; } }
            "%i" if !quoted => if !entry.icon.is_empty() { out.extend(["--icon".into(), entry.icon.clone()]); },
            "%d" | "%D" | "%n" | "%N" | "%v" | "%m" if !quoted => {}
            _ => {
                let mut s = String::new();
                let mut it = w.chars();
                while let Some(c) = it.next() {
                    if c != '%' { s.push(c); continue; }
                    match it.next() {
                        Some('%') => s.push('%'),
                        Some('c') => s.push_str(&entry.name),
                        Some('k') => s.push_str(&path.to_string_lossy()),
                        Some('u' | 'U' | 'f' | 'F') => if let Some(a) = args.first() { s.push_str(a); placed = true; },
                        _ => {}
                    }
                }
                out.push(s);
            }
        }
    }
    // Flatpak marks where files go with @@ and @@u; harmless, but only as pairs.
    if args.is_empty() { out.retain(|w| !w.starts_with("@@")); }
    if !placed { out.extend(args.iter().cloned()); }
    out
}

/// Data folders in priority order, without anything inside our own AppImage.
fn data_dirs() -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    let mut out = vec![dirs::data_dir().unwrap_or_else(|| home.join(".local/share"))];
    let system = std::env::var("XDG_DATA_DIRS").unwrap_or_default();
    out.extend(system.split(':').filter(|d| !d.is_empty()).map(PathBuf::from));
    out.extend([home.join(".local/share/flatpak/exports/share")]);
    out.extend(["/usr/local/share", "/usr/share", "/var/lib/flatpak/exports/share", "/var/lib/snapd/desktop"].map(PathBuf::from));
    if let Some(appdir) = std::env::var_os("APPDIR") { out.retain(|d| !d.starts_with(&appdir)); }
    let mut seen = HashSet::new();
    out.retain(|d| seen.insert(d.clone()));
    out
}

pub fn get_installed_apps() -> Vec<InstalledApp> {
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    for dir in data_dirs() {
        let root = dir.join("applications");
        let mut stack = vec![root.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let path = e.path();
                if path.is_dir() { stack.push(path); continue; }
                if path.extension().map_or(true, |x| x != "desktop") { continue; }
                // A user's copy replaces the system one, even to hide it.
                let id = path.strip_prefix(&root).unwrap_or(&path).to_string_lossy().replace('/', "-");
                if !seen.insert(id) { continue; }
                if let Some(entry) = read_desktop_entry(&path).filter(|e| e.listed) {
                    apps.push(InstalledApp {
                        name: entry.name,
                        path: path.to_string_lossy().into_owned(),
                        args: String::new(),
                        icon_data: None,
                        is_packaged: false,
                        icon_source: None,
                    });
                }
            }
        }
    }
    apps.sort_by_key(|a| a.name.to_lowercase());
    apps
}

pub fn get_installed_browsers() -> Vec<BrowserInfo> {
    get_installed_apps().into_iter()
        .filter(|a| read_desktop_entry(Path::new(&a.path)).map_or(false, |e| e.browser))
        .map(|a| BrowserInfo { name: a.name, path: a.path })
        .collect()
}

const SUGGESTED: &[&str] = &[
    "firefox", "chrome", "chromium", "brave", "vivaldi", "opera", "microsoft-edge",
    "discord", "slack", "zoom", "teams", "telegram", "signal", "thunderbird", "steam", "lutris", "heroic",
    "spotify", "vlc", "obs", "obsproject", "gimp", "blender", "inkscape", "krita",
    "writer", "calc", "impress", "obsidian", "notion", "code", "codium", "sublime_text", "postman",
    "terminal", "konsole", "nemo", "nautilus", "dolphin", "thunar", "dropbox", "claude", "chatgpt",
];

pub fn get_suggested_apps() -> Vec<InstalledApp> {
    let mut apps = get_installed_apps();
    // Whole words of the id: "org.gnome.Terminal" yes, "opera" in "operation" no.
    apps.retain(|a| {
        let id = Path::new(&a.path).file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
        SUGGESTED.contains(&id.as_str()) || id.split(['.', '-']).any(|w| SUGGESTED.contains(&w))
    });
    apps
}

// ── Icons ───────────────────────────────────────────────────────────────────

/// Base64 of a PNG, SVG or other image a web page can show, for an app, file or
/// folder. SVG is passed through as it is.
pub fn get_file_icon(path: &str) -> Option<String> {
    let p = Path::new(path);
    if path.ends_with(".desktop") {
        return load_icon(&read_desktop_entry(p)?.icon);
    }
    // The desktop's own choice for this kind of file, e.g. "text-plain, text-x-generic".
    let out = system_command("gio").args(["info", "-a", "standard::icon", path]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let names = text.lines().find_map(|l| l.trim().strip_prefix("standard::icon:"))?;
    names.split(',').find_map(|n| load_icon(n.trim()))
}

fn load_icon(name: &str) -> Option<String> {
    let file = if name.starts_with('/') { PathBuf::from(name) } else { find_icon(name, &icon_roots(), &icon_theme())? };
    let bytes = std::fs::read(file).ok()?;
    // Stored in the config, so don't let one oversized picture bloat it.
    (!bytes.is_empty() && bytes.len() < 400_000).then(|| crate::icons::base64_encode(&bytes))
}

fn icon_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = dirs::home_dir().map(|h| h.join(".icons")).into_iter().collect();
    roots.extend(data_dirs().into_iter().map(|d| d.join("icons")));
    roots
}

fn icon_theme() -> String {
    static THEME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    THEME.get_or_init(|| {
        let schema = if std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().contains("Cinnamon") {
            "org.cinnamon.desktop.interface"
        } else { "org.gnome.desktop.interface" };
        system_command("gsettings").args(["get", schema, "icon-theme"]).stderr(Stdio::null()).output().ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_matches('\'').to_string())
            .unwrap_or_default()
    }).clone()
}

/// The theme, then the themes it builds on, then the one every app installs to.
fn find_icon(name: &str, roots: &[PathBuf], theme: &str) -> Option<PathBuf> {
    if name.is_empty() { return None; }
    let mut themes = vec![theme.to_string()];
    let mut i = 0;
    while i < themes.len() {
        let index = roots.iter().find_map(|r| std::fs::read_to_string(r.join(&themes[i]).join("index.theme")).ok());
        for parent in index.iter().flat_map(|t| t.lines()).find_map(|l| l.strip_prefix("Inherits=")).unwrap_or("").split(',') {
            let parent = parent.trim().to_string();
            if !parent.is_empty() && !themes.contains(&parent) { themes.push(parent); }
        }
        i += 1;
    }
    themes.retain(|t| !t.is_empty() && t != "hicolor");
    themes.push("hicolor".into());

    for theme in &themes {
        let best = roots.iter().flat_map(|r| icons_in_theme(&r.join(theme), name)).min_by_key(|(rank, _)| *rank);
        if let Some((_, path)) = best { return Some(path); }
    }
    // Old-style location, outside any theme.
    roots.iter().filter_map(|r| r.parent()).flat_map(|d| ["png", "svg"].map(|x| d.join("pixmaps").join(format!("{name}.{x}"))))
        .find(|p| p.is_file())
}

/// Themes use both `48x48/apps/` and `apps/48/`, so look two folders deep and take
/// the size from whichever part has one.
fn icons_in_theme(theme: &Path, name: &str) -> Vec<(u32, PathBuf)> {
    let subdirs = |d: &Path| std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect::<Vec<_>>();
    let size_of = |p: &Path| -> Option<u32> {
        let n = p.file_name()?.to_string_lossy().into_owned();
        if n == "scalable" { return Some(48); }
        n.split(['x', '@']).next()?.parse().ok()
    };
    let mut found = Vec::new();
    for a in subdirs(theme) {
        for b in subdirs(&a) {
            for ext in ["png", "svg"] {
                let file = b.join(format!("{name}.{ext}"));
                if !file.is_file() { continue; }
                let size = size_of(&a).or_else(|| size_of(&b)).unwrap_or(1);
                // Shown at about 20-48px: closest to 48, preferring bigger to smaller.
                found.push((if size >= 48 { size - 48 } else { 10_000 + (48 - size) }, file));
            }
        }
    }
    found
}

// ── Starting things ─────────────────────────────────────────────────────────

fn find_program(name: &str) -> Option<PathBuf> {
    if name.contains('/') { return Some(PathBuf::from(name)).filter(|p| p.is_file()); }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|p| p.is_file())
}

/// A command that runs as if TakeOff hadn't started it. Inside an AppImage our
/// environment points at the libraries we bundle, and other apps crash or lose
/// their theme if they inherit that.
fn system_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    for key in OUR_ENV.lock().unwrap_or_else(|e| e.into_inner()).iter() { cmd.env_remove(key); }
    if let Ok(appdir) = std::env::var("APPDIR") {
        for (key, value) in std::env::vars().collect::<Vec<_>>() {
            match without_appdir(&key, &value, &appdir) {
                Some(v) if v == value => {}
                Some(v) => { cmd.env(key, v); }
                None => { cmd.env_remove(key); }
            }
        }
    }
    cmd
}

fn without_appdir(key: &str, value: &str, appdir: &str) -> Option<String> {
    if matches!(key, "APPDIR" | "APPIMAGE" | "ARGV0" | "OWD" | "GTK_THEME" | "GDK_BACKEND") { return None; }
    if appdir.is_empty() || !value.contains(appdir) { return Some(value.to_string()); }
    let kept: Vec<&str> = value.split(':').filter(|p| !p.is_empty() && !p.starts_with(appdir)).collect();
    (!kept.is_empty()).then(|| kept.join(":"))
}

/// Must run first, while there is only one thread.
///
/// On Wayland no app may choose where its own window goes, and TakeOff's bar is
/// nothing without that, so we ask for XWayland. The other setting avoids a blank
/// window with some graphics drivers.
pub fn prepare_environment() {
    for (key, value) in [("GDK_BACKEND", "x11"), ("WEBKIT_DISABLE_DMABUF_RENDERER", "1")] {
        if std::env::var_os(key).is_none() {
            std::env::set_var(key, value);
            OUR_ENV.lock().unwrap_or_else(|e| e.into_inner()).push(key);
        }
    }
}

/// What we set for ourselves and must not pass on to the apps we start.
static OUR_ENV: std::sync::Mutex<Vec<&str>> = std::sync::Mutex::new(Vec::new());

/// Starts it and lets it go. Something must collect the exit status, or every app
/// the user closes stays behind as a zombie process until TakeOff quits.
fn spawn(mut cmd: Command) -> std::io::Result<u32> {
    use std::os::unix::process::CommandExt;
    let mut child: Child = cmd.stdin(Stdio::null()).process_group(0).spawn()?;
    let pid = child.id();
    std::thread::spawn(move || { let _ = child.wait(); });
    Ok(pid)
}

/// Opens a file, folder or address in whatever the user has set for it.
pub fn open_path(target: &str) -> Result<u32, String> {
    let mut cmd = system_command("xdg-open");
    cmd.arg(target).stdout(Stdio::null()).stderr(Stdio::null());
    spawn(cmd).map_err(|e| format!("Failed to open '{target}': {e}"))
}

/// Runs a program: a `.desktop` file or a plain executable.
fn run_program(path: &str, args: &[String]) -> Result<u32, String> {
    let fail = |e: std::io::Error| format!("Failed to launch '{path}': {e}");
    if !path.ends_with(".desktop") {
        let mut cmd = system_command(path);
        cmd.args(args);
        return spawn(cmd).map_err(fail);
    }
    let entry = read_desktop_entry(Path::new(path)).ok_or_else(|| format!("'{path}' is no longer installed"))?;
    let argv = exec_to_argv(&entry, Path::new(path), args);
    let mut cmd = if entry.terminal { in_terminal(&argv)? } else {
        let mut cmd = system_command(argv.first().ok_or("This app has no command to run")?);
        cmd.args(&argv[1..]);
        cmd
    };
    // Without this an app may open in the folder TakeOff happened to start in.
    if let Some(home) = dirs::home_dir() { cmd.current_dir(home); }
    spawn(cmd).map_err(fail)
}

pub fn open_in_browser(browser: &str, urls: &[String]) -> Result<u32, String> {
    run_program(browser, urls)
}

/// Known terminals, and how each is told to run something.
const TERMINALS: &[(&str, &str)] = &[
    ("x-terminal-emulator", "-e"), ("gnome-terminal", "--"), ("konsole", "-e"), ("xfce4-terminal", "-x"),
    ("mate-terminal", "-x"), ("tilix", "-e"), ("kitty", ""), ("alacritty", "-e"), ("xterm", "-e"),
];

/// Full path of the terminal that scripts run in.
pub fn terminal_program() -> Option<String> {
    std::env::var("TERMINAL").ok().and_then(|t| find_program(&t))
        .or_else(|| TERMINALS.iter().find_map(|(n, _)| find_program(n)))
        .map(|p| p.to_string_lossy().into_owned())
}

fn in_terminal(argv: &[String]) -> Result<Command, String> {
    let program = terminal_program().ok_or("No terminal app was found")?;
    let flag = TERMINALS.iter().find(|(n, _)| program.ends_with(&format!("/{n}"))).map_or("-e", |(_, f)| f);
    let mut cmd = system_command(program);
    if !flag.is_empty() { cmd.arg(flag); }
    cmd.args(argv);
    Ok(cmd)
}

/// Whether an app item is a terminal, which is what offers "Edit Command Line".
/// Keep in step with isTerminalPath() in config.js.
pub fn is_terminal_app(path: &str) -> bool {
    let stem = path.rsplit('/').next().unwrap_or("").trim_end_matches(".desktop").to_lowercase();
    matches!(stem.as_str(), "org.gnome.terminal" | "org.gnome.ptyxis" | "org.kde.konsole" | "debian-xterm" | "com.gexperts.tilix")
        || TERMINALS.iter().any(|(n, _)| *n == stem)
}

/// Runs a script in a terminal that stays open afterwards.
fn run_script(script: &str) -> Result<u32, String> {
    let mut cmd = in_terminal(&script_argv(script))?;
    if let Some(dir) = Path::new(script).parent().filter(|d| d.is_dir()) { cmd.current_dir(dir); }
    spawn(cmd).map_err(|e| format!("Failed to run script '{script}': {e}"))
}

/// The script goes in as an argument, never pasted into the command text, so a
/// quote or space in its name can't change what runs.
fn script_argv(script: &str) -> Vec<String> {
    const RUN: &str = r#"if [ -x "$1" ]; then "$1"; else bash "$1"; fi; exec "${SHELL:-bash}""#;
    ["bash", "-c", RUN, "takeoff", script].map(String::from).to_vec()
}

/// A program picked as a file. Documents on USB drives and Windows partitions are
/// often marked executable too, so check the contents.
pub fn is_program_file(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    if path.ends_with(".desktop") { return true; }
    let executable = std::fs::metadata(path).map_or(false, |m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    let mut magic = [0u8; 4];
    executable && std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut magic)).is_ok() && &magic == b"\x7fELF"
}

fn first_line(cmd: &mut Command) -> Option<String> {
    let out = cmd.stderr(Stdio::null()).output().ok()?;
    let line = String::from_utf8_lossy(&out.stdout).lines().next()?.trim().to_string();
    (!line.is_empty()).then_some(line)
}

pub fn file_type(path: &str) -> Option<String> {
    first_line(system_command("xdg-mime").args(["query", "filetype", path]))
}

/// The app that opens this kind of thing, as the path of its `.desktop` file.
pub fn default_app(mime: &str) -> Option<String> {
    let id = first_line(system_command("xdg-mime").args(["query", "default", mime]))?;
    data_dirs().into_iter().map(|d| d.join("applications").join(&id)).find(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
}

/// By window class, lowercase.
pub fn is_browser_window(class: &str) -> bool {
    ["firefox", "chrome", "chromium", "brave", "vivaldi", "opera", "edge", "librewolf", "waterfox", "epiphany"]
        .iter().any(|b| class.split(['.', '-', '_', ' ']).any(|w| w == *b))
}

/// Starts one item. Returns the process it started, where there is one.
pub fn start_item(item: &Item, preferred_browser: Option<&str>) -> Result<u32, String> {
    let path = || item.path.as_deref().ok_or("Item is missing a path");
    match item.item_type {
        ItemType::App => {
            let path = path()?;
            if is_terminal_app(path) {
                let mut scripts = vec![item.command_file_path.clone()];
                scripts.extend(item.extra_tab_scripts.iter().cloned());
                scripts.resize(item.tab_count.max(1) as usize, None);
                // Terminals have no common way to open tabs, so each is a window.
                let mut pid = Err("Nothing to launch".to_string());
                for s in scripts {
                    pid = match s.filter(|s| Path::new(s).is_file()) {
                        Some(s) => run_script(&s),
                        None => run_program(path, &[]),
                    };
                }
                return pid;
            }
            let args: Vec<String> = item.value.as_deref().unwrap_or("").split_whitespace().map(String::from).collect();
            run_program(path, &args)
        }
        ItemType::File => {
            let path = path()?;
            if is_program_file(path) { run_program(path, &[]) } else { open_path(path) }
        }
        ItemType::Folder => open_path(path()?),
        ItemType::Script => {
            let path = path()?;
            if matches!(path.rsplit('.').next(), Some("bat" | "cmd" | "ps1")) {
                return Err("Windows scripts can't run on Linux".into());
            }
            if item.run_in_terminal { run_script(path) } else { open_path(path) }
        }
        ItemType::Url => {
            let urls = if !item.urls.is_empty() { item.urls.clone() }
                else { vec![item.value.clone().ok_or("URL item is missing a value")?] };
            match item.path.as_deref().or(preferred_browser) {
                Some(b) => open_in_browser(b, &urls),
                None => urls.iter().map(|u| open_path(u)).last().unwrap_or(Err("URL item is missing a value".into())),
            }
        }
        ItemType::Steam => open_path(&format!("steam://rungameid/{}", item.value.as_deref().ok_or("Steam item is missing appid")?)),
        ItemType::Uwp => Err("Microsoft Store apps can't run on Linux".into()),
    }
}

// ── Facts about this PC ─────────────────────────────────────────────────────

pub fn steam_path() -> Option<String> {
    let home = dirs::home_dir()?;
    [".steam/steam", ".local/share/Steam", ".var/app/com.valvesoftware.Steam/.local/share/Steam", "snap/steam/common/.local/share/Steam"]
        .iter().map(|p| home.join(p)).find(|p| p.join("steamapps").is_dir())
        .map(|p| p.to_string_lossy().into_owned())
}

/// Made when Linux is installed, and stable for the life of that install.
pub fn machine_id() -> Option<String> {
    ["/etc/machine-id", "/var/lib/dbus/machine-id"].iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string()).find(|s| s.len() >= 16)
}

pub fn computer_name() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Distribution and version only, e.g. "linuxmint 22.1".
pub fn os_version() -> String {
    let text = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).unwrap_or("").trim_matches('"').to_string();
    let v = format!("{} {}", get("ID="), get("VERSION_ID="));
    if v.trim().is_empty() { "linux".into() } else { v.trim().to_string() }
}

pub fn today_ymd() -> String {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut t: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut t);
        format!("{:04}-{:02}-{:02}", t.tm_year + 1900, t.tm_mon + 1, t.tm_mday)
    }
}

/// The file to run TakeOff from. An AppImage unpacks itself to a temporary folder,
/// so its own path is gone after the next restart.
pub fn own_path(exe: &str) -> String {
    std::env::var("APPIMAGE").unwrap_or_else(|_| exe.to_string())
}

// ── Only one TakeOff at a time ──────────────────────────────────────────────

/// Set just before restarting for an update, so the outgoing TakeOff doesn't turn
/// its own replacement away.
pub static RESTARTING: AtomicBool = AtomicBool::new(false);

/// Takes the "I am running" name, or returns None once the TakeOff that has it
/// has agreed to show itself. The name vanishes with the process, so a crash
/// can't leave a stale lock behind.
pub fn claim_single_instance() -> Option<UnixListener> {
    let suffix = if cfg!(debug_assertions) { "-dev" } else { "" };
    let name = format!("takeoff-{}{}", unsafe { libc::getuid() }, suffix);
    let addr = SocketAddr::from_abstract_name(name).ok()?;
    for _ in 0..50 {
        if let Ok(l) = UnixListener::bind_addr(&addr) { return Some(l); }
        if let Ok(mut s) = UnixStream::connect_addr(&addr) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
            if s.read_exact(&mut [0u8; 1]).is_ok() { return None; }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

pub fn on_second_launch(listener: UnixListener, show: impl Fn() + Send + 'static) {
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            if RESTARTING.load(Ordering::SeqCst) { continue; }
            let _ = stream.write_all(b"1");
            show();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(exec: &str) -> DesktopEntry {
        DesktopEntry { name: "My App".into(), exec: exec.into(), icon: "ic".into(), ..Default::default() }
    }
    fn argv(exec: &str, args: &[&str]) -> Vec<String> {
        exec_to_argv(&entry(exec), Path::new("/a/my.desktop"), &args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn exec_lines_become_arguments() {
        assert_eq!(argv("firefox %u", &[]), ["firefox"]);
        assert_eq!(argv("firefox %u", &["https://a.com"]), ["firefox", "https://a.com"]);
        assert_eq!(argv("firefox --new %U --x", &["a", "b"]), ["firefox", "--new", "a", "b", "--x"]);
        assert_eq!(argv("app", &["--flag"]), ["app", "--flag"]);
        assert_eq!(argv(r#""/opt/My App/run" --t="a b" 100%% %c %i"#, &[]), ["/opt/My App/run", "--t=a b", "100%", "My App", "--icon", "ic"]);
        assert_eq!(argv("/usr/bin/flatpak run --file-forwarding org.x @@u %U @@", &[]), ["/usr/bin/flatpak", "run", "--file-forwarding", "org.x"]);
    }

    #[test]
    fn desktop_files_are_read_and_filtered() {
        let text = "[Desktop Entry]\nType=Application\nName=Files\nName[fr]=Fichiers\nExec=nemo %U\nOnlyShowIn=X-Cinnamon;\n[Desktop Action new]\nExec=bad\n";
        let e = parse_desktop_entry(text, "fr_CA.UTF-8", "X-Cinnamon").unwrap();
        assert_eq!((e.name.as_str(), e.exec.as_str(), e.listed), ("Fichiers", "nemo %U", true));
        assert!(!parse_desktop_entry(text, "en_US", "GNOME").unwrap().listed);
        assert!(!parse_desktop_entry("[Desktop Entry]\nType=Application\nName=H\nExec=h\nNoDisplay=true", "", "").unwrap().listed);
        assert!(parse_desktop_entry("[Desktop Entry]\nType=Link\nName=L\nExec=x", "", "").is_none());
    }

    #[test]
    fn icons_come_from_the_theme_then_its_parents_then_hicolor() {
        let root = std::env::temp_dir().join(format!("takeoff-icons-{}", std::process::id()));
        let put = |p: &str| { let f = root.join("icons").join(p); std::fs::create_dir_all(f.parent().unwrap()).unwrap(); std::fs::write(f, "x").unwrap(); };
        put("Mint/apps/16/a.png"); put("Mint/apps/48/a.png"); put("Mint/apps/256/a.png");
        put("Base/scalable/apps/b.svg"); put("hicolor/128x128/apps/c.png");
        std::fs::write(root.join("icons/Mint/index.theme"), "[Icon Theme]\nInherits=Base,hicolor\n").unwrap();
        let find = |n: &str| find_icon(n, &[root.join("icons")], "Mint").map(|p| p.strip_prefix(root.join("icons")).unwrap().to_string_lossy().into_owned());
        assert_eq!(find("a").as_deref(), Some("Mint/apps/48/a.png"));
        assert_eq!(find("b").as_deref(), Some("Base/scalable/apps/b.svg"));
        assert_eq!(find("c").as_deref(), Some("hicolor/128x128/apps/c.png"));
        assert_eq!(find("nope"), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn launched_apps_do_not_inherit_the_appimage() {
        let f = |k, v| without_appdir(k, v, "/tmp/.mount_x");
        assert_eq!(f("PATH", "/tmp/.mount_x/usr/bin:/usr/bin").as_deref(), Some("/usr/bin"));
        assert_eq!(f("LD_LIBRARY_PATH", "/tmp/.mount_x/usr/lib"), None);
        assert_eq!(f("GDK_BACKEND", "x11"), None);
        assert_eq!(f("HOME", "/home/d").as_deref(), Some("/home/d"));
    }

    #[test]
    fn a_script_name_cannot_inject_commands() {
        let dir = std::env::temp_dir().join(format!("takeoff-script-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("a b'; touch pwned; '.sh");
        std::fs::write(&script, "echo ran").unwrap();
        let argv = script_argv(&script.to_string_lossy());
        let out = Command::new(&argv[0]).args(&argv[1..]).env("SHELL", "/bin/true").current_dir(&dir).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ran");
        assert!(!dir.join("pwned").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn terminals_are_recognised() {
        assert!(is_terminal_app("/usr/share/applications/org.gnome.Terminal.desktop"));
        assert!(is_terminal_app("/usr/bin/xterm"));
        assert!(!is_terminal_app("/usr/share/applications/firefox.desktop"));
    }

    #[test]
    fn dates_are_real() {
        assert!(today_ymd().as_str() > "2026-01-01");
    }
}
