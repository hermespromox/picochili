//! Parsing of Chat Completions chunks and SSE `data:` payloads.

use serde_json::Value;

use crate::error::HttpError;
use crate::openai::ProviderEvent;

/// Handle one SSE data payload. Returns `true` for `[DONE]`.
pub(crate) fn handle_event(
    data: &str,
    on_event: &mut dyn FnMut(ProviderEvent),
) -> Result<bool, HttpError> {
    let text = data.trim();
    if text.is_empty() {
        return Ok(false);
    }
    if text == "[DONE]" {
        return Ok(true);
    }
    let value: Value = serde_json::from_str(text)
        .map_err(|e| HttpError::Protocol(format!("malformed provider JSON: {e}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| HttpError::Protocol("provider event is not an object".to_owned()))?;
    if let Some(error) = object.get("error") {
        if !error.is_null() {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("provider error");
            return Err(HttpError::Protocol(format!("provider error: {message}")));
        }
    }
    if let Some(choices) = object.get("choices") {
        if !choices.is_null() {
            let choices = choices
                .as_array()
                .ok_or_else(|| HttpError::Protocol("choices is not an array".to_owned()))?;
            for choice in choices {
                let choice = choice
                    .as_object()
                    .ok_or_else(|| HttpError::Protocol("choice is not an object".to_owned()))?;
                if let Some(delta) = choice.get("delta") {
                    if !delta.is_null() {
                        emit_delta(delta, on_event)?;
                    }
                }
                if let Some(finish_reason) = choice.get("finish_reason") {
                    if let Some(reason) = finish_reason.as_str() {
                        on_event(ProviderEvent::Completion {
                            finish_reason: Some(reason.to_owned()),
                        });
                    } else if !finish_reason.is_null() {
                        return Err(HttpError::Protocol(
                            "finish_reason is not a string".to_owned(),
                        ));
                    }
                }
            }
        }
    }
    if let Some(usage) = object.get("usage") {
        if !usage.is_null() {
            emit_usage(usage, on_event)?;
        }
    }
    Ok(false)
}

fn emit_delta(delta: &Value, on_event: &mut dyn FnMut(ProviderEvent)) -> Result<(), HttpError> {
    let object = delta
        .as_object()
        .ok_or_else(|| HttpError::Protocol("delta is not an object".to_owned()))?;
    if let Some(content) = object.get("content") {
        match content {
            Value::String(text) => {
                if !text.is_empty() {
                    on_event(ProviderEvent::TextDelta(text.clone()));
                }
            }
            Value::Null => {}
            _ => {
                return Err(HttpError::Protocol(
                    "delta.content is not a string".to_owned(),
                ))
            }
        }
    }
    if let Some(tool_calls) = object.get("tool_calls") {
        if !tool_calls.is_null() {
            let calls = tool_calls.as_array().ok_or_else(|| {
                HttpError::Protocol("delta.tool_calls is not an array".to_owned())
            })?;
            for call in calls {
                emit_tool_call(call, on_event)?;
            }
        }
    }
    Ok(())
}

fn emit_tool_call(call: &Value, on_event: &mut dyn FnMut(ProviderEvent)) -> Result<(), HttpError> {
    let call = call
        .as_object()
        .ok_or_else(|| HttpError::Protocol("tool_call is not an object".to_owned()))?;
    let index =
        match call.get("index") {
            None | Some(Value::Null) => 0,
            Some(value) => usize::try_from(value.as_u64().ok_or_else(|| {
                HttpError::Protocol("tool_call index is not an integer".to_owned())
            })?)
            .map_err(|_| HttpError::Protocol("tool_call index overflow".to_owned()))?,
        };
    let id = match call.get("id") {
        Some(Value::String(id)) => Some(id.clone()),
        None | Some(Value::Null) => None,
        _ => {
            return Err(HttpError::Protocol(
                "tool_call id is not a string".to_owned(),
            ))
        }
    };
    let (name, arguments_fragment) = match call.get("function") {
        Some(Value::Object(function)) => {
            let name = match function.get("name") {
                Some(Value::String(name)) => Some(name.clone()),
                None | Some(Value::Null) => None,
                _ => {
                    return Err(HttpError::Protocol(
                        "tool_call function.name is not a string".to_owned(),
                    ))
                }
            };
            let arguments = match function.get("arguments") {
                Some(Value::String(args)) => args.clone(),
                None | Some(Value::Null) => String::new(),
                _ => {
                    return Err(HttpError::Protocol(
                        "tool_call function.arguments is not a string".to_owned(),
                    ))
                }
            };
            (name, arguments)
        }
        None | Some(Value::Null) => (None, String::new()),
        _ => {
            return Err(HttpError::Protocol(
                "tool_call function is not an object".to_owned(),
            ))
        }
    };
    on_event(ProviderEvent::ToolCallDelta {
        index,
        id,
        name,
        arguments_fragment,
    });
    Ok(())
}

fn emit_usage(usage: &Value, on_event: &mut dyn FnMut(ProviderEvent)) -> Result<(), HttpError> {
    let object = usage
        .as_object()
        .ok_or_else(|| HttpError::Protocol("usage is not an object".to_owned()))?;
    let input = object
        .get("prompt_tokens")
        .or_else(|| object.get("input_tokens"))
        .and_then(Value::as_u64);
    let output = object
        .get("completion_tokens")
        .or_else(|| object.get("output_tokens"))
        .and_then(Value::as_u64);
    if let (Some(input), Some(output)) = (input, output) {
        let input_tokens = u32::try_from(input)
            .map_err(|_| HttpError::Protocol("usage input tokens out of range".to_owned()))?;
        let output_tokens = u32::try_from(output)
            .map_err(|_| HttpError::Protocol("usage output tokens out of range".to_owned()))?;
        on_event(ProviderEvent::Usage {
            input_tokens,
            output_tokens,
        });
    }
    Ok(())
}
