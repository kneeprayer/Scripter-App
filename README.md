# Scripter App (macOS Native Desktop)

**English** | [한국어](README-kr.md) | [日本語](README-jp.md)

An ultra-lightweight, **100% pure Rust + native macOS AppKit (`objc2-app-kit`)** live speech-to-text and real-time subtitle translation overlay app.
Built with **zero WebView / Electron / Tauri** and **zero external HTTP inference servers** — it runs **in-process Apple Silicon Metal GPU Whisper (`whisper-rs`)**, **Parakeet-TDT-0.6B-v2 (MLX)**, **direct local MLX translation**, and **CoreAudio Process Tap loopback** natively on macOS.

## Features

- **Dock-less Menu Bar App (`LSUIElement`)**
  - Dynamic classic `CC` status bar icon showing 4 states (Idle, Live, Hidden + Idle, Hidden + Live) with automatic macOS Dark/Light appearance adaptation
  - Native macOS frosted-glass (`NSVisualEffectView`) popover menu supporting clickable checkboxes AND hover submenus on the same row
  - Auto-starts live speech recognition on launch; supports **Launch at Login** (`LaunchAgents`)
- **Transparent Floating Fullscreen Overlay**
  - Always on Top, Click-Through, and automatically follows you across all macOS Desktops / Spaces
  - Multi-monitor display selector directly from the menu bar
  - Non-floating window mode defaults to `1650×1020` and can be dragged from anywhere on the canvas
- **Built-in PC Audio Loopback (macOS 14.2+)**
  - Captures video meetings and streaming playback audio with **zero virtual audio drivers** (`PC Audio (Loopback)` default / `PC Audio + Mic` / `Mic Only`)
  - Choose between All System Audio, individual CoreAudio output devices, or virtual/hardware input devices
- **Direct Local AI Pipeline (Zero HTTP Round-Trips)**
  - **Speech Recognition**: in-process Metal GPU `Whisper (large-v3-turbo-q5_0 / distil-large-v3)` + automatic `Parakeet-TDT-0.6B-v2 (MLX)` when English is selected
  - **Real-time Translation**: direct local MLX model worker (default: `gemma-3-12b-it-4bit`, switchable in Settings) with automatic target routing (`KO→JA`, `JA/EN→KO`)
- **Design, Layout, Transcripts, Global Shortcuts & Multilingual UI**
  - **Design**: background color (`NSColorWell` + presets), floating & caption box opacity (defaults `0%` / `20%`), independent font/size/color, and **independent max lines (1–6 lines, default `2` each)** with overflow cut-and-restart
  - **Caption Area**: 5 position presets (Bottom, Top, Center, Left, Right) plus direct drag & 8-handle resize editing on screen (`⌘⇧E`)
  - **Transcript Recording**: timestamped Markdown (`.md`) logging with optional translation quotes and native `NSOpenPanel` folder picker (default `~/Downloads`)
  - **Global Shortcuts**: `⌘⇧L` (Speech), `⌘⇧T` (Translation), `⌘⇧H` (Show/Hide Captions), `⌘⇧R` (Record Transcript), `⌘⇧K` (Clear Captions), `⌘⇧S`/`⌘⇧D` (Cycle Languages), `⌘⇧E` (Edit Area) — rebindable live in Settings
  - **App Language**: follows macOS System Settings automatically (`NSLocale`) with instant switching between `한국어`, `日本語`, and `English`

## Requirements

- **macOS 14.2+** (Apple Silicon for Metal GPU & CoreAudio Process Tap)
- **Rust** (stable toolchain supporting Edition 2024), **CMake**, and **Xcode Command Line Tools**
- **Whisper GGML models** in `~/local_llm/models/whisper/`:
  - e.g. `ggml-large-v3-turbo-q5_0.bin`, `ggml-distil-large-v3.bin`
- **Local MLX translation environment**:
  - Python environment with `mlx-lm` installed (`SCRIPTER_MLX_PYTHON` or `~/ltx-2-mlx-venv/bin/python`)
  - Local MLX model (e.g. `mlx-community/gemma-3-12b-it-4bit` or `~/local_llm/models/`)
- **Parakeet-TDT-0.6B-v2** (optional, for ultra-fast English STT):
  - Python environment with `parakeet-mlx` installed (`SCRIPTER_PARAKEET_DIR/parakeet-venv/bin/python` or `~/rea-handson/scripter/parakeet-venv/bin/python`)

## Installation & Build

### 1. Clone and Build `.app` Bundle

```bash
git clone https://github.com/kneeprayer/Scripter-App.git
cd Scripter-App
./build-app.sh
```

This builds the release binary, packages `Scripter.icns` and `Info.plist`, and ad-hoc signs `./Scripter.app`.

### 2. Launch or Install to `/Applications`

```bash
# Run directly
open ./Scripter.app

# (Optional) Build an installer (dist/Scripter-<version>.pkg) and open it
./build-installer.sh
open dist/Scripter-*.pkg
```

### 3. Run Unit Tests

```bash
cargo test
```

## Permissions & Configuration Paths

- **Permissions**: Allow **Microphone** and **Screen & System Audio Recording** when prompted by macOS on first launch.
- **Preferences**: `~/Library/Application Support/Scripter/prefs.json`
- **Launch at Login**: `~/Library/LaunchAgents/local.scripter.desktop.plist`
