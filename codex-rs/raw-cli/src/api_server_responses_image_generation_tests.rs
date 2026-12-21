use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_api::ImageBackground;
use codex_api::ImageData;
use codex_api::ImageEditRequest;
use codex_api::ImageGenerationRequest;
use codex_api::ImageQuality;
use codex_api::ImageResponse;
use codex_api::ImageUrl;
use codex_protocol::ResponseItemId;
use codex_protocol::models::ResponseItem;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;

use super::ImageGenerationInvocation;
use super::MAX_IMAGE_GENERATION_PROMPT_BYTES;
use super::image_generation_invocation;
use super::image_generation_response;
use super::image_generation_result;
use crate::api_server_image_wire::DEFAULT_IMAGE_MODEL;
use crate::api_server_wire::parse_responses_request;

const PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

fn png_data_url() -> String {
    format!("data:image/png;base64,{PNG_BASE64}")
}

fn image_request(tool_choice: Option<Value>) -> Value {
    let mut request = json!({
        "model": "gpt-5.6-sol",
        "input": [{
            "role": "user",
            "content": [{"type": "input_text", "text": "Draw a blue square"}]
        }],
        "tools": [{"type": "image_generation"}]
    });
    if let Some(tool_choice) = tool_choice {
        request["tool_choice"] = tool_choice;
    }
    request
}

fn parsed_image_request(tool_choice: Option<Value>) -> crate::api_server_wire::ParsedRequest {
    parse_responses_request(image_request(tool_choice)).expect("parse image request")
}

fn image_response(results: &[&str]) -> ImageResponse {
    ImageResponse {
        created: 1,
        data: results
            .iter()
            .map(|result| ImageData {
                b64_json: (*result).to_string(),
            })
            .collect(),
        background: None,
        quality: None,
        size: None,
    }
}

#[test]
fn accepts_explicit_auto_and_omitted_image_tool_choice() {
    let explicit = parsed_image_request(Some(json!({"type": "image_generation"})));
    let auto = parsed_image_request(Some(json!("auto")));
    let omitted = parsed_image_request(None);

    assert_eq!(explicit.tool_choice, "image_generation");
    assert_eq!(auto.tool_choice, "auto");
    assert_eq!(omitted.tool_choice, "auto");
    assert_eq!(
        image_generation_invocation(&explicit)
            .expect("validate explicit request")
            .expect("detect image request"),
        ImageGenerationInvocation::Generate(ImageGenerationRequest {
            prompt: "Draw a blue square".to_string(),
            background: Some(ImageBackground::Auto),
            model: DEFAULT_IMAGE_MODEL.to_string(),
            n: Some(1),
            quality: Some(ImageQuality::Auto),
            size: Some("auto".to_string()),
        })
    );
    assert!(
        image_generation_invocation(&auto)
            .expect("validate auto request")
            .is_some()
    );
    assert!(
        image_generation_invocation(&omitted)
            .expect("validate omitted-choice request")
            .is_some()
    );
}

#[test]
fn accepts_input_images_plus_input_text_as_image_edit_invocation() {
    let data_url = png_data_url();
    let parsed = parse_responses_request(json!({
        "model": "gpt-5.6-luna",
        "input": [{
            "role": "user",
            "content": [
                {"type": "input_image", "image_url": &data_url},
                {"type": "input_text", "text": "Remove handwritten text and preserve table lines"},
                {"type": "input_image", "image_url": &data_url}
            ]
        }],
        "tools": [{
            "type": "image_generation",
            "size": "1024x1536",
            "quality": "high",
            "background": "opaque"
        }],
        "tool_choice": {"type": "image_generation"},
        "stream": false
    }))
    .expect("parse responses image edit request");

    assert_eq!(
        image_generation_invocation(&parsed)
            .expect("validate image edit invocation")
            .expect("detect image edit invocation"),
        ImageGenerationInvocation::Edit(ImageEditRequest {
            images: vec![
                ImageUrl {
                    image_url: data_url.clone(),
                },
                ImageUrl {
                    image_url: data_url,
                },
            ],
            prompt: "Remove handwritten text and preserve table lines".to_string(),
            background: Some(ImageBackground::Opaque),
            model: DEFAULT_IMAGE_MODEL.to_string(),
            n: Some(1),
            quality: Some(ImageQuality::High),
            size: Some("1024x1536".to_string()),
        })
    );
}

#[test]
fn rejects_invalid_image_tool_and_choice_shapes() {
    let cases = [
        image_request(Some(json!("none"))),
        image_request(Some(json!("required"))),
        json!({
            "input": "Draw a square",
            "tools": [{"type": "image_generation", "unknown_opt": true}]
        }),
        json!({
            "input": "Draw a square",
            "tools": [{"type": "image_generation", "quality": "invalid"}]
        }),
        json!({
            "input": "Draw a square",
            "tools": [
                {"type": "image_generation"},
                {"type": "function", "name": "lookup"}
            ]
        }),
    ];

    for request in cases {
        let error = match parse_responses_request(request) {
            Ok(request) => {
                image_generation_invocation(&request).expect_err("image request must be rejected")
            }
            Err(error) => error,
        };
        assert!(matches!(
            error.param.as_deref(),
            Some("tool_choice" | "tools")
        ));
    }
}

#[test]
fn rejects_non_single_shot_image_inputs() {
    let long_prompt = "x".repeat(MAX_IMAGE_GENERATION_PROMPT_BYTES + 1);
    let valid_png = png_data_url();
    let cases = [
        json!({"instructions": "Draw precisely"}),
        json!({"stream": true}),
        json!({"reasoning": {"effort": "high"}}),
        json!({"service_tier": "default"}),
        json!({"input": "   "}),
        json!({"input": long_prompt}),
        json!({"input": [
            {"role": "user", "content": "first"},
            {"role": "user", "content": "second"}
        ]}),
        json!({"input": [{
            "role": "user",
            "content": [
                {"type": "input_text", "text": "first"},
                {"type": "input_text", "text": "second"}
            ]
        }]}),
        json!({"input": [{
            "role": "user",
            "content": [{"type": "input_image", "image_url": &valid_png}]
        }]}),
        json!({"input": [{
            "role": "user",
            "content": [
                {"type": "input_image", "image_url": "https://example.com/a.png"},
                {"type": "input_text", "text": "clean"}
            ]
        }]}),
        json!({"input": [{
            "role": "user",
            "content": [
                {"type": "input_image", "image_url": "data:image/png;base64,aGVsbG8="},
                {"type": "input_text", "text": "clean"}
            ]
        }]}),
        json!({"input": [{
            "role": "user",
            "content": [
                {"type": "input_image", "image_url": &valid_png},
                {"type": "input_image", "image_url": &valid_png},
                {"type": "input_image", "image_url": &valid_png},
                {"type": "input_image", "image_url": &valid_png},
                {"type": "input_image", "image_url": &valid_png},
                {"type": "input_text", "text": "clean"}
            ]
        }]}),
        json!({"input": [{
            "type": "function_call",
            "name": "draw",
            "arguments": "{}",
            "call_id": "call_1"
        }]}),
    ];

    for overrides in cases {
        let mut request = image_request(Some(json!({"type": "image_generation"})));
        for (key, value) in overrides
            .as_object()
            .expect("request overrides must be an object")
        {
            request[key] = value.clone();
        }
        let request = parse_responses_request(request).expect("parse strict-path candidate");
        assert!(
            image_generation_invocation(&request).is_err(),
            "request should fail strict image validation: {overrides}"
        );
    }
}

#[test]
fn requires_exactly_one_decodable_png_result() {
    assert!(image_generation_result(image_response(&[])).is_err());
    assert!(image_generation_result(image_response(&[PNG_BASE64, PNG_BASE64])).is_err());
    assert!(image_generation_result(image_response(&[""])).is_err());
    assert!(image_generation_result(image_response(&["not-base64"])).is_err());
    assert!(image_generation_result(image_response(&["aGVsbG8="])).is_err());
    assert_eq!(
        image_generation_result(image_response(&[PNG_BASE64])).expect("valid PNG result"),
        PNG_BASE64
    );
}

#[test]
fn maps_image_to_non_streaming_responses_object_without_fake_usage() {
    let request = parsed_image_request(Some(json!({"type": "image_generation"})));
    let result = image_generation_result(image_response(&[PNG_BASE64])).expect("valid PNG result");
    let response = image_generation_response(
        "resp_raw_1",
        "ig_raw_2",
        "gpt-5.6-sol",
        123,
        &request,
        &result,
    );
    let output: ResponseItem = serde_json::from_value(response["output"][0].clone())
        .expect("deserialize image generation output item");

    assert_eq!(
        output,
        ResponseItem::ImageGenerationCall {
            id: Some(ResponseItemId::from_server("ig_raw_2".to_string())),
            status: "completed".to_string(),
            revised_prompt: None,
            result: PNG_BASE64.to_string(),
            internal_chat_message_metadata_passthrough: None,
        }
    );
    assert_eq!(response["status"], "completed");
    assert_eq!(response["usage"], Value::Null);
    assert_eq!(response["output"][0]["revised_prompt"], Value::Null);
    assert_eq!(response["tool_choice"], json!({"type": "image_generation"}));
    assert!(
        STANDARD
            .decode(
                response["output"][0]["result"]
                    .as_str()
                    .expect("inline image result")
            )
            .is_ok()
    );
}
