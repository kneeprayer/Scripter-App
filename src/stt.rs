//! Direct in-process Metal GPU Whisper (`whisper-rs`) + dedicated stdio-pipe Parakeet MLX STT engine (ZERO HTTP).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, mpsc};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::audio::{CaptureSession, TARGET_SAMPLE_RATE};
use crate::prefs::{Prefs, VAD_THRESHOLD_DEFAULT};
use crate::transcript::{RecordOptions, TranscriptWriter};
use crate::translate::{
    list_models, pick_default_model, resolve_auto_target, shutdown_worker, translate_text, warm_up,
};

const BYTES_PER_SAMPLE: usize = 2;
const VAD_MIN_VOICED_CHUNKS: usize = 2; // require >= 200ms voiced energy to ignore brief clicks/pops
const PRE_ROLL_CHUNKS: usize = 3; // ~300ms
const SILENCE_HANGOVER_MS: u64 = 600;
const MIN_UTTERANCE_MS: u64 = 450;
const MAX_UTTERANCE_MS: u64 = 18_000;
const INTERIM_INTERVAL_MS: u64 = 750;
pub const PARAKEET_MODEL_ID: &str = "parakeet-tdt-0.6b-v2";

const PARAKEET_PIPE_PY: &str = r#"
import json, os, sys, warnings
warnings.filterwarnings("ignore")
from parakeet_mlx import from_pretrained

repo = os.environ.get("SCRIPTER_PARAKEET_REPO", "mlx-community/parakeet-tdt-0.6b-v2")
try:
    model = from_pretrained(repo)
    print(json.dumps({"ready": True}, ensure_ascii=False), flush=True)
except Exception as exc:
    print(json.dumps({"ready": False, "error": str(exc)}, ensure_ascii=False), flush=True)
    sys.exit(1)

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        req = json.loads(raw)
        wav = req.get("wav") or ""
        if not wav or not os.path.exists(wav):
            print(json.dumps({"text": ""}, ensure_ascii=False), flush=True)
            continue
        res = model.transcribe(wav)
        raw_text = getattr(res, "text", None)
        if raw_text is None:
            raw_text = "" if res is None else str(res)
        print(json.dumps({"text": str(raw_text).strip()}, ensure_ascii=False), flush=True)
    except Exception as exc:
        print(json.dumps({"error": str(exc)}, ensure_ascii=False), flush=True)
"#;

/// Loudness gates derived from the user's speech detection threshold. All of them move together,
/// otherwise a lower threshold would still be overruled by the noise-floor or phantom-phrase gates.
#[derive(Debug, Clone, Copy, PartialEq)]
struct VadGates {
    base_rms: f32,
    noise_mult: f32,
    peak_rms: f32,
    peak_mult: f32,
    /// Below this clip loudness, stock phrases Whisper invents on silence are dropped.
    phantom_rms: f32,
}

impl VadGates {
    fn new(vad_threshold: u8) -> Self {
        let scale = f32::from(vad_threshold) / f32::from(VAD_THRESHOLD_DEFAULT);
        Self {
            base_rms: 0.014 * scale,
            // Must stay above the ambient noise itself, or steady hum would count as speech
            noise_mult: (3.0 * scale).max(1.5),
            peak_rms: 0.018 * scale,
            peak_mult: (3.5 * scale).max(1.75),
            phantom_rms: 0.032 * scale,
        }
    }

    fn is_voiced(&self, rms: f32, noise_floor: f32) -> bool {
        rms >= (noise_floor * self.noise_mult).max(self.base_rms)
    }

    fn is_peak(&self, rms: f32, noise_floor: f32) -> bool {
        rms >= (noise_floor * self.peak_mult).max(self.peak_rms)
    }
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct WhisperHolder {
    model_name: String,
    ctx: Arc<std::sync::Mutex<WhisperContext>>,
}

struct ParakeetPipe {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

static WHISPER_HOLDER: LazyLock<Mutex<Option<WhisperHolder>>> = LazyLock::new(|| Mutex::new(None));
static PARAKEET_PIPE: LazyLock<Mutex<Option<ParakeetPipe>>> = LazyLock::new(|| Mutex::new(None));

#[derive(Clone)]
enum SttBackend {
    Whisper(Arc<std::sync::Mutex<WhisperContext>>),
    Parakeet,
}

#[derive(Debug, Clone)]
pub struct SttModelOption {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone)]
pub enum EngineCmd {
    Start,
    Stop,
    UpdateConfig(Prefs),
    RefreshModels,
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    RunningChanged(bool),
    Level {
        rms: f32,
        speaking: bool,
    },
    Subtitle {
        seq: u64,
        is_final: bool,
        src: String,
        dst: Option<String>,
        dst_pending: bool,
    },
    ModelsLoaded {
        stt_models: Vec<SttModelOption>,
        llm_models: Vec<String>,
        default_llm: Option<String>,
    },
    RecordFile(String),
    Notice(String),
    Error(String),
}

#[derive(Clone)]
struct SessionConfig {
    llm_model: String,
    stt_model: String,
    stt_lang: String,
    target_lang: String,
    translate_enabled: bool,
    record_enabled: bool,
    record_translation: bool,
    record_dir: String,
    record_prefix: String,
    record_datetime_format: String,
    record_file_format: String,
    audio_source: String,
    loopback_device: String,
    mic_name: String,
    vad: VadGates,
}

impl From<&Prefs> for SessionConfig {
    fn from(p: &Prefs) -> Self {
        Self {
            llm_model: p.llm_model.clone(),
            stt_model: p.stt_model.clone(),
            stt_lang: p.stt_lang.clone(),
            target_lang: p.target_lang.clone(),
            translate_enabled: p.translate_enabled,
            record_enabled: p.record_enabled,
            record_translation: p.record_translation,
            record_dir: p.record_dir.clone(),
            record_prefix: p.record_prefix.clone(),
            record_datetime_format: p.record_datetime_format.clone(),
            record_file_format: p.record_file_format.clone(),
            audio_source: p.audio_source.clone(),
            loopback_device: p.loopback_device.clone(),
            mic_name: p.mic_name.clone(),
            vad: VadGates::new(p.vad_threshold),
        }
    }
}

pub struct EngineHandle {
    cmd_tx: tokio::sync::mpsc::UnboundedSender<EngineCmd>,
    event_rx: mpsc::Receiver<EngineEvent>,
}

impl EngineHandle {
    pub fn spawn(initial: Prefs) -> Self {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::channel();

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(3)
                .enable_all()
                .build()
                .expect("failed to build tokio runtime");
            rt.block_on(run_engine(initial, cmd_rx, event_tx));
        });

        Self { cmd_tx, event_rx }
    }

    pub fn send(&self, cmd: EngineCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn drain_events(&self) -> Vec<EngineEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

async fn run_engine(
    initial: Prefs,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<EngineCmd>,
    event_tx: mpsc::Sender<EngineEvent>,
) {
    let mut cfg = SessionConfig::from(&initial);

    let stt_models = list_stt_models();
    let llm_models = list_models().await.unwrap_or_default();
    let default_llm = if cfg.llm_model.is_empty() || !llm_models.contains(&cfg.llm_model) {
        pick_default_model().await
    } else {
        Some(cfg.llm_model.clone())
    };
    if let Some(ref m) = default_llm {
        cfg.llm_model = m.clone();
    }
    let _ = event_tx.send(EngineEvent::ModelsLoaded {
        stt_models,
        llm_models,
        default_llm,
    });

    // Warm up direct local MLX translator in background if translation is enabled
    if cfg.translate_enabled && !cfg.llm_model.is_empty() {
        let m = cfg.llm_model.clone();
        let tx_warn = event_tx.clone();
        tokio::spawn(async move {
            if let Err(err) = warm_up(&m).await {
                let _ = tx_warn.send(EngineEvent::Notice(err));
            }
        });
    }

    let mut backend: Option<SttBackend> = match ensure_backend(&cfg.stt_model, &cfg.stt_lang).await {
        Ok(b) => Some(b),
        Err(err) => {
            let _ = event_tx.send(EngineEvent::Error(err));
            None
        }
    };

    let writer = Arc::new(Mutex::new(TranscriptWriter::default()));
    let interim_busy = Arc::new(AtomicBool::new(false));

    let mut capture: Option<CaptureSession> = None;
    let mut pcm_rx: Option<mpsc::Receiver<Vec<u8>>> = None;

    let mut pre_roll: VecDeque<Vec<u8>> = VecDeque::with_capacity(PRE_ROLL_CHUNKS + 1);
    let mut utterance: Vec<u8> = Vec::new();
    let mut in_speech = false;
    let mut voiced_chunks: usize = 0;
    let mut utt_peak_rms: f32 = 0.0;
    let mut noise_floor: f32 = 0.006;
    let mut last_voice_at = Instant::now();
    let mut last_interim_at = Instant::now();
    let mut chunks: u64 = 0;
    let mut seq: u64 = 0;

    let mut tick = tokio::time::interval(Duration::from_millis(20));

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                match cmd {
                    EngineCmd::Shutdown => {
                        capture.take();
                        *PARAKEET_PIPE.lock().await = None;
                        shutdown_worker().await;
                        break;
                    }
                    EngineCmd::Start => {
                        if capture.is_some() {
                            continue;
                        }
                        if backend.is_none() {
                            match ensure_backend(&cfg.stt_model, &cfg.stt_lang).await {
                                Ok(b) => backend = Some(b),
                                Err(err) => {
                                    let _ = event_tx.send(EngineEvent::Error(err));
                                    let _ = event_tx.send(EngineEvent::RunningChanged(false));
                                    continue;
                                }
                            }
                        }
                        let (tx, rx) = mpsc::channel();
                        match CaptureSession::start(
                            &cfg.audio_source,
                            &cfg.loopback_device,
                            &cfg.mic_name,
                            tx,
                        ) {
                            Ok(cap) => {
                                capture = Some(cap);
                                pcm_rx = Some(rx);
                                pre_roll.clear();
                                utterance.clear();
                                in_speech = false;
                                voiced_chunks = 0;
                                utt_peak_rms = 0.0;
                                noise_floor = 0.006;
                                let _ = event_tx.send(EngineEvent::RunningChanged(true));
                            }
                            Err(err) => {
                                let _ = event_tx.send(EngineEvent::Error(err));
                                let _ = event_tx.send(EngineEvent::RunningChanged(false));
                            }
                        }
                    }
                    EngineCmd::Stop => {
                        if in_speech && !utterance.is_empty() {
                            let pcm = std::mem::take(&mut utterance);
                            if pcm_duration_ms(pcm.len()) >= MIN_UTTERANCE_MS
                                && let Some(b) = backend.clone()
                            {
                                seq += 1;
                                spawn_stt_and_translate(
                                    b,
                                    pcm,
                                    cfg.clone(),
                                    Arc::clone(&writer),
                                    seq,
                                    true,
                                    event_tx.clone(),
                                    None,
                                );
                            }
                        }
                        in_speech = false;
                        voiced_chunks = 0;
                        utt_peak_rms = 0.0;
                        pre_roll.clear();
                        utterance.clear();
                        capture.take();
                        pcm_rx.take();
                        let _ = event_tx.send(EngineEvent::RunningChanged(false));
                    }
                    EngineCmd::RefreshModels => {
                        let stt_models = list_stt_models();
                        let llm_models = list_models().await.unwrap_or_default();
                        let default_llm = if cfg.llm_model.is_empty() || !llm_models.contains(&cfg.llm_model) {
                            pick_default_model().await
                        } else {
                            Some(cfg.llm_model.clone())
                        };
                        if let Some(ref m) = default_llm {
                            cfg.llm_model = m.clone();
                        }
                        let _ = event_tx.send(EngineEvent::ModelsLoaded {
                            stt_models,
                            llm_models,
                            default_llm,
                        });
                    }
                    EngineCmd::UpdateConfig(next_prefs) => {
                        let next = SessionConfig::from(&next_prefs);
                        let backend_changed =
                            next.stt_model != cfg.stt_model || next.stt_lang != cfg.stt_lang;
                        let capture_changed = next.audio_source != cfg.audio_source
                            || next.loopback_device != cfg.loopback_device
                            || next.mic_name != cfg.mic_name;
                        let llm_changed = !next.llm_model.is_empty() && next.llm_model != cfg.llm_model;
                        let rec_reset = (cfg.record_enabled && !next.record_enabled)
                            || next.record_dir != cfg.record_dir
                            || next.record_prefix != cfg.record_prefix
                            || next.record_datetime_format != cfg.record_datetime_format
                            || next.record_file_format != cfg.record_file_format;

                        if rec_reset {
                            writer.lock().await.reset();
                        }

                        let resolved_llm = if next.llm_model.is_empty() {
                            cfg.llm_model.clone()
                        } else {
                            next.llm_model.clone()
                        };
                        cfg = next;
                        cfg.llm_model = resolved_llm;

                        if llm_changed && cfg.translate_enabled {
                            let m = cfg.llm_model.clone();
                            let tx_warn = event_tx.clone();
                            tokio::spawn(async move {
                                if let Err(err) = warm_up(&m).await {
                                    let _ = tx_warn.send(EngineEvent::Notice(err));
                                }
                            });
                        }

                        if backend_changed {
                            match ensure_backend(&cfg.stt_model, &cfg.stt_lang).await {
                                Ok(b) => backend = Some(b),
                                Err(err) => {
                                    let _ = event_tx.send(EngineEvent::Error(err));
                                }
                            }
                        }

                        if capture_changed && capture.is_some() {
                            capture.take();
                            pcm_rx.take();
                            let (tx, rx) = mpsc::channel();
                            match CaptureSession::start(
                                &cfg.audio_source,
                                &cfg.loopback_device,
                                &cfg.mic_name,
                                tx,
                            ) {
                                Ok(cap) => {
                                    capture = Some(cap);
                                    pcm_rx = Some(rx);
                                }
                                Err(err) => {
                                    let _ = event_tx.send(EngineEvent::Error(err));
                                    let _ = event_tx.send(EngineEvent::RunningChanged(false));
                                }
                            }
                        }
                    }
                }
            }
            _ = tick.tick() => {
                let Some(ref rx) = pcm_rx else { continue };
                while let Ok(bytes) = rx.try_recv() {
                    chunks += 1;
                    let rms = pcm_rms(&bytes);
                    let now = Instant::now();

                    if chunks % 2 == 0 {
                        let _ = event_tx.send(EngineEvent::Level { rms, speaking: in_speech });
                    }

                    if cfg.vad.is_voiced(rms, noise_floor) {
                        if !in_speech {
                            in_speech = true;
                            voiced_chunks = 0;
                            utt_peak_rms = rms;
                            last_interim_at = now;
                            for prev in pre_roll.drain(..) {
                                utterance.extend_from_slice(&prev);
                            }
                        }
                        voiced_chunks += 1;
                        if rms > utt_peak_rms {
                            utt_peak_rms = rms;
                        }
                        last_voice_at = now;
                        utterance.extend_from_slice(&bytes);
                    } else if in_speech {
                        utterance.extend_from_slice(&bytes);
                    } else {
                        // Track ambient noise floor continuously during silence so steady mic/fan hum never triggers VAD
                        if rms < noise_floor * 2.5 {
                            noise_floor = (noise_floor * 0.94 + rms * 0.06).clamp(0.003, 0.035);
                        }
                        if pre_roll.len() >= PRE_ROLL_CHUNKS {
                            pre_roll.pop_front();
                        }
                        pre_roll.push_back(bytes);
                    }

                    if in_speech {
                        let utt_ms = pcm_duration_ms(utterance.len());
                        let silence_ms = now.duration_since(last_voice_at).as_millis() as u64;
                        let peak_ok = cfg.vad.is_peak(utt_peak_rms, noise_floor);

                        if silence_ms >= SILENCE_HANGOVER_MS || utt_ms >= MAX_UTTERANCE_MS {
                            in_speech = false;
                            let had_enough_voice = voiced_chunks >= VAD_MIN_VOICED_CHUNKS && peak_ok;
                            voiced_chunks = 0;
                            utt_peak_rms = 0.0;
                            let pcm = std::mem::take(&mut utterance);
                            if had_enough_voice
                                && pcm_duration_ms(pcm.len()) >= MIN_UTTERANCE_MS
                                && let Some(b) = backend.clone()
                            {
                                seq += 1;
                                spawn_stt_and_translate(
                                    b,
                                    pcm,
                                    cfg.clone(),
                                    Arc::clone(&writer),
                                    seq,
                                    true,
                                    event_tx.clone(),
                                    None,
                                );
                            }
                        } else if voiced_chunks >= VAD_MIN_VOICED_CHUNKS
                            && peak_ok
                            && now.duration_since(last_interim_at).as_millis() as u64
                            >= INTERIM_INTERVAL_MS
                            && utt_ms >= MIN_UTTERANCE_MS
                            && !interim_busy.swap(true, Ordering::SeqCst)
                            && let Some(b) = backend.clone()
                        {
                            last_interim_at = now;
                            seq += 1;
                            spawn_stt_and_translate(
                                b,
                                utterance.clone(),
                                cfg.clone(),
                                Arc::clone(&writer),
                                seq,
                                false,
                                event_tx.clone(),
                                Some(Arc::clone(&interim_busy)),
                            );
                        }
                    }
                }
            }
        }
    }
}

fn spawn_stt_and_translate(
    backend: SttBackend,
    pcm: Vec<u8>,
    cfg: SessionConfig,
    writer: Arc<Mutex<TranscriptWriter>>,
    seq: u64,
    is_final: bool,
    event_tx: mpsc::Sender<EngineEvent>,
    busy_guard: Option<Arc<AtomicBool>>,
) {
    tokio::spawn(async move {
        match transcribe(&backend, &pcm, &cfg.stt_lang, cfg.vad.phantom_rms).await {
            Ok(src) if !src.is_empty() => {
                let effective_target = if cfg.target_lang == "auto" {
                    resolve_auto_target(&cfg.stt_lang, &src)
                } else {
                    cfg.target_lang.as_str()
                };
                let should_translate = cfg.translate_enabled
                    && !cfg.llm_model.is_empty()
                    && (cfg.stt_lang == "auto" || cfg.stt_lang != effective_target);

                let _ = event_tx.send(EngineEvent::Subtitle {
                    seq,
                    is_final,
                    src: src.clone(),
                    dst: if should_translate {
                        None
                    } else {
                        Some(String::new())
                    },
                    dst_pending: should_translate,
                });

                let mut translated: Option<String> = None;
                if should_translate {
                    match translate_text(&src, effective_target, &cfg.llm_model).await {
                        Ok(dst) => {
                            let _ = event_tx.send(EngineEvent::Subtitle {
                                seq,
                                is_final,
                                src: src.clone(),
                                dst: Some(dst.clone()),
                                dst_pending: false,
                            });
                            translated = Some(dst);
                        }
                        Err(err) => {
                            // Settle the pending subtitle, or the final source text is never committed.
                            let _ = event_tx.send(EngineEvent::Subtitle {
                                seq,
                                is_final,
                                src: src.clone(),
                                dst: Some(String::new()),
                                dst_pending: false,
                            });
                            let _ = event_tx.send(EngineEvent::Notice(err));
                        }
                    }
                }

                if is_final && cfg.record_enabled {
                    let mut w = writer.lock().await;
                    let opts = RecordOptions {
                        kind_title: "Scripter 녹취록",
                        lang_label: "음성인식 언어",
                        lang_value: &cfg.stt_lang,
                        dir: &cfg.record_dir,
                        prefix: &cfg.record_prefix,
                        datetime_format: &cfg.record_datetime_format,
                        file_format: &cfg.record_file_format,
                        include_secondary: cfg.record_translation,
                        primary_is_translation: false,
                    };
                    match w.append(&opts, &src, translated.as_deref()).await {
                        Ok(path) => {
                            let _ = event_tx
                                .send(EngineEvent::RecordFile(path.to_string_lossy().into_owned()));
                        }
                        Err(err) => {
                            let _ = event_tx.send(EngineEvent::Notice(err));
                        }
                    }
                }
            }
            Err(err) => {
                let _ = event_tx.send(EngineEvent::Error(err));
            }
            _ => {}
        }
        if let Some(guard) = busy_guard {
            guard.store(false, Ordering::SeqCst);
        }
    });
}

fn whisper_models_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("local_llm/models/whisper"))
}

fn default_whisper_model() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("SCRIPTER_WHISPER_MODEL") {
        let p = PathBuf::from(path);
        if p.exists() {
            return Some(p);
        }
    }
    let dir = whisper_models_dir()?;
    let preferred = dir.join("ggml-large-v3-turbo-q5_0.bin");
    if preferred.exists() {
        return Some(preferred);
    }
    std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("bin"))
}

fn parakeet_python_path() -> Option<PathBuf> {
    let base = if let Ok(dir) = std::env::var("SCRIPTER_PARAKEET_DIR") {
        PathBuf::from(dir)
    } else {
        let home = std::env::var_os("HOME")?;
        PathBuf::from(home).join("rea-handson/scripter")
    };
    let py = base.join("parakeet-venv/bin/python");
    py.exists().then_some(py)
}

pub fn list_stt_models() -> Vec<SttModelOption> {
    let mut names = Vec::new();
    if let Some(dir) = whisper_models_dir()
        && let Ok(entries) = std::fs::read_dir(dir)
    {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("bin")
                && let Some(name) = p.file_name().and_then(|s| s.to_str())
            {
                names.push(name.to_owned());
            }
        }
    }
    if let Some(def) = default_whisper_model()
        && let Some(name) = def.file_name().and_then(|s| s.to_str())
        && !names.iter().any(|n| n == name)
    {
        names.push(name.to_owned());
    }
    names.sort();

    let mut out: Vec<SttModelOption> = names
        .into_iter()
        .map(|name| {
            let lower = name.to_ascii_lowercase();
            let en_only = lower.contains("distil") || lower.contains(".en");
            let label = if lower.contains("distil-large-v3") {
                format!("{name} (영어 전용 · 내장 Metal)")
            } else if en_only {
                format!("{name} (영어 전용 · 내장 Metal)")
            } else {
                format!("{name} (내장 Metal)")
            };
            SttModelOption { id: name, label }
        })
        .collect();

    if parakeet_python_path().is_some() {
        out.push(SttModelOption {
            id: PARAKEET_MODEL_ID.to_owned(),
            label: "Parakeet-TDT-0.6B-v2 (영어 전용 · 직접 MLX)".to_owned(),
        });
    }
    out
}

fn resolve_whisper_model_path(requested: &str) -> Result<(String, PathBuf), String> {
    if !requested.trim().is_empty()
        && !requested.contains('/')
        && !requested.contains('\\')
        && requested.ends_with(".bin")
        && let Some(dir) = whisper_models_dir()
    {
        let p = dir.join(requested);
        if p.exists() {
            return Ok((requested.to_owned(), p));
        }
    }
    let p = default_whisper_model()
        .ok_or_else(|| "Whisper 모델(.bin)을 찾을 수 없습니다".to_owned())?;
    let name = p
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("default.bin")
        .to_owned();
    Ok((name, p))
}

async fn ensure_backend(requested_model: &str, stt_lang: &str) -> Result<SttBackend, String> {
    let effective = if requested_model.is_empty() || requested_model == "auto" {
        if stt_lang == "en" && parakeet_python_path().is_some() {
            PARAKEET_MODEL_ID
        } else {
            ""
        }
    } else {
        requested_model
    };

    if effective == PARAKEET_MODEL_ID && stt_lang == "en" {
        ensure_parakeet_pipe().await?;
        return Ok(SttBackend::Parakeet);
    }
    let whisper_req = if effective == PARAKEET_MODEL_ID {
        ""
    } else {
        effective
    };
    ensure_whisper_direct(whisper_req).await
}

async fn ensure_whisper_direct(requested_model: &str) -> Result<SttBackend, String> {
    let (model_name, model_path) = resolve_whisper_model_path(requested_model)?;
    let mut holder = WHISPER_HOLDER.lock().await;
    if let Some(ref h) = *holder
        && h.model_name == model_name
    {
        return Ok(SttBackend::Whisper(Arc::clone(&h.ctx)));
    }

    let path_str = model_path.to_string_lossy().into_owned();
    let loaded = tokio::task::spawn_blocking(move || {
        let mut params = WhisperContextParameters::default();
        params.use_gpu(true);
        WhisperContext::new_with_params(&path_str, params)
            .map_err(|e| format!("Whisper 모델 직접 로드 실패: {e}"))
    })
    .await
    .map_err(|e| format!("Whisper 로드 태스크 오류: {e}"))??;

    let ctx = Arc::new(std::sync::Mutex::new(loaded));
    *holder = Some(WhisperHolder {
        model_name,
        ctx: Arc::clone(&ctx),
    });
    Ok(SttBackend::Whisper(ctx))
}

#[derive(Deserialize)]
struct PipeReady {
    ready: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct PipeResp {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

async fn ensure_parakeet_pipe() -> Result<(), String> {
    let mut guard = PARAKEET_PIPE.lock().await;
    if guard.is_some() {
        return Ok(());
    }
    let py = parakeet_python_path()
        .ok_or_else(|| "Parakeet Python 환경(parakeet-venv)을 찾을 수 없습니다".to_owned())?;

    let mut child = Command::new(&py)
        .args(["-u", "-c", PARAKEET_PIPE_PY])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Parakeet 워커 실행 실패: {e}"))?;

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Parakeet stdin 열기 실패".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Parakeet stdout 열기 실패".to_owned())?;
    let mut reader = BufReader::new(stdout);

    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|e| format!("Parakeet 초기화 응답 실패: {e}"))?;
    if n == 0 {
        return Err("Parakeet 워커가 초기화 중 종료되었습니다".to_owned());
    }
    let ready: PipeReady =
        serde_json::from_str(&line).map_err(|e| format!("Parakeet 초기화 파싱 실패: {e}"))?;
    if !ready.ready {
        return Err(format!(
            "Parakeet 로딩 실패: {}",
            ready.error.unwrap_or_else(|| "알 수 없는 오류".to_owned())
        ));
    }

    *guard = Some(ParakeetPipe {
        _child: child,
        stdin,
        stdout: reader,
    });
    Ok(())
}

struct RemoveOnDrop<'a>(&'a std::path::Path);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

async fn transcribe(
    backend: &SttBackend,
    pcm: &[u8],
    lang: &str,
    phantom_rms: f32,
) -> Result<String, String> {
    match backend {
        SttBackend::Whisper(ctx) => {
            let ctx = Arc::clone(ctx);
            let samples: Vec<f32> = pcm
                .chunks_exact(2)
                .map(|pair| i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0)
                .collect();
            let lang_owned = lang.to_owned();

            tokio::task::spawn_blocking(move || {
                let guard = ctx
                    .lock()
                    .map_err(|_| "Whisper 컨텍스트 락 오류".to_owned())?;
                let mut state = guard
                    .create_state()
                    .map_err(|e| format!("Whisper 상태 생성 실패: {e}"))?;
                let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
                params.set_translate(false);
                params.set_temperature(0.0);
                params.set_no_context(true);
                params.set_suppress_blank(true);
                params.set_suppress_nst(true);
                params.set_no_speech_thold(0.6);
                params.set_logprob_thold(-1.0);
                params.set_entropy_thold(2.4);
                params.set_print_special(false);
                params.set_print_progress(false);
                params.set_print_realtime(false);
                params.set_print_timestamps(false);
                if lang_owned != "auto" && !lang_owned.is_empty() {
                    params.set_language(Some(&lang_owned));
                } else {
                    params.set_language(None);
                }

                state
                    .full(params, &samples)
                    .map_err(|e| format!("Whisper 추론 실패: {e}"))?;

                let clip_rms = samples_rms(&samples);
                let mut text = String::new();
                for seg in state.as_iter() {
                    let no_speech = seg.no_speech_probability();
                    if no_speech >= 0.45 {
                        continue;
                    }
                    if let Ok(s) = seg.to_str() {
                        let s_trim = s.trim();
                        if is_whisper_hallucination(s_trim)
                            && (no_speech >= 0.15 || clip_rms < phantom_rms)
                        {
                            continue;
                        }
                        if !s_trim.is_empty() {
                            if !text.is_empty() {
                                text.push(' ');
                            }
                            text.push_str(s_trim);
                        }
                    }
                }
                Ok(clean_transcript(&text, clip_rms < phantom_rms))
            })
            .await
            .map_err(|e| format!("Whisper 태스크 오류: {e}"))?
        }
        SttBackend::Parakeet => {
            let wav = encode_wav(pcm, TARGET_SAMPLE_RATE);
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = std::env::temp_dir().join(format!(
                "scripter_desktop_pk_{}_{}.wav",
                std::process::id(),
                seq
            ));
            ensure_parakeet_pipe().await?;
            // Recorded speech must not outlive this call, whichever way it returns.
            let _cleanup = RemoveOnDrop(&tmp_path);
            tokio::fs::write(&tmp_path, wav)
                .await
                .map_err(|e| format!("임시 WAV 쓰기 실패: {e}"))?;
            let res = {
                let mut guard = PARAKEET_PIPE.lock().await;
                let pipe = guard
                    .as_mut()
                    .ok_or_else(|| "Parakeet 워커 미초기화".to_owned())?;
                let req = json!({ "wav": tmp_path.to_string_lossy() }).to_string();
                if let Err(e) = pipe.stdin.write_all(format!("{req}\n").as_bytes()).await {
                    *guard = None;
                    Err(format!("Parakeet 요청 전송 실패: {e}"))
                } else if let Err(e) = pipe.stdin.flush().await {
                    *guard = None;
                    Err(format!("Parakeet 플러시 실패: {e}"))
                } else {
                    let mut line = String::new();
                    match pipe.stdout.read_line(&mut line).await {
                        Ok(0) => {
                            *guard = None;
                            Err("Parakeet 워커가 종료되었습니다".to_owned())
                        }
                        Err(e) => {
                            *guard = None;
                            Err(format!("Parakeet 응답 실패: {e}"))
                        }
                        Ok(_) => match serde_json::from_str::<PipeResp>(&line) {
                            Err(e) => {
                                // Out of sync: a reused pipe would answer every request one line late.
                                *guard = None;
                                Err(format!("Parakeet 응답 파싱 실패: {e}"))
                            }
                            Ok(PipeResp { error: Some(err), .. }) => {
                                Err(format!("Parakeet 오류: {err}"))
                            }
                            Ok(PipeResp { text, .. }) => {
                                Ok(clean_transcript(
                                    &text.unwrap_or_default(),
                                    pcm_rms(pcm) < phantom_rms,
                                ))
                            }
                        },
                    }
                }
            };
            res
        }
    }
}

fn normalize_hallucination_key(s: &str) -> String {
    s.trim()
        .trim_matches(|c: char| {
            c.is_whitespace() || matches!(c, '.' | '!' | '?' | ',' | '。' | '！' | '？' | '…' | '"' | '\'')
        })
        .to_ascii_lowercase()
}

/// Detects classic Whisper non-speech / silence phantom hallucinations
/// (e.g. "Thank you.", "Okay.", "Yeah.", "MBC 뉴스").
fn is_whisper_hallucination(text: &str) -> bool {
    let norm = normalize_hallucination_key(text);
    matches!(
        norm.as_str(),
        "thank you"
            | "thank you very much"
            | "thank you so much"
            | "thanks"
            | "thanks for watching"
            | "thank you for watching"
            | "thanks for listening"
            | "thank you for listening"
            | "please subscribe"
            | "subscribe"
            | "okay"
            | "ok"
            | "o.k"
            | "okay okay"
            | "yeah"
            | "yes"
            | "yep"
            | "uh"
            | "um"
            | "hmm"
            | "hm"
            | "huh"
            | "ah"
            | "oh"
            | "so"
            | "right"
            | "well"
            | "bye"
            | "bye-bye"
            | "bye bye"
            | "you"
            | "mbc 뉴스 이덕영입니다"
            | "구독과 좋아요 부탁드립니다"
            | "시청해 주셔서 감사합니다"
            | "시청해주셔서 감사합니다"
            | "감사합니다"
            | "고맙습니다"
            | "네"
            | "응"
            | "어"
            | "아"
            | "음"
            | "ご視聴ありがとうございました"
            | "ありがとうございました"
            | "チャンネル登録よろしくお願いします"
            | "字幕制作"
            | "はい"
            | "うん"
            | "ええ"
            | "あ"
            | "えっと"
    )
}

fn clean_transcript(raw: &str, quiet_clip: bool) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "[BLANK_AUDIO]"
        || trimmed == "(자막)"
        || trimmed.starts_with("AlignedResult(")
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('(') && trimmed.ends_with(')'))
        || trimmed.chars().all(|c| !c.is_alphanumeric())
    {
        return String::new();
    }
    if quiet_clip && is_whisper_hallucination(trimmed) {
        return String::new();
    }
    trimmed.to_owned()
}

fn samples_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

fn encode_wav(pcm: &[u8], sample_rate: u32) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let riff_len = 36 + data_len;
    let byte_rate = sample_rate * 2;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

fn pcm_duration_ms(byte_len: usize) -> u64 {
    let samples = (byte_len / BYTES_PER_SAMPLE) as u64;
    samples * 1000 / u64::from(TARGET_SAMPLE_RATE)
}

fn pcm_rms(bytes: &[u8]) -> f32 {
    let mut sum_sq = 0.0_f64;
    let mut count = 0_usize;
    for pair in bytes.chunks_exact(2) {
        let sample = i16::from_le_bytes([pair[0], pair[1]]) as f64 / 32768.0;
        sum_sq += sample * sample;
        count += 1;
    }
    if count == 0 {
        0.0
    } else {
        (sum_sq / count as f64).sqrt() as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::{VAD_THRESHOLD_MAX, VAD_THRESHOLD_MIN};

    #[test]
    fn default_threshold_keeps_the_tuned_gates() {
        let g = VadGates::new(VAD_THRESHOLD_DEFAULT);
        assert_eq!(
            g,
            VadGates { base_rms: 0.014, noise_mult: 3.0, peak_rms: 0.018, peak_mult: 3.5, phantom_rms: 0.032 }
        );
    }

    #[test]
    fn threshold_moves_every_gate_but_never_below_the_noise() {
        let (quiet_room, speech) = (0.003, 0.010);
        let low = VadGates::new(VAD_THRESHOLD_MIN);
        let default = VadGates::new(VAD_THRESHOLD_DEFAULT);
        let high = VadGates::new(VAD_THRESHOLD_MAX);
        assert!(low.is_voiced(speech, quiet_room) && low.is_peak(speech, quiet_room));
        assert!(!default.is_voiced(speech, quiet_room));
        assert!(default.is_voiced(0.03, quiet_room) && !high.is_voiced(0.03, quiet_room));
        for noise in [0.003, 0.01, 0.035] {
            assert!(!low.is_voiced(noise, noise));
        }
    }
}
