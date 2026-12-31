// SPDX-License-Identifier: MPL-2.0
//! MCP image content blocks for image tools and for `call_tool` of those tools.
//!
//! An image tool's JSON result carries the image as base64. The MCP wire answer is an image
//! content block plus a short text caption, not that JSON. `call_tool` names the target in
//! `arguments.name`; the invoked tool name `call_tool` is not itself an image tool.

use serde_json::{Value, json};

use crate::schema::{MethodLifecycle, method, method_by_tool, method_lifecycle};

/// What the image proxy should put on the MCP wire.
#[derive(Debug, Clone, PartialEq)]
pub enum ImageContent {
    /// An image content block, then a text caption. `data` is base64 of a PNG or a JPEG.
    Blocks(Vec<Value>),
    /// Not an image tool. The caller sends the JSON result as text.
    NotImage,
    /// The name is unknown or retired, or the field is not the image it claims to be. Do not present the result as an image.
    Refused {
        /// Lowercase reason code (`unknown_method`, `retired_method`, or `bad_image`).
        code: &'static str,
        /// What the client should change.
        message: String,
    },
}

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const JPEG_SIGNATURE: &[u8] = b"\xff\xd8\xff";

/// The PNG field of an image tool, addressed by its MCP tool name.
#[must_use]
pub fn png_key_of_tool(tool: &str) -> Option<&'static str> {
    match tool {
        "screenshot" | "capture_sequence" | "contact_sheet" => Some("png_base64"),
        "compare_images" => Some("diff_png_base64"),
        _ => None,
    }
}

/// The base64 image of an image tool's result and its MIME type: `jpeg_base64` (`image/jpeg`)
/// when the call asked for `format: "jpeg"` (ADR-16282), else the tool's PNG key (`image/png`).
#[must_use]
pub fn image_of_result<'a>(tool: &str, result: &'a Value) -> Option<(&'a str, &'static str)> {
    let png_key = png_key_of_tool(tool)?;
    if let Some(b64) = result.get("jpeg_base64").and_then(Value::as_str) {
        return Some((b64, "image/jpeg"));
    }
    result
        .get(png_key)
        .and_then(Value::as_str)
        .map(|b64| (b64, "image/png"))
}

/// `Screenshot: WxH`, plus the format when it is not PNG and the captured size when `max_width`
/// downscaled it.
#[must_use]
pub fn screenshot_caption(result: &Value, width: u64, height: u64) -> String {
    let mut caption = format!("Screenshot: {width}x{height}");
    if result.get("jpeg_base64").is_some() {
        caption.push_str(" JPEG");
    }
    if let Some([w, h]) = result
        .get("scaled_from")
        .and_then(Value::as_array)
        .and_then(|pair| <&[Value; 2]>::try_from(pair.as_slice()).ok())
    {
        caption.push_str(&format!(
            " (scaled from {}x{})",
            w.as_u64().unwrap_or(0),
            h.as_u64().unwrap_or(0)
        ));
    }
    caption
}

/// MCP content for `tool` given its arguments and JSON result.
///
/// `call_tool` resolves the target through `arguments.name`. A retired name is refused even
/// when the JSON contains an image field. An unknown `call_tool` target that carries an image field
/// is refused rather than turned into an image block. Any other non-image tool, including an
/// editor host tool whose result is ordinary JSON, is [`ImageContent::NotImage`].
#[must_use]
pub fn image_content_blocks(tool: &str, arguments: Option<&Value>, result: &Value) -> ImageContent {
    let (target, via_call_tool) = if tool == "call_tool" {
        let name = arguments
            .and_then(|value| value.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if name.is_empty() {
            return ImageContent::Refused {
                code: "unknown_method",
                message: "call_tool requires arguments.name".to_string(),
            };
        }
        (name, true)
    } else {
        (tool, false)
    };

    let image_tool = image_tool_name(target);
    let key = png_key_of_tool(image_tool);
    let carries_image = ["png_base64", "diff_png_base64", "jpeg_base64"]
        .iter()
        .any(|field| result.get(field).is_some());
    if is_deprecated(target) && (key.is_some() || carries_image) {
        return ImageContent::Refused {
            code: "retired_method",
            message: format!("{target} is deprecated; call a current method"),
        };
    }
    if via_call_tool && key.is_none() && carries_image && !known_call_target(target) {
        return ImageContent::Refused {
            code: "unknown_method",
            message: format!("no method or tool named {target}"),
        };
    }
    let Some((data, mime)) = image_of_result(image_tool, result) else {
        return ImageContent::NotImage;
    };
    let signature = if mime == "image/jpeg" {
        JPEG_SIGNATURE
    } else {
        PNG_SIGNATURE
    };
    match crate::image::base64_decode(data) {
        Ok(bytes) if bytes.starts_with(signature) => ImageContent::Blocks(vec![
            json!({
                "type": "image",
                "data": data,
                "mimeType": mime,
            }),
            json!({
                "type": "text",
                "text": caption(image_tool, result),
            }),
        ]),
        _ => ImageContent::Refused {
            code: "bad_image",
            message: format!("the image field is not base64 {mime}"),
        },
    }
}

fn image_tool_name(name: &str) -> &str {
    if png_key_of_tool(name).is_some() {
        return name;
    }
    if let Some(found) = method_by_tool(name).or_else(|| method(name))
        && png_key_of_tool(found.tool).is_some()
    {
        return found.tool;
    }
    name
}

fn is_deprecated(name: &str) -> bool {
    if method_lifecycle(name) == Some(MethodLifecycle::Deprecated) {
        return true;
    }
    method_by_tool(name)
        .or_else(|| method(name))
        .is_some_and(|found| method_lifecycle(found.name) == Some(MethodLifecycle::Deprecated))
}

fn known_call_target(name: &str) -> bool {
    png_key_of_tool(name).is_some()
        || method(name).is_some()
        || method_by_tool(name).is_some()
        || crate::schema::RELEASE_HOST_METHODS
            .iter()
            .any(|found| found.name == name || found.tool == name)
}

fn caption(tool: &str, result: &Value) -> String {
    let width = result.get("width").and_then(Value::as_u64).unwrap_or(0);
    let height = result.get("height").and_then(Value::as_u64).unwrap_or(0);
    match tool {
        "screenshot" => screenshot_caption(result, width, height),
        "capture_sequence" => {
            let frames = result.get("frames").and_then(Value::as_u64).unwrap_or(0);
            format!("Sequence strip: {frames} frames, {width}x{height}")
        }
        "contact_sheet" => {
            let angles = result.get("angles").and_then(Value::as_u64).unwrap_or(0);
            format!("Contact sheet: {angles} views, {width}x{height}")
        }
        "compare_images" => {
            let ssim = result.get("ssim").and_then(Value::as_f64).unwrap_or(1.0);
            let diff = result
                .get("max_channel_diff")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!("SSIM {ssim}, max channel diff {diff} (difference image; {width}x{height})")
        }
        other => other.to_string(),
    }
}
