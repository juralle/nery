use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};
use tauri::{Emitter, Manager, State};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use super::clips::{self, Engine, Seg};
use super::{
    OUR_WINDOWS, broadcast_state, cloud, get_setting, init_db, privacy_blocks, require_window,
    set_setting, textproc,
};

const MODEL_BASE_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main";

/// Multilingual models (the old base.en could only do English). Quantized, so
/// downloads and RAM stay small.
///   fast - 60 MB   quickest, least accurate
///   balanced - 180 MB  good accuracy, runs fine on most CPUs   (default)
///   best - 570 MB  large-v3-turbo, most accurate, needs a fast CPU

fn model_file(choice: &str) -> &'static str {
    match choice {
        "fast" => "ggml-base-q5_1.bin",
        "best" => "ggml-large-v3-turbo-q5_0.bin",
        _ => "ggml-small-q5_1.bin",
    }
}
const WHISPER_RATE: u32 = 16_000;
const NO_SPEECH_MAX: f32 = 0.6;

// --- Speech segmentation (voice activity detection) -------------------------
// Instead of cutting audio every N seconds (which splits words and sentences),
// we listen for speech and cut at natural pauses.
const FRAME_MS: usize = 30;
const MIN_ABS_RMS: f32 = 0.0025; // quietest level ever treated as speech
const NOISE_MULT: f32 = 2.5; // speech = this many times louder than the background
const START_FRAMES: usize = 2; // ~60 ms of speech to start a segment (ignores clicks)
const PRE_ROLL_FRAMES: usize = 10; // keep ~300 ms before speech so first words aren't clipped
const END_SILENCE_FRAMES: usize = 30; // ~0.9 s of quiet ends a segment
const SHORT_END_SILENCE_FRAMES: usize = 13; // ~0.4 s once a segment is already long
const LONG_SEG_FRAMES: usize = 500; // ~15 s
const MAX_SEG_FRAMES: usize = 900; // ~27 s hard limit (Whisper handles 30 s)
const MIN_SPEECH_FRAMES: usize = 8; // ~240 ms of actual speech, else ignore
const TAIL_KEEP_FRAMES: usize = 10; // ~300 ms of trailing quiet kept

#[derive(Default)]
pub struct AudioState {
    pub running: AtomicBool,
}

fn model_path(app: &tauri::AppHandle, file: &str) -> PathBuf {
    app.path()
        .app_local_data_dir()
        .unwrap()
        .join("models")
        .join(file)
}

async fn ensure_whisper_model(app: &tauri::AppHandle, file: &str) -> Result<PathBuf, String> {
    use std::io::Write;

    let path = model_path(app, file);
    if path.exists() {
        return Ok(path);
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let part = path.with_extension("bin.part");

    let mut res = reqwest::Client::new()
        .get(format!("{MODEL_BASE_URL}/{file}"))
        .send()
        .await
        .map_err(|e| format!("download: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("download failed: {}", res.status()));
    }
    let total = res.content_length().unwrap_or(0);

    let mut file = std::fs::File::create(&part).map_err(|e| e.to_string())?;
    let mut done: u64 = 0;
    let mut last = Instant::now() - Duration::from_secs(1);

    while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        file.write_all(&chunk).map_err(|e| e.to_string())?;
        done += chunk.len() as u64;
        if last.elapsed() >= Duration::from_millis(200) {
            last = Instant::now();
            let _ = app.emit(
                "audio-model-progress",
                serde_json::json!({ "completed": done, "total": total }),
            );
        }
    }
    file.flush().map_err(|e| e.to_string())?;
    drop(file);

    if total > 0 && done != total {
        let _ = std::fs::remove_file(&part);
        return Err("speech model download was incomplete".into());
    }
    // Sanity check: a real model is tens of MB and never an HTML/JSON error page.
    {
        use std::io::Read;
        let mut head = [0u8; 1];
        let ok = std::fs::metadata(&part)
            .map(|m| m.len() >= 10_000_000)
            .unwrap_or(false)
            && std::fs::File::open(&part)
                .and_then(|mut f| f.read_exact(&mut head))
                .is_ok()
            && head[0] != b'<'
            && head[0] != b'{';
        if !ok {
            let _ = std::fs::remove_file(&part);
            return Err("speech model download looked invalid, try again".into());
        }
    }
    std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
    let _ = app.emit(
        "audio-model-progress",
        serde_json::json!({ "completed": total, "total": total }),
    );
    Ok(path)
}

fn audio_source(app: &tauri::AppHandle) -> String {
    init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "audio_source"))
        .unwrap_or_else(|| "mic".to_string())
}

fn audio_model_choice(app: &tauri::AppHandle) -> String {
    init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "audio_model"))
        .unwrap_or_else(|| "balanced".to_string())
}

fn audio_language(app: &tauri::AppHandle) -> String {
    init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "audio_language"))
        .unwrap_or_else(|| "auto".to_string())
}

fn save_audio_enabled(app: &tauri::AppHandle) -> bool {
    init_db(app)
        .ok()
        .and_then(|c| get_setting(&c, "save_audio"))
        .as_deref()
        == Some("1")
}

fn build_stream<T>(
    device: &cpal::Device,
    cfg: &cpal::StreamConfig,
    channels: usize,
    sink: Arc<Mutex<Vec<f32>>>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    device.build_input_stream(
        cfg,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            if let Ok(mut buf) = sink.lock() {
                for frame in data.chunks(channels) {
                    let sum: f32 = frame.iter().map(|s| (*s).to_sample::<f32>()).sum();
                    buf.push(sum / channels as f32);
                }
            }
        },
        |e| eprintln!("audio stream error: {e}"),
        None,
    )
}

fn resample_16k(input: &[f32], from: u32) -> Vec<f32> {
    if from == WHISPER_RATE {
        return input.to_vec();
    }
    let ratio = from as f64 / WHISPER_RATE as f64;
    let out_len = (input.len() as f64 / ratio) as usize;
    (0..out_len)
        .map(|i| {
            let start = (i as f64 * ratio) as usize;
            let end = (((i + 1) as f64 * ratio).ceil() as usize).min(input.len());
            let slice =
                &input[start.min(end.saturating_sub(1))..end.max(start + 1).min(input.len())];
            slice.iter().sum::<f32>() / slice.len().max(1) as f32
        })
        .collect()
}

const JUNK_PHRASES: &[&str] = &[
    "thanks for watching",
    "thank you for watching",
    "thank you so much for watching",
    "please subscribe",
    "like and subscribe",
    "subtitles by",
    "amara.org",
    "untertitel",
    "sous-titres",
    "sous-titrage",
    "subtítulos",
    "subtitulos",
    "gracias por ver",
    "merci d'avoir regardé",
    "danke fürs zuschauen",
    "vielen dank fürs zuschauen",
    "ご視聴ありがとうございました",
    "字幕",
    "시청해 주셔서 감사합니다",
    "спасибо за просмотр",
    "продолжение следует",
    "www.mooji.org",
];

fn is_looping(words: &[&str]) -> bool {
    if words.len() < 6 {
        return false;
    }
    let mut uniq: Vec<&str> = words.to_vec();
    uniq.sort_unstable();
    uniq.dedup();
    if (uniq.len() as f32) / (words.len() as f32) < 0.25 {
        return true;
    }
    words.windows(5).any(|w| w.iter().all(|x| *x == w[0]))
}

fn clean(text: &str) -> String {
    let s = text.trim();
    let l = s.to_lowercase();
    let letters: String = l
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect();
    let letters = letters.trim();
    let words: Vec<&str> = letters.split_whitespace().collect();

    let is_tag = (l.starts_with('[') && l.ends_with(']'))
        || (l.starts_with('(') && l.ends_with(')'))
        || l.contains('♪');
    let short_junk = ["you", "thank you", "thanks", "bye"];
    let has_junk_phrase = s.chars().count() < 90 && JUNK_PHRASES.iter().any(|j| l.contains(j));

    if letters.chars().count() < 2
        || is_tag
        || short_junk.contains(&letters)
        || has_junk_phrase
        || is_looping(&words)
    {
        String::new()
    } else {
        s.to_string()
    }
}

fn enhance(samples: &mut [f32]) {
    let rc = 1.0 / (2.0 * std::f32::consts::PI * 80.0);
    let dt = 1.0 / WHISPER_RATE as f32;
    let a = rc / (rc + dt);
    let (mut prev_in, mut prev_out) = (0.0f32, 0.0f32);
    for s in samples.iter_mut() {
        let x = *s;
        let y = a * (prev_out + x - prev_in);
        prev_in = x;
        prev_out = y;
        *s = y;
    }
    let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if peak > 0.001 {
        let gain = (0.9 / peak).min(20.0);
        if gain > 1.0 {
            samples.iter_mut().for_each(|s| *s *= gain);
        }
    }
}

fn transcribe(
    ctx: &WhisperContext,
    audio: &[f32],
    lang: &str,
) -> Result<(String, Vec<Seg>), String> {
    let mut state = ctx.create_state().map_err(|e| e.to_string())?;
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 2 });
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    params.set_n_threads((cores * 3 / 4).max(2) as i32);
    params.set_language(Some(lang));
    params.set_translate(false);
    params.set_no_context(true);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);

    params.set_suppress_blank(true);
    params.set_suppress_nst(true);
    params.set_temperature(0.0);
    params.set_temperature_inc(0.2);
    params.set_no_speech_thold(0.6);
    params.set_logprob_thold(-1.0);
    params.set_entropy_thold(2.4);

    state.full(params, audio).map_err(|e| e.to_string())?;

    let n = state.full_n_segments();
    let mut text = String::new();
    let mut segs: Vec<Seg> = Vec::new();
    for i in 0..n {
        if let Some(seg) = state.get_segment(i) {
            if seg.no_speech_probability() > NO_SPEECH_MAX {
                continue;
            }
            if let Ok(t) = seg.to_str() {
                let t = t.trim();
                if t.is_empty() {
                    continue;
                }
                text.push_str(t);
                text.push(' ');
                // whisper timestamps are in 10 ms units
                segs.push((
                    seg.start_timestamp() * 10,
                    seg.end_timestamp() * 10,
                    t.to_string(),
                ));
            }
        }
    }
    let text = clean(&text);
    if text.is_empty() {
        segs.clear();
    }
    Ok((text, segs))
}

/// Cuts a continuous audio stream into speech segments at natural pauses.
struct Segmenter {
    frame: usize,
    carry: Vec<f32>,
    pre: VecDeque<(Vec<f32>, f32)>,
    seg: Vec<f32>,
    energies: Vec<f32>,
    in_seg: bool,
    speech_run: usize,
    silence_run: usize,
    voiced: usize,
    noise: f32,
}

impl Segmenter {
    fn new(rate: u32) -> Self {
        Self {
            frame: (rate as usize * FRAME_MS / 1000).max(1),
            carry: Vec::new(),
            pre: VecDeque::new(),
            seg: Vec::new(),
            energies: Vec::new(),
            in_seg: false,
            speech_run: 0,
            silence_run: 0,
            voiced: 0,
            noise: MIN_ABS_RMS,
        }
    }

    /// Forget everything in progress (used when privacy mode blocks recording).
    fn reset(&mut self) {
        self.carry.clear();
        self.pre.clear();
        self.seg.clear();
        self.energies.clear();
        self.in_seg = false;
        self.speech_run = 0;
        self.silence_run = 0;
        self.voiced = 0;
    }

    fn threshold(&self) -> f32 {
        (self.noise * NOISE_MULT).max(MIN_ABS_RMS)
    }

    /// Feed raw mono samples (device rate); returns any finished segments.
    fn push(&mut self, samples: &[f32]) -> Vec<Vec<f32>> {
        let mut out = Vec::new();
        self.carry.extend_from_slice(samples);
        let consumed = (self.carry.len() / self.frame) * self.frame;
        let frames: Vec<Vec<f32>> = self.carry[..consumed]
            .chunks(self.frame)
            .map(|c| c.to_vec())
            .collect();
        self.carry.drain(..consumed);
        for f in frames {
            self.step(f, &mut out);
        }
        out
    }

    fn step(&mut self, f: Vec<f32>, out: &mut Vec<Vec<f32>>) {
        // Energy above the learned noise floor AND not hiss-like (fans, static, rain).
        let (e, zcr) = textproc::frame_features(&f);
        let speech = textproc::is_speech_frame(e, zcr, self.threshold());
        if !speech {
            // learn the background level only from non-speech frames
            self.noise = if e < self.noise {
                self.noise * 0.8 + e * 0.2
            } else {
                self.noise * 0.98 + e * 0.02
            };
        }

        if !self.in_seg {
            self.pre.push_back((f, e));
            while self.pre.len() > PRE_ROLL_FRAMES + START_FRAMES {
                self.pre.pop_front();
            }
            self.speech_run = if speech { self.speech_run + 1 } else { 0 };
            if self.speech_run >= START_FRAMES {
                self.in_seg = true;
                self.silence_run = 0;
                self.voiced = self.speech_run;
                for (fr, en) in self.pre.drain(..) {
                    self.seg.extend_from_slice(&fr);
                    self.energies.push(en);
                }
            }
            return;
        }

        self.seg.extend_from_slice(&f);
        self.energies.push(e);
        if speech {
            self.silence_run = 0;
            self.voiced += 1;
        } else {
            self.silence_run += 1;
        }

        let n = self.energies.len();
        let need = if n >= LONG_SEG_FRAMES {
            SHORT_END_SILENCE_FRAMES
        } else {
            END_SILENCE_FRAMES
        };

        if self.silence_run >= need {
            self.trim_tail();
            self.finish(out);
        } else if n >= MAX_SEG_FRAMES {
            // No pause found: cut at the quietest moment of the last ~4 s so no word is split.
            let from = n.saturating_sub(133);
            let cut = (from..n)
                .min_by(|a, b| {
                    self.energies[*a]
                        .partial_cmp(&self.energies[*b])
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .unwrap_or(n)
                .max(1);
            let rest = self.seg.split_off(cut * self.frame);
            let rest_e = self.energies.split_off(cut);
            self.finish(out);
            self.voiced = rest_e.len();
            self.seg = rest;
            self.energies = rest_e;
            self.in_seg = true;
        }
    }

    fn trim_tail(&mut self) {
        let drop = self.silence_run.saturating_sub(TAIL_KEEP_FRAMES);
        let keep = self.energies.len().saturating_sub(drop);
        self.seg.truncate(keep * self.frame);
        self.energies.truncate(keep);
    }

    fn finish(&mut self, out: &mut Vec<Vec<f32>>) {
        if self.voiced >= MIN_SPEECH_FRAMES && !self.seg.is_empty() {
            out.push(std::mem::take(&mut self.seg));
        } else {
            self.seg.clear();
        }
        self.energies.clear();
        self.in_seg = false;
        self.silence_run = 0;
        self.speech_run = 0;
        self.voiced = 0;
    }

    /// Emit whatever is in progress (recording stopped).
    fn flush(&mut self) -> Vec<Vec<f32>> {
        let mut out = Vec::new();
        if self.in_seg {
            self.trim_tail();
            self.finish(&mut out);
        }
        out
    }
}

/// Resamples and cleans up a finished segment, then hands it to `clips`, which saves the
/// WAV, shows a "Transcribing..." row right away and queues Whisper. Nothing here waits
/// for Whisper, so recording is never blocked.
fn dispatch(app: &tauri::AppHandle, raw: Vec<f32>, rate: u32) {
    let secs = raw.len() as f64 / rate as f64;
    let mut mono = resample_16k(&raw, rate);
    enhance(&mut mono);
    let ts = chrono::Local::now().timestamp() - secs as i64;
    let end_ts = ts + (mono.len() as i64 / WHISPER_RATE as i64).max(1);
    if let Err(e) = clips::create_clip(
        app,
        &mono,
        ts,
        end_ts,
        &audio_source(app),
        save_audio_enabled(app),
    ) {
        eprintln!("could not save speech clip: {e}");
        let _ = app.emit(
            "audio-warning",
            format!("A speech clip could not be saved: {e}"),
        );
    }
}

fn record_loop(app: tauri::AppHandle, ready: mpsc::Sender<Result<(), String>>) {
    let host = cpal::default_host();
    let system = audio_source(&app) == "system";
    let device = if system {
        host.default_output_device()
    } else {
        host.default_input_device()
    };
    let Some(device) = device else {
        let msg = if system {
            "No output device found for system audio"
        } else {
            "No microphone found"
        };
        let _ = ready.send(Err(msg.into()));
        return;
    };
    let config = if system {
        device.default_output_config()
    } else {
        device.default_input_config()
    };
    let config = match config {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(format!("Microphone config: {e}")));
            return;
        }
    };
    let rate = config.sample_rate().0;
    let channels = config.channels() as usize;
    let format = config.sample_format();
    let cfg: cpal::StreamConfig = config.into();
    let buf = Arc::new(Mutex::new(Vec::<f32>::new()));

    let stream = match format {
        cpal::SampleFormat::F32 => build_stream::<f32>(&device, &cfg, channels, buf.clone()),
        cpal::SampleFormat::I16 => build_stream::<i16>(&device, &cfg, channels, buf.clone()),
        cpal::SampleFormat::U16 => build_stream::<u16>(&device, &cfg, channels, buf.clone()),
        other => {
            let _ = ready.send(Err(format!("Unsupported audio format: {other:?}")));
            return;
        }
    };
    let stream = match stream {
        Ok(s) => s,
        Err(e) => {
            let _ = ready.send(Err(format!("Could not open microphone: {e}")));
            return;
        }
    };
    if let Err(e) = stream.play() {
        let _ = ready.send(Err(format!("Could not start microphone: {e}")));
        return;
    }
    let _ = ready.send(Ok(()));

    let running = || app.state::<AudioState>().running.load(Ordering::SeqCst);

    let mut seg = Segmenter::new(rate);
    let mut polls: u32 = 0;
    let mut blocked = false;

    'outer: while running() {
        std::thread::sleep(Duration::from_millis(100));
        polls = polls.wrapping_add(1);
        let samples: Vec<f32> = match buf.lock() {
            Ok(mut b) => std::mem::take(&mut *b),
            Err(_) => continue,
        };
        // Privacy check about once a second; while blocked, nothing is kept.
        if polls % 10 == 1 {
            blocked = privacy_blocks(&app);
            if !super::license::has_access(&app) {
                app.state::<AudioState>()
                    .running
                    .store(false, Ordering::SeqCst);
                broadcast_state(&app);
                break 'outer;
            }
        }
        if blocked {
            seg.reset();
            continue;
        }
        for s in seg.push(&samples) {
            dispatch(&app, s, rate);
        }
    }
    for s in seg.flush() {
        dispatch(&app, s, rate);
    }
    drop(stream);
}

/// Whisper behind the `clips::Engine` interface. The model is loaded on first use (or when
/// capture starts), reloaded if the user picks another model, and freed after idle time.
struct WhisperEngine {
    loaded: Option<(String, WhisperContext)>,
}

pub fn new_engine() -> Box<dyn Engine> {
    Box::new(WhisperEngine { loaded: None })
}

impl WhisperEngine {
    fn ctx(&mut self, app: &tauri::AppHandle) -> Result<&WhisperContext, String> {
        let file = model_file(&audio_model_choice(app));
        let current = self.loaded.as_ref().map(|(f, _)| f.as_str()) == Some(file);
        if !current {
            let path = model_path(app, file);
            if !path.exists() {
                return Err("The speech model is not installed yet. Start Audio Capture once to download it, then press Retry.".into());
            }
            let c = WhisperContext::new_with_params(
                &path.to_string_lossy(),
                WhisperContextParameters::default(),
            )
            .map_err(|e| format!("Speech model failed to load: {e}"))?;
            self.loaded = Some((file.to_string(), c));
        }
        match self.loaded.as_ref() {
            Some((_, c)) => Ok(c),
            None => Err("Speech model is not loaded".into()),
        }
    }
}

impl Engine for WhisperEngine {
    fn warm(&mut self, app: &tauri::AppHandle) -> Result<(), String> {
        self.ctx(app).map(|_| ())
    }

    fn transcribe(
        &mut self,
        app: &tauri::AppHandle,
        audio: &[f32],
    ) -> Result<(String, Vec<Seg>), String> {
        let lang = audio_language(app);
        if cloud::transcribe_wanted(app) {
            let wav = BASE64.encode(textproc::wav_encode(audio));
            match tauri::async_runtime::block_on(cloud::transcribe(app, &wav, &lang)) {
                Ok(text) => return Ok((clean(&text), Vec::new())),
                Err(e) => eprintln!("cloud transcription unavailable, using local AI: {e}"),
            }
        }
        let ctx = self.ctx(app)?;
        transcribe(ctx, audio, &lang)
    }

    fn idle(&mut self) {
        self.loaded = None;
    }
}

async fn start_audio(app: &tauri::AppHandle) -> Result<(), String> {
    // download the speech model first, then start recording
    ensure_whisper_model(app, model_file(&audio_model_choice(app))).await?;

    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let rec_app = app.clone();
    std::thread::spawn(move || record_loop(rec_app, ready_tx));

    // load the model in the background so the first sentence isn't delayed
    clips::warm(app);

    let ack = tauri::async_runtime::spawn_blocking(move || {
        ready_rx.recv_timeout(Duration::from_secs(10))
    })
    .await
    .map_err(|e| e.to_string())?;

    match ack {
        Ok(result) => result,
        Err(_) => Err("Microphone did not start in time".into()),
    }
}

async fn set_audio(app: &tauri::AppHandle, start: bool) -> Result<(), String> {
    let state = app.state::<AudioState>();
    if !start {
        state.running.store(false, Ordering::SeqCst);
        return Ok(());
    }
    if state.running.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    if let Err(e) = start_audio(app).await {
        state.running.store(false, Ordering::SeqCst);
        return Err(e);
    }
    Ok(())
}

#[tauri::command]
pub async fn toggle_audio_capture(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    start: bool,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    if start {
        super::license::require_access(&app_handle)?;
    }
    let r = set_audio(&app_handle, start).await;
    broadcast_state(&app_handle);
    r
}

#[tauri::command]
pub fn is_audio_capturing(state: State<'_, AudioState>) -> bool {
    state.running.load(Ordering::SeqCst)
}

#[tauri::command]
pub fn get_audio_settings(app_handle: tauri::AppHandle) -> serde_json::Value {
    serde_json::json!({
        "source": audio_source(&app_handle),
        "save": save_audio_enabled(&app_handle),
        "model": audio_model_choice(&app_handle),
        "language": audio_language(&app_handle),
    })
}

#[tauri::command]
pub fn set_audio_settings(
    window: tauri::WebviewWindow,
    app_handle: tauri::AppHandle,
    source: String,
    save: bool,
    model: String,
    language: String,
) -> Result<(), String> {
    require_window(&window, OUR_WINDOWS)?;
    if source != "mic" && source != "system" {
        return Err("source must be \"mic\" or \"system\"".into());
    }
    if !["fast", "balanced", "best"].contains(&model.as_str()) {
        return Err("unknown speech model".into());
    }
    if language.is_empty()
        || language.len() > 8
        || !language.chars().all(|c| c.is_ascii_alphabetic())
    {
        return Err("invalid language code".into());
    }
    let conn = init_db(&app_handle).map_err(|e| e.to_string())?;
    set_setting(&conn, "audio_source", &source).map_err(|e| e.to_string())?;
    set_setting(&conn, "save_audio", if save { "1" } else { "0" }).map_err(|e| e.to_string())?;
    set_setting(&conn, "audio_model", &model).map_err(|e| e.to_string())?;
    set_setting(&conn, "audio_language", &language)
        .map(|_| ())
        .map_err(|e| e.to_string())
}
