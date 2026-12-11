use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectHasProperty, AudioObjectID, AudioObjectIsPropertySettable,
    AudioObjectPropertyAddress, AudioObjectSetPropertyData, kAudioDevicePropertyMute,
    kAudioDevicePropertyVolumeScalar, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeOutput,
};
use parking_lot::Mutex;

use crate::mic_monitor::get_default_output_device;

/// `kAudioHardwareServiceDeviceProperty_VirtualMainVolume` (`'vmvc'`).
/// Supported by macOS CoreAudio HAL for Bluetooth headphones (e.g. Sony WH-1000XM4/XM5),
/// AirPods, and built-in speakers.
const SELECTOR_VIRTUAL_MAIN_VOLUME: u32 = u32::from_be_bytes(*b"vmvc");

const FADE_STEP_MS: u64 = 16;

/// After fade-out completes, wait this long before arming manual-override detection.
/// During this window Bluetooth headsets switching A2DP -> HFP may briefly reset their volume;
/// re-asserting silence prevents degraded HFP audio from leaking and prevents false overrides.
const HFP_SETTLE_WINDOW: Duration = Duration::from_millis(1200);

/// Minimum delta from settled ducked volume to recognize a deliberate manual volume adjustment
/// (~1.6 macOS volume key steps; exceeds 16-step Bluetooth AVRCP quantization of 0.0625).
const MANUAL_OVERRIDE_THRESHOLD: f32 = 0.10;

/// Freshness limit for pre-dictation idle volume samples.
const IDLE_SAMPLE_MAX_AGE: Duration = Duration::from_secs(3);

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
    Ducked {
        finished_at: Instant,
        settled_volume: Option<f32>,
    },
    FadingIn,
}

#[derive(Debug, Clone)]
struct DuckRecord {
    device_id: AudioObjectID,
    strategy: VolumeStrategy,
    saved_volume: f32,
    was_already_silent: bool,
    user_overrode: bool,
    lifecycle: DuckLifecycle,
}

#[derive(Debug, Clone, Copy)]
struct IdleVolumeSample {
    device_id: AudioObjectID,
    strategy: VolumeStrategy,
    volume: f32,
    muted: bool,
    sampled_at: Instant,
}

/// Manages CoreAudio output volume fading and hardware-mute fallback for Mute mode.
pub struct VolumeController {
    state: Arc<Mutex<Option<DuckRecord>>>,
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
            idle_sample: Mutex::new(None),
            fade_gen: Arc::new(AtomicU64::new(0)),
            io_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Samples the default output device's volume while the microphone is completely idle.
    /// Freezing this before Bluetooth switches A2DP -> HFP ensures we restore the true
    /// pre-dictation music volume rather than an HFP profile volume.
    pub fn sample_idle_volume(&self) {
        if self.state.lock().is_some() {
            return;
        }
        let Some(device_id) = get_default_output_device() else {
            return;
        };
        let Some(strategy) = detect_strategy(device_id) else {
            return;
        };
        let Some(volume) = read_volume(device_id, strategy) else {
            return;
        };
        let muted = is_device_muted(device_id).unwrap_or(false);
        *self.idle_sample.lock() = Some(IdleVolumeSample {
            device_id,
            strategy,
            volume,
            muted,
            sampled_at: Instant::now(),
        });
    }

    /// Reads the current default output device's scalar volume (`0.0..=1.0`), if available.
    pub fn current_output_volume(&self) -> Option<f32> {
        let device_id = get_default_output_device()?;
        let strategy = detect_strategy(device_id)?;
        if is_device_muted(device_id).unwrap_or(false) {
            return Some(0.0);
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
    pub fn duck(&self, fade_ms: u32) {
        let generation = self.fade_gen.fetch_add(1, Ordering::SeqCst) + 1;

        let Some(device_id) = get_default_output_device() else {
            log::warn!("Mute mode: no default output device found");
            return;
        };

        let Some(mut strategy) = detect_strategy(device_id) else {
            log::warn!("Mute mode: device {device_id} has no controllable volume or mute property");
            return;
        };

        // Preserve original saved_volume & stereo balance if re-entering duck during an active
        // duck or in-flight fade-in.
        let existing = {
            let guard = self.state.lock();
            guard
                .as_ref()
                .filter(|r| r.device_id == device_id && !r.was_already_silent && !r.user_overrode)
                .map(|r| (r.saved_volume, r.strategy))
        };

        let live_muted = is_device_muted(device_id).unwrap_or(false);
        let live_vol = read_volume(device_id, strategy).unwrap_or(1.0);

        // If not already ducking/fading, prefer the fresh pre-mic idle sample (captured before
        // Bluetooth HFP could alter device volume), while ALWAYS honoring a recent manual mute.
        let idle = self
            .idle_sample
            .lock()
            .filter(|s| s.device_id == device_id && s.sampled_at.elapsed() <= IDLE_SAMPLE_MAX_AGE);

        let (saved_volume, was_already_silent) = if let Some((saved, saved_strategy)) = existing {
            strategy = saved_strategy;
            (saved, false)
        } else if live_muted {
            (0.0, true)
        } else if let Some(sample) = idle {
            strategy = sample.strategy;
            let silent = sample.muted
                || (strategy != VolumeStrategy::HardwareMute && sample.volume <= 0.001);
            (sample.volume, silent)
        } else {
            let silent = strategy != VolumeStrategy::HardwareMute && live_vol <= 0.001;
            (live_vol, silent)
        };

        if was_already_silent {
            *self.state.lock() = Some(DuckRecord {
                device_id,
                strategy,
                saved_volume,
                was_already_silent: true,
                user_overrode: false,
                lifecycle: DuckLifecycle::Ducked {
                    finished_at: Instant::now(),
                    settled_volume: Some(0.0),
                },
            });
            return;
        }

        if fade_ms == 0 || strategy == VolumeStrategy::HardwareMute {
            {
                let _io = self.io_lock.lock();
                if self.fade_gen.load(Ordering::SeqCst) == generation {
                    let _ = write_target(device_id, strategy, 0.0, true);
                }
            }
            *self.state.lock() = Some(DuckRecord {
                device_id,
                strategy,
                saved_volume,
                was_already_silent: false,
                user_overrode: false,
                lifecycle: DuckLifecycle::Ducked {
                    finished_at: Instant::now(),
                    settled_volume: None,
                },
            });
            return;
        }

        *self.state.lock() = Some(DuckRecord {
            device_id,
            strategy,
            saved_volume,
            was_already_silent: false,
            user_overrode: false,
            lifecycle: DuckLifecycle::FadingOut,
        });

        let state = Arc::clone(&self.state);
        let fade_gen = Arc::clone(&self.fade_gen);
        let io_lock = Arc::clone(&self.io_lock);
        let start_vol = live_vol.max(0.0);
        let duration = Duration::from_millis(fade_ms as u64);

        thread::spawn(move || {
            run_fade(
                device_id,
                strategy,
                start_vol,
                0.0,
                duration,
                generation,
                &fade_gen,
                &io_lock,
            );
            let mut guard = state.lock();
            if fade_gen.load(Ordering::SeqCst) == generation {
                if let Some(rec) = guard.as_mut() {
                    if rec.device_id == device_id {
                        rec.lifecycle = DuckLifecycle::Ducked {
                            finished_at: Instant::now(),
                            settled_volume: None,
                        };
                    }
                }
            }
        });
    }

    /// Checks for manual volume overrides, Bluetooth profile resets, or output device switches while ducked.
    ///
    /// When `in_grace` is `true`, Bluetooth headsets are typically transitioning back from HFP to A2DP,
    /// which causes macOS/AVRCP to jump the reported volume back up to the headset's A2DP level.
    /// During Grace we re-assert silence instead of falsely flagging a manual user override.
    pub fn poll_while_ducked(&self, fade_ms: u32, in_grace: bool) {
        let current_default = get_default_output_device();

        let action = {
            let mut guard = self.state.lock();
            let Some(rec) = guard.as_mut() else {
                return;
            };

            // 1. Check if default output device changed mid-duck.
            if let Some(new_dev) = current_default {
                if new_dev != rec.device_id {
                    let old_rec = rec.clone();
                    *guard = None;
                    Some(MidDuckAction::DeviceChanged { old_rec })
                } else if !rec.was_already_silent && !rec.user_overrode {
                    match &mut rec.lifecycle {
                        DuckLifecycle::FadingOut | DuckLifecycle::FadingIn => None,
                        DuckLifecycle::Ducked {
                            finished_at,
                            settled_volume,
                        } => {
                            if in_grace || finished_at.elapsed() < HFP_SETTLE_WINDOW {
                                // During the initial HFP settle window OR during Grace (HFP -> A2DP
                                // reconnect), Bluetooth profile switches can bump volume up from 0.
                                // Re-assert silence instead of falsely flagging a user override.
                                if rec.strategy != VolumeStrategy::HardwareMute {
                                    if let Some(vol) = read_volume(rec.device_id, rec.strategy) {
                                        if vol > 0.05 {
                                            let _io = self.io_lock.lock();
                                            let _ = write_target(
                                                rec.device_id,
                                                rec.strategy,
                                                0.0,
                                                true,
                                            );
                                        }
                                    }
                                }
                                if in_grace {
                                    *settled_volume = None;
                                }
                                None
                            } else if rec.strategy == VolumeStrategy::HardwareMute {
                                if !is_device_muted(rec.device_id).unwrap_or(true) {
                                    log::info!("Mute mode: user manually unmuted mid-duck");
                                    rec.user_overrode = true;
                                }
                                None
                            } else {
                                if let Some(current) = read_volume(rec.device_id, rec.strategy) {
                                    match *settled_volume {
                                        None => {
                                            *settled_volume = Some(current);
                                        }
                                        Some(baseline) => {
                                            if (current - baseline).abs()
                                                > MANUAL_OVERRIDE_THRESHOLD
                                            {
                                                log::info!(
                                                    "Mute mode: user manually adjusted volume mid-duck ({baseline:.2} -> {current:.2}); adopting user level"
                                                );
                                                rec.user_overrode = true;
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
            } else {
                None
            }
        };

        if let Some(MidDuckAction::DeviceChanged { old_rec }) = action {
            log::info!("Mute mode: default output device changed mid-duck; transferring duck");
            self.fade_gen.fetch_add(1, Ordering::SeqCst);
            if !old_rec.was_already_silent && !old_rec.user_overrode {
                let _io = self.io_lock.lock();
                clear_mute_if_supported(old_rec.device_id);
                let _ = write_target(
                    old_rec.device_id,
                    old_rec.strategy,
                    old_rec.saved_volume,
                    false,
                );
            }
            // Duck the new device (instant during Grace so HFP->A2DP swap doesn't leak audio).
            self.duck(if in_grace { 0 } else { fade_ms });
        }
    }

    /// Restores audio smoothly over `fade_ms` (or immediately if `fade_ms == 0`).
    /// Preserves `DuckRecord` until the fade-in completes so re-entering duck mid-fade-in
    /// never loses the original pre-duck volume.
    pub fn restore(&self, fade_ms: u32) {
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
                let _io = self.io_lock.lock();
                if self.fade_gen.load(Ordering::SeqCst) == generation {
                    clear_mute_if_supported(rec.device_id);
                    let _ = write_target(rec.device_id, rec.strategy, rec.saved_volume, false);
                }
            }
            RestorePlan::FadeIn {
                rec,
                was_fully_ducked,
            } => {
                // Determine starting level BEFORE clearing hardware mute so drivers that cache
                // non-zero volume behind mute don't pop loudly and skip the fade-in ramp.
                let start_vol = {
                    let _io = self.io_lock.lock();
                    if self.fade_gen.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    let muted_now = is_device_muted(rec.device_id).unwrap_or(false);
                    let start = if was_fully_ducked || muted_now {
                        let _ = write_target(rec.device_id, rec.strategy, 0.0, false);
                        clear_mute_if_supported(rec.device_id);
                        let _ = write_target(rec.device_id, rec.strategy, 0.0, false);
                        0.0
                    } else {
                        clear_mute_if_supported(rec.device_id);
                        read_volume(rec.device_id, rec.strategy)
                            .unwrap_or(0.0)
                            .min(rec.saved_volume)
                    };
                    start
                };

                let state = Arc::clone(&self.state);
                let fade_gen = Arc::clone(&self.fade_gen);
                let io_lock = Arc::clone(&self.io_lock);
                let duration = Duration::from_millis(fade_ms as u64);

                thread::spawn(move || {
                    run_fade(
                        rec.device_id,
                        rec.strategy,
                        start_vol,
                        rec.saved_volume,
                        duration,
                        generation,
                        &fade_gen,
                        &io_lock,
                    );

                    // Hold io_lock + check fade_gen so final target write is atomic with cancellation.
                    {
                        let _io = io_lock.lock();
                        if fade_gen.load(Ordering::SeqCst) == generation {
                            clear_mute_if_supported(rec.device_id);
                            let _ =
                                write_target(rec.device_id, rec.strategy, rec.saved_volume, false);
                        }
                    }

                    let mut guard = state.lock();
                    if fade_gen.load(Ordering::SeqCst) == generation {
                        *guard = None;
                    }
                });
            }
        }
    }

    /// Synchronously restores audio (used when quitting the app while ducked).
    pub fn restore_immediate(&self) {
        self.restore(0);
    }

    /// Returns true if we currently hold a ducked or fading state.
    pub fn is_ducking(&self) -> bool {
        self.state.lock().is_some()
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
    fade_gen: &AtomicU64,
    io_lock: &Mutex<()>,
) {
    let start = Instant::now();
    let total_secs = duration.as_secs_f32().max(0.001);

    loop {
        let raw_t = (start.elapsed().as_secs_f32() / total_secs).clamp(0.0, 1.0);
        let target = interpolate_fade(from, to, raw_t);

        {
            let _io = io_lock.lock();
            if fade_gen.load(Ordering::SeqCst) != generation {
                return;
            }
            let _ = write_target(device_id, strategy, target, false);
        }

        if raw_t >= 1.0 {
            return;
        }

        thread::sleep(Duration::from_millis(FADE_STEP_MS));
    }
}

fn clear_mute_if_supported(device_id: AudioObjectID) {
    if is_property_settable(
        device_id,
        kAudioDevicePropertyMute,
        kAudioObjectPropertyElementMain,
    ) {
        let _ = set_device_muted(device_id, false);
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
        let left = get_f32_output_property(device_id, kAudioDevicePropertyVolumeScalar, 1)
            .unwrap_or(1.0)
            .clamp(0.0, 1.0);
        let right = get_f32_output_property(device_id, kAudioDevicePropertyVolumeScalar, 2)
            .unwrap_or(1.0)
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
        return Some(VolumeStrategy::HardwareMute);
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
        VolumeStrategy::HardwareMute => {
            let muted = is_device_muted(device_id)?;
            Some(if muted { 0.0 } else { 1.0 })
        }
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

fn is_device_muted(device_id: AudioObjectID) -> Option<bool> {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyMute,
        mScope: kAudioObjectPropertyScopeOutput,
        mElement: kAudioObjectPropertyElementMain,
    };
    if unsafe { !AudioObjectHasProperty(device_id, NonNull::from(&address)) } {
        return None;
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
    (status == 0).then_some(val != 0)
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
    (status == 0).then_some(val)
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

        assert!((interpolate_fade(0.0, 0.8, 0.0) - 0.0).abs() < 1e-6);
        assert!((interpolate_fade(0.0, 0.8, 1.0) - 0.8).abs() < 1e-6);
        let mut prev = 0.0;
        for step in 1..=20 {
            let v = interpolate_fade(0.0, 0.8, step as f32 / 20.0);
            assert!(v >= prev - 1e-6);
            prev = v;
        }
    }

    #[test]
    fn volume_controller_starts_clean_and_queries_device_read_only() {
        let ctrl = VolumeController::new();
        assert!(!ctrl.is_ducking());
        assert_eq!(ctrl.saved_volume(), None);
        ctrl.sample_idle_volume();
        if let Some(dev) = get_default_output_device() {
            if let Some(strategy) = detect_strategy(dev) {
                let vol = read_volume(dev, strategy);
                assert!(vol.is_some());
                let v = vol.unwrap();
                assert!((0.0..=1.0).contains(&v));
            }
        }
    }
}
