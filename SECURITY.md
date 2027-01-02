# Security Policy

## Local-First Privacy Design

`drama-sub` processes all audio, speech recognition, and translation **locally on your Windows PC**:

- Audio is captured from your selected browser process tree via Windows **WASAPI Process Loopback** and is never written to disk or uploaded.
- `llama-server.exe` binds strictly to `127.0.0.1` on an ephemeral local port with `--no-webui` and runs inside a Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) so it always terminates cleanly with the app.
- Outbound network access is used **only** during first-run bootstrap (or `--bootstrap`) to download official upstream model weights and `llama.cpp` Windows Vulkan releases over HTTPS.
- Logs are stored locally at `drama-sub.log` next to the executable (falling back to `%LOCALAPPDATA%\drama-sub\drama-sub.log` if that folder is not writable) and may contain recognized dialogue/translated lines for debugging — review logs before attaching them to public issues.

## Reporting a Vulnerability

If you discover a security issue (e.g., command/argument injection, unsafe Win32/FFI handling, supply-chain/download integrity issue, or local server exposure), please **do not** open a public issue with exploit details.

Instead, report it privately via **GitHub Security Advisories** (`Security → Report a vulnerability`) on the repository, including:

1. Affected commit or version
2. Steps to reproduce or proof of concept
3. Potential impact and suggested fix (if any)

Thank you for helping keep the project safe.
