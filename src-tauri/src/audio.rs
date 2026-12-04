use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use tauri::{Emitter, Manager, State};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use super::{broadcast_state, captures_dir, get_setting, init_db, privacy_blocks, set_setting};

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
const CHUNK_SECS: u64 = 10;
const WHISPER_RATE: u32 = 16_000;
const SILENCE_RMS: f32 = 0.008;
const MIN_SPEECH_RATIO: f32 = 0.10;
const NO_SPEECH_MAX: f32 = 0.6;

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

fn write_wav(path: &std::path::Path, samples: &[f32]) -> std::io::Result<()> {
    use std::io::Write;
    let data_len = (samples.len() * 2) as u32;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    f.write_all(b"RIFF")?;
    f.write_all(&(36 + data_len).to_le_bytes())?;
    f.write_all(b"WAVEfmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?; // PCM
    f.write_all(&1u16.to_le_bytes())?; // mono
    f.write_all(&WHISPER_RATE.to_le_bytes())?;
    f.write_all(&(WHISPER_RATE * 2).to_le_bytes())?; // byte rate
    f.write_all(&2u16.to_le_bytes())?; // block align
    f.write_all(&16u16.to_le_bytes())?; // bits per sample
    f.write_all(b"data")?;
    f.write_all(&data_len.to_le_bytes())?;
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        f.write_all(&v.to_le_bytes())?;
    }
    f.flush()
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

fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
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

fn speech_ratio(samples: &[f32]) -> f32 {
    let frame = (WHISPER_RATE as usize) * 30 / 1000;
    let energies: Vec<f32> = samples
        .chunks(frame)
        .filter(|c| c.len() == frame)
        .map(rms)
        .collect();
    if energies.is_empty() {
        return 0.0;
    }
    let mut sorted = energies.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let floor = sorted[sorted.len() / 5];
    let threshold = (floor * 3.0).max(SILENCE_RMS);
    energies.iter().filter(|e| **e > threshold).count() as f32 / energies.len() as f32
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

fn transcribe(ctx: &WhisperContext, audio: &[f32], lang: &str) -> Result<String, String> {
    let mut state = ctx.create_state().map_err(|e| e.to_string())?;
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 2 });
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    params.set_n_threads((cores / 2).max(2) as i32);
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
    for i in 0..n {
        if let Some(seg) = state.get_segment(i) {
            if seg.no_speech_probability() > NO_SPEECH_MAX {
                continue;
            }
            if let Ok(t) = seg.to_str() {
                text.push_str(t.trim());
                text.push(' ');
            }
        }
    }
    Ok(clean(&text))
}

fn record_loop(
    app: tauri::AppHandle,
    tx: mpsc::SyncSender<(i64, Vec<f32>)>,
    ready: mpsc::Sender<Result<(), String>>,
) {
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

    'outer: while running() {
        for _ in 0..(CHUNK_SECS * 5) {
            if !running() {
                break 'outer;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let samples: Vec<f32> = match buf.lock() {
            Ok(mut b) => std::mem::take(&mut *b),
            Err(_) => continue,
        };
        if privacy_blocks(&app) {
            continue;
        }
        let mut mono = resample_16k(&samples, rate);
        if speech_ratio(&mono) < MIN_SPEECH_RATIO {
            continue;
        }
        enhance(&mut mono);
        let _ = tx.try_send((chrono::Local::now().timestamp(), mono));
    }
    drop(stream);
}

fn transcribe_loop(
    app: tauri::AppHandle,
    model: PathBuf,
    lang: String,
    rx: mpsc::Receiver<(i64, Vec<f32>)>,
) {
    let mut ctx: Option<WhisperContext> = None;

    for (ts, audio) in rx {
        if ctx.is_none() {
            match WhisperContext::new_with_params(
                &model.to_string_lossy(),
                WhisperContextParameters::default(),
            ) {
                Ok(c) => ctx = Some(c),
                Err(e) => {
                    eprintln!("whisper load failed: {e}");
                    let _ = app.emit("audio-error", format!("Speech model failed to load: {e}"));
                    app.state::<AudioState>()
                        .running
                        .store(false, Ordering::SeqCst);
                    return;
                }
            }
        }
        let Some(ctx_ref) = ctx.as_ref() else {
            continue;
        };

        match transcribe(ctx_ref, &audio, &lang) {
            Ok(text) if !text.is_empty() => {
                let mut clip = String::new();
                if save_audio_enabled(&app) {
                    let dir = captures_dir(&app)
                        .join("audio")
                        .join(chrono::Local::now().format("%Y-%m-%d").to_string());
                    let _ = std::fs::create_dir_all(&dir);
                    let file = dir.join(format!("audio_{ts}.wav"));
                    if write_wav(&file, &audio).is_ok() {
                        clip = file.to_string_lossy().to_string();
                    }
                }
                if let Ok(conn) = init_db(&app) {
                    let _ = conn.execute(
                        "INSERT INTO transcripts (text, created_at, audio_path) VALUES (?1, ?2, ?3)",
                        rusqlite::params![&text, ts, &clip],
                    );
                }
            }
            Ok(_) => {}
            Err(e) => eprintln!("transcribe failed: {e}"),
        }
    }
}

async fn start_audio(app: &tauri::AppHandle) -> Result<(), String> {
    let model = ensure_whisper_model(app, model_file(&audio_model_choice(app))).await?;
    let lang = audio_language(app);

    let (chunk_tx, chunk_rx) = mpsc::sync_channel::<(i64, Vec<f32>)>(2);
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let rec_app = app.clone();
    std::thread::spawn(move || record_loop(rec_app, chunk_tx, ready_tx));

    let tr_app = app.clone();
    std::thread::spawn(move || transcribe_loop(tr_app, model, lang, chunk_rx));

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
pub async fn toggle_audio_capture(app_handle: tauri::AppHandle, start: bool) -> Result<(), String> {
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
    app_handle: tauri::AppHandle,
    source: String,
    save: bool,
    model: String,
    language: String,
) -> Result<(), String> {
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
