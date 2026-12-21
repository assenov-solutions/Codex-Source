use std::env;
use std::time::Duration;

use anyhow::Result;
use anyhow::bail;
use axum::Json;
use axum::body::Bytes;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::http::Uri;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clap::Args;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use reqwest::Client;
use reqwest::Url;
use reqwest::redirect::Policy;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::api_server_wire::ApiError;

pub(crate) const MAX_AUDIO_INPUTS: usize = 4;
pub(crate) const DEFAULT_MAX_AUDIO_BYTES: usize = 15 * 1024 * 1024;
const MAX_PROMPT_BYTES: usize = 4096;
const DEFAULT_STT_TIMEOUT_SECS: u64 = 180;

#[derive(Debug, Clone, Default, Args)]
pub(crate) struct SttCliOptions {
    /// Upstream OpenAI-compatible speech-to-text URL (/v1/audio/transcriptions or base /v1).
    #[arg(long, env = "CODEX_RAW_STT_URL", value_name = "URL")]
    pub(crate) stt_url: Option<String>,

    /// Bearer token for the upstream speech-to-text endpoint.
    #[arg(
        long,
        env = "CODEX_RAW_STT_API_TOKEN",
        hide_env_values = true,
        value_name = "TOKEN"
    )]
    pub(crate) stt_api_token: Option<String>,

    /// Default upstream speech-to-text model selector (for example "auto").
    #[arg(long, env = "CODEX_RAW_STT_MODEL", value_name = "MODEL")]
    pub(crate) stt_model: Option<String>,

    /// Optional default ISO-639-1 / BCP-47 language hint for speech-to-text.
    #[arg(long, env = "CODEX_RAW_STT_LANGUAGE", value_name = "LANG")]
    pub(crate) stt_language: Option<String>,

    /// Retry once with the default STT model ("auto") if an explicit STT model returns HTTP 404.
    #[arg(
        long,
        env = "CODEX_RAW_STT_FALLBACK_TO_AUTO",
        default_value_t = true,
        action = clap::ArgAction::Set,
        value_name = "BOOL"
    )]
    pub(crate) stt_fallback_to_auto: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct SttConfig {
    pub(crate) endpoint: Url,
    pub(crate) api_token: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) language: Option<String>,
    pub(crate) fallback_to_auto: bool,
    pub(crate) max_upload_bytes: usize,
    pub(crate) timeout: Duration,
}

#[derive(Clone)]
pub(crate) struct SttClient {
    http: Client,
    config: SttConfig,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AudioMediaInfo {
    pub(crate) mime_type: &'static str,
    pub(crate) extension: &'static str,
    pub(crate) duration_seconds: Option<f64>,
}

#[derive(Debug, Clone)]
pub(crate) struct AudioTranscriptionInput {
    pub(crate) data: Vec<u8>,
    pub(crate) file_name: String,
    pub(crate) mime_type: &'static str,
    pub(crate) model: Option<String>,
    pub(crate) language: Option<String>,
    pub(crate) prompt: Option<String>,
    pub(crate) response_format: AudioResponseFormat,
    pub(crate) temperature: Option<f64>,
    pub(crate) known_duration_seconds: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AudioResponseFormat {
    Json,
    VerboseJson,
    Text,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AudioTranscriptionResult {
    pub(crate) text: String,
    pub(crate) model: String,
    pub(crate) audio_seconds: Option<f64>,
    pub(crate) language: Option<String>,
}

impl SttConfig {
    pub(crate) fn from_cli(cli: &SttCliOptions) -> Result<Option<Self>> {
        let raw_url = first_non_empty([
            cli.stt_url.as_deref(),
            env::var("AUDIO_TRANSCRIPTION_ENDPOINT").ok().as_deref(),
        ]);
        let Some(raw_url) = raw_url else {
            return Ok(None);
        };
        let endpoint = normalize_stt_endpoint(&raw_url)?;
        let api_token = first_non_empty([
            cli.stt_api_token.as_deref(),
            env::var("AUDIO_TRANSCRIPTION_API_KEY").ok().as_deref(),
        ]);
        let model = first_non_empty([
            cli.stt_model.as_deref(),
            env::var("AUDIO_TRANSCRIPTION_MODEL").ok().as_deref(),
        ]);
        let language = first_non_empty([
            cli.stt_language.as_deref(),
            env::var("AUDIO_TRANSCRIPTION_LANGUAGE").ok().as_deref(),
        ]);
        if let Some(lang) = language.as_deref()
            && !is_valid_language_tag(lang)
        {
            bail!(
                "--stt-language/CODEX_RAW_STT_LANGUAGE must be a 2-16 character BCP-47 language tag"
            );
        }

        Ok(Some(Self {
            endpoint,
            api_token,
            model,
            language,
            fallback_to_auto: cli.stt_fallback_to_auto,
            max_upload_bytes: DEFAULT_MAX_AUDIO_BYTES,
            timeout: Duration::from_secs(DEFAULT_STT_TIMEOUT_SECS),
        }))
    }
}

impl SttClient {
    pub(crate) fn new(config: SttConfig) -> Result<Self> {
        let http = Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(config.timeout)
            .build()?;
        Ok(Self { http, config })
    }

    pub(crate) fn max_upload_bytes(&self) -> usize {
        self.config.max_upload_bytes
    }

    pub(crate) async fn transcribe(
        &self,
        input: &AudioTranscriptionInput,
    ) -> Result<AudioTranscriptionResult, ApiError> {
        if input.data.is_empty() {
            return Err(ApiError::invalid(
                "Audio data cannot be empty.",
                Some("file"),
            ));
        }
        if input.data.len() > self.config.max_upload_bytes {
            return Err(audio_too_large_error(self.config.max_upload_bytes));
        }

        let default_model = self.resolve_default_upstream_model();
        let mut primary_model = self.resolve_upstream_model(input.model.as_deref(), &default_model);
        let effective_language = input
            .language
            .as_deref()
            .or(self.config.language.as_deref())
            .map(str::to_string);

        let (mut status, mut content_type, mut body_text) = self
            .send_once(
                input,
                primary_model.as_deref(),
                effective_language.as_deref(),
            )
            .await?;

        if status == StatusCode::NOT_FOUND
            && self.config.fallback_to_auto
            && !models_equal_ci(primary_model.as_deref(), default_model.as_deref())
        {
            let retry = self
                .send_once(
                    input,
                    default_model.as_deref(),
                    effective_language.as_deref(),
                )
                .await?;
            status = retry.0;
            content_type = retry.1;
            body_text = retry.2;
            primary_model = default_model;
        }

        if !status.is_success() {
            return Err(map_upstream_stt_failure(status, &body_text));
        }

        if content_type
            .as_deref()
            .is_some_and(|ct| ct.eq_ignore_ascii_case("text/plain"))
        {
            let plain = body_text.trim();
            if plain.is_empty() {
                return Err(server_audio_error(
                    StatusCode::BAD_GATEWAY,
                    "empty_audio_transcript",
                    "The audio transcription service returned an empty transcript.",
                ));
            }
            return Ok(AudioTranscriptionResult {
                text: plain.to_string(),
                model: primary_model.unwrap_or_else(|| "transcribed".to_string()),
                audio_seconds: input.known_duration_seconds,
                language: effective_language,
            });
        }

        let root: Value = serde_json::from_str(&body_text).map_err(|_| {
            server_audio_error(
                StatusCode::BAD_GATEWAY,
                "invalid_audio_response",
                "The audio transcription service returned invalid JSON.",
            )
        })?;
        let text = root
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                server_audio_error(
                    StatusCode::BAD_GATEWAY,
                    "empty_audio_transcript",
                    "The audio transcription service returned an empty transcript.",
                )
            })?
            .to_string();
        let effective_model = root
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or(primary_model)
            .unwrap_or_else(|| "transcribed".to_string());
        let upstream_seconds = root
            .get("audio_seconds")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .or_else(|| {
                root.get("duration")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v > 0.0)
            });
        let detected_lang = root
            .get("language")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .or(effective_language);

        Ok(AudioTranscriptionResult {
            text,
            model: effective_model,
            audio_seconds: upstream_seconds.or(input.known_duration_seconds),
            language: detected_lang,
        })
    }

    fn resolve_default_upstream_model(&self) -> Option<String> {
        if let Some(configured) = self.config.model.as_deref().map(str::trim)
            && !configured.is_empty()
            && !configured.eq_ignore_ascii_case("auto")
        {
            return Some(configured.to_string());
        }
        if is_official_openai_endpoint(&self.config.endpoint) {
            return Some("gpt-4o-mini-transcribe".to_string());
        }
        self.config
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string)
    }

    fn resolve_upstream_model(
        &self,
        requested: Option<&str>,
        default_model: &Option<String>,
    ) -> Option<String> {
        let Some(trimmed) = requested.map(str::trim).filter(|m| !m.is_empty()) else {
            return default_model.clone();
        };
        if is_generic_or_host_chat_model(trimmed) {
            return default_model.clone();
        }
        if is_official_openai_endpoint(&self.config.endpoint) && is_non_openai_stt_selector(trimmed)
        {
            return default_model.clone();
        }
        Some(trimmed.to_string())
    }

    async fn send_once(
        &self,
        input: &AudioTranscriptionInput,
        effective_model: Option<&str>,
        language: Option<&str>,
    ) -> Result<(StatusCode, Option<String>, String), ApiError> {
        let boundary = format!("----codexrawstt{:016x}", input.data.len());
        let body = build_multipart_body(input, effective_model, language, &boundary);
        let mut request = self
            .http
            .post(self.config.endpoint.clone())
            .header(
                CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body);
        if let Some(token) = self.config.api_token.as_deref() {
            request = request.bearer_auth(token);
        }

        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                server_audio_error(
                    StatusCode::GATEWAY_TIMEOUT,
                    "audio_timeout",
                    "Audio transcription timed out.",
                )
            } else {
                server_audio_error(
                    StatusCode::BAD_GATEWAY,
                    "audio_unavailable",
                    "Failed to reach the upstream audio transcription service.",
                )
            }
        })?;

        let status = response.status();
        let media_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .map(|v| v.trim().to_string());
        let body_text = response.text().await.map_err(|_| {
            server_audio_error(
                StatusCode::BAD_GATEWAY,
                "audio_unavailable",
                "Failed reading response from the upstream audio transcription service.",
            )
        })?;
        Ok((status, media_type, body_text))
    }
}

pub(crate) fn normalize_stt_endpoint(raw: &str) -> Result<Url> {
    let mut trimmed = raw.trim().trim_end_matches('/').to_string();
    if trimmed.is_empty() {
        bail!("STT endpoint URL must not be empty");
    }
    if !trimmed
        .to_ascii_lowercase()
        .ends_with("/audio/transcriptions")
    {
        if trimmed.to_ascii_lowercase().ends_with("/v1") {
            trimmed.push_str("/audio/transcriptions");
        } else {
            trimmed.push_str("/v1/audio/transcriptions");
        }
    }
    let url = Url::parse(&trimmed)?;
    let is_https = url.scheme() == "https";
    let is_loopback_http = url.scheme() == "http" && url_host_is_loopback(&url);
    if (!is_https && !is_loopback_http)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        bail!(
            "--stt-url/CODEX_RAW_STT_URL must be an absolute HTTPS URL (or HTTP on loopback) without embedded credentials or fragments"
        );
    }
    Ok(url)
}

fn url_host_is_loopback(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    trimmed
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

fn is_official_openai_endpoint(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("api.openai.com")
            || host.to_ascii_lowercase().ends_with(".openai.com")
    })
}

pub(crate) fn is_generic_or_host_chat_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "auto"
            | "default"
            | "claude/code"
            | "agy/antigravity"
            | "sonnet"
            | "opus"
            | "haiku"
            | "gpt-image-2"
    ) {
        return true;
    }
    lower.starts_with("claude-")
        || lower.starts_with("anthropic/")
        || lower.starts_with("gpt-5")
        || lower.starts_with("gpt-6")
        || lower.starts_with("gpt-reserve")
        || lower.starts_with("gpt-image")
        || lower.contains("codex")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
        || (lower.ends_with(')') && lower.contains('('))
}

fn is_non_openai_stt_selector(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "flash" | "flash-lite" | "flash_lite" | "flashlite" | "pro"
    ) || lower.starts_with("gemini-")
}

fn models_equal_ci(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => true,
        _ => false,
    }
}

pub(crate) fn validate_output_modalities(modalities: Option<&Value>) -> Result<(), ApiError> {
    let Some(modalities) = modalities else {
        return Ok(());
    };
    if modalities.is_null() {
        return Ok(());
    }
    let Some(items) = modalities.as_array() else {
        return Err(ApiError::invalid(
            "'modalities' must be an array of strings.",
            Some("modalities"),
        ));
    };
    if items.is_empty() {
        return Err(ApiError::invalid(
            "'modalities' must not be empty.",
            Some("modalities"),
        ));
    }
    for item in items {
        let Some(mode) = item.as_str() else {
            return Err(ApiError::invalid(
                "'modalities' entries must be strings.",
                Some("modalities"),
            ));
        };
        if !mode.eq_ignore_ascii_case("text") {
            return Err(ApiError {
                code: Some("unsupported_parameter".to_string()),
                ..ApiError::invalid(
                    format!(
                        "Unsupported output modality '{mode}'; Codex Raw supports text output only."
                    ),
                    Some("modalities"),
                )
            });
        }
    }
    Ok(())
}

pub(crate) fn parse_chat_audio_part(
    object: &Map<String, Value>,
    audio_count: &mut usize,
    param: &str,
) -> Result<ContentItem, ApiError> {
    if *audio_count >= MAX_AUDIO_INPUTS {
        return Err(ApiError::invalid(
            format!("At most {MAX_AUDIO_INPUTS} audio inputs are supported per request."),
            Some(param),
        ));
    }
    if let Some((field, _)) = object.iter().find(|(field, value)| {
        !matches!(field.as_str(), "type" | "input_audio") && !value.is_null()
    }) {
        return Err(ApiError {
            code: Some("unsupported_parameter".to_string()),
            ..ApiError::invalid(format!("Unsupported parameter: '{field}'."), Some(param))
        });
    }
    let nested = object
        .get("input_audio")
        .and_then(Value::as_object)
        .ok_or_else(|| ApiError::invalid("input_audio content requires an object.", Some(param)))?;
    if let Some((field, _)) = nested
        .iter()
        .find(|(field, value)| !matches!(field.as_str(), "data" | "format") && !value.is_null())
    {
        return Err(ApiError {
            code: Some("unsupported_parameter".to_string()),
            ..ApiError::invalid(
                format!("Unsupported parameter: 'input_audio.{field}'."),
                Some(param),
            )
        });
    }
    let raw_data = nested
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid("input_audio.data is required.", Some(param)))?;
    let format_hint = nested.get("format").and_then(Value::as_str);
    let data_url = build_canonical_audio_data_url(raw_data, format_hint, None, param)?;
    *audio_count += 1;
    Ok(ContentItem::InputAudio {
        audio_url: data_url,
    })
}

pub(crate) fn normalize_responses_audio_or_file_part(
    part: &mut Map<String, Value>,
    role: &str,
    audio_count: &mut usize,
) -> Result<(), ApiError> {
    if role != "user" {
        return Err(ApiError::invalid(
            "Audio content is supported only in user messages.",
            Some("input"),
        ));
    }
    if *audio_count >= MAX_AUDIO_INPUTS {
        return Err(ApiError::invalid(
            format!("At most {MAX_AUDIO_INPUTS} audio inputs are supported per request."),
            Some("input"),
        ));
    }
    let kind = part
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    let data_url = if kind == "input_audio" {
        if let Some(nested) = part.get("input_audio").and_then(Value::as_object) {
            let raw_data = nested
                .get("data")
                .and_then(Value::as_str)
                .ok_or_else(|| ApiError::invalid("input_audio.data is required.", Some("input")))?;
            let format_hint = nested.get("format").and_then(Value::as_str);
            build_canonical_audio_data_url(raw_data, format_hint, None, "input")?
        } else if let Some(audio_url) = part.get("audio_url").and_then(Value::as_str) {
            build_canonical_audio_data_url(audio_url, None, None, "input")?
        } else if let Some(raw_data) = part.get("data").and_then(Value::as_str) {
            let format_hint = part.get("format").and_then(Value::as_str);
            build_canonical_audio_data_url(raw_data, format_hint, None, "input")?
        } else {
            return Err(ApiError::invalid(
                "input_audio requires 'input_audio.data', 'data', or a base64 'audio_url'.",
                Some("input"),
            ));
        }
    } else {
        let raw_data = part
            .get("file_data")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ApiError::invalid(
                    "Only inline audio input_file attachments with 'file_data' are supported.",
                    Some("input"),
                )
            })?;
        let filename = part.get("filename").and_then(Value::as_str);
        build_canonical_audio_data_url(raw_data, None, filename, "input")?
    };

    *audio_count += 1;
    part.clear();
    part.insert("type".to_string(), Value::String("input_audio".to_string()));
    part.insert("audio_url".to_string(), Value::String(data_url));
    Ok(())
}

pub(crate) async fn preprocess_audio_inputs(
    items: &mut [ResponseItem],
    stt: Option<&SttClient>,
    supports_native_audio: bool,
) -> Result<(), ApiError> {
    let has_audio = items.iter().any(|item| {
        matches!(
            item,
            ResponseItem::Message { content, .. }
                if content.iter().any(|c| matches!(c, ContentItem::InputAudio { .. }))
        )
    });
    if !has_audio {
        return Ok(());
    }

    let Some(stt) = stt else {
        if supports_native_audio {
            return Ok(());
        }
        return Err(audio_not_configured_error());
    };

    for item in items.iter_mut() {
        let ResponseItem::Message { content, .. } = item else {
            continue;
        };
        if !content
            .iter()
            .any(|part| matches!(part, ContentItem::InputAudio { .. }))
        {
            continue;
        }
        let has_explicit_text = content.iter().any(|part| {
            matches!(
                part,
                ContentItem::InputText { text } | ContentItem::OutputText { text }
                    if !text.trim().is_empty()
            )
        });
        let audio_parts_in_message = content
            .iter()
            .filter(|part| matches!(part, ContentItem::InputAudio { .. }))
            .count();

        let mut rewritten = Vec::with_capacity(content.len());
        for part in content.drain(..) {
            match part {
                ContentItem::InputAudio { audio_url } => {
                    let parsed = decode_canonical_audio_data_url(&audio_url)?;
                    let result = stt.transcribe(&parsed).await?;
                    let formatted = if !has_explicit_text && audio_parts_in_message == 1 {
                        result.text
                    } else {
                        format!("[Audio transcript ({})]\n{}", parsed.file_name, result.text)
                    };
                    rewritten.push(ContentItem::InputText { text: formatted });
                }
                other => rewritten.push(other),
            }
        }
        *content = rewritten;
    }

    Ok(())
}

pub(crate) fn parse_transcription_http_request(
    headers: &HeaderMap,
    uri: &Uri,
    body: &Bytes,
    max_bytes: usize,
) -> Result<AudioTranscriptionInput, ApiError> {
    let query = parse_query_params(uri.query());
    let mut query_model = None;
    let mut query_language = None;
    let mut query_prompt = None;
    let mut query_format = None;

    for (key, val) in query {
        match key.as_str() {
            "model" if !val.trim().is_empty() => {
                query_model = Some(val.trim().to_string());
            }
            "language" => {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    if !is_valid_language_tag(trimmed) {
                        return Err(ApiError::invalid("Invalid language tag.", Some("language")));
                    }
                    query_language = Some(trimmed.to_string());
                }
            }
            "prompt" => {
                if val.len() > MAX_PROMPT_BYTES {
                    return Err(ApiError::invalid(
                        format!("prompt exceeds {MAX_PROMPT_BYTES} bytes."),
                        Some("prompt"),
                    ));
                }
                if !val.is_empty() {
                    query_prompt = Some(val);
                }
            }
            "response_format" if !val.trim().is_empty() => {
                query_format = Some(parse_response_format(val.trim())?);
            }
            _ => {}
        }
    }

    let raw_content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            unsupported_media_type_error(
                "Use multipart/form-data or a supported audio/* Content-Type.",
            )
        })?;
    let media_type = raw_content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();

    if media_type.eq_ignore_ascii_case("multipart/form-data") {
        let boundary = extract_multipart_boundary(raw_content_type)
            .ok_or_else(|| ApiError::invalid("Missing multipart/form-data boundary.", None))?;
        parse_multipart_transcription(
            body,
            &boundary,
            max_bytes,
            query_model,
            query_language,
            query_prompt,
            query_format,
        )
    } else if media_type.to_ascii_lowercase().starts_with("audio/")
        || media_type.eq_ignore_ascii_case("application/octet-stream")
    {
        if body.is_empty() {
            return Err(ApiError::invalid(
                "Audio upload body cannot be empty.",
                Some("file"),
            ));
        }
        if body.len() > max_bytes {
            return Err(audio_too_large_error(max_bytes));
        }
        let info = inspect_audio_bytes(body, None, Some(media_type)).ok_or_else(|| {
            ApiError::invalid(
                "Invalid or unsupported audio payload; supported formats are WAV, MP3, WebM, M4A/MP4, OGG/Opus, FLAC, AAC and AIFF.",
                Some("file"),
            )
        })?;
        Ok(AudioTranscriptionInput {
            data: body.to_vec(),
            file_name: format!("audio{}", info.extension),
            mime_type: info.mime_type,
            model: query_model,
            language: query_language,
            prompt: query_prompt,
            response_format: query_format.unwrap_or(AudioResponseFormat::Json),
            temperature: None,
            known_duration_seconds: info.duration_seconds,
        })
    } else {
        Err(unsupported_media_type_error(
            "Use multipart/form-data or a supported audio/* Content-Type.",
        ))
    }
}

pub(crate) fn write_transcription_http_response(
    request: &AudioTranscriptionInput,
    result: AudioTranscriptionResult,
) -> Response {
    let duration = result.audio_seconds.or(request.known_duration_seconds);
    match request.response_format {
        AudioResponseFormat::Text => (
            StatusCode::OK,
            [(
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            )],
            result.text,
        )
            .into_response(),
        AudioResponseFormat::VerboseJson => Json(json!({
            "task": "transcribe",
            "language": result.language.or_else(|| request.language.clone()),
            "duration": duration,
            "text": result.text,
            "model": result.model,
            "audio_seconds": duration,
        }))
        .into_response(),
        AudioResponseFormat::Json => Json(json!({
            "text": result.text,
            "model": result.model,
            "audio_seconds": duration,
        }))
        .into_response(),
    }
}

pub(crate) fn audio_not_configured_error() -> ApiError {
    ApiError {
        status: StatusCode::SERVICE_UNAVAILABLE,
        message: "Audio transcription is not configured on this Codex Raw instance; set --stt-url / CODEX_RAW_STT_URL.".to_string(),
        error_type: "server_error",
        param: None,
        code: Some("audio_transcription_not_configured".to_string()),
    }
}

fn audio_too_large_error(max_bytes: usize) -> ApiError {
    ApiError {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        message: format!("Audio payload exceeds the maximum size of {max_bytes} bytes."),
        error_type: "invalid_request_error",
        param: Some("file".to_string()),
        code: Some("audio_too_large".to_string()),
    }
}

pub(crate) fn unsupported_media_type_error(message: impl Into<String>) -> ApiError {
    ApiError {
        status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
        message: message.into(),
        error_type: "invalid_request_error",
        param: None,
        code: Some("unsupported_media_type".to_string()),
    }
}

fn server_audio_error(status: StatusCode, code: &str, message: impl Into<String>) -> ApiError {
    ApiError {
        status,
        message: message.into(),
        error_type: if status.is_server_error() {
            "server_error"
        } else {
            "invalid_request_error"
        },
        param: None,
        code: Some(code.to_string()),
    }
}

fn map_upstream_stt_failure(status: StatusCode, body: &str) -> ApiError {
    let upstream_msg = serde_json::from_str::<Value>(body).ok().and_then(|v| {
        v.get("error")
            .and_then(|e| {
                e.get("message")
                    .and_then(Value::as_str)
                    .or_else(|| e.as_str())
            })
            .map(str::to_string)
    });
    match status {
        StatusCode::BAD_REQUEST
        | StatusCode::UNSUPPORTED_MEDIA_TYPE
        | StatusCode::PAYLOAD_TOO_LARGE => ApiError {
            status,
            message: upstream_msg.unwrap_or_else(|| "The audio payload was rejected.".to_string()),
            error_type: "invalid_request_error",
            param: Some("file".to_string()),
            code: Some("invalid_audio".to_string()),
        },
        StatusCode::TOO_MANY_REQUESTS => ApiError {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "The audio transcription service rate limit was reached.".to_string(),
            error_type: "rate_limit_error",
            param: None,
            code: Some("rate_limit_exceeded".to_string()),
        },
        StatusCode::GATEWAY_TIMEOUT => server_audio_error(
            StatusCode::GATEWAY_TIMEOUT,
            "audio_timeout",
            "Audio transcription timed out.",
        ),
        _ => server_audio_error(
            StatusCode::BAD_GATEWAY,
            "audio_unavailable",
            upstream_msg
                .unwrap_or_else(|| "The upstream audio transcription request failed.".to_string()),
        ),
    }
}

pub(crate) fn inspect_audio_bytes(
    data: &[u8],
    file_name: Option<&str>,
    content_type_hint: Option<&str>,
) -> Option<AudioMediaInfo> {
    if data.len() < 4 {
        return None;
    }

    // 1. WAV: RIFF....WAVE
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WAVE" {
        return Some(AudioMediaInfo {
            mime_type: "audio/wav",
            extension: ".wav",
            duration_seconds: parse_wav_duration_seconds(data),
        });
    }
    // 2. AIFF / AIFC: FORM....AIFF or FORM....AIFC
    if data.len() >= 12
        && &data[0..4] == b"FORM"
        && (&data[8..12] == b"AIFF" || &data[8..12] == b"AIFC")
    {
        return Some(AudioMediaInfo {
            mime_type: "audio/aiff",
            extension: ".aiff",
            duration_seconds: None,
        });
    }
    // 3. FLAC: fLaC
    if &data[0..4] == b"fLaC" {
        return Some(AudioMediaInfo {
            mime_type: "audio/flac",
            extension: ".flac",
            duration_seconds: None,
        });
    }
    // 4. OGG / Opus: OggS
    if &data[0..4] == b"OggS" {
        return Some(AudioMediaInfo {
            mime_type: "audio/ogg",
            extension: ".ogg",
            duration_seconds: None,
        });
    }
    // 5. WebM / Matroska EBML: 1A 45 DF A3
    if data[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Some(AudioMediaInfo {
            mime_type: "audio/webm",
            extension: ".webm",
            duration_seconds: None,
        });
    }
    // 6. MP4 / M4A ISO BMFF: ....ftyp
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        return Some(AudioMediaInfo {
            mime_type: "audio/mp4",
            extension: ".m4a",
            duration_seconds: None,
        });
    }
    // 7. AAC ADTS: FF F1 or FF F9 (layer == 00)
    if data[0] == 0xFF && (data[1] & 0xF6) == 0xF0 {
        return Some(AudioMediaInfo {
            mime_type: "audio/aac",
            extension: ".aac",
            duration_seconds: None,
        });
    }
    // 8. MP3: ID3v2 header or MPEG audio frame sync (layer != 00)
    if &data[0..3] == b"ID3"
        || (data[0] == 0xFF && (data[1] & 0xE0) == 0xE0 && (data[1] & 0x06) != 0)
    {
        return Some(AudioMediaInfo {
            mime_type: "audio/mpeg",
            extension: ".mp3",
            duration_seconds: None,
        });
    }

    // Fallback to explicit audio format/extension hint only when bytes are non-empty and not an obvious text/PDF/HTML document
    if data.starts_with(b"%PDF") || data.starts_with(b"<!DOCTYPE") || data.starts_with(b"<html") {
        return None;
    }
    if let Some(hint) = content_type_hint.and_then(audio_info_from_hint) {
        return Some(hint);
    }
    file_name.and_then(audio_info_from_filename)
}

fn audio_info_from_hint(hint: &str) -> Option<AudioMediaInfo> {
    let lower = hint
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match lower.as_str() {
        "wav" | "wave" | "audio/wav" | "audio/x-wav" | "audio/wave" => Some(AudioMediaInfo {
            mime_type: "audio/wav",
            extension: ".wav",
            duration_seconds: None,
        }),
        "mp3" | "mpeg" | "mpga" | "audio/mpeg" | "audio/mp3" => Some(AudioMediaInfo {
            mime_type: "audio/mpeg",
            extension: ".mp3",
            duration_seconds: None,
        }),
        "webm" | "audio/webm" => Some(AudioMediaInfo {
            mime_type: "audio/webm",
            extension: ".webm",
            duration_seconds: None,
        }),
        "ogg" | "opus" | "oga" | "audio/ogg" | "audio/opus" => Some(AudioMediaInfo {
            mime_type: "audio/ogg",
            extension: ".ogg",
            duration_seconds: None,
        }),
        "flac" | "audio/flac" | "audio/x-flac" => Some(AudioMediaInfo {
            mime_type: "audio/flac",
            extension: ".flac",
            duration_seconds: None,
        }),
        "m4a" | "mp4" | "audio/mp4" | "audio/m4a" | "audio/x-m4a" => Some(AudioMediaInfo {
            mime_type: "audio/mp4",
            extension: ".m4a",
            duration_seconds: None,
        }),
        "aac" | "audio/aac" | "audio/x-aac" => Some(AudioMediaInfo {
            mime_type: "audio/aac",
            extension: ".aac",
            duration_seconds: None,
        }),
        "aiff" | "aif" | "audio/aiff" | "audio/x-aiff" => Some(AudioMediaInfo {
            mime_type: "audio/aiff",
            extension: ".aiff",
            duration_seconds: None,
        }),
        _ => None,
    }
}

fn audio_info_from_filename(name: &str) -> Option<AudioMediaInfo> {
    let ext = name.rsplit_once('.')?.1;
    audio_info_from_hint(ext)
}

fn parse_wav_duration_seconds(data: &[u8]) -> Option<f64> {
    if data.len() < 44 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return None;
    }
    let mut offset = 12usize;
    let mut byte_rate: Option<u32> = None;
    let mut data_bytes: Option<u32> = None;
    while offset + 8 <= data.len() {
        let chunk_id = &data[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            data[offset + 4],
            data[offset + 5],
            data[offset + 6],
            data[offset + 7],
        ]);
        let body_start = offset + 8;
        if chunk_id == b"fmt " && body_start + 16 <= data.len() {
            let rate = u32::from_le_bytes([
                data[body_start + 8],
                data[body_start + 9],
                data[body_start + 10],
                data[body_start + 11],
            ]);
            if rate > 0 {
                byte_rate = Some(rate);
            }
        } else if chunk_id == b"data" {
            let available = data.len().saturating_sub(body_start) as u32;
            data_bytes = Some(chunk_size.min(available));
            break;
        }
        let padded = (chunk_size as usize).saturating_add(chunk_size as usize & 1);
        offset = body_start.saturating_add(padded);
    }
    match (byte_rate, data_bytes) {
        (Some(rate), Some(bytes)) if rate > 0 && bytes > 0 => {
            let secs = f64::from(bytes) / f64::from(rate);
            (secs.is_finite() && secs > 0.0).then_some((secs * 1000.0).round() / 1000.0)
        }
        _ => None,
    }
}

fn build_canonical_audio_data_url(
    raw_data: &str,
    format_hint: Option<&str>,
    filename_hint: Option<&str>,
    param: &str,
) -> Result<String, ApiError> {
    let trimmed = raw_data.trim();
    if trimmed.is_empty() {
        return Err(ApiError::invalid(
            "Audio data must not be empty.",
            Some(param),
        ));
    }
    let (header_mime, b64_payload) = if let Some(rest) = trimmed.strip_prefix("data:") {
        let Some((meta, encoded)) = rest.split_once(";base64,") else {
            return Err(ApiError::invalid(
                "Audio data URL must use ';base64,' encoding.",
                Some(param),
            ));
        };
        let mime = meta.split(';').next().unwrap_or_default();
        (Some(mime), encoded.trim())
    } else {
        (None, trimmed)
    };

    if b64_payload.is_empty() {
        return Err(ApiError::invalid(
            "Audio base64 data must not be empty.",
            Some(param),
        ));
    }
    let max_b64_len = (DEFAULT_MAX_AUDIO_BYTES / 3 + 2) * 4 + 64;
    if b64_payload.len() > max_b64_len {
        return Err(audio_too_large_error(DEFAULT_MAX_AUDIO_BYTES));
    }
    let compact: String = b64_payload
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let decoded = STANDARD
        .decode(&compact)
        .map_err(|_| ApiError::invalid("Audio data is not valid base64.", Some(param)))?;
    if decoded.is_empty() {
        return Err(ApiError::invalid(
            "Audio data must not be empty.",
            Some(param),
        ));
    }
    if decoded.len() > DEFAULT_MAX_AUDIO_BYTES {
        return Err(audio_too_large_error(DEFAULT_MAX_AUDIO_BYTES));
    }

    let hint = format_hint.or(header_mime);
    let info = inspect_audio_bytes(&decoded, filename_hint, hint).ok_or_else(|| {
        ApiError::invalid(
            "Unsupported audio format; supported formats are WAV, MP3, WebM, M4A/MP4, OGG/Opus, FLAC, AAC and AIFF.",
            Some(param),
        )
    })?;
    let safe_name = sanitize_audio_filename(filename_hint, info.extension);
    let canonical_b64 = STANDARD.encode(&decoded);
    Ok(format!(
        "data:{};name={safe_name};base64,{canonical_b64}",
        info.mime_type
    ))
}

fn decode_canonical_audio_data_url(data_url: &str) -> Result<AudioTranscriptionInput, ApiError> {
    let rest = data_url
        .strip_prefix("data:")
        .ok_or_else(|| ApiError::invalid("Audio URL must be a base64 data URL.", Some("input")))?;
    let (meta, b64) = rest
        .split_once(";base64,")
        .ok_or_else(|| ApiError::invalid("Audio URL must be a base64 data URL.", Some("input")))?;
    let mut parts = meta.split(';');
    let mime_hint = parts.next().unwrap_or_default();
    let mut file_name = None;
    for attr in parts {
        if let Some(name) = attr.strip_prefix("name=") {
            file_name = Some(name.to_string());
        }
    }
    let decoded = STANDARD
        .decode(b64)
        .map_err(|_| ApiError::invalid("Audio data URL contains invalid base64.", Some("input")))?;
    let info = inspect_audio_bytes(&decoded, file_name.as_deref(), Some(mime_hint))
        .ok_or_else(|| ApiError::invalid("Unsupported audio format.", Some("input")))?;
    let safe_name = sanitize_audio_filename(file_name.as_deref(), info.extension);
    Ok(AudioTranscriptionInput {
        data: decoded,
        file_name: safe_name,
        mime_type: info.mime_type,
        model: None,
        language: None,
        prompt: None,
        response_format: AudioResponseFormat::Json,
        temperature: None,
        known_duration_seconds: info.duration_seconds,
    })
}

fn sanitize_audio_filename(raw: Option<&str>, default_ext: &str) -> String {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return format!("audio{default_ext}");
    };
    let basename = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = basename
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(64)
        .collect();
    if cleaned.is_empty() || cleaned.starts_with('.') {
        format!("audio{default_ext}")
    } else if cleaned.contains('.') {
        cleaned
    } else {
        format!("{cleaned}{default_ext}")
    }
}

fn parse_response_format(raw: &str) -> Result<AudioResponseFormat, ApiError> {
    if raw.eq_ignore_ascii_case("json") {
        Ok(AudioResponseFormat::Json)
    } else if raw.eq_ignore_ascii_case("verbose_json") {
        Ok(AudioResponseFormat::VerboseJson)
    } else if raw.eq_ignore_ascii_case("text") {
        Ok(AudioResponseFormat::Text)
    } else {
        Err(ApiError::invalid(
            "response_format must be 'json', 'verbose_json', or 'text'.",
            Some("response_format"),
        ))
    }
}

fn is_valid_language_tag(tag: &str) -> bool {
    let len = tag.len();
    (2..=16).contains(&len)
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn first_non_empty<'a>(candidates: impl IntoIterator<Item = Option<&'a str>>) -> Option<String> {
    for candidate in candidates {
        if let Some(trimmed) = candidate.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(trimmed.to_string());
        }
    }
    None
}

pub(crate) fn parse_query_params(query: Option<&str>) -> Vec<(String, String)> {
    let Some(query) = query.filter(|q| !q.is_empty()) else {
        return Vec::new();
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    for segment in content_type.split(';').skip(1) {
        let trimmed = segment.trim();
        if let Some((key, val)) = trimmed.split_once('=')
            && key.trim().eq_ignore_ascii_case("boundary")
        {
            let unquoted = val.trim().trim_matches('"');
            if !unquoted.is_empty() && unquoted.len() <= 128 {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

fn parse_multipart_transcription(
    body: &[u8],
    boundary: &str,
    max_bytes: usize,
    query_model: Option<String>,
    query_language: Option<String>,
    query_prompt: Option<String>,
    query_format: Option<AudioResponseFormat>,
) -> Result<AudioTranscriptionInput, ApiError> {
    let delimiter = format!("--{boundary}");
    let delim_bytes = delimiter.as_bytes();

    let Some(first_pos) = find_subslice(body, delim_bytes) else {
        return Err(ApiError::invalid("Malformed multipart audio upload.", None));
    };
    let mut cursor = first_pos + delim_bytes.len();

    let mut file_bytes: Option<Vec<u8>> = None;
    let mut file_name: Option<String> = None;
    let mut part_content_type: Option<String> = None;
    let mut form_model: Option<String> = None;
    let mut form_language: Option<String> = None;
    let mut form_prompt: Option<String> = None;
    let mut form_format: Option<AudioResponseFormat> = None;
    let mut temperature: Option<f64> = None;

    loop {
        if body.get(cursor..cursor + 2) == Some(b"--") {
            break;
        }
        if body.get(cursor..cursor + 2) == Some(b"\r\n") {
            cursor += 2;
        } else if body.get(cursor..cursor + 1) == Some(b"\n") {
            cursor += 1;
        } else {
            return Err(ApiError::invalid("Malformed multipart boundary.", None));
        }

        let (header_end, header_sep_len) = find_subslice(&body[cursor..], b"\r\n\r\n")
            .map(|p| (cursor + p, 4))
            .or_else(|| find_subslice(&body[cursor..], b"\n\n").map(|p| (cursor + p, 2)))
            .ok_or_else(|| ApiError::invalid("Malformed multipart part headers.", None))?;

        let headers_str = std::str::from_utf8(&body[cursor..header_end])
            .map_err(|_| ApiError::invalid("Invalid UTF-8 in multipart headers.", None))?;
        let part_start = header_end + header_sep_len;

        let next_delim_rel = find_subslice(&body[part_start..], delim_bytes)
            .ok_or_else(|| ApiError::invalid("Unclosed multipart boundary.", None))?;
        let mut part_end = part_start + next_delim_rel;
        if part_end >= part_start + 2 && &body[part_end - 2..part_end] == b"\r\n" {
            part_end -= 2;
        } else if part_end > part_start && body[part_end - 1] == b'\n' {
            part_end -= 1;
        }
        let part_data = &body[part_start..part_end];
        cursor = part_start + next_delim_rel + delim_bytes.len();

        let (field_name, disp_filename, ct) = parse_part_headers(headers_str)?;
        match field_name.as_str() {
            "file" | "audio" => {
                if file_bytes.is_some() {
                    return Err(ApiError::invalid(
                        "Only one audio file may be uploaded per request.",
                        Some("file"),
                    ));
                }
                if part_data.is_empty() {
                    return Err(ApiError::invalid(
                        "A non-empty file field is required.",
                        Some("file"),
                    ));
                }
                if part_data.len() > max_bytes {
                    return Err(audio_too_large_error(max_bytes));
                }
                file_bytes = Some(part_data.to_vec());
                file_name = disp_filename;
                part_content_type = ct;
            }
            "model" => {
                let text = read_utf8_field(part_data, 256, "model")?;
                if !text.is_empty() {
                    form_model = Some(text);
                }
            }
            "language" => {
                let text = read_utf8_field(part_data, 32, "language")?;
                if !text.is_empty() {
                    if !is_valid_language_tag(&text) {
                        return Err(ApiError::invalid("Invalid language tag.", Some("language")));
                    }
                    form_language = Some(text);
                }
            }
            "prompt" => {
                let text = read_utf8_field(part_data, MAX_PROMPT_BYTES, "prompt")?;
                if !text.is_empty() {
                    form_prompt = Some(text);
                }
            }
            "response_format" => {
                let text = read_utf8_field(part_data, 32, "response_format")?;
                if !text.is_empty() {
                    form_format = Some(parse_response_format(&text)?);
                }
            }
            "temperature" => {
                let text = read_utf8_field(part_data, 32, "temperature")?;
                if !text.is_empty() {
                    let parsed: f64 = text.parse().map_err(|_| {
                        ApiError::invalid(
                            "temperature must be a number between 0 and 2.",
                            Some("temperature"),
                        )
                    })?;
                    if !parsed.is_finite() || !(0.0..=2.0).contains(&parsed) {
                        return Err(ApiError::invalid(
                            "temperature must be a number between 0 and 2.",
                            Some("temperature"),
                        ));
                    }
                    temperature = Some(parsed);
                }
            }
            other => {
                return Err(ApiError::invalid(
                    format!("Unknown multipart field '{other}'."),
                    Some(other),
                ));
            }
        }
    }

    let Some(file_bytes) = file_bytes else {
        return Err(ApiError::invalid(
            "A non-empty file field is required.",
            Some("file"),
        ));
    };
    let info = inspect_audio_bytes(
        &file_bytes,
        file_name.as_deref(),
        part_content_type.as_deref(),
    )
    .ok_or_else(|| {
        ApiError::invalid(
            "Invalid or unsupported audio file; supported formats are WAV, MP3, WebM, M4A/MP4, OGG/Opus, FLAC, AAC and AIFF.",
            Some("file"),
        )
    })?;

    Ok(AudioTranscriptionInput {
        data: file_bytes,
        file_name: sanitize_audio_filename(file_name.as_deref(), info.extension),
        mime_type: info.mime_type,
        model: query_model.or(form_model),
        language: query_language.or(form_language),
        prompt: query_prompt.or(form_prompt),
        response_format: query_format
            .or(form_format)
            .unwrap_or(AudioResponseFormat::Json),
        temperature,
        known_duration_seconds: info.duration_seconds,
    })
}

pub(crate) fn parse_part_headers(
    headers: &str,
) -> Result<(String, Option<String>, Option<String>), ApiError> {
    let mut name = None;
    let mut filename = None;
    let mut content_type = None;

    for line in headers.lines() {
        let Some((h_name, h_val)) = line.split_once(':') else {
            continue;
        };
        let h_name = h_name.trim();
        let h_val = h_val.trim();
        if h_name.eq_ignore_ascii_case("content-disposition") {
            for attr in h_val.split(';').skip(1) {
                let Some((k, v)) = attr.trim().split_once('=') else {
                    continue;
                };
                let k = k.trim();
                let v = v.trim().trim_matches('"');
                if k.eq_ignore_ascii_case("name") {
                    name = Some(v.to_string());
                } else if k.eq_ignore_ascii_case("filename") {
                    filename = Some(v.to_string());
                }
            }
        } else if h_name.eq_ignore_ascii_case("content-type") {
            content_type = Some(h_val.to_string());
        }
    }

    let Some(name) = name.filter(|n| !n.is_empty()) else {
        return Err(ApiError::invalid(
            "Multipart field is missing a Content-Disposition name.",
            None,
        ));
    };
    Ok((name, filename, content_type))
}

pub(crate) fn read_utf8_field(
    data: &[u8],
    max_len: usize,
    field: &str,
) -> Result<String, ApiError> {
    if data.len() > max_len {
        return Err(ApiError::invalid(
            format!("'{field}' exceeds maximum length."),
            Some(field),
        ));
    }
    let text = std::str::from_utf8(data)
        .map_err(|_| ApiError::invalid(format!("'{field}' must be valid UTF-8."), Some(field)))?;
    Ok(text.trim().to_string())
}

pub(crate) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn build_multipart_body(
    input: &AudioTranscriptionInput,
    effective_model: Option<&str>,
    language: Option<&str>,
    boundary: &str,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.data.len() + 1024);
    let file_name = sanitize_audio_filename(Some(&input.file_name), ".wav");

    append_bytes(
        &mut out,
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{file_name}\"\r\nContent-Type: {}\r\n\r\n",
            input.mime_type
        )
        .as_bytes(),
    );
    append_bytes(&mut out, &input.data);
    append_bytes(&mut out, b"\r\n");

    if let Some(model) = effective_model.filter(|m| !m.is_empty()) {
        append_text_field(&mut out, boundary, "model", model);
    }
    if let Some(lang) = language.filter(|l| !l.is_empty()) {
        append_text_field(&mut out, boundary, "language", lang);
    }
    if let Some(prompt) = input.prompt.as_deref().filter(|p| !p.is_empty()) {
        append_text_field(&mut out, boundary, "prompt", prompt);
    }
    if let Some(temp) = input.temperature {
        append_text_field(&mut out, boundary, "temperature", &format!("{temp}"));
    }
    append_text_field(&mut out, boundary, "response_format", "verbose_json");
    append_bytes(&mut out, format!("--{boundary}--\r\n").as_bytes());
    out
}

fn append_text_field(out: &mut Vec<u8>, boundary: &str, name: &str, value: &str) {
    append_bytes(
        out,
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .as_bytes(),
    );
}

fn append_bytes(out: &mut Vec<u8>, slice: &[u8]) {
    out.extend_from_slice(slice);
}

#[cfg(test)]
pub(crate) fn tests_support_wav_bytes_for_wire() -> Vec<u8> {
    tests::sample_wav_bytes()
}

#[cfg(test)]
#[path = "api_server_audio_tests.rs"]
mod tests;
