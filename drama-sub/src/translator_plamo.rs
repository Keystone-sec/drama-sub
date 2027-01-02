use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use zhconv::{Variant, zhconv};

use crate::assets::AssetPaths;
use crate::logging::{log_error, log_info};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const SYSTEM_PROMPT: &str = "[plamo-translate]\nsource_lang=ja\ntarget_lang=zh-hant";
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_STDERR_LINES: usize = 40;

struct JobObject(HANDLE);

unsafe impl Send for JobObject {}

impl JobObject {
    fn new_kill_on_close() -> Result<Self> {
        unsafe {
            let handle = CreateJobObjectW(None, None).context("CreateJobObjectW failed")?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if let Err(err) = ok {
                let _ = CloseHandle(handle);
                return Err(err).context("SetInformationJobObject failed");
            }
            Ok(Self(handle))
        }
    }

    fn assign_child(&self, child: &Child) -> Result<()> {
        let proc_handle = HANDLE(child.as_raw_handle());
        unsafe {
            AssignProcessToJobObject(self.0, proc_handle)
                .context("AssignProcessToJobObject failed")
        }
    }
}

impl Drop for JobObject {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceTier {
    DiscreteGpu,
    IntegratedGpu,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedVulkanDevice {
    pub id: String,
    pub description: String,
    pub tier: DeviceTier,
}

fn is_software_vulkan_device(lower_desc: &str) -> bool {
    lower_desc.contains("llvmpipe")
        || lower_desc.contains("swiftshader")
        || lower_desc.contains("microsoft basic")
        || lower_desc.contains("warp")
        || lower_desc.contains("cpu")
}

fn is_nvidia_discrete_device(lower_desc: &str) -> bool {
    lower_desc.contains("nvidia")
        || lower_desc.contains("rtx")
        || lower_desc.contains("geforce")
        || lower_desc.contains("gtx")
        || lower_desc.contains("quadro")
}

fn is_other_discrete_device(lower_desc: &str) -> bool {
    lower_desc.contains("radeon rx")
        || lower_desc.contains("radeon pro")
        || lower_desc.contains("arc a")
        || lower_desc.contains("arc b")
        || lower_desc.contains("arc pro")
}

/// Parse `llama-server.exe --list-devices` output and pick the best hardware Vulkan device:
/// 1. NVIDIA discrete GPU (`DiscreteGpu`)
/// 2. Other discrete GPU such as AMD Radeon RX / Intel Arc (`DiscreteGpu`)
/// 3. Integrated hardware GPU (`IntegratedGpu`, excluding software rasterizers)
/// Returns `None` for CPU fallback.
pub fn pick_vulkan_device(list_output: &str) -> Option<PickedVulkanDevice> {
    let mut best_nvidia: Option<PickedVulkanDevice> = None;
    let mut best_other_discrete: Option<PickedVulkanDevice> = None;
    let mut best_igpu: Option<PickedVulkanDevice> = None;

    for raw_line in list_output.lines() {
        let line = raw_line.trim();
        let Some((dev_id, desc)) = line.split_once(':') else {
            continue;
        };
        let dev_id = dev_id.trim();
        let desc = desc.trim();
        if !dev_id.starts_with("Vulkan") {
            continue;
        }
        let suffix = &dev_id["Vulkan".len()..];
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let lower = desc.to_ascii_lowercase();
        if is_software_vulkan_device(&lower) {
            continue;
        }

        if is_nvidia_discrete_device(&lower) {
            if best_nvidia.is_none() {
                best_nvidia = Some(PickedVulkanDevice {
                    id: dev_id.to_string(),
                    description: desc.to_string(),
                    tier: DeviceTier::DiscreteGpu,
                });
            }
        } else if is_other_discrete_device(&lower) {
            if best_other_discrete.is_none() {
                best_other_discrete = Some(PickedVulkanDevice {
                    id: dev_id.to_string(),
                    description: desc.to_string(),
                    tier: DeviceTier::DiscreteGpu,
                });
            }
        } else if best_igpu.is_none() {
            best_igpu = Some(PickedVulkanDevice {
                id: dev_id.to_string(),
                description: desc.to_string(),
                tier: DeviceTier::IntegratedGpu,
            });
        }
    }

    best_nvidia.or(best_other_discrete).or(best_igpu)
}

/// Strip stray `<|plamo:...>` control tokens, normalize whitespace, and enforce Traditional Chinese.
pub fn clean_plamo_output(raw: &str) -> String {
    let mut stripped = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("<|plamo:") {
        stripped.push_str(&rest[..start]);
        let after = &rest[start..];
        if let Some(end_rel) = after.find("|>") {
            rest = &after[end_rel + 2..];
        } else if let Some(end_rel) = after.find('>') {
            rest = &after[end_rel + 1..];
        } else {
            rest = "";
        }
    }
    stripped.push_str(rest);

    let normalized = stripped
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    zhconv(trimmed, Variant::ZhHant)
}

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    messages: Vec<ChatMessage<'a>>,
    temperature: f32,
    max_tokens: u32,
    cache_prompt: bool,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn decode_chunked(body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len());
    let mut pos = 0usize;
    loop {
        let Some(crlf_rel) = body[pos..].windows(2).position(|w| w == b"\r\n") else {
            bail!("Malformed chunked HTTP response: missing chunk size terminator");
        };
        let size_line = std::str::from_utf8(&body[pos..pos + crlf_rel])
            .context("Invalid UTF-8 in chunk size")?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16)
            .with_context(|| format!("Invalid chunk size '{size_hex}'"))?;
        pos += crlf_rel + 2;
        if chunk_len == 0 {
            break;
        }
        if pos + chunk_len > body.len() {
            bail!("Truncated chunked HTTP response body");
        }
        out.extend_from_slice(&body[pos..pos + chunk_len]);
        pos += chunk_len;
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

fn read_http_response(stream: &mut TcpStream) -> Result<(u16, String)> {
    let mut raw = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut header_end = None;
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut status_code: u16 = 0;

    loop {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = find_header_end(&raw)
                {
                    header_end = Some(pos);
                    let hdr = String::from_utf8_lossy(&raw[..pos]);
                    let mut lines = hdr.lines();
                    if let Some(status_line) = lines.next() {
                        status_code = status_line
                            .split_whitespace()
                            .nth(1)
                            .and_then(|s| s.parse::<u16>().ok())
                            .unwrap_or(0);
                    }
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let key = k.trim().to_ascii_lowercase();
                            let val = v.trim();
                            if key == "content-length" {
                                content_length = val.parse::<usize>().ok();
                            } else if key == "transfer-encoding"
                                && val.to_ascii_lowercase().contains("chunked")
                            {
                                is_chunked = true;
                            }
                        }
                    }
                }
                if let Some(h_end) = header_end {
                    let body_start = h_end + 4;
                    if let Some(cl) = content_length
                        && raw.len() >= body_start + cl
                    {
                        break;
                    }
                    if is_chunked && raw[body_start..].ends_with(b"0\r\n\r\n") {
                        break;
                    }
                }
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Err(err).context("HTTP read timed out");
            }
            Err(err) => return Err(err).context("HTTP read failed"),
        }
    }

    let h_end = header_end.context("Empty or invalid HTTP response from llama-server")?;
    let body_slice = &raw[h_end + 4..];
    let body_bytes = if is_chunked {
        decode_chunked(body_slice)?
    } else if let Some(cl) = content_length {
        body_slice[..body_slice.len().min(cl)].to_vec()
    } else {
        body_slice.to_vec()
    };
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    Ok((status_code, body))
}

fn http_get(port: u16, path: &str) -> Result<(u16, String)> {
    let mut stream = TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(500),
    )?;
    stream.set_read_timeout(Some(HTTP_TIMEOUT))?;
    stream.set_write_timeout(Some(HTTP_TIMEOUT))?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;
    read_http_response(&mut stream)
}

fn http_post_json(port: u16, path: &str, json_body: &str) -> Result<(u16, String)> {
    let mut stream = TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(2),
    )?;
    stream.set_read_timeout(Some(HTTP_TIMEOUT))?;
    stream.set_write_timeout(Some(HTTP_TIMEOUT))?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
        json_body.len()
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;
    read_http_response(&mut stream)
}

fn spawn_stderr_drain(
    stderr: std::process::ChildStderr,
    buf: Arc<Mutex<VecDeque<String>>>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        use std::io::BufRead;
        let reader = std::io::BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim().to_string();
            if trimmed.is_empty() {
                continue;
            }
            let mut guard = buf.lock().unwrap();
            if guard.len() >= MAX_STDERR_LINES {
                guard.pop_front();
            }
            guard.push_back(trimmed);
        }
    })
}

fn format_recent_stderr(buf: &Arc<Mutex<VecDeque<String>>>) -> String {
    let guard = buf.lock().unwrap();
    if guard.is_empty() {
        return "(no stderr output)".to_string();
    }
    guard.iter().cloned().collect::<Vec<_>>().join(" | ")
}

fn pick_free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("Failed to bind ephemeral port")?;
    Ok(listener.local_addr()?.port())
}

pub struct PlamoTranslator {
    port: u16,
    backend: String,
    child: Option<Child>,
    _job: JobObject,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    stderr_thread: Option<JoinHandle<()>>,
    history: VecDeque<(String, String)>,
    max_history_turns: usize,
}

const REQUIRED_VCPP_DLLS: &[&str] = &["msvcp140.dll", "vcruntime140.dll", "vcruntime140_1.dll"];
const VCPP_REDIST_URL: &str = "https://aka.ms/vs/17/release/vc_redist.x64.exe";

/// Ensure Microsoft Visual C++ 2015-2022 x64 runtime DLLs are available either app-local
/// next to `llama-server.exe` or in Windows System32.
pub fn check_vcpp_runtime_available(llama_dir: &Path) -> Result<()> {
    let sys32 = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32");
    let mut missing = Vec::new();
    for dll in REQUIRED_VCPP_DLLS {
        if !llama_dir.join(dll).is_file() && !sys32.join(dll).is_file() {
            missing.push(*dll);
        }
    }
    if !missing.is_empty() {
        bail!(
            "Missing Visual C++ x64 Runtime DLL(s): {}. Install Microsoft Visual C++ Redistributable (x64) from {}",
            missing.join(", "),
            VCPP_REDIST_URL
        );
    }
    Ok(())
}

impl PlamoTranslator {
    pub fn start(assets: &AssetPaths, force_cpu: bool) -> Result<Self> {
        check_vcpp_runtime_available(&assets.llama_dir)?;
        if force_cpu {
            log_info("CPU mode forced (--cpu)");
            return Self::start_with_device(assets, None);
        }

        let list_out = Command::new(&assets.llama_server)
            .arg("--list-devices")
            .current_dir(&assets.llama_dir)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .with_context(|| {
                format!(
                    "Failed to run {} --list-devices",
                    assets.llama_server.display()
                )
            })?;
        let combined_devices = format!(
            "{}\n{}",
            String::from_utf8_lossy(&list_out.stdout),
            String::from_utf8_lossy(&list_out.stderr)
        );
        log_info(format!(
            "llama-server --list-devices:\n{}",
            combined_devices.trim()
        ));

        match pick_vulkan_device(&combined_devices) {
            Some(dev) => match Self::start_with_device(assets, Some(&dev)) {
                Ok(translator) => Ok(translator),
                Err(err) => {
                    log_error(format!(
                        "Vulkan device {} ({}) failed to start/warm up: {err:#}; falling back to CPU",
                        dev.id, dev.description
                    ));
                    Self::start_with_device(assets, None)
                }
            },
            None => Self::start_with_device(assets, None),
        }
    }

    fn start_with_device(
        assets: &AssetPaths,
        device: Option<&PickedVulkanDevice>,
    ) -> Result<Self> {
        let port = pick_free_port()?;
        let job = JobObject::new_kill_on_close()?;

        let mut cmd = Command::new(&assets.llama_server);
        cmd.current_dir(&assets.llama_dir)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .arg("-m")
            .arg(&assets.plamo_gguf)
            .arg("--jinja")
            .arg("--no-webui")
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("-np")
            .arg("1");

        let (backend, max_history_turns) = match device {
            Some(dev) if dev.tier == DeviceTier::DiscreteGpu => {
                cmd.arg("-dev")
                    .arg(&dev.id)
                    .arg("-ngl")
                    .arg("99")
                    .arg("-c")
                    .arg("2048");
                (format!("Discrete GPU ({}: {})", dev.id, dev.description), 2)
            }
            Some(dev) => {
                cmd.arg("-dev")
                    .arg(&dev.id)
                    .arg("-ngl")
                    .arg("99")
                    .arg("-c")
                    .arg("1024");
                (format!("Integrated GPU ({}: {})", dev.id, dev.description), 1)
            }
            None => {
                let threads = std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
                    .clamp(2, 4);
                cmd.arg("-ngl")
                    .arg("0")
                    .arg("-c")
                    .arg("1024")
                    .arg("-t")
                    .arg(threads.to_string());
                (format!("CPU ({threads} threads)"), 1)
            }
        };

        log_info(format!(
            "Starting llama-server on 127.0.0.1:{port} using {backend}"
        ));

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn {}", assets.llama_server.display()))?;
        if let Err(err) = job.assign_child(&child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));
        let stderr_thread = child
            .stderr
            .take()
            .map(|se| spawn_stderr_drain(se, Arc::clone(&stderr_lines)));

        let mut this = Self {
            port,
            backend,
            child: Some(child),
            _job: job,
            stderr_lines,
            stderr_thread,
            history: VecDeque::with_capacity(max_history_turns),
            max_history_turns,
        };

        this.wait_until_ready()?;
        if device.is_some()
            && let Err(err) = this.warmup_gpu()
        {
            this.stop();
            return Err(err);
        }
        Ok(this)
    }

    /// Run a silent 1-token inference to trigger one-time Vulkan shader JIT compilation
    /// during startup and verify the GPU driver can execute inference cleanly.
    fn warmup_gpu(&mut self) -> Result<()> {
        let t0 = Instant::now();
        let _ = self.send_completion("あ", false, 2)?;
        log_info(format!(
            "Vulkan warm-up OK ({}) in {} ms",
            self.backend,
            t0.elapsed().as_millis()
        ));
        Ok(())
    }

    fn wait_until_ready(&mut self) -> Result<()> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(child) = self.child.as_mut()
                && let Some(status) = child.try_wait()?
            {
                let tail = format_recent_stderr(&self.stderr_lines);
                bail!("llama-server exited early ({status}): {tail}");
            }
            if let Ok((code, body)) = http_get(self.port, "/health")
                && code == 200
                && (body.contains("ok") || body.is_empty())
            {
                log_info(format!("llama-server healthy on port {}", self.port));
                return Ok(());
            }
            if Instant::now() >= deadline {
                let tail = format_recent_stderr(&self.stderr_lines);
                self.stop();
                bail!(
                    "Timed out waiting for llama-server /health after {}s: {tail}",
                    STARTUP_TIMEOUT.as_secs()
                );
            }
            thread::sleep(Duration::from_millis(250));
        }
    }

    pub fn backend_label(&self) -> &str {
        &self.backend
    }

    pub fn reset_history(&mut self) {
        self.history.clear();
    }

    fn send_completion(&mut self, ja: &str, use_history: bool, max_tokens: u32) -> Result<String> {
        let mut messages = Vec::with_capacity(2 + self.history.len() * 2);
        messages.push(ChatMessage {
            role: "system",
            content: SYSTEM_PROMPT,
        });
        if use_history {
            for (h_ja, h_zh) in &self.history {
                messages.push(ChatMessage {
                    role: "user",
                    content: h_ja.as_str(),
                });
                messages.push(ChatMessage {
                    role: "assistant",
                    content: h_zh.as_str(),
                });
            }
        }
        messages.push(ChatMessage {
            role: "user",
            content: ja,
        });

        let req = ChatRequest {
            messages,
            temperature: 0.0,
            max_tokens,
            cache_prompt: true,
        };
        let payload = serde_json::to_string(&req)?;
        let (status, body) = http_post_json(self.port, "/v1/chat/completions", &payload)?;
        if status != 200 {
            log_error(format!(
                "llama-server returned HTTP {status}: {} | stderr: {}",
                body.chars().take(200).collect::<String>(),
                format_recent_stderr(&self.stderr_lines)
            ));
            bail!("llama-server HTTP {status}");
        }
        let parsed: Value =
            serde_json::from_str(&body).context("Invalid JSON from /v1/chat/completions")?;
        let raw_content = parsed["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("");
        Ok(clean_plamo_output(raw_content))
    }

    /// Translate an in-progress partial transcript with zero history for minimum latency.
    pub fn translate_partial(&mut self, ja: &str) -> Result<String> {
        let ja = ja.trim();
        if ja.is_empty() {
            return Ok(String::new());
        }
        self.send_completion(ja, false, 64)
    }

    /// Record an already-displayed (ja, zh) pair into rolling history without re-running inference.
    pub fn record_history(&mut self, ja: &str, zh: &str) {
        let ja = ja.trim();
        let zh = zh.trim();
        if ja.is_empty() || zh.is_empty() || self.max_history_turns == 0 {
            return;
        }
        if self.history.len() >= self.max_history_turns {
            self.history.pop_front();
        }
        self.history.push_back((ja.to_string(), zh.to_string()));
    }

    /// Translate a finalized sentence with rolling conversation history and commit it to history.
    pub fn translate_final(&mut self, ja: &str) -> Result<String> {
        let ja = ja.trim();
        if ja.is_empty() {
            return Ok(String::new());
        }
        let zh = self.send_completion(ja, true, 96)?;
        if !zh.is_empty() {
            self.record_history(ja, &zh);
        }
        Ok(zh)
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PlamoTranslator {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_nvidia_over_amd_igpu() {
        let sample = "\
Available devices:
  Vulkan0: AMD Radeon(TM) Graphics (2048 MiB, 1900 MiB free)
  Vulkan1: NVIDIA GeForce RTX 3050 Laptop GPU (4096 MiB, 3900 MiB free)
";
        let picked = pick_vulkan_device(sample).expect("should pick NVIDIA");
        assert_eq!(picked.id, "Vulkan1");
        assert_eq!(picked.tier, DeviceTier::DiscreteGpu);
        assert!(picked.description.contains("RTX 3050"));
    }

    #[test]
    fn picks_igpu_when_no_discrete_gpu() {
        let amd_only = "\
Available devices:
  Vulkan0: AMD Radeon(TM) Vega 8 Graphics (2048 MiB, 1800 MiB free)
";
        let picked = pick_vulkan_device(amd_only).expect("should pick Vega 8 iGPU");
        assert_eq!(picked.id, "Vulkan0");
        assert_eq!(picked.tier, DeviceTier::IntegratedGpu);
        assert!(picked.description.contains("Vega 8"));
    }

    #[test]
    fn picks_discrete_amd_over_igpu() {
        let sample = "\
Available devices:
  Vulkan0: AMD Radeon(TM) Graphics (2048 MiB, 1800 MiB free)
  Vulkan1: AMD Radeon RX 7600 (8192 MiB, 7900 MiB free)
";
        let picked = pick_vulkan_device(sample).expect("should pick RX 7600");
        assert_eq!(picked.id, "Vulkan1");
        assert_eq!(picked.tier, DeviceTier::DiscreteGpu);
        assert!(picked.description.contains("RX 7600"));
    }

    #[test]
    fn ignores_software_vulkan_rasterizers() {
        let sw_only = "\
Available devices:
  Vulkan0: llvmpipe (LLVM 17.0.6, 256 bits)
  Vulkan1: Microsoft Basic Render Driver
  Vulkan2: SwiftShader Device (Subzero)
";
        assert!(pick_vulkan_device(sw_only).is_none());
        assert!(pick_vulkan_device("").is_none());
    }

    #[test]
    fn cleans_plamo_tokens_and_converts_to_traditional() {
        assert_eq!(
            clean_plamo_output("<|plamo:bos|>你好，欢迎来到东京！\n谢谢。<|plamo:eos|>"),
            "你好，歡迎來到東京！ 謝謝。"
        );
        assert_eq!(clean_plamo_output("   \n  "), "");
    }

    #[test]
    fn vcpp_runtime_check_accepts_app_local_dlls() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("drama_sub_vcpp_test_{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        for dll in REQUIRED_VCPP_DLLS {
            std::fs::write(dir.join(dll), b"stub").unwrap();
        }
        assert!(check_vcpp_runtime_available(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
