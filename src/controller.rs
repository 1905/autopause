use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::config::{ActionMode, AppConfig, AppFilterMode, KnownApp};
use crate::launch_agent::{is_launch_at_login_enabled, refresh_if_enabled, set_launch_at_login};
use crate::media::MediaController;
use crate::mic_monitor::{
    MicActivity, MicSnapshot, default_output_device_name, poll_mic_activity,
};
use crate::volume::VolumeController;

/// Minimum continuous microphone duration before applying duck/pause (filters out short audio blips).
pub const BLIP_DEBOUNCE_MS: u64 = 50;

/// Background polling interval for CoreAudio process input state.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// High-level phase reported to the status bar icon and GPUI popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Disabled,
    Listening,
    Ducking {
        app_name: String,
    },
    Restoring {
        app_name: String,
        remaining_ms: u32,
    },
}

impl Phase {
    pub fn is_ducked(&self) -> bool {
        matches!(self, Phase::Ducking { .. } | Phase::Restoring { .. })
    }
}

/// Side-effect commands produced by the pure state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendCommand {
    Duck {
        mode: ActionMode,
        fade_ms: u32,
    },
    PollDucked {
        mode: ActionMode,
        fade_ms: u32,
        in_grace: bool,
    },
    Restore {
        mode: ActionMode,
        fade_ms: u32,
    },
    RestoreImmediate {
        mode: ActionMode,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MachineState {
    Idle,
    Pending {
        since: Instant,
        app_name: String,
    },
    Active {
        app_name: String,
        applied_mode: ActionMode,
    },
    Grace {
        since: Instant,
        app_name: String,
        applied_mode: ActionMode,
    },
}

/// Pure, deterministic state machine implementing `Idle -> Pending -> Active -> Grace -> Idle`.
#[derive(Debug)]
pub struct StateMachine {
    state: MachineState,
    debounce: Duration,
}

impl StateMachine {
    pub fn new(debounce: Duration) -> Self {
        Self {
            state: MachineState::Idle,
            debounce,
        }
    }

    pub fn is_idle(&self) -> bool {
        matches!(self.state, MachineState::Idle)
    }

    pub fn phase(&self, now: Instant, config: &AppConfig) -> Phase {
        if !config.enabled {
            return Phase::Disabled;
        }
        match &self.state {
            MachineState::Idle | MachineState::Pending { .. } => Phase::Listening,
            MachineState::Active { app_name, .. } => Phase::Ducking {
                app_name: app_name.clone(),
            },
            MachineState::Grace {
                since, app_name, ..
            } => {
                let delay = Duration::from_millis(config.restore_delay_ms as u64);
                let elapsed = now.saturating_duration_since(*since);
                let remaining = delay.saturating_sub(elapsed).as_millis() as u32;
                Phase::Restoring {
                    app_name: app_name.clone(),
                    remaining_ms: remaining,
                }
            }
        }
    }

    /// Advances the state machine based on the latest microphone observation and config.
    pub fn tick(
        &mut self,
        now: Instant,
        trigger_app: Option<&str>,
        config: &AppConfig,
    ) -> Vec<BackendCommand> {
        let mut cmds = Vec::new();

        if !config.enabled {
            match std::mem::replace(&mut self.state, MachineState::Idle) {
                MachineState::Active { applied_mode, .. }
                | MachineState::Grace { applied_mode, .. } => {
                    cmds.push(BackendCommand::Restore {
                        mode: applied_mode,
                        fade_ms: config.fade_ms,
                    });
                }
                MachineState::Idle | MachineState::Pending { .. } => {}
            }
            return cmds;
        }

        // If the user switched mode (Mute <-> Pause) while currently ducked, swap cleanly
        // and return without issuing a redundant PollDucked on the same tick.
        match &mut self.state {
            MachineState::Active {
                applied_mode,
                app_name,
            } if *applied_mode != config.mode => {
                let old_mode = *applied_mode;
                cmds.push(BackendCommand::Restore {
                    mode: old_mode,
                    fade_ms: config.fade_ms,
                });
                if let Some(app) = trigger_app {
                    *applied_mode = config.mode;
                    *app_name = app.to_string();
                    cmds.push(BackendCommand::Duck {
                        mode: config.mode,
                        fade_ms: config.fade_ms,
                    });
                } else {
                    self.state = MachineState::Idle;
                }
                return cmds;
            }
            MachineState::Grace { applied_mode, .. } if *applied_mode != config.mode => {
                let old_mode = *applied_mode;
                self.state = MachineState::Idle;
                cmds.push(BackendCommand::Restore {
                    mode: old_mode,
                    fade_ms: config.fade_ms,
                });
                return cmds;
            }
            _ => {}
        }

        match (&self.state, trigger_app) {
            (MachineState::Idle, Some(app)) => {
                if self.debounce.is_zero() {
                    self.state = MachineState::Active {
                        app_name: app.to_string(),
                        applied_mode: config.mode,
                    };
                    cmds.push(BackendCommand::Duck {
                        mode: config.mode,
                        fade_ms: config.fade_ms,
                    });
                } else {
                    self.state = MachineState::Pending {
                        since: now,
                        app_name: app.to_string(),
                    };
                }
            }
            (MachineState::Idle, None) => {}

            (MachineState::Pending { since, .. }, Some(app)) => {
                if now.saturating_duration_since(*since) >= self.debounce {
                    self.state = MachineState::Active {
                        app_name: app.to_string(),
                        applied_mode: config.mode,
                    };
                    cmds.push(BackendCommand::Duck {
                        mode: config.mode,
                        fade_ms: config.fade_ms,
                    });
                }
            }
            (MachineState::Pending { .. }, None) => {
                self.state = MachineState::Idle;
            }

            (
                MachineState::Active {
                    applied_mode,
                    app_name,
                },
                Some(app),
            ) => {
                let mode = *applied_mode;
                if app_name != app {
                    self.state = MachineState::Active {
                        app_name: app.to_string(),
                        applied_mode: mode,
                    };
                }
                cmds.push(BackendCommand::PollDucked {
                    mode,
                    fade_ms: config.fade_ms,
                    in_grace: false,
                });
            }
            (
                MachineState::Active {
                    app_name,
                    applied_mode,
                },
                None,
            ) => {
                let mode = *applied_mode;
                if config.restore_delay_ms == 0 {
                    self.state = MachineState::Idle;
                    cmds.push(BackendCommand::Restore {
                        mode,
                        fade_ms: config.fade_ms,
                    });
                } else {
                    self.state = MachineState::Grace {
                        since: now,
                        app_name: app_name.clone(),
                        applied_mode: mode,
                    };
                }
            }

            (MachineState::Grace { applied_mode, .. }, Some(app)) => {
                let mode = *applied_mode;
                self.state = MachineState::Active {
                    app_name: app.to_string(),
                    applied_mode: mode,
                };
                cmds.push(BackendCommand::PollDucked {
                    mode,
                    fade_ms: config.fade_ms,
                    in_grace: false,
                });
            }
            (
                MachineState::Grace {
                    since,
                    applied_mode,
                    ..
                },
                None,
            ) => {
                let delay = Duration::from_millis(config.restore_delay_ms as u64);
                let mode = *applied_mode;
                if now.saturating_duration_since(*since) >= delay {
                    self.state = MachineState::Idle;
                    cmds.push(BackendCommand::Restore {
                        mode,
                        fade_ms: config.fade_ms,
                    });
                } else {
                    cmds.push(BackendCommand::PollDucked {
                        mode,
                        fade_ms: config.fade_ms,
                        in_grace: true,
                    });
                }
            }
        }

        cmds
    }

    /// Forces immediate synchronous audio restoration (called on Quit).
    pub fn force_shutdown(&mut self) -> Option<BackendCommand> {
        match std::mem::replace(&mut self.state, MachineState::Idle) {
            MachineState::Active { applied_mode, .. }
            | MachineState::Grace { applied_mode, .. } => {
                Some(BackendCommand::RestoreImmediate { mode: applied_mode })
            }
            MachineState::Idle | MachineState::Pending { .. } => None,
        }
    }
}

/// Immutable snapshot read by the status bar icon and GPUI Kit popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiSnapshot {
    /// Monotonic sequence number for dropping out-of-order snapshots on the UI thread.
    pub seq: u64,
    pub enabled: bool,
    pub mode: ActionMode,
    pub fade_ms: u32,
    pub restore_delay_ms: u32,
    pub app_filter: AppFilterMode,
    pub selected_bundle_ids: BTreeSet<String>,
    pub known_apps: Vec<KnownApp>,
    pub active_mic_apps: Vec<MicActivity>,
    pub phase: Phase,
    pub output_device_name: String,
    pub output_volume_pct: Option<u8>,
    /// Pre-duck volume held by Mute mode (so the level strip stays accurate even if opened mid-duck).
    pub held_volume_pct: Option<u8>,
    pub per_process_supported: bool,
    pub launch_at_login: bool,
}

type ChangeListener = Arc<dyn Fn(&UiSnapshot) + Send + Sync>;

struct Inner {
    seq: u64,
    config: AppConfig,
    machine: StateMachine,
    last_mic: MicSnapshot,
    output_device_name: String,
    output_volume_pct: Option<u8>,
    held_volume_pct: Option<u8>,
    launch_at_login: bool,
    /// Kept inside `Inner` so state transitions and backend command enqueuing are strictly FIFO.
    cmd_tx: Option<Sender<BackendCommand>>,
    listeners: Vec<ChangeListener>,
}

impl Inner {
    fn enqueue_commands(&self, cmds: &[BackendCommand]) {
        if let Some(ref tx) = self.cmd_tx {
            for &cmd in cmds {
                let _ = tx.send(cmd);
            }
        }
    }

    fn next_snapshot(&mut self, now: Instant) -> UiSnapshot {
        self.seq = self.seq.wrapping_add(1);
        build_snapshot(self, now)
    }
}

/// Live background monitoring service coordinating CoreAudio mic detection,
/// Mute/Pause backends, persistent settings, and UI update notifications.
pub struct AutopauseService {
    inner: Arc<Mutex<Inner>>,
    volume: Arc<VolumeController>,
    media: Arc<MediaController>,
    stop_flag: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    cmd_worker: Mutex<Option<JoinHandle<()>>>,
}

impl AutopauseService {
    pub fn start() -> Arc<Self> {
        refresh_if_enabled();
        let config = AppConfig::load();
        let volume = Arc::new(VolumeController::new());
        volume.sample_idle_volume();
        let output_volume_pct = volume.current_output_volume().map(to_pct);
        let output_device_name =
            default_output_device_name().unwrap_or_else(|| "System Output".to_string());
        let launch_at_login = is_launch_at_login_enabled();

        let (cmd_tx, cmd_rx) = mpsc::channel::<BackendCommand>();

        let inner = Arc::new(Mutex::new(Inner {
            seq: 1,
            config,
            machine: StateMachine::new(Duration::from_millis(BLIP_DEBOUNCE_MS)),
            last_mic: MicSnapshot::default(),
            output_device_name,
            output_volume_pct,
            held_volume_pct: None,
            launch_at_login,
            cmd_tx: Some(cmd_tx),
            listeners: Vec::new(),
        }));

        let service = Arc::new(Self {
            inner,
            volume,
            media: Arc::new(MediaController::new()),
            stop_flag: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
            cmd_worker: Mutex::new(None),
        });

        let cmd_service = Arc::clone(&service);
        let cmd_handle = thread::Builder::new()
            .name("autopause-backend".to_string())
            .spawn(move || cmd_service.backend_loop(cmd_rx))
            .expect("failed to spawn autopause backend thread");
        *service.cmd_worker.lock() = Some(cmd_handle);

        let monitor_service = Arc::clone(&service);
        let monitor_handle = thread::Builder::new()
            .name("autopause-monitor".to_string())
            .spawn(move || monitor_service.monitor_loop())
            .expect("failed to spawn autopause monitor thread");
        *service.worker.lock() = Some(monitor_handle);

        service
    }

    pub fn subscribe(&self, listener: impl Fn(&UiSnapshot) + Send + Sync + 'static) {
        let snapshot = {
            let mut guard = self.inner.lock();
            guard.listeners.push(Arc::new(listener));
            build_snapshot(&guard, Instant::now())
        };
        self.notify_listeners(&snapshot);
    }

    pub fn snapshot(&self) -> UiSnapshot {
        let guard = self.inner.lock();
        build_snapshot(&guard, Instant::now())
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.mutate_config(|cfg| cfg.enabled = enabled);
    }

    pub fn toggle_enabled(&self) {
        self.mutate_config(|cfg| cfg.enabled = !cfg.enabled);
    }

    pub fn set_mode(&self, mode: ActionMode) {
        self.mutate_config(|cfg| cfg.mode = mode);
    }

    pub fn set_fade_ms(&self, fade_ms: u32, persist: bool) {
        self.mutate_config_opts(persist, |cfg| {
            cfg.fade_ms = fade_ms.min(AppConfig::MAX_FADE_MS);
        });
    }

    pub fn set_restore_delay_ms(&self, delay_ms: u32, persist: bool) {
        self.mutate_config_opts(persist, |cfg| {
            cfg.restore_delay_ms = delay_ms.min(AppConfig::MAX_RESTORE_DELAY_MS);
        });
    }

    pub fn set_app_filter(&self, filter: AppFilterMode) {
        self.mutate_config(|cfg| cfg.app_filter = filter);
    }

    pub fn toggle_selected_app(&self, bundle_id: &str) {
        let id = bundle_id.to_string();
        self.mutate_config(|cfg| cfg.toggle_selected_app(&id));
    }

    pub fn set_launch_at_login(&self, enabled: bool) {
        if let Err(err) = set_launch_at_login(enabled) {
            log::warn!("Launch at login update failed: {err}");
        }
        let actual = is_launch_at_login_enabled();
        let snapshot = {
            let mut guard = self.inner.lock();
            guard.launch_at_login = actual;
            guard.next_snapshot(Instant::now())
        };
        self.notify_listeners(&snapshot);
    }

    pub fn toggle_launch_at_login(&self) {
        let current = self.inner.lock().launch_at_login;
        self.set_launch_at_login(!current);
    }

    /// Stops background monitoring and synchronously restores any ducked/paused audio.
    pub fn shutdown_and_restore(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.worker.lock().take() {
            let _ = handle.join();
        }
        // Close backend command channel; `backend_loop` exits immediately on `stop_flag`.
        let cmd = {
            let mut guard = self.inner.lock();
            guard.cmd_tx.take();
            guard.machine.force_shutdown()
        };
        if let Some(handle) = self.cmd_worker.lock().take() {
            let _ = handle.join();
        }
        if let Some(cmd) = cmd {
            self.execute_command(cmd);
        }
        if self.volume.is_ducking() {
            self.volume.restore_immediate();
        }
    }

    fn mutate_config(&self, f: impl FnOnce(&mut AppConfig)) {
        self.mutate_config_opts(true, f);
    }

    fn mutate_config_opts(&self, persist: bool, f: impl FnOnce(&mut AppConfig)) {
        let (config_to_save, snapshot) = {
            let mut guard = self.inner.lock();
            f(&mut guard.config);
            guard.config.clamp();

            let now = Instant::now();
            let trigger = matching_trigger_app(&guard.last_mic, &guard.config);
            let cfg_clone = guard.config.clone();
            let cmds = guard.machine.tick(now, trigger.as_deref(), &cfg_clone);
            guard.enqueue_commands(&cmds);

            let snapshot = guard.next_snapshot(now);
            (persist.then_some(cfg_clone), snapshot)
        };

        // Persist config outside the lock so disk I/O never stalls background or UI locks.
        if let Some(cfg) = config_to_save {
            cfg.save();
        }
        self.notify_listeners(&snapshot);
    }

    fn backend_loop(&self, rx: Receiver<BackendCommand>) {
        while let Ok(mut cmd) = rx.recv() {
            if self.stop_flag.load(Ordering::Relaxed) {
                break;
            }
            // Coalesce redundant queued PollDucked ticks if a newer command is already waiting.
            while matches!(cmd, BackendCommand::PollDucked { .. }) {
                match rx.try_recv() {
                    Ok(newer) => {
                        if self.stop_flag.load(Ordering::Relaxed) {
                            return;
                        }
                        cmd = newer;
                    }
                    Err(_) => break,
                }
            }
            self.execute_command(cmd);
        }
    }

    fn monitor_loop(&self) {
        let mut last_device_refresh = Instant::now()
            .checked_sub(Duration::from_secs(5))
            .unwrap_or_else(Instant::now);
        let mut last_vol_sample = Instant::now()
            .checked_sub(Duration::from_secs(5))
            .unwrap_or_else(Instant::now);
        let mut prev_snapshot: Option<UiSnapshot> = None;

        while !self.stop_flag.load(Ordering::Relaxed) {
            let now = Instant::now();
            let mic = poll_mic_activity();

            let refreshed_output = if now.saturating_duration_since(last_device_refresh)
                >= Duration::from_millis(1200)
            {
                last_device_refresh = now;
                default_output_device_name()
            } else {
                None
            };

            let should_read_volume = self.volume.is_ducking()
                || now.saturating_duration_since(last_vol_sample) >= Duration::from_millis(250);
            let sampled_vol_pct = if should_read_volume {
                self.volume.current_output_volume().map(to_pct)
            } else {
                None
            };
            let held_vol_pct = self.volume.saved_volume().map(to_pct);

            let (should_sample_idle, config_to_save, snapshot) = {
                let mut guard = self.inner.lock();
                if let Some(name) = refreshed_output {
                    guard.output_device_name = name;
                }
                if should_read_volume {
                    guard.output_volume_pct = sampled_vol_pct;
                }
                guard.held_volume_pct = held_vol_pct;

                let mut config_dirty = false;
                if mic.per_process {
                    for app in &mic.active_apps {
                        if guard
                            .config
                            .remember_app(&app.bundle_id, &app.display_name)
                        {
                            config_dirty = true;
                        }
                    }
                }
                let config_to_save = config_dirty.then(|| guard.config.clone());

                guard.last_mic = mic;
                let trigger = matching_trigger_app(&guard.last_mic, &guard.config);
                let cfg_clone = guard.config.clone();
                let cmds = guard.machine.tick(now, trigger.as_deref(), &cfg_clone);
                guard.enqueue_commands(&cmds);

                let is_idle = guard.machine.is_idle();
                let snapshot = guard.next_snapshot(now);
                (is_idle, config_to_save, snapshot)
            };

            // Run disk persistence & idle volume sampling strictly OUTSIDE `self.inner.lock()`.
            if let Some(cfg) = config_to_save {
                cfg.save();
            }
            if should_sample_idle
                && now.saturating_duration_since(last_vol_sample) >= Duration::from_millis(250)
            {
                last_vol_sample = now;
                self.volume.sample_idle_volume();
            } else if should_read_volume && !should_sample_idle {
                last_vol_sample = now;
            }

            let changed = match &prev_snapshot {
                None => true,
                Some(prev) => snapshot_visually_changed(prev, &snapshot),
            };
            if changed {
                self.notify_listeners(&snapshot);
                prev_snapshot = Some(snapshot);
            }

            thread::sleep(POLL_INTERVAL);
        }
    }

    fn execute_command(&self, cmd: BackendCommand) {
        match cmd {
            BackendCommand::Duck {
                mode: ActionMode::Mute,
                fade_ms,
            } => self.volume.duck(fade_ms),
            BackendCommand::Duck {
                mode: ActionMode::Pause,
                ..
            } => self.media.pause_active(),
            BackendCommand::PollDucked {
                mode: ActionMode::Mute,
                fade_ms,
                in_grace,
            } => self.volume.poll_while_ducked(fade_ms, in_grace),
            BackendCommand::PollDucked {
                mode: ActionMode::Pause,
                ..
            } => {}
            BackendCommand::Restore {
                mode: ActionMode::Mute,
                fade_ms,
            } => self.volume.restore(fade_ms),
            BackendCommand::Restore {
                mode: ActionMode::Pause,
                ..
            } => self.media.resume_paused(),
            BackendCommand::RestoreImmediate {
                mode: ActionMode::Mute,
            } => self.volume.restore_immediate(),
            BackendCommand::RestoreImmediate {
                mode: ActionMode::Pause,
            } => self.media.resume_paused(),
        }
    }

    fn notify_listeners(&self, snapshot: &UiSnapshot) {
        let listeners: Vec<ChangeListener> = self.inner.lock().listeners.clone();
        for listener in listeners {
            listener(snapshot);
        }
    }
}

fn to_pct(vol: f32) -> u8 {
    (vol * 100.0).round().clamp(0.0, 100.0) as u8
}

fn matching_trigger_app(mic: &MicSnapshot, config: &AppConfig) -> Option<String> {
    if !mic.per_process {
        return mic
            .active_apps
            .first()
            .map(|app| app.display_name.clone());
    }
    mic.active_apps
        .iter()
        .find(|app| config.matches_app(&app.bundle_id))
        .map(|app| app.display_name.clone())
}

fn build_snapshot(inner: &Inner, now: Instant) -> UiSnapshot {
    UiSnapshot {
        seq: inner.seq,
        enabled: inner.config.enabled,
        mode: inner.config.mode,
        fade_ms: inner.config.fade_ms,
        restore_delay_ms: inner.config.restore_delay_ms,
        app_filter: inner.config.app_filter,
        selected_bundle_ids: inner.config.selected_bundle_ids.clone(),
        known_apps: inner.config.known_apps.clone(),
        active_mic_apps: inner.last_mic.active_apps.clone(),
        phase: inner.machine.phase(now, &inner.config),
        output_device_name: inner.output_device_name.clone(),
        output_volume_pct: inner.output_volume_pct,
        held_volume_pct: inner.held_volume_pct,
        per_process_supported: inner.last_mic.per_process,
        launch_at_login: inner.launch_at_login,
    }
}

/// Coalesces tiny countdown jitter while ensuring smooth 0.1s countdown and live volume updates.
fn snapshot_visually_changed(a: &UiSnapshot, b: &UiSnapshot) -> bool {
    if a.enabled != b.enabled
        || a.mode != b.mode
        || a.fade_ms != b.fade_ms
        || a.restore_delay_ms != b.restore_delay_ms
        || a.app_filter != b.app_filter
        || a.selected_bundle_ids != b.selected_bundle_ids
        || a.known_apps != b.known_apps
        || a.active_mic_apps != b.active_mic_apps
        || a.output_device_name != b.output_device_name
        || a.output_volume_pct != b.output_volume_pct
        || a.held_volume_pct != b.held_volume_pct
        || a.per_process_supported != b.per_process_supported
        || a.launch_at_login != b.launch_at_login
    {
        return true;
    }

    match (&a.phase, &b.phase) {
        (
            Phase::Restoring {
                app_name: a_app,
                remaining_ms: a_ms,
            },
            Phase::Restoring {
                app_name: b_app,
                remaining_ms: b_ms,
            },
        ) => a_app != b_app || (a_ms / 100) != (b_ms / 100),
        _ => a.phase != b.phase,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_short_blip_below_debounce() {
        let mut sm = StateMachine::new(Duration::from_millis(50));
        let cfg = AppConfig::default();
        let t0 = Instant::now();

        assert!(sm.tick(t0, Some("Dictation"), &cfg).is_empty());
        assert_eq!(sm.phase(t0, &cfg), Phase::Listening);
        assert!(!sm.is_idle());

        assert!(
            sm.tick(t0 + Duration::from_millis(30), Some("Dictation"), &cfg)
                .is_empty()
        );
        assert!(
            sm.tick(t0 + Duration::from_millis(40), None, &cfg)
                .is_empty()
        );
        assert!(sm.is_idle());
        assert_eq!(
            sm.phase(t0 + Duration::from_millis(40), &cfg),
            Phase::Listening
        );
    }

    #[test]
    fn full_lifecycle_idle_active_grace_idle() {
        let mut sm = StateMachine::new(Duration::from_millis(50));
        let mut cfg = AppConfig::default();
        cfg.mode = ActionMode::Mute;
        cfg.fade_ms = 250;
        cfg.restore_delay_ms = 2000;

        let t0 = Instant::now();
        assert!(sm.tick(t0, Some("Apple Dictation"), &cfg).is_empty());

        let t1 = t0 + Duration::from_millis(60);
        let cmds = sm.tick(t1, Some("Apple Dictation"), &cfg);
        assert_eq!(
            cmds,
            vec![BackendCommand::Duck {
                mode: ActionMode::Mute,
                fade_ms: 250
            }]
        );
        assert_eq!(
            sm.phase(t1, &cfg),
            Phase::Ducking {
                app_name: "Apple Dictation".into()
            }
        );

        let t2 = t1 + Duration::from_millis(500);
        assert!(sm.tick(t2, None, &cfg).is_empty());
        assert!(matches!(sm.phase(t2, &cfg), Phase::Restoring { .. }));

        let t3 = t2 + Duration::from_millis(1000);
        assert_eq!(
            sm.tick(t3, None, &cfg),
            vec![BackendCommand::PollDucked {
                mode: ActionMode::Mute,
                fade_ms: 250,
                in_grace: true,
            }]
        );

        let t4 = t2 + Duration::from_millis(2000);
        assert_eq!(
            sm.tick(t4, None, &cfg),
            vec![BackendCommand::Restore {
                mode: ActionMode::Mute,
                fade_ms: 250
            }]
        );
        assert_eq!(sm.phase(t4, &cfg), Phase::Listening);
        assert!(sm.is_idle());
    }

    #[test]
    fn mic_reactivation_during_grace_does_not_reapply_duck() {
        let mut sm = StateMachine::new(Duration::from_millis(50));
        let mut cfg = AppConfig::default();
        cfg.mode = ActionMode::Pause;
        cfg.restore_delay_ms = 2000;

        let t0 = Instant::now();
        sm.tick(t0, Some("Doubao IME"), &cfg);
        let cmds = sm.tick(t0 + Duration::from_millis(60), Some("Doubao IME"), &cfg);
        assert_eq!(
            cmds,
            vec![BackendCommand::Duck {
                mode: ActionMode::Pause,
                fade_ms: cfg.fade_ms
            }]
        );

        let t_grace = t0 + Duration::from_millis(500);
        sm.tick(t_grace, None, &cfg);

        let t_resume = t_grace + Duration::from_millis(600);
        let cmds = sm.tick(t_resume, Some("Doubao IME"), &cfg);
        assert_eq!(
            cmds,
            vec![BackendCommand::PollDucked {
                mode: ActionMode::Pause,
                fade_ms: cfg.fade_ms,
                in_grace: false,
            }]
        );
        assert_eq!(
            sm.phase(t_resume, &cfg),
            Phase::Ducking {
                app_name: "Doubao IME".into()
            }
        );
    }

    #[test]
    fn disabling_or_quitting_while_ducked_restores_audio() {
        let mut sm = StateMachine::new(Duration::from_millis(0));
        let mut cfg = AppConfig::default();
        let t0 = Instant::now();

        assert_eq!(
            sm.tick(t0, Some("Dictation"), &cfg),
            vec![BackendCommand::Duck {
                mode: ActionMode::Mute,
                fade_ms: cfg.fade_ms
            }]
        );

        cfg.enabled = false;
        assert_eq!(
            sm.tick(t0 + Duration::from_millis(200), Some("Dictation"), &cfg),
            vec![BackendCommand::Restore {
                mode: ActionMode::Mute,
                fade_ms: cfg.fade_ms
            }]
        );
        assert_eq!(
            sm.phase(t0 + Duration::from_millis(200), &cfg),
            Phase::Disabled
        );

        cfg.enabled = true;
        sm.tick(t0 + Duration::from_millis(300), Some("Dictation"), &cfg);
        assert_eq!(
            sm.force_shutdown(),
            Some(BackendCommand::RestoreImmediate {
                mode: ActionMode::Mute
            })
        );
    }

    #[test]
    fn switching_mode_while_active_swaps_cleanly_or_returns_idle_when_mic_stopped() {
        let mut sm = StateMachine::new(Duration::from_millis(0));
        let mut cfg = AppConfig::default();
        cfg.mode = ActionMode::Mute;
        let t0 = Instant::now();

        sm.tick(t0, Some("Dictation"), &cfg);

        cfg.mode = ActionMode::Pause;
        let cmds = sm.tick(t0 + Duration::from_millis(50), Some("Dictation"), &cfg);
        assert_eq!(
            cmds,
            vec![
                BackendCommand::Restore {
                    mode: ActionMode::Mute,
                    fade_ms: cfg.fade_ms
                },
                BackendCommand::Duck {
                    mode: ActionMode::Pause,
                    fade_ms: cfg.fade_ms
                },
            ]
        );

        // Switching mode on the same tick that the mic stopped restores old mode and goes Idle
        // without issuing a spurious Duck on the new mode.
        cfg.mode = ActionMode::Mute;
        let cmds = sm.tick(t0 + Duration::from_millis(100), None, &cfg);
        assert_eq!(
            cmds,
            vec![BackendCommand::Restore {
                mode: ActionMode::Pause,
                fade_ms: cfg.fade_ms
            }]
        );
        assert!(sm.is_idle());
    }
}
