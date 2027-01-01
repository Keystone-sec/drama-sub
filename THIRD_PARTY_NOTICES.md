# Third-Party Notices

This repository contains original Rust source code licensed under the [MIT License](LICENSE). Third-party models, native binaries, and libraries used or downloaded by this project are governed by their own respective licenses listed below.

## Models & Native Runtime (Downloaded on First Run)

The clean standalone `drama-sub.exe` binary does **not** bundle any third-party model weights, `llama.cpp` binaries, or proprietary Microsoft runtime DLLs. When run without local assets, it downloads the required open-weights models and runtime directly from their official upstream sources into an `assets\` folder next to `drama-sub.exe`.

| Component | Official Source | License | Key Terms |
|---|---|---|---|
| **PLaMo 3 Translate 0.8B GGUF** | [`pfnet/plamo-3-translate-0.8b-GGUF`](https://huggingface.co/pfnet/plamo-3-translate-0.8b-GGUF) | **PLaMo Community License** ([English](https://plamo.preferredai.jp/info/plamo-community-license-en)) | Free for personal, academic, and non-commercial use. Commercial use is free when annual revenue/sales ≤ **1 billion JPY** (requires free registration with Preferred Networks). Larger commercial entities require a separate license. Requires **"Built with PLaMo"** attribution. If redistributing weights directly, include a copy of the PLaMo Community License. |
| **TinyASR (`ja.tzf`)** | [`TelegramMessenger/TinyASR`](https://huggingface.co/TelegramMessenger/TinyASR) | **Apache License 2.0** | Permissive; retain copyright and license notices. |
| **Silero VAD (`silero_vad.onnx`)** | [`snakers4/silero-vad`](https://github.com/snakers4/silero-vad) | **MIT License** | Permissive; retain copyright and license notice. |
| **`llama.cpp` (`llama-server.exe` + DLLs)** | [`ggml-org/llama.cpp`](https://github.com/ggml-org/llama.cpp/releases) | **MIT License** | Permissive; retain copyright and license notice. |
| **Microsoft Visual C++ Redistributable (x64)** | [Microsoft official installer](https://aka.ms/vs/17/release/vc_redist.x64.exe) | **Microsoft Software License Terms** | Proprietary; **not** committed to Git and **not** bundled in the clean bootstrap binary. Users install it separately only if `msvcp140.dll` / `vcruntime140.dll` / `vcruntime140_1.dll` are not already present in `System32`. |

## Rust Crates

All Rust dependencies used in this workspace are permissively licensed (`MIT` or `Apache-2.0`):

- **`tinyasr`** (`https://github.com/dkaraush/tinyasr`) — Apache-2.0
- **`zhconv`** (`default-features = false, features = ["compress", "opencc-hant"]`) — core code `MIT OR Apache-2.0`, OpenCC conversion tables `Apache-2.0` *(the default GPL-2.0-or-later MediaWiki tables are intentionally disabled)*
- **`windows` / `windows-core`** — MIT OR Apache-2.0
- **`anyhow`** — MIT OR Apache-2.0
- **`serde` / `serde_json`** — MIT OR Apache-2.0
- **`sha2`** — MIT OR Apache-2.0
- **`tar`** — MIT OR Apache-2.0

## Optional Local Offline Bundle (`packer`)

If you use the optional `packer` crate to bundle assets and local Visual Studio CRT DLLs into a single offline `.exe` for personal use, note that you are then redistributing the PLaMo model weights, `llama.cpp`, and unmodified Microsoft Visual C++ runtime DLLs under their respective terms above.
