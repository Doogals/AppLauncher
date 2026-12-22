mod config;
mod launcher;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod linux_windows;
#[cfg(target_os = "linux")]
mod x11;
mod license;
mod machine_id;
mod analytics;
mod apps;
mod capture;
mod browsers;
mod icons;
mod steam;
pub(crate) mod closer;
pub(crate) mod virtual_desktop;
mod debug_log;
mod diagnostics;
mod season;
#[cfg(debug_assertions)]
mod debug_server;

use config::{AppConfig, Group, Item};
use apps::InstalledApp;
use std::collections::HashMap;
use std::sync::Mutex;
use tauri::{Emitter, Manager, State};
use tauri_plugin_updater::UpdaterExt;

pub(crate) struct AppState(Mutex<AppConfig>);

// Transient per-layout-editor session: maps window label → chosen VD GUID.
struct LayoutDesktops(Mutex<HashMap<String, Vec<u8>>>);

#[tauri::command]
fn open_url(url: String) {
    let _ = launcher::open_target(&url);
}

#[tauri::command]
async fn download_and_install_update(app: tauri::AppHandle) -> Result<(), String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    let update = updater.check().await.map_err(|e| e.to_string())?;
    if let Some(update) = update {
        update.download_and_install(|_, _| {}, || {}).await.map_err(|e| e.to_string())?;
        #[cfg(target_os = "linux")]
        linux::RESTARTING.store(true, std::sync::atomic::Ordering::SeqCst);
        app.restart();
    }
    Ok(())
}

// Update this URL after deploying the Cloudflare Worker
const WORKER_URL: &str = "https://app-launcher-proxy.dougbreaultjr.workers.dev";

/// Appended to the autostart command by `register_autostart`, and the only
/// signal that Windows — rather than the user — started this process.
const AUTOSTART_FLAG: &str = "--autostart";

/// True when this process was started by the autostart registration.
///
/// Deliberately NOT inferred from anything ambient (parent process, session
/// age, time since boot) — those are all guesses that would eventually be wrong
/// on someone's machine, and being wrong here means silently launching a dozen
/// applications the user did not ask for.
fn launched_by_autostart() -> bool {
    std::env::args().any(|a| a == AUTOSTART_FLAG)
}

/// True while the Shift key is physically down.
///
/// Same convention Windows itself uses for skipping startup items, and the
/// escape hatch for a startup group that has started misbehaving. Checked once,
/// immediately before the batch runs.
#[cfg(target_os = "windows")]
fn shift_key_held() -> bool {
    extern "system" {
        fn GetAsyncKeyState(v_key: i32) -> i16;
    }
    const VK_SHIFT: i32 = 0x10;
    // The high bit means "currently down"; the low bit only means "pressed at
    // some point since the last call", which would be far too eager here.
    unsafe { (GetAsyncKeyState(VK_SHIFT) as u16 & 0x8000) != 0 }
}

#[cfg(target_os = "linux")]
use x11::shift_held as shift_key_held;

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn shift_key_held() -> bool {
    false
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum LicenseStatus {
    Licensed,
    Revoked,
    Unlicensed,
    Unreachable,
}

#[tauri::command]
fn get_config(state: State<AppState>) -> AppConfig {
    state.0.lock().unwrap().clone()
}

#[tauri::command]
fn save_group(group: Group, state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    let limit = license::group_limit(&config.license_key, &config.license_instance_id);
    if let Some(pos) = config.groups.iter().position(|g| g.id == group.id) {
        // Items can disappear from a group on save (removed via the ✕ button,
        // or replaced) — any app-managed command file they owned would
        // otherwise be orphaned in the scripts dir forever. Diffing against
        // the incoming group (rather than deleting immediately when an item
        // is removed in the UI) means a Remove-then-Cancel never deletes a
        // file that's still referenced by the unchanged saved config.
        let old_paths: Vec<Option<String>> = config.groups[pos].items.iter()
            .flat_map(|i| {
                let mut v = vec![i.command_file_path.clone()];
                v.extend(i.extra_tab_scripts.iter().cloned());
                v
            })
            .collect();
        let new_paths: std::collections::HashSet<String> = group.items.iter()
            .flat_map(|i| {
                let mut v: Vec<String> = vec![];
                if let Some(p) = &i.command_file_path { v.push(p.clone()); }
                for s in &i.extra_tab_scripts { if let Some(p) = s { v.push(p.clone()); } }
                v
            })
            .collect();
        cleanup_orphaned_command_files(&old_paths, &new_paths);
        // Preserve fields that are managed outside the config editor window.
        // The editor only touches name, icon, and items — overwriting the rest
        // with serde defaults would silently clear color, detach state, and
        // the hidden flag (which the free-tier enforcer sets).
        let mut updated = group;
        updated.color       = config.groups[pos].color.clone();
        updated.detached    = config.groups[pos].detached;
        updated.detached_x  = config.groups[pos].detached_x;
        updated.detached_y  = config.groups[pos].detached_y;
        updated.hidden      = config.groups[pos].hidden;
        // Set by set_group_launch_at_startup / the widget context menu, never
        // by the editor's save payload. Omitting it here would clear the flag
        // on every save — the same failure mode that reverted group colours.
        updated.launch_at_startup = config.groups[pos].launch_at_startup;
        // Set by set_group_close_settings, never sent by the editor's save.
        updated.close_hotkey   = config.groups[pos].close_hotkey.clone();
        updated.close_force    = config.groups[pos].close_force;
        updated.close_desktops = config.groups[pos].close_desktops.clone();
        config.groups[pos] = updated;
    } else {
        if config.groups.len() >= limit {
            return Err(format!(
                "Free tier limited to {} group. Upgrade to add more.",
                limit
            ));
        }
        config.groups.push(group);
    }
    config::save_config(&config)?;
    let _ = app.emit("groups-updated", ());
    Ok(())
}

#[tauri::command]
fn delete_group(group_id: String, state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    {
        let mut config = state.0.lock().unwrap();
        if let Some(group) = config.groups.iter().find(|g| g.id == group_id) {
            let paths: Vec<Option<String>> = group.items.iter()
                .flat_map(|i| {
                    let mut v = vec![i.command_file_path.clone()];
                    v.extend(i.extra_tab_scripts.iter().cloned());
                    v
                })
                .collect();
            cleanup_orphaned_command_files(&paths, &std::collections::HashSet::new());
        }
        config.groups.retain(|g| g.id != group_id);
        config::save_config(&config)?;
    }
    // Close the detached window for this group if one is open.
    if let Some(win) = app.get_webview_window(&detached_group_label(&group_id)) {
        let _ = win.destroy();
    }
    register_hotkeys(&app);
    let _ = app.emit("groups-updated", ());
    Ok(())
}

/// Deletes any app-managed (under scripts_dir) command file in `paths` that
/// isn't also present in `keep`. Used when saving a group (some items may
/// have been removed) or deleting one outright (keep is empty). Never
/// touches a file outside the app's own scripts dir — those are files the
/// user linked directly and this app doesn't own.
fn cleanup_orphaned_command_files(paths: &[Option<String>], keep: &std::collections::HashSet<String>) {
    let scripts_dir = config::scripts_dir();
    for path in paths.iter().flatten() {
        if keep.contains(path) {
            continue;
        }
        let target = std::path::Path::new(path);
        if target.starts_with(&scripts_dir) {
            let _ = std::fs::remove_file(target);
        }
    }
}

pub(crate) fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

#[tauri::command]
async fn launch_group(group_id: String, app: tauri::AppHandle) -> Result<(), String> {
    // Clone config while holding the lock, then release before any await.
    let config = app.state::<AppState>().0.lock().unwrap().clone();

    // Show a centered overlay while the group is launching.
    let label = config.groups.iter()
        .find(|g| g.id == group_id)
        .map(|g| format!("{} {}", g.icon, g.name))
        .unwrap_or_else(|| "Apps".to_string());
    let url = format!("launch-overlay.html?label={}", percent_encode(&label));
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(old) = app2.get_webview_window("launch-overlay") {
            let _ = old.close();
        }
        let _built = tauri::WebviewWindowBuilder::new(
            &app2,
            "launch-overlay",
            tauri::WebviewUrl::App(url.into()),
        )
        .title("")
        .inner_size(320.0, 112.0)
        .center()
        .decorations(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .build();
        #[cfg(target_os = "linux")]
        if let Ok(w) = _built { fix_size(&w, 320.0, 112.0); }
    });

    // Run the blocking launch on a thread-pool thread so the main thread
    // stays free to paint the overlay and process the message pump.
    let app_for_launch = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        launcher::launch_group_with_handle(&group_id, &config, app_for_launch)
    }).await.map_err(|e| e.to_string())?;

    // Dismiss overlay.
    let app3 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(w) = app3.get_webview_window("launch-overlay") {
            let _ = w.close();
        }
    });

    result
}

/// Opens (or focuses) the App Settings window. Used by the widget menu and
/// the debug server.
pub(crate) fn open_settings_window(app2: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
                        if let Some(existing) = app2.get_webview_window("config") {
                            let _ = existing.set_focus();
                        } else {
                            let _ = tauri::WebviewWindowBuilder::new(
                                &app2,
                                "config",
                                tauri::WebviewUrl::App("config.html?tab=settings".into()),
                            )
                            .title("App Settings")
                            // Same 2x width / 1.25x height as the group editor —
                            // it is the same config.html, so a different width
                            // would be undone by fitWindow() on first render.
                            .inner_size(840.0, 575.0)
                            .disable_drag_drop_handler()   // see open_config_window_inner
                            .center()
                            .decorations(true)
                            .resizable(false)
                            // Same reasoning as open_config_window_inner: this
                            // is the same config.html and would otherwise sit
                            // above whatever the user clicks next.
                            .always_on_top(false)
                            .focused(true)
                            .build();
                        }
    });
}

#[tauri::command]
fn abort_launch() {
    launcher::request_abort();
}

// ── Close All / Close Group ──────────────────────────────────────────────────

/// Ignores a second hotkey press while a close is still running; two closes at
/// once would only fight over the same windows and the same popup.
static CLOSING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Runs Close All (`group_id` None) or Close Group with the saved settings,
/// showing the "Closing" popup while it works. Shared by the commands, the
/// hotkeys and the right-click menus.
pub(crate) async fn run_close(app: tauri::AppHandle, group_id: Option<String>) -> Result<usize, String> {
    use std::sync::atomic::Ordering;
    if CLOSING.swap(true, Ordering::SeqCst) { return Ok(0); }

    let config = app.state::<AppState>().0.lock().unwrap().clone();
    let (label, group, opts) = match &group_id {
        None => (
            String::new(),
            None,
            closer::CloseOptions { force: config.close_all_force, desktops: config.close_all_desktops.clone() },
        ),
        Some(id) => match config.groups.iter().find(|g| &g.id == id) {
            Some(g) => (
                format!("{} {}", g.icon, g.name),
                Some(g.clone()),
                closer::CloseOptions { force: g.close_force, desktops: g.close_desktops.clone() },
            ),
            None => {
                CLOSING.store(false, Ordering::SeqCst);
                return Err("That group no longer exists.".into());
            }
        },
    };

    let url = format!("launch-overlay.html?mode=close&label={}", percent_encode(&label));
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(old) = app2.get_webview_window("close-overlay") { let _ = old.close(); }
        let _built = tauri::WebviewWindowBuilder::new(&app2, "close-overlay", tauri::WebviewUrl::App(url.into()))
            .title("")
            .inner_size(320.0, 84.0)
            .center()
            .decorations(false)
            .resizable(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .focused(false)
            .build();
        #[cfg(target_os = "linux")]
        if let Ok(w) = _built { fix_size(&w, 320.0, 84.0); }
    });

    let browser = app.state::<AppState>().0.lock().unwrap().preferred_browser.clone();
    let result = tauri::async_runtime::spawn_blocking(move || match group {
        Some(g) => closer::close_group(&g, &opts, browser.as_deref()),
        None => closer::close_all(&opts),
    }).await.map_err(|e| e.to_string());

    let app3 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(w) = app3.get_webview_window("close-overlay") { let _ = w.close(); }
    });
    CLOSING.store(false, Ordering::SeqCst);
    result
}

/// Groups whose items are all open, as last seen by `watch_open_groups`.
static OPEN_GROUPS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// For a window that has just (re)drawn; changes arrive as "open-groups-changed".
#[tauri::command]
fn is_holiday_season() -> bool {
    season::is_holiday_season()
}

#[tauri::command]
fn get_open_groups() -> Vec<String> {
    OPEN_GROUPS.lock().unwrap().clone()
}

/// Keeps the group buttons in step with what is open: once a second, works out
/// which groups are fully open and tells the widget when that changes.
fn watch_open_groups(app: tauri::AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        // Mid-launch or mid-close the answer is about to change; see LAUNCHING.
        if launcher::is_launching() || CLOSING.load(std::sync::atomic::Ordering::SeqCst) { continue; }
        let (groups, browser) = {
            let state = app.state::<AppState>();
            let cfg = state.0.lock().unwrap_or_else(|e| e.into_inner());
            let groups: Vec<config::Group> = cfg.groups.iter().filter(|g| !g.hidden).cloned().collect();
            (groups, cfg.preferred_browser.clone())
        };
        let open = closer::open_groups(&groups, browser.as_deref());
        // A launch may have started while the windows were being read.
        if launcher::is_launching() { continue; }
        let changed = {
            let mut last = OPEN_GROUPS.lock().unwrap();
            let changed = *last != open;
            if changed { *last = open.clone(); }
            changed
        };
        if changed { let _ = app.emit("open-groups-changed", open); }
    });
}

#[tauri::command]
async fn close_all_apps(app: tauri::AppHandle) -> Result<usize, String> {
    run_close(app, None).await
}

#[tauri::command]
async fn close_group_apps(group_id: String, app: tauri::AppHandle) -> Result<usize, String> {
    run_close(app, Some(group_id)).await
}

#[tauri::command]
fn set_close_all_settings(
    hotkey: Option<String>,
    force: bool,
    desktops: Vec<Vec<u8>>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let hotkey = hotkey.map(|h| h.trim().to_string()).filter(|h| !h.is_empty());
    let key = hotkey.clone().unwrap_or_default();
    update_hotkey_setting(&app, &key, HotkeyOwner::CloseAll, move |c| {
        c.close_all_hotkey = hotkey.clone();
        c.close_all_force = force;
        c.close_all_desktops = desktops.clone();
    })
}

#[tauri::command]
fn set_group_close_settings(
    group_id: String,
    hotkey: Option<String>,
    force: bool,
    desktops: Vec<Vec<u8>>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let hotkey = hotkey.map(|h| h.trim().to_string()).filter(|h| !h.is_empty());
    let key = hotkey.clone().unwrap_or_default();
    let exists = app.state::<AppState>().0.lock().unwrap().groups.iter().any(|g| g.id == group_id);
    if !exists {
        return Err("Save the group first.".into());
    }
    let owner = HotkeyOwner::Group(group_id.clone());
    update_hotkey_setting(&app, &key, owner, move |c| {
        if let Some(g) = c.groups.iter_mut().find(|g| g.id == group_id) {
            g.close_hotkey = hotkey.clone();
            g.close_force = force;
            g.close_desktops = desktops.clone();
        }
    })
}

#[derive(PartialEq)]
enum HotkeyOwner { ShowHide, CloseAll, Group(String) }

/// "Ctrl + Alt+X" and "ctrl+alt+x" are the same key.
fn same_hotkey(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.to_ascii_lowercase().replace(' ', "");
    !a.trim().is_empty() && norm(a) == norm(b)
}

/// Who already uses `key` in TakeOff, other than `owner`.
fn hotkey_used_by(config: &AppConfig, key: &str, owner: &HotkeyOwner) -> Option<String> {
    if *owner != HotkeyOwner::ShowHide && same_hotkey(&config.hotkey, key) {
        return Some("Show/Hide TakeOff".into());
    }
    if *owner != HotkeyOwner::CloseAll && config.close_all_hotkey.as_deref().map_or(false, |k| same_hotkey(k, key)) {
        return Some("Close All".into());
    }
    config.groups.iter()
        .filter(|g| *owner != HotkeyOwner::Group(g.id.clone()))
        .find(|g| g.close_hotkey.as_deref().map_or(false, |k| same_hotkey(k, key)))
        .map(|g| format!("Close Group \"{}\"", g.name))
}

/// Saves a hotkey-related setting and re-registers every hotkey. If the new
/// key is taken (inside TakeOff, or by another program) nothing is saved.
fn update_hotkey_setting(
    app: &tauri::AppHandle,
    key: &str,
    owner: HotkeyOwner,
    apply: impl Fn(&mut AppConfig),
) -> Result<(), String> {
    let state = app.state::<AppState>();
    let previous = state.0.lock().unwrap().clone();
    if let Some(user) = hotkey_used_by(&previous, key, &owner) {
        return Err(format!("{} is already used by {}.", key, user));
    }
    let mut config = previous.clone();
    apply(&mut config);
    *state.0.lock().unwrap() = config.clone();

    let failed = register_hotkeys(app);
    if !key.is_empty() && failed.iter().any(|f| same_hotkey(f, key)) {
        *state.0.lock().unwrap() = previous;
        register_hotkeys(app);
        return Err(format!("{} couldn't be registered. Another program is probably using it.", key));
    }
    config::save_config(&config)
}

fn toggle_widget(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("widget") {
        if window.is_visible().unwrap_or(false) {
            let _ = window.hide();
        } else {
            let _ = window.show();
            let _ = window.set_focus();
        }
    }
}

/// (Re)registers every global hotkey from the current config: show/hide,
/// Close All, and each visible group's Close Group key. Returns the keys that
/// failed to register. Called at startup and after any change that could
/// affect them (hotkey settings, deleting a group).
pub(crate) fn register_hotkeys(app: &tauri::AppHandle) -> Vec<String> {
    use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    let config = app.state::<AppState>().0.lock().unwrap().clone();
    let mut failed = Vec::new();

    let h = app.clone();
    if let Err(e) = gs.on_shortcut(config.hotkey.as_str(), move |_a, _s, ev| {
        if ev.state == ShortcutState::Pressed { toggle_widget(&h); }
    }) {
        eprintln!("[hotkey] Failed to register {}: {}", config.hotkey, e);
        failed.push(config.hotkey.clone());
    }

    let mut close_keys: Vec<(String, Option<String>)> = Vec::new();
    if let Some(k) = &config.close_all_hotkey { close_keys.push((k.clone(), None)); }
    for g in config.groups.iter().filter(|g| !g.hidden) {
        if let Some(k) = &g.close_hotkey { close_keys.push((k.clone(), Some(g.id.clone()))); }
    }
    for (key, group_id) in close_keys {
        let h = app.clone();
        if let Err(e) = gs.on_shortcut(key.as_str(), move |_a, _s, ev| {
            if ev.state == ShortcutState::Pressed {
                let (h, g) = (h.clone(), group_id.clone());
                tauri::async_runtime::spawn(async move { let _ = run_close(h, g).await; });
            }
        }) {
            eprintln!("[hotkey] Failed to register {}: {}", key, e);
            failed.push(key);
        }
    }
    failed
}

#[tauri::command]
fn set_preferred_browser(path: String, state: State<AppState>) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    config.preferred_browser = Some(path);
    config::save_config(&config)
}

#[tauri::command]
fn activate_license(key: String, state: State<AppState>) -> Result<(), String> {
    let machine_name = machine_id::computer_name()
        .unwrap_or_else(|| "Unknown PC".to_string());
    // The activation label carries a machine fingerprint, not just the computer
    // name. The Worker reclaims a stale activation by matching this label, and
    // computer names are not unique — without the fingerprint two machines
    // sharing a name would repeatedly deactivate each other. See machine_id.
    let instance_name = machine_id::activation_label();

    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;

    let res = client
        .post(format!("{}/activate", WORKER_URL))
        .json(&serde_json::json!({
            "license_key": key,
            "instance_name": instance_name,
        }))
        .send()
        .map_err(|e| format!("Network error: {}", e))?;

    if !res.status().is_success() {
        let body: serde_json::Value = res.json().map_err(|e| e.to_string())?;
        return Err(body["error"].as_str().unwrap_or("Activation failed").to_string());
    }

    let body: serde_json::Value = res.json().map_err(|e| e.to_string())?;
    let instance_id = body["instance_id"]
        .as_str()
        .ok_or("Invalid response from server")?
        .to_string();

    let mut config = state.0.lock().unwrap();
    config.license_key = Some(key);
    config.license_instance_id = Some(instance_id);
    config.license_machine_name = Some(machine_name);
    config::save_config(&config)
}

#[tauri::command]
fn deactivate_license(state: State<AppState>) -> Result<(), String> {
    let (key, instance_id) = {
        let config = state.0.lock().unwrap();
        (config.license_key.clone(), config.license_instance_id.clone())
    };
    let (key, instance_id) = match (key, instance_id) {
        (Some(k), Some(i)) => (k, i),
        _ => return Err("No active license to deactivate.".to_string()),
    };

    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;

    let res = client
        .post(format!("{}/deactivate", WORKER_URL))
        .json(&serde_json::json!({
            "license_key": key,
            "instance_id": instance_id,
        }))
        .send()
        .map_err(|e| format!("Network error: {}", e))?;

    if !res.status().is_success() {
        let body: serde_json::Value = res.json().map_err(|e| e.to_string())?;
        return Err(body["error"].as_str().unwrap_or("Deactivation failed").to_string());
    }

    let mut config = state.0.lock().unwrap();
    config.license_key = None;
    config.license_instance_id = None;
    config.license_machine_name = None;
    config::save_config(&config)
}

/// Called by the frontend after deactivation when the user has more than one
/// group. Hides every group except `keep_group_id`. Hidden groups are
/// preserved in config so they can be restored when the license is re-activated.
#[tauri::command]
fn apply_free_tier_groups(keep_group_id: String, state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    for group in config.groups.iter_mut() {
        group.hidden = group.id != keep_group_id;
    }
    config::save_config(&config)?;
    let _ = app.emit("groups-updated", ());
    Ok(())
}

/// Clears the license from config without calling the server. Used when remote
/// revocation is detected — the server already knows; no API call is needed.
#[tauri::command]
fn clear_license_local(state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    config.license_key = None;
    config.license_instance_id = None;
    config.license_machine_name = None;
    config::save_config(&config)?;
    let _ = app.emit("license-cleared", ());
    Ok(())
}

/// Returns the visible groups if the user is unlicensed and has more than one
/// visible group — meaning the free-tier limit needs to be enforced. Returns
/// `null` when no enforcement is needed (licensed, or already ≤1 visible group).
/// Returns the visible groups if the user is unlicensed and has more than one
/// visible group. Returns `null` when no enforcement is needed.
#[tauri::command]
fn get_free_tier_enforcement(state: State<AppState>) -> Option<Vec<serde_json::Value>> {
    let config = state.0.lock().unwrap();
    if license::is_licensed(&config.license_key, &config.license_instance_id) {
        return None;
    }
    let visible: Vec<serde_json::Value> = config.groups.iter()
        .filter(|g| !g.hidden)
        .map(|g| serde_json::json!({ "id": g.id, "name": g.name, "icon": g.icon }))
        .collect();
    if visible.len() > 1 { Some(visible) } else { None }
}

/// Opens the "Add an item" type picker. `target` is a human-readable
/// description of where the item will go (e.g. "Desktop 2"), shown as a
/// subtitle so the choice made in the config window stays visible here.
///
/// A separate window rather than an inline menu: the config window rebuilds its
/// item list on every render, so an inline menu parented into that list was
/// being destroyed the moment anything re-rendered.
#[tauri::command]
fn open_add_item_window(app: tauri::AppHandle, target: Option<String>) {
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Some(existing) = app2.get_webview_window("add-item") {
            let _ = existing.set_focus();
            return;
        }
        let url = match &target {
            Some(t) => format!("add-item.html?target={}", percent_encode(t)),
            None => "add-item.html".to_string(),
        };
        if let Ok(win) = tauri::WebviewWindowBuilder::new(
            &app2,
            "add-item",
            tauri::WebviewUrl::App(url.into()),
        )
        .title("Add Item")
        .inner_size(340.0, 430.0)
        .resizable(false)
        .decorations(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .build()
        {
            center_on_widget_monitor(&app2, &win, 340.0, 430.0);
        }
    });
}

/// Which What's New entry, if any, this launch should show.
///
/// Returns the key into `whats-new.json`: `"welcome"` for a first run, the
/// version string after an update, `None` when nothing has changed.
///
/// Called for its SIDE EFFECT as well as its answer — it records the running
/// version, so the window appears exactly once per version no matter how many
/// times the app is started.
fn whats_new_entry_for_launch(state: &AppState) -> Option<String> {
    let current = env!("CARGO_PKG_VERSION").to_string();

    let mut config = state.0.lock().unwrap();
    let previous = config.last_seen_version.clone();

    if previous.as_deref() == Some(current.as_str()) {
        return None;
    }

    // No stored version means one of two things, and they need opposite
    // treatment: a genuinely new install, or an upgrade from a build that
    // predates this field (0.6.4 and earlier — i.e. every existing user, once).
    //
    // Having no groups is what separates them. A first-run config has none;
    // anyone who has actually used TakeOff has at least one, since the free
    // tier still allows a single group. Someone who deleted all their groups
    // gets a welcome screen, which is a harmless way to be wrong.
    let looks_like_first_run = config.groups.is_empty();

    config.last_seen_version = Some(current.clone());
    // Recorded before the window is shown, deliberately. If saving failed and
    // we showed it anyway, it would reappear on every single launch — far more
    // annoying than missing it once.
    if let Err(e) = config::save_config(&config) {
        crate::debug_log::write_debug_log(&format!(
            "WHATS NEW: could not record version ({}), skipping to avoid a loop", e
        ));
        return None;
    }

    match previous {
        None if looks_like_first_run => Some("welcome".to_string()),
        _ => Some(current),
    }
}

/// Shows the What's New window for `entry` (a key in `whats-new.json`).
///
/// Normally reached after `app.restart()` from the in-app updater, where the
/// desktop is quiet — so it is NOT pinned on top. The exception is a manual MSI
/// install followed by a reboot: that launch carries `--autostart`, startup
/// groups may be about to open a dozen windows, and an unpinned notice would be
/// buried before it was ever read.
fn open_whats_new_window(app: tauri::AppHandle, entry: String) {
    const W: f64 = 560.0;
    const H: f64 = 520.0;

    tauri::async_runtime::spawn(async move {
        if let Some(existing) = app.get_webview_window("whats-new") {
            let _ = existing.set_focus();
            return;
        }
        let url = format!("whats-new.html?entry={}", percent_encode(&entry));
        if let Ok(win) = tauri::WebviewWindowBuilder::new(
            &app,
            "whats-new",
            tauri::WebviewUrl::App(url.into()),
        )
        .title("What's New in TakeOff")
        .inner_size(W, H)
        .min_inner_size(440.0, 360.0)
        .resizable(true)
        .decorations(true)
        .always_on_top(launched_by_autostart())
        .focused(true)
        .build()
        {
            center_on_widget_monitor(&app, &win, W, H);
            let _ = win.set_focus();
        }
    });
}

/// Scans every open window and returns what could become group items.
///
/// Read-only — nothing is written until the user confirms in the capture
/// preview and then saves the group.
#[tauri::command]
async fn capture_current_windows() -> Vec<capture::CapturedWindow> {
    // Enumerating windows and opening a process handle each is enough Win32
    // work to be worth keeping off the UI thread.
    tauri::async_runtime::spawn_blocking(capture::capture_open_windows)
        .await
        .unwrap_or_default()
}

/// Opens the capture preview. Its own window, following add-item: the config
/// window rebuilds its item list constantly, so anything parented into that
/// list gets destroyed on the next render.
#[tauri::command]
fn open_capture_window(app: tauri::AppHandle) {
    const W: f64 = 560.0;
    const H: f64 = 560.0;
    tauri::async_runtime::spawn(async move {
        if let Some(existing) = app.get_webview_window("capture") {
            let _ = existing.set_focus();
            return;
        }
        if let Ok(win) = tauri::WebviewWindowBuilder::new(
            &app,
            "capture",
            tauri::WebviewUrl::App("capture.html".into()),
        )
        .title("Capture Current Windows")
        .inner_size(W, H)
        .min_inner_size(440.0, 380.0)
        .resizable(true)
        .decorations(true)
        // On top of the group editor, which is not on top of anything since
        // 0.6.4 — without this the preview can end up behind its own parent.
        .always_on_top(true)
        .skip_taskbar(true)
        .build()
        {
            center_on_widget_monitor(&app, &win, W, H);
            let _ = win.set_focus();
        }
    });
}

#[tauri::command]
fn get_analytics_enabled(state: State<AppState>) -> bool {
    state.0.lock().unwrap().analytics_enabled
}

/// Takes effect immediately — no "next launch" caveat. The weekly check reads
/// this flag at send time, so switching it off mid-session genuinely stops it.
#[tauri::command]
fn set_analytics_enabled(
    enabled: bool,
    state: State<AppState>,
) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    config.analytics_enabled = enabled;
    config::save_config(&config)
}

/// What a window shows for the instant before its page has drawn. Must match
/// --bg in theme.css, or opening a window flashes the other mode.
fn window_background(app: &tauri::AppHandle) -> tauri::webview::Color {
    if app.state::<AppState>().0.lock().unwrap().dark_mode {
        tauri::webview::Color(0x09, 0x0c, 0x14, 255)
    } else {
        tauri::webview::Color(0xe2, 0xe4, 0xe7, 255)
    }
}

/// Puts light / dark mode into effect: native title bars and menus here, page
/// colors in each window's theme.js via the event.
fn apply_dark_mode(app: &tauri::AppHandle, dark: bool) {
    app.set_theme(Some(if dark { tauri::Theme::Dark } else { tauri::Theme::Light }));
    let _ = app.emit("theme-changed", dark);
}

#[tauri::command]
fn get_dark_mode(state: State<AppState>) -> bool {
    state.0.lock().unwrap().dark_mode
}

#[tauri::command]
fn set_dark_mode(enabled: bool, state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut config = state.0.lock().unwrap().clone();
    config.dark_mode = enabled;
    config::save_config(&config)?;
    *state.0.lock().unwrap() = config;
    apply_dark_mode(&app, enabled);
    Ok(())
}

/// The exact payload this install would send, for the "See exactly what's sent"
/// window.
///
/// Built by the same `build_payload` the real ping uses — if it ever showed
/// something assembled separately, it would be a promise rather than a fact.
#[tauri::command]
fn get_analytics_preview(state: State<AppState>) -> Result<String, String> {
    let config = state.0.lock().unwrap();
    let install_id = config
        .analytics_id
        .clone()
        // Not yet minted (no ping sent). Shown as a placeholder rather than
        // generating one here, since previewing shouldn't have side effects.
        .unwrap_or_else(|| "(generated on first send)".to_string());
    let payload = analytics::build_payload(
        &config,
        &install_id,
        env!("CARGO_PKG_VERSION"),
        &analytics::os_version(),
    );
    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
}

/// Reopens the current version's notes on demand, from the version number in
/// Settings.
///
/// Bypasses `whats_new_entry_for_launch` entirely: that function is about
/// showing the notes exactly once and it rewrites `last_seen_version` as a side
/// effect. Asking to see them again should neither be rationed nor change
/// anything on disk.
#[tauri::command]
fn show_whats_new(app: tauri::AppHandle) {
    open_whats_new_window(app, env!("CARGO_PKG_VERSION").to_string());
}

/// Opens a small centered window where the user picks which group to keep
/// when the free-tier limit needs to be enforced. No-ops if the window is
/// already open.
#[tauri::command]
fn open_group_picker_window(app: tauri::AppHandle) {
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Some(existing) = app2.get_webview_window("group-picker") {
            let _ = existing.set_focus();
            return;
        }
        if let Ok(win) = tauri::WebviewWindowBuilder::new(
            &app2,
            "group-picker",
            tauri::WebviewUrl::App("group-picker.html".into()),
        )
        .title("Choose Your Group")
        .inner_size(360.0, 290.0)
        .resizable(false)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .build()
        {
            center_on_widget_monitor(&app2, &win, 360.0, 290.0);
        }
    });
}

/// Unhides all groups. Called automatically when a license is activated so
/// groups hidden by the free-tier limit are all restored at once.
#[tauri::command]
fn unhide_all_groups(state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    for group in config.groups.iter_mut() {
        group.hidden = false;
    }
    config::save_config(&config)?;
    let _ = app.emit("groups-updated", ());
    Ok(())
}

#[tauri::command]
fn check_license_status(state: State<AppState>) -> LicenseStatus {
    let (key, instance_id) = {
        let config = state.0.lock().unwrap();
        (config.license_key.clone(), config.license_instance_id.clone())
    };
    let (key, instance_id) = match (key, instance_id) {
        (Some(k), Some(i)) => (k, i),
        _ => return LicenseStatus::Unlicensed,
    };

    let client = match reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
    {
        Ok(c) => c,
        Err(_) => return LicenseStatus::Unreachable,
    };

    let res = match client
        .post(format!("{}/validate", WORKER_URL))
        .json(&serde_json::json!({
            "license_key": key,
            "instance_id": instance_id,
        }))
        .send()
    {
        Ok(r) => r,
        Err(_) => return LicenseStatus::Unreachable,
    };

    let body: serde_json::Value = match res.json() {
        Ok(b) => b,
        Err(_) => return LicenseStatus::Unreachable,
    };

    if body["valid"].as_bool() == Some(true) {
        LicenseStatus::Licensed
    } else {
        LicenseStatus::Revoked
    }
}

#[tauri::command]
fn reorder_items(group_id: String, items: Vec<Item>, state: State<AppState>) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    if let Some(group) = config.groups.iter_mut().find(|g| g.id == group_id) {
        group.items = items;
    }
    config::save_config(&config)
}

#[tauri::command]
fn save_widget_position(x: i32, y: i32, state: State<AppState>) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    config.widget_x = Some(x);
    config.widget_y = Some(y);
    config::save_config(&config)
}

/// Checks whether the widget is currently visible on any connected monitor.
/// If it's off-screen (e.g. a display was disconnected while the app was
/// running), it moves the widget to a safe position on the primary monitor
/// and saves the new position to config.
#[tauri::command]
fn ensure_widget_on_screen(app: tauri::AppHandle, state: State<AppState>) {
    let Some(widget) = app.get_webview_window("widget") else { return };
    let Ok(pos) = widget.outer_position() else { return };
    let monitors = app.available_monitors().unwrap_or_default();
    if monitors.is_empty() { return; }
    let on_screen = monitors.iter().any(|m| {
        let p = m.position();
        let s = m.size();
        pos.x >= p.x && pos.x < p.x + s.width as i32
            && pos.y >= p.y && pos.y < p.y + s.height as i32
    });
    if on_screen { return; }
    // Off-screen — move to primary monitor (0,0) or first available monitor
    let safe = monitors
        .iter()
        .find(|m| m.position().x == 0 && m.position().y == 0)
        .or_else(|| monitors.first())
        .map(|m| tauri::PhysicalPosition::new(m.position().x + 100, m.position().y + 50));
    let Some(safe_pos) = safe else { return };
    let _ = widget.set_position(safe_pos);
    // Persist so next launch also starts on-screen
    let mut config = state.0.lock().unwrap().clone();
    config.widget_x = Some(safe_pos.x);
    config.widget_y = Some(safe_pos.y);
    let _ = config::save_config(&config);
    *state.0.lock().unwrap() = config;
}


#[tauri::command]
fn save_widget_color(color: String, state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    config.widget_color = Some(color.clone());
    config::save_config(&config)?;
    let _ = app.emit("widget-color-changed", &color);
    Ok(())
}

/// Sets (or clears, if `color` is empty) a single group's custom button
/// color. Emits the same "groups-updated" event save_group/delete_group use
/// so the widget re-renders immediately.
#[tauri::command]
fn save_group_color(group_id: String, color: String, state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    let Some(group) = config.groups.iter_mut().find(|g| g.id == group_id) else {
        return Err("Group not found".to_string());
    };
    group.color = if color.is_empty() { None } else { Some(color) };
    config::save_config(&config)?;
    let _ = app.emit("groups-updated", ());
    Ok(())
}

/// Toggles whether a group launches when Windows starts TakeOff.
///
/// The license check is here as well as in the UI on purpose. Turning the flag
/// OFF is always allowed, even unlicensed — a user whose license lapsed must be
/// able to clear a flag they can no longer see the toggle for.
#[tauri::command]
fn set_group_launch_at_startup(
    group_id: String,
    enabled: bool,
    state: State<AppState>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();

    if enabled
        && !license::startup_groups_allowed(&config.license_key, &config.license_instance_id)
    {
        return Err("Launching groups at startup requires a license.".to_string());
    }

    let Some(group) = config.groups.iter_mut().find(|g| g.id == group_id) else {
        return Err("Group not found".to_string());
    };
    group.launch_at_startup = enabled;
    config::save_config(&config)?;
    let _ = app.emit("groups-updated", ());
    Ok(())
}

/// Groups that will launch at startup, in widget order — for the Settings
/// summary, which is the only view that answers "what happens when I boot?".
#[derive(serde::Serialize)]
struct StartupGroupInfo {
    id: String,
    name: String,
    icon: String,
    item_count: usize,
}

#[tauri::command]
fn get_startup_groups(state: State<AppState>) -> Vec<StartupGroupInfo> {
    let config = state.0.lock().unwrap();
    config
        .groups
        .iter()
        .filter(|g| g.launch_at_startup && !g.hidden)
        .map(|g| StartupGroupInfo {
            id: g.id.clone(),
            name: g.name.clone(),
            icon: g.icon.clone(),
            item_count: g.items.len(),
        })
        .collect()
}

#[tauri::command]
fn save_add_btn_color(color: String, state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    config.add_btn_color = if color.is_empty() { None } else { Some(color.clone()) };
    config::save_config(&config)?;
    let _ = app.emit("add-btn-color-changed", &color);
    Ok(())
}

#[derive(serde::Serialize)]
struct MonitorInfo {
    index: u32,
    name: String,
    width: i32,
    height: i32,
    x: i32,
    y: i32,
    is_primary: bool,
}

/// Same order and numbering as linux::monitors, which placement relies on.
#[cfg(target_os = "linux")]
#[tauri::command]
fn get_monitors(app: tauri::AppHandle) -> Vec<MonitorInfo> {
    let primary = app.primary_monitor().ok().flatten().map(|m| *m.position());
    app.available_monitors().unwrap_or_default().iter().enumerate().map(|(i, m)| MonitorInfo {
        index: i as u32,
        name: format!("Display {}", i + 1),
        width: m.size().width as i32,
        height: m.size().height as i32,
        x: m.position().x,
        y: m.position().y,
        is_primary: primary == Some(*m.position()),
    }).collect()
}

#[cfg(not(target_os = "linux"))]
#[tauri::command]
fn get_monitors() -> Vec<MonitorInfo> {
    #[cfg(target_os = "windows")]
    {
        use std::sync::Mutex;
        extern "system" {
            fn EnumDisplayMonitors(
                hdc: *mut std::ffi::c_void,
                clip: *const std::ffi::c_void,
                callback: unsafe extern "system" fn(*mut std::ffi::c_void, *mut std::ffi::c_void, *mut [i32; 4], isize) -> i32,
                data: isize,
            ) -> i32;
        }
        static MONITORS: Mutex<Vec<MonitorInfo>> = Mutex::new(Vec::new());
        {
            let mut m = MONITORS.lock().unwrap();
            m.clear();
        }
        unsafe extern "system" fn monitor_cb(
            _hmon: *mut std::ffi::c_void,
            _hdc: *mut std::ffi::c_void,
            rect: *mut [i32; 4],
            data: isize,
        ) -> i32 {
            let monitors = &*(data as *const Mutex<Vec<MonitorInfo>>);
            let mut m = monitors.lock().unwrap();
            let r = &*rect;
            let index = m.len() as u32;
            m.push(MonitorInfo {
                index,
                name: format!("Display {}", index + 1),
                width: r[2] - r[0],
                height: r[3] - r[1],
                x: r[0],
                y: r[1],
                is_primary: r[0] == 0 && r[1] == 0,
            });
            1
        }
        let monitors_ref = &MONITORS as *const _ as isize;
        unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), monitor_cb, monitors_ref); }
        MONITORS.lock().unwrap().drain(..).collect()
    }
    #[cfg(not(target_os = "windows"))]
    vec![MonitorInfo { index: 0, name: "Display 1".to_string(), width: 1920, height: 1080, x: 0, y: 0, is_primary: true }]
}

#[tauri::command]
fn export_config(state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    use tauri_plugin_dialog::DialogExt;
    let json = {
        let config = state.0.lock().unwrap();
        serde_json::to_string_pretty(&*config).map_err(|e| e.to_string())?
    };
    if let Some(path) = app.dialog().file().add_filter("JSON", &["json"]).blocking_save_file() {
        let path_buf = path.into_path().map_err(|e| e.to_string())?;
        std::fs::write(path_buf, json).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn import_config(state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    use tauri_plugin_dialog::DialogExt;
    if let Some(path) = app.dialog().file().add_filter("JSON", &["json"]).blocking_pick_file() {
        let path_buf = path.into_path().map_err(|e| e.to_string())?;
        let json = std::fs::read_to_string(path_buf).map_err(|e| e.to_string())?;
        let new_config: config::AppConfig = serde_json::from_str(&json).map_err(|e| e.to_string())?;
        let mut config = state.0.lock().unwrap();
        *config = new_config;
        config::save_config(&config)?;
        let dark = config.dark_mode;
        drop(config);
        apply_dark_mode(&app, dark);
    }
    Ok(())
}


// ── "Edit Command Line" (terminal items: cmd.exe / powershell.exe / pwsh.exe) ──
//
// Item::command_file_path always ends up pointing at a directly-launchable
// .bat/.ps1 once these are done — "Create" generates one and hands it to the
// user's own editor; "Link" either points straight at an existing matching
// script (live — edits to it are picked up at the next launch automatically)
// or, for any other file type, imports its content into a new app-managed
// copy once. Nothing here re-reads or rewrites anything at launch time.

// Windows' default "open" action for a .bat/.cmd/.ps1 file is to RUN it (in
// a console window), not edit it — open::that() follows that association,
// which is why Create/Edit were launching a console instead of a text
// editor. Opening notepad.exe directly, with the path as an argument,
// sidesteps the file association entirely and always edits.
fn open_in_notepad(path: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    return launcher::open_target(path);
    #[cfg(not(target_os = "linux"))]
    {
    std::process::Command::new("notepad.exe")
        .arg(path)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
    }
}

// Filenames must be valid on Windows and not collide with another item's
// generated script in the shared scripts dir (e.g. two items both named
// "Command Prompt") — strips characters Windows forbids in filenames, then
// appends " (2)", " (3)", etc. only if the plain name is already taken.
fn sanitized_unique_script_path(dir: &std::path::Path, label: &str, ext: &str) -> std::path::PathBuf {
    let cleaned: String = label
        .chars()
        .map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c })
        .collect();
    let base = cleaned.trim().trim_end_matches('.').to_string();
    let base = if base.is_empty() { "Command".to_string() } else { base };
    // Windows reserves these names outright (any extension) — e.g. an item
    // literally named "con" would otherwise silently fail to create its
    // script file. Vanishingly unlikely in practice, but cheap to guard.
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL",
        "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let base = if RESERVED.contains(&base.to_uppercase().as_str()) {
        format!("{}_", base)
    } else {
        base
    };

    let mut path = dir.join(format!("{}.{}", base, ext));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{} ({}).{}", base, n, ext));
        n += 1;
    }
    path
}

#[tauri::command]
fn create_command_file(shell_path: String, label: String) -> Result<String, String> {
    let shell = launcher::terminal_shell_kind(&shell_path)
        .ok_or_else(|| "Not a recognized terminal shell".to_string())?;
    let dir = config::scripts_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = sanitized_unique_script_path(&dir, &label, shell.script_extension());
    let header = match shell {
        launcher::TerminalShell::Cmd =>
            // @echo off must be the very first line. Without it, cmd echoes
            // every line (including these rem comments) prefixed with the
            // current prompt before running it — this suppresses that
            // entirely, for comments and real commands alike, leaving just
            // their actual output. PowerShell has no equivalent issue (it
            // never echoes the lines it executes), so this is cmd-only.
            "@echo off\r\n\
             rem ================================================================\r\n\
             rem  COMMENT BLOCK -- lines starting with \"rem\" are ignored. They\r\n\
             rem  are notes, not commands, and will not run.\r\n\
             rem\r\n\
             rem  Write the commands you want to run BELOW this block, with ONE\r\n\
             rem  COMMAND PER LINE.\r\n\
             rem\r\n\
             rem  IMPORTANT: Save this file (Ctrl+S) before closing Notepad, or\r\n\
             rem  your changes will NOT be used the next time this item launches.\r\n\
             rem ================================================================\r\n\r\n",
        launcher::TerminalShell::PowerShell =>
            "# ================================================================\r\n\
             #  COMMENT BLOCK -- lines starting with \"#\" are ignored. They are\r\n\
             #  notes, not commands, and will not run.\r\n\
             #\r\n\
             #  Write the commands you want to run BELOW this block, with ONE\r\n\
             #  COMMAND PER LINE.\r\n\
             #\r\n\
             #  IMPORTANT: Save this file (Ctrl+S) before closing Notepad, or\r\n\
             #  your changes will NOT be used the next time this item launches.\r\n\
             # ================================================================\r\n\r\n",
        #[cfg(target_os = "linux")]
        launcher::TerminalShell::Bash =>
            "#!/bin/bash\n\
             # Lines starting with \"#\" are notes and will not run.\n\
             #\n\
             # Write the commands you want to run below, ONE PER LINE, then save\n\
             # this file. Unsaved changes will not be used.\n\n",
    };
    std::fs::write(&path, header).map_err(|e| e.to_string())?;
    let path_str = path.to_string_lossy().into_owned();
    open_in_notepad(&path_str)?;
    Ok(path_str)
}

#[tauri::command]
fn duplicate_command_file(path: String) -> Result<String, String> {
    let target = std::path::Path::new(&path);
    let scripts_dir = config::scripts_dir();
    if !target.starts_with(&scripts_dir) {
        // An externally-linked file the user picked directly, used live —
        // safe for both items to share the same reference, since this app's
        // cleanup logic never deletes anything outside its own scripts dir.
        return Ok(path);
    }
    // App-managed file — give the duplicate its own independent copy rather
    // than the same path, so clearing or deleting either item's command
    // later never affects the other.
    let content = std::fs::read_to_string(target).map_err(|e| e.to_string())?;
    let stem = target.file_stem().and_then(|s| s.to_str()).unwrap_or("Command");
    let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("bat");
    let new_path = sanitized_unique_script_path(&scripts_dir, &format!("{} (copy)", stem), ext);
    std::fs::write(&new_path, content).map_err(|e| e.to_string())?;
    Ok(new_path.to_string_lossy().into_owned())
}

#[tauri::command]
fn pick_command_file(app: tauri::AppHandle) -> Result<Option<String>, String> {
    use tauri_plugin_dialog::DialogExt;
    match app.dialog().file().blocking_pick_file() {
        Some(picked) => {
            let path_buf = picked.into_path().map_err(|e| e.to_string())?;
            Ok(Some(path_buf.to_string_lossy().into_owned()))
        }
        None => Ok(None),
    }
}

#[tauri::command]
fn import_linked_command_file(picked_path: String, shell_path: String, label: String) -> Result<String, String> {
    let shell = launcher::terminal_shell_kind(&shell_path)
        .ok_or_else(|| "Not a recognized terminal shell".to_string())?;
    let already_matches = std::path::Path::new(&picked_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            e.eq_ignore_ascii_case(shell.script_extension())
                || (shell == launcher::TerminalShell::Cmd && e.eq_ignore_ascii_case("cmd"))
        })
        .unwrap_or(false);
    if already_matches {
        // Already a launchable script for this shell — use it directly, live.
        return Ok(picked_path);
    }
    // Anything else (.txt, no extension, etc.) gets imported once into a new
    // app-managed copy, since cmd/PowerShell can't execute it by path otherwise.
    let content = std::fs::read_to_string(&picked_path).map_err(|e| e.to_string())?;
    // Windows line endings make bash fail on every line.
    #[cfg(target_os = "linux")]
    let content = content.replace("\r\n", "\n");
    let dir = config::scripts_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = sanitized_unique_script_path(&dir, &label, shell.script_extension());
    std::fs::write(&path, content).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

#[tauri::command]
fn open_command_file(path: String) -> Result<(), String> {
    open_in_notepad(&path)
}

#[tauri::command]
fn clear_command_file(path: String) -> Result<(), String> {
    // Only delete files this app generated itself (under its own scripts
    // dir) — never touch a file the user linked directly from elsewhere.
    let target = std::path::Path::new(&path);
    if target.starts_with(config::scripts_dir()) {
        let _ = std::fs::remove_file(target); // best-effort, fine if already gone
    }
    Ok(())
}

#[tauri::command]
fn set_hotkey(hotkey: String, app: tauri::AppHandle) -> Result<(), String> {
    let hotkey = hotkey.trim().to_string();
    if hotkey.is_empty() { return Err("Pick a hotkey first.".into()); }
    update_hotkey_setting(&app, &hotkey, HotkeyOwner::ShowHide, |c| c.hotkey = hotkey.clone())
}

#[tauri::command]
fn set_launch_on_startup(enabled: bool, state: State<AppState>) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    config.launch_on_startup = enabled;
    config::save_config(&config)?;

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    if enabled {
        if let Ok(exe) = std::env::current_exe() {
            register_autostart(&exe.to_string_lossy());
        }
    } else {
        deregister_autostart();
    }

    Ok(())
}

#[tauri::command]
fn set_low_profile(enabled: bool, state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    config.low_profile = enabled;
    config::save_config(&config)?;
    let _ = app.emit("low-profile-changed", enabled);
    Ok(())
}

// async — get_suggested_apps shells out to PowerShell (twice, for Get-StartApps
// and Get-AppxPackage) and blocks waiting on those processes. A plain `fn`
// command runs on Tauri's main thread, which also handles all window input —
// so a slow synchronous command here froze the whole window's clicks/dragging
// until it returned. spawn_blocking moves the actual wait off the main thread.
#[tauri::command]
async fn get_suggested_apps() -> Vec<InstalledApp> {
    tauri::async_runtime::spawn_blocking(apps::get_suggested_apps)
        .await
        .unwrap_or_default()
}

#[tauri::command]
fn save_cached_suggestions(suggestions: Vec<InstalledApp>, state: State<AppState>) -> Result<(), String> {
    let mut config = state.0.lock().unwrap();
    config.cached_suggestions = suggestions;
    config::save_config(&config)
}

#[tauri::command]
async fn get_installed_apps() -> Vec<InstalledApp> {
    tauri::async_runtime::spawn_blocking(apps::get_installed_apps)
        .await
        .unwrap_or_default()
}

#[tauri::command]
async fn get_installed_browsers() -> Vec<browsers::BrowserInfo> {
    tauri::async_runtime::spawn_blocking(browsers::get_installed_browsers)
        .await
        .unwrap_or_default()
}

#[tauri::command]
async fn get_browser_bookmarks(browser_path: String) -> Vec<browsers::BookmarkItem> {
    tauri::async_runtime::spawn_blocking(move || browsers::get_browser_bookmarks(&browser_path))
        .await
        .unwrap_or_default()
}

#[tauri::command]
async fn get_file_icon(path: String, args: Option<String>) -> Option<String> {
    tauri::async_runtime::spawn_blocking(move || {
        let args = args.unwrap_or_default();
        // `path` may be an "iconfile|index" reference lifted from a Start Menu
        // shortcut. resolve_icon_source_path has to see the file half on its
        // own or it can't recognise a Squirrel Update.exe stub — which is how
        // Discord ended up with a generic icon. If it does redirect us to the
        // real exe, the shortcut's index no longer indexes that file, so drop it.
        let resolved = match icons::split_icon_ref(&path) {
            Some((file, idx)) => {
                let real = apps::resolve_icon_source_path(&file, &args);
                if real == file { format!("{}|{}", file, idx) } else { real }
            }
            None => apps::resolve_icon_source_path(&path, &args),
        };
        icons::get_file_icon(resolved)
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
async fn get_installed_steam_games() -> Vec<steam::SteamGame> {
    tauri::async_runtime::spawn_blocking(steam::get_installed_steam_games)
        .await
        .unwrap_or_default()
}

/// The machine label shown in the Lemon Squeezy dashboard, e.g. "DOUG-PC [a1b2c3d4]".
/// Surfaced to the UI so the feedback dialog can tell the user exactly what
/// identifier is about to be sent rather than sending it invisibly.
#[tauri::command]
fn get_machine_label() -> String {
    machine_id::activation_label()
}

/// A copy of the config safe to email out, for attaching to feedback.
///
/// Three things are removed, all of them deliberate:
///
/// * `icon_data` — a base64 PNG per item, and per cached suggestion. Left in,
///   a modest config serialises to several megabytes, which no mail provider
///   will accept and which is useless for debugging anyway.
/// * `cached_suggestions` — a scan of the machine's installed software. Not
///   needed to reproduce a bug, and far more than someone consents to when
///   they tick "include my configuration".
/// * `license_key` — masked to the last four characters. Enough to match the
///   sender against a Lemon Squeezy order (alongside `license_instance_id`,
///   which is kept whole) without putting a live key in an inbox.
fn sanitized_config_json(config: &config::AppConfig) -> Result<String, String> {
    let mut value = serde_json::to_value(config).map_err(|e| e.to_string())?;

    if let Some(obj) = value.as_object_mut() {
        obj.insert("cached_suggestions".into(), serde_json::json!([]));

        let masked = obj
            .get("license_key")
            .and_then(|k| k.as_str())
            .map(|k| {
                let tail: String = k.chars().rev().take(4).collect::<Vec<_>>()
                    .into_iter().rev().collect();
                format!("****{}", tail)
            });
        obj.insert(
            "license_key".into(),
            masked.map(serde_json::Value::String).unwrap_or(serde_json::Value::Null),
        );

        if let Some(groups) = obj.get_mut("groups").and_then(|g| g.as_array_mut()) {
            for group in groups {
                let Some(items) = group.get_mut("items").and_then(|i| i.as_array_mut()) else {
                    continue;
                };
                for item in items {
                    if let Some(item_obj) = item.as_object_mut() {
                        item_obj.insert("icon_data".into(), serde_json::Value::Null);
                    }
                }
            }
        }
    }

    serde_json::to_string_pretty(&value).map_err(|e| e.to_string())
}

#[tauri::command]
async fn send_feedback(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    message: String,
    include_config: Option<bool>,
    reply_email: Option<String>,
) -> Result<(), String> {
    if message.trim().is_empty() {
        return Err("Message is empty.".to_string());
    }

    // Optional and deliberately unvalidated beyond length — the field exists so
    // unlicensed users, who have no order to look up, can be replied to. A
    // strict pattern here would only reject valid-but-unusual addresses and
    // block the message entirely. The Worker decides whether it is usable as a
    // Reply-To header; either way the raw text reaches the inbox.
    let reply_email = reply_email
        .map(|e| e.trim().chars().take(254).collect::<String>())
        .filter(|e| !e.is_empty());

    // Clone the config out before the async boundary — a MutexGuard is not Send,
    // so it cannot be held across spawn_blocking.
    let include_config = include_config.unwrap_or(false);
    let config_json = if include_config {
        let snapshot = state.0.lock().unwrap().clone();
        Some(sanitized_config_json(&snapshot)?)
    } else {
        None
    };
    // Same consent as the config: only with "Include my setup" ticked. It
    // enumerates every open window, so it runs off the async thread.
    let diagnostics = if include_config {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || diagnostics::report(&app)).await.ok()
    } else {
        None
    };

    let machine = machine_id::activation_label();
    let version = env!("CARGO_PKG_VERSION").to_string();

    tauri::async_runtime::spawn_blocking(move || {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .map_err(|e| e.to_string())?;

        let mut payload = serde_json::json!({
            "message": message,
            "machine": machine,
            "version": version,
        });
        if let Some(json) = config_json {
            payload["config"] = serde_json::Value::String(json);
        }
        if let Some(text) = diagnostics {
            payload["diagnostics"] = serde_json::Value::String(text);
        }
        if let Some(email) = reply_email {
            payload["reply_email"] = serde_json::Value::String(email);
        }

        let res = client
            .post(format!("{}/feedback", WORKER_URL))
            .json(&payload)
            .send()
            .map_err(|e| e.to_string())?;

        // Previously the response was discarded, so a rejected send looked
        // identical to a successful one. An attached config makes the request
        // large enough that failures are a real possibility worth surfacing.
        if !res.status().is_success() {
            return Err(format!("Server returned {}", res.status()));
        }

        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

// Returns [x, y, width, height] of the calling window's outer frame in physical pixels.
// Using GetWindowRect (Win32) avoids all DPI/CSS-pixel issues with window.screenX etc.
#[tauri::command]
fn get_window_frame_rect(window: tauri::WebviewWindow) -> Result<[i32; 4], String> {
    #[cfg(target_os = "windows")]
    {
        extern "system" {
            fn GetWindowRect(hwnd: *mut std::ffi::c_void, rect: *mut [i32; 4]) -> i32;
        }
        let hwnd = window.hwnd().map_err(|e| e.to_string())?;
        let mut rect = [0i32; 4];
        unsafe { GetWindowRect(hwnd.0, &mut rect); }
        Ok([rect[0], rect[1], rect[2] - rect[0], rect[3] - rect[1]])
    }
    #[cfg(target_os = "linux")]
    if let Some(r) = outer_rect(&window) { return Ok(r); }
    #[cfg(not(target_os = "windows"))]
    {
        let pos = window.outer_position().map_err(|e| e.to_string())?;
        let size = window.outer_size().map_err(|e| e.to_string())?;
        Ok([pos.x, pos.y, size.width as i32, size.height as i32])
    }
}

#[tauri::command]
fn get_all_layout_positions(app: tauri::AppHandle, labels: Vec<String>) -> Vec<[i32; 4]> {
    #[cfg(target_os = "windows")]
    {
        extern "system" {
            fn GetWindowRect(hwnd: *mut std::ffi::c_void, rect: *mut [i32; 4]) -> i32;
        }
        labels.iter().map(|label| {
            app.get_webview_window(label)
                .and_then(|w| w.hwnd().ok())
                .map(|hwnd| {
                    let mut rect = [0i32; 4];
                    unsafe { GetWindowRect(hwnd.0 as *mut _, &mut rect); }
                    [rect[0], rect[1], rect[2] - rect[0], rect[3] - rect[1]]
                })
                .unwrap_or([0, 0, 0, 0])
        }).collect()
    }
    #[cfg(not(target_os = "windows"))]
    {
        labels.iter().map(|label| {
            app.get_webview_window(label)
                .and_then(|w| {
                    #[cfg(target_os = "linux")]
                    if let Some(r) = outer_rect(&w) { return Some(r); }
                    let pos = w.outer_position().ok()?;
                    let size = w.outer_size().ok()?;
                    Some([pos.x, pos.y, size.width as i32, size.height as i32])
                })
                .unwrap_or([0, 0, 0, 0])
        }).collect()
    }
}

#[tauri::command]
fn close_layout_windows(app: tauri::AppHandle, labels: Vec<String>) {
    for label in &labels {
        if let Some(window) = app.get_webview_window(label) {
            let _ = window.destroy();
        }
    }
}

#[derive(serde::Serialize, Clone)]
struct LayoutSavePayload {
    positions: Vec<[i32; 4]>,
    virtual_desktops: Vec<Option<Vec<u8>>>,
    // Position (0-based) each saved GUID was at when this was saved. Virtual
    // desktop GUIDs aren't permanently stable across reboots/Explorer
    // restarts even when desktop count/order doesn't change — this lets
    // launch fall back to "whatever desktop is at this position" instead of
    // assuming a desktop was deleted just because its GUID no longer matches.
    virtual_desktop_indices: Vec<Option<u32>>,
}

// Collects positions + stored VD selections, emits layout-save, closes layout windows.
#[tauri::command]
fn complete_layout_save(app: tauri::AppHandle, labels: Vec<String>, ld: State<LayoutDesktops>) {
    let desktops = ld.0.lock().unwrap().clone();
    let all_desktops = crate::virtual_desktop::get_virtual_desktops();
    #[cfg(target_os = "windows")]
    let (positions, virtual_desktops): (Vec<[i32; 4]>, Vec<Option<Vec<u8>>>) = {
        extern "system" {
            fn GetWindowRect(hwnd: *mut std::ffi::c_void, rect: *mut [i32; 4]) -> i32;
        }
        labels.iter().map(|label| {
            let rect = app.get_webview_window(label)
                .and_then(|w| w.hwnd().ok())
                .map(|hwnd| {
                    let mut r = [0i32; 4];
                    unsafe { GetWindowRect(hwnd.0 as *mut _, &mut r); }
                    [r[0], r[1], r[2] - r[0], r[3] - r[1]]
                })
                .unwrap_or([0, 0, 0, 0]);
            let guid = desktops.get(label).cloned();
            (rect, guid)
        }).unzip()
    };
    #[cfg(not(target_os = "windows"))]
    let (positions, virtual_desktops): (Vec<[i32; 4]>, Vec<Option<Vec<u8>>>) = labels.iter().map(|label| {
        let pos = app.get_webview_window(label)
            .and_then(|w| {
                #[cfg(target_os = "linux")]
                if let Some(r) = outer_rect(&w) { return Some(r); }
                let p = w.outer_position().ok()?;
                let s = w.outer_size().ok()?;
                Some([p.x, p.y, s.width as i32, s.height as i32])
            })
            .unwrap_or([0, 0, 0, 0]);
        let guid = desktops.get(label).cloned();
        (pos, guid)
    }).unzip();

    let virtual_desktop_indices: Vec<Option<u32>> = virtual_desktops.iter().map(|guid| {
        guid.as_ref().and_then(|g| {
            all_desktops.iter().position(|d| d.guid.as_slice() == g.as_slice()).map(|i| i as u32)
        })
    }).collect();

    ld.0.lock().unwrap().clear();
    let _ = app.emit("layout-save", LayoutSavePayload { positions, virtual_desktops, virtual_desktop_indices });
    for label in &labels {
        if let Some(window) = app.get_webview_window(label) {
            let _ = window.destroy();
        }
    }
}

#[tauri::command]
fn complete_layout_cancel(app: tauri::AppHandle, labels: Vec<String>, ld: State<LayoutDesktops>) {
    ld.0.lock().unwrap().clear();
    let _ = app.emit("layout-cancel", ());
    for label in &labels {
        if let Some(window) = app.get_webview_window(label) {
            let _ = window.destroy();
        }
    }
}

#[tauri::command]
fn get_virtual_desktops() -> Vec<virtual_desktop::VirtualDesktop> {
    virtual_desktop::get_virtual_desktops()
}

#[tauri::command]
fn get_current_virtual_desktop_guid() -> Option<Vec<u8>> {
    virtual_desktop::get_current_virtual_desktop_guid()
}

// Stores the user's virtual desktop choice for a layout-item window.
// Called by each layout-item window when the dropdown changes.
// `guid: None` clears the entry (use "any desktop").
// Also immediately moves the window to the chosen desktop so the user sees it land there.
#[tauri::command]
fn set_layout_item_desktop(app: tauri::AppHandle, ld: State<LayoutDesktops>, label: String, guid: Option<Vec<u8>>) {
    let mut map = ld.0.lock().unwrap();
    match guid {
        Some(g) => {
            #[cfg(target_os = "windows")]
            if let Some(hwnd) = app.get_webview_window(&label).and_then(|w| w.hwnd().ok()) {
                crate::virtual_desktop::move_window_to_virtual_desktop(hwnd.0 as *mut _, &g);
            }
            map.insert(label, g);
        }
        None => { map.remove(&label); }
    }
}

// Opens the config window from Rust so its lifecycle is independent of widget.js.
#[tauri::command]
fn open_config_window(app: tauri::AppHandle, group_id: Option<String>) {
    open_config_window_inner(app, group_id);
}

pub(crate) fn open_config_window_inner(app: tauri::AppHandle, group_id: Option<String>) {
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Some(existing) = app2.get_webview_window("config") {
            let _ = existing.set_focus();
            return;
        }
        let url = match &group_id {
            Some(id) => format!("config.html?id={}", id),
            None => "config.html".to_string(),
        };
        let title = if group_id.is_some() { "Edit Group" } else { "New Group" };
        // Build without .center() so we can position on the widget's monitor
        // rather than always defaulting to the primary display.
        if let Ok(win) = tauri::WebviewWindowBuilder::new(
            &app2,
            "config",
            tauri::WebviewUrl::App(url.into()),
        )
        .title(title)
        // Width is mirrored by CONFIG_WINDOW_WIDTH in config.js — fitWindow()
        // re-asserts it after every render, so the two must agree or the window
        // snaps back to the JS value.
        .inner_size(840.0, 725.0)
        .min_inner_size(720.0, 575.0)
        // Tauri runs its own file-focused drag-and-drop handler by default, and
        // while it is active the webview does NOT deliver DOM drag events to the
        // page. That is why the item list's drag-to-reorder handlers never
        // fired. Turning it off is required for HTML5 drag-and-drop on Windows.
        // This window has no use for OS file drops.
        .disable_drag_drop_handler()
        .decorations(true)
        .resizable(true)
        // NOT always-on-top. This is a window people sit in for a while, often
        // alongside a browser or Explorer while they gather paths, and pinning
        // it above everything means clicking another window never actually
        // brings that window forward. It still opens focused (below), and its
        // own child windows — Add Item, the color pickers, the layout editors —
        // stay on top so they are never lost behind it.
        .always_on_top(false)
        .focused(true)
        .build()
        {
            center_on_widget_monitor(&app2, &win, 840.0, 725.0);
            let _ = win.set_focus();
        }
    });
}

#[tauri::command]
fn resize_widget(width: u32, height: u32, app: tauri::AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("widget") {
        #[cfg(target_os = "linux")]
        fix_size(&window, width as f64, height as f64);
        #[cfg(not(target_os = "linux"))]
        window
            .set_size(tauri::LogicalSize::new(width as f64, height as f64))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// GTK ignores the size of a window that isn't resizable and never goes below
/// 200x200, leaving an invisible area that swallows clicks. So the window is
/// technically resizable, between limits that allow only this size.
#[cfg(target_os = "linux")]
fn fix_size(window: &tauri::WebviewWindow, width: f64, height: f64) {
    let size = tauri::LogicalSize::new(width, height);
    let _ = window.set_resizable(true);
    let _ = window.set_min_size(Some(size));
    let _ = window.set_max_size(Some(size));
    let _ = window.set_size(size);
}

/// The running build's version, e.g. "0.6.0". Read from CARGO_PKG_VERSION at
/// compile time, so it always matches the actual binary — no second place to
/// forget to update when bumping a release.
#[tauri::command]
fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Fully exits TakeOff, closing every window it owns.
///
/// Closing just the widget window is NOT a quit: the config editor, detached
/// group windows, the group picker and the colour pickers are all separate
/// top-level windows, so they stay open and keep the process alive. Anything
/// user-facing that means "quit" must route here.
#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

/// Returns the stable window label for a detached group.
fn detached_group_label(group_id: &str) -> String {
    format!("detached-{}", group_id)
}

/// Opens the floating pill window for a detached group. No-op if already open.
async fn open_detached_group_window(app: &tauri::AppHandle, group: &config::Group) {
    let label = detached_group_label(&group.id);
    if app.get_webview_window(&label).is_some() { return; }
    let url = format!("detached-group.html?id={}", group.id);
    let result = tauri::WebviewWindowBuilder::new(
        app,
        &label,
        tauri::WebviewUrl::App(url.into()),
    )
    .title(&group.name)
    .inner_size(120.0, 80.0)
    .decorations(false)
    .transparent(true)
    // Windows draws a DWM drop shadow around every window by default, OUTSIDE
    // the content area. On a transparent, undecorated window that renders as a
    // dark halo bleeding around the floating pill, which no CSS can remove
    // because it isn't part of the page.
    .shadow(false)
    .resizable(false)
    .always_on_top(false)
    .skip_taskbar(true)
    .visible(false)
    .build();
    if let Ok(win) = result {
        if let (Some(px), Some(py)) = (group.detached_x, group.detached_y) {
            let _ = win.set_position(tauri::PhysicalPosition::new(px, py));
        } else {
            let _ = win.center();
        }
        let _ = win.show();
    }
}

/// Shared logic for detaching a group (used by command + menu event handler).
async fn detach_group_impl(app: &tauri::AppHandle, group_id: &str) -> Result<(), String> {
    let group = {
        let state = app.state::<AppState>();
        let mut config = state.0.lock().unwrap().clone();
        let mut found = None;
        for g in config.groups.iter_mut() {
            if g.id == group_id {
                g.detached = true;
                found = Some(g.clone());
                break;
            }
        }
        config::save_config(&config)?;
        *state.0.lock().unwrap() = config;
        found
    };
    if let Some(group) = group {
        open_detached_group_window(app, &group).await;
    }
    let _ = app.emit("groups-updated", ());
    Ok(())
}

/// Shared logic for attaching a group back into the widget.
///
/// `insert_at` is an optional 0-based visual index among *attached* groups.
/// When `Some(n)` the group is inserted at that visual position (same logic as
/// `reorder_group`). When `None` the group is appended after all attached groups.
async fn attach_group_impl(app: &tauri::AppHandle, group_id: &str, insert_at: Option<usize>) -> Result<(), String> {
    {
        let state = app.state::<AppState>();
        let mut config = state.0.lock().unwrap().clone();

        // Pull the group out of the config array.
        let from_idx = config.groups.iter().position(|g| g.id == group_id)
            .ok_or("Group not found")?;
        let mut group = config.groups.remove(from_idx);
        group.detached = false;

        // Re-insert at the correct visual position among attached groups.
        let attached_indices: Vec<usize> = config.groups.iter()
            .enumerate()
            .filter(|(_, g)| !g.detached)
            .map(|(i, _)| i)
            .collect();

        let config_insert = if let Some(vis) = insert_at {
            if vis < attached_indices.len() { attached_indices[vis] } else { config.groups.len() }
        } else {
            // Append after the last attached group (before any detached ones at the tail).
            attached_indices.last().map(|&i| i + 1).unwrap_or(0)
        };

        config.groups.insert(config_insert, group);
        config::save_config(&config)?;
        *state.0.lock().unwrap() = config;
    }
    if let Some(win) = app.get_webview_window(&detached_group_label(group_id)) {
        let _ = win.destroy();
    }
    let _ = app.emit("groups-updated", ());
    Ok(())
}

#[tauri::command]
async fn detach_group(group_id: String, app: tauri::AppHandle) -> Result<(), String> {
    detach_group_impl(&app, &group_id).await
}

#[tauri::command]
async fn attach_group(group_id: String, insert_at: Option<usize>, app: tauri::AppHandle) -> Result<(), String> {
    attach_group_impl(&app, &group_id, insert_at).await
}

/// Attaches every detached group back into the widget bar in one shot.
/// Useful as a recovery action when a group goes missing.
#[tauri::command]
async fn reattach_all_groups(app: tauri::AppHandle) -> Result<(), String> {
    let detached_ids: Vec<String> = {
        let state = app.state::<AppState>();
        let mut config = state.0.lock().unwrap().clone();
        let ids: Vec<String> = config.groups.iter()
            .filter(|g| g.detached)
            .map(|g| g.id.clone())
            .collect();
        for g in config.groups.iter_mut() {
            g.detached = false;
        }
        config::save_config(&config)?;
        *state.0.lock().unwrap() = config;
        ids
    };
    for id in &detached_ids {
        if let Some(win) = app.get_webview_window(&detached_group_label(id)) {
            let _ = win.destroy();
        }
    }
    let _ = app.emit("groups-updated", ());
    Ok(())
}

/// Moves a group to a new position among the VISIBLE (non-detached) groups.
/// `new_visual_index` is 0-based within the attached-only list.
/// Detached groups keep their relative positions in config — they are not
/// counted in `new_visual_index` and are not moved by this command.
#[tauri::command]
fn reorder_group(group_id: String, new_visual_index: usize, state: State<AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let mut config = state.0.lock().unwrap().clone();

    // Remove the group to be moved.
    let from_idx = config.groups.iter().position(|g| g.id == group_id)
        .ok_or("Group not found")?;
    let group = config.groups.remove(from_idx);

    // After removal, collect the config-level indices of the remaining
    // attached groups in visual order.
    let attached_indices: Vec<usize> = config.groups.iter()
        .enumerate()
        .filter(|(_, g)| !g.detached)
        .map(|(i, _)| i)
        .collect();

    // Find the config index to insert before, or append at end.
    let insert_at = if new_visual_index < attached_indices.len() {
        attached_indices[new_visual_index]
    } else {
        config.groups.len()
    };

    config.groups.insert(insert_at, group);
    config::save_config(&config)?;
    *state.0.lock().unwrap() = config;
    let _ = app.emit("groups-updated", ());
    Ok(())
}

/// Detaches a group and opens its floating window at the current cursor
/// position. Used when the user drags a group button off the widget bar.
#[tauri::command]
async fn detach_group_at_cursor(group_id: String, app: tauri::AppHandle) -> Result<(), String> {
    // Snap the saved detached position to wherever the cursor is right now
    // so open_detached_group_window places the floating pill under the cursor.
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut pt = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut pt) }.is_ok() {
            let state = app.state::<AppState>();
            let mut config = state.0.lock().unwrap().clone();
            for g in config.groups.iter_mut() {
                if g.id == group_id {
                    g.detached_x = Some(pt.x);
                    g.detached_y = Some(pt.y);
                    break;
                }
            }
            config::save_config(&config)?;
            *state.0.lock().unwrap() = config;
        }
    }
    detach_group_impl(&app, &group_id).await
}

/// Pre-creates the floating group window hidden at an off-screen position.
/// Called as soon as a drag gesture starts (≥5 px) so WebView2 has time to
/// initialise before the cursor leaves the widget. The group is NOT marked as
/// detached yet — that happens in commit_detach when the cursor finally exits.
#[tauri::command]
async fn pre_detach(group_id: String, app: tauri::AppHandle) -> Result<(), String> {
    let label = detached_group_label(&group_id);
    // No-op if a window for this group already exists (e.g. already detached).
    if app.get_webview_window(&label).is_some() { return Ok(()); }
    // from_drag=1 tells detached-group.js to start with hasBeenOutsideWidget=true.
    // This is correct because pre_detach is only called when the user is actively
    // dragging a group — mouseleave will fire before commit_detach shows the
    // window, so we know the cursor has already left the widget.
    let url = format!("detached-group.html?id={}&from_drag=1", group_id);
    tauri::WebviewWindowBuilder::new(&app, &label, tauri::WebviewUrl::App(url.into()))
        .title("")
        .inner_size(120.0, 80.0)
        .position(-5000.0, -5000.0)   // off-screen while hidden
        .decorations(false)
        .transparent(true)
        .shadow(false)                // see pre_detach - kills the DWM halo
        .resizable(false)
        .always_on_top(false)
        .skip_taskbar(true)
        .visible(false)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Marks the group as detached, moves its pre-created hidden window to the
/// current cursor position, shows it, and starts a native window drag so the
/// user's continuous mouse gesture carries over without needing to re-click.
#[tauri::command]
async fn commit_detach(group_id: String, app: tauri::AppHandle) -> Result<(), String> {
    let label = detached_group_label(&group_id);
    // Mark group as detached in config.
    {
        let state = app.state::<AppState>();
        let mut config = state.0.lock().unwrap().clone();
        for g in config.groups.iter_mut() {
            if g.id == group_id {
                g.detached = true;
                break;
            }
        }
        config::save_config(&config)?;
        *state.0.lock().unwrap() = config;
    }
    match app.get_webview_window(&label) {
        Some(win) => {
            #[cfg(target_os = "windows")]
            {
                use windows::Win32::Foundation::POINT;
                use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
                extern "system" {
                    fn SetWindowPos(
                        hwnd: *mut std::ffi::c_void,
                        hwnd_insert_after: *mut std::ffi::c_void,
                        x: i32, y: i32, cx: i32, cy: i32,
                        flags: u32,
                    ) -> i32;
                    fn GetWindowRect(
                        hwnd: *mut std::ffi::c_void,
                        rect: *mut [i32; 4],
                    ) -> i32;
                    fn GetAsyncKeyState(vkey: i32) -> i16;
                }
                let mut pt = POINT { x: 0, y: 0 };
                if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                    let size = win.inner_size().unwrap_or(tauri::PhysicalSize::new(80, 56));
                    let x = pt.x - size.width as i32 / 2;
                    let y = pt.y - size.height as i32 / 2;
                    if let Ok(hwnd) = win.hwnd() {
                        const SWP_SHOWWINDOW: u32 = 0x0040;
                        const HWND_TOPMOST: isize = -1;
                        unsafe {
                            // Position, size, make topmost, and show atomically so
                            // the window never flashes at its off-screen pre-detach
                            // position (-5000, -5000).
                            SetWindowPos(
                                hwnd.0,
                                HWND_TOPMOST as *mut _,
                                x, y,
                                size.width as i32, size.height as i32,
                                SWP_SHOWWINDOW,
                            );
                        }
                        // Spawn a cursor-tracking loop that moves the window to
                        // follow the cursor until LMB is released.
                        //
                        // WM_NCLBUTTONDOWN + HTCAPTION (the previous approach) is
                        // unreliable here because WebView2 holds its own internal
                        // mouse capture from when the user pressed LMB on the widget.
                        // That capture prevents the OS system-move loop from starting
                        // on a window that never received the original WM_LBUTTONDOWN.
                        // Polling with SetWindowPos sidesteps capture entirely.
                        let hwnd_val = hwnd.0 as usize; // usize is Send; raw ptr is not
                        std::thread::spawn(move || {
                            const SWP_NOSIZE:     u32 = 0x0001;
                            const SWP_NOMOVE:     u32 = 0x0002;
                            const SWP_NOACTIVATE: u32 = 0x0010;
                            const SWP_NOZORDER:   u32 = 0x0004;
                            const HWND_NOTOPMOST: isize = -2;
                            let hwnd_ptr = hwnd_val as *mut std::ffi::c_void;
                            loop {
                                // Stop as soon as LMB is released.
                                if unsafe { GetAsyncKeyState(0x01 /* VK_LBUTTON */) }
                                    & (0x8000u16 as i16) == 0
                                {
                                    break;
                                }
                                // Read live cursor position.
                                let mut p = POINT { x: 0, y: 0 };
                                if unsafe { GetCursorPos(&mut p) }.is_err() { break; }
                                // Read current window size — JS may resize it while
                                // the button content is rendering after commit.
                                let mut rect = [0i32; 4]; // [left, top, right, bottom]
                                unsafe { GetWindowRect(hwnd_ptr, &mut rect); }
                                let w = rect[2] - rect[0];
                                let h = rect[3] - rect[1];
                                // Centre the window on the cursor.
                                unsafe {
                                    SetWindowPos(
                                        hwnd_ptr,
                                        std::ptr::null_mut(),
                                        p.x - w / 2,
                                        p.y - h / 2,
                                        0, 0,
                                        SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER,
                                    );
                                }
                                std::thread::sleep(
                                    std::time::Duration::from_millis(8),
                                );
                            }
                            // Clear the topmost flag that was set during the drag so
                            // the floating pill sits in normal z-order afterwards.
                            unsafe {
                                SetWindowPos(
                                    hwnd_ptr,
                                    HWND_NOTOPMOST as *mut _,
                                    0, 0, 0, 0,
                                    SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE,
                                );
                            }
                        });
                    }
                }
            }
            #[cfg(target_os = "linux")]
            {
                let size = win.outer_size().unwrap_or(tauri::PhysicalSize::new(120, 80));
                if let Ok(c) = app.cursor_position() {
                    let at = tauri::PhysicalPosition::new(c.x as i32 - size.width as i32 / 2, c.y as i32 - size.height as i32 / 2);
                    let _ = win.set_position(at);
                }
                let _ = win.show();
                if x11::left_button_held() { let _ = win.start_dragging(); }
            }
            #[cfg(not(any(target_os = "windows", target_os = "linux")))]
            {
                let _ = win.show();
            }
        }
        None => {
            // pre_detach never created the window (e.g. window creation failed).
            // Fall back to opening it the normal way at the cursor position.
            let group = {
                let state = app.state::<AppState>();
                let found = state.0.lock().unwrap().groups.iter()
                    .find(|g| g.id == group_id)
                    .cloned();
                found
            };
            if let Some(group) = group {
                open_detached_group_window(&app, &group).await;
            }
        }
    }
    let _ = app.emit("groups-updated", ());
    Ok(())
}

/// Destroys the pre-created floating window without touching config.
/// Called when the user releases the mouse inside the widget (reorder / click)
/// so no zombie hidden window is left behind.
///
/// Safety: if the group was already committed as detached (i.e. commit_detach
/// ran before the user released the mouse), the window is the live floating
/// pill — we must NOT destroy it here. This can happen when the cursor briefly
/// exits then re-enters the widget edge and the user releases while the group's
/// button is still stale in the DOM.
#[tauri::command]
fn cancel_detach(group_id: String, state: State<AppState>, app: tauri::AppHandle) {
    let already_detached = {
        let config = state.0.lock().unwrap();
        config.groups.iter().any(|g| g.id == group_id && g.detached)
    };
    if already_detached {
        return;
    }
    if let Some(win) = app.get_webview_window(&detached_group_label(&group_id)) {
        let _ = win.destroy();
    }
}

/// Returns the widget window's current physical-pixel rect so the detached
/// group window can check for overlap without an extra Rust round-trip.
#[derive(serde::Serialize)]
struct WindowRect { x: i32, y: i32, width: u32, height: u32 }

#[tauri::command]
fn get_widget_rect(app: tauri::AppHandle) -> Option<WindowRect> {
    let win = app.get_webview_window("widget")?;
    let pos  = win.outer_position().ok()?;
    let size = win.outer_size().ok()?;
    Some(WindowRect { x: pos.x, y: pos.y, width: size.width, height: size.height })
}

/// Returns true if the left mouse button is currently held down.
/// Called from the detached-group window after its onMoved debounce fires
/// to distinguish "window stopped moving because drag ended" from
/// "window briefly paused mid-drag".
#[tauri::command]
fn is_mouse_left_pressed() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        // VK_LBUTTON = 0x01; high bit set means currently pressed.
        (unsafe { GetAsyncKeyState(0x01) } as u16 & 0x8000) != 0
    }
    #[cfg(target_os = "linux")]
    return x11::left_button_held();
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    false
}

#[tauri::command]
fn save_detached_position(group_id: String, x: i32, y: i32, app: tauri::AppHandle) -> Result<(), String> {
    let state = app.state::<AppState>();
    let mut config = state.0.lock().unwrap().clone();
    for g in config.groups.iter_mut() {
        if g.id == group_id {
            g.detached_x = Some(x);
            g.detached_y = Some(y);
            break;
        }
    }
    config::save_config(&config)?;
    *state.0.lock().unwrap() = config;
    Ok(())
}

#[tauri::command]
fn resize_detached_group(group_id: String, width: u32, height: u32, app: tauri::AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window(&detached_group_label(&group_id)) {
        #[cfg(target_os = "linux")]
        fix_size(&win, width as f64, height as f64);
        #[cfg(not(target_os = "linux"))]
        win.set_size(tauri::LogicalSize::new(width as f64, height as f64))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Right-click context menu popped from the detached group's own window.
#[tauri::command]
fn show_detached_group_context_menu(group_id: String, app: tauri::AppHandle) -> Result<(), String> {
    let (licensed, startup_on) = {
        let state = app.state::<AppState>();
        let config = state.0.lock().unwrap();
        let lic = license::is_licensed(&config.license_key, &config.license_instance_id);
        let on = config.groups.iter().find(|g| g.id == group_id)
            .map(|g| g.launch_at_startup).unwrap_or(false);
        (lic, on)
    };
    let window_label = detached_group_label(&group_id);
    popup_group_menu(app, group_id, true, window_label, false, licensed, startup_on)
}

#[tauri::command]
fn show_group_context_menu(group_id: String, app: tauri::AppHandle) -> Result<(), String> {
    let (is_detached, licensed, startup_on) = {
        let state = app.state::<AppState>();
        let config = state.0.lock().unwrap();
        let group = config.groups.iter().find(|g| g.id == group_id);
        let detached = group.map(|g| g.detached).unwrap_or(false);
        let on = group.map(|g| g.launch_at_startup).unwrap_or(false);
        let lic = license::is_licensed(&config.license_key, &config.license_instance_id);
        (detached, lic, on)
    };
    popup_group_menu(app, group_id, is_detached, "widget".to_string(), true, licensed, startup_on)
}

/// Shared implementation for both group context menus (widget bar and detached pill).
/// `is_detached` drives the Detach/Attach label. `is_widget` causes a
/// `force_foreground` call before popping — needed for the widget window but
/// not for a detached window that already has focus from the right-click.
fn popup_group_menu(
    app: tauri::AppHandle,
    group_id: String,
    is_detached: bool,
    window_label: String,
    is_widget: bool,
    licensed: bool,
    startup_on: bool,
) -> Result<(), String> {
    let handle = app.clone();
    app.run_on_main_thread(move || {
        use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
        let _ = (|| -> Result<(), String> {
            let detach_label = if is_detached { "Attach to Widget" } else { "Detach from Widget" };
            let detach_id    = if is_detached { format!("ctx-attach:{}", group_id) } else { format!("ctx-detach:{}", group_id) };
            let edit   = MenuItem::with_id(&handle, format!("ctx-edit:{}", group_id),   "Edit Group",    true, None::<&str>).map_err(|e| e.to_string())?;
            let color  = MenuItem::with_id(&handle, format!("ctx-color:{}", group_id),  "Change Color",  true, None::<&str>).map_err(|e| e.to_string())?;
            let detach = MenuItem::with_id(&handle, detach_id,                            detach_label,    true, None::<&str>).map_err(|e| e.to_string())?;
            // Paid feature. Present but DISABLED when unlicensed rather than
            // absent, so free users can see it exists — the same reasoning as
            // the "Upgrade" item below.
            let startup = CheckMenuItem::with_id(
                &handle,
                format!("ctx-startup:{}", group_id),
                "Launch at Startup",
                licensed,
                startup_on && licensed,
                None::<&str>,
            ).map_err(|e| e.to_string())?;
            let close_group = MenuItem::with_id(&handle, format!("ctx-close-group:{}", group_id), "Close Group Apps", true, None::<&str>).map_err(|e| e.to_string())?;
            let sep    = PredefinedMenuItem::separator(&handle).map_err(|e| e.to_string())?;
            let delete = MenuItem::with_id(&handle, format!("ctx-delete:{}", group_id), "Delete Group",  true, None::<&str>).map_err(|e| e.to_string())?;
            let sep2   = PredefinedMenuItem::separator(&handle).map_err(|e| e.to_string())?;
            let share   = MenuItem::with_id(&handle, "ctx-share",   "Share TakeOff", true, None::<&str>).map_err(|e| e.to_string())?;
            let upgrade = MenuItem::with_id(&handle, "ctx-upgrade", "Upgrade",        true, None::<&str>).map_err(|e| e.to_string())?;
            let menu = if licensed {
                Menu::with_items(&handle, &[&edit, &color, &detach, &startup, &close_group, &sep, &delete, &sep2, &share]).map_err(|e| e.to_string())?
            } else {
                Menu::with_items(&handle, &[&edit, &color, &detach, &startup, &close_group, &sep, &delete, &sep2, &share, &upgrade]).map_err(|e| e.to_string())?
            };
            if let Some(win) = handle.get_webview_window(&window_label) {
                if is_widget { force_foreground(&win); }
                win.popup_menu(&menu).map_err(|e| e.to_string())?;
            }
            Ok(())
        })();
    }).map_err(|e| e.to_string())
}

/// Opens (or replaces, if one's already open) the Group Color window for the
/// Moves an already-created layout-editor window to the saved **physical** pixel
/// position and resizes it to the saved physical dimensions. Called from JS right
/// after `new WebviewWindow(...)` fires its `tauri://created` event, so the window
/// is guaranteed to exist by the time this runs.
///
/// Using physical pixels (matching GetWindowRect's saved values) sidesteps the
/// per-monitor DPR ambiguity of the old approach, where logical coordinates derived
/// from `window.devicePixelRatio` on the config window's monitor were wrong when
/// items were positioned on a different monitor.
#[tauri::command]
async fn set_layout_window_physics(
    app: tauri::AppHandle,
    label: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) {
    let Some(win) = app.get_webview_window(&label) else {
        eprintln!("[layout] set_layout_window_physics: window '{}' NOT FOUND", label);
        return;
    };
    eprintln!("[layout] set_layout_window_physics: positioning '{}' at ({},{}) {}x{}", label, x, y, width, height);
    // Use a single SetWindowPos call to atomically reposition, resize, restore
    // topmost z-order, and show the window. This avoids the two-step
    // (position-while-hidden → show) flash that occurs when the window briefly
    // appears at the wrong size before the JS show_layout_window invoke fires.
    #[cfg(target_os = "windows")]
    if let Ok(hwnd) = win.hwnd() {
        extern "system" {
            fn SetWindowPos(
                hwnd: *mut std::ffi::c_void,
                hwnd_insert_after: *mut std::ffi::c_void,
                x: i32, y: i32,
                cx: i32, cy: i32,
                flags: u32,
            ) -> i32;
        }
        // SWP_SHOWWINDOW = 0x0040 — show the window as part of this call.
        // HWND_TOPMOST   = -1    — keep it above non-topmost windows.
        const SWP_SHOWWINDOW: u32 = 0x0040;
        let hwnd_topmost = (-1isize) as *mut std::ffi::c_void;
        unsafe {
            SetWindowPos(hwnd.0, hwnd_topmost, x, y, width as i32, height as i32, SWP_SHOWWINDOW);
        }
        return;
    }
    // Non-Windows fallback (unused in practice — this app is Windows-only).
    let _ = win.set_size(tauri::PhysicalSize::new(width, height));
    let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
    let _ = win.show();
}

/// Shows a layout-editor window that was created hidden.
/// Called from JS after set_layout_window_physics has positioned it correctly,
/// so the window never flashes at a wrong position.
#[tauri::command]
fn show_layout_window(app: tauri::AppHandle, label: String) -> Result<(), String> {
    let win = app.get_webview_window(&label).ok_or_else(|| {
        eprintln!("[layout] show_layout_window: window '{}' NOT FOUND", label);
        "window not found".to_string()
    })?;
    eprintln!("[layout] show_layout_window: showing '{}'", label);
    win.show().map_err(|e| {
        eprintln!("[layout] show_layout_window: show() FAILED for '{}': {}", label, e);
        e.to_string()
    })?;
    let _ = win.set_always_on_top(true);
    let _ = win.set_focus();
    Ok(())
}

/// Returns the physical-pixel rect [x, y, w, h] of any window by label.
/// Used by the JS layout editor to compute fallback positions on the correct
/// monitor without relying on window.screen (which WebView2 always maps to
/// the primary display, regardless of which monitor the window is on).
#[tauri::command]
fn get_window_physical_rect(app: tauri::AppHandle, label: String) -> Result<[i32; 4], String> {
    let win = app.get_webview_window(&label).ok_or("window not found")?;
    get_window_frame_rect(win)
}

/// Returns the Monitor that contains the widget window's top-left corner,
/// or None if the widget is not found or no matching monitor is available.
fn find_widget_monitor(app: &tauri::AppHandle) -> Option<tauri::Monitor> {
    let widget = app.get_webview_window("widget")?;
    let pos = widget.outer_position().ok()?;
    let monitors = app.available_monitors().ok()?;
    monitors.into_iter().find(|m| {
        let p = m.position();
        let s = m.size();
        pos.x >= p.x && pos.x < p.x + s.width as i32
            && pos.y >= p.y && pos.y < p.y + s.height as i32
    })
}

/// Centers `win` on the monitor containing the widget window.
/// Falls back to the OS default (.center()) if the widget or its monitor
/// can't be determined. `logical_w/h` are the window's intended logical size
/// so we can compute the correct physical offset.
fn center_on_widget_monitor(app: &tauri::AppHandle, win: &tauri::WebviewWindow, logical_w: f64, logical_h: f64) {
    if let Some(monitor) = find_widget_monitor(app) {
        let sf = monitor.scale_factor();
        let mp = monitor.position();
        let ms = monitor.size();
        let phys_w = (logical_w * sf) as i32;
        let phys_h = (logical_h * sf) as i32;
        let x = mp.x + (ms.width as i32 - phys_w) / 2;
        let y = mp.y + (ms.height as i32 - phys_h) / 2;
        let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
    } else {
        let _ = win.center();
    }
}

/// Centers `win` on the monitor containing `parent_win`.
fn center_on_parent_monitor(app: &tauri::AppHandle, parent_label: &str, win: &tauri::WebviewWindow, logical_w: f64, logical_h: f64) {
    let positioned = (|| -> Option<()> {
        let parent = app.get_webview_window(parent_label)?;
        let pos = parent.outer_position().ok()?;
        let monitors = app.available_monitors().ok()?;
        let monitor = monitors.into_iter().find(|m| {
            let p = m.position();
            let s = m.size();
            pos.x >= p.x && pos.x < p.x + s.width as i32
                && pos.y >= p.y && pos.y < p.y + s.height as i32
        })?;
        let sf = monitor.scale_factor();
        let mp = monitor.position();
        let ms = monitor.size();
        let phys_w = (logical_w * sf) as i32;
        let phys_h = (logical_h * sf) as i32;
        let x = mp.x + (ms.width as i32 - phys_w) / 2;
        let y = mp.y + (ms.height as i32 - phys_h) / 2;
        let _ = win.set_position(tauri::PhysicalPosition::new(x, y));
        Some(())
    })();
    if positioned.is_none() {
        let _ = win.center();
    }
}

/// given group. Shared by the widget's right-click "Change Color" menu item
/// and the explicit "🎨 Color" button in the Edit Group window — the button
/// exists so color can be set during creation/editing too, not only after a
/// group has already been saved and is showing as a button on the widget.
async fn open_group_color_window_inner(app: &tauri::AppHandle, group_id: String) {
    if let Some(existing) = app.get_webview_window("group-color") {
        let _ = existing.close();
    }
    let result = tauri::WebviewWindowBuilder::new(
        app,
        "group-color",
        tauri::WebviewUrl::App(format!("group-color.html?mode=group&id={}", group_id).into()),
    )
    .title("Group Color")
    // Explicit dark background at the window level (not just in the page's
    // own CSS) — WebView2 can show its own default white background before/
    // around the page content if the window's actual rendered size doesn't
    // exactly match what the CSS expects, and the 20-color, 4-row grid this
    // window now shows is taller than the original 6-color version this size
    // was set for. Setting this removes any chance of white showing through
    // regardless of that timing/sizing, and the taller inner_size below
    // gives the 4-row grid proper room instead of being right at the edge.
    .background_color(window_background(&app))
    .inner_size(280.0, 370.0)
    .decorations(true)
    .resizable(false)
    .always_on_top(true)
    .build();
    // Position on the same monitor as the config window (fallback: widget monitor)
    if let Ok(win) = result {
        // Prefer config window's monitor; if not open, fall back to widget's monitor
        if app.get_webview_window("config").is_some() {
            center_on_parent_monitor(app, "config", &win, 280.0, 370.0);
        } else {
            center_on_widget_monitor(app, &win, 280.0, 370.0);
        }
    }
}

/// Callable directly from the Edit Group window's "🎨 Color" button.
#[tauri::command]
async fn open_group_color_window(app: tauri::AppHandle, group_id: String) -> Result<(), String> {
    open_group_color_window_inner(&app, group_id).await;
    Ok(())
}

/// Same tabbed color-picker window as the group's, reused in "widget" mode
/// (no group id, saves via save_widget_color instead) — avoids maintaining
/// two near-identical tabbed pickers for what's otherwise the same UI.
/// Callable from the "🎨 Choose Widget Color" button in App Settings.
#[tauri::command]
async fn open_widget_color_window(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(existing) = app.get_webview_window("widget-color") {
        let _ = existing.close();
    }
    if let Ok(win) = tauri::WebviewWindowBuilder::new(
        &app,
        "widget-color",
        tauri::WebviewUrl::App("group-color.html?mode=widget".into()),
    )
    .title("Widget Color")
    .background_color(window_background(&app))
    .inner_size(280.0, 370.0)
    .decorations(true)
    .resizable(false)
    .always_on_top(true)
    .build()
    {
        center_on_widget_monitor(&app, &win, 280.0, 370.0);
    }
    Ok(())
}

/// Same tabbed color-picker as group/widget, opened in "add-btn" mode so the
/// chosen color is saved to add_btn_color (not widget_color or any group).
#[tauri::command]
async fn open_add_btn_color_window(app: tauri::AppHandle) -> Result<(), String> {
    if let Some(existing) = app.get_webview_window("add-btn-color") {
        let _ = existing.close();
    }
    if let Ok(win) = tauri::WebviewWindowBuilder::new(
        &app,
        "add-btn-color",
        tauri::WebviewUrl::App("group-color.html?mode=add-btn".into()),
    )
    .title("Add Button Color")
    .background_color(window_background(&app))
    .inner_size(280.0, 370.0)
    .decorations(true)
    .resizable(false)
    .always_on_top(true)
    .build()
    {
        center_on_widget_monitor(&app, &win, 280.0, 370.0);
    }
    Ok(())
}

/// Right-click menu on the + (add group) button — just "Change Color" so the
/// user can give the add button its own color independent of the widget background.
#[tauri::command]
fn show_add_btn_context_menu(app: tauri::AppHandle) -> Result<(), String> {
    let handle = app.clone();
    app.run_on_main_thread(move || {
        use tauri::menu::{Menu, MenuItem};
        let _ = (|| -> Result<(), String> {
            let color = MenuItem::with_id(&handle, "add-btn-color-menu", "Change Color", true, None::<&str>)
                .map_err(|e| e.to_string())?;
            let menu = Menu::with_items(&handle, &[&color]).map_err(|e| e.to_string())?;
            if let Some(win) = handle.get_webview_window("widget") {
                force_foreground(&win);
                win.popup_menu(&menu).map_err(|e| e.to_string())?;
            }
            Ok(())
        })();
    }).map_err(|e| e.to_string())
}

#[tauri::command]
fn show_widget_context_menu(app: tauri::AppHandle, state: State<AppState>) -> Result<(), String> {
    let (launch_on_startup, low_profile, licensed, has_detached) = {
        let config = state.0.lock().unwrap();
        let lic = license::is_licensed(&config.license_key, &config.license_instance_id);
        let det = config.groups.iter().any(|g| g.detached);
        (config.launch_on_startup, config.low_profile, lic, det)
    };
    let handle = app.clone();
    app.run_on_main_thread(move || {
        // CheckMenuItem gives the native OS checkmark glyph in the dedicated
        // checkmark column. Regular MenuItem text then all starts at the same
        // x position, giving perfect left-alignment across all rows.
        use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
        let _ = (|| -> Result<(), String> {
            let settings     = MenuItem::with_id(&handle, "widget-settings",   "App Settings\u{2026}", true, None::<&str>)
                .map_err(|e| e.to_string())?;
            let change_color = MenuItem::with_id(&handle, "widget-color-menu", "Change Color",         true, None::<&str>)
                .map_err(|e| e.to_string())?;
            let low_profile_item = CheckMenuItem::with_id(&handle, "widget-low-profile", "Low Profile Mode", true, low_profile, None::<&str>)
                .map_err(|e| e.to_string())?;
            // Reuses the "bring_send" id so the existing on_menu_event handler
            // (which already handles both tray and popup-menu events) just works.
            let currently_in_front = handle
                .get_webview_window("widget")
                .map(|w| is_widget_in_front(&w))
                .unwrap_or(false);
            let bring_send_label = if currently_in_front { "Send to Back" } else { "Bring to Front" };
            let bring_send = MenuItem::with_id(&handle, "bring_send", bring_send_label, true, None::<&str>)
                .map_err(|e| e.to_string())?;
            let startup  = CheckMenuItem::with_id(&handle, "widget-startup", "Launch on Startup", true, launch_on_startup, None::<&str>)
                .map_err(|e| e.to_string())?;
            let reattach = MenuItem::with_id(&handle, "reattach-all", "Reattach All Groups", true, None::<&str>)
                .map_err(|e| e.to_string())?;
            let sep1    = PredefinedMenuItem::separator(&handle).map_err(|e| e.to_string())?;
            let share   = MenuItem::with_id(&handle, "ctx-share",   "Share TakeOff", true, None::<&str>)
                .map_err(|e| e.to_string())?;
            let upgrade = MenuItem::with_id(&handle, "ctx-upgrade", "Upgrade",        true, None::<&str>)
                .map_err(|e| e.to_string())?;
            let sep2    = PredefinedMenuItem::separator(&handle).map_err(|e| e.to_string())?;
            let close_all = MenuItem::with_id(&handle, "widget-close-all", "Close All Apps", true, None::<&str>)
                .map_err(|e| e.to_string())?;
            let quit    = MenuItem::with_id(&handle, "widget-close", "Quit TakeOff",  true, None::<&str>)
                .map_err(|e| e.to_string())?;

            // "Reattach All Groups" only appears when at least one group is detached.
            let menu = match (licensed, has_detached) {
                (true,  true)  => Menu::with_items(&handle, &[
                    &settings as &dyn tauri::menu::IsMenuItem<_>,
                    &change_color, &low_profile_item, &bring_send, &reattach, &startup,
                    &sep1, &share, &sep2, &close_all, &quit,
                ]).map_err(|e| e.to_string())?,
                (true,  false) => Menu::with_items(&handle, &[
                    &settings as &dyn tauri::menu::IsMenuItem<_>,
                    &change_color, &low_profile_item, &bring_send, &startup,
                    &sep1, &share, &sep2, &close_all, &quit,
                ]).map_err(|e| e.to_string())?,
                (false, true)  => Menu::with_items(&handle, &[
                    &settings as &dyn tauri::menu::IsMenuItem<_>,
                    &change_color, &low_profile_item, &bring_send, &reattach, &startup,
                    &sep1, &share, &upgrade, &sep2, &close_all, &quit,
                ]).map_err(|e| e.to_string())?,
                (false, false) => Menu::with_items(&handle, &[
                    &settings as &dyn tauri::menu::IsMenuItem<_>,
                    &change_color, &low_profile_item, &bring_send, &startup,
                    &sep1, &share, &upgrade, &sep2, &close_all, &quit,
                ]).map_err(|e| e.to_string())?,
            };
            if let Some(window) = handle.get_webview_window("widget") {
                force_foreground(&window);
                window.popup_menu(&menu).map_err(|e| e.to_string())?;
            }
            Ok(())
        })();
    }).map_err(|e| e.to_string())
}

/// The Task Scheduler task that starts TakeOff at logon.
///
/// Deliberately NOT "TakeOff": that name belongs to the 0.5.8 task, which
/// `delete_task(LEGACY_AUTOSTART_TASK)` removes on every launch. Reusing it
/// would have the cleanup delete the task it had just created.
#[cfg(target_os = "windows")]
const AUTOSTART_TASK: &str = "TakeOffAutostart";

/// The 0.5.8-era task, created with `/SC ONLOGON`. Still deleted everywhere.
#[cfg(target_os = "windows")]
const LEGACY_AUTOSTART_TASK: &str = "TakeOff";

/// The HKCU Run value used by 0.5.9–0.6.5, and still the fallback when the
/// scheduled task cannot be created.
#[cfg(target_os = "windows")]
const RUN_VALUE: &str = "TakeOff";

#[cfg(target_os = "windows")]
fn schtasks(args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new("schtasks")
        .args(args)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "windows")]
fn delete_task(name: &str) {
    let _ = schtasks(&["/Delete", "/F", "/TN", name]);
}

#[cfg(target_os = "windows")]
fn delete_run_value() {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{RegOpenKeyExW, RegDeleteValueW, RegCloseKey, HKEY, HKEY_CURRENT_USER, KEY_WRITE};

    let key_path   = HSTRING::from("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let value_name = HSTRING::from(RUN_VALUE);
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &key_path, 0, KEY_WRITE, &mut hkey).is_ok() {
            let _ = RegDeleteValueW(hkey, &value_name);
            let _ = RegCloseKey(hkey);
        }
    }
}

#[cfg(target_os = "windows")]
fn deregister_autostart() {
    delete_run_value();
    delete_task(AUTOSTART_TASK);
    delete_task(LEGACY_AUTOSTART_TASK);
}

#[cfg(target_os = "windows")]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Registers `AUTOSTART_TASK` with a logon trigger scoped to the current user.
/// Returns false on any failure so the caller can fall back to the Run key.
///
/// Measured 2026-09-30 (docs/superpowers/plans/2026-09-30-startup-delay-investigation.md):
/// the Run key started us 56s after the desktop appeared, this task started us
/// alongside Explorer (-0.7s, -0.5s across two boots).
///
/// **The trigger MUST name the user.** `schtasks /SC ONLOGON` creates an
/// any-user trigger, which needs admin and fails with "Access is denied" for a
/// normal user. A `<LogonTrigger>` carrying `<UserId>` registers fine without
/// elevation — which is why this goes through `/XML` rather than plain args.
///
/// `<Priority>5</Priority>` is normal priority. The Task Scheduler default is 7,
/// which runs the whole process at below-normal CPU priority for its lifetime.
#[cfg(target_os = "windows")]
fn register_logon_task(exe: &str) -> bool {
    let (Ok(domain), Ok(name)) = (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) else {
        crate::debug_log::write_debug_log("AUTOSTART task: USERDOMAIN/USERNAME missing");
        return false;
    };
    let user = xml_escape(&format!("{}\\{}", domain, name));
    let xml = format!(
r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Starts TakeOff when you sign in.</Description></RegistrationInfo>
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>"{exe}"</Command><Arguments>{flag}</Arguments></Exec></Actions>
</Task>"#,
        user = user,
        exe = xml_escape(exe),
        flag = AUTOSTART_FLAG,
    );

    // schtasks reads the file as UTF-16 LE; the BOM is what tells it so.
    let mut bytes = vec![0xFF, 0xFE];
    for u in xml.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    let path = std::env::temp_dir().join(format!("takeoff-autostart-{}.xml", std::process::id()));
    if std::fs::write(&path, &bytes).is_err() {
        crate::debug_log::write_debug_log("AUTOSTART task: could not write XML");
        return false;
    }
    let ok = schtasks(&["/Create", "/F", "/TN", AUTOSTART_TASK, "/XML", &path.to_string_lossy()]);
    let _ = std::fs::remove_file(&path);
    crate::debug_log::write_debug_log(&format!("AUTOSTART task: create {}", if ok { "OK" } else { "FAILED" }));
    ok
}

#[cfg(target_os = "linux")]
fn deregister_autostart() {
    if let Some(config_dir) = dirs::config_dir() {
        let _ = std::fs::remove_file(config_dir.join("autostart/app-launcher.desktop"));
    }
}

#[cfg(target_os = "macos")]
fn deregister_autostart() {
    if let Some(home) = dirs::home_dir() {
        let _ = std::fs::remove_file(home.join("Library/LaunchAgents/com.dougb.applauncher.plist"));
    }
}

/// Starts TakeOff at logon. Prefers a Task Scheduler task and falls back to
/// the HKCU Run key only if the task cannot be created.
///
/// History, because this has flipped twice: 0.5.8 used Task Scheduler with an
/// any-user `/SC ONLOGON` trigger; 0.5.9 moved to the Run key believing logon
/// tasks wait 30–60s for the Task Scheduler service. That was never measured,
/// and when it finally was, the Run key was the slow one (56s). See
/// `register_logon_task`.
///
/// Exactly one mechanism is left in place, so TakeOff is never started twice.
/// (The single-instance mutex would absorb a double start, but the second
/// process would still pop the widget forward.)
///
/// AUTOSTART_FLAG is what distinguishes "Windows started us at login" from
/// "the user opened TakeOff". Startup groups fire only in the first case —
/// otherwise quitting and reopening the app would re-launch every flagged
/// group. Because this function re-runs on every launch, existing installs
/// migrate from the Run key to the task on their first launch after updating.
#[cfg(target_os = "windows")]
fn register_autostart(exe_path: &str) {
    // current_exe() sometimes returns a \\?\ extended-path prefix — strip it.
    let clean = exe_path.strip_prefix(r"\\?\").unwrap_or(exe_path);

    if register_logon_task(clean) {
        delete_run_value();
    } else {
        write_run_value(clean);
    }
    delete_task(LEGACY_AUTOSTART_TASK);
}

#[cfg(target_os = "windows")]
fn write_run_value(clean: &str) {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{
        RegOpenKeyExW, RegSetValueExW, RegCloseKey, HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_SZ,
    };

    // The Run-key value is parsed as a command line, so wrap in double quotes
    // to handle paths with spaces (e.g. C:\Users\Doug Smith\...\TakeOff.exe).
    let value = format!("\"{}\" {}", clean, AUTOSTART_FLAG);
    let key_path   = HSTRING::from("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    let value_name = HSTRING::from(RUN_VALUE);
    crate::debug_log::write_debug_log(&format!("AUTOSTART register: {}", value));
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &key_path, 0, KEY_WRITE, &mut hkey).is_ok() {
            // REG_SZ must be UTF-16 LE, null-terminated.
            let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
            let result = RegSetValueExW(
                hkey,
                &value_name,
                0,
                REG_SZ,
                Some(std::slice::from_raw_parts(
                    wide.as_ptr() as *const u8,
                    wide.len() * 2,
                )),
            );
            // Always close the key — missing RegCloseKey can prevent the
            // write from being flushed on some machines before the app exits.
            let _ = RegCloseKey(hkey);
            if result.is_ok() {
                crate::debug_log::write_debug_log("AUTOSTART register: Run key written OK");
            } else {
                crate::debug_log::write_debug_log("AUTOSTART register: RegSetValueExW FAILED");
            }
        } else {
            crate::debug_log::write_debug_log("AUTOSTART register: RegOpenKeyExW FAILED");
        }
    }
}

/// Launches every group flagged `launch_at_startup`, in widget order.
///
/// Returns immediately; the work happens on a background thread so the widget
/// is never held up behind it.
///
/// **Groups are launched strictly one at a time, and that is a correctness
/// requirement rather than a stylistic one.** `launch_group_inner` calls
/// `clear_claimed_hwnds()` at its top and hand-tracks the current virtual
/// desktop across its whole sequence, because the registry lags behind
/// keyboard-simulated switches. Two of them running concurrently would wipe
/// each other's HWND claims and fire Win+Ctrl+Arrow presses into each other's
/// desktop tracking, and windows would land essentially at random. `launch_group`
/// is synchronous, so the plain `for` loop below is what keeps that safe — do
/// not spawn per group.
fn run_startup_groups(app: tauri::AppHandle) {
    if !launched_by_autostart() {
        return;
    }

    std::thread::spawn(move || {
        if shift_key_held() {
            crate::debug_log::write_debug_log(
                "STARTUP GROUPS skipped: Shift held at launch",
            );
            return;
        }

        // Snapshot config once, then drop the lock — a launch takes seconds and
        // holding AppState across it would block every command in the app.
        let (allowed, group_ids): (bool, Vec<String>) = {
            let state = app.state::<AppState>();
            let cfg = state.0.lock().unwrap();
            let allowed = license::startup_groups_allowed(
                &cfg.license_key,
                &cfg.license_instance_id,
            );
            (allowed, config::startup_group_ids(&cfg.groups))
        };

        if group_ids.is_empty() {
            return;
        }

        // Enforced HERE, not only where the toggle is drawn: config.json is
        // plain text in %LOCALAPPDATA%, so hand-editing it must not work.
        if !allowed {
            crate::debug_log::write_debug_log(&format!(
                "STARTUP GROUPS skipped: not licensed ({} group(s) flagged)",
                group_ids.len()
            ));
            return;
        }

        crate::debug_log::write_debug_log(&format!(
            "STARTUP GROUPS launching {} group(s)",
            group_ids.len()
        ));

        for id in group_ids {
            // Re-read per group rather than reusing one clone: a launch takes
            // seconds, and the user may well be editing groups in the meantime.
            let config = {
                let state = app.state::<AppState>();
                let cfg = state.0.lock().unwrap();
                cfg.clone()
            };
            // Blocking, and must stay that way. See the doc comment above.
            if let Err(e) = launcher::launch_group_with_handle(&id, &config, app.clone()) {
                crate::debug_log::write_debug_log(&format!(
                    "STARTUP GROUPS: group {} failed: {}", id, e
                ));
                // Keep going — one bad group should not sink the rest.
            }
        }

        crate::debug_log::write_debug_log("STARTUP GROUPS done");
    });
}

#[cfg(target_os = "linux")]
fn register_autostart(exe_path: &str) {
    let exe_path = linux::own_path(exe_path);
    let Some(config_dir) = dirs::config_dir() else { return };
    let autostart_dir = config_dir.join("autostart");
    let _ = std::fs::create_dir_all(&autostart_dir);
    let desktop = format!(
        "[Desktop Entry]\nType=Application\nName=TakeOff\nExec=\"{}\" {}\nHidden=false\nNoDisplay=false\nX-GNOME-Autostart-enabled=true\n",
        exe_path, AUTOSTART_FLAG
    );
    let _ = std::fs::write(autostart_dir.join("app-launcher.desktop"), desktop);
}

#[cfg(target_os = "macos")]
fn register_autostart(exe_path: &str) {
    let Some(home) = dirs::home_dir() else { return };
    let agents_dir = home.join("Library/LaunchAgents");
    let _ = std::fs::create_dir_all(&agents_dir);
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n\
         <key>Label</key><string>com.dougb.applauncher</string>\n\
         <key>ProgramArguments</key><array><string>{}</string></array>\n\
         <key>RunAtLoad</key><true/>\n\
         </dict></plist>\n",
        exe_path
    );
    let _ = std::fs::write(agents_dir.join("com.dougb.applauncher.plist"), plist);
}



#[cfg(target_os = "windows")]
fn send_widget_to_back(window: &tauri::WebviewWindow) {
    extern "system" {
        fn SetWindowPos(
            hwnd: *mut std::ffi::c_void,
            hwnd_insert_after: *mut std::ffi::c_void,
            x: i32, y: i32, cx: i32, cy: i32,
            flags: u32,
        ) -> i32;
    }
    const HWND_BOTTOM: *mut std::ffi::c_void = 1usize as *mut _;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOACTIVATE: u32 = 0x0010;
    if let Ok(hwnd) = window.hwnd() {
        unsafe {
            SetWindowPos(hwnd.0, HWND_BOTTOM, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}

/// One-time raise to the top of the z-order — NOT a sticky "always on top"
/// (HWND_TOP, not HWND_TOPMOST). The widget behaves like a normal window
/// again immediately afterward; it just starts out in front.
#[cfg(target_os = "windows")]
fn bring_widget_to_front(window: &tauri::WebviewWindow) {
    extern "system" {
        fn SetWindowPos(
            hwnd: *mut std::ffi::c_void,
            hwnd_insert_after: *mut std::ffi::c_void,
            x: i32, y: i32, cx: i32, cy: i32,
            flags: u32,
        ) -> i32;
    }
    const HWND_TOP: *mut std::ffi::c_void = 0usize as *mut _;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOACTIVATE: u32 = 0x0010;
    if let Ok(hwnd) = window.hwnd() {
        unsafe {
            SetWindowPos(hwnd.0, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
}

/// Checks the widget's actual current z-order position: is any other visible,
/// non-minimized window currently overlapping it and rendered above it? Used
/// to dynamically label the menu item "Bring to Front" / "Send to Back"
/// based on real on-screen state, instead of a persisted sticky setting that
/// drifts out of sync with reality (e.g. widget happens to be on top of VS
/// Code right now, but the old "always on top" flag was never toggled).
#[cfg(target_os = "windows")]
fn is_widget_in_front(window: &tauri::WebviewWindow) -> bool {
    extern "system" {
        fn EnumWindows(callback: unsafe extern "system" fn(*mut std::ffi::c_void, isize) -> i32, data: isize) -> i32;
        fn IsWindowVisible(hwnd: *mut std::ffi::c_void) -> i32;
        fn IsIconic(hwnd: *mut std::ffi::c_void) -> i32;
        fn GetWindowRect(hwnd: *mut std::ffi::c_void, rect: *mut [i32; 4]) -> i32;
    }

    struct CheckData {
        target: usize,
        target_rect: [i32; 4],
        covered: bool,
    }

    unsafe extern "system" fn cb(hwnd: *mut std::ffi::c_void, data: isize) -> i32 {
        let d = &mut *(data as *mut CheckData);
        if hwnd as usize == d.target {
            return 0; // reached our own window with nothing covering it first — stop
        }
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return 1; // continue
        }
        let mut rect = [0i32; 4];
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return 1;
        }
        let [l1, t1, r1, b1] = rect;
        let [l2, t2, r2, b2] = d.target_rect;
        if l1 < r2 && r1 > l2 && t1 < b2 && b1 > t2 {
            d.covered = true;
            return 0; // something visible overlaps us before we were reached — stop
        }
        1
    }

    let Ok(hwnd) = window.hwnd() else { return true };
    unsafe {
        let mut target_rect = [0i32; 4];
        if GetWindowRect(hwnd.0, &mut target_rect) == 0 {
            return true;
        }
        let mut data = CheckData { target: hwnd.0 as usize, target_rect, covered: false };
        EnumWindows(cb, &mut data as *mut _ as isize);
        !data.covered
    }
}

/// The X11 window number of one of our own windows.
#[cfg(target_os = "linux")]
fn x11_id(window: &tauri::WebviewWindow) -> Option<u32> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Xlib(h) => Some(h.window as u32),
        RawWindowHandle::Xcb(h) => Some(h.window.get()),
        _ => None,
    }
}

/// Where a window is, title bar included: the same measure placement uses.
#[cfg(target_os = "linux")]
fn outer_rect(window: &tauri::WebviewWindow) -> Option<[i32; 4]> {
    let r = x11::rect(x11_id(window)?)?;
    Some([r.x, r.y, r.w, r.h])
}

#[cfg(target_os = "linux")]
fn is_widget_in_front(window: &tauri::WebviewWindow) -> bool {
    x11_id(window).map_or(true, |id| !x11::is_covered(id))
}

#[cfg(target_os = "linux")]
fn bring_widget_to_front(window: &tauri::WebviewWindow) {
    if let Some(id) = x11_id(window) { x11::raise_or_lower(id, true); }
}

#[cfg(target_os = "linux")]
fn send_widget_to_back(window: &tauri::WebviewWindow) {
    if let Some(id) = x11_id(window) { x11::raise_or_lower(id, false); }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn is_widget_in_front(_window: &tauri::WebviewWindow) -> bool {
    true
}

/// TrackPopupMenu (what Tauri's popup_menu() wraps on Windows) needs the
/// owning window to actually be the foreground window when it's called —
/// otherwise Windows draws the menu but mouse input doesn't route to it
/// (visible, nothing highlights, nothing clickable). Plain SetForegroundWindow
/// is blocked by Windows' foreground-lock when our process doesn't own it,
/// which happens reliably right after launching apps that took the foreground.
/// Fix: AttachThreadInput borrows the current foreground window's thread
/// input context, which lifts the restriction and lets SetForegroundWindow
/// succeed regardless of who currently owns the foreground lock.
#[cfg(target_os = "windows")]
fn force_foreground(window: &tauri::WebviewWindow) {
    extern "system" {
        fn SetForegroundWindow(hwnd: *mut std::ffi::c_void) -> i32;
        fn BringWindowToTop(hwnd: *mut std::ffi::c_void) -> i32;
        fn GetForegroundWindow() -> *mut std::ffi::c_void;
        fn GetWindowThreadProcessId(hwnd: *mut std::ffi::c_void, lpdw_process_id: *mut u32) -> u32;
        fn GetCurrentThreadId() -> u32;
        fn AttachThreadInput(id_attach: u32, id_attach_to: u32, f_attach: i32) -> i32;
    }
    let Ok(hwnd) = window.hwnd() else { return };
    let hwnd_ptr = hwnd.0 as *mut std::ffi::c_void;
    unsafe {
        let fg = GetForegroundWindow();
        let fg_tid = GetWindowThreadProcessId(fg, std::ptr::null_mut());
        let my_tid = GetCurrentThreadId();
        if fg_tid != 0 && fg_tid != my_tid {
            AttachThreadInput(my_tid, fg_tid, 1);  // borrow foreground thread's input context
            SetForegroundWindow(hwnd_ptr);
            BringWindowToTop(hwnd_ptr);
            AttachThreadInput(my_tid, fg_tid, 0);  // release
        } else {
            SetForegroundWindow(hwnd_ptr);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn force_foreground(_window: &tauri::WebviewWindow) {}

// "Send to Back" / "Bring to Front" moved to the widget's right-click menu
// (see show_widget_context_menu) — nobody was finding it in the tray.
fn build_tray_menu(app: &tauri::AppHandle) -> Result<tauri::menu::Menu<tauri::Wry>, String> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
    let bring_to_view = MenuItem::with_id(app, "bring_to_view", "Bring to View", true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let sep = PredefinedMenuItem::separator(app).map_err(|e| e.to_string())?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)
        .map_err(|e| e.to_string())?;
    Menu::with_items(app, &[&bring_to_view, &sep, &quit]).map_err(|e| e.to_string())
}

/// Moves the widget to the center of whichever monitor the cursor is currently on,
/// pulls it onto the active virtual desktop, and brings it to the foreground.
/// Safe to call from any thread.
#[cfg(target_os = "windows")]
fn bring_widget_to_view(app: &tauri::AppHandle) {
    let Some(widget) = app.get_webview_window("widget") else { return };

    #[repr(C)] struct POINT { x: i32, y: i32 }
    #[repr(C)] struct RECT  { left: i32, top: i32, right: i32, bottom: i32 }
    #[repr(C)] struct MONITORINFO {
        cb_size:    u32,
        rc_monitor: RECT,
        rc_work:    RECT,
        dw_flags:   u32,
    }
    extern "system" {
        fn GetCursorPos(point: *mut POINT) -> i32;
        fn MonitorFromPoint(pt: POINT, dw_flags: u32) -> *mut std::ffi::c_void;
        fn GetMonitorInfoW(hmonitor: *mut std::ffi::c_void, lpmi: *mut MONITORINFO) -> i32;
        fn SetForegroundWindow(hwnd: *mut std::ffi::c_void) -> i32;
    }
    const MONITOR_DEFAULTTONEAREST: u32 = 2;

    let (work_left, work_top, work_right, work_bottom) = unsafe {
        let mut cursor = POINT { x: 0, y: 0 };
        GetCursorPos(&mut cursor);
        let hmonitor = MonitorFromPoint(POINT { x: cursor.x, y: cursor.y }, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cb_size:    std::mem::size_of::<MONITORINFO>() as u32,
            rc_monitor: RECT { left: 0, top: 0, right: 1920, bottom: 1080 },
            rc_work:    RECT { left: 0, top: 0, right: 1920, bottom: 1040 },
            dw_flags:   0,
        };
        GetMonitorInfoW(hmonitor, &mut info);
        (info.rc_work.left, info.rc_work.top, info.rc_work.right, info.rc_work.bottom)
    };

    // Center the widget in the monitor's work area (excludes taskbar).
    let widget_size = widget.outer_size().unwrap_or(tauri::PhysicalSize::new(400, 80));
    let new_x = work_left + (work_right  - work_left - widget_size.width  as i32) / 2;
    let new_y = work_top  + (work_bottom - work_top  - widget_size.height as i32) / 2;
    let _ = widget.set_position(tauri::PhysicalPosition::new(new_x, new_y));

    // Pull the widget onto the currently active virtual desktop.
    // MoveWindowToDesktop works for in-process windows (unlike cross-process).
    if let Some(current_vd) = crate::virtual_desktop::get_current_virtual_desktop_guid() {
        if let Ok(hwnd) = widget.hwnd() {
            crate::virtual_desktop::move_window_to_virtual_desktop(hwnd.0 as *mut _, &current_vd);
        }
    }

    // Make it visible and pull it to the foreground.
    let _ = widget.show();
    let _ = widget.set_focus();
    if let Ok(hwnd) = widget.hwnd() {
        unsafe { SetForegroundWindow(hwnd.0 as *mut _); }
    }

    // Persist the new position so next launch also starts here.
    let state = app.state::<AppState>();
    let mut config = state.0.lock().unwrap().clone();
    config.widget_x = Some(new_x);
    config.widget_y = Some(new_y);
    let _ = config::save_config(&config);
    *state.0.lock().unwrap() = config;
}

#[cfg(target_os = "linux")]
fn bring_widget_to_view(app: &tauri::AppHandle) {
    let Some(widget) = app.get_webview_window("widget") else { return };
    let monitors = app.available_monitors().unwrap_or_default();
    let cursor = app.cursor_position().unwrap_or_default();
    let monitor = monitors.iter().find(|m| {
        let (p, s) = (m.position(), m.size());
        cursor.x >= p.x as f64 && cursor.x < p.x as f64 + s.width as f64
            && cursor.y >= p.y as f64 && cursor.y < p.y as f64 + s.height as f64
    }).or(monitors.first());
    let _ = widget.show();
    if let (Some(id), Some(d)) = (x11_id(&widget), x11::current_desktop()) { x11::move_to_desktop(id, d); }
    if let Some(m) = monitor {
        let size = widget.outer_size().unwrap_or(tauri::PhysicalSize::new(400, 80));
        let x = m.position().x + (m.size().width as i32 - size.width as i32) / 2;
        let y = m.position().y + (m.size().height as i32 - size.height as i32) / 2;
        let _ = widget.set_position(tauri::PhysicalPosition::new(x, y));
        let state = app.state::<AppState>();
        let mut config = state.0.lock().unwrap().clone();
        config.widget_x = Some(x);
        config.widget_y = Some(y);
        let _ = config::save_config(&config);
        *state.0.lock().unwrap() = config;
    }
    let _ = widget.set_focus();
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn bring_widget_to_view(_app: &tauri::AppHandle) {}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "linux")]
    linux::prepare_environment();
    let config = config::load_config();

    // ── Single-instance guard (everyone) ──────────────────────────────────────
    //
    // TakeOff runs as exactly one instance, licensed or not. This used to be a
    // free-tier restriction, with multiple instances sold as a paid feature —
    // but that feature silently destroyed user config:
    //
    //   load_config() runs ONCE at startup into AppState(Mutex<AppConfig>), and
    //   nothing ever re-reads from disk. Each instance therefore holds its own
    //   in-memory copy, and every save writes the WHOLE file. Two instances do
    //   not diverge independently — they overwrite each other, last save wins,
    //   with no warning and no way to recover the lost groups.
    //
    // Making it safe would need a file watcher plus a reload path through
    // AppState and every open window, and concurrent edits would still conflict.
    // Since detached groups already cover spreading the launcher around, one
    // instance for everyone is both simpler and the only version that cannot
    // lose data. Re-introducing multiple instances means solving config sharing
    // first, not just relaxing this check.
    //
    // Checked BEFORE Tauri creates any windows, so a second launch exits
    // cleanly with nothing flashing on screen.
    #[cfg(target_os = "windows")]
    {
        extern "system" {
            fn CreateMutexW(
                lp_mutex_attributes: *mut std::ffi::c_void,
                b_initial_owner: i32,
                lp_name: *const u16,
            ) -> *mut std::ffi::c_void;
            fn GetLastError() -> u32;
            fn FindWindowW(
                lp_class_name: *const u16,
                lp_window_name: *const u16,
            ) -> *mut std::ffi::c_void;
            fn ShowWindow(hwnd: *mut std::ffi::c_void, n_cmd_show: i32) -> i32;
            fn SetForegroundWindow(hwnd: *mut std::ffi::c_void) -> i32;
        }
        const ERROR_ALREADY_EXISTS: u32 = 183;
        const SW_RESTORE: i32 = 9;

        // "Global\" rather than "Local\": the Local namespace is per-logon
        // session, so an elevated instance and a normal one could each hold
        // their own copy and both run. Global covers the whole machine.
        // Debug builds get their OWN name so `npm run tauri dev` is not blocked
        // by an installed TakeOff that is already running — which it usually is,
        // since it launches at startup. Without this the dev build exits
        // immediately, hands focus to the installed app, and every frontend
        // change appears to do nothing because you are looking at the release
        // build. Dev instances still single-instance among themselves.
        //
        // NOTE: both share %LOCALAPPDATA%\TakeOff\config.json, and neither
        // re-reads it after startup, so running dev alongside the installed app
        // can still have them overwrite each other's config. Quit the installed
        // one before doing anything that saves.
        let name = if cfg!(debug_assertions) {
            "Global\\TakeOffSingleInstance-dev\0"
        } else {
            "Global\\TakeOffSingleInstance\0"
        };
        let mutex_name: Vec<u16> = name.encode_utf16().collect();

        // CreateMutex returns a valid handle even when the mutex already
        // exists, so GetLastError is what distinguishes the two cases. Read
        // immediately, with no intervening calls that could reset it.
        let _single_instance_mutex = unsafe {
            CreateMutexW(std::ptr::null_mut(), 0, mutex_name.as_ptr())
        };
        let already_running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;

        crate::debug_log::write_debug_log(&format!(
            "STARTUP single-instance: already_running={}", already_running
        ));

        if already_running {
            crate::debug_log::write_debug_log(
                "STARTUP already running - focusing the existing widget and exiting"
            );
            let title: Vec<u16> = "TakeOff\0".encode_utf16().collect();
            unsafe {
                let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
                if !hwnd.is_null() {
                    ShowWindow(hwnd, SW_RESTORE);
                    SetForegroundWindow(hwnd);
                }
            }
            std::process::exit(0);
        }
        // _single_instance_mutex is a raw *mut c_void with no Drop impl, so the
        // HANDLE stays open for this process's lifetime and Windows releases it
        // on exit. Do NOT call CloseHandle — that would free the mutex and let
        // a second instance start.
    }
    #[cfg(target_os = "linux")]
    let Some(instance) = linux::claim_single_instance() else { return };
    // ─────────────────────────────────────────────────────────────────────────

    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        // Every window gets the Christmas icon in season (see season.rs). Only
        // in season: otherwise the icon from tauri.conf.json stays untouched.
        .on_page_load(|webview, _| {
            if season::is_holiday_season() {
                let _ = webview.window().set_icon(season::window_icon(true));
            }
        })
        .setup(|app| {
            #[allow(unused_imports)]
            use tauri::menu::{Menu, MenuItem};
            use tauri::tray::TrayIconBuilder;

            // Log every startup so we can confirm via debug log whether the
            // app launched at all (helpful for diagnosing Run-key failures).
            crate::debug_log::write_debug_log(&format!(
                "STARTUP TakeOff v{} pid={}",
                env!("CARGO_PKG_VERSION"),
                std::process::id()
            ));

            #[cfg(target_os = "linux")]
            {
                let app = app.handle().clone();
                linux::on_second_launch(instance, move || bring_widget_to_view(&app));
            }

            // Global menu event handler — handles tray menu AND popup context menus
            app.on_menu_event(|app, event| {
                let id = event.id().as_ref();
                if id == "quit" {
                    app.exit(0);
                } else if id == "bring_send" {
                    // One-time z-order push, not a sticky "always on top" toggle.
                    // Re-checks live state at click time (cheap, and avoids any
                    // staleness between when the menu opened and now).
                    if let Some(window) = app.get_webview_window("widget") {
                        #[cfg(any(target_os = "windows", target_os = "linux"))]
                        {
                            if is_widget_in_front(&window) {
                                send_widget_to_back(&window);
                            } else {
                                bring_widget_to_front(&window);
                            }
                        }
                    }
                } else if id == "bring_to_view" {
                    let app2 = app.clone();
                    tauri::async_runtime::spawn(async move {
                        bring_widget_to_view(&app2);
                    });
                } else if let Some(group_id) = id.strip_prefix("ctx-detach:") {
                    let app2 = app.clone();
                    let group_id = group_id.to_string();
                    tauri::async_runtime::spawn(async move {
                        let _ = detach_group_impl(&app2, &group_id).await;
                    });
                } else if let Some(group_id) = id.strip_prefix("ctx-attach:") {
                    let app2 = app.clone();
                    let group_id = group_id.to_string();
                    tauri::async_runtime::spawn(async move {
                        // Right-click attach: no target index, append at end.
                        let _ = attach_group_impl(&app2, &group_id, None).await;
                    });
                } else if let Some(group_id) = id.strip_prefix("ctx-edit:") {
                    // Edit can be triggered from the widget OR a detached window.
                    // Route through open_config_window_inner directly so it works
                    // even if the widget itself is hidden.
                    let app2 = app.clone();
                    let group_id = group_id.to_string();
                    tauri::async_runtime::spawn(async move {
                        open_config_window_inner(app2, Some(group_id));
                    });
                } else if let Some(group_id) = id.strip_prefix("ctx-color:") {
                    let app2 = app.clone();
                    let group_id = group_id.to_string();
                    tauri::async_runtime::spawn(async move {
                        open_group_color_window_inner(&app2, group_id).await;
                    });
                } else if let Some(group_id) = id.strip_prefix("ctx-startup:") {
                    let app2 = app.clone();
                    let group_id = group_id.to_string();
                    tauri::async_runtime::spawn(async move {
                        let state = app2.state::<AppState>();
                        let result = {
                            let mut config = state.0.lock().unwrap();
                            // Re-checked here even though the menu item is
                            // disabled when unlicensed — the menu was built
                            // from a snapshot and the license could have been
                            // revoked in between.
                            let allowed = license::startup_groups_allowed(
                                &config.license_key,
                                &config.license_instance_id,
                            );
                            // Resolved into a plain Result first so the mutable
                            // borrow of `config.groups` is over before
                            // save_config takes its shared borrow.
                            let toggled = match config.groups.iter_mut().find(|g| g.id == group_id) {
                                None => Err("Group not found".to_string()),
                                Some(g) => {
                                    let turning_on = !g.launch_at_startup;
                                    // Turning it OFF stays allowed unlicensed,
                                    // so a lapsed user can always clear a flag
                                    // whose toggle they can no longer see.
                                    if turning_on && !allowed {
                                        Err("Launching groups at startup requires a license.".to_string())
                                    } else {
                                        g.launch_at_startup = turning_on;
                                        Ok(())
                                    }
                                }
                            };
                            match toggled {
                                Ok(()) => config::save_config(&config),
                                Err(e) => Err(e),
                            }
                        };
                        match result {
                            Ok(()) => { let _ = app2.emit("groups-updated", ()); }
                            Err(e) => crate::debug_log::write_debug_log(
                                &format!("ctx-startup toggle failed: {}", e)
                            ),
                        }
                    });
                } else if let Some(group_id) = id.strip_prefix("ctx-close-group:") {
                    let (app2, gid) = (app.clone(), group_id.to_string());
                    tauri::async_runtime::spawn(async move { let _ = run_close(app2, Some(gid)).await; });
                } else if id == "widget-close-all" {
                    let app2 = app.clone();
                    tauri::async_runtime::spawn(async move { let _ = run_close(app2, None).await; });
                } else if let Some(group_id) = id.strip_prefix("ctx-delete:") {
                    if let Some(window) = app.get_webview_window("widget") {
                        let _ = window.emit("context-menu:delete", group_id);
                    }
                } else if id == "widget-startup" {
                    let app2 = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let state = app2.state::<AppState>();
                        let new_val = {
                            let mut config = state.0.lock().unwrap();
                            config.launch_on_startup = !config.launch_on_startup;
                            let _ = config::save_config(&config);
                            config.launch_on_startup
                        };
                        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                        if new_val {
                            if let Ok(exe) = std::env::current_exe() {
                                register_autostart(&exe.to_string_lossy());
                            }
                        } else {
                            deregister_autostart();
                        }
                    });
                } else if id == "widget-low-profile" {
                    let app2 = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let state = app2.state::<AppState>();
                        let new_val = {
                            let mut config = state.0.lock().unwrap();
                            config.low_profile = !config.low_profile;
                            let _ = config::save_config(&config);
                            config.low_profile
                        };
                        let _ = app2.emit("low-profile-changed", new_val);
                    });
                } else if id == "widget-color-menu" {
                    let app2 = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = open_widget_color_window(app2).await;
                    });
                } else if id == "add-btn-color-menu" {
                    let app2 = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = open_add_btn_color_window(app2).await;
                    });
                } else if id == "widget-settings" {
                    open_settings_window(app.clone());
                } else if id == "ctx-share" {
                    // Write to clipboard from Rust so it works even when the
                    // webview lost focus to the native menu. Then emit an event
                    // so the frontend shows the "Copied!" toast.
                    if let Ok(mut board) = arboard::Clipboard::new() {
                        let _ = board.set_text("https://tonic-tech.com/takeoff");
                    }
                    if let Some(window) = app.get_webview_window("widget") {
                        let _ = window.emit("context-menu:share", ());
                    }
                } else if id == "ctx-upgrade" {
                    let _ = launcher::open_target("https://tonictechapps.lemonsqueezy.com/checkout/buy/692bf539-a89a-4ff8-9da7-5c93507c21af");
                } else if id == "reattach-all" {
                    let app2 = app.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = reattach_all_groups(app2).await;
                    });
                } else if id == "widget-close" {
                    // Full quit — not just the widget window. See quit_app.
                    app.exit(0);
                } else {
                    #[cfg(debug_assertions)]
                    eprintln!("[menu] unhandled event id: {:?}", id);
                }
            });

            let handle = app.handle().clone();
            let tray_menu = build_tray_menu(&handle)?;

            // Create tray icon with stable ID so we can update its menu later.
            // Left click brings the widget into view; the menu stays on right
            // click (show_menu_on_left_click(false)), or the click handler below
            // would never fire.
            TrayIconBuilder::with_id("main-tray")
                .icon(season::tray_icon(season::is_holiday_season()))
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
                    // Act on the release, not the press. Reacting to Down would
                    // also fire at the start of a double-click and while the
                    // user is dragging the icon within the tray.
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        let app = tray.app_handle().clone();
                        // bring_widget_to_view does Win32 work (cursor monitor,
                        // virtual-desktop move, SetForegroundWindow); keep it
                        // off the event callback's thread.
                        tauri::async_runtime::spawn(async move {
                            bring_widget_to_view(&app);
                        });
                    }
                })
                .build(app)?;

            // Restore saved widget position, move to current VD, then show.
            // widget.show() MUST be called unconditionally — if the widget
            // stays hidden the user sees nothing and thinks the app didn't start.
            // Hold the config lock only long enough to read the saved position,
            // then release it before doing any Win32 work (VD move, show).
            if let Some(widget) = app.get_webview_window("widget") {
                let saved_pos: Option<(i32, i32)> = {
                    let state = app.state::<AppState>();
                    let cfg = state.0.lock().unwrap();
                    cfg.widget_x.zip(cfg.widget_y)
                };

                if let Some((x, y)) = saved_pos {
                    // Only restore if the saved position is on a connected monitor.
                    // Skip (let OS place widget) if the monitor has been disconnected.
                    let monitors = app.available_monitors().unwrap_or_default();
                    let on_screen = monitors.is_empty() || monitors.iter().any(|m| {
                        let p = m.position();
                        let s = m.size();
                        x >= p.x && x < p.x + s.width as i32
                            && y >= p.y && y < p.y + s.height as i32
                    });
                    if on_screen {
                        let _ = widget.set_position(tauri::PhysicalPosition::new(x, y));
                    }
                }

                // Move the widget onto the currently active virtual desktop.
                // Without this the widget appears at the right screen position
                // but on a different VD than the one the user is looking at.
                // This is best-effort — widget.show() is called regardless.
                #[cfg(target_os = "windows")]
                if let Some(vd) = crate::virtual_desktop::get_current_virtual_desktop_guid() {
                    if let Ok(hwnd) = widget.hwnd() {
                        crate::virtual_desktop::move_window_to_virtual_desktop(
                            hwnd.0 as *mut _, &vd,
                        );
                    }
                }

                // Widget starts hidden in tauri.conf.json ("visible": false)
                // so it can be positioned and moved to the correct VD first.
                // Always show — this is the single mandatory startup side-effect.
                crate::debug_log::write_debug_log("STARTUP widget.show()");
                let _ = widget.show();
            }

            {
                let dark = app.state::<AppState>().0.lock().unwrap().dark_mode;
                apply_dark_mode(app.handle(), dark);
            }
            watch_open_groups(app.handle().clone());
            season::watch(app.handle().clone());

            // Reopen any groups that were detached when the app last closed.
            {
                let detached_groups: Vec<config::Group> = {
                    let state = app.state::<AppState>();
                    let cfg = state.0.lock().unwrap();
                    cfg.groups.iter().filter(|g| g.detached).cloned().collect()
                };
                for group in detached_groups {
                    let app2 = app.handle().clone();
                    tauri::async_runtime::spawn(async move {
                        open_detached_group_window(&app2, &group).await;
                    });
                }
            }

            // Show What's New if the version changed since the last launch.
            // Before run_startup_groups so the window exists first and any
            // apps that batch opens come up behind it rather than over an
            // empty gap. Records the version even when it decides not to show.
            {
                let entry = {
                    let state = app.state::<AppState>();
                    whats_new_entry_for_launch(&state)
                };
                if let Some(entry) = entry {
                    open_whats_new_window(app.handle().clone(), entry);
                }
            }

            // Launch any groups flagged to start with Windows.
            run_startup_groups(app.handle().clone());

            // Weekly usage ping, if one is due and the user hasn't opted out.
            // Last, on its own thread, after the widget is up — it must never
            // be the reason anything else is slower.
            analytics::maybe_send_weekly(app.handle().clone());

            // Re-register auto-start in the background (release builds only).
            // Running this on every launch ensures the registration stays
            // current after an app update even if the install path changed.
            // Spawned on a separate thread so it never blocks the widget from
            // appearing — the schtasks calls inside register_autostart can
            // take a second or two on some machines.
            #[cfg(all(any(target_os = "windows", target_os = "linux", target_os = "macos"), not(debug_assertions)))]
            {
                let launch_on_startup = app.state::<AppState>().0.lock().unwrap().launch_on_startup;
                if launch_on_startup {
                    if let Ok(exe) = std::env::current_exe() {
                        let exe_str = exe.to_string_lossy().to_string();
                        std::thread::spawn(move || register_autostart(&exe_str));
                    }
                }
            }

            // Register global hotkeys (show/hide, Close All, Close Group).
            register_hotkeys(app.handle());

            // Check for updates in the background (release builds only).
            // Runs once at startup, then re-checks every hour so users see
            // the update banner without needing to restart the app.
            #[cfg(not(debug_assertions))]
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    loop {
                        if let Ok(updater) = handle.updater() {
                            if let Ok(Some(update)) = updater.check().await {
                                let _ = handle.emit("update-available", &update.version);
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                    }
                });
            }

            // Start debug HTTP server on port 7891 (dev builds only)
            #[cfg(debug_assertions)]
            debug_server::start(app.handle().clone());

            Ok(())
        })
        .manage(AppState(Mutex::new(config)))
        .manage(LayoutDesktops(Mutex::new(HashMap::new())))
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_group,
            delete_group,
            launch_group,
            abort_launch,
            close_all_apps,
            close_group_apps,
            get_open_groups,
            is_holiday_season,
            set_close_all_settings,
            set_group_close_settings,
            set_preferred_browser,
            activate_license,
            deactivate_license,
            apply_free_tier_groups,
            unhide_all_groups,
            clear_license_local,
            get_free_tier_enforcement,
            open_group_picker_window,
            open_add_item_window,
            check_license_status,
            reorder_items,
            save_widget_position,
            ensure_widget_on_screen,
            save_widget_color,
            save_group_color,
            save_add_btn_color,
            open_group_color_window,
            open_widget_color_window,
            open_add_btn_color_window,
            set_launch_on_startup,
            set_low_profile,
            show_widget_context_menu,
            show_add_btn_context_menu,
            export_config,
            import_config,
            set_hotkey,
            get_monitors,
            get_window_frame_rect,
            get_all_layout_positions,
            close_layout_windows,
            complete_layout_save,
            complete_layout_cancel,
            get_virtual_desktops,
            get_current_virtual_desktop_guid,
            set_layout_item_desktop,
            set_layout_window_physics,
            show_layout_window,
            get_window_physical_rect,
            open_config_window,
            resize_widget,
            quit_app,
            get_app_version,
            get_installed_apps,
            get_suggested_apps,
            save_cached_suggestions,
            show_group_context_menu,
            show_detached_group_context_menu,
            reorder_group,
            reattach_all_groups,
            detach_group,
            attach_group,
            detach_group_at_cursor,
            pre_detach,
            commit_detach,
            cancel_detach,
            get_widget_rect,
            is_mouse_left_pressed,
            save_detached_position,
            resize_detached_group,
            get_installed_browsers,
            get_browser_bookmarks,
            get_file_icon,
            get_installed_steam_games,
            send_feedback,
            get_machine_label,
            set_group_launch_at_startup,
            get_startup_groups,
            show_whats_new,
            get_analytics_enabled,
            set_analytics_enabled,
            get_dark_mode,
            set_dark_mode,
            get_analytics_preview,
            capture_current_windows,
            open_capture_window,
            open_url,
            download_and_install_update,
            create_command_file,
            pick_command_file,
            import_linked_command_file,
            open_command_file,
            clear_command_file,
            duplicate_command_file,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
