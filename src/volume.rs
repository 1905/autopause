use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectHasProperty, AudioObjectID, AudioObjectIsPropertySettable,
    AudioObjectPropertyAddress, AudioObjectSetPropertyData, kAudioDevicePropertyMute,
    kAudioDevicePropertyVolumeScalar, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeOutput,
};
use parking_lot::Mutex;

use crate::mic_monitor::{
    device_id_for_uid, device_nominal_sample_rate, device_uid, get_default_output_device,
    is_bluetooth_device,
};

/// `kAudioHardwareServiceDeviceProperty_VirtualMainVolume` (`'vmvc'`).
/// Supported by macOS CoreAudio HAL for Bluetooth headphones (e.g. Sony WH-1000XM4/XM5),
/// AirPods, and built-in speakers.
const SELECTOR_VIRTUAL_MAIN_VOLUME: u32 = u32::from_be_bytes(*b"vmvc");

const FADE_STEP_MS: u64 = 16;

/// Settle window after a confirmed Bluetooth sample-rate transition (A2DP <-> HFP).
/// Only during a confirmed profile switch do we re-assert silence so Bluetooth profile
/// volume resets don't leak audio or falsely trip manual-override detection.
const BT_PROFILE_SETTLE_WINDOW: Duration = Duration::from_millis(800);

/// Manual override threshold for non-Bluetooth scalar devices (catches a single macOS
/// 1/16 volume step of 0.0625 as well as fine quarter-steps).
const NON_BT_OVERRIDE_THRESHOLD: f32 = 0.025;

/// Manual override threshold for Bluetooth devices (catches a single 1/16 AVRCP step of 0.0625).
const BT_OVERRIDE_THRESHOLD: f32 = 0.04;

/// Readback verification tolerance on restore (exceeds 16-step Bluetooth AVRCP quantization 0.0625).
const RESTORE_VERIFY_TOLERANCE: f32 = 0.08;

/// Freshness limit for pre-dictation Bluetooth A2DP idle volume samples.
const IDLE_SAMPLE_MAX_AGE: Duration = Duration::from_millis(2500);

/// Maximum lifetime for retrying a failed restoration on a disconnected device.
const PENDING_RESTORE_TTL: Duration = Duration::from_secs(30 * 60);

/// Outcome of requesting a volume duck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuckOutcome {
    /// A controllable output device was acquired and ducked (or was already silent).
    Applied,
    /// Output device was missing, had no controllable property, or failed volume/mute readback.
    /// The controller marks ducking pending and retries on subsequent active polls.
    PendingOutput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MuteState {
    Unsupported,
    Unmuted,
    Muted,
    ReadError,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum VolumeStrategy {
    VirtualMain,
    MasterScalar,
    /// Preserves custom L/R stereo balance ratios (`left_ratio`, `right_ratio` in `0.0..=1.0`).
    StereoChannels {
        left_ratio: f32,
        right_ratio: f32,
    },
    HardwareMute,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DuckLifecycle {
    FadingOut,
    Ducked { settled_volume: Option<f32> },
    FadingIn,
}

#[derive(Debug, Clone)]
struct DuckRecord {
    device_id: AudioObjectID,
    device_uid: Option<String>,
    is_bluetooth: bool,
    strategy: VolumeStrategy,
    saved_volume: f32,
    was_already_silent: bool,
    user_overrode: bool,
    /// True ONLY when Autopause itself asserted (or caused the driver to assert at 0.0)
    /// `kAudioDevicePropertyMute = 1`. We never clear a mute applied independently by the user.
    we_asserted_mute: bool,
    last_sample_rate: Option<f64>,
    last_profile_switch_at: Option<Instant>,
    lifecycle: DuckLifecycle,
}

impl DuckRecord {
    fn into_pending_restore(self) -> PendingRestore {
        PendingRestore {
            device_id: self.device_id,
            device_uid: self.device_uid,
            strategy: self.strategy,
            target_volume: self.saved_volume,
            we_asserted_mute: self.we_asserted_mute,
            created_at: Instant::now(),
        }
    }

    fn matches_device(&self, device_id: AudioObjectID, uid: &Option<String>) -> bool {
        if let (Some(a), Some(b)) = (&self.device_uid, uid) {
            return a == b;
        }
        self.device_id == device_id
    }
}

#[derive(Debug, Clone)]
struct PendingRestore {
    device_id: AudioObjectID,
    device_uid: Option<String>,
    strategy: VolumeStrategy,
    target_volume: f32,
    we_asserted_mute: bool,
    created_at: Instant,
}

impl PendingRestore {
    fn matches_device(&self, device_id: AudioObjectID, uid: &Option<String>) -> bool {
        if let (Some(a), Some(b)) = (&self.device_uid, uid) {
            return a == b;
        }
        self.device_id == device_id
    }
}

#[derive(Debug, Clone)]
struct IdleVolumeSample {
    device_id: AudioObjectID,
    device_uid: Option<String>,
    is_bluetooth: bool,
    strategy: VolumeStrategy,
    volume: f32,
    muted: bool,
    sample_rate: Option<f64>,
    sampled_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreAttempt {
    Confirmed,
    Failed,
}

/// Manages CoreAudio output volume fading and hardware-mute fallback for Mute mode.
pub struct VolumeController {
    state: Arc<Mutex<Option<DuckRecord>>>,
    pending_restores: Arc<Mutex<Vec<PendingRestore>>>,
    pending_duck: Arc<AtomicBool>,
    idle_sample: Mutex<Option<IdleVolumeSample>>,
    fade_gen: Arc<AtomicU64>,
    /// Serializes `(fade_gen check + CoreAudio write)` so a dying fade thread can never
    /// overwrite `restore_immediate()` or a newer `duck()` call.
    io_lock: Arc<Mutex<()>>,
}

impl VolumeController {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(None)),
            pending_restores: Arc::new(Mutex::new(Vec::new())),
            pending_duck: Arc::new(AtomicBool::new(false)),
            idle_sample: Mutex::new(None),
            fade_gen: Arc::new(AtomicU64::new(0)),
            io_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Samples the default output device's volume while the microphone is completely idle.
    /// Used specifically on Bluetooth headsets when A2DP -> HFP switches during the debounce
    /// window so we restore the pre-switch A2DP volume rather than the HFP volume.
    pub fn sample_idle_volume(&self) {
        if self.state.lock().is_some() || self.pending_duck.load(Ordering::SeqCst) {
            return;
        }
        let Some(device_id) = get_default_output_device() else {
            return;
        };
        let Some(strategy) = detect_strategy(device_id) else {
            return;
        };
        let mute_state = query_mute_state(device_id);
        if mute_state == MuteState::ReadError {
            return;
        }
        let Some(volume) = read_volume(device_id, strategy) else {
            return;
        };
        let is_bluetooth = is_bluetooth_device(device_id);
        let sample_rate = device_nominal_sample_rate(device_id);
        let uid = device_uid(device_id);
        let muted = mute_state == MuteState::Muted;

        // Only cache A2DP-like Bluetooth samples (or update when non-HFP) so an already-HFP
        // reading never overwrites a fresh A2DP sample right before debounce completes.
        let mut guard = self.idle_sample.lock();
        if is_bluetooth && is_hfp_rate(sample_rate) {
            if let Some(prev) = guard.as_ref() {
                if prev.is_bluetooth
                    && is_a2dp_rate(prev.sample_rate)
                    && prev.sampled_at.elapsed() <= IDLE_SAMPLE_MAX_AGE
                {
                    return;
                }
            }
        }
        *guard = Some(IdleVolumeSample {
            device_id,
            device_uid: uid,
            is_bluetooth,
            strategy,
            volume,
            muted,
            sample_rate,
            sampled_at: Instant::now(),
        });
    }

    /// Called when CoreAudio emits `kAudioHardwarePropertyServiceRestarted`.
    /// Clears stale cached `AudioObjectID`s while preserving UID-keyed pending restorations.
    pub fn on_coreaudio_restarted(&self) {
        self.fade_gen.fetch_add(1, Ordering::SeqCst);
        *self.idle_sample.lock() = None;

        let taken = self.state.lock().take();
        if let Some(rec) = taken {
            let was_active = !matches!(rec.lifecycle, DuckLifecycle::FadingIn);
            if !rec.was_already_silent && !rec.user_overrode {
                enqueue_pending_restore(&self.pending_restores, rec.into_pending_restore());
            }
            if was_active {
                self.pending_duck.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Reads the current default output device's scalar volume (`0.0..=1.0`), if available.
    pub fn current_output_volume(&self) -> Option<f32> {
        let device_id = get_default_output_device()?;
        let strategy = detect_strategy(device_id)?;
        match query_mute_state(device_id) {
            MuteState::Muted => return Some(0.0),
            MuteState::ReadError => return None,
            MuteState::Unsupported | MuteState::Unmuted => {}
        }
        read_volume(device_id, strategy)
    }

    /// Returns the pre-duck saved volume (`0.0..=1.0`) while actively ducked/fading,
    /// so the UI level strip accurately displays the held-back volume even if opened mid-duck.
    pub fn saved_volume(&self) -> Option<f32> {
        let guard = self.state.lock();
        guard
            .as_ref()
            .filter(|r| !r.was_already_silent && !r.user_overrode)
            .map(|r| r.saved_volume)
    }

    /// Ducks (fades to silence or mutes) the current default output device.
    ///
    /// If another device was previously ducked or mid-fade-in, cancels its fade and restores
    /// (or queues for retry) that old device BEFORE switching ownership to the new device.
    pub fn duck(&self, fade_ms: u32) -> DuckOutcome {
        let generation = self.fade_gen.fetch_add(1, Ordering::SeqCst) + 1;

        let current_default = get_default_output_device();
        let current_uid = current_default.and_then(device_uid);

        // If `self.state` currently owns a DIFFERENT device (e.g. switched outputs during
        // fade-in or active duck), restore it first so its saved volume is never lost.
        let (existing_same_device, old_other_device) = {
            let mut guard = self.state.lock();
            match guard.as_ref() {
                Some(rec)
                    if current_default
                        .is_some_and(|dev| rec.matches_device(dev, &current_uid)) =>
                {
                    (Some(rec.clone()), None)
                }
                Some(_) => (None, guard.take()),
                None => (None, None),
            }
        };

        if let Some(old_rec) = old_other_device {
            if !old_rec.was_already_silent && !old_rec.user_overrode {
                let pending = old_rec.into_pending_restore();
                if try_restore_pending(&pending, &self.io_lock) == RestoreAttempt::Failed {
                    enqueue_pending_restore(&self.pending_restores, pending);
                }
            }
        }

        let Some(device_id) = current_default else {
            log::warn!("Mute mode: no default output device found; will retry while active");
            self.pending_duck.store(true, Ordering::SeqCst);
            return DuckOutcome::PendingOutput;
        };

        let Some(detected_strategy) = detect_strategy(device_id) else {
            log::warn!(
                "Mute mode: device {device_id} has no readable/controllable volume or mute property; will retry"
            );
            self.pending_duck.store(true, Ordering::SeqCst);
            return DuckOutcome::PendingOutput;
        };

        let mute_state = query_mute_state(device_id);
        if mute_state == MuteState::ReadError {
            log::warn!("Mute mode: failed to read mute state for device {device_id}; will retry");
            self.pending_duck.store(true, Ordering::SeqCst);
            return DuckOutcome::PendingOutput;
        }
        let live_muted = mute_state == MuteState::Muted;

        // Reclaim any pending restoration for this same device so re-ducking after an interrupted
        // restore preserves the user's true pre-duck volume instead of a partially restored level.
        let mut reclaimed_pending =
            take_pending_restore_for(&self.pending_restores, device_id, &current_uid);

        // Pick strategy: preserve existing stereo balance ratio when re-entering duck on the same device.
        let strategy = if let Some(ref rec) = existing_same_device {
            if !rec.was_already_silent && !rec.user_overrode {
                rec.strategy
            } else {
                detected_strategy
            }
        } else if let Some(ref pending) = reclaimed_pending {
            pending.strategy
        } else {
            detected_strategy
        };

        let Some(live_vol) = read_volume(device_id, strategy) else {
            log::warn!("Mute mode: failed to read live volume for device {device_id}; will retry");
            if let Some(pending) = reclaimed_pending.take() {
                enqueue_pending_restore(&self.pending_restores, pending);
            }
            self.pending_duck.store(true, Ordering::SeqCst);
            return DuckOutcome::PendingOutput;
        };

        let is_bt = is_bluetooth_device(device_id);
        let live_sample_rate = device_nominal_sample_rate(device_id);

        // Determine authoritative `(saved_volume, effective_strategy, was_already_silent, we_asserted_mute)`.
        let (
            saved_volume,
            effective_strategy,
            was_already_silent,
            inherited_mute,
            initial_rate,
            switch_at,
        ) = if let Some(rec) =
            existing_same_device.filter(|r| !r.was_already_silent && !r.user_overrode)
        {
            (
                rec.saved_volume,
                rec.strategy,
                false,
                rec.we_asserted_mute,
                live_sample_rate.or(rec.last_sample_rate),
                rec.last_profile_switch_at,
            )
        } else if let Some(ref pending) = reclaimed_pending {
            (
                pending.target_volume,
                pending.strategy,
                false,
                pending.we_asserted_mute,
                live_sample_rate,
                None,
            )
        } else {
            let idle = self.idle_sample.lock().clone();
            let (saved, strat, silent, switched) = resolve_fresh_duck_target(
                device_id,
                current_uid.as_deref(),
                is_bt,
                strategy,
                live_vol,
                live_muted,
                live_sample_rate,
                idle.as_ref(),
            );
            let switch_ts = switched.then(Instant::now);
            (saved, strat, silent, false, live_sample_rate, switch_ts)
        };

        if was_already_silent {
            self.pending_duck.store(false, Ordering::SeqCst);
            *self.state.lock() = Some(DuckRecord {
                device_id,
                device_uid: current_uid,
                is_bluetooth: is_bt,
                strategy: effective_strategy,
                saved_volume,
                was_already_silent: true,
                user_overrode: false,
                we_asserted_mute: false,
                last_sample_rate: initial_rate,
                last_profile_switch_at: switch_at,
                lifecycle: DuckLifecycle::Ducked {
                    settled_volume: Some(0.0),
                },
            });
            return DuckOutcome::Applied;
        }

        if fade_ms == 0 || effective_strategy == VolumeStrategy::HardwareMute {
            let mut we_asserted_mute = inherited_mute;
            let write_ok = {
                let _io = self.io_lock.lock();
                if self.fade_gen.load(Ordering::SeqCst) != generation {
                    if let Some(pending) = reclaimed_pending.take() {
                        enqueue_pending_restore(&self.pending_restores, pending);
                    }
                    return DuckOutcome::Applied;
                }
                let ok = write_target(device_id, effective_strategy, 0.0, true);
                if ok {
                    if effective_strategy == VolumeStrategy::HardwareMute {
                        we_asserted_mute = true;
                    } else if query_mute_state(device_id) == MuteState::Muted {
                        // Driver auto-muted when scalar volume reached 0.0.
                        we_asserted_mute = true;
                    }
                }
                ok
            };

            if !write_ok {
                log::warn!(
                    "Mute mode: immediate duck write failed for device {device_id}; will retry"
                );
                if let Some(pending) = reclaimed_pending.take() {
                    enqueue_pending_restore(&self.pending_restores, pending);
                }
                self.pending_duck.store(true, Ordering::SeqCst);
                return DuckOutcome::PendingOutput;
            }

            self.pending_duck.store(false, Ordering::SeqCst);
            let settled = if effective_strategy == VolumeStrategy::HardwareMute {
                Some(0.0)
            } else {
                read_volume(device_id, effective_strategy)
            };

            *self.state.lock() = Some(DuckRecord {
                device_id,
                device_uid: current_uid,
                is_bluetooth: is_bt,
                strategy: effective_strategy,
                saved_volume,
                was_already_silent: false,
                user_overrode: false,
                we_asserted_mute,
                last_sample_rate: initial_rate,
                last_profile_switch_at: switch_at,
                lifecycle: DuckLifecycle::Ducked {
                    settled_volume: settled,
                },
            });
            return DuckOutcome::Applied;
        }

        self.pending_duck.store(false, Ordering::SeqCst);

        *self.state.lock() = Some(DuckRecord {
            device_id,
            device_uid: current_uid.clone(),
            is_bluetooth: is_bt,
            strategy: effective_strategy,
            saved_volume,
            was_already_silent: false,
            user_overrode: false,
            we_asserted_mute: inherited_mute,
            last_sample_rate: initial_rate,
            last_profile_switch_at: switch_at,
            lifecycle: DuckLifecycle::FadingOut,
        });

        let state = Arc::clone(&self.state);
        let fade_gen = Arc::clone(&self.fade_gen);
        let io_lock = Arc::clone(&self.io_lock);
        let start_vol = live_vol.clamp(0.0, 1.0);
        let duration = Duration::from_millis(fade_ms as u64);

        thread::spawn(move || {
            run_fade(
                device_id,
                effective_strategy,
                start_vol,
                0.0,
                duration,
                generation,
                false,
                &fade_gen,
                &io_lock,
            );

            let (auto_muted, settled) = {
                let _io = io_lock.lock();
                if fade_gen.load(Ordering::SeqCst) != generation {
                    return;
                }
                let _ = write_target(device_id, effective_strategy, 0.0, false);
                let muted_now = query_mute_state(device_id) == MuteState::Muted;
                let settled = read_volume(device_id, effective_strategy);
                (muted_now, settled)
            };

            let mut guard = state.lock();
            if fade_gen.load(Ordering::SeqCst) == generation {
                if let Some(rec) = guard.as_mut() {
                    if rec.matches_device(device_id, &current_uid) {
                        if auto_muted {
                            rec.we_asserted_mute = true;
                        }
                        rec.lifecycle = DuckLifecycle::Ducked {
                            settled_volume: settled,
                        };
                    }
                }
            }
        });

        DuckOutcome::Applied
    }

    /// Checks for pending duck retries, manual volume/mute overrides, Bluetooth profile transitions,
    /// or output device switches while ducked.
    pub fn poll_while_ducked(&self, fade_ms: u32, in_grace: bool) {
        self.retry_pending_restores();

        // Retry acquiring an output device if initial duck failed (e.g. Bluetooth reconnecting
        // or CoreAudio restarting).
        if self.pending_duck.load(Ordering::SeqCst) {
            let _ = self.duck(if in_grace { 0 } else { fade_ms });
            return;
        }

        let current_default = get_default_output_device();
        let current_uid = current_default.and_then(device_uid);

        let action = {
            let mut guard = self.state.lock();
            let Some(rec) = guard.as_mut() else {
                return;
            };

            // 1. Check if default output device changed mid-duck.
            if let Some(new_dev) = current_default {
                if !rec.matches_device(new_dev, &current_uid) {
                    let old_rec = rec.clone();
                    *guard = None;
                    Some(MidDuckAction::DeviceChanged { old_rec })
                } else {
                    // Refresh AudioObjectID if CoreAudio reassigned ID for the same UID.
                    rec.device_id = new_dev;

                    if !rec.was_already_silent && !rec.user_overrode {
                        match &mut rec.lifecycle {
                            DuckLifecycle::FadingOut | DuckLifecycle::FadingIn => None,
                            DuckLifecycle::Ducked { settled_volume } => {
                                // Track confirmed Bluetooth A2DP <-> HFP sample-rate transitions.
                                if rec.is_bluetooth {
                                    let current_rate = device_nominal_sample_rate(rec.device_id);
                                    if profile_rate_changed(rec.last_sample_rate, current_rate) {
                                        rec.last_profile_switch_at = Some(Instant::now());
                                    }
                                    if current_rate.is_some() {
                                        rec.last_sample_rate = current_rate;
                                    }
                                }

                                let in_bt_profile_settle = rec.is_bluetooth
                                    && rec
                                        .last_profile_switch_at
                                        .is_some_and(|t| t.elapsed() < BT_PROFILE_SETTLE_WINDOW);

                                if in_bt_profile_settle {
                                    // During a confirmed Bluetooth profile transition (e.g. A2DP <-> HFP),
                                    // macOS/AVRCP can jump volume back up to the profile's stored level.
                                    // Re-assert silence instead of leaking audio or tripping user override.
                                    if rec.strategy != VolumeStrategy::HardwareMute {
                                        if let Some(vol) = read_volume(rec.device_id, rec.strategy)
                                        {
                                            if vol > 0.02 {
                                                let _io = self.io_lock.lock();
                                                if write_target(
                                                    rec.device_id,
                                                    rec.strategy,
                                                    0.0,
                                                    false,
                                                ) && query_mute_state(rec.device_id)
                                                    == MuteState::Muted
                                                {
                                                    rec.we_asserted_mute = true;
                                                }
                                            }
                                        }
                                    }
                                    *settled_volume = None;
                                    None
                                } else {
                                    // Steady state (both Active and Grace): detect deliberate manual mute
                                    // or volume changes immediately and respect user ownership.
                                    let mute_now = query_mute_state(rec.device_id);
                                    if !rec.we_asserted_mute && mute_now == MuteState::Muted {
                                        log::info!(
                                            "Mute mode: user manually muted output mid-duck; preserving user mute"
                                        );
                                        rec.user_overrode = true;
                                    } else if rec.we_asserted_mute && mute_now == MuteState::Unmuted
                                    {
                                        log::info!(
                                            "Mute mode: user manually unmuted output mid-duck; adopting user state"
                                        );
                                        rec.user_overrode = true;
                                    } else if rec.strategy != VolumeStrategy::HardwareMute {
                                        if let Some(current) =
                                            read_volume(rec.device_id, rec.strategy)
                                        {
                                            let threshold = override_threshold(rec.is_bluetooth);
                                            match *settled_volume {
                                                None => {
                                                    *settled_volume = Some(current);
                                                }
                                                Some(baseline) => {
                                                    if is_manual_volume_override(
                                                        baseline,
                                                        current,
                                                        rec.is_bluetooth,
                                                    ) {
                                                        log::info!(
                                                            "Mute mode: user manually adjusted volume ({baseline:.3} -> {current:.3}, threshold {threshold:.3}); adopting user level"
                                                        );
                                                        rec.user_overrode = true;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    None
                                }
                            }
                        }
                    } else {
                        None
                    }
                }
            } else {
                None
            }
        };

        if let Some(MidDuckAction::DeviceChanged { old_rec }) = action {
            log::info!("Mute mode: default output device changed mid-duck; transferring duck");
            self.fade_gen.fetch_add(1, Ordering::SeqCst);
            if !old_rec.was_already_silent && !old_rec.user_overrode {
                let pending = old_rec.into_pending_restore();
                if try_restore_pending(&pending, &self.io_lock) == RestoreAttempt::Failed {
                    enqueue_pending_restore(&self.pending_restores, pending);
                }
            }
            // Duck the new device (instant during Grace so HFP->A2DP device swap doesn't leak audio).
            let _ = self.duck(if in_grace { 0 } else { fade_ms });
        }
    }

    /// Retries any previously failed restorations (e.g. a headset that disconnected mid-restore
    /// and has now reconnected). Safe to call periodically while idle or active.
    pub fn retry_pending_restores(&self) {
        let active_record = self.state.lock().clone();
        let candidates = {
            let mut guard = self.pending_restores.lock();
            guard.retain(|p| p.created_at.elapsed() <= PENDING_RESTORE_TTL);
            if guard.is_empty() {
                return;
            }
            std::mem::take(&mut *guard)
        };

        let mut remaining = Vec::new();
        for entry in candidates {
            // Never fight over a device that is currently actively ducked in `self.state`.
            let currently_ducked = active_record.as_ref().is_some_and(|rec| {
                rec.matches_device(entry.device_id, &entry.device_uid)
            });
            if currently_ducked {
                remaining.push(entry);
                continue;
            }

            if try_restore_pending(&entry, &self.io_lock) == RestoreAttempt::Failed {
                remaining.push(entry);
            } else {
                log::info!(
                    "Mute mode: confirmed deferred restore for device {:?}",
                    entry.device_uid.as_deref().unwrap_or("<unknown>")
                );
            }
        }

        if !remaining.is_empty() {
            let mut guard = self.pending_restores.lock();
            for entry in remaining {
                merge_pending_restore(&mut guard, entry);
            }
        }
    }

    /// Restores audio smoothly over `fade_ms` (or immediately if `fade_ms == 0`).
    /// Preserves `DuckRecord` until the fade-in completes and verifies readback;
    /// any failed restore is retained in `pending_restores` (by stable device UID) for retry.
    pub fn restore(&self, fade_ms: u32) {
        self.pending_duck.store(false, Ordering::SeqCst);
        let generation = self.fade_gen.fetch_add(1, Ordering::SeqCst) + 1;

        let plan = {
            let mut guard = self.state.lock();
            let Some(rec) = guard.as_mut() else {
                return;
            };

            if rec.was_already_silent || rec.user_overrode {
                *guard = None;
                return;
            }

            let was_fully_ducked = matches!(rec.lifecycle, DuckLifecycle::Ducked { .. });
            if fade_ms == 0 || rec.strategy == VolumeStrategy::HardwareMute {
                let rec = guard.take().unwrap();
                RestorePlan::Immediate(rec)
            } else {
                rec.lifecycle = DuckLifecycle::FadingIn;
                RestorePlan::FadeIn {
                    rec: rec.clone(),
                    was_fully_ducked,
                }
            }
        };

        match plan {
            RestorePlan::Immediate(rec) => {
                let pending = rec.into_pending_restore();
                if self.fade_gen.load(Ordering::SeqCst) == generation
                    && try_restore_pending(&pending, &self.io_lock) == RestoreAttempt::Failed
                {
                    enqueue_pending_restore(&self.pending_restores, pending);
                }
            }
            RestorePlan::FadeIn {
                rec,
                was_fully_ducked,
            } => {
                // Determine starting level BEFORE clearing any Autopause-owned mute so drivers
                // that cache non-zero volume behind mute don't pop loudly and skip the fade-in ramp.
                let start_vol = {
                    let _io = self.io_lock.lock();
                    if self.fade_gen.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    let Some(dev_id) = resolve_device_id(rec.device_id, rec.device_uid.as_deref())
                    else {
                        let pending = rec.into_pending_restore();
                        enqueue_pending_restore(&self.pending_restores, pending);
                        let mut guard = self.state.lock();
                        if self.fade_gen.load(Ordering::SeqCst) == generation {
                            *guard = None;
                        }
                        return;
                    };

                    let mute_now = query_mute_state(dev_id);
                    if !rec.we_asserted_mute && mute_now == MuteState::Muted {
                        // User manually muted during duck/grace — preserve user's mute.
                        let mut guard = self.state.lock();
                        if self.fade_gen.load(Ordering::SeqCst) == generation {
                            *guard = None;
                        }
                        return;
                    }

                    if was_fully_ducked || (rec.we_asserted_mute && mute_now == MuteState::Muted) {
                        let _ = write_target(dev_id, rec.strategy, 0.0, false);
                        if rec.we_asserted_mute {
                            let _ = set_device_muted(dev_id, false);
                        }
                        let _ = write_target(dev_id, rec.strategy, 0.0, false);
                        0.0
                    } else {
                        if rec.we_asserted_mute {
                            let _ = set_device_muted(dev_id, false);
                        }
                        match read_volume(dev_id, rec.strategy) {
                            Some(v) => v.min(rec.saved_volume),
                            None => {
                                let pending = rec.into_pending_restore();
                                enqueue_pending_restore(&self.pending_restores, pending);
                                let mut guard = self.state.lock();
                                if self.fade_gen.load(Ordering::SeqCst) == generation {
                                    *guard = None;
                                }
                                return;
                            }
                        }
                    }
                };

                let state = Arc::clone(&self.state);
                let pending_restores = Arc::clone(&self.pending_restores);
                let fade_gen = Arc::clone(&self.fade_gen);
                let io_lock = Arc::clone(&self.io_lock);
                let duration = Duration::from_millis(fade_ms as u64);

                thread::spawn(move || {
                    let dev_id =
                        resolve_device_id(rec.device_id, rec.device_uid.as_deref()).unwrap_or(rec.device_id);
                    run_fade(
                        dev_id,
                        rec.strategy,
                        start_vol,
                        rec.saved_volume,
                        duration,
                        generation,
                        rec.we_asserted_mute,
                        &fade_gen,
                        &io_lock,
                    );

                    // Atomically verify final target write and readback under `io_lock`.
                    let mut failed_pending = None;
                    if fade_gen.load(Ordering::SeqCst) == generation {
                        let pending = rec.clone().into_pending_restore();
                        if try_restore_pending_with_gen(
                            &pending,
                            &io_lock,
                            Some((&fade_gen, generation)),
                        ) == RestoreAttempt::Failed
                        {
                            failed_pending = Some(pending);
                        }
                    }

                    if let Some(pending) = failed_pending {
                        enqueue_pending_restore(&pending_restores, pending);
                    }

                    let mut guard = state.lock();
                    if fade_gen.load(Ordering::SeqCst) == generation {
                        *guard = None;
                    }
                });
            }
        }
    }

    /// Synchronously restores active and any deferred pending devices (used on Quit).
    pub fn restore_immediate(&self) {
        self.restore(0);
        self.retry_pending_restores();
    }

    /// Returns true if we currently hold a ducked/fading state or are waiting to acquire output.
    pub fn is_ducking(&self) -> bool {
        self.state.lock().is_some() || self.pending_duck.load(Ordering::SeqCst)
    }
}

impl Drop for VolumeController {
    fn drop(&mut self) {
        self.restore_immediate();
    }
}

enum MidDuckAction {
    DeviceChanged { old_rec: DuckRecord },
}

enum RestorePlan {
    Immediate(DuckRecord),
    FadeIn {
        rec: DuckRecord,
        was_fully_ducked: bool,
    },
}

fn is_a2dp_rate(rate: Option<f64>) -> bool {
    rate.is_some_and(|r| r >= 44_000.0)
}

fn is_hfp_rate(rate: Option<f64>) -> bool {
    rate.is_some_and(|r| r > 0.0 && r <= 24_000.0)
}

/// Returns true when a Bluetooth device's sample rate changed across profiles (e.g. 48 kHz <-> 16 kHz).
fn profile_rate_changed(prev: Option<f64>, current: Option<f64>) -> bool {
    match (prev, current) {
        (Some(a), Some(b)) => (a - b).abs() > 1_000.0,
        _ => false,
    }
}

fn override_threshold(is_bluetooth: bool) -> f32 {
    if is_bluetooth {
        BT_OVERRIDE_THRESHOLD
    } else {
        NON_BT_OVERRIDE_THRESHOLD
    }
}

fn is_manual_volume_override(baseline: f32, current: f32, is_bluetooth: bool) -> bool {
    (current - baseline).abs() > override_threshold(is_bluetooth)
}

/// Resolves `(saved_volume, strategy, was_already_silent, bt_profile_switched)` for a fresh duck.
///
/// - On non-Bluetooth devices, ALWAYS trusts the live reading (never a stale idle sample).
/// - On Bluetooth devices, prefers a fresh pre-mic A2DP idle sample ONLY when there is evidence
///   of an A2DP -> HFP transition (sample rate dropped from >= 44 kHz to <= 24 kHz), and NEVER
///   uses a stale 0% / muted idle sample to skip ducking when live audio is currently audible.
#[allow(clippy::too_many_arguments)]
fn resolve_fresh_duck_target(
    device_id: AudioObjectID,
    device_uid: Option<&str>,
    is_bluetooth: bool,
    live_strategy: VolumeStrategy,
    live_vol: f32,
    live_muted: bool,
    live_sample_rate: Option<f64>,
    idle_sample: Option<&IdleVolumeSample>,
) -> (f32, VolumeStrategy, bool, bool) {
    if live_muted {
        return (0.0, live_strategy, true, false);
    }
    if live_strategy != VolumeStrategy::HardwareMute && live_vol <= 0.001 {
        return (0.0, live_strategy, true, false);
    }

    if is_bluetooth && is_hfp_rate(live_sample_rate) {
        if let Some(sample) = idle_sample {
            let fresh = sample.sampled_at.elapsed() <= IDLE_SAMPLE_MAX_AGE;
            let same_or_bt_transition = sample.is_bluetooth
                && is_a2dp_rate(sample.sample_rate)
                && !sample.muted
                && sample.volume > 0.001;
            if fresh && same_or_bt_transition {
                let same_dev = match (sample.device_uid.as_deref(), device_uid) {
                    (Some(a), Some(b)) => a == b,
                    _ => sample.device_id == device_id,
                };
                let strategy = if same_dev {
                    sample.strategy
                } else {
                    live_strategy
                };
                return (sample.volume, strategy, false, true);
            }
        }
    }

    (live_vol, live_strategy, false, false)
}

fn enqueue_pending_restore(list: &Mutex<Vec<PendingRestore>>, entry: PendingRestore) {
    let mut guard = list.lock();
    merge_pending_restore(&mut guard, entry);
}

fn merge_pending_restore(list: &mut Vec<PendingRestore>, entry: PendingRestore) {
    // Keep the earliest/original saved volume if the same device already has a pending restore,
    // refreshing its AudioObjectID and timestamp.
    if let Some(existing) = list
        .iter_mut()
        .find(|p| p.matches_device(entry.device_id, &entry.device_uid))
    {
        existing.device_id = entry.device_id;
        existing.we_asserted_mute |= entry.we_asserted_mute;
        existing.created_at = Instant::now();
        return;
    }
    list.push(entry);
}

fn take_pending_restore_for(
    list: &Mutex<Vec<PendingRestore>>,
    device_id: AudioObjectID,
    uid: &Option<String>,
) -> Option<PendingRestore> {
    let mut guard = list.lock();
    let idx = guard.iter().position(|p| p.matches_device(device_id, uid))?;
    Some(guard.remove(idx))
}

fn resolve_device_id(device_id: AudioObjectID, uid: Option<&str>) -> Option<AudioObjectID> {
    if let Some(expected_uid) = uid {
        if device_uid(device_id).as_deref() == Some(expected_uid) {
            return Some(device_id);
        }
        return device_id_for_uid(expected_uid);
    }
    detect_strategy(device_id).map(|_| device_id)
}

fn try_restore_pending(entry: &PendingRestore, io_lock: &Mutex<()>) -> RestoreAttempt {
    try_restore_pending_with_gen(entry, io_lock, None)
}

fn try_restore_pending_with_gen(
    entry: &PendingRestore,
    io_lock: &Mutex<()>,
    gen_check: Option<(&AtomicU64, u64)>,
) -> RestoreAttempt {
    let Some(dev_id) = resolve_device_id(entry.device_id, entry.device_uid.as_deref()) else {
        return RestoreAttempt::Failed;
    };

    let _io = io_lock.lock();
    if let Some((fade_gen, expected)) = gen_check {
        if fade_gen.load(Ordering::SeqCst) != expected {
            // Cancelled by a newer duck/restore — not a failure of this attempt.
            return RestoreAttempt::Confirmed;
        }
    }

    // If Autopause never asserted hardware mute on this device and the user manually muted it,
    // preserve the user's mute instead of unmuting.
    if !entry.we_asserted_mute && query_mute_state(dev_id) == MuteState::Muted {
        return RestoreAttempt::Confirmed;
    }

    if entry.we_asserted_mute && !set_device_muted(dev_id, false) {
        return RestoreAttempt::Failed;
    }

    if entry.strategy == VolumeStrategy::HardwareMute {
        return match query_mute_state(dev_id) {
            MuteState::Unmuted => RestoreAttempt::Confirmed,
            _ => RestoreAttempt::Failed,
        };
    }

    if !write_target(dev_id, entry.strategy, entry.target_volume, false) {
        return RestoreAttempt::Failed;
    }

    let Some(readback) = read_volume(dev_id, entry.strategy) else {
        return RestoreAttempt::Failed;
    };
    if (readback - entry.target_volume).abs() > RESTORE_VERIFY_TOLERANCE {
        return RestoreAttempt::Failed;
    }
    if entry.we_asserted_mute && query_mute_state(dev_id) == MuteState::Muted {
        return RestoreAttempt::Failed;
    }

    RestoreAttempt::Confirmed
}

/// Computes a perceptually smooth volume value for normalized progress `t` in `0.0..=1.0`.
///
/// Human loudness perception is roughly logarithmic, so linear scalar ramps spend too long
/// near full loudness and then drop abruptly at the bottom. A curved ramp sounds even and natural.
pub(crate) fn interpolate_fade(from: f32, to: f32, t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        return from.clamp(0.0, 1.0);
    }
    if t >= 1.0 {
        return to.clamp(0.0, 1.0);
    }

    let factor = if to < from {
        // Fade-out: fast initial attenuation so you hear the fade immediately, gentle tail to zero.
        1.0 - (1.0 - t).powf(1.6)
    } else {
        // Fade-in: gentle emergence from silence, swelling smoothly to full saved volume.
        t.powf(1.35)
    };
    (from + (to - from) * factor).clamp(0.0, 1.0)
}

/// Runs a smooth, cancellable volume ramp serialized under `io_lock` per step.
#[allow(clippy::too_many_arguments)]
fn run_fade(
    device_id: AudioObjectID,
    strategy: VolumeStrategy,
    from: f32,
    to: f32,
    duration: Duration,
    generation: u64,
    clear_own_mute_on_nonzero: bool,
    fade_gen: &AtomicU64,
    io_lock: &Mutex<()>,
) {
    let start = Instant::now();
    let total_secs = duration.as_secs_f32().max(0.001);
    let mut cleared_own_mute = false;

    loop {
        let raw_t = (start.elapsed().as_secs_f32() / total_secs).clamp(0.0, 1.0);
        let target = interpolate_fade(from, to, raw_t);

        {
            let _io = io_lock.lock();
            if fade_gen.load(Ordering::SeqCst) != generation {
                return;
            }
            let _ = write_target(device_id, strategy, target, false);
            if clear_own_mute_on_nonzero && !cleared_own_mute && target > 0.001 {
                if query_mute_state(device_id) == MuteState::Muted {
                    let _ = set_device_muted(device_id, false);
                }
                cleared_own_mute = true;
            }
        }

        if raw_t >= 1.0 {
            return;
        }

        thread::sleep(Duration::from_millis(FADE_STEP_MS));
    }
}

fn detect_strategy(device_id: AudioObjectID) -> Option<VolumeStrategy> {
    if is_property_settable(
        device_id,
        SELECTOR_VIRTUAL_MAIN_VOLUME,
        kAudioObjectPropertyElementMain,
    ) {
        return Some(VolumeStrategy::VirtualMain);
    }
    if is_property_settable(
        device_id,
        kAudioDevicePropertyVolumeScalar,
        kAudioObjectPropertyElementMain,
    ) {
        return Some(VolumeStrategy::MasterScalar);
    }
    if is_property_settable(device_id, kAudioDevicePropertyVolumeScalar, 1)
        && is_property_settable(device_id, kAudioDevicePropertyVolumeScalar, 2)
    {
        // Never invent a 1.0 fallback when channel reads fail — returning None lets the caller
        // retry on the next poll without corrupting stereo balance or blasting volume.
        let left = get_f32_output_property(device_id, kAudioDevicePropertyVolumeScalar, 1)?
            .clamp(0.0, 1.0);
        let right = get_f32_output_property(device_id, kAudioDevicePropertyVolumeScalar, 2)?
            .clamp(0.0, 1.0);
        let peak = left.max(right);
        let (left_ratio, right_ratio) = if peak > 0.001 {
            (left / peak, right / peak)
        } else {
            (1.0, 1.0)
        };
        return Some(VolumeStrategy::StereoChannels {
            left_ratio,
            right_ratio,
        });
    }
    if is_property_settable(
        device_id,
        kAudioDevicePropertyMute,
        kAudioObjectPropertyElementMain,
    ) {
        // Use hardware mute only when its original mute state is readable.
        if matches!(
            query_mute_state(device_id),
            MuteState::Muted | MuteState::Unmuted
        ) {
            return Some(VolumeStrategy::HardwareMute);
        }
    }
    None
}

fn is_property_settable(device_id: AudioObjectID, selector: u32, element: u32) -> bool {
    let address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: element,
    };
    if unsafe { !AudioObjectHasProperty(device_id, NonNull::from(&address)) } {
        return false;
    }
    let mut settable: u8 = 0;
    let status = unsafe {
        AudioObjectIsPropertySettable(
            device_id,
            NonNull::from(&address),
            NonNull::from(&mut settable),
        )
    };
    status == 0 && settable != 0
}

fn read_volume(device_id: AudioObjectID, strategy: VolumeStrategy) -> Option<f32> {
    match strategy {
        VolumeStrategy::VirtualMain => get_f32_output_property(
            device_id,
            SELECTOR_VIRTUAL_MAIN_VOLUME,
            kAudioObjectPropertyElementMain,
        ),
        VolumeStrategy::MasterScalar => get_f32_output_property(
            device_id,
            kAudioDevicePropertyVolumeScalar,
            kAudioObjectPropertyElementMain,
        ),
        VolumeStrategy::StereoChannels { .. } => {
            let left = get_f32_output_property(device_id, kAudioDevicePropertyVolumeScalar, 1)?;
            let right = get_f32_output_property(device_id, kAudioDevicePropertyVolumeScalar, 2)?;
            Some(left.max(right))
        }
        VolumeStrategy::HardwareMute => match query_mute_state(device_id) {
            MuteState::Muted => Some(0.0),
            MuteState::Unmuted => Some(1.0),
            MuteState::Unsupported | MuteState::ReadError => None,
        },
    }
}

fn write_target(
    device_id: AudioObjectID,
    strategy: VolumeStrategy,
    volume: f32,
    mute_flag: bool,
) -> bool {
    let clamped = volume.clamp(0.0, 1.0);
    match strategy {
        VolumeStrategy::VirtualMain => set_f32_output_property(
            device_id,
            SELECTOR_VIRTUAL_MAIN_VOLUME,
            kAudioObjectPropertyElementMain,
            clamped,
        ),
        VolumeStrategy::MasterScalar => set_f32_output_property(
            device_id,
            kAudioDevicePropertyVolumeScalar,
            kAudioObjectPropertyElementMain,
            clamped,
        ),
        VolumeStrategy::StereoChannels {
            left_ratio,
            right_ratio,
        } => {
            let a = set_f32_output_property(
                device_id,
                kAudioDevicePropertyVolumeScalar,
                1,
                (clamped * left_ratio).clamp(0.0, 1.0),
            );
            let b = set_f32_output_property(
                device_id,
                kAudioDevicePropertyVolumeScalar,
                2,
                (clamped * right_ratio).clamp(0.0, 1.0),
            );
            a && b
        }
        VolumeStrategy::HardwareMute => set_device_muted(device_id, mute_flag),
    }
}

fn query_mute_state(device_id: AudioObjectID) -> MuteState {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyMute,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: kAudioObjectPropertyElementMain,
    };
    if unsafe { !AudioObjectHasProperty(device_id, NonNull::from(&address)) } {
        return MuteState::Unsupported;
    }
    let mut val: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut val).cast::<c_void>(),
        )
    };
    if status != 0 {
        MuteState::ReadError
    } else if val != 0 {
        MuteState::Muted
    } else {
        MuteState::Unmuted
    }
}

fn set_device_muted(device_id: AudioObjectID, muted: bool) -> bool {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyMute,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: kAudioObjectPropertyElementMain,
    };
    let val: u32 = if muted { 1 } else { 0 };
    let status = unsafe {
        AudioObjectSetPropertyData(
            device_id,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            size_of::<u32>() as u32,
            NonNull::from(&val).cast::<c_void>(),
        )
    };
    status == 0
}

fn get_f32_output_property(device_id: AudioObjectID, selector: u32, element: u32) -> Option<f32> {
    let address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: element,
    };
    let mut val: f32 = 0.0;
    let mut size = size_of::<f32>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut val).cast::<c_void>(),
        )
    };
    (status == 0 && val.is_finite()).then_some(val)
}

fn set_f32_output_property(
    device_id: AudioObjectID,
    selector: u32,
    element: u32,
    value: f32,
) -> bool {
    let address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: element,
    };
    let status = unsafe {
        AudioObjectSetPropertyData(
            device_id,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            size_of::<f32>() as u32,
            NonNull::from(&value).cast::<c_void>(),
        )
    };
    status == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fade_curves_are_monotonic_and_hit_exact_endpoints() {
        assert!((interpolate_fade(0.8, 0.0, 0.0) - 0.8).abs() < 1e-6);
        assert!((interpolate_fade(0.8, 0.0, 1.0) - 0.0).abs() < 1e-6);
        let mid_out = interpolate_fade(0.8, 0.0, 0.5);
        assert!(mid_out < 0.4 && mid_out > 0.1);

        let mut prev = 0.8;
        for step in 1..=20 {
            let v = interpolate_fade(0.8, 0.0, step as f32 / 20.0);
            assert!(v <= prev + 1e-6);
            prev = v;
        }

        assert!((interpolate_fade(0.0, 0.75, 0.0) - 0.0).abs() < 1e-6);
        assert!((interpolate_fade(0.0, 0.75, 1.0) - 0.75).abs() < 1e-6);
        let mut prev_in = 0.0;
        for step in 1..=20 {
            let v = interpolate_fade(0.0, 0.75, step as f32 / 20.0);
            assert!(v >= prev_in - 1e-6);
            prev_in = v;
        }
    }

    #[test]
    fn non_bluetooth_devices_always_use_live_volume_not_stale_idle_sample() {
        let stale = IdleVolumeSample {
            device_id: 10,
            device_uid: Some("BuiltInSpeaker".to_string()),
            is_bluetooth: false,
            strategy: VolumeStrategy::VirtualMain,
            volume: 0.80,
            muted: false,
            sample_rate: Some(48_000.0),
            sampled_at: Instant::now(),
        };

        // User lowered built-in speaker volume from 80% -> 20% right before dictation.
        let (saved, _, silent, switched) = resolve_fresh_duck_target(
            10,
            Some("BuiltInSpeaker"),
            false,
            VolumeStrategy::VirtualMain,
            0.20,
            false,
            Some(48_000.0),
            Some(&stale),
        );
        assert!((saved - 0.20).abs() < 1e-6);
        assert!(!silent);
        assert!(!switched);

        // Stale zero idle sample must NEVER skip ducking after the user raised volume.
        let stale_zero = IdleVolumeSample {
            volume: 0.0,
            muted: true,
            ..stale
        };
        let (saved, _, silent, _) = resolve_fresh_duck_target(
            10,
            Some("BuiltInSpeaker"),
            false,
            VolumeStrategy::VirtualMain,
            0.45,
            false,
            Some(48_000.0),
            Some(&stale_zero),
        );
        assert!((saved - 0.45).abs() < 1e-6);
        assert!(!silent);
    }

    #[test]
    fn bluetooth_uses_a2dp_idle_sample_only_on_confirmed_hfp_transition() {
        let a2dp_sample = IdleVolumeSample {
            device_id: 42,
            device_uid: Some("AA-BB-CC-output".to_string()),
            is_bluetooth: true,
            strategy: VolumeStrategy::VirtualMain,
            volume: 0.65,
            muted: false,
            sample_rate: Some(48_000.0),
            sampled_at: Instant::now(),
        };

        // Still at 48 kHz A2DP: user lowered volume from 65% -> 25% -> trust live 25%.
        let (saved, _, silent, switched) = resolve_fresh_duck_target(
            42,
            Some("AA-BB-CC-output"),
            true,
            VolumeStrategy::VirtualMain,
            0.25,
            false,
            Some(48_000.0),
            Some(&a2dp_sample),
        );
        assert!((saved - 0.25).abs() < 1e-6);
        assert!(!silent);
        assert!(!switched);

        // Dropped to 16 kHz HFP with jump to 100%: recover the 65% A2DP volume.
        let (saved, _, silent, switched) = resolve_fresh_duck_target(
            42,
            Some("AA-BB-CC-output"),
            true,
            VolumeStrategy::VirtualMain,
            1.0,
            false,
            Some(16_000.0),
            Some(&a2dp_sample),
        );
        assert!((saved - 0.65).abs() < 1e-6);
        assert!(!silent);
        assert!(switched);

        // Stale zero BT sample must NEVER skip muting when live HFP volume is audible.
        let zero_bt = IdleVolumeSample {
            volume: 0.0,
            muted: false,
            ..a2dp_sample
        };
        let (saved, _, silent, switched) = resolve_fresh_duck_target(
            42,
            Some("AA-BB-CC-output"),
            true,
            VolumeStrategy::VirtualMain,
            0.50,
            false,
            Some(16_000.0),
            Some(&zero_bt),
        );
        assert!((saved - 0.50).abs() < 1e-6);
        assert!(!silent);
        assert!(!switched);
    }

    #[test]
    fn manual_override_catches_single_macos_volume_key_step() {
        // Single macOS volume key press is 1/16 = 0.0625.
        assert!(is_manual_volume_override(0.0, 0.0625, false));
        assert!(is_manual_volume_override(0.0, 0.0625, true));
        // Tiny rounding noise does not trigger override.
        assert!(!is_manual_volume_override(0.0, 0.01, false));
        assert!(!is_manual_volume_override(0.0, 0.02, true));
    }

    #[test]
    fn pending_restore_preserves_original_target_and_matches_by_uid() {
        let list = Mutex::new(Vec::new());
        enqueue_pending_restore(
            &list,
            PendingRestore {
                device_id: 100,
                device_uid: Some("SONY-XM5".to_string()),
                strategy: VolumeStrategy::VirtualMain,
                target_volume: 0.80,
                we_asserted_mute: false,
                created_at: Instant::now(),
            },
        );
        // Second failed restore for same UID (new CoreAudio device ID) keeps original 0.80 target.
        enqueue_pending_restore(
            &list,
            PendingRestore {
                device_id: 205,
                device_uid: Some("SONY-XM5".to_string()),
                strategy: VolumeStrategy::VirtualMain,
                target_volume: 0.35,
                we_asserted_mute: true,
                created_at: Instant::now(),
            },
        );

        let reclaimed = take_pending_restore_for(&list, 300, &Some("SONY-XM5".to_string()))
            .expect("should match by stable UID");
        assert!((reclaimed.target_volume - 0.80).abs() < 1e-6);
        assert!(reclaimed.we_asserted_mute);
        assert!(list.lock().is_empty());
    }

    #[test]
    fn profile_rate_change_detects_a2dp_hfp_transitions() {
        assert!(profile_rate_changed(Some(48_000.0), Some(16_000.0)));
        assert!(profile_rate_changed(Some(16_000.0), Some(44_100.0)));
        assert!(!profile_rate_changed(Some(48_000.0), Some(48_000.0)));
        assert!(!profile_rate_changed(None, Some(48_000.0)));
    }
}
