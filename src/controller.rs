use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::config::{ActionMode, AppConfig, AppFilterMode, KnownApp};
use crate::launch_agent::{is_launch_at_login_enabled, refresh_if_enabled, set_launch_at_login};
use crate::media::MediaController;
use crate::mic_monitor::{
    CoreAudioRestartWatcher, MicActivity, MicObservation, MicSnapshot, default_output_device_name,
    poll_mic_activity,
};
use crate::volume::VolumeController;

/// Minimum continuous microphone duration before applying duck/pause (filters out short audio blips).
pub const BLIP_DEBOUNCE_MS: u64 = 50;

/// Background polling interval for CoreAudio process input state.
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Debounce delay for slider-drag config writes (committed immediately on release, popover close, or quit).
const CONFIG_DEBOUNCE_DELAY: Duration = Duration::from_millis(300);

/// Maximum consecutive unavailable CoreAudio polls (~3 s) before bounded fallback recovery.
const MAX_UNAVAILABLE_HOLD_POLLS: u32 = 60;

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

struct ConfigSaveState {
    latest_rev: u64,
    pending: Option<(u64, AppConfig)>,
    not_before: Option<Instant>,
    shutdown: bool,
}

/// Serializes all `config.json` writes onto a single worker thread with monotonic revision
/// ordering, preventing concurrent temp-file races, JSON corruption, and stale-write rollbacks.
struct ConfigSaver {
    state: Arc<(Mutex<ConfigSaveState>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl ConfigSaver {
    fn start(target_path: Option<PathBuf>) -> Self {
        let state = Arc::new((
            Mutex::new(ConfigSaveState {
                latest_rev: 0,
                pending: None,
                not_before: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let worker_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("autopause-config-saver".to_string())
            .spawn(move || Self::worker_loop(worker_state, target_path))
            .expect("failed to spawn autopause config-saver thread");

        Self {
            state,
            worker: Mutex::new(Some(handle)),
        }
    }

    /// Enqueues a configuration revision for serialized disk persistence.
    /// Older revisions (`rev <= latest_rev`) are rejected so stale snapshots can never revert newer edits.
    fn schedule(&self, rev: u64, config: AppConfig, delay: Duration) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock();
        if rev <= guard.latest_rev {
            return;
        }
        guard.latest_rev = rev;
        guard.pending = Some((rev, config));
        let deadline = Instant::now() + delay;
        guard.not_before = Some(match guard.not_before {
            Some(existing) if delay.is_zero() => existing.min(deadline),
            _ => deadline,
        });
        cvar.notify_one();
    }

    /// Forces any debounced configuration edit (e.g. an interrupted slider drag) to write immediately.
    fn flush(&self) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock.lock();
        if guard.pending.is_some() {
            guard.not_before = Some(Instant::now());
            cvar.notify_one();
        }
    }

    /// Flushes any pending configuration write and joins the persistence thread cleanly.
    fn flush_and_shutdown(&self) {
        {
            let (lock, cvar) = &*self.state;
            let mut guard = lock.lock();
            guard.shutdown = true;
            if guard.pending.is_some() {
                guard.not_before = Some(Instant::now());
            }
            cvar.notify_one();
        }
        if let Some(handle) = self.worker.lock().take() {
            let _ = handle.join();
        }
    }

    fn worker_loop(
        state: Arc<(Mutex<ConfigSaveState>, Condvar)>,
        target_path: Option<PathBuf>,
    ) {
        let (lock, cvar) = &*state;
        loop {
            let to_write = {
                let mut guard = lock.lock();
                loop {
                    if let Some((_rev, _)) = &guard.pending {
                        let now = Instant::now();
                        if let Some(deadline) = guard.not_before {
                            if !guard.shutdown && deadline > now {
                                let _ = cvar.wait_until(&mut guard, deadline);
                                continue;
                            }
                        }
                        guard.not_before = None;
                        break guard.pending.take().map(|(_, cfg)| cfg);
                    }
                    if guard.shutdown {
                        return;
                    }
                    cvar.wait(&mut guard);
                }
            };

            if let Some(cfg) = to_write {
                if let Some(ref path) = target_path {
                    let _ = cfg.save_to_path(path);
                } else {
                    cfg.save();
                }
            }
        }
    }
}

struct Inner {
    seq: u64,
    config_rev: u64,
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

    fn next_config_rev(&mut self) -> u64 {
        self.config_rev = self.config_rev.wrapping_add(1).max(1);
        self.config_rev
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
    config_saver: ConfigSaver,
    restart_watcher: CoreAudioRestartWatcher,
    stop_flag: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    cmd_worker: Mutex<Option<JoinHandle<()>>>,
}

impl AutopauseService {
    pub fn start() -> Arc<Self> {
        refresh_if_enabled();
        let config = AppConfig::load();
        let restart_watcher = CoreAudioRestartWatcher::register();
        let volume = Arc::new(VolumeController::new());
        volume.sample_idle_volume();
        let output_volume_pct = volume.current_output_volume().map(to_pct);
        let output_device_name =
            default_output_device_name().unwrap_or_else(|| "System Output".to_string());
        let launch_at_login = is_launch_at_login_enabled();
        let initial_per_process = match poll_mic_activity() {
            MicObservation::Available(snap) => snap.per_process,
            MicObservation::Unavailable { per_process } => per_process,
        };

        let (cmd_tx, cmd_rx) = mpsc::channel::<BackendCommand>();

        let inner = Arc::new(Mutex::new(Inner {
            seq: 1,
            config_rev: 0,
            config,
            machine: StateMachine::new(Duration::from_millis(BLIP_DEBOUNCE_MS)),
            last_mic: MicSnapshot {
                per_process: initial_per_process,
                active_apps: Vec::new(),
            },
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
            config_saver: ConfigSaver::start(None),
            restart_watcher,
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

    /// Flushes any debounced configuration edits (e.g. a slider drag interrupted by Escape/blur).
    pub fn flush_config(&self) {
        self.config_saver.flush();
    }

    /// Stops background monitoring, drains all media/volume restorations unconditionally,
    /// and flushes any pending configuration writes before exit.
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
        // Always consume backend ownership records independently of state-machine state,
        // because a queued Restore could have been dropped when `stop_flag` was set.
        self.media.resume_paused();
        self.volume.restore_immediate();
        self.config_saver.flush_and_shutdown();
    }

    fn mutate_config(&self, f: impl FnOnce(&mut AppConfig)) {
        self.mutate_config_opts(true, f);
    }

    fn mutate_config_opts(&self, persist: bool, f: impl FnOnce(&mut AppConfig)) {
        let (rev, cfg_clone, snapshot) = {
            let mut guard = self.inner.lock();
            f(&mut guard.config);
            guard.config.clamp();

            let now = Instant::now();
            let trigger = matching_trigger_app(&guard.last_mic, &guard.config);
            let cfg_clone = guard.config.clone();
            let cmds = guard.machine.tick(now, trigger.as_deref(), &cfg_clone);
            guard.enqueue_commands(&cmds);

            let rev = guard.next_config_rev();
            let snapshot = guard.next_snapshot(now);
            (rev, cfg_clone, snapshot)
        };

        // Always enqueue onto the serialized config-saver worker (debounced while dragging sliders,
        // immediate on release or toggle) so no edit is ever lost or raced.
        let delay = if persist {
            Duration::ZERO
        } else {
            CONFIG_DEBOUNCE_DELAY
        };
        self.config_saver.schedule(rev, cfg_clone, delay);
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
        let mut last_restart_gen = self.restart_watcher.generation();
        let mut consecutive_unavailable: u32 = 0;
        let mut prev_active_bundle_ids: BTreeSet<String> = BTreeSet::new();
        let mut prev_snapshot: Option<UiSnapshot> = None;

        while !self.stop_flag.load(Ordering::Relaxed) {
            let now = Instant::now();

            // Detect `coreaudiod` restarts and invalidate stale cached device/volume state.
            let restart_gen = self.restart_watcher.generation();
            let coreaudio_restarted = restart_gen != last_restart_gen;
            if coreaudio_restarted {
                last_restart_gen = restart_gen;
                log::info!("CoreAudio service restarted; refreshing cached device state");
                self.volume.on_coreaudio_restarted();
            }

            let observation = poll_mic_activity();

            let refreshed_output = if coreaudio_restarted
                || now.saturating_duration_since(last_device_refresh)
                    >= Duration::from_millis(1200)
            {
                last_device_refresh = now;
                default_output_device_name()
            } else {
                None
            };

            let should_read_volume = coreaudio_restarted
                || self.volume.is_ducking()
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

                let mut config_to_save: Option<(u64, AppConfig)> = None;

                match observation {
                    MicObservation::Available(mic) => {
                        consecutive_unavailable = 0;
                        if mic.per_process {
                            let before_known = guard.config.known_apps.clone();
                            let current_active_ids: BTreeSet<String> = mic
                                .active_apps
                                .iter()
                                .map(|app| app.bundle_id.clone())
                                .collect();
                            for app in &mic.active_apps {
                                // Only update LRU recency on newly activated apps, newly discovered
                                // apps, or display-name updates so simultaneous mic apps never churn
                                // `known_apps` and trigger continuous disk writes.
                                let newly_active = !prev_active_bundle_ids.contains(&app.bundle_id);
                                let existing = guard
                                    .config
                                    .known_apps
                                    .iter()
                                    .find(|k| k.bundle_id == app.bundle_id);
                                let needs_update = newly_active
                                    || existing.is_none()
                                    || (!app.display_name.is_empty()
                                        && existing
                                            .is_some_and(|k| k.display_name != app.display_name));
                                if needs_update {
                                    guard
                                        .config
                                        .remember_app(&app.bundle_id, &app.display_name);
                                }
                            }
                            prev_active_bundle_ids = current_active_ids;
                            if guard.config.known_apps != before_known {
                                let rev = guard.next_config_rev();
                                config_to_save = Some((rev, guard.config.clone()));
                            }
                        } else {
                            prev_active_bundle_ids.clear();
                        }

                        guard.last_mic = mic;
                        let trigger = matching_trigger_app(&guard.last_mic, &guard.config);
                        let cfg_clone = guard.config.clone();
                        let cmds = guard.machine.tick(now, trigger.as_deref(), &cfg_clone);
                        guard.enqueue_commands(&cmds);
                    }
                    MicObservation::Unavailable { per_process } => {
                        guard.last_mic.per_process = per_process;
                        consecutive_unavailable = consecutive_unavailable.saturating_add(1);
                        if consecutive_unavailable == 1 {
                            log::warn!(
                                "CoreAudio microphone query transiently unavailable; holding state"
                            );
                        }
                        if consecutive_unavailable >= MAX_UNAVAILABLE_HOLD_POLLS {
                            // Bounded recovery after sustained CoreAudio outage (~3 s) so audio
                            // is never stuck muted indefinitely.
                            guard.last_mic.active_apps.clear();
                            prev_active_bundle_ids.clear();
                            let cfg_clone = guard.config.clone();
                            let cmds = guard.machine.tick(now, None, &cfg_clone);
                            guard.enqueue_commands(&cmds);
                        }
                    }
                }

                let is_idle = guard.machine.is_idle();
                let snapshot = guard.next_snapshot(now);
                (is_idle, config_to_save, snapshot)
            };

            // Schedule serialized disk persistence & perform CoreAudio idle sampling/retries
            // strictly OUTSIDE `self.inner.lock()`.
            if let Some((rev, cfg)) = config_to_save {
                self.config_saver.schedule(rev, cfg, Duration::ZERO);
            }
            if should_sample_idle
                && now.saturating_duration_since(last_vol_sample) >= Duration::from_millis(150)
            {
                last_vol_sample = now;
                self.volume.retry_pending_restores();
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
            } => {
                let _ = self.volume.duck(fade_ms);
            }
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
        return match config.app_filter {
            AppFilterMode::AnyApp => mic
                .active_apps
                .first()
                .map(|app| app.display_name.clone()),
            // Preserve the user's OnlySelected policy when per-process app identity is unavailable
            // instead of silently falling back to AnyApp behavior.
            AppFilterMode::OnlySelected => None,
        };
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

    #[test]
    fn losing_per_process_api_never_bypasses_only_selected_filter() {
        let mic = MicSnapshot {
            per_process: false,
            active_apps: vec![MicActivity {
                bundle_id: "device:42".to_string(),
                display_name: String::new(),
                pid: 0,
            }],
        };

        let mut cfg = AppConfig::default();
        cfg.app_filter = AppFilterMode::AnyApp;
        assert_eq!(matching_trigger_app(&mic, &cfg), Some(String::new()));

        cfg.app_filter = AppFilterMode::OnlySelected;
        cfg.toggle_selected_app("com.openai.chat");
        assert_eq!(matching_trigger_app(&mic, &cfg), None);
    }

    #[test]
    fn config_saver_rejects_stale_revisions_and_flushes_debounced_edits() {
        let dir = std::env::temp_dir().join(format!(
            "autopause-saver-test-{}",
            std::process::id()
        ));
        let path = dir.join("config.json");
        let _ = std::fs::remove_dir_all(&dir);

        let saver = ConfigSaver::start(Some(path.clone()));

        let mut newer = AppConfig::default();
        newer.fade_ms = 750;
        let mut stale = AppConfig::default();
        stale.fade_ms = 100;

        // Schedule newer revision with a long debounce, then attempt a stale revision immediately.
        saver.schedule(2, newer.clone(), Duration::from_secs(10));
        saver.schedule(1, stale, Duration::ZERO);

        // Flush and shut down must commit revision 2 (750 ms), never stale revision 1 (100 ms).
        saver.flush_and_shutdown();

        let raw = std::fs::read_to_string(&path).expect("config.json should be written on flush");
        let loaded: AppConfig = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(loaded.fade_ms, 750);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
