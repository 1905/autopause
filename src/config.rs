use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SAVE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// How Autopause handles playback while the microphone is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionMode {
    /// Fades macOS output volume to silence; works with every audio source (browsers, players, etc.).
    Mute,
    /// Pauses Apple Music, Spotify, and (via MediaRemote fallback) Now Playing sessions.
    Pause,
}

impl Default for ActionMode {
    fn default() -> Self {
        Self::Mute
    }
}

/// Which microphone-using applications trigger Autopause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppFilterMode {
    /// Trigger whenever any application uses an input device.
    AnyApp,
    /// Trigger only when one of `selected_bundle_ids` is using the microphone.
    OnlySelected,
}

impl Default for AppFilterMode {
    fn default() -> Self {
        Self::AnyApp
    }
}

/// A remembered application that has used the microphone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownApp {
    pub bundle_id: String,
    pub display_name: String,
}

/// Persistent user configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Master enable switch.
    pub enabled: bool,
    /// Mute vs Pause mode.
    pub mode: ActionMode,
    /// Fade duration in milliseconds for Mute mode (0 = instant, max 1500 ms).
    pub fade_ms: u32,
    /// Grace / restore delay in milliseconds after mic stops (0..=5000 ms).
    pub restore_delay_ms: u32,
    /// Trigger on any mic app or only selected apps.
    pub app_filter: AppFilterMode,
    /// Bundle IDs (or fallback process identifiers) enabled when `app_filter == OnlySelected`.
    pub selected_bundle_ids: BTreeSet<String>,
    /// Recently observed mic-using apps so the user can pick dictation apps after dictating once.
    pub known_apps: Vec<KnownApp>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: ActionMode::Mute,
            // Audible smooth fade (250 ms) with 2.0 s restore delay so Bluetooth headphones
            // (e.g. Sony WH-1000XM4/XM5) finish transitioning from HFP back to A2DP cleanly.
            fade_ms: 250,
            restore_delay_ms: 2000,
            app_filter: AppFilterMode::AnyApp,
            selected_bundle_ids: BTreeSet::new(),
            known_apps: Vec::new(),
        }
    }
}

impl AppConfig {
    pub const MAX_FADE_MS: u32 = 1500;
    pub const MAX_RESTORE_DELAY_MS: u32 = 5000;

    pub fn config_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Autopause")
                .join("config.json"),
        )
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        match fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str::<Self>(&raw) {
                Ok(mut cfg) => {
                    cfg.clamp();
                    cfg
                }
                Err(err) => {
                    log::warn!("Failed to parse config at {}: {err}", path.display());
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) {
        let Some(path) = Self::config_path() else {
            return;
        };
        let _ = self.save_to_path(&path);
    }

    /// Atomically writes configuration JSON to `path` using a unique temporary file in the same
    /// directory so concurrent or crashed writes can never leave truncated/corrupt JSON behind.
    pub fn save_to_path(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                let msg = format!("Failed to create config dir {}: {err}", parent.display());
                log::warn!("{msg}");
                msg
            })?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|err| format!("Failed to serialize config: {err}"))?;
        let pid = std::process::id();
        let seq = TMP_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("config.json");
        let tmp = path.with_file_name(format!(".{file_name}.tmp.{pid}.{seq}"));
        if let Err(err) = fs::write(&tmp, json) {
            let msg = format!("Failed to write temp config {}: {err}", tmp.display());
            log::warn!("{msg}");
            let _ = fs::remove_file(&tmp);
            return Err(msg);
        }
        if let Err(err) = fs::rename(&tmp, path) {
            let msg = format!("Failed to commit config {}: {err}", path.display());
            log::warn!("{msg}");
            let _ = fs::remove_file(&tmp);
            return Err(msg);
        }
        Ok(())
    }

    pub fn clamp(&mut self) {
        self.fade_ms = self.fade_ms.min(Self::MAX_FADE_MS);
        self.restore_delay_ms = self.restore_delay_ms.min(Self::MAX_RESTORE_DELAY_MS);
    }

    /// Records a newly observed app in `known_apps` (LRU order). Returns `true` if the list changed.
    /// Never evicts apps that are currently checked in `selected_bundle_ids`.
    pub fn remember_app(&mut self, bundle_id: &str, display_name: &str) -> bool {
        if bundle_id.is_empty() || bundle_id.starts_with("pid:") {
            return false;
        }
        let name = if display_name.is_empty() {
            bundle_id.to_string()
        } else {
            display_name.to_string()
        };

        if let Some(idx) = self
            .known_apps
            .iter()
            .position(|app| app.bundle_id == bundle_id)
        {
            let already_last = idx + 1 == self.known_apps.len();
            let same_name = self.known_apps[idx].display_name == name;
            if already_last && same_name {
                return false;
            }
            let mut app = self.known_apps.remove(idx);
            if !display_name.is_empty() {
                app.display_name = name;
            }
            self.known_apps.push(app);
            return true;
        }

        self.known_apps.push(KnownApp {
            bundle_id: bundle_id.to_string(),
            display_name: name,
        });

        // Keep unselected history bounded at 24 without ever evicting a selected app.
        while self.known_apps.len() > 24 {
            if let Some(evict_idx) = self
                .known_apps
                .iter()
                .position(|app| !self.selected_bundle_ids.contains(&app.bundle_id))
            {
                self.known_apps.remove(evict_idx);
            } else {
                break;
            }
        }
        true
    }

    pub fn toggle_selected_app(&mut self, bundle_id: &str) {
        if !self.selected_bundle_ids.remove(bundle_id) {
            self.selected_bundle_ids.insert(bundle_id.to_string());
        }
    }

    pub fn matches_app(&self, bundle_id: &str) -> bool {
        match self.app_filter {
            AppFilterMode::AnyApp => true,
            AppFilterMode::OnlySelected => self.selected_bundle_ids.contains(bundle_id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_timings_match_headphone_recommendations() {
        let cfg = AppConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.mode, ActionMode::Mute);
        assert_eq!(cfg.fade_ms, 250);
        assert_eq!(cfg.restore_delay_ms, 2000);
        assert_eq!(cfg.app_filter, AppFilterMode::AnyApp);
    }

    #[test]
    fn app_filter_matches_selected_only() {
        let mut cfg = AppConfig::default();
        assert!(cfg.matches_app("com.example.dictation"));

        cfg.app_filter = AppFilterMode::OnlySelected;
        assert!(!cfg.matches_app("com.example.dictation"));

        cfg.toggle_selected_app("com.example.dictation");
        assert!(cfg.matches_app("com.example.dictation"));
        assert!(!cfg.matches_app("us.zoom.xos"));

        cfg.toggle_selected_app("com.example.dictation");
        assert!(!cfg.matches_app("com.example.dictation"));
    }

    #[test]
    fn remember_app_deduplicates_updates_lru_and_preserves_selected() {
        let mut cfg = AppConfig::default();
        assert!(cfg.remember_app("com.bytedance.inputmethod.doubaoime", "Doubao"));
        assert!(!cfg.remember_app("com.bytedance.inputmethod.doubaoime", "Doubao"));
        assert!(cfg.remember_app("com.bytedance.inputmethod.doubaoime", "豆包输入法"));
        assert_eq!(cfg.known_apps.len(), 1);
        assert_eq!(cfg.known_apps[0].display_name, "豆包输入法");

        // Ephemeral pid fallbacks are never persisted.
        assert!(!cfg.remember_app("pid:123", "123"));

        // Selected apps are never evicted when history exceeds 24 entries.
        cfg.toggle_selected_app("com.bytedance.inputmethod.doubaoime");
        for i in 0..30 {
            cfg.remember_app(&format!("com.example.app{i}"), &format!("App {i}"));
        }
        assert!(
            cfg.known_apps
                .iter()
                .any(|app| app.bundle_id == "com.bytedance.inputmethod.doubaoime")
        );
    }

    #[test]
    fn save_to_path_writes_valid_json_atomically_under_concurrency() {
        let dir = std::env::temp_dir().join(format!(
            "autopause-cfg-test-{}-{}",
            std::process::id(),
            TMP_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("config.json");

        std::thread::scope(|s| {
            for i in 0..8u32 {
                let path = path.clone();
                s.spawn(move || {
                    for step in 0..15u32 {
                        let mut cfg = AppConfig::default();
                        cfg.fade_ms = (i * 100 + step * 10).min(AppConfig::MAX_FADE_MS);
                        cfg.save_to_path(&path).expect("atomic save must succeed");
                    }
                });
            }
        });

        let raw = fs::read_to_string(&path).expect("config file should exist");
        let parsed: AppConfig =
            serde_json::from_str(&raw).expect("final config file must be valid JSON");
        assert!(parsed.fade_ms <= AppConfig::MAX_FADE_MS);

        // No leftover temp files.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
