//! Minimal stdio MCP server exposing Sayline's ZCode ASR as a tool.
//!
//! JSON-RPC 2.0 over stdin/stdout, one message per line. Everything else
//! (logs, diagnostics) goes to stderr so the protocol stream stays clean.
//! The tool transcribes a local audio file; long files are split into
//! sessions at the server-advertised limit and the text is joined in order.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc::unbounded_channel;
use tokio_util::sync::CancellationToken;

use crate::asr_core::{self, AsrConfig, SessionSink};
use crate::audio::{AudioMessage, CaptureStats, CHUNK_SAMPLES, SAMPLE_RATE};
use crate::{credentials, file_decode, settings};

const SERVER_NAME: &str = "sayline";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_SEGMENT_SECONDS: u64 = 600;
const SEGMENT_SAFETY_MS: u64 = 5_000;
const FEED_SPEED: f32 = 4.0;
const MAX_AUDIO_HOURS: u64 = 6;
const MAX_ATTEMPTS_PER_SEGMENT: usize = 3;

#[derive(serde::Serialize)]
struct TranscriptSegment {
    index: usize,
    start_ms: u64,
    end_ms: u64,
    text: String,
}

#[derive(serde::Serialize)]
struct Transcript {
    text: String,
    segments: Vec<TranscriptSegment>,
}

/// Serialises transcriptions inside this process; the lock file covers
/// several MCP processes started by different agent sessions.
static PROCESS_BUSY: AtomicBool = AtomicBool::new(false);

pub async fn serve() -> Result<(), String> {
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let stdout = Arc::new(Mutex::new(()));

    tracing::info!("sayline-mcp ready");

    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|error| format!("读取 stdin 失败: {error}"))?
    {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("invalid json-rpc line: {error}");
                continue;
            }
        };
        if let Err(error) = handle_request(request, &stdout).await {
            tracing::warn!("request failed: {error}");
        }
    }
    Ok(())
}

async fn handle_request(request: Value, stdout: &Arc<Mutex<()>>) -> Result<(), String> {
    let id = request.get("id").cloned();
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let params = request.get("params").cloned().unwrap_or(Value::Null);

    // Notifications (no id) never get a response.
    let Some(id) = id else {
        return Ok(());
    };

    match method.as_str() {
        "initialize" => {
            let protocol = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2024-11-05");
            write_response(
                stdout,
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": protocol,
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION }
                    }
                }),
            )
        }
        "ping" => write_response(stdout, json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
        "tools/list" => write_response(
            stdout,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": [tool_definition()] }
            }),
        ),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if name != "transcribe_audio_file" {
                return write_error(stdout, id, -32602, &format!("未知工具: {name}"));
            }
            let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);
            let progress_token = params
                .get("_meta")
                .and_then(|meta| meta.get("progressToken"))
                .cloned();
            let include_segments = arguments
                .get("include_segments")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let result = call_transcribe(arguments, progress_token, stdout).await;
            match result {
                Ok(transcript) => {
                    let output = if include_segments {
                        serde_json::to_string_pretty(&transcript)
                            .unwrap_or_else(|_| transcript.text.clone())
                    } else {
                        transcript.text.clone()
                    };
                    write_response(
                        stdout,
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": output }],
                                "isError": false
                            }
                        }),
                    )
                }
                Err(message) => write_response(
                    stdout,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": message }],
                            "isError": true
                        }
                    }),
                ),
            }
        }
        _ => write_error(stdout, id, -32601, &format!("不支持的方法: {method}")),
    }
}

fn tool_definition() -> Value {
    json!({
        "name": "transcribe_audio_file",
        "description": "Transcribe a local audio file to text with the ZCode ASR service that Sayline reuses. Long files are split automatically and the text is joined in order. Returns the plain transcript.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Absolute path to an audio file (wav, mp3, flac, ogg, m4a, aac, mp4)."
                },
                "language": {
                    "type": "string",
                    "enum": ["zh-CN", "en-US"],
                    "description": "Spoken language. Defaults to the Sayline setting."
                },
                "max_segment_seconds": {
                    "type": "integer",
                    "minimum": 30,
                    "description": "Maximum audio per ASR session. Defaults to the server-advertised limit."
                },
                "include_segments": {
                    "type": "boolean",
                    "description": "Return JSON {text, segments:[{index,start_ms,end_ms,text}]} instead of plain text. Timestamps come from the split boundaries, not from the ASR engine."
                }
            },
            "required": ["path"]
        }
    })
}

async fn call_transcribe(
    arguments: Value,
    progress_token: Option<Value>,
    stdout: &Arc<Mutex<()>>,
) -> Result<Transcript, String> {
    let raw_path = arguments
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "缺少参数 path".to_string())?;
    let path = std::fs::canonicalize(raw_path)
        .map_err(|_| format!("音频文件不存在或不可读: {raw_path}"))?;
    if !path.is_file() {
        return Err(format!("不是普通文件: {}", path.display()));
    }
    let language = arguments
        .get("language")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| settings::load().language);
    let max_segment_seconds = arguments
        .get("max_segment_seconds")
        .and_then(Value::as_u64)
        .filter(|value| *value >= 30)
        .or_else(|| {
            // The settings page can pin a default limit for agent sessions.
            let configured = settings::load().mcp_max_segment_seconds;
            (configured >= 30).then_some(configured)
        });

    let _process_guard = ProcessGuard::acquire()?;
    let token = credentials::load_token().map_err(|error| {
        format!("{error}\n请先在 ZCode 桌面端登录；MCP 与 Sayline 共用同一登录态。")
    })?;
    let settings = settings::load();
    let endpoint = std::env::var("SAYLINE_ENDPOINT")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(settings.endpoint_origin);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|error| format!("HTTP 客户端初始化失败: {error}"))?;

    let decode_path = path.clone();
    let samples = tokio::task::spawn_blocking(move || {
        file_decode::decode_audio(decode_path.to_str().unwrap_or_default())
    })
    .await
    .map_err(|error| format!("解码任务失败: {error}"))?
    .map_err(|error| format!("无法解码音频: {error}"))?;

    if samples.is_empty() {
        return Err("音频中没有可解码的样本。".to_string());
    }
    let duration_seconds = samples.len() as u64 / SAMPLE_RATE as u64;
    if duration_seconds > MAX_AUDIO_HOURS * 3600 {
        return Err(format!(
            "音频过长（约 {duration_seconds} 秒），单次上限 {MAX_AUDIO_HOURS} 小时；请先切分。"
        ));
    }

    let samples = Arc::new(samples);
    let total_samples = samples.len();
    let mut offset = 0usize;
    let mut parts: Vec<String> = Vec::new();
    let mut segments: Vec<TranscriptSegment> = Vec::new();
    let user_max = max_segment_seconds;
    let mut segment_seconds = user_max.unwrap_or(DEFAULT_SEGMENT_SECONDS);

    'segments: while offset < total_samples {
        let segment_len = (segment_seconds as usize)
            .saturating_mul(SAMPLE_RATE as usize)
            .min(total_samples - offset);
        let mut attempt = 0;

        loop {
            attempt += 1;
            let cancel = CancellationToken::new();
            let (tx, mut rx) = unbounded_channel::<AudioMessage>();
            let feeder = spawn_feeder(
                tx,
                samples.clone(),
                offset,
                offset + segment_len,
                cancel.clone(),
            );
            let config = AsrConfig {
                endpoint: endpoint.clone(),
                token: token.clone(),
                language: language.clone(),
                source: "file".to_string(),
                client: client.clone(),
            };
            let mut sink = NoopSink;
            let outcome = asr_core::run_session(&config, &mut rx, &cancel, &mut sink).await;
            cancel.cancel();
            let _ = feeder.await;

            match outcome {
                Ok(result) => {
                    if let Some(limit) = result.max_audio_duration_ms.filter(|value| *value > 0) {
                        let capped = (limit.saturating_sub(SEGMENT_SAFETY_MS) / 1000).max(30);
                        segment_seconds = match user_max {
                            Some(max) => max.min(capped),
                            None => capped,
                        };
                    }
                    let text = result.text.trim();
                    if !text.is_empty() {
                        parts.push(text.to_string());
                        segments.push(TranscriptSegment {
                            index: segments.len(),
                            start_ms: offset as u64 * 1000 / SAMPLE_RATE as u64,
                            end_ms: (offset + segment_len) as u64 * 1000 / SAMPLE_RATE as u64,
                            text: text.to_string(),
                        });
                    }
                    offset += segment_len;
                    notify_progress(stdout, &progress_token, offset as f32 / total_samples as f32);
                    continue 'segments;
                }
                Err(error) => {
                    let last_error = format!("{}（{}）", error.message, error.code);
                    if error.code == "audio_limit_exceeded" && segment_seconds > 30 {
                        // The server's real limit is smaller than the assumed one:
                        // halve the segment and retry from the same offset.
                        segment_seconds = (segment_seconds / 2).max(30);
                        tracing::warn!(
                            "segment at {} rejected by audio limit, retrying with {}s",
                            offset,
                            segment_seconds
                        );
                        continue 'segments;
                    }
                    if asr_core::is_retryable(&error) && attempt < MAX_ATTEMPTS_PER_SEGMENT {
                        tracing::warn!(
                            "segment at {} attempt {} failed: {last_error}",
                            offset,
                            attempt
                        );
                        tokio::time::sleep(Duration::from_secs(2 * attempt as u64)).await;
                        continue;
                    }
                    return Err(format!("转写失败: {last_error}"));
                }
            }
        }
    }

    let text = parts.join("\n").trim().to_string();
    if text.is_empty() {
        return Err("没有识别到内容。请确认音频包含清晰语音。".to_string());
    }
    Ok(Transcript { text, segments })
}

struct NoopSink;

impl SessionSink for NoopSink {
    fn state(&mut self, _state: &str) {}
    fn partial(&mut self, _text: &str) {}
}

fn spawn_feeder(
    tx: tokio::sync::mpsc::UnboundedSender<AudioMessage>,
    samples: Arc<Vec<f32>>,
    start: usize,
    end: usize,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut sent_samples = 0usize;
        let mut peak_overall = 0.0f32;
        let mut cursor = start;
        while cursor < end {
            if cancel.is_cancelled() {
                break;
            }
            let take = (end - cursor).min(CHUNK_SAMPLES);
            let slice = &samples[cursor..cursor + take];
            let mut bytes = Vec::with_capacity(take * 2);
            let mut peak = 0.0f32;
            for sample in slice {
                let absolute = sample.abs();
                if absolute > peak {
                    peak = absolute;
                }
                if peak > peak_overall {
                    peak_overall = peak;
                }
                let value = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            if tx
                .send(AudioMessage::Chunk { bytes, peak })
                .is_err()
            {
                return;
            }
            sent_samples += take;
            cursor += take;
            let delay = (100.0f32 / FEED_SPEED).max(10.0) as u64;
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        let stats = CaptureStats {
            peak: peak_overall,
            samples: sent_samples as u64,
            bytes: sent_samples as u64 * 2,
        };
        let _ = tx.send(AudioMessage::End(stats));
    })
}

fn notify_progress(stdout: &Arc<Mutex<()>>, token: &Option<Value>, fraction: f32) {
    let Some(token) = token else {
        return;
    };
    let message = json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {
            "progressToken": token,
            "progress": fraction.clamp(0.0, 1.0),
            "total": 1.0
        }
    });
    let _guard = stdout.lock().ok();
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{message}");
    let _ = out.flush();
}

fn write_response(stdout: &Arc<Mutex<()>>, payload: Value) -> Result<(), String> {
    let _guard = stdout
        .lock()
        .map_err(|_| "stdout 锁失败".to_string())?;
    let mut out = std::io::stdout().lock();
    writeln!(out, "{payload}").map_err(|error| error.to_string())?;
    out.flush().map_err(|error| error.to_string())
}

fn write_error(stdout: &Arc<Mutex<()>>, id: Value, code: i64, message: &str) -> Result<(), String> {
    write_response(
        stdout,
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    )
}

/// Process-local busy flag plus an advisory file lock, so two agent sessions
/// starting two MCP processes still transcribe one at a time.
struct ProcessGuard {
    _file: std::fs::File,
}

impl ProcessGuard {
    fn acquire() -> Result<Self, String> {
        if PROCESS_BUSY.swap(true, Ordering::SeqCst) {
            return Err("另一个转写任务正在进行，请稍后再试。".to_string());
        }
        let file = match acquire_file_lock() {
            Ok(file) => file,
            Err(error) => {
                PROCESS_BUSY.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        Ok(Self { _file: file })
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        PROCESS_BUSY.store(false, Ordering::SeqCst);
    }
}

fn lock_path() -> std::path::PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    Path::new(&base).join(format!("sayline-mcp-{}.lock", unsafe { libc::getuid() }))
}

fn acquire_file_lock() -> Result<std::fs::File, String> {
    use std::os::unix::io::AsRawFd;
    let path = lock_path();
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|error| format!("无法打开锁文件 {}: {error}", path.display()))?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        return Err("另一个 sayline-mcp 进程正在转写，请稍后再试。".to_string());
    }
    Ok(file)
}
