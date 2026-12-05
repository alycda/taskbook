use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::tui::ViewMode;

/// RGB color values
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// Theme color palette
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeColors {
    /// Muted/secondary text color
    pub muted: Rgb,
    /// Success indicators (checkmarks, completed counts)
    pub success: Rgb,
    /// Warning indicators (in-progress, medium priority)
    pub warning: Rgb,
    /// Error/high priority indicators
    pub error: Rgb,
    /// Info indicators (notes, in-progress counts)
    pub info: Rgb,
    /// Pending task indicators
    pub pending: Rgb,
    /// Starred item indicator
    pub starred: Rgb,
}

impl Default for ThemeColors {
    fn default() -> Self {
        // Default theme - readable on most terminals
        Self {
            muted: Rgb::new(140, 140, 140),
            success: Rgb::new(134, 239, 172),
            warning: Rgb::new(253, 224, 71),
            error: Rgb::new(252, 129, 129),
            info: Rgb::new(147, 197, 253),
            pending: Rgb::new(216, 180, 254),
            starred: Rgb::new(253, 224, 71),
        }
    }
}

impl ThemeColors {
    /// Catppuccin Macchiato theme
    pub fn catppuccin_macchiato() -> Self {
        Self {
            muted: Rgb::new(165, 173, 203),   // Subtext0
            success: Rgb::new(166, 218, 149), // Green
            warning: Rgb::new(238, 212, 159), // Yellow
            error: Rgb::new(237, 135, 150),   // Red
            info: Rgb::new(138, 173, 244),    // Blue
            pending: Rgb::new(198, 160, 246), // Mauve
            starred: Rgb::new(238, 212, 159), // Yellow
        }
    }

    /// Catppuccin Mocha theme
    pub fn catppuccin_mocha() -> Self {
        Self {
            muted: Rgb::new(166, 173, 200),   // Subtext0
            success: Rgb::new(166, 227, 161), // Green
            warning: Rgb::new(249, 226, 175), // Yellow
            error: Rgb::new(243, 139, 168),   // Red
            info: Rgb::new(137, 180, 250),    // Blue
            pending: Rgb::new(203, 166, 247), // Mauve
            starred: Rgb::new(249, 226, 175), // Yellow
        }
    }

    /// Catppuccin Frappe theme
    pub fn catppuccin_frappe() -> Self {
        Self {
            muted: Rgb::new(165, 173, 206),   // Subtext0
            success: Rgb::new(166, 209, 137), // Green
            warning: Rgb::new(229, 200, 144), // Yellow
            error: Rgb::new(231, 130, 132),   // Red
            info: Rgb::new(140, 170, 238),    // Blue
            pending: Rgb::new(202, 158, 230), // Mauve
            starred: Rgb::new(229, 200, 144), // Yellow
        }
    }

    /// Catppuccin Latte theme (light theme)
    pub fn catppuccin_latte() -> Self {
        Self {
            muted: Rgb::new(108, 111, 133),  // Subtext0
            success: Rgb::new(64, 160, 43),  // Green
            warning: Rgb::new(223, 142, 29), // Yellow
            error: Rgb::new(210, 15, 57),    // Red
            info: Rgb::new(30, 102, 245),    // Blue
            pending: Rgb::new(136, 57, 239), // Mauve
            starred: Rgb::new(223, 142, 29), // Yellow
        }
    }

    /// High contrast theme for accessibility
    pub fn high_contrast() -> Self {
        Self {
            muted: Rgb::new(200, 200, 200),
            success: Rgb::new(0, 255, 0),
            warning: Rgb::new(255, 255, 0),
            error: Rgb::new(255, 0, 0),
            info: Rgb::new(0, 255, 255),
            pending: Rgb::new(255, 0, 255),
            starred: Rgb::new(255, 255, 0),
        }
    }

    /// Get theme by name
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_lowercase().replace(['-', '_', ' '], "") {
            s if s == "default" => Some(Self::default()),
            s if s == "catppuccinmacchiato" => Some(Self::catppuccin_macchiato()),
            s if s == "catppuccinmocha" => Some(Self::catppuccin_mocha()),
            s if s == "catppuccinfrappe" => Some(Self::catppuccin_frappe()),
            s if s == "catppuccinlatte" => Some(Self::catppuccin_latte()),
            s if s == "highcontrast" => Some(Self::high_contrast()),
            _ => None,
        }
    }
}

/// Theme configuration - either a preset name or custom colors
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ThemeConfig {
    /// Preset theme name
    Preset(String),
    /// Custom color configuration
    Custom(ThemeColors),
}

impl Default for ThemeConfig {
    fn default() -> Self {
        ThemeConfig::Preset("default".to_string())
    }
}

impl ThemeConfig {
    /// Resolve to actual theme colors
    pub fn resolve(&self) -> ThemeColors {
        match self {
            ThemeConfig::Preset(name) => ThemeColors::from_name(name).unwrap_or_default(),
            ThemeConfig::Custom(colors) => colors.clone(),
        }
    }
}

/// Sort method for items within boards
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortMethod {
    /// Sort by item ID (creation order)
    #[default]
    Id,
    /// Sort by priority (high first), then ID
    Priority,
    /// Sort by status (pending, in-progress, done), then ID
    Status,
}

impl SortMethod {
    /// Cycle to the next sort method
    pub fn next(self) -> Self {
        match self {
            SortMethod::Id => SortMethod::Priority,
            SortMethod::Priority => SortMethod::Status,
            SortMethod::Status => SortMethod::Id,
        }
    }

    /// Display name for the sort method
    pub fn display_name(self) -> &'static str {
        match self {
            SortMethod::Id => "ID",
            SortMethod::Priority => "Priority",
            SortMethod::Status => "Status",
        }
    }
}

/// tb-server settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    #[serde(default = "default_server_url")]
    pub server_url: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            server_url: default_server_url(),
        }
    }
}

/// Supabase project coordinates. Neither value is secret: the anon key is a
/// public client key; access control is enforced by RLS on the `items` table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SupabaseConfig {
    /// Project URL, e.g. `https://<ref>.supabase.co`.
    pub url: String,
    /// Project anon (publishable) key, sent as the `apikey` header.
    pub anon_key: String,
}

/// The remote a sync-enabled taskbook talks to. Each variant carries only its
/// own settings, so "backend X without X's settings" cannot be represented.
/// Adding a backend means adding a variant; every dispatch site is an
/// exhaustive `match`, so the compiler lists what still needs handling.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "backend", rename_all = "lowercase")]
pub enum Remote {
    /// The bundled `tb-server` (axum HTTP API + SSE).
    Server(ServerConfig),
    /// A Supabase project (PostgREST + Supabase Auth + Realtime).
    Supabase(SupabaseConfig),
}

impl Default for Remote {
    fn default() -> Self {
        Remote::Server(ServerConfig::default())
    }
}

/// Sync configuration.
///
/// On disk the remote's fields sit flat next to `enabled`:
///
/// ```json
/// "sync": { "enabled": true, "backend": "supabase", "url": "...", "anonKey": "..." }
/// "sync": { "enabled": true, "backend": "server", "serverUrl": "http://..." }
/// ```
///
/// `enabled` is kept apart from the remote so `tb --logout` can switch sync
/// off without forgetting which project or server was configured.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct SyncConfig {
    pub enabled: bool,
    #[serde(flatten)]
    pub remote: Remote,
}

impl<'de> Deserialize<'de> for SyncConfig {
    /// Accepts, besides the current shape:
    /// - pre-Supabase configs, `{enabled, serverUrl}` with no `backend` tag,
    ///   which mean tb-server;
    /// - the interim shape `{backend: "supabase", supabase: {url, anonKey}}`
    ///   written by the first Supabase revision (never released).
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        use serde::de::Error;
        use serde_json::Value;

        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            enabled: bool,
            #[serde(flatten)]
            rest: serde_json::Map<String, Value>,
        }

        let Raw { enabled, mut rest } = Raw::deserialize(d)?;
        if !rest.contains_key("backend") {
            rest.insert("backend".into(), Value::from("server"));
        }
        if rest.get("backend").and_then(Value::as_str) == Some("supabase")
            && !rest.contains_key("url")
        {
            if let Some(Value::Object(nested)) = rest.remove("supabase") {
                rest.extend(nested);
            }
        }
        let remote = Remote::deserialize(Value::Object(rest)).map_err(D::Error::custom)?;
        Ok(SyncConfig { enabled, remote })
    }
}

fn default_server_url() -> String {
    "http://localhost:8080".to_string()
}

/// Configuration settings for taskbook
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default = "default_taskbook_directory")]
    pub taskbook_directory: String,

    #[serde(default = "default_true")]
    pub display_complete_tasks: bool,

    #[serde(default = "default_true")]
    pub display_progress_overview: bool,

    #[serde(default)]
    pub theme: ThemeConfig,

    #[serde(default)]
    pub sync: SyncConfig,

    #[serde(default)]
    pub sort_method: SortMethod,

    #[serde(default)]
    pub default_view: ViewMode,
}

fn default_taskbook_directory() -> String {
    "~".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Self {
            taskbook_directory: default_taskbook_directory(),
            display_complete_tasks: true,
            display_progress_overview: true,
            theme: ThemeConfig::default(),
            sync: SyncConfig::default(),
            sort_method: SortMethod::default(),
            default_view: ViewMode::default(),
        }
    }
}

impl Config {
    /// Resolve the config file path.
    ///
    /// Prefers the XDG location `~/.config/taskbook/taskbook.json` (honoring
    /// `$XDG_CONFIG_HOME`). Falls back to the legacy `~/.taskbook.json` when it
    /// exists and the XDG file does not, so existing installs keep working.
    /// New installs use the XDG location.
    pub fn config_file_path() -> PathBuf {
        let home = dirs::home_dir().expect("Could not find home directory");
        let xdg = Self::xdg_config_path(&home, std::env::var_os("XDG_CONFIG_HOME").as_deref());
        let legacy = Self::legacy_config_path(&home);
        Self::select_config_path(xdg, legacy)
    }

    /// XDG config path: `$XDG_CONFIG_HOME/taskbook/taskbook.json`, or
    /// `~/.config/taskbook/taskbook.json` when the env var is unset/empty.
    ///
    /// `~/.config` is used on every platform (not the OS-native config dir) to
    /// match the conventional Linux location users expect.
    fn xdg_config_path(home: &Path, xdg_env: Option<&OsStr>) -> PathBuf {
        let base = match xdg_env.filter(|v| !v.is_empty()) {
            Some(v) => PathBuf::from(v),
            None => home.join(".config"),
        };
        base.join("taskbook").join("taskbook.json")
    }

    /// Legacy pre-XDG config path: `~/.taskbook.json`.
    fn legacy_config_path(home: &Path) -> PathBuf {
        home.join(".taskbook.json")
    }

    /// Choose between the XDG and legacy paths: prefer XDG, fall back to an
    /// existing legacy file, otherwise default to XDG for new installs.
    fn select_config_path(xdg: PathBuf, legacy: PathBuf) -> PathBuf {
        if xdg.exists() {
            xdg
        } else if legacy.exists() {
            legacy
        } else {
            xdg
        }
    }

    /// Ensure the config file (and any parent directory) exists, creating it
    /// with defaults if not.
    fn ensure_config_file() -> Result<()> {
        let config_path = Self::config_file_path();
        if !config_path.exists() {
            if let Some(parent) = config_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let default_config = Config::default();
            let data = serde_json::to_string_pretty(&default_config)?;
            fs::write(&config_path, data)?;
        }
        Ok(())
    }

    /// Format a taskbook directory path, expanding ~ to home directory
    fn format_taskbook_dir(path: &str) -> PathBuf {
        if path.starts_with('~') {
            let home = dirs::home_dir().expect("Could not find home directory");
            let rest = path.trim_start_matches('~').trim_start_matches('/');
            if rest.is_empty() {
                home
            } else {
                home.join(rest)
            }
        } else {
            PathBuf::from(path)
        }
    }

    /// Load configuration from file, merging with defaults
    pub fn load() -> Result<Self> {
        Self::ensure_config_file()?;

        let config_path = Self::config_file_path();
        let content = fs::read_to_string(&config_path)?;
        let mut config: Config = serde_json::from_str(&content)?;

        // Expand ~ in taskbook_directory
        if config.taskbook_directory.starts_with('~') {
            config.taskbook_directory = Self::format_taskbook_dir(&config.taskbook_directory)
                .to_string_lossy()
                .to_string();
        }

        Ok(config)
    }

    /// Get the resolved taskbook directory path
    #[allow(dead_code)]
    pub fn get_taskbook_directory(&self) -> PathBuf {
        Self::format_taskbook_dir(&self.taskbook_directory)
    }

    /// Load configuration, falling back to defaults with a warning on failure.
    pub fn load_or_default() -> Self {
        match Self::load() {
            Ok(config) => config,
            Err(err) => {
                eprintln!("Warning: failed to load config: {err}, using defaults");
                Self::default()
            }
        }
    }

    /// Save the configuration to file
    pub fn save(&self) -> Result<()> {
        let config_path = Self::config_file_path();
        if let Some(parent) = config_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_string_pretty(self)?;
        fs::write(&config_path, data)?;
        Ok(())
    }

    /// Enable sync with the given server URL and save
    pub fn enable_sync(&mut self, server_url: &str) -> Result<()> {
        self.enable_remote(Remote::Server(ServerConfig {
            server_url: server_url.to_string(),
        }))
    }

    /// Enable sync against a Supabase project and save
    pub fn enable_supabase_sync(&mut self, supabase: SupabaseConfig) -> Result<()> {
        self.enable_remote(Remote::Supabase(supabase))
    }

    fn enable_remote(&mut self, remote: Remote) -> Result<()> {
        self.sync = SyncConfig {
            enabled: true,
            remote,
        };
        self.save()
    }

    /// The remote to use, or `None` when sync is disabled (local storage).
    pub fn active_remote(&self) -> Option<&Remote> {
        self.sync.enabled.then_some(&self.sync.remote)
    }

    /// Disable sync and save
    pub fn disable_sync(&mut self) -> Result<()> {
        self.sync.enabled = false;
        self.save()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn view_mode_serde_round_trip() {
        for (variant, expected_json) in [
            (ViewMode::Board, "\"board\""),
            (ViewMode::Timeline, "\"timeline\""),
            (ViewMode::Archive, "\"archive\""),
            (ViewMode::Journal, "\"journal\""),
        ] {
            let json = serde_json::to_string(&variant).unwrap();
            assert_eq!(json, expected_json);
            let deserialized: ViewMode = serde_json::from_str(&json).unwrap();
            assert_eq!(deserialized, variant);
        }
    }

    #[test]
    fn config_without_default_view_deserializes_as_board() {
        let json = r#"{
            "taskbookDirectory": "~",
            "displayCompleteTasks": true,
            "displayProgressOverview": true,
            "theme": "default",
            "sync": { "enabled": false, "serverUrl": "http://localhost:8080" },
            "sortMethod": "id"
        }"#;
        let config: Config = serde_json::from_str(json).unwrap();
        assert_eq!(config.default_view, ViewMode::Board);
        // Pre-Supabase configs keep the server backend.
        assert_eq!(
            config.sync.remote,
            Remote::Server(ServerConfig {
                server_url: "http://localhost:8080".into()
            })
        );
        assert!(config.active_remote().is_none());
    }

    fn sync_from(json: &str) -> SyncConfig {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn legacy_sync_without_backend_tag_is_server() {
        let s = sync_from(r#"{ "enabled": true, "serverUrl": "https://tb.example" }"#);
        assert!(s.enabled);
        assert_eq!(
            s.remote,
            Remote::Server(ServerConfig {
                server_url: "https://tb.example".into()
            })
        );
        // Missing everything: disabled, default server.
        assert_eq!(sync_from("{}"), SyncConfig::default());
    }

    #[test]
    fn supabase_sync_config_deserializes() {
        let json = r#"{
            "sync": { "enabled": true, "backend": "supabase",
                      "url": "https://abc.supabase.co", "anonKey": "anon" }
        }"#;
        let config: Config = serde_json::from_str(json).unwrap();
        match config.active_remote() {
            Some(Remote::Supabase(sb)) => {
                assert_eq!(sb.url, "https://abc.supabase.co");
                assert_eq!(sb.anon_key, "anon");
            }
            other => panic!("expected supabase, got {other:?}"),
        }
    }

    #[test]
    fn interim_nested_supabase_shape_still_loads() {
        let s = sync_from(
            r#"{ "enabled": true, "backend": "supabase", "serverUrl": "http://localhost:8080",
                 "supabase": { "url": "https://abc.supabase.co", "anonKey": "anon" } }"#,
        );
        assert_eq!(
            s.remote,
            Remote::Supabase(SupabaseConfig {
                url: "https://abc.supabase.co".into(),
                anon_key: "anon".into()
            })
        );
    }

    #[test]
    fn supabase_without_project_settings_is_rejected() {
        let err =
            serde_json::from_str::<SyncConfig>(r#"{ "enabled": true, "backend": "supabase" }"#)
                .unwrap_err()
                .to_string();
        assert!(err.contains("url"), "{err}");
        let err = serde_json::from_str::<SyncConfig>(r#"{ "backend": "ditto" }"#).unwrap_err();
        assert!(err.to_string().contains("ditto"), "{err}");
    }

    #[test]
    fn sync_config_round_trips_flat() {
        let s = SyncConfig {
            enabled: true,
            remote: Remote::Supabase(SupabaseConfig {
                url: "https://abc.supabase.co".into(),
                anon_key: "anon".into(),
            }),
        };
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"enabled": true, "backend": "supabase",
                               "url": "https://abc.supabase.co", "anonKey": "anon"})
        );
        assert_eq!(serde_json::from_value::<SyncConfig>(v).unwrap(), s);

        let server = SyncConfig::default();
        assert_eq!(
            serde_json::to_value(&server).unwrap(),
            serde_json::json!({"enabled": false, "backend": "server", "serverUrl": "http://localhost:8080"})
        );
    }

    #[test]
    fn xdg_path_defaults_to_dot_config() {
        let home = Path::new("/home/alice");
        assert_eq!(
            Config::xdg_config_path(home, None),
            PathBuf::from("/home/alice/.config/taskbook/taskbook.json")
        );
    }

    #[test]
    fn xdg_path_honors_env_var() {
        let home = Path::new("/home/alice");
        assert_eq!(
            Config::xdg_config_path(home, Some(OsStr::new("/custom/xdg"))),
            PathBuf::from("/custom/xdg/taskbook/taskbook.json")
        );
    }

    #[test]
    fn xdg_path_ignores_empty_env_var() {
        let home = Path::new("/home/alice");
        assert_eq!(
            Config::xdg_config_path(home, Some(OsStr::new(""))),
            PathBuf::from("/home/alice/.config/taskbook/taskbook.json")
        );
    }

    #[test]
    fn legacy_path_is_dot_taskbook_json() {
        let home = Path::new("/home/alice");
        assert_eq!(
            Config::legacy_config_path(home),
            PathBuf::from("/home/alice/.taskbook.json")
        );
    }

    #[test]
    fn select_config_path_resolution() {
        let dir = std::env::temp_dir().join(format!("tb_cfg_select_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let xdg = dir.join("xdg.json");
        let legacy = dir.join("legacy.json");
        fs::write(&xdg, "{}").unwrap();
        fs::write(&legacy, "{}").unwrap();
        let missing_xdg = dir.join("missing_xdg.json");
        let missing_legacy = dir.join("missing_legacy.json");

        // XDG present wins, even when legacy also exists.
        assert_eq!(Config::select_config_path(xdg.clone(), legacy.clone()), xdg);
        // XDG absent but legacy present -> legacy (existing installs keep working).
        assert_eq!(
            Config::select_config_path(missing_xdg.clone(), legacy.clone()),
            legacy
        );
        // Neither present -> XDG location for new installs.
        assert_eq!(
            Config::select_config_path(missing_xdg.clone(), missing_legacy),
            missing_xdg
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
