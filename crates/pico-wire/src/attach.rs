//! Multimodal attachment types and per-provider content serialization.
//!
//! The override path is [`crate::openai::ChatRequest::user_content`]: when it is
//! `Some`, the last `user` message of `messages` is replaced by the serialized
//! [`UserContent`] (for OpenAI in `stream_chat`, for Anthropic/Gemini in their
//! `build_body`). If `messages` contains no user message, a user message is
//! appended. Text-only `UserContent::Text` serializes identically to the
//! pre-existing string content, keeping old provider requests byte-identical.

use serde_json::{json, Value};

/// One stored/base64-encoded attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub id: String,
    pub media_type: String,
    pub data_base64: String,
    pub name: Option<String>,
    pub size_bytes: usize,
}

/// Content of a user message: plain text or a sequence of typed parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserContent {
    Text(String),
    Parts(Vec<ContentPart>),
}

/// One part of a multimodal user message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentPart {
    Text { text: String },
    Image { attachment: Attachment },
}

/// OpenAI Chat Completions user content: string for text, content-part array
/// with `image_url` data URIs when images are present.
pub fn openai_user_content(content: &UserContent) -> Value {
    match content {
        UserContent::Text(text) => Value::String(text.clone()),
        UserContent::Parts(parts) => Value::Array(
            parts
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => json!({"type": "text", "text": text}),
                    ContentPart::Image { attachment } => json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!(
                                "data:{};base64,{}",
                                attachment.media_type, attachment.data_base64
                            )
                        }
                    }),
                })
                .collect(),
        ),
    }
}

/// Anthropic Messages user content blocks.
pub fn anthropic_user_content(content: &UserContent) -> Vec<Value> {
    match content {
        UserContent::Text(text) => vec![json!({"type": "text", "text": text})],
        UserContent::Parts(parts) => parts
            .iter()
            .map(|part| match part {
                ContentPart::Text { text } => json!({"type": "text", "text": text}),
                ContentPart::Image { attachment } => json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": attachment.media_type,
                        "data": attachment.data_base64
                    }
                }),
            })
            .collect(),
    }
}

/// Gemini `parts` array for a user message.
pub fn gemini_parts(content: &UserContent) -> Vec<Value> {
    match content {
        UserContent::Text(text) => vec![json!({"text": text})],
        UserContent::Parts(parts) => parts
            .iter()
            .map(|part| match part {
                ContentPart::Text { text } => json!({"text": text}),
                ContentPart::Image { attachment } => json!({
                    "inline_data": {
                        "mime_type": attachment.media_type,
                        "data": attachment.data_base64
                    }
                }),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Attachment {
        Attachment {
            id: "abc123".to_owned(),
            media_type: "image/png".to_owned(),
            data_base64: "iVBORw0KGgo=".to_owned(),
            name: Some("pic.png".to_owned()),
            size_bytes: 8,
        }
    }

    #[test]
    fn openai_text_is_plain_string() {
        let v = openai_user_content(&UserContent::Text("hello".to_owned()));
        assert_eq!(v, Value::String("hello".to_owned()));
    }

    #[test]
    fn openai_parts_text_and_image() {
        let content = UserContent::Parts(vec![
            ContentPart::Text {
                text: "what is this".to_owned(),
            },
            ContentPart::Image {
                attachment: sample(),
            },
        ]);
        assert_eq!(
            openai_user_content(&content),
            json!([
                {"type": "text", "text": "what is this"},
                {
                    "type": "image_url",
                    "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}
                }
            ])
        );
    }

    #[test]
    fn anthropic_text_and_parts() {
        assert_eq!(
            anthropic_user_content(&UserContent::Text("hi".to_owned())),
            vec![json!({"type": "text", "text": "hi"})]
        );
        let content = UserContent::Parts(vec![
            ContentPart::Text {
                text: "hi".to_owned(),
            },
            ContentPart::Image {
                attachment: sample(),
            },
        ]);
        assert_eq!(
            anthropic_user_content(&content),
            vec![
                json!({"type": "text", "text": "hi"}),
                json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": "iVBORw0KGgo="
                    }
                })
            ]
        );
    }

    #[test]
    fn gemini_text_and_parts() {
        assert_eq!(
            gemini_parts(&UserContent::Text("hi".to_owned())),
            vec![json!({"text": "hi"})]
        );
        let content = UserContent::Parts(vec![
            ContentPart::Text {
                text: "hi".to_owned(),
            },
            ContentPart::Image {
                attachment: sample(),
            },
        ]);
        assert_eq!(
            gemini_parts(&content),
            vec![
                json!({"text": "hi"}),
                json!({
                    "inline_data": {
                        "mime_type": "image/png",
                        "data": "iVBORw0KGgo="
                    }
                })
            ]
        );
    }
}
