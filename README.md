# drama-sub

A lightweight Windows 11 desktop application written in Rust that captures Japanese dialogue from a selected browser tab/process via **WASAPI Process Loopback**, transcribes it locally with **TinyASR**, translates it locally to Traditional Chinese with **PLaMo 3 Translate 0.8B** (`llama.cpp` Vulkan GPU / CPU fallback), and displays **Traditional Chinese subtitles** in a floating, movable, resizable Direct2D overlay.

> **Built with PLaMo** — Local Japanese → Traditional Chinese translation is powered by [PLaMo 3 Translate 0.8B GGUF](https://huggingface.co/pfnet/plamo-3-translate-0.8b-GGUF) by Preferred Networks, Inc. under the [PLaMo Community License](https://plamo.preferredai.jp/info/plamo-community-license-en).
>
> **macOS (Apple Silicon) version**: See [Keystone-sec/drama-sub-mac](https://github.com/Keystone-sec/drama-sub-mac) (Core Audio Process Tap + TinyASR + PLaMo 3 Translate 0.8B).

---

## Background & Engineering Refinements

This is my **first public demo project**. While AI tools helped accelerate initial scaffolding, getting a live Japanese-to-Traditional-Chinese subtitle overlay to run smoothly and reliably on my **8-year-old laptop** took significant hands-on testing, debugging, and iterative design:

- **Model & Hardware Right-Sizing**: Started with PLaMo 3 Translate 2B, benchmarked a smaller two-hop offline ONNX NMT pipeline (`ja → en → zh`, ultimately dropped because English-pivot translation degraded conversational Japanese quality), and settled on **PLaMo 3 Translate 0.8B Q4_K_M** with a 3-tier Vulkan backend (**discrete GPU → integrated GPU with shader warm-up → CPU fallback**) so older laptops can offload translation from CPU cores safely.
- **Fixing Long-Monologue Stalls**: Discovered that the default streaming session buffered continuous Japanese speech for too long without committing, so I replaced it with an independent **Silero VAD short-window segmenter** (352 ms pause cuts and 5.6 s lowest-energy dip cuts that preserve trailing speech seamlessly for the next segment).
- **Calming Subtitle Flicker for Real Viewing**: Early live partials jumped too frequently while watching dialogue. I dropped volatile greedy `tail` tokens in favor of full-context `open` hypotheses, added trailing-ellipsis stripping, tuned clause-aware partial throttling (`1.2 s` onset, `1.5 s` steady cadence, `0.9 s` at Japanese clause punctuation, max 2 partials per segment), introduced a `1.2 s` reading grace period after each final line, and deduplicated punctuation-only `partial → final` updates so the model is not needlessly re-run.
- **Native Windows Stability & Diagnostics**: Hardened WASAPI Process Loopback capture (automatic PCM conversion and silence synthesis on pause), multi-monitor DPI-aware overlay placement, deferred Win32 tray/menu actions to eliminate `RefCell` re-entrancy crashes, panic logging, and a Windows Job Object so `llama-server.exe` always shuts down cleanly with the app.
- **Licensing Hygiene & User-Friendly Packaging**: Audited every model and crate license (replacing `zhconv`'s default `GPL-2.0-or-later` MediaWiki tables with `Apache-2.0` OpenCC tables), stripped local build paths from the distributed executable with `--remap-path-prefix` and `/PDBALTPATH`, and kept first-run downloaded `assets\` and `drama-sub.log` right next to the `.exe` for easy inspection and portability.

---

## Features

- **Per-Browser Audio Capture (WASAPI Process Loopback)**: Targets `chrome.exe`, `msedge.exe`, `firefox.exe`, or `brave.exe` process trees directly (48 kHz → 16 kHz mono resampling with silence synthesis on pause).
- **Calm Hybrid Streaming Japanese ASR**: Combines an independent **Silero VAD** short-window segmenter (352 ms pause cut, 5.6 s energy-dip cut preserving tail speech) with live `tinyasr::Session` full-context partial updates, clause-aware throttling, and trailing-ellipsis stripping to minimize flicker.
- **Local Translation (`llama-server.exe`)**:
  - Automatically prefers an NVIDIA Vulkan GPU (avoiding AMD iGPUs on hybrid laptops) and falls back cleanly to CPU when no discrete NVIDIA GPU is present.
  - Translates in-progress partials with 0 history for low latency; keeps compact rolling history on final sentences; reuses displayed partials when the final line differs only by punctuation; enforces Traditional Chinese output via `zhconv` (OpenCC `Apache-2.0` tables).
  - Managed inside a Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) so `llama-server.exe` always exits cleanly with the app.
- **Native Win32 + Direct2D Overlay**: Borderless layered topmost rounded window, drag anywhere to move, edge/corner resize, click-through lock mode, hover toolbar, adjustable font size / background opacity / auto-fade, and system tray menu.
- **Static CRT Host Binary**: Compiled with `+crt-static` — `drama-sub.exe` itself has zero external VC++ DLL dependencies.

---

## Distribution & Licensing Arrangement

This repository keeps all third-party model weights, `llama.cpp` binaries, and Microsoft DLLs out of Git (tracking only the clean ~3.6 MB `dist/drama-sub-bootstrap.exe`), and provides **three ways** to obtain or run the binary:

### 1. Clean Standalone Bootstrap Binary (~3.6 MB — Recommended for GitHub Releases)

Built directly from this repository's permissive (`MIT` / `Apache-2.0`) Rust code:

```powershell
cargo build --release -p drama-sub
```

- **Zero bundled third-party weights or proprietary DLLs** — legally clean to share as a portfolio project.
- **Automatic first-run setup**: when launched without complete local `./assets` or an embedded bundle, `drama-sub.exe` automatically downloads the required components directly from their official upstream releases into an `assets\` folder next to `drama-sub.exe` (`./assets/models/` and `./assets/llama/`):
  - `ja.tzf` & `silero_vad.onnx` from [Hugging Face — TelegramMessenger/TinyASR](https://huggingface.co/TelegramMessenger/TinyASR)
  - `plamo-3-translate-0.8b-Q4_K_M.gguf` (~547 MB) from [Hugging Face — pfnet/plamo-3-translate-0.8b-GGUF](https://huggingface.co/pfnet/plamo-3-translate-0.8b-GGUF)
  - Latest `llama-b*-bin-win-vulkan-x64.zip` from [GitHub — ggml-org/llama.cpp](https://github.com/ggml-org/llama.cpp/releases)
- Downloads support resume (`curl.exe -C -`) and show live progress in the overlay/tray status; subsequent launches reuse the local `assets\` folder instantly. Place `drama-sub.exe` in a writable folder (not `Program Files`).
- **Prerequisite for `llama-server.exe`**: Windows 11 with [Microsoft Visual C++ Redistributable (x64)](https://aka.ms/vs/17/release/vc_redist.x64.exe) installed (already present on most PCs; the app detects missing DLLs and prints the official link).

### 2. Optional Local Offline Single-EXE Bundle (`packer`, ~0.64 GiB)

For personal offline portability on a completely clean PC (no internet, no VC++ Redistributable):

```powershell
powershell -ExecutionPolicy Bypass -File scripts/fetch_assets.ps1
cargo build --release --workspace
target\release\packer.exe
```

This appends `./assets` (including locally copied Visual Studio CRT DLLs) to `dist\drama-sub.exe` as a SHA-256-verified tar overlay. If you redistribute a packed binary, you must comply with the PLaMo Community License (include a copy of the license and `"Built with PLaMo"` attribution) and Microsoft's Visual C++ redistributable terms.

### 3. Direct Download (GitHub Releases / `dist/`)

If you want to try the app without installing Rust or building from source, download the clean standalone bootstrap binary from [GitHub Releases](https://github.com/Keystone-sec/drama-sub/releases/latest) or directly from [`dist/drama-sub-bootstrap.exe`](dist/drama-sub-bootstrap.exe) (~3.6 MB, compiled purely from this repository's `MIT` / `Apache-2.0` Rust code with **zero** bundled third-party weights or Microsoft DLLs):

1. Download `drama-sub-bootstrap.exe` from [GitHub Releases](https://github.com/Keystone-sec/drama-sub/releases/latest) (or [`dist/drama-sub-bootstrap.exe`](dist/drama-sub-bootstrap.exe)).
2. Place it in any writable folder (for example, `C:\Tools\drama-sub\`, not `Program Files`).
3. Run it — on first launch it automatically downloads the official models and `llama.cpp` Vulkan runtime into `assets\` next to the executable, and writes logs to `drama-sub.log` in the same folder. *(Install [Microsoft Visual C++ Redistributable (x64)](https://aka.ms/vs/17/release/vc_redist.x64.exe) only if not already present on your PC.)*

---

## Architecture

```text
Browser Process Tree (chrome / msedge / firefox / brave)
  └─ WASAPI Process Loopback (audio_wasapi.rs) ── 16 kHz mono f32 PCM
       └─ Silero VAD + VadSegmenter + live tinyasr::Session (asr_tinyasr.rs)
            └─ Prioritized SubtitleQueue (Finals FIFO + single overwriting Partial)
                 └─ PLaMo 3 Translate 0.8B via llama-server.exe (translator_plamo.rs)
                      └─ OpenCC zhconv (Apache-2.0) Traditional Chinese
                           └─ Win32 Direct2D Layered Topmost Overlay (ui_overlay.rs)
```

---

## GPU Acceleration & Fallback Logic

`drama-sub` automatically selects the best available backend using a **3-tier priority order** (see [`translator_plamo.rs`](drama-sub/src/translator_plamo.rs)):

1. On startup, it runs `llama-server.exe --list-devices` and filters out software Vulkan rasterizers (`llvmpipe`, `SwiftShader`, `Microsoft Basic Render Driver`).
2. **Tier 1 — Discrete GPU (Vulkan)**: Prefers **NVIDIA** (`NVIDIA` / `RTX` / `GeForce` / `GTX` / `Quadro`), then other discrete GPUs (`Radeon RX` / `Radeon Pro` / `Arc A/B/Pro`). Runs `-dev Vulkan<N> -ngl 99 -c 2048` with **2 turns** of rolling history on finalized sentences so hybrid laptops never accidentally pick the integrated GPU.
3. **Tier 2 — Integrated GPU (Vulkan)**: If no discrete GPU is found, uses the first hardware integrated GPU (e.g., AMD Radeon Vega / Intel Iris Xe / Intel UHD) with `-dev Vulkan<N> -ngl 99 -c 1024` and **1 turn** of history. During startup it runs a silent **1-token warm-up** to trigger one-time Vulkan shader compilation before playback begins — leaving CPU cores free for TinyASR and making history turns significantly faster than CPU-only.
4. **Tier 3 — CPU Fallback**: If no hardware Vulkan GPU exists, if the iGPU fails startup/warm-up (e.g., older driver issues), or when `--cpu` is passed explicitly, it automatically falls back to **CPU** (`-ngl 0 -c 1024 -t 2..4` with **1 turn** of history on finalized sentences; **0** history on streaming partials).

---

## Expected Subtitle Latency

End-to-end delay depends on the active backend tier and whether a sentence is short or continuous (integrated GPU figures measured on an AMD Ryzen 5 PRO 3500U / Vega 8 laptop after startup warm-up):

| Utterance Type | Discrete NVIDIA GPU (e.g., RTX 3050 Laptop) | Integrated GPU (e.g., AMD Vega 8, Vulkan) | CPU-Only Fallback (e.g., 4-core Ryzen 5 3500U) |
|---|---|---|---|
| **Short lines (≤ 1.5 s)** *(~350 ms pause cut + ASR + translate)* | **~0.7 – 1.2 s** after pause | **~1.0 – 1.7 s** after pause *(~0.5 s translate, CPU free for ASR)* | **~1.8 – 3.5 s** after pause *(prompt eval spikes up to ~3 s with history)* |
| **Longer / continuous speech (2 – 5.6 s)** *(first calm partial)* | **~1.5 – 2.2 s** after speech starts | **~1.8 – 2.5 s** after speech starts *(updates up to 2× before final)* | **~2.3 – 3.0 s** after speech starts *(partials use 0 history)* |

Latency is intentionally balanced against readability: the app waits for at least **1.2 s** of speech and **8 characters** before showing a partial, caps partials at **2 per segment**, and enforces a **1.2 s reading grace period** after each final line so subtitles stay calm instead of flickering.

---

## Limitations & Accuracy

Live local translation has natural trade-offs compared with offline human-edited subtitles or large cloud LLMs:

- **Japanese word order & late negation**: Because Japanese verbs and negations (`〜ない` / `〜ません`) typically arrive at the end of a sentence, a mid-sentence partial translation may shift wording or reverse meaning once the speaker finishes.
- **Compact 0.8B model & short context**: PLaMo 3 Translate 0.8B (`Q4_K_M`) only sees **1–2** prior finalized turns (**0** on partials). Omitted Japanese subjects/pronouns, character names, slang, puns, idioms, and domain-specific terms can be mistranslated or lose consistency across scenes.
- **ASR sensitivity to drama audio**: Loud background music, sound effects, whispering, shouting, fast overlapping dialogue, regional dialects, and Japanese homophones can cause TinyASR transcription mistakes that propagate directly into the Chinese subtitle.
- **Forced 5.6 s cuts on non-stop speech**: When a speaker talks continuously without a ~350 ms pause (or over heavy BGM), the segmenter cuts at the lowest-energy dip within 5.6 s, which can occasionally split a clause awkwardly across two lines.
- **No speaker diarization**: Captures a single mixed browser audio stream and does not distinguish who is speaking when multiple voices overlap.
- **Queue shedding on slower CPUs**: Under CPU-only fallback during rapid back-to-back dialogue, the translator queue intentionally drops stale queued finals (cap = 2) to stay caught up with live playback rather than falling progressively behind.

---

## Requirements & Build

- **OS**: Windows 11 (x64)
- **Build tools**: Rust toolchain (`x86_64-pc-windows-msvc`), Git, Visual Studio 2022 Build Tools (Desktop development with C++)
- **Runtime (recommended)**: NVIDIA GPU with Vulkan support (4 GB+ VRAM recommended for RTX laptops; CPU fallback works automatically without a discrete GPU)

```powershell
# Run unit tests
cargo test --workspace

# Build clean standalone bootstrap binary (~3.6 MB)
cargo build --release -p drama-sub

# Pre-download official runtime models into ./assets/ next to the exe
target\release\drama-sub.exe --bootstrap
```

### Useful CLI Flags

| Flag | Description |
|---|---|
| `--bootstrap` | Download models and `llama.cpp` Vulkan from official sources into `assets\` next to the exe |
| `--dev-assets <dir>` | Load models and `llama-server.exe` from a custom local directory |
| `--list-browsers` | List detected browser root processes |
| `--self-test` | Verify model loading, TinyASR VAD + Session, and WASAPI activation |
| `--test-translate` | Start `llama-server.exe` and run a partial + 3-turn translation benchmark |
| `--cpu` | Force CPU-only translation (skip discrete/integrated Vulkan GPUs) |
| `--verify-bundle` | Verify SHA-256 footer on a `packer`-built single-EXE bundle |
| `--no-translator` | Run capture + ASR without starting the translator |
| `--demo-subtitle <text>` | Display a sample subtitle string immediately on launch |

---

## Controls & Tray Menu

- **Move**: Drag anywhere on the subtitle box.
- **Resize**: Drag any edge or bottom-right corner grip.
- **Hover toolbar**: `Browser` selector, `A-` / `A+` font size, `BG` opacity cycle, `Lock` (click-through mode), `X` close.
- **System tray**: Switch/pause target browser, font size, background opacity, fade-out timeout, click-through lock, reset position, view log (`drama-sub.log` next to the exe), attribution (`Built with PLaMo`), and Exit.

---

## Uninstallation

`drama-sub` writes **no Windows Registry entries** and installs **no background services**:

1. Exit the app via the system tray (**Exit**), which also terminates `llama-server.exe`.
2. Delete the folder containing `drama-sub-bootstrap.exe` (or `drama-sub.exe`), `assets\`, and `drama-sub.log`.
3. *(Optional)* If you used a `packer`-built offline bundle or ran the app from a non-writable directory (fallback log), also delete `%LOCALAPPDATA%\drama-sub\`.
4. *(Optional)* If you installed Microsoft Visual C++ Redistributable (x64) solely for this app, you can remove it in **Windows Settings → Apps → Installed Apps** (note that other Windows applications may also depend on it).

---

## Security

See [SECURITY.md](SECURITY.md) for the local-first privacy design and vulnerability reporting policy.

---

## License

- Original Rust code in this repository: [MIT License](LICENSE)
- Third-party models, runtimes, and crates (including `zhconv` configured with **Apache-2.0** OpenCC tables only — no GPL MediaWiki tables): see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)
- **Built with PLaMo**: [PLaMo Community License](https://plamo.preferredai.jp/info/plamo-community-license-en)
