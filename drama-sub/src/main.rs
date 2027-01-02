#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod asr_tinyasr;
mod assets;
mod audio_wasapi;
mod logging;
mod translator_plamo;
mod ui_overlay;

use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};

use crate::asr_tinyasr::{AsrHandle, SubtitleQueue, load_japanese_models, spawn_asr_thread};
use crate::assets::{inspect_exe_footer, resolve_assets, verify_bundle_hash};
use crate::audio_wasapi::{CaptureEvent, CaptureHandle, enumerate_browsers, spawn_capture_thread};
use crate::logging::{log_error, log_info, set_echo_stderr};
use crate::translator_plamo::PlamoTranslator;
use crate::ui_overlay::{UiCommand, UiMessage, run_overlay};

const PARTIAL_HOLD_AFTER_FINAL_MS: u64 = 1_200;

fn normalize_for_dedup(s: &str) -> String {
    s.trim()
        .trim_end_matches(|c: char| {
            matches!(c, '。' | '、' | '？' | '！' | '?' | '!' | '.' | '…')
                || c.is_whitespace()
        })
        .to_string()
}

struct CliArgs {
    dev_assets: Option<PathBuf>,
    list_browsers: bool,
    self_test: bool,
    verify_bundle: bool,
    test_translate: bool,
    bootstrap: bool,
    force_cpu: bool,
    no_translator: bool,
    demo_subtitle: Option<String>,
    smoke_ui_ms: Option<u64>,
}

fn parse_args() -> Result<CliArgs> {
    let mut cfg = CliArgs {
        dev_assets: None,
        list_browsers: false,
        self_test: false,
        verify_bundle: false,
        test_translate: false,
        bootstrap: false,
        force_cpu: false,
        no_translator: false,
        demo_subtitle: None,
        smoke_ui_ms: None,
    };

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dev-assets" => {
                cfg.dev_assets = Some(PathBuf::from(
                    args.next().context("--dev-assets requires a directory")?,
                ));
            }
            "--list-browsers" => cfg.list_browsers = true,
            "--self-test" => cfg.self_test = true,
            "--verify-bundle" => cfg.verify_bundle = true,
            "--test-translate" => cfg.test_translate = true,
            "--bootstrap" => cfg.bootstrap = true,
            "--cpu" => cfg.force_cpu = true,
            "--no-translator" => cfg.no_translator = true,
            "--demo-subtitle" => {
                cfg.demo_subtitle = Some(args.next().context("--demo-subtitle requires text")?);
            }
            "--smoke-ui-ms" => {
                let raw = args.next().context("--smoke-ui-ms requires milliseconds")?;
                cfg.smoke_ui_ms = Some(raw.parse().context("invalid --smoke-ui-ms value")?);
            }
            other => bail!("Unknown argument: {other}"),
        }
    }
    Ok(cfg)
}

fn attach_parent_console_if_needed() {
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn run_cli_list_browsers() {
    let browsers = enumerate_browsers();
    if browsers.is_empty() {
        println!("No supported browser root processes found (chrome, msedge, firefox, brave).");
    } else {
        println!("Detected browser root processes ({}):", browsers.len());
        for b in browsers {
            println!("  {} [{}]", b.display_name, b.exe_name);
        }
    }
}

fn run_cli_verify_bundle() -> Result<()> {
    let exe_path = std::env::current_exe()?;
    match inspect_exe_footer(&exe_path)? {
        Some(_) => {
            let footer = verify_bundle_hash(&exe_path)?;
            println!(
                "Bundle OK: payload_start={}, payload_len={} bytes, sha256={}",
                footer.payload_start,
                footer.payload_len,
                footer.sha256_hex()
            );
            Ok(())
        }
        None => {
            println!("No embedded PE-overlay bundle present in {}", exe_path.display());
            Ok(())
        }
    }
}

fn run_cli_test_translate(dev_assets: Option<&std::path::Path>, force_cpu: bool) -> Result<()> {
    println!("=== drama-sub PLaMo 3 Translate 0.8B test ===");
    let assets = resolve_assets(dev_assets, true, |msg| println!("[assets] {msg}"))?;
    let t0 = Instant::now();
    let mut translator = PlamoTranslator::start(&assets, force_cpu)?;
    println!(
        "Started llama-server ({}) in {:.2}s",
        translator.backend_label(),
        t0.elapsed().as_secs_f32()
    );

    let tp = Instant::now();
    let partial_zh = translator.translate_partial("今日はいい天気")?;
    println!(
        "Partial: JA=\"今日はいい天気\" -> ZH=\"{partial_zh}\" ({} ms)",
        tp.elapsed().as_millis()
    );
    if partial_zh.is_empty() {
        translator.stop();
        bail!("Empty partial translation returned");
    }

    for (idx, line) in [
        "おはようございます。今日はいい天気ですね。",
        "ええ、本当に気持ちいい朝ですね。",
        "1つ目はフレームが大きすぎると結構ずれ落ちやすくなっちゃいます。",
    ]
    .iter()
    .enumerate()
    {
        let ts = Instant::now();
        let zh = translator.translate_final(line)?;
        println!(
            "Final {}: JA=\"{line}\" -> ZH=\"{zh}\" ({} ms)",
            idx + 1,
            ts.elapsed().as_millis()
        );
        if zh.is_empty() {
            translator.stop();
            bail!("Empty translation returned for final {}", idx + 1);
        }
    }

    translator.stop();
    println!("Translation test PASSED.");
    Ok(())
}

fn run_cli_bootstrap(no_translator: bool) -> Result<()> {
    println!("=== drama-sub bootstrap (official upstream downloads) ===");
    let assets = assets::bootstrap_assets(!no_translator, |msg| println!("[bootstrap] {msg}"))?;
    println!("Runtime root : {}", assets.root.display());
    println!("ja.tzf       : {}", assets.ja_tzf.display());
    println!("silero_vad   : {}", assets.silero_vad.display());
    if !no_translator {
        println!("plamo_gguf   : {}", assets.plamo_gguf.display());
        println!("llama_server : {}", assets.llama_server.display());
    }
    println!("Bootstrap OK.");
    Ok(())
}

fn run_cli_self_test(dev_assets: Option<&std::path::Path>) -> Result<()> {
    println!("=== drama-sub self-test ===");
    let assets = resolve_assets(dev_assets, true, |msg| println!("[assets] {msg}"))?;
    println!("Assets root  : {}", assets.root.display());
    println!("ja.tzf       : {}", assets.ja_tzf.display());
    println!("silero_vad   : {}", assets.silero_vad.display());
    println!("plamo_gguf   : {}", assets.plamo_gguf.display());
    println!("llama_server : {}", assets.llama_server.display());

    let browsers = enumerate_browsers();
    println!("Browsers     : {} root process(es)", browsers.len());
    for b in &browsers {
        println!("  - {}", b.display_name);
    }

    println!("Loading TinyASR ('ja', 4 threads) and exercising VAD + Session...");
    asr_tinyasr::self_test_load_and_feed(&assets)?;
    println!("TinyASR OK.");

    if let Some(first) = browsers.first() {
        println!(
            "Testing WASAPI process loopback activation on {}...",
            first.display_name
        );
        match audio_wasapi::smoke_test_activate(first.pid) {
            Ok(()) => {
                println!("WASAPI process loopback activation OK.");
                if let Ok((chunks, active, peak)) = audio_wasapi::diag_capture_seconds(first.pid, 2) {
                    println!(
                        "WASAPI 2s sample: chunks={chunks} active_chunks={active} max_peak={peak:.3}"
                    );
                }
            }
            Err(err) => println!("WASAPI process loopback warning: {err:#}"),
        }
    } else {
        println!("WASAPI smoke test skipped (no browser process running).");
    }

    println!("Self-test PASSED.");
    Ok(())
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let tname = thread.name().unwrap_or("<unnamed>");
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic payload".to_string()
        };
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());
        log_error(format!("PANIC on thread '{tname}' at {loc}: {payload}"));
    }));
}

fn main() -> Result<()> {
    install_panic_hook();
    let args = parse_args()?;
    let cli_mode = args.list_browsers
        || args.self_test
        || args.verify_bundle
        || args.test_translate
        || args.bootstrap;
    if cli_mode {
        attach_parent_console_if_needed();
        set_echo_stderr(true);
    }

    if args.list_browsers {
        run_cli_list_browsers();
        return Ok(());
    }
    if args.verify_bundle {
        return run_cli_verify_bundle();
    }
    if args.bootstrap {
        return run_cli_bootstrap(args.no_translator);
    }
    if args.test_translate {
        return run_cli_test_translate(args.dev_assets.as_deref(), args.force_cpu);
    }
    if args.self_test {
        return run_cli_self_test(args.dev_assets.as_deref());
    }

    log_info("Starting drama-sub UI");

    let dev_assets = args.dev_assets.clone();
    let force_cpu = args.force_cpu;
    let no_translator = args.no_translator;
    let smoke_ui_ms = args.smoke_ui_ms;

    // Shared shutdown handles cleaned up after the Win32 message loop ends.
    let capture_slot: Arc<Mutex<Option<CaptureHandle>>> = Arc::new(Mutex::new(None));
    let asr_slot: Arc<Mutex<Option<AsrHandle>>> = Arc::new(Mutex::new(None));
    let trans_join_slot: Arc<Mutex<Option<JoinHandle<()>>>> = Arc::new(Mutex::new(None));

    let capture_slot_bg = Arc::clone(&capture_slot);
    let asr_slot_bg = Arc::clone(&asr_slot);
    let trans_join_bg = Arc::clone(&trans_join_slot);

    let initial_subtitle = args.demo_subtitle.clone();

    run_overlay(initial_subtitle, smoke_ui_ms, move |ui, cmd_rx| {
        if smoke_ui_ms.is_some() {
            ui.status("Smoke Test OK");
            return;
        }

        thread::spawn(move || {
            let require_translator = !no_translator;
            let ui_progress = ui.clone();
            let assets = match resolve_assets(dev_assets.as_deref(), require_translator, |msg| {
                ui_progress.status(msg);
                log_info(msg);
            }) {
                Ok(a) => a,
                Err(err) => {
                    let msg = format!("{err:#}");
                    log_error(format!("Asset loading failed: {msg}"));
                    ui.error(msg);
                    return;
                }
            };

            ui.status("Loading Japanese ASR...");
            let (asr_models, vad) = match load_japanese_models(&assets) {
                Ok(m) => m,
                Err(err) => {
                    let msg = format!("{err:#}");
                    log_error(format!("TinyASR load failed: {msg}"));
                    ui.error(msg);
                    return;
                }
            };

            let (audio_tx, audio_rx) = mpsc::sync_channel::<Vec<f32>>(128);
            let sub_queue = Arc::new(SubtitleQueue::new(2));
            let reset_history = Arc::new(AtomicBool::new(false));
            let (cap_ev_tx, cap_ev_rx) = mpsc::channel::<CaptureEvent>();

            let asr_handle = spawn_asr_thread(asr_models, vad, audio_rx, Arc::clone(&sub_queue));
            *asr_slot_bg.lock().unwrap() = Some(asr_handle);

            // Start PLaMo 3 Translate 0.8B llama-server (unless --no-translator).
            let translator = if no_translator {
                log_info("Translator disabled (--no-translator).");
                None
            } else {
                let status_msg = if force_cpu {
                    "Starting PLaMo 0.8B (CPU)..."
                } else {
                    "Starting & warming up PLaMo 0.8B..."
                };
                ui.status(status_msg);
                let t0 = Instant::now();
                match PlamoTranslator::start(&assets, force_cpu) {
                    Ok(t) => {
                        log_info(format!(
                            "PLaMo 0.8B translator ready ({}) in {:.2}s",
                            t.backend_label(),
                            t0.elapsed().as_secs_f32()
                        ));
                        Some(t)
                    }
                    Err(err) => {
                        let msg = format!("{err:#}");
                        log_error(format!("PLaMo translator start failed: {msg}"));
                        ui.error(msg);
                        None
                    }
                }
            };

            // Translator worker thread (joined on shutdown so PlamoTranslator::drop cleans up llama-server).
            let ui_trans = ui.clone();
            let sub_queue_worker = Arc::clone(&sub_queue);
            let reset_history_worker = Arc::clone(&reset_history);
            let trans_handle = thread::spawn(move || {
                let mut translator = translator;
                let mut consecutive_errors = 0u32;
                let mut last_final_seg_id: u64 = 0;
                let mut last_final_shown_at: Option<Instant> = None;
                let mut last_shown_zh = String::new();
                let mut last_shown_seg_id: u64 = 0;
                let mut last_partial_for_seg: Option<(u64, String, String)> = None;

                while let Some(utt) = sub_queue_worker.pop() {
                    if reset_history_worker.swap(false, Ordering::SeqCst) {
                        if let Some(t) = translator.as_mut() {
                            t.reset_history();
                        }
                        last_shown_zh.clear();
                        last_final_shown_at = None;
                        last_partial_for_seg = None;
                    }
                    if !utt.is_final && utt.seg_id <= last_final_seg_id {
                        continue;
                    }

                    // Reading grace period: let viewer finish reading the previous Final subtitle.
                    if !utt.is_final
                        && utt.seg_id != last_shown_seg_id
                        && last_final_shown_at.is_some_and(|t| {
                            t.elapsed() < Duration::from_millis(PARTIAL_HOLD_AFTER_FINAL_MS)
                        })
                    {
                        log_info(format!(
                            "[ZH partial skipped: reading hold] seg={}",
                            utt.seg_id
                        ));
                        continue;
                    }

                    let norm_ja = normalize_for_dedup(&utt.text);

                    // Reuse already-displayed Partial when Final differs only by trailing punctuation.
                    if utt.is_final
                        && let Some((p_seg, p_norm_ja, p_zh)) = last_partial_for_seg.as_ref()
                        && *p_seg == utt.seg_id
                        && *p_norm_ja == norm_ja
                    {
                        let reused_zh = p_zh.clone();
                        if let Some(t) = translator.as_mut() {
                            t.record_history(&utt.text, &reused_zh);
                        }
                        last_final_seg_id = last_final_seg_id.max(utt.seg_id);
                        last_final_shown_at = Some(Instant::now());
                        last_partial_for_seg = None;
                        log_info(format!(
                            "[ZH final reused partial] seg={} {reused_zh}",
                            utt.seg_id
                        ));
                        continue;
                    }

                    match translator.as_mut() {
                        Some(t) => {
                            let ts = Instant::now();
                            let res = if utt.is_final {
                                t.translate_final(&utt.text)
                            } else {
                                t.translate_partial(&utt.text)
                            };
                            match res {
                                Ok(zh) => {
                                    consecutive_errors = 0;
                                    if utt.is_final {
                                        last_final_seg_id = last_final_seg_id.max(utt.seg_id);
                                        last_partial_for_seg = None;
                                    }
                                    if !zh.is_empty() {
                                        let kind = if utt.is_final { "final" } else { "partial" };
                                        log_info(format!(
                                            "[ZH {kind} {}ms] seg={} {zh}",
                                            ts.elapsed().as_millis(),
                                            utt.seg_id
                                        ));
                                        let same_seg = utt.seg_id == last_shown_seg_id;
                                        let norm_zh = normalize_for_dedup(&zh);
                                        let skip_redraw = zh == last_shown_zh
                                            || (same_seg
                                                && norm_zh == normalize_for_dedup(&last_shown_zh));
                                        if utt.is_final {
                                            last_final_shown_at = Some(Instant::now());
                                            last_shown_seg_id = utt.seg_id;
                                        } else {
                                            last_partial_for_seg =
                                                Some((utt.seg_id, norm_ja, zh.clone()));
                                        }
                                        if !skip_redraw {
                                            last_shown_zh = zh.clone();
                                            last_shown_seg_id = utt.seg_id;
                                            ui_trans.subtitle(zh);
                                        }
                                    }
                                }
                                Err(err) => {
                                    consecutive_errors += 1;
                                    log_error(format!("Translation failed: {err:#}"));
                                    if consecutive_errors >= 2 {
                                        ui_trans.error(
                                            "Translation failed (check tray > View Log)",
                                        );
                                    }
                                }
                            }
                        }
                        None => {
                            let kind = if utt.is_final { "final" } else { "partial" };
                            log_info(format!(
                                "[JA {kind} (translator off)] seg={} {}",
                                utt.seg_id, utt.text
                            ));
                        }
                    }
                }
                if let Some(mut t) = translator {
                    t.stop();
                }
            });
            *trans_join_bg.lock().unwrap() = Some(trans_handle);

            // Capture event monitor thread
            let ui_cap = ui.clone();
            thread::spawn(move || {
                while let Ok(ev) = cap_ev_rx.recv() {
                    match ev {
                        CaptureEvent::Started(pid) => {
                            ui_cap.status(format!("Listening (PID {pid})"));
                        }
                        CaptureEvent::ProcessExited(pid) => {
                            ui_cap.send(UiMessage::SelectedBrowser(None));
                            ui_cap.status(format!("Browser PID {pid} exited"));
                        }
                        CaptureEvent::Error(e) => {
                            log_error(format!("Capture error: {e}"));
                            ui_cap.status("Reconnecting audio...");
                        }
                    }
                }
            });

            // Helper to switch capture target
            let start_capture = |pid: u32| {
                if let Some(old) = capture_slot_bg.lock().unwrap().take() {
                    old.stop();
                }
                if let Some(asr) = asr_slot_bg.lock().unwrap().as_ref() {
                    asr.reset_session();
                }
                sub_queue.clear();
                reset_history.store(true, Ordering::SeqCst);
                let handle = spawn_capture_thread(pid, audio_tx.clone(), cap_ev_tx.clone());
                *capture_slot_bg.lock().unwrap() = Some(handle);
                ui.send(UiMessage::SelectedBrowser(Some(pid)));
                ui.status(format!("Listening (PID {pid})"));
            };

            // Auto-attach to the first running browser if available.
            let browsers = enumerate_browsers();
            if let Some(first) = browsers.first() {
                log_info(format!("Auto-selecting {}", first.display_name));
                start_capture(first.pid);
            } else {
                ui.status("Ready — select browser from tray");
            }

            // Command loop from UI / tray menu
            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    UiCommand::SelectBrowser(pid) => {
                        log_info(format!("User selected browser PID {pid}"));
                        start_capture(pid);
                    }
                    UiCommand::PauseCapture => {
                        if let Some(old) = capture_slot_bg.lock().unwrap().take() {
                            old.stop();
                        }
                        ui.send(UiMessage::SelectedBrowser(None));
                        ui.status("Paused");
                    }
                    UiCommand::Exit => break,
                }
            }

            thread::sleep(Duration::from_millis(50));
        });
    })?;

    if let Some(cap) = capture_slot.lock().unwrap().take() {
        cap.stop();
    }
    if let Some(asr) = asr_slot.lock().unwrap().take() {
        asr.stop();
    }
    if let Some(trans_join) = trans_join_slot.lock().unwrap().take() {
        let _ = trans_join.join();
    }
    log_info("drama-sub exited cleanly.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::normalize_for_dedup;

    #[test]
    fn normalize_for_dedup_ignores_trailing_punct() {
        assert_eq!(
            normalize_for_dedup("今日はいい天気"),
            normalize_for_dedup("今日はいい天気。")
        );
        assert_eq!(
            normalize_for_dedup("真的嗎？！ "),
            normalize_for_dedup("真的嗎…")
        );
    }
}
