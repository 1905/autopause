use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

use objc2_core_audio::{
    AudioObjectAddPropertyListener, AudioObjectGetPropertyData, AudioObjectGetPropertyDataSize,
    AudioObjectHasProperty, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectRemovePropertyListener, kAudioDevicePropertyDeviceIsRunningSomewhere,
    kAudioDevicePropertyDeviceUID, kAudioDevicePropertyNominalSampleRate,
    kAudioDevicePropertyStreamConfiguration, kAudioDevicePropertyTransportType,
    kAudioDeviceTransportTypeBluetooth, kAudioDeviceTransportTypeBluetoothLE,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyDevices,
    kAudioHardwarePropertyProcessObjectList, kAudioHardwarePropertyServiceRestarted,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyName, kAudioObjectPropertyScopeGlobal,
    kAudioObjectPropertyScopeInput, kAudioObjectPropertyScopeOutput, kAudioObjectSystemObject,
    kAudioProcessPropertyBundleID, kAudioProcessPropertyIsRunningInput, kAudioProcessPropertyPID,
};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList};
use objc2_core_foundation::{CFRetained, CFString};

const SYSTEM_OBJECT: AudioObjectID = kAudioObjectSystemObject as AudioObjectID;

static COREAUDIO_RESTART_GEN: AtomicU64 = AtomicU64::new(0);

unsafe extern "C-unwind" fn on_coreaudio_service_restarted(
    _object_id: AudioObjectID,
    _num_addresses: u32,
    _addresses: NonNull<AudioObjectPropertyAddress>,
    _client_data: *mut c_void,
) -> i32 {
    COREAUDIO_RESTART_GEN.fetch_add(1, Ordering::SeqCst);
    0
}

/// Registers a CoreAudio `kAudioHardwarePropertyServiceRestarted` listener on `kAudioObjectSystemObject`
/// so the service detects `coreaudiod` restarts and invalidates stale cached device state.
pub struct CoreAudioRestartWatcher {
    registered: bool,
}

impl CoreAudioRestartWatcher {
    pub fn register() -> Self {
        let address = AudioObjectPropertyAddress {
            mSelector: kAudioHardwarePropertyServiceRestarted,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let status = unsafe {
            AudioObjectAddPropertyListener(
                SYSTEM_OBJECT,
                NonNull::from(&address),
                Some(on_coreaudio_service_restarted),
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            log::warn!("Failed to register CoreAudio service-restart listener (status {status})");
        }
        Self {
            registered: status == 0,
        }
    }

    pub fn generation(&self) -> u64 {
        COREAUDIO_RESTART_GEN.load(Ordering::SeqCst)
    }
}

impl Drop for CoreAudioRestartWatcher {
    fn drop(&mut self) {
        if self.registered {
            let address = AudioObjectPropertyAddress {
                mSelector: kAudioHardwarePropertyServiceRestarted,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain,
            };
            let _ = unsafe {
                AudioObjectRemovePropertyListener(
                    SYSTEM_OBJECT,
                    NonNull::from(&address),
                    Some(on_coreaudio_service_restarted),
                    std::ptr::null_mut(),
                )
            };
        }
    }
}

/// An active microphone consumer detected via CoreAudio without opening any input stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicActivity {
    /// Bundle ID when available, or a stable fallback identifier (e.g. `process:sox`).
    pub bundle_id: String,
    /// Human-readable application name for display in the status popover.
    pub display_name: String,
    /// Process ID (`0` when falling back to device-level detection on older macOS).
    pub pid: i32,
}

/// Snapshot of current microphone usage across macOS.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MicSnapshot {
    /// Whether the macOS 14.2+ per-process CoreAudio API is supported.
    pub per_process: bool,
    /// Active microphone-using processes (empty when no microphone is in use).
    pub active_apps: Vec<MicActivity>,
}

/// Observation returned by polling macOS CoreAudio microphone state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MicObservation {
    /// CoreAudio query succeeded (`active_apps` may be empty when no mic is in use).
    Available(MicSnapshot),
    /// CoreAudio query failed transiently (e.g. `coreaudiod` restart or property read failure).
    /// Callers should hold state across brief outages instead of treating errors as mic inactivity.
    Unavailable { per_process: bool },
}

/// Queries macOS CoreAudio for active microphone usage without opening an audio input stream.
///
/// Because no audio stream is ever opened:
/// - macOS does not prompt for Microphone permission.
/// - Bluetooth headphones (e.g. Sony WH-1000XM4/XM5) stay in high-quality A2DP mode.
pub fn poll_mic_activity() -> MicObservation {
    if supports_process_object_list() {
        return match query_active_input_processes() {
            Some(active_apps) => MicObservation::Available(MicSnapshot {
                per_process: true,
                active_apps,
            }),
            None => MicObservation::Unavailable { per_process: true },
        };
    }

    // Fallback when `kAudioHardwarePropertyProcessObjectList` is unavailable.
    match query_running_input_devices() {
        Some(active_apps) => MicObservation::Available(MicSnapshot {
            per_process: false,
            active_apps,
        }),
        None => MicObservation::Unavailable { per_process: false },
    }
}

/// Returns the display name of the current default output device (e.g. "WH-1000XM5").
pub fn default_output_device_name() -> Option<String> {
    let device_id = get_default_output_device()?;
    get_object_cfstring(
        device_id,
        kAudioObjectPropertyName,
        kAudioObjectPropertyScopeGlobal,
    )
}

/// Returns the stable CoreAudio device UID (`kAudioDevicePropertyDeviceUID`) for `device_id`.
pub fn device_uid(device_id: AudioObjectID) -> Option<String> {
    get_object_cfstring(
        device_id,
        kAudioDevicePropertyDeviceUID,
        kAudioObjectPropertyScopeGlobal,
    )
    .filter(|uid| !uid.is_empty())
}

/// Resolves a CoreAudio device UID back to its current `AudioObjectID`, if connected.
pub fn device_id_for_uid(target_uid: &str) -> Option<AudioObjectID> {
    let devices = list_audio_devices()?;
    for device_id in devices {
        if device_id != 0 && device_uid(device_id).as_deref() == Some(target_uid) {
            return Some(device_id);
        }
    }
    None
}

/// Returns true if `device_id` uses Bluetooth or Bluetooth LE transport.
pub fn is_bluetooth_device(device_id: AudioObjectID) -> bool {
    matches!(
        get_u32_property(
            device_id,
            kAudioDevicePropertyTransportType,
            kAudioObjectPropertyScopeGlobal
        ),
        Some(t) if t == kAudioDeviceTransportTypeBluetooth || t == kAudioDeviceTransportTypeBluetoothLE
    )
}

/// Returns the current nominal sample rate (Hz) of `device_id` (e.g. 48000.0 for A2DP, 16000.0 for HFP).
pub fn device_nominal_sample_rate(device_id: AudioObjectID) -> Option<f64> {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyNominalSampleRate,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut rate: f64 = 0.0;
    let mut size = size_of::<f64>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut rate).cast::<c_void>(),
        )
    };
    (status == 0 && rate > 0.0).then_some(rate)
}

pub fn get_default_output_device() -> Option<AudioObjectID> {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyDefaultOutputDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut device_id: AudioObjectID = 0;
    let mut size = size_of::<AudioObjectID>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut device_id).cast::<c_void>(),
        )
    };
    if status == 0 && device_id != 0 {
        Some(device_id)
    } else {
        None
    }
}

fn supports_process_object_list() -> bool {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyProcessObjectList,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    unsafe { AudioObjectHasProperty(SYSTEM_OBJECT, NonNull::from(&address)) }
}

/// Primary detection path (macOS 14.2+): queries CoreAudio's process object list.
/// Retries up to 3 times if the list grows between `GetPropertyDataSize` and `GetPropertyData`.
fn query_active_input_processes() -> Option<Vec<MicActivity>> {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyProcessObjectList,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };

    let mut objects = Vec::new();
    let mut fetched = false;

    for _ in 0..3 {
        let mut data_size: u32 = 0;
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                SYSTEM_OBJECT,
                NonNull::from(&address),
                0,
                std::ptr::null(),
                NonNull::from(&mut data_size),
            )
        };
        if status != 0 {
            continue;
        }
        let count = (data_size as usize) / size_of::<AudioObjectID>();
        if count == 0 {
            return Some(Vec::new());
        }

        // Allocate modest headroom so a new audio process opening mid-query doesn't trigger
        // `kAudioHardwareBadPropertySizeError`.
        let capacity = count + 8;
        objects.clear();
        objects.resize(capacity, 0 as AudioObjectID);
        let mut io_size = (capacity * size_of::<AudioObjectID>()) as u32;
        let Some(ptr) = NonNull::new(objects.as_mut_ptr()) else {
            return Some(Vec::new());
        };
        let status = unsafe {
            AudioObjectGetPropertyData(
                SYSTEM_OBJECT,
                NonNull::from(&address),
                0,
                std::ptr::null(),
                NonNull::from(&mut io_size),
                ptr.cast::<c_void>(),
            )
        };
        if status == 0 {
            let actual_count = ((io_size as usize) / size_of::<AudioObjectID>()).min(capacity);
            objects.truncate(actual_count);
            fetched = true;
            break;
        }
    }

    if !fetched {
        return None;
    }

    let self_pid = std::process::id() as i32;
    let mut active = Vec::new();
    let mut failed_reads = 0usize;

    for obj_id in objects {
        if obj_id == 0 {
            continue;
        }
        let Some(running_input) = get_u32_property(
            obj_id,
            kAudioProcessPropertyIsRunningInput,
            kAudioObjectPropertyScopeGlobal,
        ) else {
            failed_reads += 1;
            continue;
        };
        if running_input == 0 {
            continue;
        }

        // Skip dying/invalid CoreAudio process objects so we never record bogus "pid:0" entries.
        let Some(pid) = get_i32_property(
            obj_id,
            kAudioProcessPropertyPID,
            kAudioObjectPropertyScopeGlobal,
        )
        .filter(|pid| *pid > 0) else {
            continue;
        };
        if pid == self_pid {
            continue;
        }

        let raw_bundle_id = get_object_cfstring(
            obj_id,
            kAudioProcessPropertyBundleID,
            kAudioObjectPropertyScopeGlobal,
        )
        .unwrap_or_default()
        .trim()
        .to_string();

        let (bundle_id, display_name) = resolve_app_identity(pid, &raw_bundle_id);

        if !active
            .iter()
            .any(|item: &MicActivity| item.bundle_id == bundle_id && item.pid == pid)
        {
            active.push(MicActivity {
                bundle_id,
                display_name,
                pid,
            });
        }
    }

    // If no active mic process was found and one or more IsRunningInput reads failed,
    // treat this poll as transiently unavailable rather than confirmed microphone inactivity.
    if active.is_empty() && failed_reads > 0 {
        return None;
    }

    Some(active)
}

fn list_audio_devices() -> Option<Vec<AudioObjectID>> {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioHardwarePropertyDevices,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };

    for _ in 0..3 {
        let mut data_size: u32 = 0;
        let status = unsafe {
            AudioObjectGetPropertyDataSize(
                SYSTEM_OBJECT,
                NonNull::from(&address),
                0,
                std::ptr::null(),
                NonNull::from(&mut data_size),
            )
        };
        if status != 0 {
            continue;
        }
        let count = (data_size as usize) / size_of::<AudioObjectID>();
        if count == 0 {
            return Some(Vec::new());
        }
        let capacity = count + 4;
        let mut devices = vec![0 as AudioObjectID; capacity];
        let mut io_size = (capacity * size_of::<AudioObjectID>()) as u32;
        let ptr = NonNull::new(devices.as_mut_ptr())?;
        let status = unsafe {
            AudioObjectGetPropertyData(
                SYSTEM_OBJECT,
                NonNull::from(&address),
                0,
                std::ptr::null(),
                NonNull::from(&mut io_size),
                ptr.cast::<c_void>(),
            )
        };
        if status == 0 {
            let actual_count = ((io_size as usize) / size_of::<AudioObjectID>()).min(capacity);
            devices.truncate(actual_count);
            return Some(devices);
        }
    }

    None
}

/// Fallback detection path when `kAudioHardwarePropertyProcessObjectList` is unavailable:
/// checks `DeviceIsRunningSomewhere` on input-only devices.
fn query_running_input_devices() -> Option<Vec<MicActivity>> {
    let devices = list_audio_devices()?;
    let default_output = get_default_output_device();
    let mut active = Vec::new();
    let mut failed_reads = 0usize;

    for device_id in devices {
        if device_id == 0 {
            continue;
        }
        if !device_has_channels_in_scope(device_id, kAudioObjectPropertyScopeInput) {
            continue;
        }
        // On bidirectional devices (e.g. USB/BT headsets, aggregate devices),
        // `DeviceIsRunningSomewhere` also reports playback activity. Skip the active output
        // device in this legacy fallback path to avoid permanently self-triggering on music.
        if default_output == Some(device_id)
            && device_has_channels_in_scope(device_id, kAudioObjectPropertyScopeOutput)
        {
            continue;
        }

        let Some(running) = get_u32_property(
            device_id,
            kAudioDevicePropertyDeviceIsRunningSomewhere,
            kAudioObjectPropertyScopeInput,
        ) else {
            failed_reads += 1;
            continue;
        };
        if running != 0 {
            // Device-level fallback cannot identify which application opened the microphone,
            // so leave `display_name` empty ("Muted for mic" / "Paused for mic").
            active.push(MicActivity {
                bundle_id: format!("device:{device_id}"),
                display_name: String::new(),
                pid: 0,
            });
        }
    }

    if active.is_empty() && failed_reads > 0 {
        return None;
    }

    Some(active)
}

fn device_has_channels_in_scope(device_id: AudioObjectID, scope: u32) -> bool {
    let address = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyStreamConfiguration,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut data_size: u32 = 0;
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            device_id,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut data_size),
        )
    };
    let header_size = offset_of!(AudioBufferList, mBuffers);
    if status != 0 || (data_size as usize) < header_size {
        return false;
    }

    // Allocate 8-byte aligned storage so reading `AudioBufferList` / `AudioBuffer` is properly aligned.
    let word_count = (data_size as usize).div_ceil(size_of::<u64>());
    let mut aligned_buf = vec![0u64; word_count];
    let mut io_size = (word_count * size_of::<u64>()) as u32;
    let Some(ptr) = NonNull::new(aligned_buf.as_mut_ptr()) else {
        return false;
    };
    let status = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut io_size),
            ptr.cast::<c_void>(),
        )
    };
    let bytes_written = (io_size as usize).min(word_count * size_of::<u64>());
    if status != 0 || bytes_written < header_size {
        return false;
    }

    unsafe {
        // Use raw pointers (never `&AudioBufferList`) so indexing past the 1-element
        // `mBuffers` flexible-array member obeys Stacked/Tree Borrows provenance rules.
        let list_ptr = aligned_buf.as_ptr() as *const AudioBufferList;
        let num_buffers = std::ptr::addr_of!((*list_ptr).mNumberBuffers).read() as usize;
        let max_buffers = bytes_written.saturating_sub(header_size) / size_of::<AudioBuffer>();
        let count = num_buffers.min(max_buffers);
        let buffers_ptr = (aligned_buf.as_ptr() as *const u8)
            .add(header_size)
            .cast::<AudioBuffer>();
        for i in 0..count {
            let buffer = buffers_ptr.add(i).read();
            if buffer.mNumberChannels > 0 {
                return true;
            }
        }
    }
    false
}

fn get_u32_property(object_id: AudioObjectID, selector: u32, scope: u32) -> Option<u32> {
    let address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut val: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object_id,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut val).cast::<c_void>(),
        )
    };
    (status == 0).then_some(val)
}

fn get_i32_property(object_id: AudioObjectID, selector: u32, scope: u32) -> Option<i32> {
    let address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut val: i32 = 0;
    let mut size = size_of::<i32>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object_id,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut val).cast::<c_void>(),
        )
    };
    (status == 0).then_some(val)
}

fn get_object_cfstring(object_id: AudioObjectID, selector: u32, scope: u32) -> Option<String> {
    let address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: scope,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut cf_ptr: *const CFString = std::ptr::null();
    let mut size = size_of::<*const CFString>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            object_id,
            NonNull::from(&address),
            0,
            std::ptr::null(),
            NonNull::from(&mut size),
            NonNull::from(&mut cf_ptr).cast::<c_void>(),
        )
    };
    if status != 0 {
        return None;
    }
    let non_null = NonNull::new(cf_ptr as *mut CFString)?;
    // CoreAudio GetPropertyData returns a +1 retained CFStringRef; CFRetained::from_raw releases on drop.
    let cf_str = unsafe { CFRetained::from_raw(non_null) };
    Some(cf_str.to_string())
}

/// Resolves a stable `(bundle_id, display_name)` pair from CoreAudio metadata + PID path.
fn resolve_app_identity(pid: i32, raw_bundle_id: &str) -> (String, String) {
    let proc_path = if pid > 0 {
        process_path_for_pid(pid)
    } else {
        None
    };

    let bundle_id = if !raw_bundle_id.is_empty() {
        raw_bundle_id.to_string()
    } else if let Some(ref path) = proc_path {
        let exe = Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        format!("process:{exe}")
    } else {
        format!("pid:{pid}")
    };

    let display_name = friendly_name_from_identity(&bundle_id, proc_path.as_deref());
    (bundle_id, display_name)
}

fn friendly_name_from_identity(bundle_id: &str, proc_path: Option<&str>) -> String {
    if bundle_id.starts_with("com.apple.SpeechRecognitionCore")
        || bundle_id.starts_with("com.apple.speech.")
        || bundle_id == "com.apple.DictationIM"
        || bundle_id == "com.apple.inputmethod.ironwood"
    {
        return "Apple Dictation".to_string();
    }
    if bundle_id == "com.bytedance.inputmethod.doubaoime" {
        return "Doubao IME".to_string();
    }

    // Prefer the enclosing `.app` bundle name from the executable path when available.
    if let Some(path) = proc_path {
        for component in Path::new(path).components() {
            if let Some(s) = component.as_os_str().to_str() {
                if let Some(app_name) = s.strip_suffix(".app") {
                    if !app_name.is_empty() {
                        return app_name.to_string();
                    }
                }
            }
        }
    }

    // If we don't have a real enclosing `.app` bundle or recognized app identity
    // (e.g. anonymous daemon / `pid:*` / `process:*` / generic system helper),
    // leave empty so the UI displays "Muted for mic" instead of guessing.
    if bundle_id.is_empty()
        || bundle_id.starts_with("pid:")
        || bundle_id.starts_with("process:")
        || bundle_id.starts_with("device:")
        || bundle_id.starts_with("com.apple.audio.")
    {
        return String::new();
    }

    bundle_id
        .rsplit('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string()
}

fn process_path_for_pid(pid: i32) -> Option<String> {
    unsafe extern "C" {
        fn proc_pidpath(pid: libc::c_int, buffer: *mut c_void, buffersize: u32) -> libc::c_int;
    }

    const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;
    let mut buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE];
    let len = unsafe { proc_pidpath(pid, buf.as_mut_ptr().cast::<c_void>(), buf.len() as u32) };
    if len <= 0 {
        return None;
    }
    let bytes = &buf[..len as usize];
    std::str::from_utf8(bytes).ok().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_app_bundle_display_name() {
        assert_eq!(
            friendly_name_from_identity(
                "com.openai.chat",
                Some("/Applications/ChatGPT.app/Contents/MacOS/ChatGPT")
            ),
            "ChatGPT"
        );
        assert_eq!(
            friendly_name_from_identity("com.apple.SpeechRecognitionCore.speechrecognitiond", None),
            "Apple Dictation"
        );
        assert_eq!(friendly_name_from_identity("process:sox", Some("/opt/homebrew/bin/sox")), "");
        assert_eq!(friendly_name_from_identity("device:42", None), "");
    }

    #[test]
    fn poll_mic_activity_does_not_panic_on_macos() {
        match poll_mic_activity() {
            MicObservation::Available(snapshot) => assert!(snapshot.per_process),
            MicObservation::Unavailable { per_process } => assert!(per_process),
        }
    }

    #[test]
    fn restart_watcher_registers_and_drops_cleanly() {
        let watcher = CoreAudioRestartWatcher::register();
        let _ = watcher.generation();
    }
}
