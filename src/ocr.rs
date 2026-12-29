//! Real-time macOS screen region OCR + translation engine.
//!
//! Architecture (100% pure Rust + native macOS frameworks, zero extra OCR models):
//! - Stage 0: `ScreenCaptureKit` (`SCScreenshotManager`) cropped to exact `sourceRect` on any monitor,
//!            with `showsCursor = false` and Scripter's own app excluded via `SCContentFilter`.
//! - Stage 1: Ultra-low-CPU **Glyph-Stroke Anchor Probe** (~2-10µs) — samples up to 48 high-contrast text-stroke
//!            pixels inside previous Vision text bounding boxes + an 80-pixel guard grid across the box.
//!            Skips Vision OCR completely when anchors have not changed.
//! - Stage 2: Stability debounce gate (1 settled frame ~140ms) + adaptive polling interval (220ms -> 420ms).
//! - Stage 3: Apple Vision (`RecognizeTextRequest`, macOS 15+, Neural Engine) + normalized Levenshtein
//!            text similarity filter (>= 96% skips re-translation).
//! - Stage 4: Direct local MLX translation via `crate::translate::translate_text` (coalesced latest-only).

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_core_foundation::{CFData, CGPoint, CGRect, CFRetained, CGSize};
use objc2_core_graphics::{CGDataProvider, CGDirectDisplayID, CGDisplayBounds, CGImage};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCRunningApplication, SCScreenshotManager, SCShareableContent,
    SCStreamConfiguration, SCWindow,
};
use serde::Deserialize;

use crate::prefs::{BoxRectPct, OcrPrefs};
use crate::transcript::{RecordOptions, TranscriptWriter};
use crate::translate::{resolve_auto_target, translate_ocr_text};

unsafe extern "C" {
    fn scripter_vision_ocr_cgimage(img_ptr: *const c_void, lang_ptr: *const c_char) -> *mut c_char;
    fn scripter_vision_free_str(ptr: *mut c_char);
}

#[derive(Debug, Clone)]
pub struct OcrRuntimeConfig {
    pub ocr: OcrPrefs,
    pub llm_model: String,
    pub capture_display_id: u32,
    /// Set while the areas are being edited, so half-dragged regions are not translated or recorded.
    pub paused: bool,
}

#[derive(Debug, Clone)]
pub enum OcrCmd {
    UpdateConfig(OcrRuntimeConfig),
    RecheckPermission,
    Clear,
    Shutdown,
}

#[derive(Debug, Clone)]
pub enum OcrEvent {
    Result { src: String, dst: String },
    Cleared,
    RecordFile(String),
    PermissionRequired,
    Error(String),
}

pub struct OcrEngineHandle {
    cmd_tx: tokio::sync::mpsc::UnboundedSender<OcrCmd>,
    event_rx: mpsc::Receiver<OcrEvent>,
}

impl OcrEngineHandle {
    pub fn spawn(initial: OcrRuntimeConfig) -> Self {
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::channel();

        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("failed to build OCR tokio runtime");
            rt.block_on(run_ocr_loop(initial, cmd_rx, event_tx));
        });

        Self { cmd_tx, event_rx }
    }

    pub fn send(&self, cmd: OcrCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn drain_events(&self) -> Vec<OcrEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.event_rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Stage 1: Glyph-Stroke Anchor Probe + Sparse Guard Net
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct AnchorPoint {
    nx: f32, // normalized 0.0..1.0 (left -> right)
    ny: f32, // normalized 0.0..1.0 (top -> bottom)
    r: u8,
    g: u8,
    b: u8,
}

struct BgraFrame {
    width: usize,
    height: usize,
    bytes_per_row: usize,
    bytes: Vec<u8>,
}

impl BgraFrame {
    fn from_cg_image(img: &CGImage) -> Option<Self> {
        let width = CGImage::width(Some(img));
        let height = CGImage::height(Some(img));
        let bytes_per_row = CGImage::bytes_per_row(Some(img));
        if width == 0 || height == 0 || bytes_per_row < width * 4 {
            return None;
        }
        let provider = CGImage::data_provider(Some(img))?;
        let cf_data: CFRetained<CFData> = CGDataProvider::data(Some(&provider))?;
        let len = cf_data.length() as usize;
        let ptr = cf_data.byte_ptr();
        if ptr.is_null() || len < bytes_per_row * height {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        Some(Self {
            width,
            height,
            bytes_per_row,
            bytes: slice.to_vec(),
        })
    }

    #[inline]
    fn sample_rgb(&self, nx: f32, ny: f32) -> (u8, u8, u8) {
        let x = ((nx.clamp(0.0, 0.9999)) * self.width as f32) as usize;
        let y = ((ny.clamp(0.0, 0.9999)) * self.height as f32) as usize;
        let off = y * self.bytes_per_row + x * 4;
        if off + 3 < self.bytes.len() {
            // SCScreenshotManager SDR images are BGRA8888
            let b = self.bytes[off];
            let g = self.bytes[off + 1];
            let r = self.bytes[off + 2];
            (r, g, b)
        } else {
            (0, 0, 0)
        }
    }

    fn dense_luma(&self) -> Vec<u8> {
        self.bytes
            .chunks(self.bytes_per_row)
            .take(self.height)
            .step_by(DENSE_STEP)
            .flat_map(|row| row[..self.width * 4].chunks_exact(4).step_by(DENSE_STEP))
            .map(|px| Self::luma(px[2], px[1], px[0]) as u8)
            .collect()
    }

    #[inline]
    fn luma(r: u8, g: u8, b: u8) -> f32 {
        0.299 * f32::from(r) + 0.587 * f32::from(g) + 0.114 * f32::from(b)
    }
}

#[derive(Default)]
struct AnchorProbe {
    /// Up to 48 high-contrast glyph-stroke pixels sampled inside previously recognized text boxes.
    glyph_anchors: Vec<AnchorPoint>,
    /// 80 dense guard pixels (10x8 grid) covering the capture box (catches new lines appearing anywhere).
    guard_anchors: Vec<AnchorPoint>,
    /// Snapshot of anchors when a change was first noticed, used for 1-frame stability confirmation.
    pending_anchors: Option<Vec<AnchorPoint>>,
    pending_since: Option<Instant>,
    last_change_at: Option<Instant>,
    /// Luma of every `DENSE_STEP`-th pixel at the last OCR. The sparse anchors above react fast but
    /// miss a single new line on a plain background; this catches it.
    dense_luma: Vec<u8>,
    last_ocr_at: Option<Instant>,
}

const DENSE_STEP: usize = 4;

struct ProbeThresholds {
    pixel_delta: i32,
    anchor_ratio: f32,
    dense_changed: usize,
}

/// Dense changes trigger OCR at most this often, which bounds the cost over moving video.
const DENSE_OCR_INTERVAL: Duration = Duration::from_secs(1);

impl AnchorProbe {
    fn reset(&mut self) {
        self.glyph_anchors.clear();
        self.guard_anchors.clear();
        self.pending_anchors = None;
        self.pending_since = None;
        self.last_change_at = None;
        self.dense_luma.clear();
        self.last_ocr_at = None;
    }

    fn dense_changed(&self, frame: &BgraFrame, thr: &ProbeThresholds) -> bool {
        if self.last_ocr_at.is_none_or(|t| t.elapsed() < DENSE_OCR_INTERVAL) {
            return false;
        }
        let now = frame.dense_luma();
        now.len() != self.dense_luma.len()
            || now
                .iter()
                .zip(&self.dense_luma)
                .filter(|&(&a, &b)| (i32::from(a) - i32::from(b)).abs() >= thr.pixel_delta)
                .count()
                >= thr.dense_changed
    }

    fn thresholds(sensitivity: u8) -> ProbeThresholds {
        // (pixel delta, changed anchor ratio, changed dense samples) at levels 0, 50 and 100.
        // The dense minimum stays above the ~10 samples of a blinking caret.
        const LOW: [f32; 3] = [24.0, 0.10, 48.0];
        const MID: [f32; 3] = [15.0, 0.05, 24.0];
        const HIGH: [f32; 3] = [10.0, 0.03, 12.0];
        let level = f32::from(sensitivity.min(100));
        let (from, to, t) = if level <= 50.0 {
            (LOW, MID, level / 50.0)
        } else {
            (MID, HIGH, (level - 50.0) / 50.0)
        };
        let at = |i: usize| from[i] + (to[i] - from[i]) * t;
        ProbeThresholds {
            pixel_delta: at(0).round() as i32,
            anchor_ratio: at(1),
            dense_changed: at(2).round() as usize,
        }
    }

    /// Rebuilds up to 48 glyph-stroke anchors (from Vision bounding boxes) + 80 dense guard points (10x8).
    fn rebuild_from_ocr(&mut self, frame: &BgraFrame, boxes_top_left: &[(f32, f32, f32, f32)]) {
        self.glyph_anchors.clear();
        self.guard_anchors.clear();
        self.pending_anchors = None;
        self.pending_since = None;
        self.dense_luma = frame.dense_luma();
        self.last_ocr_at = Some(Instant::now());

        // 1. Sample 80 dense guard anchors (10x8 grid) so even a single small new line anywhere is caught
        for gy in 0..8 {
            for gx in 0..10 {
                let nx = (gx as f32 + 0.5) / 10.0;
                let ny = (gy as f32 + 0.5) / 8.0;
                let (r, g, b) = frame.sample_rgb(nx, ny);
                self.guard_anchors.push(AnchorPoint { nx, ny, r, g, b });
            }
        }

        if boxes_top_left.is_empty() {
            return;
        }

        // 2. Inside each recognized text bounding box, pick the highest-contrast glyph stroke pixels
        let per_box = (48 / boxes_top_left.len()).clamp(4, 16);
        for &(bx, by, bw, bh) in boxes_top_left {
            if bw <= 0.005 || bh <= 0.005 {
                continue;
            }
            // Estimate box background luma from its 4 corners
            let bg_luma = {
                let c1 = frame.sample_rgb(bx, by);
                let c2 = frame.sample_rgb((bx + bw).min(0.999), by);
                let c3 = frame.sample_rgb(bx, (by + bh).min(0.999));
                let c4 = frame.sample_rgb((bx + bw).min(0.999), (by + bh).min(0.999));
                (BgraFrame::luma(c1.0, c1.1, c1.2)
                    + BgraFrame::luma(c2.0, c2.1, c2.2)
                    + BgraFrame::luma(c3.0, c3.1, c3.2)
                    + BgraFrame::luma(c4.0, c4.1, c4.2))
                    / 4.0
            };

            // Candidate scan grid inside the text box (16x4 = 64 probes)
            let mut candidates: Vec<(f32, AnchorPoint)> = Vec::with_capacity(64);
            for sy in 0..4 {
                for sx in 0..16 {
                    let nx = (bx + bw * ((sx as f32 + 0.5) / 16.0)).clamp(0.0, 0.999);
                    let ny = (by + bh * ((sy as f32 + 0.5) / 4.0)).clamp(0.0, 0.999);
                    let (r, g, b) = frame.sample_rgb(nx, ny);
                    let contrast = (BgraFrame::luma(r, g, b) - bg_luma).abs();
                    candidates.push((contrast, AnchorPoint { nx, ny, r, g, b }));
                }
            }
            // Highest contrast pixels sit directly on the glyph strokes (not moving background!)
            candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (_, ap) in candidates.into_iter().take(per_box) {
                if self.glyph_anchors.len() < 48 {
                    self.glyph_anchors.push(ap);
                }
            }
        }
    }

    fn diff_ratio(frame: &BgraFrame, anchors: &[AnchorPoint], delta_thr: i32) -> f32 {
        if anchors.is_empty() {
            return 1.0;
        }
        let mut changed = 0usize;
        for a in anchors {
            let (r, g, b) = frame.sample_rgb(a.nx, a.ny);
            let diff = (i32::from(r) - i32::from(a.r))
                .abs()
                .max((i32::from(g) - i32::from(a.g)).abs())
                .max((i32::from(b) - i32::from(a.b)).abs());
            if diff >= delta_thr {
                changed += 1;
            }
        }
        changed as f32 / anchors.len() as f32
    }

    fn snapshot_current(&self, frame: &BgraFrame) -> Vec<AnchorPoint> {
        let mut out = Vec::with_capacity(self.glyph_anchors.len() + self.guard_anchors.len());
        for a in self.glyph_anchors.iter().chain(self.guard_anchors.iter()) {
            let (r, g, b) = frame.sample_rgb(a.nx, a.ny);
            out.push(AnchorPoint {
                nx: a.nx,
                ny: a.ny,
                r,
                g,
                b,
            });
        }
        out
    }

    /// Evaluates whether Vision OCR should run on this frame:
    /// - Returns `ProbeDecision::Unchanged` if anchors are identical (skip OCR).
    /// - Returns `ProbeDecision::Changing` if a change just started (wait 1 frame to settle).
    /// - Returns `ProbeDecision::ReadyForOcr` once anchors changed AND settled.
    fn evaluate(&mut self, frame: &BgraFrame, sensitivity: u8) -> ProbeDecision {
        if self.guard_anchors.is_empty() {
            return ProbeDecision::ReadyForOcr;
        }
        let thr = Self::thresholds(sensitivity);
        let (delta_thr, ratio_thr) = (thr.pixel_delta, thr.anchor_ratio);

        // If we are waiting for a changing frame to settle:
        if let Some(ref pending) = self.pending_anchors {
            let still_moving = Self::diff_ratio(frame, pending, delta_thr) >= ratio_thr;
            let waited_long = self
                .pending_since
                .map(|t| t.elapsed() >= Duration::from_millis(450))
                .unwrap_or(false);
            if still_moving && !waited_long {
                // Still fading / scrolling — update pending snapshot and keep waiting (up to 450ms cap)
                self.pending_anchors = Some(self.snapshot_current(frame));
                self.last_change_at = Some(Instant::now());
                return ProbeDecision::Changing;
            }
            // Anchors settled (or max wait reached)! Trigger OCR now.
            self.pending_anchors = None;
            self.pending_since = None;
            return ProbeDecision::ReadyForOcr;
        }

        let glyph_changed = if !self.glyph_anchors.is_empty() {
            Self::diff_ratio(frame, &self.glyph_anchors, delta_thr) >= ratio_thr
        } else {
            false
        };
        // Guard grid catches newly appearing lines anywhere in the box without missing small subtitles
        let guard_thr = if self.glyph_anchors.is_empty() {
            ratio_thr
        } else {
            (ratio_thr * 1.15).min(0.18)
        };
        let guard_changed = Self::diff_ratio(frame, &self.guard_anchors, delta_thr) >= guard_thr;

        if glyph_changed || guard_changed || self.dense_changed(frame, &thr) {
            let now = Instant::now();
            self.pending_anchors = Some(self.snapshot_current(frame));
            self.pending_since = Some(now);
            self.last_change_at = Some(now);
            ProbeDecision::Changing
        } else {
            ProbeDecision::Unchanged
        }
    }

    fn is_idle_long(&self) -> bool {
        self.last_change_at
            .map(|t| t.elapsed() >= Duration::from_secs(4))
            .unwrap_or(true)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeDecision {
    Unchanged,
    Changing,
    ReadyForOcr,
}

// ---------------------------------------------------------------------------
// Stage 0: ScreenCaptureKit region screenshot (multi-monitor, excludes Scripter)
// ---------------------------------------------------------------------------

struct CachedFilter {
    requested_display_id: u32,
    display_size: CGSize,
    filter: Retained<SCContentFilter>,
}

impl CachedFilter {
    /// False once another display is selected or the display's resolution changed.
    fn is_current(&self, display_id: u32) -> bool {
        self.requested_display_id == display_id
            && (display_id == 0 || CGDisplayBounds(display_id).size == self.display_size)
    }
}

// SAFETY: `SCContentFilter` is immutable after construction and only accessed sequentially
// from the single OCR loop task (created in ScreenCaptureKit's completion handler and moved once).
unsafe impl Send for CachedFilter {}

fn build_display_filter(target_display_id: u32) -> Result<CachedFilter, String> {
    let (tx, rx) = mpsc::channel::<Result<CachedFilter, String>>();
    let my_pid = std::process::id() as i32;

    let block = RcBlock::new(
        move |content_ptr: *mut SCShareableContent, err_ptr: *mut NSError| {
            if !err_ptr.is_null() {
                let err = unsafe { &*err_ptr };
                let _ = tx.send(Err(format!(
                    "화면 캡쳐 권한/목록 조회 실패: {}",
                    err.localizedDescription()
                )));
                return;
            }
            if content_ptr.is_null() {
                let _ = tx.send(Err("화면 캡쳐 콘텐츠를 가져올 수 없습니다".to_owned()));
                return;
            }
            let content = unsafe { &*content_ptr };
            let displays: Retained<NSArray<SCDisplay>> = unsafe { content.displays() };
            let count = displays.count();
            if count == 0 {
                let _ = tx.send(Err("캡쳐 가능한 디스플레이가 없습니다".to_owned()));
                return;
            }

            let mut chosen: Option<Retained<SCDisplay>> = None;
            for i in 0..count {
                let d = displays.objectAtIndex(i);
                let did: CGDirectDisplayID = unsafe { d.displayID() };
                if did == target_display_id {
                    chosen = Some(d);
                    break;
                }
            }
            // 0 means "unknown display". A known display that is gone must fail instead of silently
            // capturing (and possibly recording) a monitor the user never selected.
            let display = match chosen {
                Some(d) => d,
                None if target_display_id == 0 => displays.objectAtIndex(0),
                None => {
                    let _ = tx.send(Err("선택한 캡쳐 모니터를 찾을 수 없습니다".to_owned()));
                    return;
                }
            };
            let frame = unsafe { display.frame() };

            // Exclude Scripter's own application windows so our capture borders / overlays are never captured
            let apps: Retained<NSArray<SCRunningApplication>> = unsafe { content.applications() };
            let mut excluded_vec: Vec<Retained<SCRunningApplication>> = Vec::new();
            for i in 0..apps.count() {
                let a = apps.objectAtIndex(i);
                let pid: i32 = unsafe { a.processID() };
                if pid == my_pid {
                    excluded_vec.push(a);
                }
            }
            let excluded_refs: Vec<&SCRunningApplication> =
                excluded_vec.iter().map(|r| &**r).collect();
            let excluded_apps = NSArray::from_slice(&excluded_refs);
            let empty_windows: Retained<NSArray<SCWindow>> = NSArray::new();

            let filter = unsafe {
                SCContentFilter::initWithDisplay_excludingApplications_exceptingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &excluded_apps,
                    &empty_windows,
                )
            };

            let _ = tx.send(Ok(CachedFilter {
                requested_display_id: target_display_id,
                display_size: frame.size,
                filter,
            }));
        },
    );

    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false,
            true,
            &block,
        );
    }

    rx.recv_timeout(Duration::from_secs(5))
        .map_err(|_| "화면 공유 목록 조회 타임아웃 (화면 녹음 권한 확인 필요)".to_owned())?
}

fn capture_region_cgimage(
    cached: &CachedFilter,
    box_pct: BoxRectPct,
) -> Result<CFRetained<CGImage>, String> {
    let dw = cached.display_size.width.max(1.0);
    let dh = cached.display_size.height.max(1.0);

    let sx = (dw * box_pct.left / 100.0).clamp(0.0, dw - 16.0);
    let sy = (dh * box_pct.top / 100.0).clamp(0.0, dh - 16.0);
    let sw = (dw * box_pct.width / 100.0).clamp(16.0, dw - sx);
    let sh = (dh * box_pct.height / 100.0).clamp(16.0, dh - sy);

    let cfg = unsafe { SCStreamConfiguration::new() };
    unsafe {
        cfg.setSourceRect(CGRect::new(CGPoint::new(sx, sy), CGSize::new(sw, sh)));
        // 2x Retina pixel dimensions capped sensibly for ultra-crisp & fast Vision OCR
        let pw = ((sw * 2.0).round() as usize).clamp(32, 2560);
        let ph = ((sh * 2.0).round() as usize).clamp(32, 1600);
        cfg.setWidth(pw);
        cfg.setHeight(ph);
        cfg.setShowsCursor(false);
        cfg.setScalesToFit(true);
        cfg.setCapturesAudio(false);
    }

    let (tx, rx) = mpsc::channel::<Result<CFRetained<CGImage>, String>>();
    let block = RcBlock::new(move |img_ptr: *mut CGImage, err_ptr: *mut NSError| {
        if !err_ptr.is_null() {
            let err = unsafe { &*err_ptr };
            let _ = tx.send(Err(format!(
                "화면 영역 캡쳐 실패: {}",
                err.localizedDescription()
            )));
            return;
        }
        if img_ptr.is_null() {
            let _ = tx.send(Err("캡쳐 이미지가 비어 있습니다".to_owned()));
            return;
        }
        // Retain the CGImage since completionHandler does not transfer ownership
        let img = unsafe { CFRetained::retain(std::ptr::NonNull::new_unchecked(img_ptr)) };
        let _ = tx.send(Ok(img));
    });

    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            &cached.filter,
            &cfg,
            Some(&block),
        );
    }

    rx.recv_timeout(Duration::from_secs(4))
        .map_err(|_| "화면 캡쳐 타임아웃".to_owned())?
}

// ---------------------------------------------------------------------------
// Stage 3: Apple Vision Neural Engine OCR (`RecognizeTextRequest`)
// ---------------------------------------------------------------------------

struct OcrVisionOutput {
    text: String,
    /// Normalized top-left `(x, y, w, h)` bounding boxes of recognized lines for Stage 1 anchors.
    boxes_top_left: Vec<(f32, f32, f32, f32)>,
}

#[derive(Deserialize)]
struct BridgeOcrLine {
    text: String,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

#[derive(Deserialize)]
struct BridgeOcrResponse {
    ok: bool,
    lines: Vec<BridgeOcrLine>,
    error: Option<String>,
}

fn run_apple_vision_ocr(img: &CGImage, ocr_lang: &str) -> Result<OcrVisionOutput, String> {
    let lang_c = CString::new(ocr_lang).unwrap_or_else(|_| CString::new("auto").unwrap());
    let img_ptr = (img as *const CGImage).cast::<c_void>();
    let raw = unsafe { scripter_vision_ocr_cgimage(img_ptr, lang_c.as_ptr()) };
    if raw.is_null() {
        return Err("Apple Vision OCR 브리지 응답 없음".to_owned());
    }
    let json_str = unsafe { CStr::from_ptr(raw).to_string_lossy().into_owned() };
    unsafe { scripter_vision_free_str(raw) };

    let parsed: BridgeOcrResponse = serde_json::from_str(&json_str)
        .map_err(|e| format!("Apple Vision OCR 응답 파싱 실패: {e}"))?;
    if !parsed.ok {
        return Err(parsed
            .error
            .unwrap_or_else(|| "Apple Vision OCR 실패".to_owned()));
    }

    let joined = parsed
        .lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let boxes = parsed
        .lines
        .into_iter()
        .map(|l| (l.x, l.y, l.w, l.h))
        .collect();

    Ok(OcrVisionOutput {
        text: joined,
        boxes_top_left: boxes,
    })
}

// ---------------------------------------------------------------------------
// Text similarity filter (Stage 3 anti-jitter)
// ---------------------------------------------------------------------------

fn normalize_for_diff(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Texts at least this similar are the same message with OCR jitter; subtle word changes fall below.
const SAME_TEXT_SIMILARITY: f32 = 0.96;

/// Compares line by line, so a short new line or a changed number inside a long text still counts as new.
fn is_same_text(a: &str, b: &str) -> bool {
    let digits = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
    a.lines().count() == b.lines().count()
        && digits(a) == digits(b)
        && a.lines()
            .zip(b.lines())
            .all(|(x, y)| text_similarity(x, y) >= SAME_TEXT_SIMILARITY)
}

pub fn text_similarity(a: &str, b: &str) -> f32 {
    let na: Vec<char> = normalize_for_diff(a).chars().collect();
    let nb: Vec<char> = normalize_for_diff(b).chars().collect();
    if na.is_empty() && nb.is_empty() {
        return 1.0;
    }
    let max_len = na.len().max(nb.len());
    if max_len == 0 {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=nb.len()).collect();
    let mut curr = vec![0usize; nb.len() + 1];
    for (i, &ca) in na.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in nb.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    1.0 - (prev[nb.len()] as f32 / max_len as f32)
}

// ---------------------------------------------------------------------------
// Background OCR Engine Loop
// ---------------------------------------------------------------------------

/// Pause after a failed capture / OCR / translation so a persistent failure (LLM missing, unsupported
/// macOS, unplugged display) is retried without hammering ScreenCaptureKit or the Neural Engine.
const RETRY_DELAY: Duration = Duration::from_secs(3);
const PERMISSION_RECHECK_INTERVAL: Duration = Duration::from_secs(2);

async fn run_ocr_loop(
    initial: OcrRuntimeConfig,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<OcrCmd>,
    event_tx: mpsc::Sender<OcrEvent>,
) {
    let mut session = OcrSession::new(initial, event_tx);
    let mut tick = tokio::time::interval(Duration::from_millis(80));

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => match cmd {
                None | Some(OcrCmd::Shutdown) => break,
                // Only the display: forgetting the screen would bring the same text right back
                // and record it a second time.
                Some(OcrCmd::Clear) => session.emit(OcrEvent::Cleared),
                Some(OcrCmd::RecheckPermission) => session.recheck_permission(),
                Some(OcrCmd::UpdateConfig(next)) => session.apply_config(next),
            },
            _ = tick.tick() => session.on_tick().await,
        }
    }
}

struct OcrSession {
    cfg: OcrRuntimeConfig,
    event_tx: mpsc::Sender<OcrEvent>,
    cached_filter: Option<CachedFilter>,
    probe: AnchorProbe,
    writer: TranscriptWriter,
    last_ocr_text: String,
    last_poll: Instant,
    /// Set while Screen Recording is denied; ScreenCaptureKit is never touched until it clears.
    permission_blocked: bool,
    retry_at: Option<Instant>,
    /// Last failure shown to the user, so a repeating failure is reported once.
    reported_error: Option<String>,
}

impl OcrSession {
    fn new(cfg: OcrRuntimeConfig, event_tx: mpsc::Sender<OcrEvent>) -> Self {
        Self {
            cfg,
            event_tx,
            cached_filter: None,
            probe: AnchorProbe::default(),
            writer: TranscriptWriter::default(),
            last_ocr_text: String::new(),
            last_poll: Instant::now(),
            permission_blocked: false,
            retry_at: None,
            reported_error: None,
        }
    }

    fn emit(&self, ev: OcrEvent) {
        let _ = self.event_tx.send(ev);
    }

    /// Drops everything remembered about the screen so the next frame is recognized from scratch.
    fn forget_screen(&mut self) {
        self.probe.reset();
        self.last_ocr_text.clear();
    }

    fn report_error(&mut self, err: String) {
        if self.reported_error.as_deref() != Some(err.as_str()) {
            self.emit(OcrEvent::Error(err.clone()));
            self.reported_error = Some(err);
        }
    }

    fn block_on_permission(&mut self) {
        if !self.permission_blocked {
            self.permission_blocked = true;
            self.emit(OcrEvent::PermissionRequired);
        }
    }

    fn recheck_permission(&mut self) {
        if self.permission_blocked && crate::permissions::has_screen_capture_access() {
            self.permission_blocked = false;
            self.cached_filter = None;
            self.probe.reset();
        }
    }

    fn apply_config(&mut self, next: OcrRuntimeConfig) {
        let (old, new) = (&self.cfg.ocr, &next.ocr);
        let newly_enabled = !old.enabled && new.enabled;
        let screen_changed = next.capture_display_id != self.cfg.capture_display_id
            || new.capture_box != old.capture_box
            || new.ocr_lang != old.ocr_lang
            || new.target_lang != old.target_lang;
        let record_reset = (old.record_enabled && !new.record_enabled)
            || new.record_dir != old.record_dir
            || new.record_prefix != old.record_prefix
            || new.record_datetime_format != old.record_datetime_format
            || new.record_file_format != old.record_file_format;
        self.cfg = next;

        // Any setting may be the fix for the last failure: retry right away and report afresh.
        self.retry_at = None;
        self.reported_error = None;
        if record_reset {
            self.writer.reset();
        }
        if newly_enabled {
            self.permission_blocked = false;
        }
        if newly_enabled || screen_changed {
            // The text on screen belongs to the previous region / language.
            self.forget_screen();
            self.emit(OcrEvent::Cleared);
        }
    }

    async fn on_tick(&mut self) {
        if !self.cfg.ocr.enabled || self.cfg.paused {
            return;
        }
        if self.permission_blocked {
            // Never invoke ScreenCaptureKit while Screen Recording is denied, otherwise macOS
            // spawns an endless permission popup storm. The preflight check is silent.
            if self.last_poll.elapsed() >= PERMISSION_RECHECK_INTERVAL {
                self.last_poll = Instant::now();
                self.recheck_permission();
            }
            return;
        }
        if self.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        // Adaptive polling: 140ms while settling, 220ms active, 420ms when static > 4s
        let interval = if self.probe.pending_anchors.is_some() {
            Duration::from_millis(140)
        } else if self.probe.is_idle_long() {
            Duration::from_millis(420)
        } else {
            Duration::from_millis(220)
        };
        if self.last_poll.elapsed() < interval {
            return;
        }
        self.last_poll = Instant::now();

        if !crate::permissions::has_screen_capture_access() {
            self.block_on_permission();
            return;
        }
        match self.process_frame().await {
            Ok(()) => self.retry_at = None,
            Err(err) => {
                // Forget the frame, or the unchanged-screen check would skip it forever.
                self.probe.reset();
                self.cached_filter = None;
                self.retry_at = Some(Instant::now() + RETRY_DELAY);
                if crate::permissions::has_screen_capture_access() {
                    self.report_error(err);
                } else {
                    self.block_on_permission();
                }
            }
        }
    }

    async fn process_frame(&mut self) -> Result<(), String> {
        let display_id = self.cfg.capture_display_id;
        let filter = match self.cached_filter.take() {
            Some(f) if f.is_current(display_id) => f,
            _ => tokio::task::spawn_blocking(move || build_display_filter(display_id))
                .await
                .map_err(|e| format!("화면 캡쳐 준비 태스크 오류: {e}"))??,
        };
        let filter = self.cached_filter.insert(filter);

        // Stage 0: Capture cropped region CGImage
        let img = capture_region_cgimage(filter, self.cfg.ocr.capture_box)?;
        let frame = BgraFrame::from_cg_image(&img)
            .ok_or_else(|| "캡쳐 이미지 픽셀을 읽을 수 없습니다".to_owned())?;

        // Stage 1 & 2: Anchor Probe + Stability Gate
        if self.probe.evaluate(&frame, self.cfg.ocr.sensitivity) != ProbeDecision::ReadyForOcr {
            return Ok(());
        }

        // Stage 3: Apple Vision Neural Engine OCR
        let ocr_out = run_apple_vision_ocr(&img, &self.cfg.ocr.ocr_lang)?;
        self.probe.rebuild_from_ocr(&frame, &ocr_out.boxes_top_left);

        let text = ocr_out.text.trim();
        if !is_meaningful_ocr_text(text) {
            if !self.last_ocr_text.is_empty() {
                self.last_ocr_text.clear();
                self.emit(OcrEvent::Cleared);
            }
            return Ok(());
        }
        if is_same_text(&self.last_ocr_text, text) {
            return Ok(());
        }

        // Stage 4: Direct Local MLX Translation (strict literal OCR mode)
        let target = if self.cfg.ocr.target_lang == "auto" {
            resolve_auto_target(&self.cfg.ocr.ocr_lang, text)
        } else {
            self.cfg.ocr.target_lang.as_str()
        };
        let dst = match translate_ocr_text(text, target, &self.cfg.llm_model).await {
            Ok(dst) => dst,
            Err(err) => {
                // The translation on screen belongs to the previous text; do not leave it up.
                self.last_ocr_text.clear();
                self.emit(OcrEvent::Cleared);
                return Err(err);
            }
        };
        self.last_ocr_text = text.to_owned();

        if dst.trim().is_empty() {
            self.emit(OcrEvent::Cleared);
            return Ok(());
        }

        let recorded = self.record(text, &dst).await;
        self.emit(OcrEvent::Result {
            src: text.to_owned(),
            dst,
        });
        // A failed write must not discard a good translation, so it is reported without a retry.
        match recorded {
            Ok(()) => self.reported_error = None,
            Err(err) => self.report_error(err),
        }
        Ok(())
    }

    async fn record(&mut self, src: &str, dst: &str) -> Result<(), String> {
        let ocr = &self.cfg.ocr;
        if !ocr.record_enabled {
            return Ok(());
        }
        let opts = RecordOptions {
            kind_title: "Scripter OCR 캡쳐 기록",
            lang_label: "OCR 언어",
            lang_value: &ocr.ocr_lang,
            dir: &ocr.record_dir,
            prefix: &ocr.record_prefix,
            datetime_format: &ocr.record_datetime_format,
            file_format: &ocr.record_file_format,
            include_secondary: ocr.record_include_source,
            primary_is_translation: true,
        };
        let path = self.writer.append(&opts, src, Some(dst)).await?;
        self.emit(OcrEvent::RecordFile(path.to_string_lossy().into_owned()));
        Ok(())
    }
}

/// Filters out pure symbol/path/OCR-gibberish strings so only real text messages are translated & shown.
pub fn is_meaningful_ocr_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut non_ws = 0usize;
    let mut letters = 0usize;
    let mut cjk_or_hangul = 0usize;
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            continue;
        }
        non_ws += 1;
        if ch.is_alphabetic() {
            letters += 1;
            if ('\u{AC00}'..='\u{D7A3}').contains(&ch)
                || ('\u{3040}'..='\u{30FF}').contains(&ch)
                || ('\u{4E00}'..='\u{9FFF}').contains(&ch)
            {
                cjk_or_hangul += 1;
            }
        }
    }
    if letters < 2 || non_ws == 0 {
        return false;
    }
    if (letters as f32 / non_ws as f32) < 0.38 {
        return false;
    }
    // Reject obvious file paths or URLs with no surrounding prose
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() == 1
        && (trimmed.starts_with('/')
            || trimmed.starts_with("~/")
            || trimmed.starts_with("http://")
            || trimmed.starts_with("https://"))
    {
        return false;
    }
    // Reject garbled Latin OCR noise produced when non-Latin scripts are fed to an English-only recognizer
    // (e.g. "OFLaoFA112 AIAI7F EI404 EIIA E")
    // Needs several words: "MP3 player" or "Windows11 update" is ordinary text.
    if cjk_or_hangul == 0 && words.len() >= 4 {
        let noisy_words = words
            .iter()
            .filter(|w| {
                let has_digit = w.chars().any(|c| c.is_ascii_digit());
                let upper = w.chars().filter(|c| c.is_ascii_uppercase()).count();
                let lower = w.chars().filter(|c| c.is_ascii_lowercase()).count();
                (has_digit && (upper + lower) >= 2) || (upper >= 2 && lower >= 1 && w.len() >= 5)
            })
            .count();
        if noisy_words * 2 > words.len() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_ocr_noise_and_keeps_real_messages() {
        assert!(is_meaningful_ocr_text("Hello world, how are you?"));
        assert!(is_meaningful_ocr_text("안녕하세요 반갑습니다"));
        assert!(is_meaningful_ocr_text("こんにちは、テストです"));
        assert!(is_meaningful_ocr_text("MP3 player"));
        assert!(is_meaningful_ocr_text("Windows11 update"));
        assert!(!is_meaningful_ocr_text("... /// ---"));
        assert!(!is_meaningful_ocr_text("/Users/kneeprayer/rea-handson/scripter"));
        assert!(!is_meaningful_ocr_text("OFLaoFA112 AIAI7F EI404 EIIA E"));
    }

    #[test]
    fn slider_ends_and_middle_match_the_former_presets() {
        let at = |level| {
            let t = AnchorProbe::thresholds(level);
            (t.pixel_delta, (t.anchor_ratio * 100.0).round() as i32, t.dense_changed)
        };
        assert_eq!(at(0), (24, 10, 48));
        assert_eq!(at(50), (15, 5, 24));
        assert_eq!(at(100), (10, 3, 12));
        for level in 0..100 {
            let (a, b) = (at(level), at(level + 1));
            assert!(b.0 <= a.0 && b.1 <= a.1 && b.2 <= a.2);
        }
    }

    #[test]
    fn small_changes_inside_long_text_count_as_new() {
        let chat = "오늘 회의는 오후 3시에 대회의실에서 진행하고 자료는 미리 공유해 드리겠습니다\n".repeat(6);
        assert!(is_same_text(&chat, &chat));
        assert!(!is_same_text(&chat, &format!("{chat}네 좋아요")));
        assert!(!is_same_text(&chat, &chat.replacen("3시", "5시", 1)));
        assert!(!is_same_text("", "네 좋아요"));
    }

    #[test]
    fn similarity_detects_minor_jitter_vs_new_text() {
        assert!(text_similarity("Hello, world!", "Hello world") > 0.80);
        assert!(text_similarity("안녕하세요 반갑습니다.", "안녕하세요 반갑습니다") >= 0.90);
        assert!(text_similarity("First subtitle line", "Completely different sentence") < 0.40);
    }

    #[test]
    fn probe_catches_one_small_line_on_a_blank_screen() {
        let (w, h) = (2304usize, 432usize);
        let blank = BgraFrame { width: w, height: h, bytes_per_row: w * 4, bytes: vec![0; w * h * 4] };
        let mut bytes = blank.bytes.clone();
        // Thin strokes of a short word, placed between the 10x8 guard points
        for y in 230..260 {
            for x in (1000..1100).filter(|x| x % 12 < 4) {
                bytes[(y * w + x) * 4..][..4].fill(255);
            }
        }
        let text = BgraFrame { width: w, height: h, bytes_per_row: w * 4, bytes };

        let mut probe = AnchorProbe::default();
        probe.rebuild_from_ocr(&blank, &[]);
        probe.last_ocr_at = Some(Instant::now() - DENSE_OCR_INTERVAL);
        assert_eq!(probe.evaluate(&blank, 50), ProbeDecision::Unchanged);
        assert_eq!(probe.evaluate(&text, 50), ProbeDecision::Changing);
        assert_eq!(probe.evaluate(&text, 50), ProbeDecision::ReadyForOcr);
    }

    #[test]
    fn anchor_probe_skips_unchanged_and_settles_on_glyph_change() {
        let make_frame = |glyph_rgb: (u8, u8, u8), bg_rgb: (u8, u8, u8)| {
            let (w, h) = (100usize, 40usize);
            let mut bytes = vec![0u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    let is_glyph = (20..80).contains(&x) && (12..28).contains(&y);
                    let (r, g, b) = if is_glyph { glyph_rgb } else { bg_rgb };
                    let off = (y * w + x) * 4;
                    bytes[off] = b;
                    bytes[off + 1] = g;
                    bytes[off + 2] = r;
                    bytes[off + 3] = 255;
                }
            }
            BgraFrame {
                width: w,
                height: h,
                bytes_per_row: w * 4,
                bytes,
            }
        };

        let mut probe = AnchorProbe::default();
        let f1 = make_frame((250, 250, 250), (15, 15, 15));
        assert_eq!(probe.evaluate(&f1, 50), ProbeDecision::ReadyForOcr);

        probe.rebuild_from_ocr(&f1, &[(0.15, 0.2, 0.7, 0.6)]);
        assert!(!probe.glyph_anchors.is_empty());
        // Identical frame skips OCR completely
        assert_eq!(probe.evaluate(&f1, 50), ProbeDecision::Unchanged);

        // Text changes color/content -> first frame enters Changing (debounce), second identical frame settles -> ReadyForOcr
        let f2 = make_frame((30, 220, 90), (15, 15, 15));
        assert_eq!(probe.evaluate(&f2, 50), ProbeDecision::Changing);
        assert_eq!(probe.evaluate(&f2, 50), ProbeDecision::ReadyForOcr);
    }
}
