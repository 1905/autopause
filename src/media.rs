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

#[derive(Debug, Default, Clone)]
struct PausedSession {
    paused_music: bool,
    paused_spotify: bool,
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

    /// Pauses any currently playing media sources and remembers ONLY the ones we paused.
    pub fn pause_active(&self) {
        // Preserve previously paused targets if pause_active is invoked again before resume.
        let mut session = self.session.lock().clone();

        let music_pids = running_pids_for_bundle(BUNDLE_MUSIC);
        if !session.paused_music
            && !music_pids.is_empty()
            && apple_script_is_playing(BUNDLE_MUSIC)
            && apple_script_send(BUNDLE_MUSIC, "pause")
        {
            session.paused_music = true;
        }

        let spotify_pids = running_pids_for_bundle(BUNDLE_SPOTIFY);
        if !session.paused_spotify
            && !spotify_pids.is_empty()
            && apple_script_is_playing(BUNDLE_SPOTIFY)
            && apple_script_send(BUNDLE_SPOTIFY, "pause")
        {
            session.paused_spotify = true;
        }

        // MediaRemote fallback handles browsers & other Now Playing apps (or Music/Spotify
        // if Apple Events Automation was denied).
        if session.paused_now_playing_pid.is_none() {
            if let Some(mr) = MediaRemote::get() {
                if mr.is_now_playing_active() {
                    let np_pid = mr.now_playing_pid();
                    let handled_by_explicit_app =
                        (session.paused_music && np_pid.is_some_and(|p| music_pids.contains(&p)))
                            || (session.paused_spotify
                                && np_pid.is_some_and(|p| spotify_pids.contains(&p)))
                            || ((session.paused_music || session.paused_spotify)
                                && np_pid.is_none());
                    if !handled_by_explicit_app && mr.send_command(MR_COMMAND_PAUSE) {
                        session.paused_now_playing_pid = Some(np_pid.unwrap_or(-1));
                    }
                }
            }
        }

        *self.session.lock() = session;
    }

    /// Resumes only the players that Autopause itself paused, unless the user already resumed them.
    pub fn resume_paused(&self) {
        let session = {
            let mut guard = self.session.lock();
            std::mem::take(&mut *guard)
        };

        if session.paused_music
            && !running_pids_for_bundle(BUNDLE_MUSIC).is_empty()
            && !apple_script_is_playing(BUNDLE_MUSIC)
        {
            let _ = apple_script_send(BUNDLE_MUSIC, "play");
        }

        if session.paused_spotify
            && !running_pids_for_bundle(BUNDLE_SPOTIFY).is_empty()
            && !apple_script_is_playing(BUNDLE_SPOTIFY)
        {
            let _ = apple_script_send(BUNDLE_SPOTIFY, "play");
        }

        if let Some(paused_pid) = session.paused_now_playing_pid {
            if let Some(mr) = MediaRemote::get() {
                // Only resume if the user hasn't manually resumed playback mid-duck.
                if !mr.is_now_playing_active() {
                    let same_session = if paused_pid < 0 || mr.get_pid.is_none() {
                        // PID lookup was unavailable when paused; only play if some client exists
                        // or PID API is absent altogether.
                        mr.get_pid.is_none() || mr.now_playing_pid().is_some()
                    } else {
                        // Require an exact PID match so closing a paused browser tab never sends
                        // a global MR_COMMAND_PLAY (which would launch Apple Music).
                        mr.now_playing_pid() == Some(paused_pid)
                    };
                    if same_session {
                        let _ = mr.send_command(MR_COMMAND_PLAY);
                    }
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

fn apple_script_is_playing(bundle_id: &str) -> bool {
    let script = format!("tell application id \"{bundle_id}\" to get player state as string");
    run_osascript(&script, OSASCRIPT_TIMEOUT)
        .map(|stdout| stdout.eq_ignore_ascii_case("playing"))
        .unwrap_or(false)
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

    fn is_now_playing_active(&self) -> bool {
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
        rx.recv_timeout(Duration::from_millis(250)).unwrap_or(false)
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
