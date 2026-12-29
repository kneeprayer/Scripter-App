//! Native CoreAudio microphone & loopback capture + 16kHz mono PCM resampler + dual-source mixer.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream};

use crate::loopback::ProcessTapCapture;

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
const CHUNK_SAMPLES: usize = 1_600; // 100ms at 16kHz

pub fn list_input_devices() -> Vec<String> {
    // Avoid querying CoreAudio input devices before Microphone permission is authorized,
    // which prevents macOS from popping up the OS Microphone dialog before our Permissions Guide.
    if crate::permissions::microphone_auth_status() != crate::permissions::MicAuthStatus::Authorized
    {
        return Vec::new();
    }
    let host = cpal::default_host();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dev in devices {
        if let Ok(name) = dev.name()
            && !name.trim().is_empty()
            && !name.contains("Scripter Loopback")
            && !out.contains(&name)
        {
            out.push(name);
        }
    }
    out
}

pub enum CaptureSession {
    Mic {
        _cap: AudioCapture,
    },
    LoopbackTap {
        _cap: ProcessTapCapture,
    },
    LoopbackInput {
        _cap: AudioCapture,
    },
    Mixed {
        _mic: AudioCapture,
        _loopback: Box<CaptureSession>,
        stop: Arc<AtomicBool>,
        mixer_thread: Option<JoinHandle<()>>,
    },
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        if let CaptureSession::Mixed {
            stop,
            mixer_thread,
            ..
        } = self
        {
            stop.store(true, Ordering::SeqCst);
            if let Some(h) = mixer_thread.take() {
                let _ = h.join();
            }
        }
    }
}

impl CaptureSession {
    /// Starts capturing audio according to `audio_source`:
    /// - `"loopback"`: PC playback loopback only (`loopback_device`: `"system"`, `"output:<uid>"`, `"input:<name>"`)
    /// - `"mic"`: Microphone only (`mic_name`)
    /// - `"both"`: Real-time 1:1 mix of PC playback loopback + microphone
    pub fn start(
        audio_source: &str,
        loopback_device: &str,
        mic_name: &str,
        out_tx: Sender<Vec<u8>>,
    ) -> Result<Self, String> {
        match audio_source {
            "mic" => Ok(Self::Mic {
                _cap: AudioCapture::start(mic_name, out_tx)?,
            }),
            "both" => {
                let (mic_tx, mic_rx) = mpsc::channel();
                let (lb_tx, lb_rx) = mpsc::channel();
                let mic = AudioCapture::start(mic_name, mic_tx)?;
                let lb = Self::start_loopback(loopback_device, lb_tx)?;
                let stop = Arc::new(AtomicBool::new(false));
                let stop_c = Arc::clone(&stop);
                let handle = thread::spawn(move || mix_loop(mic_rx, lb_rx, out_tx, stop_c));
                Ok(Self::Mixed {
                    _mic: mic,
                    _loopback: Box::new(lb),
                    stop,
                    mixer_thread: Some(handle),
                })
            }
            _ => Self::start_loopback(loopback_device, out_tx),
        }
    }

    fn start_loopback(loopback_device: &str, out_tx: Sender<Vec<u8>>) -> Result<Self, String> {
        if let Some(uid) = loopback_device.strip_prefix("output:") {
            Ok(Self::LoopbackTap {
                _cap: ProcessTapCapture::start(Some(uid), out_tx)?,
            })
        } else if let Some(input_name) = loopback_device.strip_prefix("input:") {
            Ok(Self::LoopbackInput {
                _cap: AudioCapture::start(input_name, out_tx)?,
            })
        } else {
            Ok(Self::LoopbackTap {
                _cap: ProcessTapCapture::start(None, out_tx)?,
            })
        }
    }
}

/// Mixes two 16kHz mono i16 PCM chunk streams cleanly with soft-clipping headroom.
fn mix_loop(
    a_rx: Receiver<Vec<u8>>,
    b_rx: Receiver<Vec<u8>>,
    out_tx: Sender<Vec<u8>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        let a = a_rx.recv_timeout(Duration::from_millis(40)).ok();
        let b = b_rx.try_recv().ok();
        match (a, b) {
            (Some(va), Some(vb)) => {
                let mixed = mix_pcm_chunks(&va, &vb);
                if out_tx.send(mixed).is_err() {
                    break;
                }
            }
            (Some(va), None) => {
                if out_tx.send(va).is_err() {
                    break;
                }
            }
            (None, Some(vb)) => {
                if out_tx.send(vb).is_err() {
                    break;
                }
            }
            (None, None) => {}
        }
    }
}

pub fn mix_pcm_chunks(a: &[u8], b: &[u8]) -> Vec<u8> {
    let n = a.len().max(b.len());
    let mut out = Vec::with_capacity(n);
    for i in (0..n).step_by(2) {
        let sa = if i + 1 < a.len() {
            i16::from_le_bytes([a[i], a[i + 1]]) as i32
        } else {
            0
        };
        let sb = if i + 1 < b.len() {
            i16::from_le_bytes([b[i], b[i + 1]]) as i32
        } else {
            0
        };
        let sum = (sa + sb).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        out.extend_from_slice(&sum.to_le_bytes());
    }
    out
}

pub struct AudioCapture {
    _stream: Stream,
}

impl AudioCapture {
    pub fn start(device_name: &str, chunk_tx: Sender<Vec<u8>>) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = if !device_name.trim().is_empty() {
            host.input_devices()
                .ok()
                .and_then(|mut devs| devs.find(|d| d.name().ok().as_deref() == Some(device_name)))
                .or_else(|| host.default_input_device())
        } else {
            host.default_input_device()
        }
        .ok_or_else(|| "사용 가능한 오디오 입력 장치를 찾을 수 없습니다".to_owned())?;

        let supported = device
            .default_input_config()
            .map_err(|e| format!("오디오 장치 기본 설정 조회 실패: {e}"))?;

        let sample_format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let channels = config.channels as usize;
        let in_rate = config.sample_rate.0;

        let err_fn = |err| {
            eprintln!("scripter audio stream error: {err}");
        };

        let mut resampler = LinearResampler::new(in_rate, TARGET_SAMPLE_RATE);
        let mut pending: Vec<i16> = Vec::with_capacity(CHUNK_SAMPLES * 2);

        let stream = match sample_format {
            SampleFormat::F32 => device
                .build_input_stream(
                    &config,
                    move |data: &[f32], _| {
                        push_mono_samples(
                            data.chunks(channels).map(|f| {
                                let sum: f32 = f.iter().copied().sum();
                                sum / channels.max(1) as f32
                            }),
                            &mut resampler,
                            &mut pending,
                            &chunk_tx,
                            CHUNK_SAMPLES,
                        );
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| format!("오디오 스트림 생성 실패(f32): {e}"))?,
            SampleFormat::I16 => device
                .build_input_stream(
                    &config,
                    move |data: &[i16], _| {
                        push_mono_samples(
                            data.chunks(channels).map(|f| {
                                let sum: f32 = f.iter().map(|&s| s as f32 / 32768.0).sum();
                                sum / channels.max(1) as f32
                            }),
                            &mut resampler,
                            &mut pending,
                            &chunk_tx,
                            CHUNK_SAMPLES,
                        );
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| format!("오디오 스트림 생성 실패(i16): {e}"))?,
            SampleFormat::U16 => device
                .build_input_stream(
                    &config,
                    move |data: &[u16], _| {
                        push_mono_samples(
                            data.chunks(channels).map(|f| {
                                let sum: f32 = f
                                    .iter()
                                    .map(|&s| (s as f32 - 32768.0) / 32768.0)
                                    .sum();
                                sum / channels.max(1) as f32
                            }),
                            &mut resampler,
                            &mut pending,
                            &chunk_tx,
                            CHUNK_SAMPLES,
                        );
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| format!("오디오 스트림 생성 실패(u16): {e}"))?,
            other => {
                return Err(format!("지원하지 않는 오디오 포맷: {other:?}"));
            }
        };

        stream
            .play()
            .map_err(|e| format!("오디오 캡처 시작 실패: {e}"))?;
        Ok(Self { _stream: stream })
    }
}

pub(crate) fn push_mono_samples(
    mono: impl Iterator<Item = f32>,
    resampler: &mut LinearResampler,
    pending: &mut Vec<i16>,
    tx: &Sender<Vec<u8>>,
    chunk_samples: usize,
) {
    resampler.process(mono, |s| {
        let clamped = s.clamp(-1.0, 1.0);
        let i = (clamped * 32767.0) as i16;
        pending.push(i);
    });
    while pending.len() >= chunk_samples {
        let mut bytes = Vec::with_capacity(chunk_samples * 2);
        for s in pending.drain(..chunk_samples) {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let _ = tx.send(bytes);
    }
}

pub(crate) struct LinearResampler {
    ratio: f64,
    phase: f64,
    prev: f32,
    has_prev: bool,
}

impl LinearResampler {
    pub(crate) fn new(in_rate: u32, out_rate: u32) -> Self {
        Self {
            ratio: f64::from(in_rate) / f64::from(out_rate.max(1)),
            phase: 0.0,
            prev: 0.0,
            has_prev: false,
        }
    }

    pub(crate) fn process(&mut self, samples: impl Iterator<Item = f32>, mut emit: impl FnMut(f32)) {
        for cur in samples {
            if !self.has_prev {
                self.prev = cur;
                self.has_prev = true;
                emit(cur);
                self.phase += self.ratio;
                continue;
            }
            while self.phase < 1.0 {
                let t = self.phase as f32;
                emit(self.prev + (cur - self.prev) * t);
                self.phase += self.ratio;
            }
            self.phase -= 1.0;
            self.prev = cur;
        }
    }
}
