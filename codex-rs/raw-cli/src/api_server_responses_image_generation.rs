use anyhow::Result;
use anyhow::bail;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_api::ImageBackground;
use codex_api::ImageEditRequest;
use codex_api::ImageGenerationRequest;
use codex_api::ImageQuality;
use codex_api::ImageResponse;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use serde_json::Value;
use serde_json::json;

use crate::api_server_image_wire::DEFAULT_IMAGE_MODEL;
use crate::api_server_image_wire::MAX_EDIT_IMAGES;
use crate::api_server_image_wire::canonicalize_image_data_url;
use crate::api_server_image_wire::inspect_image_magic;
use crate::api_server_image_wire::parse_image_background;
use crate::api_server_image_wire::parse_image_quality;
use crate::api_server_wire::ApiError;
use crate::api_server_wire::IMAGE_GENERATION_TOOL_TYPE;
use crate::api_server_wire::ParsedRequest;

pub(crate) const MAX_IMAGE_GENERATION_PROMPT_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ImageGenerationInvocation {
    Generate(ImageGenerationRequest),
    Edit(ImageEditRequest),
}

pub(crate) fn image_generation_invocation(
    request: &ParsedRequest,
) -> Result<Option<ImageGenerationInvocation>, ApiError> {
    let is_image_request = request.tools.as_deref().is_some_and(|tools| {
        tools.len() == 1
            && tools[0].get("type").and_then(Value::as_str) == Some(IMAGE_GENERATION_TOOL_TYPE)
    });
    if !is_image_request {
        return Ok(None);
    }

    if request.stream {
        return Err(invalid(
            "stream",
            "Streaming image generation is not supported by Codex Raw.",
        ));
    }
    if request.instructions.is_some() {
        return Err(invalid(
            "instructions",
            "Image generation does not accept instructions; put the complete prompt in input_text.",
        ));
    }
    if request.reasoning_effort.is_some() {
        return Err(invalid(
            "reasoning",
            "Image generation does not accept reasoning settings.",
        ));
    }
    if request.service_tier.is_some() {
        return Err(invalid(
            "service_tier",
            "Image generation does not accept service_tier.",
        ));
    }
    if !matches!(
        request.tool_choice.as_str(),
        "auto" | IMAGE_GENERATION_TOOL_TYPE
    ) {
        return Err(invalid(
            "tool_choice",
            "Image generation requires tool_choice 'auto', an image_generation object, or an omitted tool_choice.",
        ));
    }

    let [
        ResponseItem::Message {
            id: None,
            role,
            content,
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        },
    ] = request.input.as_slice()
    else {
        return Err(invalid(
            "input",
            "Image generation requires exactly one new user message.",
        ));
    };
    if role != "user" {
        return Err(invalid(
            "input",
            "Image generation requires exactly one user message.",
        ));
    }

    let mut prompt_text: Option<&str> = None;
    let mut images = Vec::new();
    let mut total_image_bytes = 0usize;

    for item in content {
        match item {
            ContentItem::InputText { text } => {
                if prompt_text.is_some() {
                    return Err(invalid(
                        "input",
                        "Image generation requires exactly one input_text content item.",
                    ));
                }
                prompt_text = Some(text.as_str());
            }
            ContentItem::InputImage { image_url, .. } => {
                if images.len() >= MAX_EDIT_IMAGES {
                    return Err(invalid(
                        "input",
                        format!(
                            "Image editing accepts at most {MAX_EDIT_IMAGES} input_image items."
                        ),
                    ));
                }
                images.push(canonicalize_image_data_url(
                    image_url,
                    &mut total_image_bytes,
                    "input",
                )?);
            }
            _ => {
                return Err(invalid(
                    "input",
                    "Image generation accepts only input_text and optional input_image content items.",
                ));
            }
        }
    }

    let Some(text) = prompt_text else {
        return Err(invalid(
            "input",
            "Image generation requires an input_text prompt.",
        ));
    };
    if text.trim().is_empty() {
        return Err(invalid(
            "input",
            "The image-generation prompt must not be empty.",
        ));
    }
    if text.len() > MAX_IMAGE_GENERATION_PROMPT_BYTES {
        return Err(invalid(
            "input",
            format!(
                "The image-generation prompt exceeds the {MAX_IMAGE_GENERATION_PROMPT_BYTES}-byte limit."
            ),
        ));
    }

    let (size, quality, background) =
        parse_image_tool_options(request.tools.as_deref().and_then(|t| t.first()))?;

    if images.is_empty() {
        Ok(Some(ImageGenerationInvocation::Generate(
            ImageGenerationRequest {
                prompt: text.to_string(),
                background: Some(background),
                model: DEFAULT_IMAGE_MODEL.to_string(),
                n: Some(1),
                quality: Some(quality),
                size: Some(size),
            },
        )))
    } else {
        Ok(Some(ImageGenerationInvocation::Edit(ImageEditRequest {
            images,
            prompt: text.to_string(),
            background: Some(background),
            model: DEFAULT_IMAGE_MODEL.to_string(),
            n: Some(1),
            quality: Some(quality),
            size: Some(size),
        })))
    }
}

fn parse_image_tool_options(
    tool: Option<&Value>,
) -> Result<(String, ImageQuality, ImageBackground), ApiError> {
    let mut size = "auto".to_string();
    let mut quality = ImageQuality::Auto;
    let mut background = ImageBackground::Auto;

    let Some(obj) = tool.and_then(Value::as_object) else {
        return Ok((size, quality, background));
    };

    if let Some(raw_size) = obj.get("size")
        && !raw_size.is_null()
    {
        let Some(s) = raw_size.as_str() else {
            return Err(invalid(
                "tools",
                "image_generation 'size' must be a string.",
            ));
        };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(invalid(
                "tools",
                "image_generation 'size' must not be empty.",
            ));
        }
        size = trimmed.to_string();
    }

    if let Some(raw_quality) = obj.get("quality")
        && !raw_quality.is_null()
    {
        let Some(q) = raw_quality.as_str() else {
            return Err(invalid(
                "tools",
                "image_generation 'quality' must be a string.",
            ));
        };
        quality = parse_image_quality(q.trim()).map_err(|mut err| {
            err.param = Some("tools".to_string());
            err
        })?;
    }

    if let Some(raw_bg) = obj.get("background")
        && !raw_bg.is_null()
    {
        let Some(bg) = raw_bg.as_str() else {
            return Err(invalid(
                "tools",
                "image_generation 'background' must be a string.",
            ));
        };
        background = parse_image_background(bg.trim()).map_err(|mut err| {
            err.param = Some("tools".to_string());
            err
        })?;
    }

    Ok((size, quality, background))
}

pub(crate) fn image_generation_result(response: ImageResponse) -> Result<String> {
    let [image] = response.data.as_slice() else {
        bail!(
            "image generation returned {} results; exactly one is required",
            response.data.len()
        );
    };
    if image.b64_json.is_empty() {
        bail!("image generation returned an empty Base64 result");
    }
    let decoded = STANDARD
        .decode(&image.b64_json)
        .map_err(|error| anyhow::anyhow!("image generation returned invalid Base64: {error}"))?;
    if inspect_image_magic(&decoded).is_none() {
        bail!("image generation returned Base64 data that is not a valid PNG, JPEG or WebP image");
    }
    Ok(image.b64_json.clone())
}

pub(crate) fn image_generation_response(
    response_id: &str,
    output_id: &str,
    model: &str,
    created_at: i64,
    request: &ParsedRequest,
    result: &str,
) -> Value {
    json!({
        "id": response_id,
        "object": "response",
        "created_at": created_at,
        "completed_at": created_at,
        "status": "completed",
        "background": false,
        "error": null,
        "incomplete_details": null,
        "instructions": null,
        "max_output_tokens": null,
        "model": model,
        "output": [{
            "id": output_id,
            "type": "image_generation_call",
            "status": "completed",
            "revised_prompt": null,
            "result": result,
        }],
        "parallel_tool_calls": request.parallel_tool_calls,
        "previous_response_id": null,
        "reasoning": {"effort": null, "summary": null},
        "service_tier": null,
        "store": false,
        "temperature": null,
        "text": {"format": {"type": "text"}},
        "tool_choice": {"type": IMAGE_GENERATION_TOOL_TYPE},
        "tools": request.tools.clone().unwrap_or_default(),
        "top_p": null,
        "truncation": "disabled",
        "usage": null,
        "user": null,
        "metadata": {},
    })
}

fn invalid(param: &str, message: impl Into<String>) -> ApiError {
    ApiError::invalid(message, Some(param))
}

#[cfg(test)]
#[path = "api_server_responses_image_generation_tests.rs"]
mod tests;
