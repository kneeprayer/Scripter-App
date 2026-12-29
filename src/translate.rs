//! Direct local MLX subtitle translator over dedicated stdin/stdout pipes (ZERO HTTP / ZERO oMLX).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

/// Speech and OCR share one worker, so a hung worker would otherwise stop both without a word.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(60);

const MLX_TRANSLATE_WORKER_PY: &str = r#"
import json, sys, warnings
warnings.filterwarnings("ignore")
import time
from mlx_lm import load, generate, stream_generate
try:
    from mlx_lm.sample_utils import make_logits_processors
    _REPETITION_PROCS = make_logits_processors(repetition_penalty=1.18)
except Exception:
    _REPETITION_PROCS = None

model_path = sys.argv[1]
try:
    model, tok = load(model_path)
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
        text = (req.get("text") or "").strip()
        target = req.get("target") or "Korean"
        mode = req.get("mode") or "speech"
        if not text:
            print(json.dumps({"text": ""}, ensure_ascii=False), flush=True)
            continue
        if mode == "ocr":
            system = (
                f"You are a literal on-screen text translator. Translate ONLY the exact human-readable text message into natural, concise {target}. "
                f"Rules: "
                f"1. Output ONLY the translated message itself — NEVER add status messages, logs, notes, quotes, file paths, or explanations. "
                f"2. If the input is only garbled OCR noise, random symbols, system logs, or file paths with no real text message, output an empty string. "
                f"3. Never repeat phrases."
            )
            max_tok = min(512, max(28, len(text) * 3))
        else:
            system = (
                f"You are a real-time subtitle translator. Translate the user's speech into natural, concise {target}. "
                f"If the input is already in {target}, return it naturally in {target}. "
                f"Output ONLY the translated subtitle text with no quotes, notes, or explanations."
            )
            max_tok = 160
        msgs = [
            {"role": "system", "content": system},
            {"role": "user", "content": text},
        ]
        try:
            prompt = tok.apply_chat_template(
                msgs, tokenize=False, add_generation_prompt=True, enable_thinking=False
            )
        except TypeError:
            prompt = tok.apply_chat_template(
                msgs, tokenize=False, add_generation_prompt=True
            )
        gen_kwargs = {"max_tokens": max_tok, "verbose": False}
        if _REPETITION_PROCS is not None:
            gen_kwargs["logits_processors"] = _REPETITION_PROCS
        if mode == "ocr":
            out, shown = "", time.monotonic()
            gen_kwargs.pop("verbose")
            for part in stream_generate(model, tok, prompt=prompt, **gen_kwargs):
                out += part.text
                if time.monotonic() - shown >= 0.1:
                    shown = time.monotonic()
                    print(json.dumps({"partial": out}, ensure_ascii=False), flush=True)
        else:
            out = generate(model, tok, prompt=prompt, **gen_kwargs)
        print(json.dumps({"text": (out or "").strip()}, ensure_ascii=False), flush=True)
    except Exception as exc:
        print(json.dumps({"error": str(exc)}, ensure_ascii=False), flush=True)
"#;

#[derive(Debug, Clone)]
pub struct LocalLlmModel {
    pub id: String,
    pub path: PathBuf,
}

struct MlxWorker {
    model_id: String,
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

static WORKER: LazyLock<Mutex<Option<MlxWorker>>> = LazyLock::new(|| Mutex::new(None));

/// Discovers locally installed MLX text models on disk (no HTTP server required).
pub fn discover_local_models() -> Vec<LocalLlmModel> {
    let mut out = Vec::new();
    let Some(home) = std::env::var_os("HOME") else {
        return out;
    };
    let home = PathBuf::from(home);

    // 1. HuggingFace MLX cache (prefer gemma-3-12b-it-4bit first: 7.5GB, ~0.7s, great ko/ja/en)
    let hf_hub = home.join(".cache/huggingface/hub");
    if let Ok(entries) = std::fs::read_dir(&hf_hub) {
        for entry in entries.flatten() {
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            if !dir_name.starts_with("models--") {
                continue;
            }
            let lower = dir_name.to_ascii_lowercase();
            if lower.contains("parakeet") || lower.contains("dflash") || lower.contains("whisper") {
                continue;
            }
            let snaps = entry.path().join("snapshots");
            if let Ok(mut snap_entries) = std::fs::read_dir(&snaps)
                && let Some(Ok(snap)) = snap_entries.next()
                && is_valid_mlx_lm_dir(&snap.path())
            {
                let short_id = dir_name
                    .rsplit("--")
                    .next()
                    .unwrap_or(&dir_name)
                    .to_owned();
                if !out.iter().any(|m: &LocalLlmModel| m.id == short_id) {
                    out.push(LocalLlmModel {
                        id: short_id,
                        path: snap.path(),
                    });
                }
            }
        }
    }

    // 2. ~/local_llm/models/*
    let local_dir = home.join("local_llm/models");
    if let Ok(entries) = std::fs::read_dir(&local_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            let lower = id.to_ascii_lowercase();
            if lower == "whisper" || lower.contains("dflash") || lower.contains("holo2") {
                continue;
            }
            if is_valid_mlx_lm_dir(&path) && !out.iter().any(|m| m.id == id) {
                out.push(LocalLlmModel { id, path });
            }
        }
    }

    // Sort with fast compact multilingual models first (gemma-3-12b -> others)
    out.sort_by_key(|m| {
        let l = m.id.to_ascii_lowercase();
        if l.contains("gemma-3-12b") {
            (0, m.id.clone())
        } else if l.contains("gemma") || l.contains("qwen") {
            (1, m.id.clone())
        } else {
            (2, m.id.clone())
        }
    });
    out
}

fn is_valid_mlx_lm_dir(dir: &Path) -> bool {
    dir.join("config.json").exists()
        && (dir.join("model.safetensors").exists()
            || dir.join("model.safetensors.index.json").exists()
            || std::fs::read_dir(dir).ok().is_some_and(|mut it| {
                it.any(|e| {
                    e.ok()
                        .and_then(|e| e.path().extension().map(|ext| ext == "safetensors"))
                        .unwrap_or(false)
                })
            }))
}

pub async fn list_models() -> Result<Vec<String>, String> {
    Ok(discover_local_models().into_iter().map(|m| m.id).collect())
}

pub async fn pick_default_model() -> Option<String> {
    if let Ok(m) = std::env::var("SCRIPTER_LLM_MODEL")
        && !m.trim().is_empty()
    {
        return Some(m);
    }
    let models = discover_local_models();
    // Prefer gemma-3-12b-it-4bit (7.5GB, ~0.7s latency, fits comfortably in 32GB alongside Whisper+Parakeet)
    if let Some(gemma) = models
        .iter()
        .find(|m| m.id.to_ascii_lowercase().contains("gemma-3-12b"))
    {
        return Some(gemma.id.clone());
    }
    models.into_iter().next().map(|m| m.id)
}

fn find_mlx_python() -> Result<(PathBuf, Vec<(String, String)>), String> {
    if let Ok(py) = std::env::var("SCRIPTER_MLX_PYTHON") {
        let p = PathBuf::from(py);
        if p.exists() {
            return Ok((p, Vec::new()));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let venv_py = PathBuf::from(home).join("ltx-2-mlx-venv/bin/python");
        if venv_py.exists() {
            return Ok((venv_py, Vec::new()));
        }
    }
    // Fallback: oMLX.app bundled Python + mlx_lm site-packages (called directly, NO oMLX server)
    let omlx_res = PathBuf::from("/Applications/oMLX.app/Contents/Resources");
    let omlx_py_home = omlx_res.join("Python/cpython-3.11");
    let omlx_py = omlx_py_home.join("bin/python3");
    let omlx_site = omlx_res.join("Python/framework-mlx-base/lib/python3.11/site-packages");
    if omlx_py.exists() && omlx_site.exists() {
        return Ok((
            omlx_py,
            vec![
                (
                    "PYTHONHOME".to_owned(),
                    omlx_py_home.to_string_lossy().into_owned(),
                ),
                (
                    "PYTHONPATH".to_owned(),
                    format!("{}:{}", omlx_res.display(), omlx_site.display()),
                ),
                ("PYTHONNOUSERSITE".to_owned(), "1".to_owned()),
            ],
        ));
    }
    Err("로컬 MLX Python(mlx_lm) 환경을 찾을 수 없습니다".to_owned())
}

fn resolve_model_path(model_id: &str) -> Result<(String, PathBuf), String> {
    let models = discover_local_models();
    if !model_id.trim().is_empty() {
        if let Some(found) = models.iter().find(|m| m.id == model_id) {
            return Ok((found.id.clone(), found.path.clone()));
        }
        let as_path = PathBuf::from(model_id);
        if as_path.is_dir() && is_valid_mlx_lm_dir(&as_path) {
            return Ok((model_id.to_owned(), as_path));
        }
    }
    let fallback = models
        .into_iter()
        .next()
        .ok_or_else(|| "로컬 MLX 번역 모델을 찾을 수 없습니다".to_owned())?;
    Ok((fallback.id, fallback.path))
}

#[derive(Deserialize)]
struct ReadyMsg {
    ready: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct RespMsg {
    /// Unfinished text of a streamed answer; more lines follow until one without it.
    #[serde(default)]
    partial: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

async fn ensure_worker<'a>(
    guard: &'a mut Option<MlxWorker>,
    requested_model: &str,
) -> Result<&'a mut MlxWorker, String> {
    let (model_id, model_path) = resolve_model_path(requested_model)?;
    if let Some(w) = guard.as_ref()
        && w.model_id == model_id
    {
        return Ok(guard.as_mut().expect("checked Some"));
    }

    // Drop old worker cleanly (kill_on_drop terminates it)
    *guard = None;

    let (py, envs) = find_mlx_python()?;
    let mut cmd = Command::new(&py);
    cmd.args([
        "-u",
        "-c",
        MLX_TRANSLATE_WORKER_PY,
        model_path.to_string_lossy().as_ref(),
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("로컬 MLX 번역 워커 실행 실패: {e}"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "번역 워커 stdin 열기 실패".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "번역 워커 stdout 열기 실패".to_owned())?;
    let mut reader = BufReader::new(stdout);

    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .await
        .map_err(|e| format!("번역 모델 로딩 응답 실패: {e}"))?;
    if n == 0 {
        return Err(format!("번역 모델({model_id}) 로딩 중 워커가 종료되었습니다"));
    }
    let ready: ReadyMsg = serde_json::from_str(&line)
        .map_err(|e| format!("번역 워커 초기화 응답 파싱 실패: {e}"))?;
    if !ready.ready {
        return Err(format!(
            "번역 모델({model_id}) 로딩 실패: {}",
            ready.error.unwrap_or_else(|| "알 수 없는 오류".to_owned())
        ));
    }

    *guard = Some(MlxWorker {
        model_id,
        _child: child,
        stdin,
        stdout: reader,
    });
    Ok(guard.as_mut().expect("just inserted"))
}

pub async fn warm_up(model: &str) -> Result<(), String> {
    let mut guard = WORKER.lock().await;
    let _ = ensure_worker(&mut guard, model).await?;
    Ok(())
}

pub async fn shutdown_worker() {
    let mut guard = WORKER.lock().await;
    *guard = None;
}

fn lang_name(code: &str) -> &'static str {
    match code {
        "ja" => "Japanese",
        "en" => "English",
        _ => "Korean",
    }
}

/// Automatic translation target routing:
/// Korean -> Japanese, Japanese / English / other -> Korean.
pub fn resolve_auto_target(stt_lang: &str, text: &str) -> &'static str {
    match stt_lang {
        "ko" => "ja",
        "ja" | "en" => "ko",
        _ => {
            let mut hangul = 0usize;
            let mut kana = 0usize;
            for ch in text.chars() {
                match ch {
                    '\u{AC00}'..='\u{D7A3}' | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' => {
                        hangul += 1;
                    }
                    '\u{3040}'..='\u{309F}' | '\u{30A0}'..='\u{30FF}' => {
                        kana += 1;
                    }
                    _ => {}
                }
            }
            if hangul > 0 && hangul >= kana {
                "ja"
            } else {
                "ko"
            }
        }
    }
}

pub async fn translate_text(text: &str, target_lang: &str, model: &str) -> Result<String, String> {
    translate_with_mode(text, target_lang, model, "speech", &mut |_| {}).await
}

/// `on_partial` receives the growing translation while it is generated.
pub async fn translate_ocr_text(
    text: &str,
    target_lang: &str,
    model: &str,
    on_partial: &mut (dyn FnMut(&str) + Send),
) -> Result<String, String> {
    translate_with_mode(text, target_lang, model, "ocr", on_partial).await
}

async fn translate_with_mode(
    text: &str,
    target_lang: &str,
    model: &str,
    mode: &str,
    on_partial: &mut (dyn FnMut(&str) + Send),
) -> Result<String, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }

    let mut guard = WORKER.lock().await;
    let worker = ensure_worker(&mut guard, model).await?;

    let req = json!({
        "text": trimmed,
        "target": lang_name(target_lang),
        "mode": mode,
    })
    .to_string();

    if let Err(e) = worker.stdin.write_all(format!("{req}\n").as_bytes()).await {
        *guard = None;
        return Err(format!("번역 요청 전송 실패: {e}"));
    }
    if let Err(e) = worker.stdin.flush().await {
        *guard = None;
        return Err(format!("번역 요청 플러시 실패: {e}"));
    }

    let mut resp_line = String::new();
    loop {
        resp_line.clear();
        let read = tokio::time::timeout(RESPONSE_TIMEOUT, worker.stdout.read_line(&mut resp_line));
        let failure = match read.await {
            Err(_) => "번역 워커 응답 시간 초과".to_owned(),
            Ok(Err(e)) => format!("번역 응답 수신 실패: {e}"),
            Ok(Ok(0)) => "로컬 번역 워커가 예기치 않게 종료되었습니다".to_owned(),
            Ok(Ok(_)) => match serde_json::from_str::<RespMsg>(&resp_line) {
                Ok(RespMsg { partial: Some(text), .. }) => {
                    if !text.trim_start().starts_with("<think") {
                        on_partial(&strip_thinking(&text));
                    }
                    continue;
                }
                Ok(RespMsg { error: Some(err), .. }) => return Err(format!("번역 오류: {err}")),
                Ok(RespMsg { text, .. }) => return Ok(strip_thinking(&text.unwrap_or_default())),
                Err(e) => format!("번역 응답 파싱 실패: {e}"),
            },
        };
        // Out of sync or dead: a reused pipe would answer every request one line late.
        *guard = None;
        return Err(failure);
    }
}

fn strip_thinking(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(end) = s.find("</think>") {
        s = s[end + "</think>".len()..].trim();
    }
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_target_routing() {
        assert_eq!(resolve_auto_target("ko", "hello"), "ja");
        assert_eq!(resolve_auto_target("ja", "こんにちは"), "ko");
        assert_eq!(resolve_auto_target("en", "hello"), "ko");
        assert_eq!(resolve_auto_target("auto", "안녕하세요"), "ja");
        assert_eq!(resolve_auto_target("auto", "こんにちは"), "ko");
        assert_eq!(resolve_auto_target("auto", "Hello world"), "ko");
    }

    #[test]
    fn discovers_local_mlx_models() {
        let models = discover_local_models();
        assert!(!models.is_empty());
        assert!(models[0].id.to_ascii_lowercase().contains("gemma-3-12b"));
    }
}
