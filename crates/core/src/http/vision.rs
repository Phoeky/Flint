use super::{ByokError, ChatMessage, ChatRequest, MessageRole, ProviderFormat, Value, json};
use flint_storage::TurnImage;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn invalid() -> ByokError {
    ByokError::InvalidField("image attachment".into())
}

// Independently padded RFC 4648 chunks. Limit the encoded length before allocating.
pub fn decode_image_chunk(text: &str) -> Result<Vec<u8>, ByokError> {
    if text.is_empty() || text.len() > 256 * 1024 || !text.len().is_multiple_of(4) {
        return Err(invalid());
    }
    let padding = text.len() - text.trim_end_matches('=').len();
    if padding > 2 {
        return Err(invalid());
    }
    let mut output = Vec::with_capacity(text.len() / 4 * 3 - padding);
    let mut bits = 0u32;
    let mut count = 0;
    for c in text.bytes().take(text.len() - padding) {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err(invalid()),
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            output.push((bits >> count) as u8);
        }
    }
    if bits & ((1 << count) - 1) != 0 {
        return Err(invalid());
    }
    Ok(output)
}

fn encoded(image: &TurnImage, url: bool) -> Value {
    let mut text = String::with_capacity(image.bytes().len().div_ceil(3) * 4 + 32);
    if url {
        text.push_str("data:");
        text.push_str(image.mime_type());
        text.push_str(";base64,");
    }
    for chunk in image.bytes().chunks(3) {
        let n = u32::from_be_bytes([
            0,
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ]);
        for i in 0..4 {
            let c = if i > chunk.len() {
                b'='
            } else {
                ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]
            };
            text.push(char::from(c));
        }
    }
    Value::String(text)
}

impl ChatMessage {
    pub fn attach_images(&mut self, images: &[TurnImage]) -> Result<(), ByokError> {
        if self.role != MessageRole::User || images.len() > TurnImage::MAX_COUNT {
            return Err(invalid());
        }
        self.images = images.to_vec();
        Ok(())
    }
}

// Attach only to the current question, before adding tool transcripts. Previous
// turns, background summaries and child assignments never inherit image bytes.
pub(super) fn apply(request: &ChatRequest, payload: &mut Value) -> Result<(), ByokError> {
    let Some((last, history)) = request.messages.split_last() else {
        return Ok(());
    };
    if history.iter().any(|m| !m.images.is_empty()) {
        return Err(invalid());
    }
    if last.images.is_empty() {
        return Ok(());
    }
    if last.role != MessageRole::User {
        return Err(invalid());
    }
    use ProviderFormat::*;
    let (key, field, text) = match request.format {
        OpenAiCompatible | Anthropic => (
            "messages",
            "content",
            json!({"type":"text","text":last.content}),
        ),
        OpenAiResponses => (
            "input",
            "content",
            json!({"type":"input_text","text":last.content}),
        ),
        Gemini => ("contents", "parts", json!({"text":last.content})),
    };
    let message = payload[key]
        .as_array_mut()
        .and_then(|values| values.last_mut())
        .ok_or_else(invalid)?;
    let mut parts = vec![text];
    for image in &last.images {
        let mime = image.mime_type();
        // Move the encoded string directly into the body without JSON cloning.
        let mut part = match request.format {
            OpenAiCompatible => json!({"type":"image_url","image_url":{}}),
            OpenAiResponses => json!({"type":"input_image"}),
            Anthropic => json!({"type":"image","source":{"type":"base64","media_type":mime}}),
            Gemini => json!({"inlineData":{"mimeType":mime}}),
        };
        match request.format {
            OpenAiCompatible => part["image_url"]["url"] = encoded(image, true),
            OpenAiResponses => part["image_url"] = encoded(image, true),
            Anthropic => part["source"]["data"] = encoded(image, false),
            Gemini => part["inlineData"]["data"] = encoded(image, false),
        }
        parts.push(part);
    }
    message[field] = Value::Array(parts);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ApiKey, ToolConversation};

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR42mNgYGAAAAAEAAHI6uv5AAAAAElFTkSuQmCC";
    const WEBP: &str = "UklGRiQAAABXRUJQVlA4IBgAAAAwAQCdASoBAAEAAUAmJaQAA3AA/v02aAA=";
    const JPEG: &str = "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0aHBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/2wBDAQkJCQwLDBgNDRgyIRwhMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjIyMjL/wAARCAABAAEDASIAAhEBAxEB/8QAFQABAQAAAAAAAAAAAAAAAAAAAAj/xAAUEAEAAAAAAAAAAAAAAAAAAAAA/8QAFAEBAAAAAAAAAAAAAAAAAAAAAP/EABQRAQAAAAAAAAAAAAAAAAAAAAD/2gAMAwEAAhEDEQA/AJ/AB//Z";

    #[test]
    fn vision_preserves_media_and_role_for_all_protocols() -> Result<(), Box<dyn std::error::Error>>
    {
        use ProviderFormat::*;
        let mut question = ChatMessage::new(MessageRole::User, "看图");
        let mut images = Vec::new();
        for (mime, data) in [
            ("image/png", PNG),
            ("image/jpeg", JPEG),
            ("image/webp", WEBP),
        ] {
            let bytes = decode_image_chunk(data)?;
            assert!(TurnImage::new(mime, bytes[..16].to_vec()).is_err());
            let image = TurnImage::new(mime, bytes)?;
            assert_eq!(encoded(&image, false), data);
            assert!(!format!("{image:?}").contains(data));
            images.push(image);
        }
        assert!(question.attach_images(&vec![images[0].clone(); 5]).is_err());
        assert!(
            ChatMessage::new(MessageRole::Assistant, "a")
                .attach_images(&images)
                .is_err()
        );
        question.attach_images(&images)?;
        let mut chat = ChatRequest {
            format: OpenAiCompatible,
            endpoint: "https://example.invalid/v1".into(),
            api_key: ApiKey::new(""),
            request_id: "fixture".into(),
            provider: "p".into(),
            model: "m".into(),
            role: flint_protocol::ModelRole::Executor,
            system: Some("补充\n\n规则".into()),
            messages: vec![ChatMessage::new(MessageRole::User, "old"), question],
            reasoning_effort: None,
            max_tokens: 64,
        };
        let rules = [
            crate::PrefixEntry::new(".flint/rules.md", "补充"),
            crate::PrefixEntry::new("AGENTS.md", "规则"),
        ];
        for format in [OpenAiCompatible, OpenAiResponses, Anthropic, Gemini] {
            chat.format = format;
            let tools = ToolConversation::new(format);
            let step = chat.prepare_with_rules(&tools, &rules, false)?;
            let payload: Value = serde_json::from_slice(&step.body)?;
            let url = format!("data:image/png;base64,{PNG}");
            match format {
                OpenAiCompatible => {
                    assert_eq!(payload["messages"][1]["content"], "old");
                    assert_eq!(
                        payload["messages"][2]["content"][1],
                        json!({"type":"image_url","image_url":{"url":url}})
                    );
                }
                OpenAiResponses => {
                    assert_eq!(payload["input"][1]["content"][0]["type"], "input_text");
                    assert_eq!(
                        payload["input"][1]["content"][1],
                        json!({"type":"input_image","image_url":url})
                    );
                }
                Anthropic => assert_eq!(
                    payload["messages"][1]["content"][2],
                    json!({"type":"image","source":{"type":"base64","media_type":"image/jpeg","data":JPEG}})
                ),
                Gemini => assert_eq!(
                    payload["contents"][1]["parts"][3],
                    json!({"inlineData":{"mimeType":"image/webp","data":WEBP}})
                ),
            }
            let mut plain = chat.clone();
            plain.messages[1].attach_images(&[])?;
            assert_eq!(
                step.prefix,
                plain.prepare_with_rules(&tools, &rules, false)?.prefix
            );
            assert_ne!(
                step.prefix,
                plain
                    .prepare_step(&tools, plain.system.as_deref(), false)?
                    .prefix
            );
        }
        Ok(())
    }

    #[test]
    fn reject_invalid_media_and_noncanonical_or_oversize_chunks() {
        for bad in [
            "",
            "!AAA",
            "AB==",
            "AA=A",
            "AAA",
            "A===",
            &"A".repeat(256 * 1024 + 4),
        ] {
            assert!(decode_image_chunk(bad).is_err());
        }
        assert_eq!(decode_image_chunk("/w==").expect("one"), [255]);
        assert!(TurnImage::new("image/jpeg", decode_image_chunk(PNG).expect("png")).is_err());
        assert!(TurnImage::new("image/png", vec![0; TurnImage::MAX_BYTES + 1]).is_err());
    }
}
