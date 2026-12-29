# Scripter App (macOS Native Desktop)

[English](README.md) | [한국어](README-kr.md) | **日本語**

**100% 純粋な Rust + macOS ネイティブ AppKit（`objc2-app-kit`）**で構築された、超軽量のリアルタイム音声認識・翻訳字幕フローティングアプリです。
WebView／Electron／Tauri および外部 HTTP 推論サーバーを一切使わず、**Apple Silicon Metal GPU 内蔵 Whisper（`whisper-rs`）**・**Parakeet-TDT-0.6B-v2（MLX）**・**ローカル MLX 翻訳**・**CoreAudio Process Tap ループバック**をネイティブ実行します。

## 主な機能

- **Dock 非表示のメニューバー常駐アプリ（`LSUIElement`）**
  - メニューバーのクラシック `CC` アイコンで4状態（待機／ライブ／字幕非表示・待機／字幕非表示・ライブ）を表示し、macOS ダーク／ライトモードに自動追従
  - macOS ネイティブすりガラス（`NSVisualEffectView`）のポップオーバーメニュー：同一行でチェックボックスのクリック切替とホバーサブメニュー表示を両立
  - アプリ起動時に音声認識を自動開始、**ログイン時に自動起動**（`LaunchAgents`）対応
- **透明フローティングモード（全画面オーバーレイ）**
  - 常に手前に表示（Always on Top）、クリック透過（Click-Through）、すべての macOS デスクトップ（Spaces）に自動追従
  - マルチディスプレイ環境での表示モニター選択に対応
  - 通常ウィンドウモード時はデフォルト `1650×1020`、画面のどこをドラッグしても移動可能
- **PC 再生音ループバックを標準搭載（macOS 14.2+）**
  - 仮想オーディオドライバ不要で Web 会議や動画配信の音声をリアルタイム取得（`PC再生音 (ループバック)` デフォルト／`PC再生音 + マイク`／`マイクのみ`）
  - システム音声全体、個別の出力デバイス別ループバック、仮想／ハードウェア入力デバイスを選択可能
- **直接呼び出しローカル AI パイプライン（HTTP 経由なし）**
  - **音声認識**：内蔵 Metal GPU `Whisper (large-v3-turbo-q5_0 / distil-large-v3)` + 英語選択時は自動で `Parakeet-TDT-0.6B-v2 (MLX)` を実行
  - **リアルタイム翻訳**：ローカル MLX モデル（デフォルト `gemma-3-12b-it-4bit`、設定で変更可能）を直接呼び出し、自動翻訳方向切替（`韓→日`、`日・英→韓`）に対応
- **デザイン・字幕エリア・文字起こし・ショートカット・多言語 UI**
  - `[デザイン]` 統合設定：背景色（`NSColorWell` + プリセット）、フローティング／字幕ボックス不透明度（デフォルト 0% / 20%）、原文・翻訳それぞれのフォント／サイズ／色、**個別の最大行数（1〜6行、デフォルト 2行・超過時に自動リセット）**
  - `[字幕エリア]`：5種類の配置プリセット（下／上／中央／左／右）および画面上でのドラッグ・8方向リサイズ直接編集（`⌘⇧E`）
  - `[文字起こし]`：タイムスタンプ付き Markdown（`.md`）自動保存、翻訳併記オプション、ネイティブ `NSOpenPanel` 保存フォルダ選択（デフォルト `~/Downloads`）
  - `[グローバルショートカット]`：`⌘⇧L`（音声認識）、`⌘⇧T`（翻訳）、`⌘⇧H`（字幕表示）、`⌘⇧R`（文字起こし）、`⌘⇧K`（字幕消去）、`⌘⇧S`/`⌘⇧D`（言語切替）、`⌘⇧E`（エリア編集）— 設定画面でリアルタイムにキー変更可能
  - `[アプリ言語]`：macOS システム言語を自動検出し、`한국어` / `日本語` / `English` を即時切替

## 動作要件

- **macOS 14.2+**（Metal GPU および CoreAudio Process Tap 対応の Apple Silicon）
- **Rust**（Edition 2024 対応 stable ツールチェーン）、**CMake**、**Xcode Command Line Tools**
- **Whisper GGML モデル**（`~/local_llm/models/whisper/`）：
  - 例：`ggml-large-v3-turbo-q5_0.bin`、`ggml-distil-large-v3.bin`
- **ローカル MLX 翻訳環境**：
  - `mlx-lm` 導入済みの Python 環境（`SCRIPTER_MLX_PYTHON` または `~/ltx-2-mlx-venv/bin/python`）
  - ローカル MLX モデル（例：`mlx-community/gemma-3-12b-it-4bit` または `~/local_llm/models/`）
- **Parakeet-TDT-0.6B-v2**（任意・英語高速 STT）：
  - `parakeet-mlx` 導入済みの Python 環境（`SCRIPTER_PARAKEET_DIR/parakeet-venv/bin/python` または `~/rea-handson/scripter/parakeet-venv/bin/python`）

## インストールとビルド方法

### 1. クローンと `.app` バンドルのビルド

```bash
git clone https://github.com/kneeprayer/Scripter-App.git
cd Scripter-App
./build-app.sh
```

ビルドが完了すると、カレントディレクトリに署名済みの `Scripter.app` が生成されます。

### 2. 起動および `/Applications` への配置

```bash
# そのまま起動
open ./Scripter.app

# （任意）インストーラ（dist/Scripter-<バージョン>.pkg）を作成して /Applications へ導入
./build-installer.sh
open dist/Scripter-*.pkg
```

### 3. ユニットテストの実行

```bash
cargo test
```

## 権限と設定ファイルの場所

- **権限**：初回起動時に macOS から **マイク** および **画面収録とシステムオーディオ録音** の許可が求められたら許可してください。
- **設定ファイル**：`~/Library/Application Support/Scripter/prefs.json`
- **ログイン時自動起動**：`~/Library/LaunchAgents/local.scripter.desktop.plist`
