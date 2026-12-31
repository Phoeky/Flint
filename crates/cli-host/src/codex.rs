//! One-turn subset of Codex exec JSONL and its Responses transport.
//! Model JSON never reaches the CLI, even when its process exits cleanly.
use crate::ask::{MAX_ANSWER, invalid, line, valid_text};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, BufRead};

pub fn arguments(port: u16) -> Vec<String> {
    let mut args = [
        "exec",
        "--json",
        "--ignore-user-config",
        "--ephemeral",
        "--skip-git-repo-check",
        "--sandbox",
        "read-only",
        "--web-search",
        "disabled",
        "--model",
        "flint-local",
        "--color",
        "never",
    ]
    .map(str::to_owned)
    .to_vec();
    let provider = format!(
        r#"model_providers.flint={{name="Flint",base_url="http://127.0.0.1:{port}/v1",wire_api="responses",request_max_retries=0,stream_max_retries=0,env_http_headers={{x-flint-turn="FLINT_TURN"}}}}"#
    );
    for setting in [
        "approval_policy=\"never\"",
        "model_provider=\"flint\"",
        &provider,
        "features.shell_tool=false",
        "features.multi_agent=false",
        "features.apps=false",
        // Keep background discovery and plug-in maintenance out of this
        // ephemeral, single-provider process, including during shutdown.
        "features.plugins=false",
        "features.remote_plugin=false",
        "features.statsig_gates=false",
        "features.api_key_model_discovery=false",
        "features.system_proxy_fallback=false",
        "features.daemon_auto_start=false",
        "features.daemon_updates=false",
        "features.skill_mcp_dependency_install=false",
        "features.enable_request_compression=false",
        "features.goals=false",
        "features.default_mode_request_user_input=false",
        "features.view_image=false",
        "features.multi_agent_v2=false",
        "features.hooks=false",
        "features.image_generation=false",
        "features.unified_exec=false",
        "features.sleep_tool=false",
        "features.shell_snapshot=false",
        "analytics.enabled=false",
        "feedback.enabled=false",
        "project_doc_max_bytes=0",
        "check_for_update_on_startup=false",
        "cli_auth_credentials_store=\"file\"",
    ] {
        args.push("-c".into());
        args.push(setting.into());
    }
    args.push("-".into());
    args
}

#[derive(Deserialize)]
struct Request {
    model: String,
    stream: bool,
    tools: Vec<Tool>,
    input: Vec<Input>,
}

#[derive(Deserialize)]
struct Tool {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    #[serde(default)]
    tools: Vec<Tool>,
}

#[derive(Deserialize)]
struct Input {
    #[serde(rename = "type")]
    kind: String,
    role: String,
    content: Vec<Part>,
}

#[derive(Deserialize)]
struct Part {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

// Some versions declare a question namespace despite shell being off.
// It is never forwarded or callable through this text-only channel.
pub fn request(body: &[u8], stdin: &[u8], model: &str) -> io::Result<Value> {
    let req: Request = serde_json::from_slice(body).map_err(|_| invalid())?;
    let capability_ok = match req.tools.as_slice() {
        [] => true,
        [tool] => {
            tool.kind == "namespace"
                && tool.name == "message_user"
                && matches!(tool.tools.as_slice(), [t]
                    if t.kind=="function" && t.name=="request_user_input" && t.tools.is_empty())
        }
        _ => false,
    };
    let last = req.input.last().ok_or_else(invalid)?;
    if !capability_ok
        || !req.stream
        || req.model != "flint-local"
        || req.input.iter().any(|entry| {
            entry.kind != "message"
                || !matches!(entry.role.as_str(), "developer" | "user")
                || entry.content.iter().any(|part| part.kind != "input_text")
        })
        || last.role != "user"
        || !matches!(last.content.as_slice(), [part] if part.text.as_bytes()==stdin)
    {
        return Err(invalid());
    }
    // Only daemon-owned bytes. No CLI instructions, headers, history,
    // paths, tools or credentials can reach the local model.
    let question: Value = serde_json::from_slice(stdin).map_err(|_| invalid())?;
    let prompt = question["prompt"].as_str().ok_or_else(invalid)?;
    Ok(json!({"model":model,"stream":false,"messages":[{"role":"user","content":prompt}]}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    choices: [Choice; 1],
    #[serde(default, rename = "id")]
    _id: Option<String>,
    #[serde(default, rename = "object")]
    _object: Option<String>,
    #[serde(default, rename = "model")]
    _model: Option<String>,
    #[serde(default, rename = "created")]
    _created: Option<u64>,
    #[serde(default, rename = "system_fingerprint")]
    _fingerprint: Option<String>,
    #[serde(default, rename = "usage")]
    _usage: Option<serde::de::IgnoredAny>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    index: u32,
    message: Message,
    finish_reason: String,
    #[serde(default, rename = "logprobs")]
    _logprobs: Option<()>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    role: String,
    content: String,
    #[serde(default, rename = "refusal")]
    _refusal: Option<()>,
}

pub fn completion(body: &[u8]) -> io::Result<String> {
    let Completion {
        choices: [choice], ..
    } = serde_json::from_slice(body).map_err(|_| invalid())?;
    let msg = choice.message;
    if choice.index != 0
        || choice.finish_reason != "stop"
        || msg.role != "assistant"
        || msg.content.trim().is_empty()
        || !valid_text(&msg.content)
        || msg.content.len() > MAX_ANSWER
    {
        return Err(invalid());
    }
    Ok(msg.content)
}

pub fn response(text: &str) -> String {
    let mut out = String::new();
    for event in [
        json!({"type":"response.created","response":{"id":"resp_1"}}),
        json!({"type":"response.output_item.done","output_index":0,
          "item":{"id":"msg_1","type":"message","role":"assistant","status":"completed",
          "content":[{"type":"output_text","text":text}]}}),
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed"}}),
    ] {
        out.push_str("data: ");
        out.push_str(&event.to_string());
        out.push_str("\n\n");
    }
    out
}

#[derive(Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
enum Event {
    #[serde(rename = "thread.started")]
    Thread { thread_id: String },
    #[serde(rename = "turn.started")]
    Started {},
    #[serde(rename = "item.completed")]
    Completed { item: Item },
    #[serde(rename = "turn.completed")]
    Done {
        #[serde(rename = "usage")]
        _usage: Counters,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
enum Item {
    #[serde(rename = "agent_message")]
    Message { id: String, text: String },
    #[serde(rename = "error")]
    Warning {
        id: String,
        severity: String,
        message: String,
    },
}

// Validate the shape, never use CLI-provided counters as billing evidence.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Counters {
    #[serde(rename = "input_tokens")]
    _input: u64,
    #[serde(rename = "output_tokens")]
    _output: u64,
    #[serde(default, rename = "cached_input_tokens")]
    _cached: u64,
    #[serde(default, rename = "cache_write_input_tokens")]
    _write: u64,
    #[serde(default, rename = "reasoning_output_tokens")]
    _reasoning: u64,
}

pub fn answer(
    mut input: impl BufRead,
    started: impl FnOnce() -> io::Result<()>,
) -> io::Result<String> {
    let mut buf = Vec::new();
    let mut remaining = 512 * 1024;
    let mut next = || {
        line(&mut input, &mut buf, &mut remaining, 512 * 1024)?;
        serde_json::from_slice::<Event>(&buf).map_err(|_| invalid())
    };
    if !matches!(next()?,Event::Thread{thread_id} if !thread_id.trim().is_empty()) {
        return Err(invalid());
    }
    let mut event = next()?;
    if let Event::Completed {
        item: Item::Warning {
            id,
            severity,
            message,
        },
    } = &event
        && !id.is_empty()
        && severity == "warning"
        && message.starts_with("Model metadata for `flint-local` not found.")
    {
        event = next()?;
    }
    if !matches!(event, Event::Started {}) {
        return Err(invalid());
    }
    started()?;
    let Event::Completed {
        item: Item::Message { id, text },
    } = next()?
    else {
        return Err(invalid());
    };
    if id.is_empty()
        || text.trim().is_empty()
        || !valid_text(&text)
        || text.len() > MAX_ANSWER
        || !matches!(next()?, Event::Done { .. })
        || !input.fill_buf()?.is_empty()
    {
        return Err(invalid());
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_current_text_can_cross_the_channel() -> io::Result<()> {
        let stdin = crate::ask::question("本轮")?;
        let text = std::str::from_utf8(&stdin).map_err(|_| invalid())?;
        let good = json!({"model":"flint-local","stream":true,"tools":[],"input":[
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"private"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":text}]}]});
        let body = request(good.to_string().as_bytes(), &stdin, "local")?;
        assert_eq!(
            body,
            json!({"model":"local","stream":false,"messages":[{"role":"user","content":"本轮"}]})
        );
        for bad in [
            good.to_string().replace("developer", "assistant"),
            good.to_string().replace("input_text", "function_call"),
            good.to_string().replace("本轮", "other"),
            good.to_string().replace("flint-local", "other"),
            good.to_string().replace(
                "\"tools\":[]",
                "\"tools\":[{\"type\":\"function\",\"name\":\"shell\"}]",
            ),
        ] {
            assert!(request(bad.as_bytes(), &stdin, "local").is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_tool_and_partial_completions_before_encoding() -> io::Result<()> {
        let ok = json!({"choices":[{"index":0,"message":{"role":"assistant","content":"中文\n\ndata: {}"},"finish_reason":"stop"}]});
        let text = completion(ok.to_string().as_bytes())?;
        assert_eq!(
            response(&text)
                .lines()
                .filter(|s| s.starts_with("data: "))
                .count(),
            3
        );
        for name in ["tool_calls", "function_call", "approval", "actions"] {
            let mut value = ok.clone();
            value["choices"][0]["message"][name] = json!([]);
            assert!(completion(value.to_string().as_bytes()).is_err());
        }
        let mut top = ok.clone();
        top["tool_calls"] = json!([]);
        assert!(completion(top.to_string().as_bytes()).is_err());
        let mut partial = ok;
        partial["choices"][0]["finish_reason"] = json!("length");
        assert!(completion(partial.to_string().as_bytes()).is_err());
        Ok(())
    }

    #[test]
    fn strict_jsonl_rejects_extra_authority_truncation_and_trailing_bytes() -> io::Result<()> {
        let head =
            "{\"type\":\"thread.started\",\"thread_id\":\"one\"}\n{\"type\":\"turn.started\"}\n";
        let message = "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"id\":\"a\",\"text\":\"中文\"}}\n";
        let done =
            "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n";
        let valid = format!("{head}{message}{done}");
        assert_eq!(
            answer(io::BufReader::with_capacity(1, valid.as_bytes()), || Ok(()))?,
            "中文"
        );
        for invalid in [
            valid.trim_end().into(),
            format!("{valid}\n"),
            format!("{head}{done}"),
            format!("{head}{message}{message}{done}"),
            valid.replace("agent_message", "command_execution"),
            valid.replace("\"id\":", "\"approved\":true,\"id\":"),
            valid.replace("turn.completed", "turn.failed"),
            valid.replace("中文", "\\u001b"),
            valid.replace("中文", &"a".repeat(MAX_ANSWER + 1)),
        ] {
            assert!(answer(invalid.as_bytes(), || Ok(())).is_err());
        }
        Ok(())
    }
}
