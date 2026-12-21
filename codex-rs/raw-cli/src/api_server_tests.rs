use std::net::SocketAddr;

use axum::http::HeaderMap;
use axum::http::HeaderValue;
use axum::http::header::AUTHORIZATION;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelPreset;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use pretty_assertions::assert_eq;

use super::ListenScope;
use super::authorization_is_valid;
use super::error_response;
use super::model_alias_selection;
use super::model_catalog_entries;
use super::requires_api_authorization;
use super::unauthorized_response;
use super::upstream_status;
use super::validate_server_options;
use crate::api_server_response::CapabilityFilter;
use crate::api_server_response::models_catalog_response;
use crate::runtime::select_effective_model_slug;

const VALID_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const OTHER_VALID_TOKEN: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

#[test]
fn validates_listen_scope_concurrency_and_token_requirements() {
    let ipv4_loopback: SocketAddr = "127.0.0.1:0".parse().expect("IPv4 loopback address");
    let ipv6_loopback: SocketAddr = "[::1]:0".parse().expect("IPv6 loopback address");
    let all_ipv4: SocketAddr = "0.0.0.0:8080".parse().expect("all IPv4 interfaces");
    let all_ipv6: SocketAddr = "[::]:8080".parse().expect("all IPv6 interfaces");

    assert_eq!(
        validate_server_options(
            ipv4_loopback,
            /*max_concurrency*/ 1,
            /*api_token*/ None
        )
        .expect("valid unauthenticated IPv4 loopback options"),
        ListenScope::Loopback
    );
    assert_eq!(
        validate_server_options(
            ipv6_loopback,
            /*max_concurrency*/ 1,
            /*api_token*/ None
        )
        .expect("valid unauthenticated IPv6 loopback options"),
        ListenScope::Loopback
    );
    assert_eq!(
        validate_server_options(all_ipv4, /*max_concurrency*/ 1, Some(VALID_TOKEN))
            .expect("valid authenticated all-interface IPv4 options"),
        ListenScope::NonLoopback
    );
    assert_eq!(
        validate_server_options(all_ipv6, /*max_concurrency*/ 1, Some(VALID_TOKEN))
            .expect("valid authenticated all-interface IPv6 options"),
        ListenScope::NonLoopback
    );
    assert!(
        validate_server_options(
            ipv4_loopback,
            /*max_concurrency*/ 0,
            /*api_token*/ None
        )
        .is_err()
    );
    assert!(
        validate_server_options(
            ipv4_loopback,
            /*max_concurrency*/ 257,
            /*api_token*/ None
        )
        .is_err()
    );
    assert!(
        validate_server_options(
            all_ipv4, /*max_concurrency*/ 1, /*api_token*/ None
        )
        .is_err()
    );
    assert!(validate_server_options(ipv4_loopback, /*max_concurrency*/ 1, Some("")).is_err());
    assert!(
        validate_server_options(ipv4_loopback, /*max_concurrency*/ 1, Some("too-short")).is_err()
    );
    assert!(
        validate_server_options(
            ipv4_loopback,
            /*max_concurrency*/ 1,
            Some("token with spaces")
        )
        .is_err()
    );
    assert!(
        validate_server_options(
            ipv4_loopback,
            /*max_concurrency*/ 1,
            Some("!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!")
        )
        .is_err()
    );
}

#[test]
fn bearer_auth_is_optional_without_a_configured_token_and_strict_when_enabled() {
    let no_headers = HeaderMap::new();
    assert!(authorization_is_valid(
        &no_headers,
        /*expected_token*/ None
    ));

    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer raw-local"));
    assert!(authorization_is_valid(
        &headers, /*expected_token*/ None
    ));
    assert!(!authorization_is_valid(&no_headers, Some(VALID_TOKEN)));
    assert!(!authorization_is_valid(&headers, Some(VALID_TOKEN)));

    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static(
            "bearer 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ),
    );
    assert!(authorization_is_valid(&headers, Some(VALID_TOKEN)));

    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static(
            "Basic 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ),
    );
    assert!(!authorization_is_valid(&headers, Some(VALID_TOKEN)));

    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_static(
            "Bearer fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210",
        ),
    );
    assert!(!authorization_is_valid(&headers, Some(VALID_TOKEN)));
    assert!(authorization_is_valid(&headers, Some(OTHER_VALID_TOKEN)));

    headers.append(
        AUTHORIZATION,
        HeaderValue::from_static(
            "Bearer 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ),
    );
    assert!(!authorization_is_valid(&headers, Some(VALID_TOKEN)));
}

#[test]
fn health_is_open_while_ready_and_the_v1_namespace_are_protected() {
    assert!(!requires_api_authorization("/healthz"));
    assert!(!requires_api_authorization("/other"));
    assert!(requires_api_authorization("/readyz"));
    assert!(requires_api_authorization("/v1"));
    assert!(requires_api_authorization("/v1/models"));
    assert!(!requires_api_authorization("/v10/models"));
}

#[test]
fn unauthorized_responses_advertise_bearer_authentication() {
    let response = unauthorized_response();

    assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers().get(axum::http::header::WWW_AUTHENTICATE),
        Some(&HeaderValue::from_static("Bearer"))
    );
}

#[test]
fn maps_typed_upstream_failures_to_useful_http_statuses() {
    assert_eq!(
        upstream_status(&codex_api::ApiError::InvalidRequest {
            message: "bad input".to_string(),
        }),
        axum::http::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        upstream_status(&codex_api::ApiError::QuotaExceeded),
        axum::http::StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        upstream_status(&codex_api::ApiError::ServerOverloaded),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        upstream_status(&codex_api::ApiError::Transport(
            codex_api::TransportError::Http {
                status: axum::http::StatusCode::FORBIDDEN,
                url: Some("https://example.test/images/generations".to_string()),
                headers: None,
                body: Some("forbidden".to_string()),
            }
        )),
        axum::http::StatusCode::FORBIDDEN
    );
}

#[test]
fn api_errors_use_the_openai_envelope() {
    let response = error_response(
        axum::http::StatusCode::BAD_REQUEST,
        "bad input",
        Some("input"),
        Some("invalid_input"),
    );

    assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    assert_eq!(
        response
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
}

#[test]
fn parses_model_reasoning_effort_aliases() {
    assert_eq!(
        model_alias_selection(Some("gpt-5.6-sol (High)"), None),
        (Some("gpt-5.6-sol".to_string()), Some(ReasoningEffort::High))
    );
    assert_eq!(
        model_alias_selection(Some("gpt-5.6-sol(xhigh)"), None),
        (
            Some("gpt-5.6-sol".to_string()),
            Some(ReasoningEffort::XHigh)
        )
    );
}

#[test]
fn explicit_reasoning_effort_overrides_model_alias() {
    assert_eq!(
        model_alias_selection(Some("gpt-5.6-terra (Ultra)"), Some(ReasoningEffort::Low)),
        (
            Some("gpt-5.6-terra".to_string()),
            Some(ReasoningEffort::Low)
        )
    );
    assert_eq!(
        model_alias_selection(Some("gpt-5.6-terra (Unknown)"), None),
        (Some("gpt-5.6-terra (Unknown)".to_string()), None)
    );
    assert_eq!(
        model_alias_selection(Some("auto (High)"), None),
        (Some("auto".to_string()), Some(ReasoningEffort::High))
    );
}

fn sample_preset(
    slug: &str,
    display_name: &str,
    is_default: bool,
    modalities: Vec<InputModality>,
) -> ModelPreset {
    ModelPreset {
        id: slug.to_string(),
        model: slug.to_string(),
        display_name: display_name.to_string(),
        description: String::new(),
        default_reasoning_effort: ReasoningEffort::Medium,
        supported_reasoning_efforts: vec![ReasoningEffortPreset {
            effort: ReasoningEffort::High,
            description: String::new(),
        }],
        supports_personality: false,
        additional_speed_tiers: Vec::new(),
        service_tiers: Vec::new(),
        default_service_tier: None,
        is_default,
        upgrade: None,
        show_in_picker: true,
        multi_agent_version: None,
        availability_nux: None,
        supported_in_api: true,
        input_modalities: modalities,
    }
}

#[test]
fn auto_selector_and_retired_configured_default_resolve_to_live_catalog_default() {
    let catalog = vec![
        sample_preset(
            "gpt-5.6-sol",
            "GPT-5.6 Sol",
            false,
            vec![InputModality::Text, InputModality::Image],
        ),
        sample_preset(
            "gpt-6-astra",
            "GPT-6 Astra",
            true,
            vec![InputModality::Text, InputModality::Image],
        ),
    ];

    assert_eq!(
        select_effective_model_slug(Some("auto"), None, &catalog),
        Some("gpt-6-astra".to_string())
    );
    assert_eq!(
        select_effective_model_slug(None, Some("gpt-5.6-sol"), &catalog),
        Some("gpt-5.6-sol".to_string())
    );
    assert_eq!(
        select_effective_model_slug(Some("auto"), Some("retired-gpt-5.1"), &catalog),
        Some("gpt-6-astra".to_string())
    );
    assert_eq!(
        select_effective_model_slug(Some("gpt-5.6-sol"), Some("gpt-6-astra"), &catalog),
        Some("gpt-5.6-sol".to_string())
    );
}

#[test]
fn model_catalog_emits_capability_metadata_and_filters_by_capability() {
    let presets = vec![
        sample_preset(
            "gpt-6-astra",
            "GPT-6 Astra",
            true,
            vec![InputModality::Text, InputModality::Image],
        ),
        sample_preset(
            "gpt-text-only",
            "GPT Text",
            false,
            vec![InputModality::Text],
        ),
    ];

    let without_stt = model_catalog_entries(&presets, false);
    assert_eq!(without_stt.len(), 4);
    assert!(!without_stt[0].supports_audio);
    assert!(without_stt[0].supports_images);
    assert!(!without_stt[2].supports_images);

    let with_stt = model_catalog_entries(&presets, true);
    assert!(with_stt.iter().all(|entry| entry.supports_audio));

    let audio_filter =
        CapabilityFilter::parse_query_pairs(&[("capability".to_string(), "audio".to_string())])
            .expect("parse audio capability")
            .expect("audio filter");
    assert_eq!(
        without_stt
            .iter()
            .filter(|entry| audio_filter.matches(entry))
            .count(),
        0
    );
    assert_eq!(
        with_stt
            .iter()
            .filter(|entry| audio_filter.matches(entry))
            .count(),
        4
    );

    let image_filter =
        CapabilityFilter::parse_query_pairs(&[("capability".to_string(), "image".to_string())])
            .expect("parse image capability")
            .expect("image filter");
    assert_eq!(
        with_stt
            .iter()
            .filter(|entry| image_filter.matches(entry))
            .count(),
        2
    );

    let image_gen_filter = CapabilityFilter::parse_query_pairs(&[(
        "capability".to_string(),
        "image_generation".to_string(),
    )])
    .expect("parse image_generation capability")
    .expect("image_generation filter");
    assert_eq!(
        with_stt
            .iter()
            .filter(|entry| image_gen_filter.matches(entry))
            .count(),
        4
    );

    let image_edit_filter = CapabilityFilter::parse_query_pairs(&[(
        "capability".to_string(),
        "image_edit".to_string(),
    )])
    .expect("parse image_edit capability")
    .expect("image_edit filter");
    assert_eq!(
        with_stt
            .iter()
            .filter(|entry| image_edit_filter.matches(entry))
            .count(),
        2
    );

    assert!(
        CapabilityFilter::parse_query_pairs(&[("capability".to_string(), "unknown".to_string(),)])
            .is_err()
    );

    let rendered = models_catalog_response(&with_stt[..1], 1_700_000_000);
    assert_eq!(rendered["data"][0]["id"], "gpt-6-astra");
    assert_eq!(rendered["data"][0]["name"], "GPT-6 Astra");
    assert_eq!(rendered["data"][0]["supports_text"], true);
    assert_eq!(rendered["data"][0]["supports_audio"], true);
    assert_eq!(rendered["data"][0]["supports_images"], true);
    assert_eq!(rendered["data"][0]["supports_image_generation"], true);
    assert_eq!(rendered["data"][0]["supports_image_edit"], true);
    assert_eq!(
        rendered["data"][0]["capabilities"],
        serde_json::json!({
            "text_input": true,
            "audio_input": true,
            "image_input": true,
            "image_generation": true,
            "image_edit": true,
        })
    );
}
