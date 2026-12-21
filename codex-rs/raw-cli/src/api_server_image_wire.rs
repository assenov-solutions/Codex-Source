use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_api::ImageBackground;
use codex_api::ImageEditRequest;
use codex_api::ImageGenerationRequest;
use codex_api::ImageQuality;
use codex_api::ImageResponse;
use codex_api::ImageUrl;
use http::HeaderMap;
use http::StatusCode;
use http::header::CONTENT_TYPE;
use serde::Deserialize;
use serde_json::Map;
use serde_json::Value;

use crate::api_server_audio::extract_multipart_boundary;
use crate::api_server_audio::find_subslice;
use crate::api_server_audio::is_generic_or_host_chat_model;
use crate::api_server_audio::parse_part_headers;
use crate::api_server_audio::read_utf8_field;
use crate::api_server_audio::unsupported_media_type_error;
use crate::api_server_wire::ApiError;

pub(crate) const DEFAULT_IMAGE_MODEL: &str = "gpt-image-2";
pub(crate) const MAX_IMAGES_PER_REQUEST: u64 = 4;
pub(crate) const MAX_EDIT_IMAGES: usize = 4;
pub(crate) const MAX_SINGLE_IMAGE_BYTES: usize = 15 * 1024 * 1024;
pub(crate) const MAX_TOTAL_EDIT_IMAGE_BYTES: usize = 24 * 1024 * 1024;
pub(crate) const MAX_IMAGE_PROMPT_BYTES: usize = 32 * 1024;

type WireResult<T> = Result<T, ApiError>;

#[derive(Deserialize)]
struct ImageGenerationDto {
    prompt: Option<String>,
    model: Option<String>,
    n: Option<u64>,
    quality: Option<ImageQuality>,
    size: Option<String>,
    background: Option<ImageBackground>,
    response_format: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

#[derive(Deserialize)]
struct ImageEditJsonDto {
    prompt: Option<String>,
    images: Option<Vec<Value>>,
    image: Option<Value>,
    model: Option<String>,
    n: Option<u64>,
    quality: Option<ImageQuality>,
    size: Option<String>,
    background: Option<ImageBackground>,
    response_format: Option<String>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

pub(crate) fn resolve_effective_image_model(raw_model: Option<&str>) -> WireResult<String> {
    let Some(raw) = raw_model else {
        return Ok(DEFAULT_IMAGE_MODEL.to_string());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid("model", "'model' must not be empty."));
    }
    if trimmed.to_ascii_lowercase().starts_with("gpt-image") {
        return Ok(trimmed.to_string());
    }
    if is_generic_or_host_chat_model(trimmed) {
        return Ok(DEFAULT_IMAGE_MODEL.to_string());
    }
    Ok(trimmed.to_string())
}

pub(crate) fn inspect_image_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

pub(crate) fn canonicalize_image_bytes(
    bytes: &[u8],
    total_decoded_bytes: &mut usize,
    param: &str,
) -> WireResult<ImageUrl> {
    if bytes.is_empty() {
        return Err(invalid(param, "Image payload cannot be empty."));
    }
    if bytes.len() > MAX_SINGLE_IMAGE_BYTES {
        return Err(image_too_large_error(
            param,
            format!(
                "Each input image must be at most {MAX_SINGLE_IMAGE_BYTES} bytes ({} bytes supplied).",
                bytes.len()
            ),
        ));
    }
    let next_total = total_decoded_bytes.saturating_add(bytes.len());
    if next_total > MAX_TOTAL_EDIT_IMAGE_BYTES {
        return Err(image_too_large_error(
            param,
            format!("Combined input images exceed the {MAX_TOTAL_EDIT_IMAGE_BYTES}-byte limit."),
        ));
    }
    let Some(mime) = inspect_image_magic(bytes) else {
        return Err(invalid(
            param,
            "Unsupported or invalid image signature; supported formats are PNG, JPEG and WebP.",
        ));
    };
    *total_decoded_bytes = next_total;
    Ok(ImageUrl {
        image_url: format!("data:{mime};base64,{}", STANDARD.encode(bytes)),
    })
}

pub(crate) fn canonicalize_image_data_url(
    raw: &str,
    total_decoded_bytes: &mut usize,
    param: &str,
) -> WireResult<ImageUrl> {
    let trimmed = raw.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Err(invalid(
            param,
            "External HTTP(S) image URLs are not accepted for image editing; supply a base64 data:image/(png|jpeg|webp);base64,... URL.",
        ));
    }
    let Some(rest) = trimmed.strip_prefix("data:") else {
        return Err(invalid(
            param,
            "Image input must be a base64 data:image/(png|jpeg|webp);base64,... URL.",
        ));
    };
    let Some((_meta, b64)) = rest.split_once(";base64,") else {
        return Err(invalid(
            param,
            "Image input must be a base64 data:image/(png|jpeg|webp);base64,... URL.",
        ));
    };
    let max_b64_len = (MAX_SINGLE_IMAGE_BYTES / 3 + 2) * 4 + 64;
    if b64.is_empty() || b64.len() > max_b64_len {
        if b64.len() > max_b64_len {
            return Err(image_too_large_error(
                param,
                format!("Each input image must be at most {MAX_SINGLE_IMAGE_BYTES} decoded bytes."),
            ));
        }
        return Err(invalid(param, "Image data URL payload cannot be empty."));
    }
    let cleaned_b64: String = b64.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let decoded = STANDARD
        .decode(cleaned_b64)
        .map_err(|_| invalid(param, "Image data URL contains invalid base64."))?;
    canonicalize_image_bytes(&decoded, total_decoded_bytes, param)
}

pub(crate) fn parse_image_generation_request(value: Value) -> WireResult<ImageGenerationRequest> {
    let dto: ImageGenerationDto = serde_json::from_value(value)
        .map_err(|error| ApiError::invalid(format!("Invalid request body: {error}"), None))?;
    reject_extra(&dto.extra)?;

    let prompt = validate_prompt(dto.prompt)?;
    let model = resolve_effective_image_model(dto.model.as_deref())?;
    validate_common_options(dto.size.as_deref(), dto.n, dto.response_format.as_deref())?;

    Ok(ImageGenerationRequest {
        prompt,
        background: Some(dto.background.unwrap_or(ImageBackground::Auto)),
        model,
        n: dto.n,
        quality: Some(dto.quality.unwrap_or(ImageQuality::Auto)),
        size: Some(dto.size.unwrap_or_else(|| "auto".to_string())),
    })
}

pub(crate) fn parse_image_edit_http_request(
    headers: &HeaderMap,
    body: &[u8],
) -> WireResult<ImageEditRequest> {
    let raw_ct = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            unsupported_media_type_error("Use multipart/form-data or application/json.")
        })?;
    let media_type = raw_ct.split(';').next().unwrap_or_default().trim();

    if media_type.eq_ignore_ascii_case("application/json") {
        let value: Value = serde_json::from_slice(body)
            .map_err(|error| ApiError::invalid(format!("Invalid JSON body: {error}"), None))?;
        parse_image_edit_json_request(value)
    } else if media_type.eq_ignore_ascii_case("multipart/form-data") {
        let boundary = extract_multipart_boundary(raw_ct)
            .ok_or_else(|| ApiError::invalid("Missing multipart/form-data boundary.", None))?;
        parse_image_edit_multipart(body, &boundary)
    } else {
        Err(unsupported_media_type_error(
            "Use multipart/form-data or application/json.",
        ))
    }
}

pub(crate) fn parse_image_edit_json_request(value: Value) -> WireResult<ImageEditRequest> {
    let dto: ImageEditJsonDto = serde_json::from_value(value)
        .map_err(|error| ApiError::invalid(format!("Invalid request body: {error}"), None))?;
    reject_extra(&dto.extra)?;

    if dto.images.is_some() && dto.image.is_some() {
        return Err(invalid(
            "images",
            "Specify either 'images' or 'image', not both.",
        ));
    }

    let raw_items: Vec<(Value, &'static str)> = if let Some(list) = dto.images {
        list.into_iter().map(|v| (v, "images")).collect()
    } else if let Some(single_or_arr) = dto.image {
        match single_or_arr {
            Value::Array(arr) => arr.into_iter().map(|v| (v, "image")).collect(),
            other => vec![(other, "image")],
        }
    } else {
        return Err(invalid("images", "At least one input image is required."));
    };

    if raw_items.is_empty() || raw_items.len() > MAX_EDIT_IMAGES {
        return Err(invalid(
            "images",
            format!("Between 1 and {MAX_EDIT_IMAGES} input images are supported."),
        ));
    }

    let mut total_bytes = 0usize;
    let mut images = Vec::with_capacity(raw_items.len());
    for (item, param) in raw_items {
        let url_str = match item {
            Value::String(s) => s,
            Value::Object(mut map) => {
                let Some(Value::String(u)) = map.remove("image_url") else {
                    return Err(invalid(
                        param,
                        "Each image object requires an 'image_url' string.",
                    ));
                };
                if let Some((extra_key, _)) = map.iter().find(|(_, v)| !v.is_null()) {
                    return Err(ApiError {
                        code: Some("unsupported_parameter".to_string()),
                        ..invalid(extra_key, format!("Unsupported parameter: '{extra_key}'."))
                    });
                }
                u
            }
            _ => {
                return Err(invalid(
                    param,
                    "Each image entry must be a data-URL string or {\"image_url\": \"data:...\"} object.",
                ));
            }
        };
        images.push(canonicalize_image_data_url(
            &url_str,
            &mut total_bytes,
            param,
        )?);
    }

    let prompt = validate_prompt(dto.prompt)?;
    let model = resolve_effective_image_model(dto.model.as_deref())?;
    validate_common_options(dto.size.as_deref(), dto.n, dto.response_format.as_deref())?;

    Ok(ImageEditRequest {
        images,
        prompt,
        background: Some(dto.background.unwrap_or(ImageBackground::Auto)),
        model,
        n: dto.n,
        quality: Some(dto.quality.unwrap_or(ImageQuality::Auto)),
        size: Some(dto.size.unwrap_or_else(|| "auto".to_string())),
    })
}

fn parse_image_edit_multipart(body: &[u8], boundary: &str) -> WireResult<ImageEditRequest> {
    let delimiter = format!("--{boundary}");
    let delim_bytes = delimiter.as_bytes();
    let Some(first_pos) = find_subslice(body, delim_bytes) else {
        return Err(ApiError::invalid(
            "Malformed multipart image-edit upload.",
            None,
        ));
    };
    let mut cursor = first_pos + delim_bytes.len();

    let mut images = Vec::new();
    let mut total_bytes = 0usize;
    let mut prompt: Option<String> = None;
    let mut model: Option<String> = None;
    let mut n: Option<u64> = None;
    let mut quality: Option<ImageQuality> = None;
    let mut size: Option<String> = None;
    let mut background: Option<ImageBackground> = None;
    let mut response_format: Option<String> = None;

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

        let (part_end_rel, next_cursor_rel) =
            find_next_multipart_boundary(&body[part_start..], delim_bytes)
                .ok_or_else(|| ApiError::invalid("Unclosed multipart boundary.", None))?;
        let part_data = &body[part_start..part_start + part_end_rel];
        cursor = part_start + next_cursor_rel;

        let (field_name, _disp_filename, _ct) = parse_part_headers(headers_str)?;
        match field_name.as_str() {
            "image" | "image[]" | "images" | "images[]" => {
                if images.len() >= MAX_EDIT_IMAGES {
                    return Err(invalid(
                        "image",
                        format!("Between 1 and {MAX_EDIT_IMAGES} input images are supported."),
                    ));
                }
                images.push(canonicalize_image_bytes(
                    part_data,
                    &mut total_bytes,
                    "image",
                )?);
            }
            "prompt" => {
                prompt = Some(read_utf8_field(
                    part_data,
                    MAX_IMAGE_PROMPT_BYTES,
                    "prompt",
                )?);
            }
            "model" => {
                model = Some(read_utf8_field(part_data, 256, "model")?);
            }
            "n" => {
                let raw = read_utf8_field(part_data, 16, "n")?;
                if !raw.is_empty() {
                    let parsed = raw
                        .parse::<u64>()
                        .map_err(|_| invalid("n", "'n' must be an integer."))?;
                    n = Some(parsed);
                }
            }
            "quality" => {
                let raw = read_utf8_field(part_data, 32, "quality")?;
                if !raw.is_empty() {
                    quality = Some(parse_image_quality(&raw)?);
                }
            }
            "size" => {
                size = Some(read_utf8_field(part_data, 64, "size")?);
            }
            "background" => {
                let raw = read_utf8_field(part_data, 32, "background")?;
                if !raw.is_empty() {
                    background = Some(parse_image_background(&raw)?);
                }
            }
            "response_format" => {
                let raw = read_utf8_field(part_data, 32, "response_format")?;
                if !raw.is_empty() {
                    response_format = Some(raw);
                }
            }
            other => {
                return Err(ApiError {
                    code: Some("unsupported_parameter".to_string()),
                    ..invalid(other, format!("Unsupported parameter: '{other}'."))
                });
            }
        }
    }

    if images.is_empty() {
        return Err(invalid("image", "At least one input image is required."));
    }
    let prompt = validate_prompt(prompt)?;
    let model = resolve_effective_image_model(model.as_deref())?;
    validate_common_options(size.as_deref(), n, response_format.as_deref())?;

    Ok(ImageEditRequest {
        images,
        prompt,
        background: Some(background.unwrap_or(ImageBackground::Auto)),
        model,
        n,
        quality: Some(quality.unwrap_or(ImageQuality::Auto)),
        size: Some(size.unwrap_or_else(|| "auto".to_string())),
    })
}

fn validate_prompt(prompt: Option<String>) -> WireResult<String> {
    let prompt = prompt
        .filter(|p| !p.trim().is_empty())
        .ok_or_else(|| invalid("prompt", "'prompt' must be a non-empty string."))?;
    if prompt.len() > MAX_IMAGE_PROMPT_BYTES {
        return Err(invalid(
            "prompt",
            format!("'prompt' exceeds the {MAX_IMAGE_PROMPT_BYTES}-byte limit."),
        ));
    }
    Ok(prompt)
}

fn validate_common_options(
    size: Option<&str>,
    n: Option<u64>,
    response_format: Option<&str>,
) -> WireResult<()> {
    if size.is_some_and(|s| s.trim().is_empty()) {
        return Err(invalid("size", "'size' must not be empty."));
    }
    if n.is_some_and(|count| !(1..=MAX_IMAGES_PER_REQUEST).contains(&count)) {
        return Err(invalid(
            "n",
            format!("'n' must be between 1 and {MAX_IMAGES_PER_REQUEST}."),
        ));
    }
    if response_format.is_some_and(|fmt| fmt != "b64_json") {
        return Err(invalid(
            "response_format",
            "Only 'b64_json' response format is supported.",
        ));
    }
    Ok(())
}

pub(crate) fn parse_image_quality(raw: &str) -> WireResult<ImageQuality> {
    match raw.to_ascii_lowercase().as_str() {
        "low" => Ok(ImageQuality::Low),
        "medium" => Ok(ImageQuality::Medium),
        "high" => Ok(ImageQuality::High),
        "auto" => Ok(ImageQuality::Auto),
        _ => Err(invalid(
            "quality",
            "'quality' must be 'low', 'medium', 'high', or 'auto'.",
        )),
    }
}

pub(crate) fn parse_image_background(raw: &str) -> WireResult<ImageBackground> {
    match raw.to_ascii_lowercase().as_str() {
        "transparent" => Ok(ImageBackground::Transparent),
        "opaque" => Ok(ImageBackground::Opaque),
        "auto" => Ok(ImageBackground::Auto),
        _ => Err(invalid(
            "background",
            "'background' must be 'transparent', 'opaque', or 'auto'.",
        )),
    }
}

pub(crate) fn image_generation_response(response: ImageResponse) -> Value {
    let mut object = Map::new();
    object.insert("created".to_string(), Value::from(response.created));
    object.insert(
        "data".to_string(),
        Value::Array(
            response
                .data
                .into_iter()
                .map(|image| {
                    Value::Object(Map::from_iter([(
                        "b64_json".to_string(),
                        Value::String(image.b64_json),
                    )]))
                })
                .collect(),
        ),
    );
    if let Some(background) = response.background {
        object.insert(
            "background".to_string(),
            serde_json::to_value(background)
                .unwrap_or_else(|error| panic!("image background should serialize: {error}")),
        );
    }
    if let Some(quality) = response.quality {
        object.insert(
            "quality".to_string(),
            serde_json::to_value(quality)
                .unwrap_or_else(|error| panic!("image quality should serialize: {error}")),
        );
    }
    if let Some(size) = response.size {
        object.insert("size".to_string(), Value::String(size));
    }
    Value::Object(object)
}

fn reject_extra(extra: &Map<String, Value>) -> WireResult<()> {
    if let Some((field, _)) = extra.iter().find(|(_, value)| !value.is_null()) {
        return Err(ApiError {
            code: Some("unsupported_parameter".to_string()),
            ..invalid(field, format!("Unsupported parameter: '{field}'."))
        });
    }
    Ok(())
}

fn image_too_large_error(param: &str, message: String) -> ApiError {
    ApiError {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        message,
        error_type: "invalid_request_error",
        param: Some(param.to_string()),
        code: Some("image_too_large".to_string()),
    }
}

fn find_next_multipart_boundary(haystack: &[u8], delim_bytes: &[u8]) -> Option<(usize, usize)> {
    let mut search_from = 0usize;
    while search_from <= haystack.len() {
        let rel = find_subslice(&haystack[search_from..], delim_bytes)?;
        let delim_pos = search_from + rel;
        let line_prefix_len = if delim_pos >= 2 && &haystack[delim_pos - 2..delim_pos] == b"\r\n" {
            Some(2usize)
        } else if delim_pos >= 1 && haystack[delim_pos - 1] == b'\n' {
            Some(1usize)
        } else {
            None
        };

        let after_delim = delim_pos + delim_bytes.len();
        let valid_suffix = haystack.get(after_delim..after_delim + 2) == Some(b"\r\n")
            || haystack.get(after_delim..after_delim + 1) == Some(b"\n")
            || (haystack.get(after_delim..after_delim + 2) == Some(b"--")
                && matches!(haystack.get(after_delim + 2), None | Some(b'\r' | b'\n')));

        if let Some(prefix_len) = line_prefix_len
            && valid_suffix
        {
            return Some((delim_pos - prefix_len, after_delim));
        }

        search_from = delim_pos + 1;
    }
    None
}

fn invalid(param: &str, message: impl Into<String>) -> ApiError {
    ApiError::invalid(message, Some(param))
}

#[cfg(test)]
#[path = "api_server_image_wire_tests.rs"]
mod tests;
