use crate::apps::InstalledApp;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ItemType {
    App,
    File,
    Url,
    Folder,
    Script,
    Steam,
    /// Packaged/MSIX app (e.g. Claude Desktop, ChatGPT, Windows Copilot).
    /// `path` holds the AUMID (PackageFamilyName!AppId), launched via
    /// shell:AppsFolder rather than a direct exe path.
    Uwp,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Item {
    pub item_type: ItemType,
    pub path: Option<String>,
    pub value: Option<String>,
    /// Friendly name to show in the items list instead of deriving one from
    /// `path` (which for app/file items is often a long absolute path).
    /// Populated when a curated name is already known (Windows Apps picker,
    /// Suggested Items, browsers, packaged apps) — falls back to a filename
    /// derived from `path` at render time when this is None.
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub urls: Vec<String>,
    #[serde(default)]
    pub icon_data: Option<String>,
    #[serde(default)]
    pub browser_name: Option<String>,
    #[serde(default = "default_true")]
    pub run_in_terminal: bool,
    #[serde(default)]
    pub run_as_admin: bool,
    #[serde(default)]
    pub launch_virtual_desktop: Option<Vec<u8>>,
    /// Position (0-based) the target desktop was at when this was saved —
    /// NOT the same as launch_desktop below (that's a monitor index, Steam
    /// items only). Virtual desktop GUIDs aren't permanently stable across
    /// reboots/Explorer restarts even when the desktop count/order doesn't
    /// change, so if launch_virtual_desktop's GUID no longer matches
    /// anything at launch time, this is used as a fallback — "whatever
    /// desktop is currently in this position" — before assuming the desktop
    /// was actually deleted and creating a new one.
    #[serde(default)]
    pub launch_desktop_index: Option<u32>,
    #[serde(default)]
    pub launch_desktop: Option<u32>,
    #[serde(default)]
    pub launch_x: Option<i32>,
    #[serde(default)]
    pub launch_y: Option<i32>,
    #[serde(default)]
    pub launch_width: Option<u32>,
    #[serde(default)]
    pub launch_height: Option<u32>,
    /// Path to an app-managed (or directly linked) .bat/.ps1 script — set via
    /// the "Edit Command Line" button on cmd.exe/PowerShell items. Always a
    /// directly-launchable script file: "Create" generates one and the user
    /// edits it in place; "Link" either points straight at an existing
    /// .bat/.ps1, or — for any other file type — imports its content into a
    /// new app-managed copy once, at link time. Never regenerated at launch.
    #[serde(default)]
    pub command_file_path: Option<String>,
    /// How many terminal tabs to open when launching this item.
    /// 1 = single window (default, backward-compatible). 2+ = Windows Terminal
    /// multi-tab via `wt.exe`. Tab 1 uses `command_file_path`; tabs 2+ use
    /// `extra_tab_scripts[tab_index - 2]`.
    #[serde(default = "default_one")]
    pub tab_count: u32,
    /// Per-tab script paths for tabs 2, 3, 4… (index 0 = tab 2).
    /// None at a given index means that tab opens a plain shell with no script.
    #[serde(default)]
    pub extra_tab_scripts: Vec<Option<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Group {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub items: Vec<Item>,
    /// Custom widget-button background color (rgba string), set via the
    /// group's right-click "Change Color" menu. None = default styling.
    #[serde(default)]
    pub color: Option<String>,
    /// Whether this group is currently floating as its own detached window
    /// instead of appearing inside the widget bar.
    #[serde(default)]
    pub detached: bool,
    /// Last known physical-pixel X position of the detached window.
    #[serde(default)]
    pub detached_x: Option<i32>,
    /// Last known physical-pixel Y position of the detached window.
    #[serde(default)]
    pub detached_y: Option<i32>,
    /// Hidden by the free-tier limit: group still exists (so it can be
    /// restored on license re-activation) but is not shown on the widget.
    #[serde(default)]
    pub hidden: bool,
    /// Launch this group automatically when WINDOWS starts TakeOff — not when
    /// the user opens it by hand. Licensed users only, enforced in Rust at
    /// fire time rather than only in the UI, because config.json is plain text
    /// in %LOCALAPPDATA% and a UI-only gate is not a gate.
    #[serde(default)]
    pub launch_at_startup: bool,
    /// Global hotkey that closes this group's apps. None = no hotkey.
    #[serde(default)]
    pub close_hotkey: Option<String>,
    /// Close Group kills apps that are still open ~2s after being asked to close.
    #[serde(default)]
    pub close_force: bool,
    /// Virtual desktops (16-byte GUIDs) Close Group acts on. Empty = all.
    #[serde(default)]
    pub close_desktops: Vec<Vec<u8>>,
}

impl Group {
    #[allow(dead_code)]
    pub fn new(name: &str, icon: &str) -> Self {
        Group {
            id: Uuid::new_v4().to_string(),
            name: name.to_string(),
            icon: icon.to_string(),
            items: vec![],
            color: None,
            detached: false,
            detached_x: None,
            detached_y: None,
            hidden: false,
            launch_at_startup: false,
            close_hotkey: None,
            close_force: false,
            close_desktops: vec![],
        }
    }
}

/// Ids of the groups that should launch when Windows starts TakeOff, in widget
/// order (which is config order, and which `reorder_group` already lets the
/// user change).
///
/// `hidden` groups are excluded: that flag is set by free-tier enforcement when
/// a license lapses, and a lapsed user must not get a surprise mass-launch. The
/// `launch_at_startup` flag is deliberately left intact on them so re-activating
/// restores the previous startup set without reconfiguration.
///
/// Pure and separate from the launching itself so it can be tested — the caller
/// runs on a background thread at boot, which is not testable here.
pub fn startup_group_ids(groups: &[Group]) -> Vec<String> {
    groups
        .iter()
        .filter(|g| g.launch_at_startup && !g.hidden)
        .map(|g| g.id.clone())
        .collect()
}

fn default_true() -> bool { true }
fn default_one() -> u32 { 1 }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppConfig {
    pub preferred_browser: Option<String>,
    pub license_key: Option<String>,
    pub license_instance_id: Option<String>,
    pub license_machine_name: Option<String>,
    pub groups: Vec<Group>,
    pub widget_x: Option<i32>,
    pub widget_y: Option<i32>,
    pub widget_color: Option<String>,
    /// Custom color for the + (add group) button, independent of widget_color.
    #[serde(default)]
    pub add_btn_color: Option<String>,
    #[serde(default = "default_true")]
    pub launch_on_startup: bool,
    #[serde(default)]
    pub widget_on_top: bool,
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    #[serde(default)]
    pub low_profile: bool,
    /// Dark mode for the settings-style windows (not the widget bar, whose
    /// colors the user picks). Set by the switch on the Settings tab.
    #[serde(default)]
    pub dark_mode: bool,
    /// Cached result of the last successful get_suggested_apps scan. Populated
    /// on first open (with icons already fetched), then updated in the
    /// background so the bar appears instantly on subsequent opens.
    #[serde(default)]
    pub cached_suggestions: Vec<InstalledApp>,
    /// Version that last showed its What's New window.
    ///
    /// `None` means this config predates the field — either a genuinely fresh
    /// install, or an upgrade from 0.6.4 or earlier. Those two are
    /// indistinguishable, so both get the welcome screen rather than a
    /// changelog for a version they may never have run.
    #[serde(default)]
    pub last_seen_version: Option<String>,
    /// Whether anonymous usage data is shared. Disclosed in Settings and in the
    /// What's New window for the release that introduced it; on by default,
    /// off the moment the user says so.
    #[serde(default = "default_true")]
    pub analytics_enabled: bool,
    /// Random UUID identifying this INSTALL — not this machine and not this
    /// person.
    ///
    /// **Deliberately not `machine_id::machine_fingerprint()`.** That one is
    /// derived from the SMBIOS motherboard UUID so it survives a Windows
    /// reinstall, which is exactly what license activation needs and exactly
    /// what analytics must not have. Reusing it would tie usage data to the
    /// same identifier as someone's purchase. This resets on uninstall, as it
    /// should.
    #[serde(default)]
    pub analytics_id: Option<String>,
    /// Date (YYYY-MM-DD) of the last successful ping, for the weekly gate.
    #[serde(default)]
    pub analytics_last_sent: Option<String>,
    /// Global hotkey for Close All. None = no hotkey.
    #[serde(default)]
    pub close_all_hotkey: Option<String>,
    /// Close All kills apps that are still open ~2s after being asked to close.
    #[serde(default)]
    pub close_all_force: bool,
    /// Virtual desktops (16-byte GUIDs) Close All acts on. Empty = all.
    #[serde(default)]
    pub close_all_desktops: Vec<Vec<u8>>,
}

fn default_hotkey() -> String { "Ctrl+Alt+Space".to_string() }

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            preferred_browser: None,
            license_key: None,
            license_instance_id: None,
            license_machine_name: None,
            groups: vec![],
            widget_x: None,
            widget_y: None,
            widget_color: None,
            add_btn_color: None,
            launch_on_startup: true,
            widget_on_top: false,
            hotkey: default_hotkey(),
            low_profile: false,
            dark_mode: false,
            cached_suggestions: vec![],
            last_seen_version: None,
            analytics_enabled: true,
            analytics_id: None,
            analytics_last_sent: None,
            close_all_hotkey: None,
            close_all_force: false,
            close_all_desktops: vec![],
        }
    }
}


pub fn config_path() -> PathBuf {
    let mut path = dirs::data_local_dir().expect("cannot find %LOCALAPPDATA%");
    path.push("TakeOff");
    path.push("config.json");
    path
}

/// Where app-managed command-line scripts live (see Item::command_file_path).
/// Generated by "Create Command", and by "Link Command" when the linked file
/// needs converting into a real .bat/.ps1 first. Never used for files the
/// user links directly that already match — those stay wherever they are.
pub fn scripts_dir() -> PathBuf {
    let mut path = dirs::data_local_dir().expect("cannot find %LOCALAPPDATA%");
    path.push("TakeOff");
    path.push("scripts");
    path
}

pub fn load_config() -> AppConfig {
    let path = config_path();
    if !path.exists() {
        return AppConfig::default();
    }
    let data = std::fs::read_to_string(&path).unwrap_or_default();
    serde_json::from_str(&data).unwrap_or_default()
}

pub fn save_config(config: &AppConfig) -> Result<(), String> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let data = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    std::fs::write(&path, data).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp_config_roundtrip(config: &AppConfig) -> AppConfig {
        let dir = std::env::temp_dir().join("app_launcher_test");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let data = serde_json::to_string_pretty(config).unwrap();
        fs::write(&path, &data).unwrap();
        let loaded: AppConfig = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        loaded
    }

    #[test]
    fn test_default_config_has_no_groups() {
        let config = AppConfig::default();
        assert_eq!(config.groups.len(), 0);
        assert!(config.preferred_browser.is_none());
        assert!(config.license_key.is_none());
    }

    #[test]
    fn test_group_new_generates_id() {
        let g1 = Group::new("Work", "💼");
        let g2 = Group::new("Work", "💼");
        assert_ne!(g1.id, g2.id);
        assert_eq!(g1.name, "Work");
        assert_eq!(g1.icon, "💼");
    }

    fn startup_group(name: &str, on: bool, hidden: bool) -> Group {
        Group { launch_at_startup: on, hidden, ..Group::new(name, "🧪") }
    }

    #[test]
    fn startup_ids_keep_config_order() {
        let groups = vec![
            startup_group("first",  true,  false),
            startup_group("skipme", false, false),
            startup_group("second", true,  false),
        ];
        let ids = startup_group_ids(&groups);
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[0], groups[0].id);
        assert_eq!(ids[1], groups[2].id, "order must follow the widget, not the filter");
    }

    #[test]
    fn startup_ids_exclude_hidden_groups() {
        // Free-tier enforcement hides groups rather than deleting them. A
        // lapsed user must not get a surprise mass-launch, but the flag stays
        // in the file so re-activating restores their startup set.
        let groups = vec![startup_group("hidden-but-flagged", true, true)];
        assert!(startup_group_ids(&groups).is_empty());
    }

    #[test]
    fn startup_ids_empty_when_nothing_flagged() {
        let groups = vec![startup_group("a", false, false), startup_group("b", false, false)];
        assert!(startup_group_ids(&groups).is_empty());
    }

    #[test]
    fn launch_at_startup_defaults_off_for_configs_written_before_the_feature() {
        // Every existing user's config.json predates this field. Deserialising
        // must not turn startup launching on for any of them.
        let json = r#"{"id":"g1","name":"Work","icon":"💼","items":[]}"#;
        let group: Group = serde_json::from_str(json).expect("should load without the field");
        assert!(!group.launch_at_startup);
        assert!(!group.hidden);
    }

    #[test]
    fn test_config_roundtrip_serialization() {
        let mut config = AppConfig::default();
        config.preferred_browser = Some("C:\\chrome.exe".to_string());
        config.groups.push(Group {
            id: "test-id".to_string(),
            name: "Work".to_string(),
            icon: "💼".to_string(),
            items: vec![
                Item { item_type: ItemType::App, path: Some("C:\\slack.exe".to_string()), value: None, display_name: None, urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true, run_as_admin: false, launch_virtual_desktop: None, launch_desktop_index: None, launch_desktop: None, launch_x: None, launch_y: None, launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![] },
                Item { item_type: ItemType::Url, path: None, value: Some("https://github.com".to_string()), display_name: None, urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true, run_as_admin: false, launch_virtual_desktop: None, launch_desktop_index: None, launch_desktop: None, launch_x: None, launch_y: None, launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![] },
            ],
            ..Group::new("Work", "💼")
        });

        let loaded = tmp_config_roundtrip(&config);
        assert_eq!(loaded, config);
    }

    #[test]
    fn test_load_config_returns_default_when_file_missing() {
        let result = serde_json::from_str::<AppConfig>("{}");
        assert!(result.is_ok());
    }

    #[test]
    fn test_config_has_license_instance_fields() {
        let mut config = AppConfig::default();
        assert!(config.license_instance_id.is_none());
        assert!(config.license_machine_name.is_none());
        config.license_instance_id = Some("inst-123".to_string());
        config.license_machine_name = Some("My PC".to_string());
        // Use a separate temp path to avoid racing with test_config_roundtrip_serialization
        let dir = std::env::temp_dir().join("app_launcher_license_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let data = serde_json::to_string_pretty(&config).unwrap();
        std::fs::write(&path, &data).unwrap();
        let loaded: AppConfig = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded.license_instance_id, Some("inst-123".to_string()));
        assert_eq!(loaded.license_machine_name, Some("My PC".to_string()));
    }

    #[test]
    fn test_item_run_in_terminal_defaults_to_true_when_absent() {
        let json = r#"{"item_type":"script","path":"/foo.bat","value":null}"#;
        let item: Item = serde_json::from_str(json).unwrap();
        assert!(item.run_in_terminal, "run_in_terminal should default to true");
    }

    #[test]
    fn test_item_urls_defaults_to_empty_when_absent() {
        let json = r#"{"item_type":"url","path":null,"value":"https://a.com"}"#;
        let item: Item = serde_json::from_str(json).unwrap();
        assert!(item.urls.is_empty(), "urls should default to empty vec");
        assert!(item.icon_data.is_none());
        assert!(item.browser_name.is_none());
    }

    #[test]
    fn test_item_new_fields_roundtrip() {
        let item = Item {
            item_type: ItemType::Url,
            path: Some("chrome.exe".into()),
            value: Some("https://a.com".into()),
            display_name: None,
            urls: vec!["https://a.com".into(), "https://b.com".into()],
            icon_data: Some("abc123".into()),
            browser_name: Some("Chrome".into()),
            run_in_terminal: false,
            run_as_admin: false,
            launch_virtual_desktop: None,
            launch_desktop_index: None,
            launch_desktop: None, launch_x: None, launch_y: None,
            launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![],
        };
        let json = serde_json::to_string(&item).unwrap();
        let loaded: Item = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.urls, vec!["https://a.com", "https://b.com"]);
        assert_eq!(loaded.icon_data.as_deref(), Some("abc123"));
        assert_eq!(loaded.browser_name.as_deref(), Some("Chrome"));
        assert!(!loaded.run_in_terminal);
    }

    #[test]
    fn test_steam_item_type_serializes_correctly() {
        let item = Item {
            item_type: ItemType::Steam,
            path: Some("Counter-Strike 2".into()),
            value: Some("730".into()),
            display_name: None,
            urls: vec![], icon_data: None, browser_name: None, run_in_terminal: true,
            run_as_admin: false,
            launch_virtual_desktop: None,
            launch_desktop_index: None,
            launch_desktop: Some(0), launch_x: None, launch_y: None,
            launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![],
        };
        let json = serde_json::to_string(&item).unwrap();
        assert!(json.contains("\"steam\""), "item_type should serialize as 'steam'");
        let loaded: Item = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.item_type, ItemType::Steam);
        assert_eq!(loaded.value.as_deref(), Some("730"));
        assert_eq!(loaded.path.as_deref(), Some("Counter-Strike 2"));
        assert_eq!(loaded.launch_desktop, Some(0));
    }

    #[test]
    fn test_run_as_admin_defaults_to_false_when_absent() {
        let json = r#"{"item_type":"app","path":"C:\\foo.exe","value":null}"#;
        let item: Item = serde_json::from_str(json).unwrap();
        assert!(!item.run_as_admin, "run_as_admin should default to false");
    }

    #[test]
    fn test_run_as_admin_roundtrip() {
        let item = Item {
            item_type: ItemType::App,
            path: Some("C:\\foo.exe".into()),
            value: None,
            display_name: None,
            urls: vec![], icon_data: None, browser_name: None,
            run_in_terminal: true, run_as_admin: true,
            launch_virtual_desktop: None,
            launch_desktop_index: None,
            launch_desktop: None, launch_x: None, launch_y: None,
            launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![],
        };
        let json = serde_json::to_string(&item).unwrap();
        let loaded: Item = serde_json::from_str(&json).unwrap();
        assert!(loaded.run_as_admin);
    }

    #[test]
    fn test_launch_virtual_desktop_defaults_to_none_when_absent() {
        let json = r#"{"item_type":"app","path":"C:\\foo.exe","value":null}"#;
        let item: Item = serde_json::from_str(json).unwrap();
        assert!(item.launch_virtual_desktop.is_none());
    }

    #[test]
    fn test_launch_virtual_desktop_roundtrip() {
        let guid: Vec<u8> = (0u8..16).collect();
        let item = Item {
            item_type: ItemType::App,
            path: Some("C:\\foo.exe".into()),
            value: None,
            display_name: None,
            urls: vec![], icon_data: None, browser_name: None,
            run_in_terminal: true, run_as_admin: false,
            launch_virtual_desktop: Some(guid.clone()),
            launch_desktop_index: None,
            launch_desktop: None, launch_x: None, launch_y: None,
            launch_width: None, launch_height: None, command_file_path: None, tab_count: 1, extra_tab_scripts: vec![],
        };
        let json = serde_json::to_string(&item).unwrap();
        let loaded: Item = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.launch_virtual_desktop, Some(guid));
    }
}
        