//! Keep native continuations in the bounded tool transcript. Only a complete,
//! validated function call can become a ModelCall. Opaque provider signatures
//! never become tool arguments, display text or journal payloads.
use super::{
    ByokError, Fragments, MAX_BLOCKS, ModelCall, append_text, arguments, field, invalid, reserve,
};
use serde_json::{Value, json};

pub(super) struct Item {
    body: Value,
    args: String,
    sealed: bool,
    done: bool,
}

fn size(value: &Value) -> Result<usize, ByokError> {
    Ok(serde_json::to_vec(value).map_err(|_| invalid())?.len())
}

fn same_arguments(fragment: &str, complete: &str) -> Result<bool, ByokError> {
    Ok(fragment == complete || arguments(fragment)? == arguments(complete)?)
}

fn identifier(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

impl Fragments {
    pub(super) fn has_structured_tool_calls(&self) -> bool {
        self.responses
            .values()
            .any(|slot| slot.body["type"] == "function_call")
            || self
                .gemini
                .iter()
                .any(|part| part.get("functionCall").is_some())
    }

    pub(crate) fn response_item(&mut self, kind: &str, event: &Value) -> Result<(), ByokError> {
        let n = event["output_index"]
            .as_u64()
            .filter(|n| *n < MAX_BLOCKS as u64)
            .ok_or_else(invalid)?;
        let item = &event["item"];
        match kind {
            "response.output_item.added" => {
                field(item, "type")?;
                reserve(&mut self.bytes, size(item)?)?;
                let args = item["arguments"].as_str().unwrap_or_default().to_owned();
                if self
                    .responses
                    .insert(
                        n,
                        Item {
                            body: item.clone(),
                            args,
                            sealed: false,
                            done: false,
                        },
                    )
                    .is_some()
                {
                    return Err(invalid());
                }
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let slot = self.responses.get_mut(&n).ok_or_else(invalid)?;
                if slot.done || slot.sealed || slot.body["type"] != "function_call" {
                    return Err(invalid());
                }
                // Some relays introduce the identifier in the first delta.
                if let Some(id) = identifier(&event["item_id"]) {
                    match identifier(&slot.body["id"]) {
                        Some(known) if known != id => return Err(invalid()),
                        None => {
                            reserve(&mut self.bytes, id.len())?;
                            slot.body["id"] = json!(id);
                        }
                        _ => {}
                    }
                }
                if kind.ends_with(".delta") {
                    append_text(
                        &mut self.bytes,
                        &mut slot.args,
                        Some(field(event, "delta")?),
                    )?;
                } else {
                    let complete = field(event, "arguments")?;
                    if slot.args.is_empty() {
                        append_text(&mut self.bytes, &mut slot.args, Some(complete))?;
                    } else if !same_arguments(&slot.args, complete)? {
                        return Err(invalid());
                    }
                    slot.sealed = true;
                }
            }
            "response.output_item.done" => {
                let slot = self.responses.get_mut(&n).ok_or_else(invalid)?;
                if slot.done
                    || ["id", "type", "name", "call_id"].iter().any(|key| {
                        identifier(&slot.body[*key]).is_some_and(|initial| initial != item[*key])
                    })
                {
                    return Err(invalid());
                }
                if item["type"] == "function_call"
                    && !slot.args.is_empty()
                    && !same_arguments(&slot.args, field(item, "arguments")?)?
                {
                    return Err(invalid());
                }
                if !item["status"].is_null() && item["status"] != "completed" {
                    return Err(ByokError::Incomplete);
                }
                reserve(
                    &mut self.bytes,
                    size(item)?.saturating_sub(size(&slot.body)? + slot.args.len()),
                )?;
                slot.body = item.clone();
                slot.args = String::new();
                slot.done = true;
            }
            _ => return Err(invalid()),
        }
        Ok(())
    }

    pub(super) fn finish_responses(
        &mut self,
        calls: &mut Vec<ModelCall>,
    ) -> Result<Option<Value>, ByokError> {
        let mut items = Vec::new();
        for (_, slot) in std::mem::take(&mut self.responses) {
            if !slot.done {
                return Err(ByokError::Incomplete);
            }
            let mut body = slot.body;
            match field(&body, "type")? {
                "function_call" => {
                    let id = field(&body, "call_id")?;
                    let name = field(&body, "name")?;
                    let args = field(&body, "arguments")?;
                    calls.push(ModelCall {
                        id: id.to_owned(),
                        name: name.to_owned(),
                        arguments: arguments(args)?,
                    });
                    items.push(
                        json!({"type":"function_call","call_id":id,"name":name,"arguments":args}),
                    );
                }
                "reasoning" => {
                    // With store=false the next request cannot resolve an ID alone.
                    if body["encrypted_content"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty())
                    {
                        body.as_object_mut().ok_or_else(invalid)?.remove("status");
                        items.push(body);
                    }
                }
                "message" if body["role"] == "assistant" => {
                    let mut content = String::new();
                    for part in body["content"].as_array().ok_or_else(invalid)? {
                        if part["type"] == "output_text" {
                            content.push_str(field(part, "text")?);
                        }
                    }
                    if !content.is_empty() {
                        items.push(json!({"role":"assistant","content":content}));
                    }
                }
                "message" | "" => return Err(invalid()),
                // Provider-managed activities are neither executable calls nor input.
                _ => {}
            }
        }
        Ok((!calls.is_empty()).then_some(Value::Array(items)))
    }

    pub(crate) fn gemini_part(&mut self, part: &Value) -> Result<(), ByokError> {
        if !part.is_object()
            || part.get("thoughtSignature").is_some_and(|s| !s.is_string())
            || part.get("thought").is_some_and(|v| !v.is_boolean())
            || part.get("text").is_some_and(|v| !v.is_string())
            || part
                .get("functionCall")
                .is_some_and(|_| part.get("text").is_some() || part["thought"] == true)
            || part.get("functionResponse").is_some()
        {
            return Err(invalid());
        }
        reserve(&mut self.bytes, size(part)?)?;
        // Coalesce only plain unsigned text. Signed parts must keep their
        // original boundaries, ordering and exact signature strings.
        if part.as_object().is_some_and(|p| p.len() == 1)
            && let Some(text) = part["text"].as_str()
            && let Some(last) = self.gemini.last_mut()
            && last.as_object().is_some_and(|p| p.len() == 1)
            && let Some(Value::String(previous)) = last.get_mut("text")
        {
            previous.push_str(text);
            return Ok(());
        }
        if self.gemini.len() >= 8192 {
            return Err(ByokError::EventBurst);
        }
        self.gemini.push(part.clone());
        Ok(())
    }

    pub(super) fn finish_gemini(
        &mut self,
        calls: &mut Vec<ModelCall>,
    ) -> Result<Option<Value>, ByokError> {
        let parts = std::mem::take(&mut self.gemini);
        for part in &parts {
            if let Some(call) = part.get("functionCall") {
                if calls.len() >= MAX_BLOCKS {
                    return Err(invalid());
                }
                let id = match call.get("id") {
                    None => format!("gemini-{}", calls.len()),
                    Some(id) => id.as_str().ok_or_else(invalid)?.to_owned(),
                };
                let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                if !args.is_object() {
                    return Err(invalid());
                }
                calls.push(ModelCall {
                    id,
                    name: field(call, "name")?.to_owned(),
                    arguments: args,
                });
            }
        }
        if calls.is_empty() {
            return Ok(None);
        }
        Ok(Some(json!({"role":"model","parts":parts})))
    }
}
