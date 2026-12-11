//! `--demo` preview mode.
//!
//! Opens the real popover with sample data and without the audio service, so a
//! screenshot shows a chosen state and no click changes the sound or the saved
//! settings on the machine that takes it.

use std::collections::BTreeSet;

use crate::config::{ActionMode, AppFilterMode, KnownApp};
use crate::controller::{Phase, UiSnapshot};
use crate::mic_monitor::MicActivity;

pub const USAGE: &str = "\
Usage: autopause [--demo <scene>] [--appearance <light|dark>] [--screenshot <path.png>]

  --demo <scene>        Open the popover with sample data. The audio service does not start.
                        Scenes: listening, ducking, restoring, selected, off
  --appearance <mode>   Use the light or dark appearance in the demo, not the system one.
  --screenshot <path>   Render the demo popover via Metal to a PNG and exit (requires --features screenshot).";

const CHATGPT: (&str, &str) = ("com.openai.chat", "ChatGPT");
const APPLE_DICTATION: (&str, &str) = ("com.apple.inputmethod.ironwood", "Apple Dictation");
const CHROME: (&str, &str) = ("com.google.Chrome", "Google Chrome");
const ZOOM: (&str, &str) = ("us.zoom.xos", "Zoom");

/// The volume the sample headphones play at before a microphone turns on.
const SAMPLE_VOLUME_PCT: u8 = 62;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoScene {
    Listening,
    Ducking,
    Restoring,
    Selected,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoAppearance {
    Light,
    Dark,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemoOptions {
    pub scene: DemoScene,
    pub appearance: Option<DemoAppearance>,
    pub screenshot_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    MenuBar,
    Demo(DemoOptions),
}

/// Reads the command line (without the program name).
///
/// Arguments that Autopause does not know are ignored, so a launch by macOS that
/// adds its own arguments still starts the menu-bar app.
pub fn parse_args<I, S>(args: I) -> Result<Launch, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut scene = None;
    let mut appearance = None;
    let mut screenshot_path = None;

    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let arg = arg.as_ref();
        let (flag, inline_value) = match arg.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_string())),
            None => (arg, None),
        };
        if flag != "--demo" && flag != "--appearance" && flag != "--screenshot" {
            continue;
        }
        let value = inline_value
            .or_else(|| args.next().map(|next| next.as_ref().to_string()))
            .ok_or_else(|| format!("{flag} needs a value"))?;
        match flag {
            "--demo" => scene = Some(DemoScene::parse(&value)?),
            "--appearance" => appearance = Some(DemoAppearance::parse(&value)?),
            "--screenshot" => screenshot_path = Some(value),
            _ => {}
        }
    }

    match (scene, appearance, screenshot_path) {
        (Some(scene), appearance, screenshot_path) => Ok(Launch::Demo(DemoOptions {
            scene,
            appearance,
            screenshot_path,
        })),
        (None, Some(_), _) => Err("--appearance works only together with --demo".to_string()),
        (None, None, Some(_)) => Err("--screenshot works only together with --demo".to_string()),
        (None, None, None) => Ok(Launch::MenuBar),
    }
}

impl DemoAppearance {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "light" => Ok(Self::Light),
            "dark" => Ok(Self::Dark),
            other => Err(format!(
                "unknown appearance \"{other}\" (use light or dark)"
            )),
        }
    }
}

impl DemoScene {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "listening" => Ok(Self::Listening),
            "ducking" => Ok(Self::Ducking),
            "restoring" => Ok(Self::Restoring),
            "selected" => Ok(Self::Selected),
            "off" => Ok(Self::Off),
            other => Err(format!(
                "unknown demo scene \"{other}\" (use listening, ducking, restoring, selected or off)"
            )),
        }
    }

    /// The volume that was playing before the scene's microphone turned on.
    pub fn held_volume_pct(self) -> Option<u8> {
        Some(SAMPLE_VOLUME_PCT)
    }

    pub fn snapshot(self) -> UiSnapshot {
        let dictation_apps: BTreeSet<String> = [CHATGPT, APPLE_DICTATION, CHROME]
            .iter()
            .map(|(bundle_id, _)| bundle_id.to_string())
            .collect();

        let mut snapshot = UiSnapshot {
            seq: 1,
            enabled: true,
            mode: ActionMode::Mute,
            fade_ms: 250,
            restore_delay_ms: 2000,
            app_filter: AppFilterMode::AnyApp,
            selected_bundle_ids: dictation_apps,
            // Oldest first, as the service records them.
            known_apps: [ZOOM, CHROME, APPLE_DICTATION, CHATGPT]
                .iter()
                .map(|(bundle_id, name)| KnownApp {
                    bundle_id: bundle_id.to_string(),
                    display_name: name.to_string(),
                })
                .collect(),
            active_mic_apps: Vec::new(),
            phase: Phase::Listening,
            output_device_name: "WH-1000XM5".to_string(),
            output_volume_pct: Some(SAMPLE_VOLUME_PCT),
            held_volume_pct: None,
            per_process_supported: true,
            launch_at_login: true,
        };

        match self {
            Self::Listening => {}
            Self::Ducking => {
                // Generic mic state: when the exact triggering app is known at runtime
                // it displays "Muted for <App>", otherwise "Muted for mic".
                snapshot.phase = Phase::Ducking {
                    app_name: String::new(),
                };
                snapshot.output_volume_pct = Some(0);
                snapshot.held_volume_pct = Some(SAMPLE_VOLUME_PCT);
            }
            Self::Restoring => {
                snapshot.phase = Phase::Restoring {
                    app_name: String::new(),
                    remaining_ms: 1400,
                };
                snapshot.output_volume_pct = Some(0);
                snapshot.held_volume_pct = Some(SAMPLE_VOLUME_PCT);
            }
            // Zoom has the microphone, but only the dictation apps are selected:
            // the music keeps playing.
            Self::Selected => {
                snapshot.app_filter = AppFilterMode::OnlySelected;
                snapshot.active_mic_apps = vec![mic_activity(ZOOM, 5310)];
            }
            Self::Off => {
                snapshot.enabled = false;
                snapshot.phase = Phase::Disabled;
            }
        }
        snapshot
    }
}

fn mic_activity((bundle_id, name): (&str, &str), pid: i32) -> MicActivity {
    MicActivity {
        bundle_id: bundle_id.to_string(),
        display_name: name.to_string(),
        pid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Launch, String> {
        parse_args(args.iter().copied())
    }

    #[test]
    fn no_arguments_start_the_menu_bar_app() {
        assert_eq!(parse(&[]), Ok(Launch::MenuBar));
        assert_eq!(parse(&["-psn_0_12345"]), Ok(Launch::MenuBar));
    }

    #[test]
    fn demo_accepts_both_value_forms() {
        let expected = Ok(Launch::Demo(DemoOptions {
            scene: DemoScene::Ducking,
            appearance: Some(DemoAppearance::Dark),
            screenshot_path: None,
        }));
        assert_eq!(
            parse(&["--demo", "ducking", "--appearance", "dark"]),
            expected
        );
        assert_eq!(parse(&["--appearance=dark", "--demo=ducking"]), expected);
    }

    #[test]
    fn demo_without_appearance_follows_the_system() {
        assert_eq!(
            parse(&["--demo", "selected"]),
            Ok(Launch::Demo(DemoOptions {
                scene: DemoScene::Selected,
                appearance: None,
                screenshot_path: None,
            }))
        );
    }

    #[test]
    fn bad_values_are_errors() {
        assert!(parse(&["--demo"]).is_err());
        assert!(parse(&["--demo", "party"]).is_err());
        assert!(parse(&["--demo", "off", "--appearance", "sepia"]).is_err());
        assert!(parse(&["--appearance", "dark"]).is_err());
    }

    #[test]
    fn scenes_describe_the_state_they_are_named_after() {
        assert_eq!(DemoScene::Listening.snapshot().phase, Phase::Listening);
        assert!(DemoScene::Ducking.snapshot().phase.is_ducked());
        assert!(DemoScene::Restoring.snapshot().phase.is_ducked());
        assert_eq!(DemoScene::Off.snapshot().phase, Phase::Disabled);

        let selected = DemoScene::Selected.snapshot();
        assert_eq!(selected.app_filter, AppFilterMode::OnlySelected);
        let live = &selected.active_mic_apps[0].bundle_id;
        assert!(!selected.selected_bundle_ids.contains(live));
    }
}
