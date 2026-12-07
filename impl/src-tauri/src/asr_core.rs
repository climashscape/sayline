//! ZCode realtime ASR session without any Tauri dependency.
//!
//! The desktop app and the `sayline-mcp` bridge both drive this module, so the
//! ticket request, WebSocket protocol and error mapping exist once. Callers
//! supply the audio through a channel and receive state/partial updates through
//! a sink; the final text and the server's audio limit come back in the outcome.

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::audio::{AudioMessage, CaptureStats, SAMPLE_RATE};

pub const TICKET_TIMEOUT: Duration = Duration::from_secs(10);
pub const START_TIMEOUT: Duration = Duration::from_secs(8);
pub const FINISH_TIMEOUT: Duration = Duration::from_secs(60);
/// Chunks buffered before `started` arrives; 200 chunks is the 20 s the spec allows.
const MAX_PENDING_CHUNKS: usize = 200;

#[derive(Debug, Clone)]
pub struct AsrConfig {
    pub endpoint: String,
    pub token: String,
    pub language: String,
    /// `mic` or `file`; only `mic` gets the local silence/duration checks.
    pub source: String,
    pub client: reqwest::Client,
}

#[derive(Debug, Clone)]
pub struct AsrError {
    pub code: &'static str,
    pub message: String,
}

impl AsrError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Progress reported while a session runs. The desktop app turns these into
/// `sayline` events; the MCP bridge turns them into progress notifications.
pub trait SessionSink {
    fn state(&mut self, state: &str);
    fn partial(&mut self, text: &str);
    /// Peak of each incoming chunk; the desktop app maps it to the waveform.
    fn level(&mut self, _peak: f32) {}
}

pub struct NoopSink;

impl SessionSink for NoopSink {
    fn state(&mut self, _state: &str) {}
    fn partial(&mut self, _text: &str) {}
}

pub struct SessionOutcome {
    pub text: String,
    pub audio_duration_ms: u64,
    /// The server's advertised single-session limit, when it sends one.
    pub max_audio_duration_ms: Option<u64>,
}

struct Ticket {
    ticket: String,
    ws_path: String,
}

pub async fn run_session(
    config: &AsrConfig,
    audio_rx: &mut UnboundedReceiver<AudioMessage>,
    cancel: &CancellationToken,
    sink: &mut (dyn SessionSink + Send),
) -> Result<SessionOutcome, AsrError> {
    let is_mic = config.source == "mic";
    sink.state("requesting");

    let ticket = request_ticket(config).await?;
    let url = ws_url(&config.endpoint, &ticket.ws_path, &ticket.ticket);
    let connection = tokio::select! {
        _ = cancel.cancelled() => {
            return Err(AsrError::new("cancelled", "已取消。"));
        }
        result = tokio_tungstenite::connect_async(&url) => result,
    };
    let (socket, _) = connection.map_err(|error| {
        AsrError::new("network", format!("无法连接语音识别服务: {error}"))
    })?;
    let (mut write, mut read) = socket.split();

    let start_message = serde_json::json!({
        "type": "start",
        "audio": { "encoding": "pcm_s16le", "sample_rate": SAMPLE_RATE, "channels": 1 },
        "language": config.language,
        "options": { "punctuation": true, "itn": true }
    });
    write
        .send(Message::Text(start_message.to_string().into()))
        .await
        .map_err(|error| AsrError::new("network", format!("发送识别请求失败: {error}")))?;

    let mut started = false;
    let mut stopped: Option<CaptureStats> = None;
    let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
    let mut terminal_text: Option<String> = None;
    let mut max_audio_duration_ms: Option<u64> = None;
    let mut start_timer = Box::pin(tokio::time::sleep(START_TIMEOUT));

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = write.send(Message::Text("{\"type\":\"cancel\"}".into())).await;
                return Err(AsrError::new("cancelled", "已取消。"));
            }
            _ = &mut start_timer, if !started => {
                let _ = write.send(Message::Text("{\"type\":\"cancel\"}".into())).await;
                return Err(AsrError::new("unavailable", "语音识别连接超时，请重试。"));
            }
            incoming = audio_rx.recv() => {
                match incoming {
                    Some(AudioMessage::Chunk { bytes, peak }) => {
                        sink.level(peak);
                        if started {
                            if write.send(Message::Binary(bytes.into())).await.is_err() {
                                return Err(AsrError::new("network", "语音识别连接已断开。"));
                            }
                        } else if pending.len() < MAX_PENDING_CHUNKS {
                            pending.push_back(bytes);
                        }
                    }
                    Some(AudioMessage::End(stats)) => {
                        stopped = Some(stats);
                        if started {
                            break;
                        }
                    }
                    Some(AudioMessage::Error(message)) => {
                        let _ = write.send(Message::Text("{\"type\":\"cancel\"}".into())).await;
                        return Err(AsrError::new("device", message));
                    }
                    None => {
                        if started {
                            stopped = Some(CaptureStats::default());
                            break;
                        }
                    }
                }
            }
            incoming = read.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match server_type(&text).as_str() {
                            "started" => {
                                started = true;
                                max_audio_duration_ms = server_u64(&text, "max_audio_duration_ms");
                                sink.state("recording");
                                for chunk in pending.drain(..) {
                                    if write.send(Message::Binary(chunk.into())).await.is_err() {
                                        return Err(AsrError::new("network", "语音识别连接已断开。"));
                                    }
                                }
                                if stopped.is_some() {
                                    break;
                                }
                            }
                            "result" => {
                                let text = server_text(&text);
                                if !text.is_empty() {
                                    sink.partial(&text);
                                }
                            }
                            "completed" => {
                                terminal_text = Some(server_text(&text));
                                break;
                            }
                            "error" => {
                                return Err(map_server_error(&text));
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        return Err(AsrError::new("network", "语音识别连接已断开。"));
                    }
                    Some(Err(error)) => {
                        return Err(AsrError::new("network", format!("语音识别连接异常: {error}")));
                    }
                    _ => {}
                }
            }
        }
    }

    if let Some(text) = terminal_text {
        let stats = stopped.unwrap_or_default();
        return Ok(SessionOutcome {
            text,
            audio_duration_ms: stats.duration_ms(),
            max_audio_duration_ms,
        });
    }

    let stats = stopped.unwrap_or_default();
    if is_mic {
        if let Some((code, message)) = classify_captured(&stats) {
            let _ = write.send(Message::Text("{\"type\":\"cancel\"}".into())).await;
            return Err(AsrError::new(code, message));
        }
    }

    write
        .send(Message::Text("{\"type\":\"finish\"}".into()))
        .await
        .map_err(|_| AsrError::new("network", "语音识别连接已断开。"))?;
    sink.state("finishing");

    let mut finish_timer = Box::pin(tokio::time::sleep(FINISH_TIMEOUT));
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = write.send(Message::Text("{\"type\":\"cancel\"}".into())).await;
                return Err(AsrError::new("cancelled", "已取消。"));
            }
            _ = &mut finish_timer => {
                let _ = write.send(Message::Text("{\"type\":\"cancel\"}".into())).await;
                return Err(AsrError::new("upstream_timeout", "语音识别超时，请重试。"));
            }
            incoming = read.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match server_type(&text).as_str() {
                            "result" => {
                                let text = server_text(&text);
                                if !text.is_empty() {
                                    sink.partial(&text);
                                }
                            }
                            "completed" => {
                                return Ok(SessionOutcome {
                                    text: server_text(&text),
                                    audio_duration_ms: stats.duration_ms(),
                                    max_audio_duration_ms,
                                });
                            }
                            "error" => {
                                return Err(map_server_error(&text));
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        return Err(AsrError::new("network", "语音识别连接已断开。"));
                    }
                    Some(Err(error)) => {
                        return Err(AsrError::new("network", format!("语音识别连接异常: {error}")));
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn request_ticket(config: &AsrConfig) -> Result<Ticket, AsrError> {
    let url = format!(
        "{}/api/v1/asr/tickets",
        config.endpoint.trim_end_matches('/')
    );
    let response = config
        .client
        .post(url)
        .bearer_auth(&config.token)
        .header("User-Agent", "ZCode/3.18.0")
        .header("HTTP-Referer", &config.endpoint)
        .header("X-Title", "Z Code@electron")
        .header("X-ZCode-App-Version", "3.18.0")
        .header("X-Platform", "linux-x64")
        .header("X-Release-Channel", "production")
        .header("X-Client-Language", &config.language)
        .header("X-Client-Timezone", "Asia/Shanghai")
        .header("X-Os-Category", "linux")
        .json(&serde_json::json!({ "mode": "realtime" }))
        .timeout(TICKET_TIMEOUT)
        .send()
        .await
        .map_err(|error| {
            AsrError::new("network", format!("无法连接语音识别服务: {error}"))
        })?;
    let status = response.status();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if !status.is_success() || code != 0 {
        let error_code = body
            .get("data")
            .and_then(|data| data.get("error_code"))
            .and_then(Value::as_str);
        tracing::warn!(
            "asr ticket failed status={} code={} error_code={:?}",
            status.as_u16(),
            code,
            error_code
        );
        return Err(map_http_error(status.as_u16(), error_code));
    }
    tracing::debug!("asr ticket acquired");
    let data = body
        .get("data")
        .ok_or_else(|| AsrError::new("failed", "语音识别服务响应异常。"))?;
    let ticket = data
        .get("ticket")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let ws_path = data
        .get("ws_path")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if ticket.is_empty() || ws_path.is_empty() {
        return Err(AsrError::new("failed", "语音识别服务响应异常。"));
    }
    Ok(Ticket {
        ticket: ticket.to_string(),
        ws_path: ws_path.to_string(),
    })
}

fn ws_url(endpoint: &str, ws_path: &str, ticket: &str) -> String {
    let base = if ws_path.starts_with("http://")
        || ws_path.starts_with("https://")
        || ws_path.starts_with("ws://")
        || ws_path.starts_with("wss://")
    {
        ws_path.to_string()
    } else {
        format!(
            "{}{}",
            endpoint.trim_end_matches('/'),
            if ws_path.starts_with('/') {
                ws_path.to_string()
            } else {
                format!("/{ws_path}")
            }
        )
    };
    let base = base
        .replacen("https://", "wss://", 1)
        .replacen("http://", "ws://", 1);
    let separator = if base.contains('?') { '&' } else { '?' };
    format!("{base}{separator}ticket={ticket}")
}

fn server_type(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| value.get("type").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

fn server_text(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| value.get("text").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

fn server_u64(text: &str, key: &str) -> Option<u64> {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| value.get(key).and_then(Value::as_u64))
}

fn map_server_error(text: &str) -> AsrError {
    let value: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let code = value
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("failed");
    tracing::warn!("asr server error code={code}");
    map_error_code(code)
}

fn map_http_error(status: u16, error_code: Option<&str>) -> AsrError {
    match status {
        401 => AsrError::new("unauthorized", "登录已过期，请重新登录 ZCode。"),
        429 => AsrError::new("rate_limited", "语音识别繁忙，请稍后再试。"),
        503 => AsrError::new("unavailable", "语音识别服务暂不可用，请稍后再试。"),
        _ => match error_code {
            Some(code) => map_error_code(code),
            None => AsrError::new("failed", "语音识别失败，请重试。"),
        },
    }
}

fn map_error_code(code: &str) -> AsrError {
    let (normalized, message) = match code {
        "unauthorized" => ("unauthorized", "登录已过期，请重新登录 ZCode。"),
        "rate_limited" => ("rate_limited", "语音识别繁忙，请稍后再试。"),
        "unavailable" | "upstream_unavailable" => {
            ("unavailable", "语音识别服务暂不可用，请稍后再试。")
        }
        "upstream_timeout" => ("upstream_timeout", "语音识别超时，请重试。"),
        "audio_limit_exceeded" => ("audio_limit_exceeded", "已达到单次录音时长上限。"),
        "empty_audio" | "audio_too_short" => ("audio_too_short", "说话时间太短，请重试。"),
        _ => ("failed", "语音识别失败，请重试。"),
    };
    AsrError::new(normalized, message)
}

fn classify_captured(stats: &CaptureStats) -> Option<(&'static str, &'static str)> {
    if stats.peak == 0.0 {
        return Some((
            "silent",
            "没有收到麦克风声音。请检查系统输入设备和音量。",
        ));
    }
    if stats.peak < 0.003_162_277_7 {
        return Some((
            "too_quiet",
            "没有检测到声音。请检查麦克风是否静音或离得太远。",
        ));
    }
    if stats.duration_ms() < 300 {
        return Some(("audio_too_short", "说话时间太短，请重试。"));
    }
    None
}

/// Whether a failure is worth retrying with a fresh ticket.
pub fn is_retryable(error: &AsrError) -> bool {
    matches!(error.code, "network" | "unavailable" | "upstream_timeout" | "rate_limited")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_url_keeps_https() {
        assert_eq!(
            ws_url("https://zcode.z.ai", "/api/v1/asr/realtime", "abc"),
            "wss://zcode.z.ai/api/v1/asr/realtime?ticket=abc"
        );
    }

    #[test]
    fn quiet_audio_is_rejected() {
        let stats = CaptureStats {
            peak: 0.001,
            samples: 16_000,
            bytes: 32_000,
        };
        assert_eq!(
            classify_captured(&stats).map(|value| value.0),
            Some("too_quiet")
        );
    }

    #[test]
    fn server_limit_is_parsed() {
        assert_eq!(
            server_u64("{\"type\":\"started\",\"max_audio_duration_ms\":1800000}", "max_audio_duration_ms"),
            Some(1_800_000)
        );
    }
}
