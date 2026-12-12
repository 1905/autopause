use std::ffi::c_void;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use libloading::Library;
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSRunningApplication;
use objc2_foundation::NSString;
use parking_lot::Mutex;

const BUNDLE_MUSIC: &str = "com.apple.Music";
const BUNDLE_SPOTIFY: &str = "com.spotify.client";

const MR_COMMAND_PLAY: u32 = 0;
const MR_COMMAND_PAUSE: u32 = 1;

const OSASCRIPT_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlayerState {
    Playing,
    Paused,
    Stopped,
    Unknown,
}

#[derive(Debug, Default, Clone)]
struct PausedSession {
    /// Running PIDs of Apple Music when Autopause paused it (ensures same instance on resume).
    paused_music_pids: Option<Vec<i32>>,
    /// Running PIDs of Spotify when Autopause paused it (ensures same instance on resume).
    paused_spotify_pids: Option<Vec<i32>>,
    /// Confirmed Now Playing PID (> 0) paused via MediaRemote.
    paused_now_playing_pid: Option<i32>,
}

/// Controls media playback for Pause mode:
/// 1. Apple Music & Spotify via Apple Events (never launches apps that aren't running).
/// 2. Optional MediaRemote.framework fallback for browser / system Now Playing sessions.
pub struct MediaController {
    session: Mutex<PausedSession>,
}

impl MediaController {
    pub fn new() -> Self {
        Self {
            session: Mutex::new(PausedSession::default()),
        }
    }

    /// Pauses any currently playing media sources and remembers ONLY the exact instances we paused.
    pub fn pause_active(&self) {
        // Preserve previously paused targets if pause_active is invoked again before resume.
        let mut session = self.session.lock().clone();

        let music_pids = running_pids_for_bundle(BUNDLE_MUSIC);
        if session.paused_music_pids.is_none()
            && !music_pids.is_empty()
            && apple_script_player_state(BUNDLE_MUSIC) == PlayerState::Playing
            && apple_script_send(BUNDLE_MUSIC, "pause")
        {
            session.paused_music_pids = Some(music_pids.clone());
        }

        let spotify_pids = running_pids_for_bundle(BUNDLE_SPOTIFY);
        if session.paused_spotify_pids.is_none()
            && !spotify_pids.is_empty()
            && apple_script_player_state(BUNDLE_SPOTIFY) == PlayerState::Playing
            && apple_script_send(BUNDLE_SPOTIFY, "pause")
        {
            session.paused_spotify_pids = Some(spotify_pids.clone());
        }

        // MediaRemote fallback handles browsers & other Now Playing apps (or Music/Spotify
        // if Apple Events Automation was denied). Require confirmed active playback AND a valid
        // positive PID so we never send blind global Play commands on resume.
        if session.paused_now_playing_pid.is_none() {
            if let Some(mr) = MediaRemote::get() {
                if mr.is_now_playing_active() == Some(true) {
                    if let Some(np_pid) = mr.now_playing_pid() {
                        let handled_by_explicit_app = (session.paused_music_pids.is_some()
                            && music_pids.contains(&np_pid))
                            || (session.paused_spotify_pids.is_some()
                                && spotify_pids.contains(&np_pid));
                        if !handled_by_explicit_app && mr.send_command(MR_COMMAND_PAUSE) {
                            session.paused_now_playing_pid = Some(np_pid);
                        }
                    }
                }
            }
        }

        *self.session.lock() = session;
    }

    /// Resumes only the exact playback sessions that Autopause itself paused,
    /// and only when they are confirmed still running and currently paused.
    pub fn resume_paused(&self) {
        let session = {
            let mut guard = self.session.lock();
            std::mem::take(&mut *guard)
        };

        if let Some(ref paused_pids) = session.paused_music_pids {
            let current_pids = running_pids_for_bundle(BUNDLE_MUSIC);
            if should_resume_scriptable_app(
                paused_pids,
                &current_pids,
                apple_script_player_state(BUNDLE_MUSIC),
            ) {
                let _ = apple_script_send(BUNDLE_MUSIC, "play");
            }
        }

        if let Some(ref paused_pids) = session.paused_spotify_pids {
            let current_pids = running_pids_for_bundle(BUNDLE_SPOTIFY);
            if should_resume_scriptable_app(
                paused_pids,
                &current_pids,
                apple_script_player_state(BUNDLE_SPOTIFY),
            ) {
                let _ = apple_script_send(BUNDLE_SPOTIFY, "play");
            }
        }

        if let Some(paused_pid) = session.paused_now_playing_pid {
            if let Some(mr) = MediaRemote::get() {
                let current_pid = mr.now_playing_pid();
                let is_playing = mr.is_now_playing_active();
                if should_resume_media_remote(
                    paused_pid,
                    is_pid_running(paused_pid),
                    current_pid,
                    is_playing,
                ) {
                    let _ = mr.send_command(MR_COMMAND_PLAY);
                }
            }
        }
    }
}

impl Drop for MediaController {
    fn drop(&mut self) {
        self.resume_paused();
    }
}

fn running_pids_for_bundle(bundle_id: &str) -> Vec<i32> {
    // Wrap in an autoreleasepool because `autopause-backend` is a long-lived std::thread.
    autoreleasepool(|_| {
        let ns_id = NSString::from_str(bundle_id);
        let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&ns_id);
        apps.iter().map(|app| app.processIdentifier()).collect()
    })
}

fn run_osascript(script: &str, timeout: Duration) -> Option<String> {
    let mut child = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(script)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let output = child.wait_with_output().ok()?;
                return Some(String::from_utf8_lossy(&output.stdout).trim().to_string());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    log::warn!("osascript timed out after {} ms", timeout.as_millis());
                    return None;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn should_resume_scriptable_app(
    paused_pids: &[i32],
    current_pids: &[i32],
    state: PlayerState,
) -> bool {
    state == PlayerState::Paused && paused_pids.iter().any(|pid| current_pids.contains(pid))
}

fn should_resume_media_remote(
    paused_pid: i32,
    pid_alive: bool,
    current_now_playing_pid: Option<i32>,
    is_now_playing_active: Option<bool>,
) -> bool {
    paused_pid > 0
        && pid_alive
        && current_now_playing_pid == Some(paused_pid)
        && is_now_playing_active == Some(false)
}

fn is_pid_running(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let res = unsafe { libc::kill(pid, 0) };
    if res == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn parse_player_state(raw: &str) -> PlayerState {
    if raw.eq_ignore_ascii_case("playing") {
        PlayerState::Playing
    } else if raw.eq_ignore_ascii_case("paused") {
        PlayerState::Paused
    } else if raw.eq_ignore_ascii_case("stopped") {
        PlayerState::Stopped
    } else {
        PlayerState::Unknown
    }
}

fn apple_script_player_state(bundle_id: &str) -> PlayerState {
    let script = format!("tell application id \"{bundle_id}\" to get player state as string");
    run_osascript(&script, OSASCRIPT_TIMEOUT)
        .map(|stdout| parse_player_state(&stdout))
        .unwrap_or(PlayerState::Unknown)
}

fn apple_script_send(bundle_id: &str, command: &str) -> bool {
    let script = format!("tell application id \"{bundle_id}\" to {command}");
    run_osascript(&script, OSASCRIPT_TIMEOUT).is_some()
}

type FnGetIsPlaying = unsafe extern "C" fn(queue: *const c_void, callback: *const c_void);
type FnGetPid = unsafe extern "C" fn(queue: *const c_void, callback: *const c_void);
type FnSendCommand = unsafe extern "C" fn(command: u32, user_info: *const c_void) -> u8;

struct MediaRemote {
    _lib: Library,
    queue: DispatchRetained<DispatchQueue>,
    get_is_playing: FnGetIsPlaying,
    get_pid: Option<FnGetPid>,
    send_command: FnSendCommand,
}

// SAFETY: The dynamically loaded MediaRemote symbols and serial GCD queue are thread-safe.
unsafe impl Send for MediaRemote {}
unsafe impl Sync for MediaRemote {}

impl MediaRemote {
    fn get() -> Option<&'static Self> {
        static INSTANCE: OnceLock<Option<MediaRemote>> = OnceLock::new();
        INSTANCE.get_or_init(Self::load).as_ref()
    }

    fn load() -> Option<Self> {
        let lib = unsafe {
            Library::new("/System/Library/PrivateFrameworks/MediaRemote.framework/MediaRemote")
                .ok()?
        };
        let get_is_playing = unsafe {
            *lib.get::<FnGetIsPlaying>(b"MRMediaRemoteGetNowPlayingApplicationIsPlaying\0")
                .ok()?
        };
        let get_pid = unsafe {
            lib.get::<FnGetPid>(b"MRMediaRemoteGetNowPlayingApplicationPID\0")
                .ok()
                .map(|sym| *sym)
        };
        let send_command = unsafe {
            *lib.get::<FnSendCommand>(b"MRMediaRemoteSendCommand\0")
                .ok()?
        };
        let queue =
            DispatchQueue::new("com.local.autopause.mediaremote", DispatchQueueAttr::SERIAL);
        Some(Self {
            _lib: lib,
            queue,
            get_is_playing,
            get_pid,
            send_command,
        })
    }

    fn is_now_playing_active(&self) -> Option<bool> {
        let (tx, rx) = mpsc::channel::<bool>();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let block = RcBlock::new(move |is_playing: u8| {
            if let Some(sender) = tx.lock().take() {
                let _ = sender.send(is_playing != 0);
            }
        });
        let queue_ptr = (&*self.queue as *const DispatchQueue).cast::<c_void>();
        let block_ptr = (&*block as *const block2::Block<dyn Fn(u8)>).cast::<c_void>();
        unsafe {
            (self.get_is_playing)(queue_ptr, block_ptr);
        }
        rx.recv_timeout(Duration::from_millis(250)).ok()
    }

    fn now_playing_pid(&self) -> Option<i32> {
        let get_pid = self.get_pid?;
        let (tx, rx) = mpsc::channel::<i32>();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let block = RcBlock::new(move |pid: i32| {
            if let Some(sender) = tx.lock().take() {
                let _ = sender.send(pid);
            }
        });
        let queue_ptr = (&*self.queue as *const DispatchQueue).cast::<c_void>();
        let block_ptr = (&*block as *const block2::Block<dyn Fn(i32)>).cast::<c_void>();
        unsafe {
            get_pid(queue_ptr, block_ptr);
        }
        rx.recv_timeout(Duration::from_millis(250))
            .ok()
            .filter(|pid| *pid > 0)
    }

    fn send_command(&self, command: u32) -> bool {
        unsafe { (self.send_command)(command, std::ptr::null()) != 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scriptable_app_resume_requires_same_pid_and_confirmed_paused_state() {
        assert!(should_resume_scriptable_app(
            &[101],
            &[101],
            PlayerState::Paused
        ));
        // Restarted app with a new PID must not be resumed.
        assert!(!should_resume_scriptable_app(
            &[101],
            &[202],
            PlayerState::Paused
        ));
        // Stopped, Playing, or Unknown (query error) must not be resumed.
        assert!(!should_resume_scriptable_app(
            &[101],
            &[101],
            PlayerState::Stopped
        ));
        assert!(!should_resume_scriptable_app(
            &[101],
            &[101],
            PlayerState::Playing
        ));
        assert!(!should_resume_scriptable_app(
            &[101],
            &[101],
            PlayerState::Unknown
        ));
    }

    #[test]
    fn media_remote_resume_requires_exact_live_pid_and_confirmed_paused_state() {
        assert!(should_resume_media_remote(500, true, Some(500), Some(false)));
        // Unknown playback state (timeout/error) must never send Play.
        assert!(!should_resume_media_remote(500, true, Some(500), None));
        // Already resumed by user.
        assert!(!should_resume_media_remote(500, true, Some(500), Some(true)));
        // Different or missing Now Playing PID.
        assert!(!should_resume_media_remote(500, true, Some(501), Some(false)));
        assert!(!should_resume_media_remote(500, true, None, Some(false)));
        // Original process exited or invalid PID.
        assert!(!should_resume_media_remote(500, false, Some(500), Some(false)));
        assert!(!should_resume_media_remote(-1, true, Some(-1), Some(false)));
    }
}
