use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use tar::Builder;

const FOOTER_MAGIC: &[u8; 8] = b"DRMASUB1";
const WINDOWS_PE_LIMIT: u64 = u32::MAX as u64;

struct HashingCountingWriter<W> {
    inner: W,
    hasher: Sha256,
    count: u64,
}

impl<W: Write> HashingCountingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            count: 0,
        }
    }

    fn finish(self) -> (W, u64, [u8; 32]) {
        (self.inner, self.count, self.hasher.finalize().into())
    }
}

impl<W: Write> Write for HashingCountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
            self.count += n as u64;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn collect_files_sorted(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, String)>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .with_context(|| format!("Failed to read directory {}", dir.display()))?
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files_sorted(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)
                .context("Failed to compute relative asset path")?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((path, rel));
        }
    }
    Ok(())
}

pub fn pack_exe(input_exe: &Path, assets_dir: &Path, output_exe: &Path) -> Result<(u64, u64, [u8; 32])> {
    if !input_exe.is_file() {
        bail!("Input executable not found: {}", input_exe.display());
    }
    for required in [
        "models/ja.tzf",
        "models/silero_vad.onnx",
        "models/plamo-3-translate-0.8b-Q4_K_M.gguf",
        "llama/llama-server.exe",
        "llama/msvcp140.dll",
        "llama/vcruntime140.dll",
        "llama/vcruntime140_1.dll",
    ] {
        let p = assets_dir.join(required);
        if !p.is_file() {
            bail!("Missing required asset before packing: {}", p.display());
        }
    }

    let mut files = Vec::new();
    collect_files_sorted(assets_dir, assets_dir, &mut files)?;
    if files.is_empty() {
        bail!("Assets directory is empty: {}", assets_dir.display());
    }

    if let Some(parent) = output_exe.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let tmp_output = output_exe.with_extension("exe.tmp");
    let mut base_file = File::open(input_exe)?;
    let base_len = base_file.metadata()?.len();

    let out_file = File::create(&tmp_output)
        .with_context(|| format!("Failed to create output file {}", tmp_output.display()))?;
    let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, out_file);
    io::copy(&mut base_file, &mut writer)?;
    writer.flush()?;

    let hashing = HashingCountingWriter::new(writer);
    let mut builder = Builder::new(hashing);
    for (full_path, rel_path) in &files {
        println!("  + {rel_path}");
        let mut f = File::open(full_path)?;
        builder
            .append_file(rel_path, &mut f)
            .with_context(|| format!("Failed to append {rel_path} to tar bundle"))?;
    }
    let hashing = builder.into_inner()?;
    let (mut writer, payload_len, sha256) = hashing.finish();

    writer.write_all(FOOTER_MAGIC)?;
    writer.write_all(&payload_len.to_le_bytes())?;
    writer.write_all(&sha256)?;
    writer.flush()?;
    drop(writer);

    let total_len = fs::metadata(&tmp_output)?.len();
    if total_len >= WINDOWS_PE_LIMIT {
        let _ = fs::remove_file(&tmp_output);
        bail!(
            "Packed executable exceeds 4 GiB Windows PE limit ({total_len} bytes >= {WINDOWS_PE_LIMIT})"
        );
    }

    if output_exe.exists() {
        fs::remove_file(output_exe)?;
    }
    fs::rename(&tmp_output, output_exe)?;

    Ok((base_len, payload_len, sha256))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn main() -> Result<()> {
    let mut input = PathBuf::from("target/release/drama-sub.exe");
    let mut assets = PathBuf::from("assets");
    let mut output = PathBuf::from("dist/drama-sub.exe");

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--input" => input = PathBuf::from(args.next().context("--input requires a path")?),
            "--assets" => assets = PathBuf::from(args.next().context("--assets requires a path")?),
            "--output" => output = PathBuf::from(args.next().context("--output requires a path")?),
            other => bail!("Unknown argument: {other}"),
        }
    }

    println!(
        "Packing {} + {} -> {}",
        input.display(),
        assets.display(),
        output.display()
    );
    let (base_len, payload_len, sha256) = pack_exe(&input, &assets, &output)?;
    let total_len = base_len + payload_len + 48;

    println!("Base EXE size : {:.2} MiB", base_len as f64 / (1024.0 * 1024.0));
    println!(
        "Payload size  : {:.2} GiB ({payload_len} bytes)",
        payload_len as f64 / (1024.0 * 1024.0 * 1024.0)
    );
    println!(
        "Final EXE size: {:.2} GiB ({total_len} bytes, under 4 GiB PE limit)",
        total_len as f64 / (1024.0 * 1024.0 * 1024.0)
    );
    println!("Payload SHA256: {}", hex_encode(&sha256));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn pack_writes_valid_footer_and_tar_payload() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("drama_sub_packer_{nanos}"));
        let assets = root.join("assets");
        fs::create_dir_all(assets.join("models")).unwrap();
        fs::create_dir_all(assets.join("llama")).unwrap();

        let input = root.join("base.exe");
        fs::write(&input, b"MZ_STUB").unwrap();
        for f in [
            "models/ja.tzf",
            "models/silero_vad.onnx",
            "models/plamo-3-translate-0.8b-Q4_K_M.gguf",
            "llama/llama-server.exe",
            "llama/msvcp140.dll",
            "llama/vcruntime140.dll",
            "llama/vcruntime140_1.dll",
        ] {
            fs::write(assets.join(f), format!("data:{f}")).unwrap();
        }

        let output = root.join("dist").join("drama-sub.exe");
        let (base_len, payload_len, digest) = pack_exe(&input, &assets, &output).unwrap();
        assert_eq!(base_len, 7);

        let mut f = File::open(&output).unwrap();
        let file_len = f.metadata().unwrap().len();
        assert_eq!(file_len, base_len + payload_len + 48);

        f.seek(SeekFrom::End(-48)).unwrap();
        let mut footer = [0u8; 48];
        f.read_exact(&mut footer).unwrap();
        assert_eq!(&footer[..8], FOOTER_MAGIC);
        assert_eq!(u64::from_le_bytes(footer[8..16].try_into().unwrap()), payload_len);
        assert_eq!(&footer[16..48], &digest);

        f.seek(SeekFrom::Start(base_len)).unwrap();
        let mut payload = vec![0u8; payload_len as usize];
        f.read_exact(&mut payload).unwrap();
        let actual: [u8; 32] = Sha256::digest(&payload).into();
        assert_eq!(actual, digest);

        let _ = fs::remove_dir_all(&root);
    }
}
