use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet};
use std::f32::consts::PI;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
use windows::Win32::Media::Audio::{
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IAgileObject, IAgileObject_Impl,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, Interface, PROPVARIANT, Result as WinResult, implement};

use crate::logging::{log_error, log_info};

pub const TARGET_SAMPLE_RATE: u32 = 16_000;
const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserProcess {
    pub pid: u32,
    pub exe_name: String,
    pub display_name: String,
}

fn friendly_browser_name(exe_lower: &str) -> Option<&'static str> {
    match exe_lower {
        "chrome.exe" => Some("Google Chrome"),
        "msedge.exe" => Some("Microsoft Edge"),
        "firefox.exe" => Some("Mozilla Firefox"),
        "brave.exe" => Some("Brave"),
        _ => None,
    }
}

pub fn enumerate_browsers() -> Vec<BrowserProcess> {
    let mut entries: Vec<(u32, u32, String)> = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return Vec::new();
        };
        let mut pe = PROCESSENTRY32W::default();
        pe.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snapshot, &mut pe).is_ok() {
            loop {
                let len = pe
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(pe.szExeFile.len());
                let name = String::from_utf16_lossy(&pe.szExeFile[..len]);
                let lower = name.to_ascii_lowercase();
                if friendly_browser_name(&lower).is_some() {
                    entries.push((pe.th32ProcessID, pe.th32ParentProcessID, lower));
                }
                if Process32NextW(snapshot, &mut pe).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }

    let mut pids_by_name: HashMap<&str, HashSet<u32>> = HashMap::new();
    for (pid, _, name) in &entries {
        pids_by_name.entry(name.as_str()).or_default().insert(*pid);
    }

    let mut roots: Vec<BrowserProcess> = entries
        .iter()
        .filter(|(_, parent_pid, name)| {
            !pids_by_name
                .get(name.as_str())
                .is_some_and(|set| set.contains(parent_pid))
        })
        .filter_map(|(pid, _, name)| {
            let friendly = friendly_browser_name(name)?;
            Some(BrowserProcess {
                pid: *pid,
                exe_name: name.clone(),
                display_name: format!("{friendly} (PID {pid})"),
            })
        })
        .collect();

    roots.sort_by(|a, b| a.display_name.cmp(&b.display_name).then(a.pid.cmp(&b.pid)));
    roots
}

fn is_process_alive(pid: u32) -> bool {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut exit_code).is_ok();
        let _ = CloseHandle(handle);
        ok && exit_code == STILL_ACTIVE.0 as u32
    }
}

/// Anti-aliased streaming downmixer + resampler to 16 kHz mono f32.
pub struct AudioResampler {
    src_rate: u32,
    channels: usize,
    dst_rate: u32,
    ratio: f64,
    phase: f64,
    fir_taps: Vec<f32>,
    history: Vec<f32>,
    mono_buf: Vec<f32>,
}

impl AudioResampler {
    pub fn new(src_rate: u32, channels: u16, dst_rate: u32) -> Self {
        let ch = channels.max(1) as usize;
        let ratio = src_rate as f64 / dst_rate as f64;
        let fir_taps = if src_rate > dst_rate {
            design_lowpass_fir(15, (dst_rate as f32 * 0.45) / src_rate as f32)
        } else {
            vec![1.0]
        };
        let history = vec![0.0; fir_taps.len()];
        Self {
            src_rate,
            channels: ch,
            dst_rate,
            ratio,
            phase: 0.0,
            fir_taps,
            history,
            mono_buf: Vec::new(),
        }
    }

    pub fn push_f32_interleaved(&mut self, samples: &[f32], out: &mut Vec<f32>) {
        let ch = self.channels;
        let frames = samples.len() / ch;
        self.mono_buf.clear();
        self.mono_buf.reserve(frames);
        let inv_ch = 1.0 / ch as f32;
        for frame in samples.chunks_exact(ch) {
            let sum: f32 = frame.iter().copied().sum();
            self.mono_buf.push((sum * inv_ch).clamp(-1.0, 1.0));
        }
        self.resample_mono_into(out);
    }

    pub fn push_i16_interleaved(&mut self, samples: &[i16], out: &mut Vec<f32>) {
        let ch = self.channels;
        let frames = samples.len() / ch;
        self.mono_buf.clear();
        self.mono_buf.reserve(frames);
        let scale = 1.0 / (32768.0 * ch as f32);
        for frame in samples.chunks_exact(ch) {
            let sum: f32 = frame.iter().map(|&s| s as f32).sum();
            self.mono_buf.push((sum * scale).clamp(-1.0, 1.0));
        }
        self.resample_mono_into(out);
    }

    fn resample_mono_into(&mut self, out: &mut Vec<f32>) {
        if self.mono_buf.is_empty() {
            return;
        }

        if self.src_rate == self.dst_rate {
            out.extend_from_slice(&self.mono_buf);
            return;
        }

        // Apply low-pass FIR when downsampling to prevent aliasing.
        let mut filtered = Vec::with_capacity(self.mono_buf.len());
        if self.fir_taps.len() > 1 {
            let tap_count = self.fir_taps.len();
            for i in 0..self.mono_buf.len() {
                let sample = self.mono_buf[i];
                self.history.remove(0);
                self.history.push(sample);
                let mut acc = 0.0f32;
                for (t, h) in self.fir_taps.iter().zip(self.history.iter().rev()) {
                    acc += t * h;
                }
                filtered.push(acc);
            }
            let _ = tap_count;
        } else {
            filtered.extend_from_slice(&self.mono_buf);
        }

        let len = filtered.len();
        while self.phase < len as f64 {
            let idx = self.phase.floor() as usize;
            let frac = (self.phase - idx as f64) as f32;
            let s0 = filtered[idx];
            let s1 = if idx + 1 < len { filtered[idx + 1] } else { s0 };
            out.push(s0 + (s1 - s0) * frac);
            self.phase += self.ratio;
        }
        self.phase -= len as f64;
        if self.phase < 0.0 {
            self.phase = 0.0;
        }
    }
}

fn design_lowpass_fir(taps: usize, cutoff_normalized: f32) -> Vec<f32> {
    let mid = (taps - 1) as f32 / 2.0;
    let mut coeffs = Vec::with_capacity(taps);
    let mut sum = 0.0f32;
    for i in 0..taps {
        let n = i as f32 - mid;
        let sinc = if n.abs() < 1e-6 {
            2.0 * cutoff_normalized
        } else {
            (2.0 * PI * cutoff_normalized * n).sin() / (PI * n)
        };
        // Hamming window
        let window = 0.54 - 0.46 * (2.0 * PI * i as f32 / (taps - 1) as f32).cos();
        let val = sinc * window;
        coeffs.push(val);
        sum += val;
    }
    if sum.abs() > 1e-6 {
        for c in &mut coeffs {
            *c /= sum;
        }
    }
    coeffs
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct LoopbackCompletionHandler {
    tx: mpsc::SyncSender<WinResult<IAudioClient>>,
}

impl IAgileObject_Impl for LoopbackCompletionHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for LoopbackCompletionHandler_Impl {
    fn ActivateCompleted(
        &self,
        activation_operation: Option<&IActivateAudioInterfaceAsyncOperation>,
    ) -> WinResult<()> {
        let result = (|| -> WinResult<IAudioClient> {
            let op = activation_operation
                .ok_or_else(|| windows::core::Error::from(HRESULT(-2147467259i32)))?;
            let mut activate_hr = HRESULT(0);
            let mut activated: Option<windows::core::IUnknown> = None;
            unsafe {
                op.GetActivateResult(&mut activate_hr, &mut activated)?;
            }
            activate_hr.ok()?;
            let unk = activated
                .ok_or_else(|| windows::core::Error::from(HRESULT(-2147467259i32)))?;
            unk.cast::<IAudioClient>()
        })();
        let _ = self.tx.try_send(result);
        Ok(())
    }
}

fn activate_process_loopback(pid: u32) -> Result<IAudioClient> {
    let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    #[repr(C)]
    struct RawBlobPropVariant {
        vt: u16,
        reserved1: u16,
        reserved2: u16,
        reserved3: u16,
        cb_size: u32,
        p_blob_data: *mut u8,
    }
    const _: () = assert!(size_of::<RawBlobPropVariant>() == size_of::<PROPVARIANT>());

    let raw_propvar = RawBlobPropVariant {
        vt: VT_BLOB.0,
        reserved1: 0,
        reserved2: 0,
        reserved3: 0,
        cb_size: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        p_blob_data: (&mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast::<u8>(),
    };

    let (tx, rx) = mpsc::sync_channel(1);
    let handler: IActivateAudioInterfaceCompletionHandler = LoopbackCompletionHandler { tx }.into();

    let _op = unsafe {
        let propvar_ref: &PROPVARIANT = &*(&raw_propvar as *const RawBlobPropVariant).cast();
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(propvar_ref),
            &handler,
        )
        .context("ActivateAudioInterfaceAsync failed for process loopback")?
    };

    let client = rx
        .recv_timeout(Duration::from_secs(5))
        .context("Timed out waiting for WASAPI process loopback activation")?
        .context("WASAPI process loopback activation returned an error")?;
    Ok(client)
}

fn make_waveformat(sample_rate: u32, channels: u16, is_float: bool) -> WAVEFORMATEX {
    let bits: u16 = if is_float { 32 } else { 16 };
    let block_align = channels * (bits / 8);
    WAVEFORMATEX {
        wFormatTag: if is_float {
            WAVE_FORMAT_IEEE_FLOAT
        } else {
            WAVE_FORMAT_PCM
        },
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * block_align as u32,
        nBlockAlign: block_align,
        wBitsPerSample: bits,
        cbSize: 0,
    }
}

#[derive(Debug)]
pub enum CaptureEvent {
    Started(u32),
    ProcessExited(u32),
    Error(String),
}

pub struct CaptureHandle {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl CaptureHandle {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

pub fn spawn_capture_thread(
    target_pid: u32,
    audio_tx: mpsc::SyncSender<Vec<f32>>,
    event_tx: mpsc::Sender<CaptureEvent>,
) -> CaptureHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);

    let join = thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }

        let mut notified_started = false;
        while !stop_flag.load(Ordering::Relaxed) {
            if !is_process_alive(target_pid) {
                log_info(format!("Target browser PID {target_pid} exited."));
                let _ = event_tx.send(CaptureEvent::ProcessExited(target_pid));
                break;
            }

            match run_capture_session(target_pid, &stop_flag, &audio_tx, &mut notified_started, &event_tx) {
                Ok(()) => break,
                Err(err) => {
                    let msg = format!("{err:#}");
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    log_error(format!("WASAPI loopback interrupted: {msg}; retrying..."));
                    if !is_process_alive(target_pid) {
                        let _ = event_tx.send(CaptureEvent::ProcessExited(target_pid));
                        break;
                    }
                    thread::sleep(Duration::from_millis(500));
                }
            }
        }

        unsafe {
            CoUninitialize();
        }
    });

    CaptureHandle {
        stop,
        join: Some(join),
    }
}

fn run_capture_session(
    target_pid: u32,
    stop: &AtomicBool,
    audio_tx: &mpsc::SyncSender<Vec<f32>>,
    notified_started: &mut bool,
    event_tx: &mpsc::Sender<CaptureEvent>,
) -> Result<()> {
    let client = activate_process_loopback(target_pid)?;

    // Process loopback IAudioClient does NOT implement GetMixFormat() (returns E_NOTIMPL).
    // Microsoft's official ApplicationLoopback sample passes AUTOCONVERTPCM so WASAPI converts
    // from the device's native mix format to our requested WAVEFORMATEX cleanly.
    let base_flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
    let convert_flags = base_flags
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    let mut is_float = true;
    let mut used_autoconvert = true;
    let wfx_float = make_waveformat(48_000, 2, true);
    let init_res = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            convert_flags,
            0,
            0,
            &wfx_float,
            None,
        )
    };
    if let Err(float_conv_err) = init_res {
        log_info(format!(
            "Float32 AUTOCONVERTPCM loopback init failed ({float_conv_err}), trying plain f32..."
        ));
        used_autoconvert = false;
        let plain_float_res = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                base_flags,
                0,
                0,
                &wfx_float,
                None,
            )
        };
        if let Err(float_err) = plain_float_res {
            log_info(format!(
                "Float32 loopback init failed ({float_err}), falling back to 16-bit PCM"
            ));
            is_float = false;
            used_autoconvert = true;
            let wfx_pcm = make_waveformat(48_000, 2, false);
            unsafe {
                client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        convert_flags,
                        0,
                        0,
                        &wfx_pcm,
                        None,
                    )
                    .context("IAudioClient::Initialize failed for float32 and PCM16")?;
            }
        }
    }

    let event_handle = unsafe {
        CreateEventW(None, false, false, None).context("CreateEventW failed for WASAPI")?
    };
    let res = (|| -> Result<()> {
        unsafe {
            client
                .SetEventHandle(event_handle)
                .context("IAudioClient::SetEventHandle failed")?;
            let capture: IAudioCaptureClient = client
                .GetService()
                .context("IAudioClient::GetService(IAudioCaptureClient) failed")?;
            client.Start().context("IAudioClient::Start failed")?;

            if !*notified_started {
                *notified_started = true;
                let _ = event_tx.send(CaptureEvent::Started(target_pid));
            }
            log_info(format!(
                "WASAPI process loopback capturing PID {target_pid} (48kHz 2ch {}, autoconvert={used_autoconvert})",
                if is_float { "f32" } else { "i16" }
            ));

            let mut resampler = AudioResampler::new(48_000, 2, TARGET_SAMPLE_RATE);
            let mut out_16k = Vec::with_capacity(1600);
            let mut pending: Vec<f32> = Vec::with_capacity(3200);
            let mut idle_ticks = 0u32;
            let mut had_active_audio = false;
            let mut synth_silence_ticks = 0u32;
            let mut stat_pkts = 0u64;
            let mut stat_active = 0u64;
            let mut stat_peak = 0.0f32;
            let mut stat_sent = 0u64;
            let mut stat_dropped = 0u64;
            let mut last_stat = Instant::now();

            while !stop.load(Ordering::Relaxed) {
                let _wait = WaitForSingleObject(event_handle, 40);
                // Always poll GetNextPacketSize on both WAIT_OBJECT_0 and timeout so missed
                // event signals can never stall loopback capture.
                let mut got_any_packet = false;
                loop {
                    let pkt_size = match capture.GetNextPacketSize() {
                        Ok(n) => n,
                        Err(e)
                            if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                                || e.code() == AUDCLNT_E_SERVICE_NOT_RUNNING =>
                        {
                            let _ = client.Stop();
                            bail!("Audio device invalidated ({})", e.code().0);
                        }
                        Err(e) => return Err(e).context("GetNextPacketSize failed"),
                    };
                    if pkt_size == 0 {
                        break;
                    }
                    got_any_packet = true;
                    stat_pkts += 1;

                    let mut data_ptr: *mut u8 = std::ptr::null_mut();
                    let mut frames: u32 = 0;
                    let mut flags: u32 = 0;
                    let hr = capture.GetBuffer(
                        &mut data_ptr,
                        &mut frames,
                        &mut flags,
                        None,
                        None,
                    );
                    if let Err(e) = hr {
                        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED
                            || e.code() == AUDCLNT_E_SERVICE_NOT_RUNNING
                        {
                            let _ = client.Stop();
                            bail!("Audio device invalidated during GetBuffer");
                        }
                        return Err(e).context("GetBuffer failed");
                    }

                    let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                    out_16k.clear();
                    if frames > 0 {
                        if silent || data_ptr.is_null() {
                            let est_16k = (frames as usize) / 3;
                            out_16k.resize(est_16k, 0.0);
                        } else if is_float {
                            let sample_count = frames as usize * 2;
                            let slice = std::slice::from_raw_parts(
                                data_ptr as *const f32,
                                sample_count,
                            );
                            resampler.push_f32_interleaved(slice, &mut out_16k);
                        } else {
                            let sample_count = frames as usize * 2;
                            let slice = std::slice::from_raw_parts(
                                data_ptr as *const i16,
                                sample_count,
                            );
                            resampler.push_i16_interleaved(slice, &mut out_16k);
                        }
                    }
                    let _ = capture.ReleaseBuffer(frames);

                    let pkt_peak = out_16k.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
                    if pkt_peak > 0.002 {
                        stat_active += 1;
                        if pkt_peak > stat_peak {
                            stat_peak = pkt_peak;
                        }
                        had_active_audio = true;
                        synth_silence_ticks = 0;
                    }

                    if !out_16k.is_empty() {
                        pending.extend_from_slice(&out_16k);
                    }
                }

                if got_any_packet {
                    idle_ticks = 0;
                } else {
                    // When the browser stops rendering audio during a pause, WASAPI stops
                    // delivering loopback packets. Feed 40 ms of silence (up to ~4 s) so
                    // TinyASR's Silero VAD and end-of-turn head flush the open utterance.
                    if had_active_audio && synth_silence_ticks < 100 {
                        synth_silence_ticks += 1;
                        pending.resize(pending.len() + 640, 0.0);
                    }
                    idle_ticks += 1;
                    if idle_ticks >= 25 {
                        idle_ticks = 0;
                        if !is_process_alive(target_pid) {
                            let _ = client.Stop();
                            let _ = event_tx.send(CaptureEvent::ProcessExited(target_pid));
                            return Ok(());
                        }
                    }
                }

                while pending.len() >= 1600 {
                    let chunk: Vec<f32> = pending.drain(..1600).collect();
                    match audio_tx.try_send(chunk) {
                        Ok(()) => stat_sent += 1,
                        Err(_) => stat_dropped += 1,
                    }
                }

                if last_stat.elapsed() >= Duration::from_secs(5) {
                    log_info(format!(
                        "[AUDIO] pkts={stat_pkts} active_pkts={stat_active} peak={stat_peak:.3} sent_chunks={stat_sent} dropped={stat_dropped}"
                    ));
                    stat_pkts = 0;
                    stat_active = 0;
                    stat_peak = 0.0;
                    stat_sent = 0;
                    stat_dropped = 0;
                    last_stat = Instant::now();
                }
            }

            let _ = client.Stop();
            Ok(())
        }
    })();

    unsafe {
        let _ = CloseHandle(event_handle);
    }
    if let Err(ref e) = res {
        let _ = event_tx.send(CaptureEvent::Error(format!("{e:#}")));
    }
    res
}

pub fn smoke_test_activate(pid: u32) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let result = (|| -> Result<()> {
        let client = activate_process_loopback(pid)?;
        let wfx_float = make_waveformat(48_000, 2, true);
        unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    0,
                    0,
                    &wfx_float,
                    None,
                )
                .context("IAudioClient::Initialize smoke test failed")?;
        }
        Ok(())
    })();
    unsafe {
        CoUninitialize();
    }
    result
}

pub fn diag_capture_seconds(pid: u32, secs: u64) -> Result<(u64, u64, f32)> {
    let (audio_tx, audio_rx) = mpsc::sync_channel::<Vec<f32>>(128);
    let (ev_tx, _ev_rx) = mpsc::channel();
    let handle = spawn_capture_thread(pid, audio_tx, ev_tx);
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut chunks = 0u64;
    let mut active = 0u64;
    let mut max_peak = 0.0f32;
    while Instant::now() < deadline {
        if let Ok(chunk) = audio_rx.recv_timeout(Duration::from_millis(100)) {
            chunks += 1;
            let p = chunk.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            if p > 0.002 {
                active += 1;
            }
            if p > max_peak {
                max_peak = p;
            }
        }
    }
    handle.stop();
    Ok((chunks, active, max_peak))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_48k_stereo_sine_to_16k_mono() {
        let src_rate = 48_000u32;
        let frames = 48_000usize; // 1 second
        let freq = 440.0f32;
        let mut stereo = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let s = (2.0 * PI * freq * i as f32 / src_rate as f32).sin() * 0.5;
            stereo.push(s);
            stereo.push(s);
        }

        let mut resampler = AudioResampler::new(src_rate, 2, TARGET_SAMPLE_RATE);
        let mut out = Vec::new();
        resampler.push_f32_interleaved(&stereo, &mut out);

        assert!((out.len() as isize - 16_000).abs() <= 4, "len={}", out.len());
        let peak = out
            .iter()
            .skip(100)
            .map(|x| x.abs())
            .fold(0.0f32, f32::max);
        assert!(peak > 0.42 && peak < 0.58, "unexpected peak={peak}");

        // Count upward zero crossings in 1s -> should be ~440 Hz
        let crossings = out
            .windows(2)
            .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
            .count();
        assert!(
            (crossings as isize - 440).abs() <= 3,
            "unexpected zero crossings={crossings}"
        );
    }

    #[test]
    fn downmixes_i16_silence_and_phase_continuity() {
        let mut resampler = AudioResampler::new(48_000, 2, TARGET_SAMPLE_RATE);
        let mut out = Vec::new();
        let zeros = vec![0i16; 9600]; // 0.1s stereo
        resampler.push_i16_interleaved(&zeros, &mut out);
        assert!((out.len() as isize - 1600).abs() <= 2);
        assert!(out.iter().all(|&s| s == 0.0));
    }
}
