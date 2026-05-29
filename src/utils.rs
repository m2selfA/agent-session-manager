use std::io;
use std::path::Path;

use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

pub const TITLE_MAX_CHARS: usize = 80;

pub fn parse_timestamp_to_ms(value: &Value) -> Option<i64> {
    if let Some(n) = value.as_i64() {
        return Some(if n > 1_000_000_000_000 { n } else { n * 1000 });
    }
    if let Some(n) = value.as_f64() {
        let n = n as i64;
        return Some(if n > 1_000_000_000_000 { n } else { n * 1000 });
    }
    let raw = value.as_str()?;
    OffsetDateTime::parse(raw, &Rfc3339)
        .ok()
        .map(|dt| dt.unix_timestamp_nanos() / 1_000_000)
        .and_then(|ms| i64::try_from(ms).ok())
}

pub fn extract_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.to_string(),
        Value::Array(items) => items
            .iter()
            .filter_map(extract_text_from_item)
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(map) => map
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| attachment_marker(content))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

fn extract_text_from_item(item: &Value) -> Option<String> {
    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");

    if item_type == "tool_use" {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        return Some(format!("[Tool: {name}]"));
    }

    if item_type == "tool_result" {
        if let Some(content) = item.get("content") {
            let text = extract_text(content);
            if !text.is_empty() {
                return Some(text);
            }
        }
        return None;
    }

    if let Some(text) = item.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    if let Some(text) = item.get("input_text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    if let Some(text) = item.get("output_text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    if let Some(content) = item.get("content") {
        let text = extract_text(content);
        if !text.is_empty() {
            return Some(text);
        }
    }

    attachment_marker(item)
}

fn attachment_marker(item: &Value) -> Option<String> {
    let map = item.as_object()?;
    let item_type = map.get("type").and_then(Value::as_str).unwrap_or("");
    let kind = if type_contains(item_type, "image")
        || map.contains_key("inlineData")
        || map.contains_key("inline_data")
    {
        "image"
    } else if type_contains(item_type, "file")
        || type_contains(item_type, "document")
        || map.contains_key("fileData")
        || map.contains_key("file_data")
        || map.contains_key("file_id")
        || map.contains_key("fileId")
    {
        "file"
    } else if type_contains(item_type, "attachment")
        || type_contains(item_type, "media")
        || map.contains_key("mimeType")
        || map.contains_key("mime_type")
        || map.contains_key("mediaType")
        || map.contains_key("media_type")
        || map.contains_key("source")
        || map.contains_key("uri")
    {
        "unknown"
    } else {
        return None;
    };
    Some(format!("[attachment:{kind}]"))
}

fn type_contains(value: &str, needle: &str) -> bool {
    value.to_ascii_lowercase().contains(needle)
}

pub fn truncate_summary(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }

    let mut result = trimmed.chars().take(max_chars).collect::<String>();
    result.push_str("...");
    result
}

pub fn path_basename(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.trim_end_matches(['/', '\\']);
    let last = normalized
        .split(['/', '\\'])
        .next_back()
        .filter(|segment| !segment.is_empty())?;
    Some(last.to_string())
}

pub fn write_json_pretty(path: &Path, value: &serde_json::Value) -> io::Result<()> {
    let data = serde_json::to_string_pretty(value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    std::fs::write(path, data)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parse_timestamp_to_ms_supports_integers_and_rfc3339() {
        assert_eq!(
            parse_timestamp_to_ms(&json!(1_771_061_953_033_i64)),
            Some(1_771_061_953_033)
        );
        assert_eq!(
            parse_timestamp_to_ms(&json!(1_771_061_953_i64)),
            Some(1_771_061_953_000)
        );
        assert_eq!(
            parse_timestamp_to_ms(&json!("1970-01-01T00:00:01Z")),
            Some(1000)
        );
    }

    #[test]
    fn extract_text_preserves_tool_and_attachment_markers() {
        let content = json!([
            {"type": "text", "text": "hello"},
            {"type": "tool_use", "name": "search"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "..."}}
        ]);

        assert_eq!(
            extract_text(&content),
            "hello\n[Tool: search]\n[attachment:image]"
        );
    }

    #[test]
    fn extract_text_marks_gemini_file_and_inline_data_parts() {
        assert_eq!(
            extract_text(
                &json!({"fileData": {"mimeType": "application/pdf", "fileUri": "file://a"}})
            ),
            "[attachment:file]"
        );
        assert_eq!(
            extract_text(&json!({"inlineData": {"mimeType": "image/png", "data": "..."}})),
            "[attachment:image]"
        );
    }
}
