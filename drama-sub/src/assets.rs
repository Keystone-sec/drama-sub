use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;
use tar::Archive;

pub const FOOTER_MAGIC: &[u8; 8] = b"DRMASUB1";
pub const FOOTER_SIZE: usize = 48;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TINYASR_JA_URL: &str =
    "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/ja.tzf.gz";
const SILERO_VAD_URL: &str =
    "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/models/silero_vad.onnx.gz";
const PLAMO_08B_URL: &str = "https://huggingface.co/pfnet/plamo-3-translate-0.8b-GGUF/resolve/main/plamo-3-translate-0.8b-Q4_K_M.gguf";
const LLAMA_RELEASES_API_URL: &str =
    "https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=20";
const MIN_PLAMO_BYTES: u64 = 400_000_000;

#[derive(Debug, Clone)]
pub struct AssetPaths {
    pub root: PathBuf,
    pub ja_tzf: PathBuf,
    pub silero_vad: PathBuf,
    pub plamo_gguf: PathBuf,
    pub llama_dir: PathBuf,
    pub llama_server: PathBuf,
}

impl AssetPaths {
    pub fn from_root(root: PathBuf) -> Self {
        let abs_root = std::fs::canonicalize(&root)
            .map(|p| {
                let s = p.to_string_lossy();
                if let Some(stripped) = s.strip_prefix(r"\\?\") {
                    PathBuf::from(stripped)
                } else {
                    p
                }
            })
            .unwrap_or(root);
        let llama_dir = abs_root.join("llama");
        Self {
            ja_tzf: abs_root.join("models").join("ja.tzf"),
            silero_vad: abs_root.join("models").join("silero_vad.onnx"),
            plamo_gguf: abs_root
                .join("models")
                .join("plamo-3-translate-0.8b-Q4_K_M.gguf"),
            llama_server: llama_dir.join("llama-server.exe"),
            llama_dir,
            root: abs_root,
        }
    }

    pub fn validate(&self, require_translator: bool) -> Result<()> {
        if !self.ja_tzf.is_file() {
            bail!("Missing TinyASR Japanese model: {}", self.ja_tzf.display());
        }
        if !self.silero_vad.is_file() {
            bail!("Missing Silero VAD model: {}", self.silero_vad.display());
        }
        if require_translator {
            if !self.plamo_gguf.is_file() {
                bail!("Missing PLaMo 0.8B GGUF model: {}", self.plamo_gguf.display());
            }
            if !self.llama_server.is_file() {
                bail!(
                    "Missing llama-server.exe: {}",
                    self.llama_server.display()
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleFooter {
    pub payload_start: u64,
    pub payload_len: u64,
    pub sha256: [u8; 32],
}

impl BundleFooter {
    pub fn sha256_hex(&self) -> String {
        hex_encode(&self.sha256)
    }
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn inspect_exe_footer(exe_path: &Path) -> Result<Option<BundleFooter>> {
    let mut file = File::open(exe_path)
        .with_context(|| format!("Failed to open executable: {}", exe_path.display()))?;
    let file_len = file.metadata()?.len();
    if file_len < FOOTER_SIZE as u64 {
        return Ok(None);
    }

    file.seek(SeekFrom::End(-(FOOTER_SIZE as i64)))?;
    let mut footer = [0u8; FOOTER_SIZE];
    file.read_exact(&mut footer)?;

    if &footer[0..8] != FOOTER_MAGIC {
        return Ok(None);
    }

    let payload_len = u64::from_le_bytes(footer[8..16].try_into().unwrap());
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(&footer[16..48]);

    let end_without_footer = file_len - FOOTER_SIZE as u64;
    if payload_len == 0 || payload_len > end_without_footer {
        bail!(
            "Corrupt bundle footer: payload_len ({payload_len}) exceeds file size ({end_without_footer})"
        );
    }

    Ok(Some(BundleFooter {
        payload_start: end_without_footer - payload_len,
        payload_len,
        sha256,
    }))
}

pub fn verify_bundle_hash(exe_path: &Path) -> Result<BundleFooter> {
    let footer = inspect_exe_footer(exe_path)?
        .with_context(|| format!("No embedded asset bundle found in {}", exe_path.display()))?;
    let mut file = File::open(exe_path)?;
    file.seek(SeekFrom::Start(footer.payload_start))?;
    let mut hasher = Sha256::new();
    let mut limited = BufReader::with_capacity(4 * 1024 * 1024, file.take(footer.payload_len));
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual: [u8; 32] = hasher.finalize().into();
    if actual != footer.sha256 {
        bail!(
            "Embedded bundle SHA-256 mismatch: expected {}, got {}",
            footer.sha256_hex(),
            hex_encode(&actual)
        );
    }
    Ok(footer)
}

struct HashVerifyingReader<R> {
    inner: R,
    hasher: Sha256,
    bytes_read: u64,
}

impl<R: Read> HashVerifyingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            bytes_read: 0,
        }
    }

    fn finalize_digest(self) -> ([u8; 32], u64) {
        (self.hasher.finalize().into(), self.bytes_read)
    }
}

impl<R: Read> Read for HashVerifyingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.bytes_read += n as u64;
        }
        Ok(n)
    }
}

fn cache_base_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("drama-sub")
}

pub fn extract_bundle_to_cache(
    exe_path: &Path,
    cache_parent: &Path,
    require_translator: bool,
    on_progress: impl Fn(&str),
) -> Result<AssetPaths> {
    let footer = inspect_exe_footer(exe_path)?
        .with_context(|| "No embedded asset bundle footer found in executable")?;

    let hash_hex = footer.sha256_hex();
    let cache_dir = cache_parent.join(&hash_hex);
    let marker = cache_dir.join(".complete");

    if marker.is_file() {
        let paths = AssetPaths::from_root(cache_dir.clone());
        if paths.validate(require_translator).is_ok() {
            on_progress("Using cached models");
            return Ok(paths);
        }
    }

    fs::create_dir_all(cache_parent)
        .with_context(|| format!("Failed to create cache dir {}", cache_parent.display()))?;

    let tmp_dir = cache_parent.join(format!("{hash_hex}.tmp"));
    if tmp_dir.exists() {
        let _ = fs::remove_dir_all(&tmp_dir);
    }
    fs::create_dir_all(&tmp_dir)
        .with_context(|| format!("Failed to create temp extract dir {}", tmp_dir.display()))?;

    on_progress("Extracting bundled models (first run)...");

    let mut file = File::open(exe_path)?;
    file.seek(SeekFrom::Start(footer.payload_start))?;
    let limited = file.take(footer.payload_len);
    let buffered = BufReader::with_capacity(4 * 1024 * 1024, limited);
    let reader = HashVerifyingReader::new(buffered);

    let mut archive = Archive::new(reader);
    if let Err(err) = archive.unpack(&tmp_dir) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err).context("Failed to unpack embedded tar bundle");
    }

    // Drain any trailing bytes (tar padding) so SHA-256 covers the entire payload slice.
    let mut reader = archive.into_inner();
    let mut sink = [0u8; 64 * 1024];
    loop {
        match reader.read(&mut sink) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                let _ = fs::remove_dir_all(&tmp_dir);
                return Err(err).context("Failed to finish hashing bundle payload");
            }
        }
    }

    let (actual_digest, bytes_read) = reader.finalize_digest();
    if bytes_read != footer.payload_len {
        let _ = fs::remove_dir_all(&tmp_dir);
        bail!(
            "Bundle length mismatch: expected {} bytes, read {bytes_read} bytes",
            footer.payload_len
        );
    }
    if actual_digest != footer.sha256 {
        let _ = fs::remove_dir_all(&tmp_dir);
        bail!(
            "Bundle SHA-256 verification failed: expected {hash_hex}, got {}",
            hex_encode(&actual_digest)
        );
    }

    let tmp_paths = AssetPaths::from_root(tmp_dir.clone());
    if let Err(err) = tmp_paths.validate(require_translator) {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(err).context("Extracted bundle is missing required files");
    }

    fs::write(tmp_dir.join(".complete"), hash_hex.as_bytes())?;

    if cache_dir.exists() {
        let _ = fs::remove_dir_all(&cache_dir);
    }
    fs::rename(&tmp_dir, &cache_dir).with_context(|| {
        format!(
            "Failed to move extracted assets from {} to {}",
            tmp_dir.display(),
            cache_dir.display()
        )
    })?;

    Ok(AssetPaths::from_root(cache_dir))
}

pub fn bootstrap_runtime_dir() -> Result<PathBuf> {
    let exe_path = std::env::current_exe().context("Failed to get current executable path")?;
    let exe_dir = exe_path
        .parent()
        .context("Could not determine directory of current executable")?;
    Ok(exe_dir.join("assets"))
}

fn ps_single_quote(s: &str) -> String {
    s.replace('\'', "''")
}

fn find_llama_vulkan_asset_url(releases_json: &str) -> Result<(String, String)> {
    let parsed: Value = serde_json::from_str(releases_json)
        .context("Failed to parse llama.cpp releases JSON from GitHub")?;
    let releases = parsed
        .as_array()
        .context("Unexpected GitHub releases API response (expected JSON array)")?;

    for rel in releases {
        let Some(assets) = rel.get("assets").and_then(Value::as_array) else {
            continue;
        };
        for asset in assets {
            let Some(name) = asset.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(url) = asset.get("browser_download_url").and_then(Value::as_str) else {
                continue;
            };
            if let Some(mid) = name
                .strip_prefix("llama-b")
                .and_then(|s| s.strip_suffix("-bin-win-vulkan-x64.zip"))
                && !mid.is_empty()
                && mid.bytes().all(|b| b.is_ascii_digit())
            {
                return Ok((name.to_string(), url.to_string()));
            }
        }
    }

    bail!("Could not find llama-b*-bin-win-vulkan-x64.zip in recent ggml-org/llama.cpp releases")
}

fn download_with_curl(
    url: &str,
    dest: &Path,
    min_bytes: u64,
    label: &str,
    on_progress: &impl Fn(&str),
) -> Result<()> {
    if dest.is_file() && fs::metadata(dest).is_ok_and(|m| m.len() >= min_bytes) {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }

    let part_path = PathBuf::from(format!("{}.part", dest.display()));
    on_progress(&format!("First run: downloading {label}..."));

    let mut child = Command::new("curl.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .args(["-fL", "-C", "-", "--retry", "5", "--retry-delay", "2", "--silent", "--show-error", "-o"])
        .arg(&part_path)
        .arg(url)
        .spawn()
        .with_context(|| format!("Failed to start curl.exe for {url}"))?;

    let mut last_mb: Option<u64> = None;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if let Ok(meta) = fs::metadata(&part_path) {
            let mb = meta.len() / (1024 * 1024);
            if last_mb != Some(mb) && mb > 0 {
                last_mb = Some(mb);
                on_progress(&format!("First run: downloading {label} ({mb} MB)..."));
            }
        }
        thread::sleep(Duration::from_millis(300));
    };

    if !status.success() {
        let mut stderr_msg = String::new();
        if let Some(mut se) = child.stderr.take() {
            let _ = se.read_to_string(&mut stderr_msg);
        }
        bail!(
            "Download failed for {label} ({status}): {}",
            stderr_msg.trim()
        );
    }

    let size = fs::metadata(&part_path)
        .with_context(|| format!("Downloaded file missing: {}", part_path.display()))?
        .len();
    if size < min_bytes {
        let _ = fs::remove_file(&part_path);
        bail!("Downloaded file for {label} is too small ({size} bytes < {min_bytes} bytes)");
    }

    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&part_path, dest).with_context(|| {
        format!(
            "Failed to move downloaded file {} to {}",
            part_path.display(),
            dest.display()
        )
    })?;
    Ok(())
}

fn expand_gzip_file(gz_path: &Path, out_path: &Path) -> Result<()> {
    let tmp_out = PathBuf::from(format!("{}.tmp", out_path.display()));
    let script = format!(
        "$in = [System.IO.File]::OpenRead('{}'); try {{ $gz = New-Object System.IO.Compression.GZipStream($in, [System.IO.Compression.CompressionMode]::Decompress); try {{ $out = [System.IO.File]::Create('{}'); try {{ $gz.CopyTo($out) }} finally {{ $out.Dispose() }} }} finally {{ $gz.Dispose() }} }} finally {{ $in.Dispose() }}",
        ps_single_quote(&gz_path.to_string_lossy()),
        ps_single_quote(&tmp_out.to_string_lossy()),
    );
    let output = Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .context("Failed to launch powershell.exe to decompress gzip model")?;
    if !output.status.success() {
        let _ = fs::remove_file(&tmp_out);
        bail!(
            "Gzip decompression failed for {}: {}",
            gz_path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    if out_path.exists() {
        let _ = fs::remove_file(out_path);
    }
    fs::rename(&tmp_out, out_path)?;
    Ok(())
}

fn collect_llama_binaries_recursive(
    src_dir: &Path,
    dlls: &mut Vec<PathBuf>,
    server_exe: &mut Option<PathBuf>,
) -> Result<()> {
    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_llama_binaries_recursive(&path, dlls, server_exe)?;
        } else if file_type.is_file() {
            let name_lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name_lower == "llama-server.exe" {
                *server_exe = Some(path);
            } else if name_lower.ends_with(".dll") {
                dlls.push(path);
            }
        }
    }
    Ok(())
}

fn copy_llama_binaries_recursive(src_dir: &Path, dst_dir: &Path) -> Result<usize> {
    let mut dlls = Vec::new();
    let mut server_exe = None;
    collect_llama_binaries_recursive(src_dir, &mut dlls, &mut server_exe)?;
    let mut copied = 0usize;
    // Copy all DLLs first so llama-server.exe only appears once every dependency is in place.
    for dll in dlls {
        if let Some(name) = dll.file_name() {
            fs::copy(&dll, dst_dir.join(name))?;
            copied += 1;
        }
    }
    if let Some(exe) = server_exe {
        fs::copy(&exe, dst_dir.join("llama-server.exe"))?;
        copied += 1;
    }
    Ok(copied)
}

fn extract_llama_zip(zip_path: &Path, llama_dir: &Path) -> Result<()> {
    let tmp_extract = llama_dir.join("_extract_tmp");
    if tmp_extract.exists() {
        let _ = fs::remove_dir_all(&tmp_extract);
    }
    fs::create_dir_all(&tmp_extract)?;

    let output = Command::new("tar.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .arg("-xf")
        .arg(zip_path)
        .arg("-C")
        .arg(&tmp_extract)
        .output()
        .context("Failed to launch tar.exe to extract llama.cpp zip")?;
    if !output.status.success() {
        let _ = fs::remove_dir_all(&tmp_extract);
        bail!(
            "Failed to extract {}: {}",
            zip_path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let copied = copy_llama_binaries_recursive(&tmp_extract, llama_dir)?;
    let _ = fs::remove_dir_all(&tmp_extract);
    if copied == 0 || !llama_dir.join("llama-server.exe").is_file() {
        bail!("llama-server.exe not found inside {}", zip_path.display());
    }
    Ok(())
}

/// Download required models and llama.cpp Vulkan runtime directly from official upstream URLs
/// into an `assets\` folder next to the current executable.
pub fn bootstrap_assets(
    require_translator: bool,
    on_progress: impl Fn(&str),
) -> Result<AssetPaths> {
    let runtime_dir = bootstrap_runtime_dir()?;
    let existing = AssetPaths::from_root(runtime_dir.clone());
    if existing.validate(require_translator).is_ok()
        && (!require_translator
            || fs::metadata(&existing.plamo_gguf).is_ok_and(|m| m.len() >= MIN_PLAMO_BYTES))
    {
        on_progress("Using local assets");
        return Ok(existing);
    }

    let models_dir = runtime_dir.join("models");
    let llama_dir = runtime_dir.join("llama");
    let tmp_dir = runtime_dir.join("_tmp");
    for dir in [&models_dir, &llama_dir, &tmp_dir] {
        fs::create_dir_all(dir).with_context(|| {
            format!(
                "Cannot write to {}. Please place drama-sub.exe in a writable folder.",
                dir.display()
            )
        })?;
    }

    let ja_tzf = models_dir.join("ja.tzf");
    if !ja_tzf.is_file() {
        let gz = tmp_dir.join("ja.tzf.gz");
        download_with_curl(TINYASR_JA_URL, &gz, 102_400, "TinyASR Japanese", &on_progress)?;
        on_progress("First run: decompressing TinyASR Japanese...");
        expand_gzip_file(&gz, &ja_tzf)?;
        let _ = fs::remove_file(&gz);
    }

    let silero_vad = models_dir.join("silero_vad.onnx");
    if !silero_vad.is_file() {
        let gz = tmp_dir.join("silero_vad.onnx.gz");
        download_with_curl(SILERO_VAD_URL, &gz, 102_400, "Silero VAD", &on_progress)?;
        on_progress("First run: decompressing Silero VAD...");
        expand_gzip_file(&gz, &silero_vad)?;
        let _ = fs::remove_file(&gz);
    }

    if require_translator {
        let plamo_gguf = models_dir.join("plamo-3-translate-0.8b-Q4_K_M.gguf");
        if !plamo_gguf.is_file()
            || fs::metadata(&plamo_gguf).is_ok_and(|m| m.len() < MIN_PLAMO_BYTES)
        {
            download_with_curl(
                PLAMO_08B_URL,
                &plamo_gguf,
                MIN_PLAMO_BYTES,
                "PLaMo 3 Translate 0.8B",
                &on_progress,
            )?;
        }

        let llama_server = llama_dir.join("llama-server.exe");
        if !llama_server.is_file() {
            on_progress("First run: querying latest llama.cpp Vulkan release...");
            let api_out = Command::new("curl.exe")
                .creation_flags(CREATE_NO_WINDOW)
                .args(["-fsSL", "-H", "User-Agent: drama-sub", LLAMA_RELEASES_API_URL])
                .output()
                .context("Failed to query GitHub releases API for llama.cpp")?;
            if !api_out.status.success() {
                bail!(
                    "Failed to query llama.cpp releases API: {}",
                    String::from_utf8_lossy(&api_out.stderr).trim()
                );
            }
            let api_json = String::from_utf8_lossy(&api_out.stdout);
            let (zip_name, zip_url) = find_llama_vulkan_asset_url(&api_json)?;
            let zip_path = tmp_dir.join(&zip_name);
            download_with_curl(&zip_url, &zip_path, 1_000_000, "llama.cpp Vulkan", &on_progress)?;
            on_progress("First run: extracting llama.cpp Vulkan...");
            extract_llama_zip(&zip_path, &llama_dir)?;
            let _ = fs::remove_file(&zip_path);
        }
    }

    let _ = fs::remove_dir_all(&tmp_dir);

    let paths = AssetPaths::from_root(runtime_dir);
    paths.validate(require_translator)?;
    Ok(paths)
}

pub fn resolve_assets(
    dev_assets: Option<&Path>,
    require_translator: bool,
    on_progress: impl Fn(&str),
) -> Result<AssetPaths> {
    if let Some(dir) = dev_assets {
        let paths = AssetPaths::from_root(dir.to_path_buf());
        paths.validate(require_translator)?;
        return Ok(paths);
    }

    let exe_path = std::env::current_exe().context("Failed to get current executable path")?;
    if let Some(exe_dir) = exe_path.parent() {
        let sibling_assets = exe_dir.join("assets");
        let paths = AssetPaths::from_root(sibling_assets);
        if paths.validate(require_translator).is_ok() {
            return Ok(paths);
        }
    }

    if inspect_exe_footer(&exe_path)?.is_some() {
        return extract_bundle_to_cache(&exe_path, &cache_base_dir(), require_translator, on_progress);
    }

    bootstrap_assets(require_translator, on_progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("drama_sub_assets_{label}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn build_fake_packed_exe(dir: &Path, corrupt: bool) -> (PathBuf, [u8; 32]) {
        let exe_path = dir.join("fake.exe");
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            let entries: &[(&str, &[u8])] = &[
                ("models/ja.tzf", b"fake-ja-tzf"),
                ("models/silero_vad.onnx", b"fake-vad"),
                ("models/plamo-3-translate-0.8b-Q4_K_M.gguf", b"fake-gguf"),
                ("llama/llama-server.exe", b"fake-llama-server"),
            ];
            for (name, data) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, name, &data[..]).unwrap();
            }
            builder.finish().unwrap();
        }

        let digest: [u8; 32] = Sha256::digest(&tar_buf).into();
        let mut out = File::create(&exe_path).unwrap();
        out.write_all(b"MZ_FAKE_PE_HEADER").unwrap();
        if corrupt {
            tar_buf[0] ^= 0xFF;
        }
        out.write_all(&tar_buf).unwrap();
        out.write_all(FOOTER_MAGIC).unwrap();
        out.write_all(&(tar_buf.len() as u64).to_le_bytes())
            .unwrap();
        out.write_all(&digest).unwrap();
        (exe_path, digest)
    }

    #[test]
    fn extract_and_reuse_cache() {
        let dir = unique_temp_dir("ok");
        let (exe_path, digest) = build_fake_packed_exe(&dir, false);
        let cache = dir.join("cache");

        let footer = inspect_exe_footer(&exe_path).unwrap().unwrap();
        assert_eq!(footer.sha256, digest);

        let paths1 = extract_bundle_to_cache(&exe_path, &cache, true, |_| {}).unwrap();
        assert!(paths1.ja_tzf.is_file());
        assert!(paths1.plamo_gguf.is_file());
        assert!(paths1.llama_server.is_file());
        assert!(paths1.root.join(".complete").is_file());

        // Second call hits cache directly
        let paths2 = extract_bundle_to_cache(&exe_path, &cache, true, |_| {}).unwrap();
        assert_eq!(paths1.root, paths2.root);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_corrupt_bundle() {
        let dir = unique_temp_dir("corrupt");
        let (exe_path, _) = build_fake_packed_exe(&dir, true);
        let cache = dir.join("cache");

        let err = extract_bundle_to_cache(&exe_path, &cache, true, |_| {});
        assert!(err.is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_latest_llama_vulkan_asset_url() {
        let sample = r#"[
            {
                "tag_name": "v1.0.0",
                "assets": [
                    {"name": "nightly-tag.txt", "browser_download_url": "https://example.com/nightly.txt"}
                ]
            },
            {
                "tag_name": "b13866",
                "assets": [
                    {"name": "llama-b13866-bin-win-cpu-x64.zip", "browser_download_url": "https://example.com/cpu.zip"},
                    {"name": "llama-b13866-bin-win-vulkan-x64.zip", "browser_download_url": "https://example.com/vulkan.zip"}
                ]
            }
        ]"#;
        let (name, url) = find_llama_vulkan_asset_url(sample).unwrap();
        assert_eq!(name, "llama-b13866-bin-win-vulkan-x64.zip");
        assert_eq!(url, "https://example.com/vulkan.zip");

        let empty = r#"[{"tag_name": "v1", "assets": []}]"#;
        assert!(find_llama_vulkan_asset_url(empty).is_err());
    }

    #[test]
    fn escapes_powershell_single_quotes() {
        assert_eq!(ps_single_quote("C:\\User's\\app"), "C:\\User''s\\app");
    }

    #[test]
    fn bootstrap_dir_is_assets_next_to_exe() {
        let exe = std::env::current_exe().unwrap();
        let expected = exe.parent().unwrap().join("assets");
        assert_eq!(bootstrap_runtime_dir().unwrap(), expected);
    }
}
