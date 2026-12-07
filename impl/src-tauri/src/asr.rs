//! Tauri adapter around [`asr_core`]: events, history, replacements and paste.

use tauri::{AppHandle, Manager};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::sync::CancellationToken;

use crate::asr_core::{self, AsrError, SessionSink};
use crate::audio::AudioMessage;
use crate::events::{emit, SaylineEvent};
use crate::history::NewTranscript;
use crate::state::AppState;
use crate::{recording, settings};

pub struct AsrConfig {
    pub endpoint: String,
    pub token: String,
    pub language: String,
    pub source: String,
    pub title: Option<String>,
    pub client: reqwest::Client,
}

impl AsrConfig {
    fn core_config(&self) -> asr_core::AsrConfig {
        asr_core::AsrConfig {
            endpoint: self.endpoint.clone(),
            token: self.token.clone(),
            language: self.language.clone(),
            source: self.source.clone(),
            client: self.client.clone(),
        }
    }
}

struct TauriSink {
    app: AppHandle,
    source: String,
}

impl SessionSink for TauriSink {
    fn state(&mut self, state: &str) {
        recording::emit_state(&self.app, state, &self.source);
    }

    fn partial(&mut self, text: &str) {
        emit(
            &self.app,
            SaylineEvent::Partial {
                text: text.to_string(),
                source: self.source.clone(),
            },
        );
    }

    fn level(&mut self, peak: f32) {
        emit(
            &self.app,
            SaylineEvent::Level {
                level: level_of(peak),
                source: self.source.clone(),
            },
        );
    }
}

pub async fn run_session(
    app: AppHandle,
    attempt_id: String,
    config: AsrConfig,
    mut audio_rx: UnboundedReceiver<AudioMessage>,
    cancel: CancellationToken,
) {
    let source = config.source.clone();
    let mut sink = TauriSink {
        app: app.clone(),
        source: source.clone(),
    };

    match asr_core::run_session(&config.core_config(), &mut audio_rx, &cancel, &mut sink).await {
        Ok(outcome) => {
            finalize(
                &app,
                &attempt_id,
                &config,
                outcome.text,
                outcome.audio_duration_ms,
            );
        }
        Err(error) => {
            fail(&app, &source, &error);
            finish(&app, &attempt_id, &source);
        }
    }
}

fn finalize(
    app: &AppHandle,
    attempt_id: &str,
    config: &AsrConfig,
    text: String,
    duration_ms: u64,
) {
    let state = app.state::<AppState>();
    let settings = state
        .settings
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    let cleaned = settings::apply_replacements(text.trim(), &settings.replacements);
    tracing::info!(
        "asr completed source={} duration_ms={} length={}",
        config.source,
        duration_ms,
        cleaned.chars().count()
    );
    if cleaned.trim().is_empty() {
        fail(
            app,
            &config.source,
            &AsrError::new("no_speech", "没有识别到内容，请靠近麦克风再说一次。"),
        );
        finish(app, attempt_id, &config.source);
        return;
    }

    let item = state
        .history
        .insert(&NewTranscript {
            text: cleaned.clone(),
            language: config.language.clone(),
            duration_ms: duration_ms as i64,
            source: config.source.clone(),
            title: config.title.clone(),
        })
        .ok();

    emit(
        app,
        SaylineEvent::Final {
            text: cleaned.clone(),
            source: config.source.clone(),
            item,
        },
    );
    recording::emit_state(app, "idle", &config.source);

    if config.source == "mic" && settings.auto_paste {
        let delay = settings.paste_delay_ms;
        std::thread::spawn(move || {
            if let Err(error) = crate::paste::paste_text(&cleaned, delay) {
                tracing::warn!("auto paste failed: {error}");
            }
        });
    }

    finish(app, attempt_id, &config.source);
}

fn fail(app: &AppHandle, source: &str, failure: &AsrError) {
    tracing::warn!("asr failed source={source} code={}", failure.code);
    emit(
        app,
        SaylineEvent::Error {
            message: failure.message.clone(),
            source: source.to_string(),
            code: failure.code.to_string(),
        },
    );
    recording::emit_state(app, "idle", source);
}

fn finish(app: &AppHandle, attempt_id: &str, source: &str) {
    if source == "mic" {
        recording::session_finished(app, attempt_id);
    } else {
        crate::file_job::session_finished(app);
    }
}

fn level_of(peak: f32) -> f32 {
    if peak <= 0.0 {
        0.0
    } else {
        ((20.0 * peak.log10() + 50.0) / 40.0).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_maps_decibels() {
        assert_eq!(level_of(0.0), 0.0);
        assert!((level_of(0.01) - 0.25).abs() < 0.001);
    }
}
