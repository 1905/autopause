use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const AGENT_LABEL: &str = "com.local.autopause";
const INSTALLED_APP_EXE: &str = "/Applications/Autopause.app/Contents/MacOS/autopause";
static PLIST_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns the user LaunchAgent plist path (`~/Library/LaunchAgents/com.local.autopause.plist`).
pub fn plist_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{AGENT_LABEL}.plist")),
    )
}

/// Returns true only if the LaunchAgent plist exists AND points to an existing executable.
pub fn is_launch_at_login_enabled() -> bool {
    let Some(path) = plist_path() else {
        return false;
    };
    let Ok(xml) = fs::read_to_string(&path) else {
        return false;
    };
    extract_program_path(&xml)
        .map(|exe| Path::new(&exe).exists())
        .unwrap_or(false)
}

/// If Launch at Login is enabled and the previously recorded executable is missing or ephemeral,
/// refreshes the LaunchAgent plist when running from a real `.app` bundle.
///
/// Preserves any existing valid target so launching a development binary (`target/debug` or
/// `target/release`) never hijacks an installed `/Applications/Autopause.app` LaunchAgent.
pub fn refresh_if_enabled() {
    let Some(path) = plist_path() else {
        return;
    };
    if !path.exists() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(exe_str) = exe.to_str() else {
        return;
    };
    let current_target = fs::read_to_string(&path)
        .ok()
        .and_then(|xml| extract_program_path(&xml));
    let existing_exists = current_target
        .as_deref()
        .map(|prev| Path::new(prev).exists())
        .unwrap_or(false);

    if should_refresh_target(current_target.as_deref(), existing_exists, exe_str) {
        if let Err(err) = write_plist(&path, exe_str) {
            log::warn!("Failed to refresh LaunchAgent path: {err}");
        }
    }
}

fn should_refresh_target(
    existing_target: Option<&str>,
    existing_target_exists: bool,
    current_exe: &str,
) -> bool {
    if !is_app_bundle_executable(current_exe) {
        return false;
    }
    match existing_target {
        None => true,
        Some(prev) if prev == current_exe => false,
        Some(prev) if is_ephemeral_launch_path(prev) => true,
        Some(_) => !existing_target_exists,
    }
}

/// Enables or disables Launch at Login via a standard macOS per-user LaunchAgent plist.
/// Unlike `SMAppService`, this works reliably for both ad-hoc signed `.app` bundles and CLI builds.
pub fn set_launch_at_login(enabled: bool) -> Result<(), String> {
    let path = plist_path().ok_or_else(|| "HOME directory is not set".to_string())?;

    if !enabled {
        if path.exists() {
            fs::remove_file(&path)
                .map_err(|e| format!("Failed to remove LaunchAgent plist: {e}"))?;
        }
        return Ok(());
    }

    let exe =
        std::env::current_exe().map_err(|e| format!("Failed to locate executable: {e}"))?;
    let exe_str = exe
        .to_str()
        .ok_or_else(|| "Executable path is not valid UTF-8".to_string())?;

    // Avoid recording mounted DMG or macOS App Translocation paths that disappear on unmount/reboot.
    let target_exe = if is_ephemeral_launch_path(exe_str) {
        if Path::new(INSTALLED_APP_EXE).exists() {
            INSTALLED_APP_EXE
        } else {
            return Err(
                "Move Autopause.app to /Applications before enabling Launch at Login".to_string(),
            );
        }
    } else {
        exe_str
    };

    write_plist(&path, target_exe)
}

fn write_plist(path: &Path, executable_path: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create LaunchAgents directory: {e}"))?;
    }

    let xml = render_launch_agent_plist(executable_path);
    let seq = PLIST_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(
        ".{AGENT_LABEL}.plist.tmp.{}.{seq}",
        std::process::id()
    ));
    fs::write(&tmp, xml).map_err(|e| format!("Failed to write LaunchAgent plist: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed to install LaunchAgent plist: {e}")
    })?;
    Ok(())
}

fn is_ephemeral_launch_path(path: &str) -> bool {
    path.starts_with("/Volumes/") || path.contains("/AppTranslocation/")
}

fn is_app_bundle_executable(path: &str) -> bool {
    !is_ephemeral_launch_path(path) && path.contains(".app/Contents/MacOS/")
}

fn extract_program_path(xml: &str) -> Option<String> {
    let after_key = xml.split("<key>ProgramArguments</key>").nth(1)?;
    let after_open = after_key.split("<string>").nth(1)?;
    let raw = after_open.split("</string>").next()?;
    Some(xml_unescape(raw))
}

fn render_launch_agent_plist(executable_path: &str) -> String {
    let escaped = xml_escape(executable_path);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{AGENT_LABEL}</string>
    <key>AssociatedBundleIdentifiers</key>
    <array>
        <string>{AGENT_LABEL}</string>
    </array>
    <key>ProgramArguments</key>
    <array>
        <string>{escaped}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn xml_unescape(input: &str) -> String {
    input
        .replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_and_parses_escaped_plist() {
        let path = "/Applications/Autopause & Co.app/Contents/MacOS/autopause";
        let xml = render_launch_agent_plist(path);
        assert!(xml.contains("<string>com.local.autopause</string>"));
        assert!(xml.contains("<key>AssociatedBundleIdentifiers</key>"));
        assert!(xml.contains("Autopause &amp; Co.app"));
        assert_eq!(extract_program_path(&xml).as_deref(), Some(path));
    }

    #[test]
    fn detects_ephemeral_dmg_and_translocation_paths() {
        assert!(is_ephemeral_launch_path(
            "/Volumes/Autopause/Autopause.app/Contents/MacOS/autopause"
        ));
        assert!(is_ephemeral_launch_path(
            "/private/var/folders/xx/yy/T/AppTranslocation/1234/d/Autopause.app/Contents/MacOS/autopause"
        ));
        assert!(!is_ephemeral_launch_path(
            "/Applications/Autopause.app/Contents/MacOS/autopause"
        ));
    }

    #[test]
    fn refresh_preserves_installed_app_against_dev_binaries() {
        let installed = "/Applications/Autopause.app/Contents/MacOS/autopause";
        let dev_bin = "/Users/kass/code/autopause/target/debug/autopause";
        let moved_app = "/Users/kass/Applications/Autopause.app/Contents/MacOS/autopause";
        let dmg_app = "/Volumes/Autopause/Autopause.app/Contents/MacOS/autopause";

        // Dev binaries never overwrite LaunchAgent, even if previous target is missing.
        assert!(!should_refresh_target(Some(installed), true, dev_bin));
        assert!(!should_refresh_target(Some(installed), false, dev_bin));

        // Existing valid installed target is preserved even when launching another bundle.
        assert!(!should_refresh_target(Some(installed), true, moved_app));
        assert!(!should_refresh_target(Some(installed), true, installed));

        // Missing or ephemeral previous target refreshes to a real .app bundle.
        assert!(should_refresh_target(Some(installed), false, moved_app));
        assert!(should_refresh_target(Some(dmg_app), true, installed));
        assert!(should_refresh_target(None, false, installed));

        // Ephemeral bundle never refreshes LaunchAgent.
        assert!(!should_refresh_target(Some(installed), false, dmg_app));
    }
}
