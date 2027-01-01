use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tinyasr::{Event, Models, Options, Session, Transcription, Vad, VadState, Word};

use crate::assets::AssetPaths;
use crate::logging::{log_error, log_info};

const ASR_THREADS: usize = 4;
const SAMPLE_RATE: f32 = 16_000.0;

pub const VAD_CHUNK: usize = 512; // 32 ms at 16 kHz
const VAD_ON: f32 = 0.45;
const VAD_OFF: f32 = 0.30;
const PREROLL_FRAMES: usize = 8; // ~256 ms
const MIN_VOICED_FRAMES: usize = 6; // ~192 ms (drop brief clicks/noise blips)
const MIN_PAUSE_CUT_VOICED: usize = 10; // ~320 ms voiced before a pause cut
const SILENCE_CUT_FRAMES: usize = 11; // ~352 ms silence triggers a clean Pause cut
const TRAILING_PAD_FRAMES: usize = 5; // ~160 ms silence padding appended to end
const MAX_SEG_FRAMES: usize = 175; // ~5.6 s hard cap for continuous speech / BGM
const DIP_SEARCH_WINDOW: usize = 50; // ~1.6 s lookback from end when hard-capping
const DIP_KEEP_TAIL: usize = 6; // ~192 ms minimum kept for next segment

// Hybrid live streaming parameters (tinyasr::Session::push requires multiples of 640 samples)
const SESSION_FRAME_SAMPLES: usize = 640; // 40 ms
const SESSION_FEED_SAMPLES: usize = 2560; // 160 ms (4 * 640)
const PARTIAL_MIN_SPEECH_MS: u64 = 1_200;
const PARTIAL_INTERVAL_MS: u64 = 1_500;
const PARTIAL_CLAUSE_INTERVAL_MS: u64 = 900;
const PARTIAL_MIN_CHARS: usize = 8;
const PARTIAL_MIN_DELTA_CHARS: usize = 8;
const PARTIAL_CLAUSE_DELTA_CHARS: usize = 6;
const MAX_PARTIALS_PER_SEG: usize = 2;

pub fn load_japanese_models(assets: &AssetPaths) -> Result<(Arc<Models>, Arc<Vad>)> {
    let mut models = Models::load_file(&assets.ja_tzf, &assets.silero_vad)
        .map_err(|e| anyhow::anyhow!("Failed to load TinyASR models: {e}"))?;
    models.set_threads(ASR_THREADS);
    let langs = models.langs();
    log_info(format!(
        "Loaded TinyASR models (threads={ASR_THREADS}, langs={langs:?}, chunk_ms={})",
        models.chunk_ms()
    ));
    if !langs.iter().any(|l| l.eq_ignore_ascii_case("ja")) {
        bail!("Loaded TinyASR model does not include Japanese ('ja'): {langs:?}");
    }

    let vad_bytes = std::fs::read(&assets.silero_vad)
        .with_context(|| format!("Failed to read Silero VAD model: {}", assets.silero_vad.display()))?;
    let vad = Vad::from_onnx(&vad_bytes)
        .map_err(|e| anyhow::anyhow!("Failed to load Silero VAD ONNX: {e}"))?;

    Ok((Arc::new(models), Arc::new(vad)))
}

fn is_ascii_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

fn clean_ja_punctuation(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev: Option<char> = None;
    for ch in s.trim().chars() {
        if ch == '.' && matches!(prev, Some('。' | '？' | '！')) {
            continue;
        }
        out.push(ch);
        prev = Some(ch);
    }
    out.trim().to_string()
}

fn join_word_slice<'a>(words: impl IntoIterator<Item = &'a Word>) -> String {
    let mut out = String::new();
    for word in words {
        let t = word.text.trim();
        if t.is_empty() {
            continue;
        }
        if !out.is_empty() && !word.join {
            let prev = out.chars().last();
            let next = t.chars().next();
            if let (Some(p), Some(n)) = (prev, next)
                && is_ascii_word_char(p)
                && is_ascii_word_char(n)
            {
                out.push(' ');
            }
        }
        out.push_str(t);
    }
    clean_ja_punctuation(&out)
}

/// Reconstruct clean Japanese dialogue text from TinyASR words.
/// Avoids injecting artificial ASCII spaces between Japanese/CJK characters.
pub fn join_japanese_words(words: &[Word]) -> String {
    join_word_slice(words.iter())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsrUtterance {
    pub seg_id: u64,
    pub text: String,
    pub is_final: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutReason {
    Pause,
    EnergyDip,
}

#[derive(Debug, Clone)]
pub struct SpeechSegment {
    pub samples: Vec<f32>,
    pub duration_secs: f32,
    pub reason: CutReason,
}

struct FrameEntry {
    samples: [f32; VAD_CHUNK],
    rms: f32,
    prob: f32,
    voiced: bool,
}

fn frame_rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = frame.iter().map(|s| s * s).sum();
    (sum_sq / frame.len() as f32).sqrt()
}

/// Short-window Silero VAD speech segmenter (3–5.6 s) modeled after offline subtitling tools:
/// - Cuts promptly on >= ~350 ms pauses/breaths.
/// - For continuous speech or heavy BGM, cuts at the lowest-energy dip in the last ~1.6 s
///   and preserves the remaining tail seamlessly for the next segment.
pub struct VadSegmenter {
    in_speech: bool,
    was_voiced: bool,
    preroll: VecDeque<[f32; VAD_CHUNK]>,
    active: Vec<FrameEntry>,
    voiced_count: usize,
    consec_silence: usize,
}

impl VadSegmenter {
    pub fn new() -> Self {
        Self {
            in_speech: false,
            was_voiced: false,
            preroll: VecDeque::with_capacity(PREROLL_FRAMES),
            active: Vec::with_capacity(MAX_SEG_FRAMES + 4),
            voiced_count: 0,
            consec_silence: 0,
        }
    }

    pub fn in_speech(&self) -> bool {
        self.in_speech
    }

    pub fn active_samples(&self) -> Vec<f32> {
        let mut out = Vec::with_capacity(self.active.len() * VAD_CHUNK);
        for entry in &self.active {
            out.extend_from_slice(&entry.samples);
        }
        out
    }

    pub fn reset(&mut self) {
        self.in_speech = false;
        self.was_voiced = false;
        self.preroll.clear();
        self.active.clear();
        self.voiced_count = 0;
        self.consec_silence = 0;
    }

    fn reset_to_idle(&mut self) {
        self.in_speech = false;
        self.preroll.clear();
        self.active.clear();
        self.voiced_count = 0;
        self.consec_silence = 0;
    }

    pub fn push_frame(&mut self, frame: &[f32], prob: f32) -> Option<SpeechSegment> {
        debug_assert_eq!(frame.len(), VAD_CHUNK);
        let mut arr = [0.0f32; VAD_CHUNK];
        let copy_len = frame.len().min(VAD_CHUNK);
        arr[..copy_len].copy_from_slice(&frame[..copy_len]);

        let rms = frame_rms(&arr);
        let voiced = prob > VAD_ON || (self.was_voiced && prob > VAD_OFF);
        self.was_voiced = voiced;

        if !self.in_speech {
            if voiced {
                self.in_speech = true;
                self.active.clear();
                for pre in self.preroll.drain(..) {
                    self.active.push(FrameEntry {
                        rms: frame_rms(&pre),
                        samples: pre,
                        prob: 0.0,
                        voiced: false,
                    });
                }
                self.active.push(FrameEntry {
                    samples: arr,
                    rms,
                    prob,
                    voiced: true,
                });
                self.voiced_count = 1;
                self.consec_silence = 0;
            } else {
                if self.preroll.len() >= PREROLL_FRAMES {
                    self.preroll.pop_front();
                }
                self.preroll.push_back(arr);
            }
            return None;
        }

        // Currently in speech.
        self.active.push(FrameEntry {
            samples: arr,
            rms,
            prob,
            voiced,
        });
        if voiced {
            self.voiced_count += 1;
            self.consec_silence = 0;
        } else {
            self.consec_silence += 1;
        }

        // Case 1: Pause cut after ~352 ms of silence.
        if self.consec_silence >= SILENCE_CUT_FRAMES {
            if self.voiced_count < MIN_VOICED_FRAMES {
                self.reset_to_idle();
                return None;
            }
            if self.voiced_count >= MIN_PAUSE_CUT_VOICED
                || self.consec_silence >= SILENCE_CUT_FRAMES + 4
            {
                let excess_silence = self.consec_silence.saturating_sub(TRAILING_PAD_FRAMES);
                let keep_end = self.active.len().saturating_sub(excess_silence);
                let mut samples = Vec::with_capacity((keep_end + 1) * VAD_CHUNK);
                for f in &self.active[..keep_end] {
                    samples.extend_from_slice(&f.samples);
                }
                let duration_secs = samples.len() as f32 / SAMPLE_RATE;
                self.reset_to_idle();
                return Some(SpeechSegment {
                    samples,
                    duration_secs,
                    reason: CutReason::Pause,
                });
            }
        }

        // Case 2: Continuous speech / BGM reached max duration -> cut at lowest-energy dip.
        if self.active.len() >= MAX_SEG_FRAMES {
            let start_idx = self.active.len().saturating_sub(DIP_SEARCH_WINDOW);
            let end_idx = self.active.len().saturating_sub(DIP_KEEP_TAIL);
            let mut best_i = end_idx.saturating_sub(1);
            let mut best_score = f32::INFINITY;

            for i in start_idx..end_idx {
                let lo = i.saturating_sub(1);
                let hi = (i + 1).min(self.active.len() - 1);
                let mut sum_rms = 0.0f32;
                let count = (hi - lo + 1) as f32;
                for j in lo..=hi {
                    sum_rms += self.active[j].rms;
                }
                let avg_rms = sum_rms / count;
                let score = avg_rms * (1.0 + 0.5 * self.active[i].prob);
                if score < best_score {
                    best_score = score;
                    best_i = i;
                }
            }

            let cut_idx = (best_i + 1).min(self.active.len());
            let mut samples = Vec::with_capacity((cut_idx + TRAILING_PAD_FRAMES) * VAD_CHUNK);
            for f in &self.active[..cut_idx] {
                samples.extend_from_slice(&f.samples);
            }
            samples.resize(samples.len() + TRAILING_PAD_FRAMES * VAD_CHUNK, 0.0);
            let duration_secs = (cut_idx * VAD_CHUNK) as f32 / SAMPLE_RATE;

            self.active.drain(..cut_idx);
            self.voiced_count = self.active.iter().filter(|f| f.voiced).count();
            self.consec_silence = self.active.iter().rev().take_while(|f| !f.voiced).count();
            self.in_speech = !self.active.is_empty();

            return Some(SpeechSegment {
                samples,
                duration_secs,
                reason: CutReason::EnergyDip,
            });
        }

        None
    }
}

pub fn transcribe_segment(models: &Models, samples: &[f32]) -> Result<String> {
    let mut t = Transcription::new(models, "ja", 2)
        .map_err(|e| anyhow::anyhow!("Transcription::new('ja') failed: {e}"))?;
    t.push(samples);
    t.finish();
    let mut all_words = Vec::new();
    for chunk_words in t {
        all_words.extend(chunk_words);
    }
    Ok(join_japanese_words(&all_words))
}

struct SubtitleQueueState {
    finals: VecDeque<AsrUtterance>,
    latest_partial: Option<AsrUtterance>,
    closed: bool,
}

/// Prioritized queue for live subtitle translation:
/// - Final utterances sit in a bounded FIFO (dropping oldest final on overflow).
/// - Partial hypotheses occupy a single overwriting slot and are only popped when no final is waiting.
pub struct SubtitleQueue {
    cap: usize,
    inner: Mutex<SubtitleQueueState>,
    cv: Condvar,
}

impl SubtitleQueue {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            inner: Mutex::new(SubtitleQueueState {
                finals: VecDeque::with_capacity(cap),
                latest_partial: None,
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    pub fn push(&self, item: AsrUtterance) -> Option<AsrUtterance> {
        let mut guard = self.inner.lock().unwrap();
        if guard.closed {
            return None;
        }
        if item.is_final {
            if let Some(p) = guard.latest_partial.as_ref()
                && p.seg_id <= item.seg_id
            {
                guard.latest_partial = None;
            }
            let dropped = if guard.finals.len() >= self.cap {
                guard.finals.pop_front()
            } else {
                None
            };
            guard.finals.push_back(item);
            self.cv.notify_one();
            dropped
        } else {
            guard.latest_partial = Some(item);
            self.cv.notify_one();
            None
        }
    }

    pub fn pop(&self) -> Option<AsrUtterance> {
        let mut guard = self.inner.lock().unwrap();
        loop {
            if let Some(f) = guard.finals.pop_front() {
                return Some(f);
            }
            if let Some(p) = guard.latest_partial.take() {
                return Some(p);
            }
            if guard.closed {
                return None;
            }
            guard = self.cv.wait(guard).unwrap();
        }
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.finals.clear();
        guard.latest_partial = None;
    }

    pub fn close(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.closed = true;
        self.cv.notify_all();
    }
}

pub struct AsrHandle {
    stop: Arc<AtomicBool>,
    reset: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl AsrHandle {
    pub fn reset_session(&self) {
        self.reset.store(true, Ordering::SeqCst);
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for AsrHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn new_live_session(models: &Models) -> Option<Session<'_>> {
    let opt = Options {
        beam: 2,
        low_cpu: true,
        ..Default::default()
    };
    match Session::new(models, "ja", opt) {
        Ok(s) => Some(s),
        Err(err) => {
            log_error(format!("TinyASR Session::new('ja') failed: {err}"));
            None
        }
    }
}

fn strip_partial_ellipsis(s: &str) -> String {
    let mut cur = s.trim();
    loop {
        if let Some(stripped) = cur.strip_suffix("...") {
            cur = stripped.trim_end();
        } else if let Some(stripped) = cur.strip_suffix('…') {
            cur = stripped.trim_end();
        } else {
            break;
        }
    }
    cur.to_string()
}

fn ends_with_ja_clause_punct(s: &str) -> bool {
    matches!(
        s.trim_end().chars().last(),
        Some('、' | '。' | '？' | '！' | '?' | '!')
    )
}

fn should_emit_partial(
    live_text: &str,
    last_emitted: &str,
    speech_elapsed: Duration,
    since_last_emit: Duration,
    partials_emitted: usize,
) -> bool {
    if partials_emitted >= MAX_PARTIALS_PER_SEG {
        return false;
    }
    if speech_elapsed < Duration::from_millis(PARTIAL_MIN_SPEECH_MS) {
        return false;
    }
    let live_chars = live_text.chars().count();
    if live_chars < PARTIAL_MIN_CHARS || live_text == last_emitted {
        return false;
    }
    if last_emitted.is_empty() {
        return true;
    }
    let last_chars = last_emitted.chars().count();
    let grown = live_chars.saturating_sub(last_chars);
    if ends_with_ja_clause_punct(live_text) {
        since_last_emit >= Duration::from_millis(PARTIAL_CLAUSE_INTERVAL_MS)
            && grown >= PARTIAL_CLAUSE_DELTA_CHARS
    } else {
        since_last_emit >= Duration::from_millis(PARTIAL_INTERVAL_MS)
            && grown >= PARTIAL_MIN_DELTA_CHARS
    }
}

pub fn spawn_asr_thread(
    models: Arc<Models>,
    vad: Arc<Vad>,
    audio_rx: mpsc::Receiver<Vec<f32>>,
    text_queue: Arc<SubtitleQueue>,
) -> AsrHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let reset = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let reset_flag = Arc::clone(&reset);

    let join = thread::spawn(move || {
        let mut vad_state = VadState::new();
        let mut segmenter = VadSegmenter::new();
        let mut pcm_buf: Vec<f32> = Vec::with_capacity(VAD_CHUNK * 4);

        let mut live_session: Option<Session<'_>> = None;
        let mut session_buf: Vec<f32> = Vec::with_capacity(SESSION_FEED_SAMPLES * 4);
        let mut committed_in_seg: Vec<Word> = Vec::new();
        let mut latest_open: Vec<Word> = Vec::new();
        let mut seg_id: u64 = 1;
        let mut seg_started_at: Option<Instant> = None;
        let mut last_partial_emit: Instant = Instant::now();
        let mut last_emitted_partial = String::new();
        let mut partials_emitted: usize = 0;

        let clear_live_state =
            |live_session: &mut Option<Session<'_>>,
             session_buf: &mut Vec<f32>,
             committed_in_seg: &mut Vec<Word>,
             latest_open: &mut Vec<Word>,
             seg_started_at: &mut Option<Instant>,
             last_emitted_partial: &mut String,
             partials_emitted: &mut usize| {
                *live_session = None;
                session_buf.clear();
                committed_in_seg.clear();
                latest_open.clear();
                *seg_started_at = None;
                last_emitted_partial.clear();
                *partials_emitted = 0;
            };

        while !stop_flag.load(Ordering::Relaxed) {
            if reset_flag.swap(false, Ordering::SeqCst) {
                log_info("Resetting Silero VAD segmenter and live ASR session.");
                vad_state = VadState::new();
                segmenter.reset();
                pcm_buf.clear();
                clear_live_state(
                    &mut live_session,
                    &mut session_buf,
                    &mut committed_in_seg,
                    &mut latest_open,
                    &mut seg_started_at,
                    &mut last_emitted_partial,
                    &mut partials_emitted,
                );
                seg_id += 1;
            }

            match audio_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => {
                    pcm_buf.extend_from_slice(&chunk);
                    while pcm_buf.len() >= VAD_CHUNK {
                        let frame: [f32; VAD_CHUNK] = pcm_buf[..VAD_CHUNK].try_into().unwrap();
                        pcm_buf.drain(..VAD_CHUNK);

                        let was_in_speech = segmenter.in_speech();
                        let prob = vad.chunk(&mut vad_state, &frame);
                        let seg_opt = segmenter.push_frame(&frame, prob);
                        let now_in_speech = segmenter.in_speech();

                        if let Some(seg) = seg_opt {
                            let t0 = Instant::now();
                            let line = match seg.reason {
                                CutReason::Pause => {
                                    let mut from_session = String::new();
                                    if let Some(mut sess) = live_session.take() {
                                        if !session_buf.is_empty() {
                                            for ev in sess.push(&session_buf) {
                                                match ev {
                                                    Event::Commit(ws) => {
                                                        committed_in_seg.extend(ws)
                                                    }
                                                    Event::Replace(ws) => committed_in_seg = ws,
                                                    Event::Partial { .. } | Event::Eou { .. } => {}
                                                }
                                            }
                                            session_buf.clear();
                                        }
                                        for ev in sess.finish() {
                                            match ev {
                                                Event::Commit(ws) => committed_in_seg.extend(ws),
                                                Event::Replace(ws) => committed_in_seg = ws,
                                                Event::Partial { .. } | Event::Eou { .. } => {}
                                            }
                                        }
                                        from_session = join_japanese_words(&committed_in_seg);
                                    }
                                    if from_session.is_empty() && seg.duration_secs >= 0.4 {
                                        match transcribe_segment(&models, &seg.samples) {
                                            Ok(l) => l,
                                            Err(err) => {
                                                log_error(format!(
                                                    "TinyASR pause fallback decode failed: {err:#}"
                                                ));
                                                String::new()
                                            }
                                        }
                                    } else {
                                        from_session
                                    }
                                }
                                CutReason::EnergyDip => {
                                    live_session = None;
                                    session_buf.clear();
                                    committed_in_seg.clear();
                                    match transcribe_segment(&models, &seg.samples) {
                                        Ok(l) => l,
                                        Err(err) => {
                                            log_error(format!(
                                                "TinyASR energy-dip decode failed: {err:#}"
                                            ));
                                            String::new()
                                        }
                                    }
                                }
                            };

                            if !line.is_empty() {
                                let decode_ms = t0.elapsed().as_millis();
                                log_info(format!(
                                    "[ASR final] seg={seg_id} dur={:.1}s reason={:?} decode={}ms ja=\"{line}\"",
                                    seg.duration_secs, seg.reason, decode_ms
                                ));
                                if let Some(dropped) = text_queue.push(AsrUtterance {
                                    seg_id,
                                    text: line,
                                    is_final: true,
                                }) {
                                    log_info(format!(
                                        "Translator busy; dropped oldest final utterance (seg={}): {}",
                                        dropped.seg_id, dropped.text
                                    ));
                                }
                            }

                            seg_id += 1;
                            clear_live_state(
                                &mut live_session,
                                &mut session_buf,
                                &mut committed_in_seg,
                                &mut latest_open,
                                &mut seg_started_at,
                                &mut last_emitted_partial,
                                &mut partials_emitted,
                            );

                            // If EnergyDip preserved tail speech, immediately seed a fresh session.
                            if segmenter.in_speech() {
                                live_session = new_live_session(&models);
                                session_buf = segmenter.active_samples();
                                let now = Instant::now();
                                seg_started_at = Some(now);
                                last_partial_emit = now;
                            }
                            continue;
                        }

                        // Noise blip discarded by VAD segmenter.
                        if was_in_speech && !now_in_speech {
                            clear_live_state(
                                &mut live_session,
                                &mut session_buf,
                                &mut committed_in_seg,
                                &mut latest_open,
                                &mut seg_started_at,
                                &mut last_emitted_partial,
                                &mut partials_emitted,
                            );
                            continue;
                        }

                        // Speech onset: create fresh live session and seed with pre-roll + onset frame.
                        if !was_in_speech && now_in_speech {
                            live_session = new_live_session(&models);
                            session_buf = segmenter.active_samples();
                            committed_in_seg.clear();
                            latest_open.clear();
                            let now = Instant::now();
                            seg_started_at = Some(now);
                            last_partial_emit = now;
                            last_emitted_partial.clear();
                            partials_emitted = 0;
                        } else if now_in_speech {
                            session_buf.extend_from_slice(&frame);
                        }

                        // Stream audio into live Session in multiples of 640 samples and emit calm, stable-only partials.
                        if now_in_speech
                            && session_buf.len() >= SESSION_FEED_SAMPLES
                            && let Some(sess) = live_session.as_mut()
                        {
                            let feed_len =
                                (session_buf.len() / SESSION_FRAME_SAMPLES) * SESSION_FRAME_SAMPLES;
                            let to_feed: Vec<f32> = session_buf.drain(..feed_len).collect();
                            let mut saw_commit = false;
                            let mut saw_partial = false;
                            for ev in sess.push(&to_feed) {
                                match ev {
                                    Event::Commit(ws) => {
                                        committed_in_seg.extend(ws);
                                        saw_commit = true;
                                    }
                                    Event::Replace(ws) => {
                                        committed_in_seg = ws;
                                        saw_commit = true;
                                    }
                                    Event::Partial { open, .. } => {
                                        latest_open = open;
                                        saw_partial = true;
                                    }
                                    Event::Eou { .. } => {}
                                }
                            }
                            if saw_commit && !saw_partial {
                                latest_open.clear();
                            }

                            let live_text = strip_partial_ellipsis(&join_word_slice(
                                committed_in_seg.iter().chain(latest_open.iter()),
                            ));
                            let speech_elapsed = seg_started_at
                                .map(|s| s.elapsed())
                                .unwrap_or(Duration::ZERO);
                            if should_emit_partial(
                                &live_text,
                                &last_emitted_partial,
                                speech_elapsed,
                                last_partial_emit.elapsed(),
                                partials_emitted,
                            ) {
                                partials_emitted += 1;
                                log_info(format!(
                                    "[ASR partial] seg={seg_id} n={partials_emitted} ja=\"{live_text}\""
                                ));
                                text_queue.push(AsrUtterance {
                                    seg_id,
                                    text: live_text.clone(),
                                    is_final: false,
                                });
                                last_emitted_partial = live_text;
                                last_partial_emit = Instant::now();
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        text_queue.close();
    });

    AsrHandle {
        stop,
        reset,
        join: Some(join),
    }
}

pub fn self_test_load_and_feed(assets: &AssetPaths) -> Result<()> {
    let (models, vad) = load_japanese_models(assets)?;
    let mut vad_state = VadState::new();
    let mut segmenter = VadSegmenter::new();
    let silence = vec![0.0f32; VAD_CHUNK];
    for _ in 0..32 {
        let p = vad.chunk(&mut vad_state, &silence);
        let _ = segmenter.push_frame(&silence, p);
    }
    let _ = transcribe_segment(&models, &vec![0.0f32; 16_000])?;

    let mut sess = Session::new(
        &models,
        "ja",
        Options {
            beam: 2,
            low_cpu: true,
            ..Default::default()
        },
    )
    .map_err(|e| anyhow::anyhow!("Session::new('ja') failed: {e}"))?;
    let _ = sess.push(&vec![0.0f32; 16_000]);
    let _ = sess.finish();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(text: &str, join: bool) -> Word {
        Word {
            text: text.to_string(),
            start: 0.0,
            end: 0.2,
            join,
        }
    }

    fn utt(seg_id: u64, text: &str, is_final: bool) -> AsrUtterance {
        AsrUtterance {
            seg_id,
            text: text.to_string(),
            is_final,
        }
    }

    #[test]
    fn joins_japanese_without_spurious_spaces() {
        let words = vec![
            w("今日", false),
            w("は", false),
            w("いい", false),
            w("天気", true),
            w("ですね。", true),
        ];
        assert_eq!(join_japanese_words(&words), "今日はいい天気ですね。");
    }

    #[test]
    fn preserves_space_between_ascii_words() {
        let words = vec![w("Hello", false), w("world", false), w("テスト", false)];
        assert_eq!(join_japanese_words(&words), "Hello worldテスト");
    }

    #[test]
    fn strips_stray_ascii_period_after_japanese_punctuation() {
        let words = vec![w("取られてます。", false), w(".", true)];
        assert_eq!(join_japanese_words(&words), "取られてます。");
    }

    #[test]
    fn subtitle_queue_prioritizes_finals_and_overwrites_partials() {
        let q = SubtitleQueue::new(2);
        // Multiple partials overwrite the single slot.
        assert_eq!(q.push(utt(1, "p1", false)), None);
        assert_eq!(q.push(utt(1, "p2", false)), None);
        // Final for seg 1 clears stale partial for seg 1.
        assert_eq!(q.push(utt(1, "f1", true)), None);
        // Newer partial for seg 2 is kept behind final f1.
        assert_eq!(q.push(utt(2, "p3", false)), None);
        q.close();

        assert_eq!(q.pop(), Some(utt(1, "f1", true)));
        assert_eq!(q.pop(), Some(utt(2, "p3", false)));
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn subtitle_queue_drops_oldest_final_on_overflow() {
        let q = SubtitleQueue::new(2);
        assert_eq!(q.push(utt(1, "f1", true)), None);
        assert_eq!(q.push(utt(2, "f2", true)), None);
        assert_eq!(q.push(utt(3, "f3", true)), Some(utt(1, "f1", true)));
        // Stale partial for seg 2 is dropped when final seg 4 arrives.
        assert_eq!(q.push(utt(2, "stale", false)), None);
        assert_eq!(q.push(utt(4, "f4", true)), Some(utt(2, "f2", true)));
        q.close();

        assert_eq!(q.pop(), Some(utt(3, "f3", true)));
        assert_eq!(q.pop(), Some(utt(4, "f4", true)));
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn vad_segmenter_cuts_on_pause_with_preroll_and_drops_blips() {
        let mut seg = VadSegmenter::new();
        let quiet = vec![0.0f32; VAD_CHUNK];
        let loud = vec![0.25f32; VAD_CHUNK];

        // Short 3-frame noise blip (< MIN_VOICED_FRAMES) followed by silence -> discarded.
        for _ in 0..3 {
            assert!(seg.push_frame(&loud, 0.9).is_none());
        }
        for _ in 0..15 {
            assert!(seg.push_frame(&quiet, 0.05).is_none());
        }

        // Seed pre-roll then speak 20 frames (~640 ms) then pause.
        for _ in 0..PREROLL_FRAMES {
            assert!(seg.push_frame(&quiet, 0.05).is_none());
        }
        for _ in 0..20 {
            assert!(seg.push_frame(&loud, 0.9).is_none());
        }
        let mut emitted = None;
        for _ in 0..SILENCE_CUT_FRAMES {
            if let Some(s) = seg.push_frame(&quiet, 0.05) {
                emitted = Some(s);
                break;
            }
        }
        let s = emitted.expect("expected Pause segment");
        assert_eq!(s.reason, CutReason::Pause);
        // Should include pre-roll (8) + speech (20) + trailing pad (5) = 33 frames.
        assert_eq!(
            s.samples.len(),
            (PREROLL_FRAMES + 20 + TRAILING_PAD_FRAMES) * VAD_CHUNK
        );
    }

    #[test]
    fn strip_partial_ellipsis_removes_trailing_dots() {
        assert_eq!(strip_partial_ellipsis("今日はいい天気..."), "今日はいい天気");
        assert_eq!(strip_partial_ellipsis("今日はいい天気… "), "今日はいい天気");
        assert_eq!(strip_partial_ellipsis("待って......"), "待って");
        assert_eq!(strip_partial_ellipsis("そのまま。"), "そのまま。");
    }

    #[test]
    fn should_emit_partial_enforces_calm_gating() {
        let d = Duration::from_millis;

        // Too early (< 1200 ms) or too short (< 8 chars)
        assert!(!should_emit_partial("今日はいい天気ですね", "", d(1199), d(1500), 0));
        assert!(!should_emit_partial("今日はいい天", "", d(1300), d(1500), 0));

        // First partial allowed once >= 1200 ms and >= 8 chars
        let p1 = "今日はいい天気です"; // 9 chars
        assert!(should_emit_partial(p1, "", d(1200), d(0), 0));

        // Minor revisions / retractions without growth are ignored
        assert!(!should_emit_partial("今日は良い天気です", p1, d(3000), d(2000), 1));
        assert!(!should_emit_partial("今日はいい天気で", p1, d(3000), d(2000), 1));

        // Clause punctuation allows faster update (900 ms + >= 6 new chars)
        let p_clause = "今日はいい天気ですね、最高だ！"; // 15 chars (+6)
        assert!(!should_emit_partial(p_clause, p1, d(2500), d(899), 1));
        assert!(should_emit_partial(p_clause, p1, d(2500), d(900), 1));

        // Without clause punctuation requires 1500 ms + >= 8 new chars
        let p_plain_7 = "今日はいい天気ですね本当に最高だ"; // 16 chars (+7)
        let p_plain_8 = "今日はいい天気ですね本当に最高だよ"; // 17 chars (+8)
        assert!(!should_emit_partial(p_plain_7, p1, d(3000), d(2000), 1));
        assert!(!should_emit_partial(p_plain_8, p1, d(3000), d(1499), 1));
        assert!(should_emit_partial(p_plain_8, p1, d(3000), d(1500), 1));

        // Cap at MAX_PARTIALS_PER_SEG (2)
        assert!(!should_emit_partial(
            "今日はいい天気ですね本当に最高だよこれからも",
            p1,
            d(4500),
            d(2500),
            2
        ));
    }

    #[test]
    fn vad_segmenter_cuts_continuous_speech_at_energy_dip_without_losing_tail() {
        let mut seg = VadSegmenter::new();
        let loud = vec![0.3f32; VAD_CHUNK];
        let dip = vec![0.01f32; VAD_CHUNK];
        let mut emitted = None;

        // Place a clear energy dip at frame index 145 (inside [125..169] search window).
        for i in 0..MAX_SEG_FRAMES {
            let frame = if (144..=146).contains(&i) {
                &dip
            } else {
                &loud
            };
            let prob = if (144..=146).contains(&i) { 0.35 } else { 0.9 };
            if let Some(s) = seg.push_frame(frame, prob) {
                emitted = Some(s);
                break;
            }
        }

        let s = emitted.expect("expected EnergyDip segment at max duration");
        assert_eq!(s.reason, CutReason::EnergyDip);
        // Cut should happen right around the dip (144..=146), not blindly at 175.
        assert!(
            s.duration_secs > 4.5 && s.duration_secs < 4.9,
            "unexpected cut duration: {:.3}s",
            s.duration_secs
        );
        // Kept tail must stay in speech with remaining voiced frames preserved.
        assert!(seg.in_speech());
        assert!(seg.active_samples().len() >= DIP_KEEP_TAIL * VAD_CHUNK);
    }
}
