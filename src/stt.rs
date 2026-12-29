use std::io::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const ERROR_BODY_LIMIT: usize = 500;
const STT_MODEL_ID: &str = "tinyasr";

/// Отправляет PCM16 16 кГц моно в audio.cpp и возвращает распознанный текст.
pub async fn transcribe(base_url: &str, samples: &[i16], language: &str) -> Result<String, SttError> {
    let wav = encode_wav(samples);
    let boundary = boundary();
    let mut body = Vec::new();
    write_field(&mut body, &boundary, "model", STT_MODEL_ID);
    write_field(&mut body, &boundary, "language", language);
    write!(
        body,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
    )
    .expect("write to Vec cannot fail");
    body.extend_from_slice(&wav);
    body.extend_from_slice(b"\r\n");
    write!(&mut body, "--{boundary}--\r\n").expect("write to Vec cannot fail");

    let url = format!(
        "{}/v1/audio/transcriptions",
        base_url.trim_end_matches('/')
    );
    let http = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .no_proxy()
        .build()
        .map_err(|error| SttError::Transport(error.to_string()))?;
    let response = http
        .post(&url)
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .map_err(|error| SttError::Transport(error.to_string()))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| SttError::Transport(error.to_string()))?;
    if !status.is_success() {
        return Err(SttError::Status {
            status: status.as_u16(),
            body: truncate(&text),
        });
    }
    let payload: Value = serde_json::from_str(&text)
        .map_err(|error| SttError::InvalidResponse(error.to_string()))?;
    if let Some(error) = payload
        .get("error")
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
    {
        return Err(SttError::InvalidResponse(error.to_owned()));
    }
    let recognized = payload
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| SttError::InvalidResponse("в ответе нет поля text".to_owned()))?;
    Ok(recognized.trim().to_owned())
}

fn write_field(body: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    write!(
        body,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
    )
    .expect("write to Vec cannot fail");
}

fn boundary() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|time| time.as_nanos())
        .unwrap_or_default();
    format!("----zoky-{}-{nanos}", std::process::id())
}

fn encode_wav(samples: &[i16]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&16_000u32.to_le_bytes());
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

fn truncate(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= ERROR_BODY_LIMIT {
        trimmed.to_owned()
    } else {
        let mut result: String = trimmed.chars().take(ERROR_BODY_LIMIT).collect();
        result.push('…');
        result
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SttError {
    #[error("не удалось обратиться к распознаванию речи: {0}")]
    Transport(String),
    #[error("распознавание речи вернуло ошибку HTTP {status}: {body}")]
    Status { status: u16, body: String },
    #[error("некорректный ответ распознавания речи: {0}")]
    InvalidResponse(String),
}
