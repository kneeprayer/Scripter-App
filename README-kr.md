# Scripter App (macOS Native Desktop)

[English](README.md) | **한국어** | [日本語](README-jp.md)

**100% 순수 Rust + macOS 네이티브 AppKit(`objc2-app-kit`)**으로 작성된 초경량 실시간 음성인식·번역 자막 플로팅 앱입니다.
WebView/Electron/Tauri 및 외부 HTTP 추론 서버 없이 **Apple Silicon Metal GPU 내장 Whisper(`whisper-rs`)**, **Parakeet-TDT-0.6B-v2(MLX)**, **로컬 MLX 번역**, **CoreAudio Process Tap 루프백**을 직접 실행합니다.

## 주요 기능

- **Dock 미표시 메뉴 막대 전용 앱 (`LSUIElement`)**
  - 상단 메뉴바의 클래식 `CC` 아이콘으로 상태 표시 (대기 · 라이브 · 자막 가림 4상태, macOS 다크/라이트 모드 자동 전환)
  - macOS 네이티브 유리 질감(`NSVisualEffectView`) 팝오버 메뉴: 같은 행에서 체크박스 클릭 토글과 호버 서브메뉴 동시 지원
  - 앱 실행 시 음성인식 자동 시작, 로그인 시 자동 시작(`LaunchAgents`) 지원
- **투명 플로팅 모드 (전체화면 오버레이)**
  - 항상 위(Always on Top), 클릭 통과(Click-Through), 모든 macOS 데스크톱(Spaces) 자동 추적
  - 멀티 모니터 환경에서 자막을 띄울 모니터 선택 지원
  - 일반 창 모드 전환 시 기본 `1650×1020`, 화면 어느 곳이나 드래그로 이동 가능
- **PC 재생음 루프백 기본 지원 (macOS 14.2+)**
  - 가상 오디오 드라이버 없이 화상회의·영상 재생 음성을 실시간 캡처 (`PC 재생음 (루프백)` 기본값 / `PC 재생음 + 마이크` / `마이크만`)
  - 전체 시스템 오디오, 개별 출력 장치별 루프백, 가상/하드웨어 입력 장치 선택 가능
- **직접 호출 로컬 AI 파이프라인 (HTTP 경유 없음)**
  - **음성인식**: 내장 Metal GPU `Whisper (large-v3-turbo-q5_0 / distil-large-v3)` + 영어 선택 시 자동 `Parakeet-TDT-0.6B-v2 (MLX)`
  - **실시간 번역**: 로컬 MLX 모델(`gemma-3-12b-it-4bit` 기본, 설정에서 모델 전환 가능) 직접 호출, 자동 방향 번역(`한→일`, `일/영→한`)
- **디자인 · 자막 영역 · 녹취록 · 단축키 · 다국어 UI**
  - `[디자인]` 통합 설정: 배경색(`NSColorWell` + 프리셋), 플로팅 배경/자막 박스 불투명도(기본 0% / 20%), 원문·번역 각각의 폰트/크기/색상 및 **개별 최대 줄 수(1~6줄, 기본 2줄 · 초과 시 자동 초기화)**
  - `[자막 영역]`: 5가지 위치 프리셋(아래/위/중앙/왼쪽/오른쪽) 및 화면 위 직접 드래그·8방향 리사이즈 편집(`⌘⇧E`)
  - `[녹취록]`: 타임스탬프 포함 Markdown(`.md`) 자동 기록, 번역 포함 여부 및 네이티브 `NSOpenPanel` 저장 폴더 선택(기본 `~/Downloads`)
  - `[전역 단축키]`: `⌘⇧L`(음성인식), `⌘⇧T`(번역), `⌘⇧H`(자막 보이기), `⌘⇧R`(녹취록), `⌘⇧K`(자막 지우기), `⌘⇧S`/`⌘⇧D`(언어 전환), `⌘⇧E`(영역 편집) — 설정에서 실시간 키 녹화로 변경 가능
  - `[앱 언어]`: macOS 시스템 언어 자동 감지 + `한국어` / `日本語` / `English` 즉시 전환

## 요구 사항

- **macOS 14.2+** (Apple Silicon, Metal GPU 및 CoreAudio Process Tap 지원)
- **Rust** (Edition 2024 지원 stable toolchain), **CMake**, **Xcode Command Line Tools**
- **Whisper GGML 모델** (`~/local_llm/models/whisper/`):
  - 예: `ggml-large-v3-turbo-q5_0.bin`, `ggml-distil-large-v3.bin`
- **로컬 MLX 번역 환경**:
  - `mlx-lm`이 설치된 Python 환경 (`SCRIPTER_MLX_PYTHON` 또는 `~/ltx-2-mlx-venv/bin/python`)
  - 로컬 MLX 모델 (예: `mlx-community/gemma-3-12b-it-4bit` 또는 `~/local_llm/models/`)
- **Parakeet-TDT-0.6B-v2 (선택 · 영어 고속 STT)**:
  - `parakeet-mlx`가 설치된 Python 환경 (`SCRIPTER_PARAKEET_DIR/parakeet-venv/bin/python` 또는 `~/rea-handson/scripter/parakeet-venv/bin/python`)

## 설치 및 빌드 방법

### 1. 저장소 클론 및 `.app` 번들 빌드

```bash
git clone https://github.com/kneeprayer/Scripter-App.git
cd Scripter-App
./build-app.sh
```

빌드가 완료되면 현재 폴더에 서명된 `Scripter.app`이 생성됩니다.

### 2. 실행 및 응용 프로그램 폴더 설치

```bash
# 바로 실행
open ./Scripter.app

# (선택) 설치 파일(dist/Scripter-<버전>.pkg)을 만들어 /Applications 에 설치
./build-installer.sh
open dist/Scripter-*.pkg
```

### 3. 테스트 실행

```bash
cargo test
```

## 권한 및 설정 저장 위치

- **권한**: 첫 실행 시 macOS **마이크** 및 **화면 및 시스템 오디오 녹음** 권한을 허용해 주세요.
- **설정 파일**: `~/Library/Application Support/Scripter/prefs.json`
- **자동 시작 설정**: `~/Library/LaunchAgents/local.scripter.desktop.plist`
