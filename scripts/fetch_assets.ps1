$ErrorActionPreference = "Stop"

$RootDir = Split-Path -Parent $PSScriptRoot
$AssetsDir = Join-Path $RootDir "assets"
$ModelsDir = Join-Path $AssetsDir "models"
$LlamaDir = Join-Path $AssetsDir "llama"
$TempDir = Join-Path $RootDir ".tmp_downloads"

New-Item -ItemType Directory -Force -Path $ModelsDir, $LlamaDir, $TempDir | Out-Null

# Clean stale NMT/ORT/2B assets so packer emits a lean ~0.64 GiB binary.
foreach ($staleDir in @((Join-Path $AssetsDir "nmt"), (Join-Path $AssetsDir "ort"))) {
    if (Test-Path $staleDir) {
        Write-Host "[CLEAN] Removing stale directory: $staleDir"
        Remove-Item -Recurse -Force $staleDir
    }
}
Get-ChildItem -Path $ModelsDir -Filter "plamo-3-translate-2b-*.gguf" -ErrorAction SilentlyContinue | ForEach-Object {
    Write-Host "[CLEAN] Removing stale 2B GGUF model: $($_.FullName)"
    Remove-Item -Force $_.FullName
}

function Expand-GzipFile {
    param(
        [Parameter(Mandatory = $true)][string]$InputPath,
        [Parameter(Mandatory = $true)][string]$OutputPath
    )
    $tmpOut = "$OutputPath.tmp"
    $inStream = [System.IO.File]::OpenRead($InputPath)
    try {
        $gzStream = New-Object System.IO.Compression.GZipStream($inStream, [System.IO.Compression.CompressionMode]::Decompress)
        try {
            $outStream = [System.IO.File]::Create($tmpOut)
            try {
                $gzStream.CopyTo($outStream)
            } finally {
                $outStream.Dispose()
            }
        } finally {
            $gzStream.Dispose()
        }
    } finally {
        $inStream.Dispose()
    }
    Move-Item -Force $tmpOut $OutputPath
}

function Ensure-TinyAsrModel {
    param(
        [Parameter(Mandatory = $true)][string]$RemotePath,
        [Parameter(Mandatory = $true)][string]$OutputFile
    )
    $destPath = Join-Path $ModelsDir $OutputFile
    if ((Test-Path $destPath) -and ((Get-Item $destPath).Length -gt 102400)) {
        Write-Host "[SKIP] $OutputFile already present ($((Get-Item $destPath).Length) bytes)"
        return
    }
    $gzPath = Join-Path $TempDir "$OutputFile.gz"
    $url = "https://huggingface.co/TelegramMessenger/TinyASR/resolve/main/$RemotePath"
    Write-Host "[DL]   $url"
    & curl.exe -fL --retry 3 --retry-delay 2 -o $gzPath $url
    if ($LASTEXITCODE -ne 0) {
        throw "Failed to download $url"
    }
    Write-Host "[GUNZIP] $OutputFile"
    Expand-GzipFile -InputPath $gzPath -OutputPath $destPath
    Remove-Item -Force $gzPath -ErrorAction SilentlyContinue
}

function Ensure-File {
    param(
        [Parameter(Mandatory = $true)][string]$Url,
        [Parameter(Mandatory = $true)][string]$DestPath,
        [int64]$MinBytes = 100
    )
    if ((Test-Path $DestPath) -and ((Get-Item $DestPath).Length -ge $MinBytes)) {
        Write-Host "[SKIP] $(Split-Path -Leaf $DestPath) already present ($((Get-Item $DestPath).Length) bytes)"
        return
    }
    Write-Host "[DL]   $Url"
    & curl.exe -fL -C - --retry 5 --retry-delay 2 -o $DestPath $Url
    if ($LASTEXITCODE -ne 0) {
        throw "Failed to download $Url"
    }
    if ((Get-Item $DestPath).Length -lt $MinBytes) {
        throw "Downloaded file too small: $DestPath ($((Get-Item $DestPath).Length) bytes)"
    }
}

# 1. TinyASR Japanese model + Silero VAD
Ensure-TinyAsrModel -RemotePath "models/ja.tzf.gz" -OutputFile "ja.tzf"
Ensure-TinyAsrModel -RemotePath "models/silero_vad.onnx.gz" -OutputFile "silero_vad.onnx"

# 2. PLaMo 3 Translate 0.8B Q4_K_M GGUF
$plamoUrl = "https://huggingface.co/pfnet/plamo-3-translate-0.8b-GGUF/resolve/main/plamo-3-translate-0.8b-Q4_K_M.gguf"
$plamoDest = Join-Path $ModelsDir "plamo-3-translate-0.8b-Q4_K_M.gguf"
Ensure-File -Url $plamoUrl -DestPath $plamoDest -MinBytes 400000000

# 3. Latest official llama.cpp Windows Vulkan x64 release
$llamaServerExe = Join-Path $LlamaDir "llama-server.exe"
if (Test-Path $llamaServerExe) {
    Write-Host "[SKIP] llama-server.exe already present in $LlamaDir"
} else {
    Write-Host "[API]  Querying ggml-org/llama.cpp releases..."
    $headers = @{ "User-Agent" = "drama-sub-fetcher" }
    $releases = Invoke-RestMethod -Uri "https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=20" -Headers $headers
    $asset = $null
    $matchedTag = $null
    foreach ($rel in $releases) {
        $candidate = $rel.assets | Where-Object { $_.name -match '^llama-b\d+-bin-win-vulkan-x64\.zip$' } | Select-Object -First 1
        if ($candidate) {
            $asset = $candidate
            $matchedTag = $rel.tag_name
            break
        }
    }
    if (-not $asset) {
        throw "Could not find llama-b*-bin-win-vulkan-x64.zip in recent ggml-org/llama.cpp releases."
    }
    Write-Host "[API]  Selected $($asset.name) from release $matchedTag"
    $zipPath = Join-Path $TempDir $asset.name
    Write-Host "[DL]   $($asset.browser_download_url)"
    & curl.exe -fL --retry 5 --retry-delay 2 -o $zipPath $asset.browser_download_url
    if ($LASTEXITCODE -ne 0) {
        throw "Failed to download $($asset.browser_download_url)"
    }
    $extractDir = Join-Path $TempDir "llama_extract"
    if (Test-Path $extractDir) { Remove-Item -Recurse -Force $extractDir }
    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force

    $serverFiles = Get-ChildItem -Path $extractDir -Recurse -File | Where-Object {
        $_.Name -ieq "llama-server.exe" -or $_.Extension -ieq ".dll"
    }
    if (-not ($serverFiles | Where-Object { $_.Name -ieq "llama-server.exe" })) {
        throw "llama-server.exe not found inside $($asset.name)"
    }
    foreach ($f in $serverFiles) {
        Copy-Item -Force $f.FullName (Join-Path $LlamaDir $f.Name)
    }
    Write-Host "[OK]   Extracted $($serverFiles.Count) file(s) (llama-server.exe + DLLs) into $LlamaDir"
    Remove-Item -Recurse -Force $extractDir -ErrorAction SilentlyContinue
    Remove-Item -Force $zipPath -ErrorAction SilentlyContinue
}

# 4. Copy app-local Visual C++ runtime DLLs into assets/llama/
$crtDir = $null
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
if (Test-Path $vswhere) {
    $vsPath = & $vswhere -latest -products * -property installationPath
    if ($vsPath) {
        $crtCandidate = Get-ChildItem -Path (Join-Path $vsPath "VC\Redist\MSVC") -Recurse -Directory -Filter "Microsoft.VC14*.CRT" -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -match '\\x64\\Microsoft\.VC14\d+\.CRT$' -and $_.FullName -notmatch '\\onecore\\' } |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($crtCandidate) { $crtDir = $crtCandidate.FullName }
    }
}
if (-not $crtDir) {
    $crtCandidate = Get-ChildItem -Path "${env:ProgramFiles}\Microsoft Visual Studio", "${env:ProgramFiles(x86)}\Microsoft Visual Studio" -Recurse -Directory -Filter "Microsoft.VC14*.CRT" -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -match '\\x64\\Microsoft\.VC14\d+\.CRT$' -and $_.FullName -notmatch '\\onecore\\' } |
        Sort-Object FullName -Descending |
        Select-Object -First 1
    if ($crtCandidate) { $crtDir = $crtCandidate.FullName }
}
if (-not $crtDir) {
    throw "Could not locate Visual Studio x64 CRT redist directory (Microsoft.VC14*.CRT)."
}

Write-Host "[CRT]  Using CRT redist directory: $crtDir"
$requiredCrt = @("msvcp140.dll", "vcruntime140.dll", "vcruntime140_1.dll")
$optionalCrt = @("msvcp140_1.dll", "msvcp140_2.dll", "msvcp140_atomic_wait.dll", "concrt140.dll")

foreach ($dll in $requiredCrt) {
    $src = Join-Path $crtDir $dll
    if (-not (Test-Path $src)) {
        throw "Required CRT DLL not found: $src"
    }
    Copy-Item -Force $src (Join-Path $LlamaDir $dll)
}
foreach ($dll in $optionalCrt) {
    $src = Join-Path $crtDir $dll
    if (Test-Path $src) {
        Copy-Item -Force $src (Join-Path $LlamaDir $dll)
    }
}

# Cleanup empty temp dir
if (Test-Path $TempDir) {
    $remaining = Get-ChildItem -Path $TempDir -Force -ErrorAction SilentlyContinue
    if (-not $remaining) { Remove-Item -Force $TempDir }
}

Write-Host ""
Write-Host "=== Prepared Assets Summary ==="
Get-ChildItem -Path $AssetsDir -Recurse -File | Sort-Object FullName | ForEach-Object {
    $rel = $_.FullName.Substring($AssetsDir.Length + 1)
    $mb = [math]::Round($_.Length / 1MB, 2)
    Write-Host ("  {0,-54} {1,10} MB" -f $rel, $mb)
}
$totalBytes = (Get-ChildItem -Path $AssetsDir -Recurse -File | Measure-Object -Property Length -Sum).Sum
Write-Host ("Total assets size: {0:N2} MB" -f ($totalBytes / 1MB))
