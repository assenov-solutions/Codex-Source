use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_api::ImageBackground;
use codex_api::ImageData;
use codex_api::ImageEditRequest;
use codex_api::ImageGenerationRequest;
use codex_api::ImageQuality;
use codex_api::ImageResponse;
use http::HeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http::header::CONTENT_TYPE;
use pretty_assertions::assert_eq;
use serde_json::json;

use super::DEFAULT_IMAGE_MODEL;
use super::MAX_SINGLE_IMAGE_BYTES;
use super::canonicalize_image_bytes;
use super::image_generation_response;
use super::parse_image_edit_http_request;
use super::parse_image_edit_json_request;
use super::parse_image_generation_request;

const SAMPLE_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
const SAMPLE_JPEG: &[u8] = b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00\x01";
const SAMPLE_WEBP: &[u8] = b"RIFF\x04\x00\x00\x00WEBP";

fn png_data_url() -> String {
    format!("data:image/png;base64,{}", STANDARD.encode(SAMPLE_PNG))
}

fn jpeg_data_url() -> String {
    format!("data:image/jpeg;base64,{}", STANDARD.encode(SAMPLE_JPEG))
}

fn webp_data_url() -> String {
    format!("data:image/webp;base64,{}", STANDARD.encode(SAMPLE_WEBP))
}

#[test]
fn parses_image_generation_defaults() {
    let request = parse_image_generation_request(json!({
        "prompt": "paint a blue whale"
    }))
    .expect("parse image generation request");

    assert_eq!(
        request,
        ImageGenerationRequest {
            prompt: "paint a blue whale".to_string(),
            background: Some(ImageBackground::Auto),
            model: DEFAULT_IMAGE_MODEL.to_string(),
            n: None,
            quality: Some(ImageQuality::Auto),
            size: Some("auto".to_string()),
        }
    );
}

#[test]
fn resolves_host_chat_and_auto_models_to_default_image_model() {
    for host_model in [
        "auto",
        "gpt-5.6-luna",
        "gpt-5.6-terra",
        "gpt-5.6-sol",
        "gpt-6-astra",
        "gpt-5.4-mini",
    ] {
        let request = parse_image_generation_request(json!({
            "prompt": "clean document form",
            "model": host_model
        }))
        .expect("host chat model should resolve to default image model");
        assert_eq!(request.model, DEFAULT_IMAGE_MODEL);
    }
}

#[test]
fn parses_explicit_image_generation_controls() {
    let request = parse_image_generation_request(json!({
        "prompt": "paint a blue whale",
        "model": "gpt-image-1.5",
        "n": 2,
        "quality": "high",
        "size": "1536x1024",
        "background": "opaque",
        "response_format": "b64_json"
    }))
    .expect("parse image generation controls");

    assert_eq!(
        request,
        ImageGenerationRequest {
            prompt: "paint a blue whale".to_string(),
            background: Some(ImageBackground::Opaque),
            model: "gpt-image-1.5".to_string(),
            n: Some(2),
            quality: Some(ImageQuality::High),
            size: Some("1536x1024".to_string()),
        }
    );
}

#[test]
fn rejects_invalid_image_generation_requests() {
    let cases = [
        (json!({}), "prompt"),
        (json!({"prompt": " "}), "prompt"),
        (json!({"prompt": "x", "model": " "}), "model"),
        (json!({"prompt": "x", "size": " "}), "size"),
        (json!({"prompt": "x", "n": 0}), "n"),
        (json!({"prompt": "x", "n": 5}), "n"),
        (
            json!({"prompt": "x", "response_format": "url"}),
            "response_format",
        ),
        (json!({"prompt": "x", "stream": true}), "stream"),
    ];

    for (value, param) in cases {
        let error = parse_image_generation_request(value).expect_err("request must fail");
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.param.as_deref(), Some(param));
    }
}

#[test]
fn parses_image_edit_json_single_and_multiple_images() {
    let multi = parse_image_edit_json_request(json!({
        "model": "gpt-5.6-luna",
        "prompt": "Remove handwriting and produce clean blank template",
        "images": [
            {"image_url": png_data_url()},
            jpeg_data_url()
        ],
        "quality": "high",
        "size": "1024x1536",
        "background": "opaque",
        "n": 1,
        "response_format": "b64_json"
    }))
    .expect("parse multi-image JSON edit request");

    assert_eq!(
        multi,
        ImageEditRequest {
            images: vec![
                codex_api::ImageUrl {
                    image_url: png_data_url(),
                },
                codex_api::ImageUrl {
                    image_url: jpeg_data_url(),
                },
            ],
            prompt: "Remove handwriting and produce clean blank template".to_string(),
            background: Some(ImageBackground::Opaque),
            model: DEFAULT_IMAGE_MODEL.to_string(),
            n: Some(1),
            quality: Some(ImageQuality::High),
            size: Some("1024x1536".to_string()),
        }
    );

    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let body = serde_json::to_vec(&json!({
        "image": webp_data_url(),
        "prompt": "Clean background"
    }))
    .expect("serialize single image JSON");
    let single =
        parse_image_edit_http_request(&headers, &body).expect("parse single image JSON edit");
    assert_eq!(single.images.len(), 1);
    assert_eq!(single.images[0].image_url, webp_data_url());
    assert_eq!(single.model, DEFAULT_IMAGE_MODEL);
}

#[test]
fn parses_image_edit_multipart_form_data() {
    let boundary = "----CreditlandEditBoundary42";
    let mut png_with_embedded_boundary = SAMPLE_PNG.to_vec();
    png_with_embedded_boundary
        .extend_from_slice(format!("raw--{boundary}inside-binary").as_bytes());
    let expected_png_url = format!(
        "data:image/png;base64,{}",
        STANDARD.encode(&png_with_embedded_boundary)
    );
    let mut body = Vec::new();
    let mut add_part = |headers: &str, data: &[u8]| {
        body.extend_from_slice(format!("--{boundary}\r\n{headers}\r\n\r\n").as_bytes());
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    };

    add_part(
        "Content-Disposition: form-data; name=\"image[]\"; filename=\"page1.png\"\r\nContent-Type: image/png",
        &png_with_embedded_boundary,
    );
    add_part(
        "Content-Disposition: form-data; name=\"image[]\"; filename=\"page2.jpg\"\r\nContent-Type: image/jpeg",
        SAMPLE_JPEG,
    );
    add_part(
        "Content-Disposition: form-data; name=\"image\"; filename=\"stamp.webp\"\r\nContent-Type: image/webp",
        SAMPLE_WEBP,
    );
    add_part(
        "Content-Disposition: form-data; name=\"prompt\"",
        b"Clean handwritten entries",
    );
    add_part(
        "Content-Disposition: form-data; name=\"model\"",
        b"gpt-6-astra",
    );
    add_part("Content-Disposition: form-data; name=\"n\"", b"1");
    add_part("Content-Disposition: form-data; name=\"quality\"", b"high");
    add_part(
        "Content-Disposition: form-data; name=\"size\"",
        b"1024x1536",
    );
    add_part(
        "Content-Disposition: form-data; name=\"background\"",
        b"opaque",
    );
    add_part(
        "Content-Disposition: form-data; name=\"response_format\"",
        b"b64_json",
    );
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
            .expect("valid content-type"),
    );

    let parsed = parse_image_edit_http_request(&headers, &body).expect("parse multipart edit");
    assert_eq!(parsed.images.len(), 3);
    assert_eq!(parsed.images[0].image_url, expected_png_url);
    assert_eq!(parsed.images[1].image_url, jpeg_data_url());
    assert_eq!(parsed.images[2].image_url, webp_data_url());
    assert_eq!(parsed.prompt, "Clean handwritten entries");
    assert_eq!(parsed.model, DEFAULT_IMAGE_MODEL);
    assert_eq!(parsed.n, Some(1));
    assert_eq!(parsed.quality, Some(ImageQuality::High));
    assert_eq!(parsed.size.as_deref(), Some("1024x1536"));
    assert_eq!(parsed.background, Some(ImageBackground::Opaque));
}

#[test]
fn rejects_invalid_image_edit_requests_and_enforces_limits() {
    let png = png_data_url();
    let invalid_cases = [
        (json!({"prompt": "clean"}), "images"),
        (json!({"prompt": "clean", "images": []}), "images"),
        (
            json!({
                "prompt": "clean",
                "images": [&png, &png, &png, &png, &png]
            }),
            "images",
        ),
        (
            json!({
                "prompt": "clean",
                "image": &png,
                "images": [&png]
            }),
            "images",
        ),
        (
            json!({
                "prompt": "clean",
                "images": ["https://example.com/scan.png"]
            }),
            "images",
        ),
        (
            json!({
                "prompt": "clean",
                "images": ["data:image/png;base64,aGVsbG8="]
            }),
            "images",
        ),
        (
            json!({
                "prompt": " ",
                "images": [&png]
            }),
            "prompt",
        ),
        (
            json!({
                "prompt": "clean",
                "images": [&png],
                "mask": &png
            }),
            "mask",
        ),
    ];

    for (payload, expected_param) in invalid_cases {
        let error = parse_image_edit_json_request(payload).expect_err("edit payload must fail");
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.param.as_deref(), Some(expected_param));
    }

    let mut plain_headers = HeaderMap::new();
    plain_headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
    let ct_error =
        parse_image_edit_http_request(&plain_headers, b"hello").expect_err("text/plain must fail");
    assert_eq!(ct_error.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let mut oversized_single = SAMPLE_PNG.to_vec();
    oversized_single.resize(MAX_SINGLE_IMAGE_BYTES + 1, 0);
    let mut total = 0usize;
    let single_err = canonicalize_image_bytes(&oversized_single, &mut total, "image")
        .expect_err("single image > 15 MiB must fail");
    assert_eq!(single_err.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(single_err.code.as_deref(), Some("image_too_large"));

    let mut chunk_13m = SAMPLE_PNG.to_vec();
    chunk_13m.resize(13 * 1024 * 1024, 0);
    let mut agg_total = 0usize;
    canonicalize_image_bytes(&chunk_13m, &mut agg_total, "image").expect("first 13 MiB image fits");
    let agg_err = canonicalize_image_bytes(&chunk_13m, &mut agg_total, "image")
        .expect_err("second 13 MiB image exceeds 24 MiB aggregate limit");
    assert_eq!(agg_err.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(agg_err.code.as_deref(), Some("image_too_large"));
}

#[test]
fn renders_image_generation_response_without_copying_api_only_fields() {
    let response = image_generation_response(ImageResponse {
        created: 123,
        data: vec![
            ImageData {
                b64_json: "first".to_string(),
            },
            ImageData {
                b64_json: "second".to_string(),
            },
        ],
        background: Some(ImageBackground::Opaque),
        quality: Some(ImageQuality::High),
        size: Some("1536x1024".to_string()),
    });

    assert_eq!(
        response,
        json!({
            "created": 123,
            "data": [
                {"b64_json": "first"},
                {"b64_json": "second"}
            ],
            "background": "opaque",
            "quality": "high",
            "size": "1536x1024"
        })
    );
}
