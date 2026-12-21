use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::http::Uri;
use axum::http::header::AUTHORIZATION;
use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::post;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio::net::TcpListener;

use super::AudioResponseFormat;
use super::DEFAULT_MAX_AUDIO_BYTES;
use super::SttClient;
use super::SttConfig;
use super::inspect_audio_bytes;
use super::is_generic_or_host_chat_model;
use super::normalize_stt_endpoint;
use super::parse_transcription_http_request;
use super::preprocess_audio_inputs;
use super::validate_output_modalities;
use super::write_transcription_http_response;

pub(crate) fn sample_wav_bytes() -> Vec<u8> {
    // Valid 16 kHz mono PCM16 WAV with 1600 bytes (0.050s) of silence
    let pcm_bytes: u32 = 1600;
    let byte_rate: u32 = 16_000 * 2;
    let riff_size: u32 = 36 + pcm_bytes;
    let mut wav = Vec::with_capacity(44 + pcm_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&16_000u32.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&pcm_bytes.to_le_bytes());
    wav.resize(44 + pcm_bytes as usize, 0);
    wav
}

#[test]
fn normalizes_https_and_loopback_stt_endpoints_and_rejects_remote_http() {
    assert_eq!(
        normalize_stt_endpoint("https://agy-api.assenov-solutions.com/direct/v1")
            .expect("https base /v1")
            .as_str(),
        "https://agy-api.assenov-solutions.com/direct/v1/audio/transcriptions"
    );
    assert_eq!(
        normalize_stt_endpoint(
            "https://agy-api.assenov-solutions.com/direct/v1/audio/transcriptions/"
        )
        .expect("https full path")
        .as_str(),
        "https://agy-api.assenov-solutions.com/direct/v1/audio/transcriptions"
    );
    assert_eq!(
        normalize_stt_endpoint("http://127.0.0.1:5095")
            .expect("loopback http")
            .as_str(),
        "http://127.0.0.1:5095/v1/audio/transcriptions"
    );
    assert!(normalize_stt_endpoint("http://192.168.2.46:5095/v1").is_err());
    assert!(normalize_stt_endpoint("https://user:pass@example.com/v1").is_err());
}

#[test]
fn recognizes_host_chat_models_while_preserving_stt_selectors() {
    assert!(is_generic_or_host_chat_model("auto"));
    assert!(is_generic_or_host_chat_model("gpt-5.6-sol"));
    assert!(is_generic_or_host_chat_model("gpt-5.6-terra (Medium)"));
    assert!(is_generic_or_host_chat_model("gpt-6-astra (Low)"));
    assert!(is_generic_or_host_chat_model("gpt-reserve"));
    assert!(is_generic_or_host_chat_model("gpt-image-2"));
    assert!(is_generic_or_host_chat_model("sonnet"));
    assert!(!is_generic_or_host_chat_model("gemini-3.5-flash-lite"));
    assert!(!is_generic_or_host_chat_model("flash-lite"));
    assert!(!is_generic_or_host_chat_model("whisper-1"));
}

#[test]
fn validates_output_modalities_allowing_text_only() {
    assert!(validate_output_modalities(None).is_ok());
    assert!(validate_output_modalities(Some(&json!(null))).is_ok());
    assert!(validate_output_modalities(Some(&json!(["text"]))).is_ok());
    assert!(validate_output_modalities(Some(&json!(["audio"]))).is_err());
    assert!(validate_output_modalities(Some(&json!(["text", "audio"]))).is_err());
    assert!(validate_output_modalities(Some(&json!([]))).is_err());
}

#[test]
fn inspects_wav_mp3_webm_ogg_flac_m4a_and_rejects_pdf() {
    let wav = sample_wav_bytes();
    let wav_info = inspect_audio_bytes(&wav, None, None).expect("inspect WAV");
    assert_eq!(wav_info.mime_type, "audio/wav");
    assert_eq!(wav_info.duration_seconds, Some(0.05));

    let mp3 = b"ID3\x04\x00\x00\x00\x00\x00\x00\xff\xfb\x90\x64";
    assert_eq!(
        inspect_audio_bytes(mp3, None, None).map(|i| i.mime_type),
        Some("audio/mpeg")
    );

    let webm = [0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81];
    assert_eq!(
        inspect_audio_bytes(&webm, None, None).map(|i| i.mime_type),
        Some("audio/webm")
    );

    let pdf = b"%PDF-1.7\n1 0 obj";
    assert_eq!(
        inspect_audio_bytes(pdf, Some("doc.wav"), Some("audio/wav")),
        None
    );
}

#[test]
fn parses_multipart_and_raw_binary_transcription_uploads() {
    let wav = sample_wav_bytes();
    let boundary = "----TestBoundary7MA4YWxkTrZu0gW";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"voice.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&wav);
    body.extend_from_slice(
        format!(
            "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nflash-lite\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\nverbose_json\r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
            .expect("header"),
    );
    let uri: Uri = "/v1/audio/transcriptions?language=bg"
        .parse()
        .expect("parse uri");
    let parsed = parse_transcription_http_request(
        &headers,
        &uri,
        &Bytes::from(body),
        DEFAULT_MAX_AUDIO_BYTES,
    )
    .expect("parse multipart upload");
    assert_eq!(parsed.file_name, "voice.wav");
    assert_eq!(parsed.mime_type, "audio/wav");
    assert_eq!(parsed.language.as_deref(), Some("bg"));
    assert_eq!(parsed.model.as_deref(), Some("flash-lite"));
    assert_eq!(parsed.response_format, AudioResponseFormat::VerboseJson);

    let mut raw_headers = HeaderMap::new();
    raw_headers.insert(CONTENT_TYPE, HeaderValue::from_static("audio/wav"));
    let raw_uri: Uri = "/v1/audio/transcriptions?language=en&model=auto&response_format=text"
        .parse()
        .expect("parse raw uri");
    let raw_parsed = parse_transcription_http_request(
        &raw_headers,
        &raw_uri,
        &Bytes::from(wav),
        DEFAULT_MAX_AUDIO_BYTES,
    )
    .expect("parse raw audio upload");
    assert_eq!(raw_parsed.language.as_deref(), Some("en"));
    assert_eq!(raw_parsed.model.as_deref(), Some("auto"));
    assert_eq!(raw_parsed.response_format, AudioResponseFormat::Text);
}

#[tokio::test]
async fn stt_client_substitutes_host_models_and_retries_on_retired_404_model() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_route = Arc::clone(&calls);

    let app =
        Router::new()
            .route(
                "/direct/v1/audio/transcriptions",
                post(
                    move |State(counter): State<Arc<AtomicUsize>>,
                          headers: HeaderMap,
                          body: Bytes| async move {
                        let auth = headers
                            .get(AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default();
                        assert_eq!(auth, "Bearer test-stt-secret");
                        let body_text = String::from_utf8_lossy(&body);
                        let step = counter.fetch_add(1, Ordering::SeqCst);
                        if body_text.contains("retired-gemini-2.9-flash") {
                            assert_eq!(step, 0);
                            return (
                                StatusCode::NOT_FOUND,
                                Json(json!({"error": {"message": "Model retired"}})),
                            )
                                .into_response();
                        }
                        assert!(body_text.contains("name=\"model\"\r\n\r\nauto\r\n"));
                        Json(json!({
                            "text": "Здравей свят",
                            "model": "gemini-3.8-flash-medium",
                            "audio_seconds": 1.25,
                            "language": "bg"
                        }))
                        .into_response()
                    },
                ),
            )
            .with_state(calls_for_route);

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock stt");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = SttClient::new(SttConfig {
        endpoint: normalize_stt_endpoint(&format!("http://{addr}/direct/v1"))
            .expect("normalize mock url"),
        api_token: Some("test-stt-secret".to_string()),
        model: Some("auto".to_string()),
        language: None,
        fallback_to_auto: true,
        max_upload_bytes: DEFAULT_MAX_AUDIO_BYTES,
        timeout: Duration::from_secs(10),
    })
    .expect("build stt client");

    // 1. Retired model triggers 404 -> automatic retry with "auto"
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("audio/wav"));
    let uri: Uri = "/v1/audio/transcriptions?language=bg&model=retired-gemini-2.9-flash"
        .parse()
        .expect("uri");
    let req = parse_transcription_http_request(
        &headers,
        &uri,
        &Bytes::from(sample_wav_bytes()),
        DEFAULT_MAX_AUDIO_BYTES,
    )
    .expect("parse");
    let res = client
        .transcribe(&req)
        .await
        .expect("transcribe with fallback");
    assert_eq!(res.text, "Здравей свят");
    assert_eq!(res.model, "gemini-3.8-flash-medium");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    let http_res = write_transcription_http_response(&req, res);
    assert_eq!(http_res.status(), StatusCode::OK);

    // 2. Preprocess audio input in ResponseItem::Message (and verify 503 when unconfigured)
    let b64 = STANDARD.encode(sample_wav_bytes());
    let mut items = vec![ResponseItem::Message {
        id: None,
        role: "user".to_string(),
        content: vec![
            ContentItem::InputText {
                text: "Summarize:".to_string(),
            },
            ContentItem::InputAudio {
                audio_url: format!("data:audio/wav;name=note.wav;base64,{b64}"),
            },
        ],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }];

    let err = preprocess_audio_inputs(&mut items, None, false)
        .await
        .expect_err("unconfigured STT must return 503");
    assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        err.code.as_deref(),
        Some("audio_transcription_not_configured")
    );

    preprocess_audio_inputs(&mut items, Some(&client), false)
        .await
        .expect("preprocess audio via mock STT");
    assert_eq!(
        items[0],
        ResponseItem::Message {
            id: None,
            role: "user".to_string(),
            content: vec![
                ContentItem::InputText {
                    text: "Summarize:".to_string(),
                },
                ContentItem::InputText {
                    text: "[Audio transcript (note.wav)]\nЗдравей свят".to_string(),
                },
            ],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        }
    );
}
