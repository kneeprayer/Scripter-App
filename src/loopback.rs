//! Native macOS CoreAudio Process Tap (macOS 14.2+) system audio loopback capture.
//!
//! Captures PC playback audio (video conferences, YouTube, streaming, etc.) directly
//! without requiring any virtual audio driver (e.g. BlackHole), and also supports
//! targeting a specific CoreAudio output device UID or any hardware/virtual input device.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::msg_send;
use objc2_foundation::{NSArray, NSDictionary, NSNumber, NSString, NSUUID};

use crate::audio::{LinearResampler, TARGET_SAMPLE_RATE, list_input_devices, push_mono_samples};

const CHUNK_SAMPLES: usize = 1_600; // 100ms at 16kHz

type AudioObjectID = u32;
type AudioDeviceIOProcID = *mut c_void;
type OSStatus = i32;

const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
const K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT: u32 = u32::from_be_bytes(*b"inpt");
const K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT: u32 = u32::from_be_bytes(*b"outp");
const K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN: u32 = 0;

const K_AUDIO_HARDWARE_PROPERTY_DEVICES: u32 = u32::from_be_bytes(*b"dev#");
const K_AUDIO_OBJECT_PROPERTY_NAME: u32 = u32::from_be_bytes(*b"lnam");
const K_AUDIO_DEVICE_PROPERTY_DEVICE_UID: u32 = u32::from_be_bytes(*b"uid ");
const K_AUDIO_DEVICE_PROPERTY_STREAMS: u32 = u32::from_be_bytes(*b"stm#");
const K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT: u32 = u32::from_be_bytes(*b"sfmt");
const K_AUDIO_TAP_PROPERTY_FORMAT: u32 = u32::from_be_bytes(*b"tfmt");

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioObjectPropertyAddress {
    m_selector: u32,
    m_scope: u32,
    m_element: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AudioStreamBasicDescription {
    m_sample_rate: f64,
    m_format_id: u32,
    m_format_flags: u32,
    m_bytes_per_packet: u32,
    m_frames_per_packet: u32,
    m_bytes_per_frame: u32,
    m_channels_per_frame: u32,
    m_bits_per_channel: u32,
    m_reserved: u32,
}

#[repr(C)]
struct AudioBuffer {
    m_number_channels: u32,
    m_data_byte_size: u32,
    m_data: *mut c_void,
}

#[repr(C)]
struct AudioBufferList {
    m_number_buffers: u32,
    m_buffers: [AudioBuffer; 1],
}

type AudioDeviceIOProc = unsafe extern "C" fn(
    in_device: AudioObjectID,
    in_now: *const c_void,
    in_input_data: *const AudioBufferList,
    in_input_time: *const c_void,
    out_output_data: *mut AudioBufferList,
    in_output_time: *const c_void,
    in_client_data: *mut c_void,
) -> OSStatus;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        out_data_size: *mut u32,
    ) -> OSStatus;

    fn AudioObjectGetPropertyData(
        in_object_id: AudioObjectID,
        in_address: *const AudioObjectPropertyAddress,
        in_qualifier_data_size: u32,
        in_qualifier_data: *const c_void,
        io_data_size: *mut u32,
        out_data: *mut c_void,
    ) -> OSStatus;

    fn AudioHardwareCreateProcessTap(
        in_description: *mut AnyObject,
        out_tap_id: *mut AudioObjectID,
    ) -> OSStatus;

    fn AudioHardwareDestroyProcessTap(in_tap_id: AudioObjectID) -> OSStatus;

    fn AudioHardwareCreateAggregateDevice(
        in_description: *const c_void,
        out_device_id: *mut AudioObjectID,
    ) -> OSStatus;

    fn AudioHardwareDestroyAggregateDevice(in_device_id: AudioObjectID) -> OSStatus;

    fn AudioDeviceCreateIOProcID(
        in_device: AudioObjectID,
        in_proc: AudioDeviceIOProc,
        in_client_data: *mut c_void,
        out_io_proc_id: *mut AudioDeviceIOProcID,
    ) -> OSStatus;

    fn AudioDeviceDestroyIOProcID(
        in_device: AudioObjectID,
        in_io_proc_id: AudioDeviceIOProcID,
    ) -> OSStatus;

    fn AudioDeviceStart(
        in_device: AudioObjectID,
        in_proc_id: AudioDeviceIOProcID,
    ) -> OSStatus;

    fn AudioDeviceStop(
        in_device: AudioObjectID,
        in_proc_id: AudioDeviceIOProcID,
    ) -> OSStatus;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopbackDeviceOption {
    /// `"system"`, `"output:<uid>"`, or `"input:<name>"`
    pub id: String,
    pub label: String,
}

/// Lists all available loopback targets:
/// 1. Built-in macOS global system audio tap (`"system"`)
/// 2. Individual CoreAudio output devices (`"output:<uid>"`)
/// 3. Any virtual or hardware loopback input devices (`"input:<name>"`)
pub fn list_loopback_devices() -> Vec<LoopbackDeviceOption> {
    let mut out = vec![LoopbackDeviceOption {
        id: "system".to_owned(),
        label: "전체 시스템 오디오 (macOS 내장 루프백)".to_owned(),
    }];

    for (uid, name) in list_coreaudio_output_devices() {
        // Skip our own transient aggregate devices if any
        if name.contains("Scripter Loopback") {
            continue;
        }
        out.push(LoopbackDeviceOption {
            id: format!("output:{uid}"),
            label: format!("출력 루프백 · {name}"),
        });
    }

    for name in list_input_devices() {
        let lower = name.to_ascii_lowercase();
        let is_virtual_or_iface = lower.contains("blackhole")
            || lower.contains("loopback")
            || lower.contains("soundflower")
            || lower.contains("vb-cable")
            || lower.contains("virtual")
            || lower.contains("aggregate")
            || lower.contains("e4x4")
            || lower.contains("scarlett")
            || lower.contains("audient")
            || lower.contains("motu")
            || lower.contains("rme");
        if is_virtual_or_iface {
            out.push(LoopbackDeviceOption {
                id: format!("input:{name}"),
                label: format!("입력 루프백 장치 · {name}"),
            });
        }
    }

    out
}

fn list_coreaudio_output_devices() -> Vec<(String, String)> {
    let mut result = Vec::new();
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_HARDWARE_PROPERTY_DEVICES,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };

    let mut data_size: u32 = 0;
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut data_size,
        )
    };
    if status != 0 || data_size == 0 {
        return result;
    }

    let count = data_size as usize / std::mem::size_of::<AudioObjectID>();
    let mut ids = vec![0u32; count];
    let status = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut data_size,
            ids.as_mut_ptr().cast(),
        )
    };
    if status != 0 {
        return result;
    }

    for dev_id in ids {
        if !device_has_output_streams(dev_id) {
            continue;
        }
        let Some(uid) = get_device_string_prop(dev_id, K_AUDIO_DEVICE_PROPERTY_DEVICE_UID) else {
            continue;
        };
        let name = get_device_string_prop(dev_id, K_AUDIO_OBJECT_PROPERTY_NAME)
            .unwrap_or_else(|| uid.clone());
        result.push((uid, name));
    }
    result
}

fn device_has_output_streams(dev_id: AudioObjectID) -> bool {
    let addr = AudioObjectPropertyAddress {
        m_selector: K_AUDIO_DEVICE_PROPERTY_STREAMS,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_OUTPUT,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut size: u32 = 0;
    let status =
        unsafe { AudioObjectGetPropertyDataSize(dev_id, &addr, 0, ptr::null(), &mut size) };
    status == 0 && size > 0
}

fn get_device_string_prop(dev_id: AudioObjectID, selector: u32) -> Option<String> {
    let addr = AudioObjectPropertyAddress {
        m_selector: selector,
        m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
        m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
    };
    let mut raw: *mut NSString = ptr::null_mut();
    let mut size = std::mem::size_of::<*mut NSString>() as u32;
    let status = unsafe {
        AudioObjectGetPropertyData(
            dev_id,
            &addr,
            0,
            ptr::null(),
            &mut size,
            (&mut raw as *mut *mut NSString).cast(),
        )
    };
    if status != 0 || raw.is_null() {
        return None;
    }
    // CoreAudio GetPropertyData returns a +1 owned CFStringRef (toll-free bridged to NSString)
    let ns = unsafe { Retained::from_raw(raw)? };
    Some(ns.to_string())
}

/// macOS has no API to query System Audio Recording consent, but without it a tap delivers only
/// digital silence. One non-zero sample therefore proves that consent was given.
static SYSTEM_AUDIO_HEARD: AtomicBool = AtomicBool::new(false);
static LISTEN_WANTED: AtomicBool = AtomicBool::new(false);
static LISTENING: AtomicBool = AtomicBool::new(false);

pub fn system_audio_heard() -> bool {
    SYSTEM_AUDIO_HEARD.load(Ordering::Relaxed)
}

/// While `wanted`, keeps a tap open in the background until it hears something; the audio itself is
/// discarded. Call it repeatedly with the current state: it stops soon after `wanted` turns false.
pub fn listen_for_system_audio(wanted: bool) {
    LISTEN_WANTED.store(wanted, Ordering::SeqCst);
    if !wanted || system_audio_heard() || LISTENING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        let (tx, _) = std::sync::mpsc::channel();
        // A failed start also waits here, so it is not retried until the user comes back.
        let tap = ProcessTapCapture::start(None, tx);
        while LISTEN_WANTED.load(Ordering::SeqCst) && !system_audio_heard() {
            std::thread::sleep(Duration::from_millis(100));
        }
        drop(tap);
        LISTENING.store(false, Ordering::SeqCst);
    });
}

fn note_audible(samples: &[f32]) {
    if !system_audio_heard() && samples.iter().any(|&s| s != 0.0) {
        SYSTEM_AUDIO_HEARD.store(true, Ordering::Relaxed);
    }
}

struct TapCallbackCtx {
    resampler: LinearResampler,
    pending: Vec<i16>,
    tx: Sender<Vec<u8>>,
}

unsafe extern "C" fn tap_io_proc(
    _in_device: AudioObjectID,
    _in_now: *const c_void,
    in_input_data: *const AudioBufferList,
    _in_input_time: *const c_void,
    _out_output_data: *mut AudioBufferList,
    _in_output_time: *const c_void,
    in_client_data: *mut c_void,
) -> OSStatus {
    if in_input_data.is_null() || in_client_data.is_null() {
        return 0;
    }
    let ctx = unsafe { &mut *(in_client_data as *mut TapCallbackCtx) };
    let list = unsafe { &*in_input_data };
    let num_bufs = list.m_number_buffers as usize;
    if num_bufs == 0 {
        return 0;
    }
    let bufs = unsafe { std::slice::from_raw_parts(list.m_buffers.as_ptr(), num_bufs) };

    if num_bufs == 1 {
        // Interleaved float32 buffer (or mono float32)
        let buf = &bufs[0];
        if buf.m_data.is_null() || buf.m_data_byte_size == 0 {
            return 0;
        }
        let channels = (buf.m_number_channels as usize).max(1);
        let sample_count = buf.m_data_byte_size as usize / std::mem::size_of::<f32>();
        let samples = unsafe { std::slice::from_raw_parts(buf.m_data as *const f32, sample_count) };
        note_audible(samples);
        let mono = samples.chunks(channels).map(|frame| {
            let sum: f32 = frame.iter().copied().sum();
            sum / channels as f32
        });
        push_mono_samples(mono, &mut ctx.resampler, &mut ctx.pending, &ctx.tx, CHUNK_SAMPLES);
    } else {
        // Non-interleaved float32 buffers (one buffer per channel)
        let first = &bufs[0];
        if first.m_data.is_null() || first.m_data_byte_size == 0 {
            return 0;
        }
        let frames = first.m_data_byte_size as usize / std::mem::size_of::<f32>();
        let chan_slices: Vec<&[f32]> = bufs
            .iter()
            .filter(|b| !b.m_data.is_null() && b.m_data_byte_size >= first.m_data_byte_size)
            .map(|b| unsafe { std::slice::from_raw_parts(b.m_data as *const f32, frames) })
            .collect();
        if chan_slices.is_empty() {
            return 0;
        }
        chan_slices.iter().for_each(|s| note_audible(s));
        let ch_count = chan_slices.len() as f32;
        let mono = (0..frames).map(|i| {
            let mut sum = 0.0f32;
            for s in &chan_slices {
                sum += s[i];
            }
            sum / ch_count
        });
        push_mono_samples(mono, &mut ctx.resampler, &mut ctx.pending, &ctx.tx, CHUNK_SAMPLES);
    }
    0
}

/// One-shot probe that touches macOS CoreAudio Process Tap (`kTCCServiceAudioCapture`) and
/// immediately releases it without keeping audio capture or STT running.
/// - If System Audio Recording is already authorized: completes silently in ~15ms (no dialog).
/// - If not yet authorized: triggers macOS's one-time System Audio Recording consent dialog
///   immediately (e.g. on app startup or from the Permissions Guide) instead of waiting until
///   the user manually enables Speech Recognition.
pub fn probe_system_audio_capture() -> bool {
    let (tx, _rx) = std::sync::mpsc::channel();
    match ProcessTapCapture::start(None, tx) {
        Ok(cap) => {
            drop(cap);
            true
        }
        Err(_) => false,
    }
}

pub struct ProcessTapCapture {
    tap_id: AudioObjectID,
    agg_device_id: AudioObjectID,
    io_proc_id: AudioDeviceIOProcID,
    ctx_ptr: *mut TapCallbackCtx,
}

// SAFETY: ProcessTapCapture holds opaque CoreAudio handles that are stopped and freed only in Drop.
unsafe impl Send for ProcessTapCapture {}

impl ProcessTapCapture {
    /// Starts capturing system audio via macOS CoreAudio Process Tap.
    /// `output_device_uid`: `None` for global all-process mixdown, or `Some(uid)` for a specific output device.
    pub fn start(output_device_uid: Option<&str>, chunk_tx: Sender<Vec<u8>>) -> Result<Self, String> {
        let tap_cls = AnyClass::get(c"CATapDescription").ok_or_else(|| {
            "이 macOS 버전에서는 CoreAudio Process Tap(macOS 14.2+)을 사용할 수 없습니다".to_owned()
        })?;

        let desc: Retained<AnyObject> = unsafe {
            let alloc: *mut AnyObject = msg_send![tap_cls, alloc];
            let empty_procs: Retained<NSArray<NSNumber>> = NSArray::new();
            let obj: *mut AnyObject = if let Some(uid) = output_device_uid {
                let uid_ns = NSString::from_str(uid);
                msg_send![
                    alloc,
                    initExcludingProcesses: &*empty_procs,
                    andDeviceUID: &*uid_ns,
                    withStream: 0_isize
                ]
            } else {
                msg_send![alloc, initMonoGlobalTapButExcludeProcesses: &*empty_procs]
            };
            Retained::from_raw(obj)
                .ok_or_else(|| "CATapDescription 생성에 실패했습니다".to_owned())?
        };

        unsafe {
            let name_ns = NSString::from_str("Scripter Loopback");
            let _: () = msg_send![&*desc, setName: &*name_ns];
            // CATapUnmuted = 0: capture audio while continuing normal speaker/headphone playback
            let _: () = msg_send![&*desc, setMuteBehavior: 0_isize];
            let _: () = msg_send![&*desc, setPrivate: Bool::YES];
        }

        let mut tap_id: AudioObjectID = 0;
        let status = unsafe {
            AudioHardwareCreateProcessTap(Retained::as_ptr(&desc) as *mut AnyObject, &mut tap_id)
        };
        if status != 0 || tap_id == 0 {
            return Err(format!(
                "시스템 오디오 루프백 생성 실패 (OSStatus={status}). macOS 설정 → 개인정보 보호 및 보안 → 화면 및 시스템 오디오 녹음에서 Scripter 권한을 허용해 주세요."
            ));
        }

        // Read tap UUID string
        let tap_uuid_str: Retained<NSString> = unsafe {
            let uuid: Retained<AnyObject> = msg_send![&*desc, UUID];
            msg_send![&*uuid, UUIDString]
        };

        // Read tap stream format to learn exact sample rate
        let mut asbd = AudioStreamBasicDescription::default();
        let mut fmt_size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
        let fmt_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_TAP_PROPERTY_FORMAT,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_GLOBAL,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        let fmt_status = unsafe {
            AudioObjectGetPropertyData(
                tap_id,
                &fmt_addr,
                0,
                ptr::null(),
                &mut fmt_size,
                (&mut asbd as *mut AudioStreamBasicDescription).cast(),
            )
        };
        let mut sample_rate = if fmt_status == 0 && asbd.m_sample_rate > 1000.0 {
            asbd.m_sample_rate.round() as u32
        } else {
            48_000
        };

        // Build private CoreAudio aggregate device dictionary referencing our Process Tap
        let agg_uid = NSUUID::new().UUIDString();
        let agg_name = NSString::from_str("Scripter Loopback");
        let num_true = NSNumber::new_bool(true);

        let k_uid = NSString::from_str("uid");
        let k_name = NSString::from_str("name");
        let k_private = NSString::from_str("private");
        let k_taps = NSString::from_str("taps");
        let k_tap_autostart = NSString::from_str("tapautostart");
        let k_drift = NSString::from_str("drift");

        let sub_tap_dict: Retained<NSDictionary<NSString, AnyObject>> = unsafe {
            let keys: [&NSString; 2] = [&k_uid, &k_drift];
            let vals: [&AnyObject; 2] = [
                &*(&*tap_uuid_str as *const NSString as *const AnyObject),
                &*(&*num_true as *const NSNumber as *const AnyObject),
            ];
            NSDictionary::from_slices(&keys, &vals)
        };
        let tap_list: Retained<NSArray<AnyObject>> = unsafe {
            let items: [&AnyObject; 1] = [
                &*(&*sub_tap_dict as *const NSDictionary<NSString, AnyObject> as *const AnyObject),
            ];
            NSArray::from_slice(&items)
        };
        let agg_dict: Retained<NSDictionary<NSString, AnyObject>> = unsafe {
            let keys: [&NSString; 5] = [&k_name, &k_uid, &k_private, &k_tap_autostart, &k_taps];
            let vals: [&AnyObject; 5] = [
                &*(&*agg_name as *const NSString as *const AnyObject),
                &*(&*agg_uid as *const NSString as *const AnyObject),
                &*(&*num_true as *const NSNumber as *const AnyObject),
                &*(&*num_true as *const NSNumber as *const AnyObject),
                &*(&*tap_list as *const NSArray<AnyObject> as *const AnyObject),
            ];
            NSDictionary::from_slices(&keys, &vals)
        };

        let mut agg_device_id: AudioObjectID = 0;
        let status = unsafe {
            AudioHardwareCreateAggregateDevice(
                Retained::as_ptr(&agg_dict).cast(),
                &mut agg_device_id,
            )
        };
        if status != 0 || agg_device_id == 0 {
            unsafe {
                let _ = AudioHardwareDestroyProcessTap(tap_id);
            }
            return Err(format!(
                "루프백 통합 오디오 장치 생성 실패 (OSStatus={status})"
            ));
        }

        // Refine sample rate from aggregate device input stream format if available
        let mut dev_asbd = AudioStreamBasicDescription::default();
        let mut dev_fmt_size = std::mem::size_of::<AudioStreamBasicDescription>() as u32;
        let dev_fmt_addr = AudioObjectPropertyAddress {
            m_selector: K_AUDIO_DEVICE_PROPERTY_STREAM_FORMAT,
            m_scope: K_AUDIO_OBJECT_PROPERTY_SCOPE_INPUT,
            m_element: K_AUDIO_OBJECT_PROPERTY_ELEMENT_MAIN,
        };
        if unsafe {
            AudioObjectGetPropertyData(
                agg_device_id,
                &dev_fmt_addr,
                0,
                ptr::null(),
                &mut dev_fmt_size,
                (&mut dev_asbd as *mut AudioStreamBasicDescription).cast(),
            )
        } == 0
            && dev_asbd.m_sample_rate > 1000.0
        {
            sample_rate = dev_asbd.m_sample_rate.round() as u32;
        }

        let ctx = Box::new(TapCallbackCtx {
            resampler: LinearResampler::new(sample_rate, TARGET_SAMPLE_RATE),
            pending: Vec::with_capacity(CHUNK_SAMPLES * 2),
            tx: chunk_tx,
        });
        let ctx_ptr = Box::into_raw(ctx);

        let mut io_proc_id: AudioDeviceIOProcID = ptr::null_mut();
        let status = unsafe {
            AudioDeviceCreateIOProcID(agg_device_id, tap_io_proc, ctx_ptr.cast(), &mut io_proc_id)
        };
        if status != 0 || io_proc_id.is_null() {
            unsafe {
                let _ = Box::from_raw(ctx_ptr);
                let _ = AudioHardwareDestroyAggregateDevice(agg_device_id);
                let _ = AudioHardwareDestroyProcessTap(tap_id);
            }
            return Err(format!("루프백 IOProc 등록 실패 (OSStatus={status})"));
        }

        let status = unsafe { AudioDeviceStart(agg_device_id, io_proc_id) };
        if status != 0 {
            unsafe {
                let _ = AudioDeviceDestroyIOProcID(agg_device_id, io_proc_id);
                let _ = Box::from_raw(ctx_ptr);
                let _ = AudioHardwareDestroyAggregateDevice(agg_device_id);
                let _ = AudioHardwareDestroyProcessTap(tap_id);
            }
            return Err(format!(
                "루프백 오디오 캡처 시작 실패 (OSStatus={status}). 시스템 오디오 녹음 권한을 확인해 주세요."
            ));
        }

        Ok(Self {
            tap_id,
            agg_device_id,
            io_proc_id,
            ctx_ptr,
        })
    }
}

impl Drop for ProcessTapCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = AudioDeviceStop(self.agg_device_id, self.io_proc_id);
            let _ = AudioDeviceDestroyIOProcID(self.agg_device_id, self.io_proc_id);
            let _ = AudioHardwareDestroyAggregateDevice(self.agg_device_id);
            let _ = AudioHardwareDestroyProcessTap(self.tap_id);
            let _ = Box::from_raw(self.ctx_ptr);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_sound_counts_as_system_audio_consent() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut ctx = TapCallbackCtx {
            resampler: LinearResampler::new(48_000, TARGET_SAMPLE_RATE),
            pending: Vec::new(),
            tx,
        };
        let mut feed = |samples: &mut [f32]| {
            let list = AudioBufferList {
                m_number_buffers: 1,
                m_buffers: [AudioBuffer {
                    m_number_channels: 1,
                    m_data_byte_size: std::mem::size_of_val(samples) as u32,
                    m_data: samples.as_mut_ptr().cast(),
                }],
            };
            unsafe {
                tap_io_proc(
                    0,
                    ptr::null(),
                    &list,
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null(),
                    (&mut ctx as *mut TapCallbackCtx).cast(),
                )
            };
        };
        feed(&mut [0.0; 480]);
        assert!(!system_audio_heard());
        let mut quiet = [0.0; 480];
        quiet[100] = 0.0005;
        feed(&mut quiet);
        assert!(system_audio_heard());
    }

    #[test]
    fn enumerates_loopback_devices() {
        let devs = list_loopback_devices();
        assert!(!devs.is_empty());
        assert_eq!(devs[0].id, "system");
        for d in &devs {
            eprintln!("loopback device: {} => {}", d.id, d.label);
        }
    }
}
