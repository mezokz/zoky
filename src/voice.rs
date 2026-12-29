use std::sync::atomic::{AtomicBool, Ordering};
use std::collections::VecDeque;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Notify;

const SAMPLE_RATE: u32 = 16_000;
const FRAME_SAMPLES: usize = 320; // 20 мс
const FRAME_BYTES: usize = FRAME_SAMPLES * 2;
const SILENCE_FRAMES: usize = 25; // 0,5 с
const MAX_FRAMES: usize = 1_000; // 20 с
const MIN_SPEECH_FRAMES: usize = 5;
const ONSET_FRAMES: usize = 2;
const PRE_ROLL_FRAMES: usize = 10; // 0,2 с перед началом речи
const NOISE_ALPHA: f32 = 0.05;
const THRESHOLD_MIN: f32 = 0.008;
const THRESHOLD_FACTOR: f32 = 3.0;
const END_THRESHOLD_FACTOR: f32 = 0.6;

/// Кнопка микрофона и уход с экрана должны будить запись сразу.
#[derive(Debug, Default)]
pub struct CancelToken {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn wait(&self) {
        while !self.is_cancelled() {
            self.notify.notified().await;
        }
    }
}

pub enum RecordOutcome {
    Phrase(Vec<i16>),
    NoSpeech,
    Cancelled,
}

/// Записывает одну фразу: parec s16le, 16 кГц, моно; конец фразы — 0,8 с
/// тишины относительно адаптивного уровня фона, но не дольше 20 с.
pub async fn record_phrase(
    microphone: &str,
    cancel: &CancelToken,
    mut on_level: impl FnMut(f32),
) -> Result<RecordOutcome, VoiceError> {
    let mut command = Command::new("parec");
    command
        .arg("--raw")
        .arg("--format=s16le")
        .arg(format!("--rate={SAMPLE_RATE}"))
        .arg("--channels=1")
        .arg("--client-name=zoky")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    if !microphone.trim().is_empty() {
        command.arg(format!("--device={}", microphone.trim()));
    }
    let mut child = command
        .spawn()
        .map_err(|error| VoiceError::Spawn(error.to_string()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| VoiceError::Spawn("у parec нет stdout".to_owned()))?;

    let mut noise_floor = 0.005_f32;
    let mut onset_frames = 0_usize;
    let mut speech_frames = 0_usize;
    let mut silence_frames = 0_usize;
    let mut total_frames = 0_usize;
    let mut recording = false;
    let mut samples = Vec::with_capacity(MAX_FRAMES * FRAME_SAMPLES);
    let mut preroll: VecDeque<Vec<i16>> = VecDeque::with_capacity(PRE_ROLL_FRAMES);

    loop {
        let mut buffer = [0_u8; FRAME_BYTES];
        let read = tokio::select! {
            _ = cancel.wait() => {
                let _ = child.kill().await;
                return Ok(RecordOutcome::Cancelled);
            }
            result = stdout.read_exact(&mut buffer) => result,
        };
        if read.is_err() {
            if let Ok(Some(status)) = child.try_wait()
                && !status.success()
            {
                return Err(VoiceError::Exited(status.to_string()));
            }
            if recording && speech_frames >= MIN_SPEECH_FRAMES {
                return Ok(RecordOutcome::Phrase(samples));
            }
            return Ok(RecordOutcome::NoSpeech);
        }

        total_frames += 1;
        let mut frame = Vec::with_capacity(FRAME_SAMPLES);
        let mut sum_squares = 0.0_f64;
        for pair in buffer.chunks_exact(2) {
            let sample = i16::from_le_bytes([pair[0], pair[1]]);
            let value = sample as f32 / 32_768.0;
            sum_squares += (value * value) as f64;
            frame.push(sample);
        }
        let rms = (sum_squares / FRAME_SAMPLES as f64).sqrt() as f32;
        let level = (rms / 0.12).min(1.0).sqrt();
        on_level(level);

        let threshold = (noise_floor * THRESHOLD_FACTOR).max(THRESHOLD_MIN);
        let end_threshold = threshold * END_THRESHOLD_FACTOR;
        if !recording {
            if preroll.len() == PRE_ROLL_FRAMES {
                preroll.pop_front();
            }
            preroll.push_back(frame);
            if rms > threshold {
                onset_frames += 1;
                if onset_frames >= ONSET_FRAMES {
                    recording = true;
                    speech_frames = onset_frames;
                    silence_frames = 0;
                    samples.extend(preroll.drain(..).flatten());
                }
            } else {
                onset_frames = 0;
                noise_floor = noise_floor * (1.0 - NOISE_ALPHA) + rms * NOISE_ALPHA;
            }
        } else {
            // Фон мог подняться после замера: подстраиваем порог конца фразы,
            // иначе запись упрётся в лимит длительности.
            if rms <= threshold {
                noise_floor = noise_floor * (1.0 - NOISE_ALPHA) + rms * NOISE_ALPHA;
            }
            if rms > end_threshold {
                speech_frames += 1;
                silence_frames = 0;
            } else {
                silence_frames += 1;
            }
            samples.extend_from_slice(&frame);
        }

        if recording && silence_frames >= SILENCE_FRAMES {
            if speech_frames >= MIN_SPEECH_FRAMES {
                let _ = child.kill().await;
                return Ok(RecordOutcome::Phrase(samples));
            }
            return Ok(RecordOutcome::NoSpeech);
        }
        if total_frames >= MAX_FRAMES {
            let _ = child.kill().await;
            if recording && speech_frames >= MIN_SPEECH_FRAMES {
                return Ok(RecordOutcome::Phrase(samples));
            }
            return Ok(RecordOutcome::NoSpeech);
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum VoiceError {
    #[error("не удалось запустить parec: {0}")]
    Spawn(String),
    #[error("parec завершился с ошибкой: {0}")]
    Exited(String),
}
