use super::Result;
use flint_core::{ModelCall, ProviderEvent as Event, ProviderFormat as Format, StreamMetadata};
use flint_protocol::{Confidence, ModelRole, Usage};
use serde_json::{Value, json};

pub struct Corpus {
    pub format: Format,
    pub wire: String,
    pub frame_ends: Vec<usize>,
    expected: Vec<Event>,
    call: ModelCall,
}

pub fn metadata() -> StreamMetadata {
    StreamMetadata {
        request_id: "sample".into(),
        provider: "offline".into(),
        model: "demo".into(),
        role: ModelRole::Executor,
    }
}

fn usage(format: Format, output: u32) -> Event {
    let anthropic = format == Format::Anthropic;
    Event::Usage(Box::new(Usage {
        request_id: "sample".into(),
        provider: "offline".into(),
        model: "demo".into(),
        role: ModelRole::Executor,
        confidence: Confidence::Reported,
        input_tokens: Some(120),
        output_tokens: Some(output),
        reasoning_tokens: (!anthropic).then_some(16),
        cache_read_tokens: Some(20),
        cache_write_tokens: Some(if anthropic { 8 } else { 0 }),
        uncached_tokens: Some(if anthropic { 92 } else { 100 }),
        context_used: Some(120),
        context_limit: None,
        cost: None,
    }))
}

impl Corpus {
    pub fn new(format: Format) -> Self {
        let mut stream = Self {
            format,
            wire: String::new(),
            frame_ends: Vec::new(),
            expected: Vec::new(),
            call: ModelCall {
                id: "lookup".into(),
                name: "find_page".into(),
                arguments: json!({"topic":"分页"}),
            },
        };
        if format == Format::Anthropic {
            stream.frame(json!({"type":"message_start","message":{"usage":{
                "input_tokens":92,"cache_read_input_tokens":20,"cache_creation_input_tokens":8,"output_tokens":0
            }}}));
            stream.expected.push(usage(format, 0));
        }
        stream.deltas(true, 16);
        stream.deltas(false, 48);
        stream.tool_and_finish();
        stream.expected.push(usage(format, 64));
        // Align the first KiB boundary inside a multibyte character using an SSE
        // comment. This is the same byte stream for all three packet sizes.
        let mut prefix = String::from(": start");
        while prefix.len() + 2 < 1024 && stream.wire.is_char_boundary(1024 - prefix.len() - 2) {
            prefix.push(' ');
        }
        prefix.push_str("\r\n");
        stream.wire.insert_str(0, &prefix);
        for end in &mut stream.frame_ends {
            *end += prefix.len();
        }
        // Split CR from LF at a shared 128/1024-byte boundary and at a
        // 37-byte boundary. Keep the earlier UTF-8 split and all payloads intact.
        stream.split_crlf(2 * 1024);
        stream.split_crlf(100 * 37);
        stream
    }

    fn split_crlf(&mut self, boundary: usize) {
        // Insert a comment at the beginning of a frame, including it in that
        // frame's latency sample. It needs at least a colon before the CR.
        let index = self.frame_ends.partition_point(|&end| end + 2 <= boundary);
        let start = self.frame_ends[index - 1];
        let comment = format!(":{}\r\n", " ".repeat(boundary - start - 2));
        self.wire.insert_str(start, &comment);
        for end in &mut self.frame_ends[index..] {
            *end += comment.len();
        }
    }

    fn data(&mut self, payload: &str) {
        self.wire.push_str("data: ");
        self.wire.push_str(payload);
        self.wire.push_str("\r\n\r\n");
        self.frame_ends.push(self.wire.len());
    }

    fn frame(&mut self, value: Value) {
        if let Some(kind) = value["type"].as_str() {
            self.wire.push_str("event: ");
            self.wire.push_str(kind);
            self.wire.push_str("\r\n");
        }
        self.data(&value.to_string());
    }

    fn deltas(&mut self, thinking: bool, count: usize) {
        let index = usize::from(!thinking);
        if self.format == Format::Anthropic {
            let block = if thinking {
                json!({"type":"thinking","thinking":""})
            } else {
                json!({"type":"text","text":""})
            };
            self.frame(json!({"type":"content_block_start","index":index,"content_block":block}));
        }
        for n in 0..count {
            let text = if thinking {
                format!("思考第{n}步，核对页码。")
            } else {
                format!("正文第{n}段，保留中文原文。")
            };
            let value = match self.format {
                Format::OpenAiCompatible => {
                    let field = if thinking {
                        "reasoning_content"
                    } else {
                        "content"
                    };
                    json!({"choices":[{"delta":{(field):text}}]})
                }
                Format::OpenAiResponses => {
                    let kind = if thinking {
                        "response.reasoning_summary_text.delta"
                    } else {
                        "response.output_text.delta"
                    };
                    json!({"type":kind,"delta":text})
                }
                Format::Anthropic => {
                    let delta = if thinking {
                        json!({"type":"thinking_delta","thinking":text})
                    } else {
                        json!({"type":"text_delta","text":text})
                    };
                    json!({"type":"content_block_delta","index":index,"delta":delta})
                }
                Format::Gemini => {
                    let part = if thinking {
                        json!({"thought":true,"text":text})
                    } else {
                        json!({"text":text})
                    };
                    json!({"candidates":[{"content":{"parts":[part]}}]})
                }
            };
            self.frame(value);
            self.expected.push(if thinking {
                Event::ThinkingDelta(text)
            } else {
                Event::TextDelta(text)
            });
        }
        if self.format == Format::Anthropic {
            self.frame(json!({"type":"content_block_stop","index":index}));
        }
    }

    fn tool_and_finish(&mut self) {
        let fragments = [r#"{"topic":"分"#, r#"页"}"#];
        match self.format {
            Format::OpenAiCompatible => {
                self.frame(json!({"choices":[{"delta":{"tool_calls":[{
                    "index":0,"id":"lookup","type":"function","function":{"name":"find_page","arguments":fragments[0]}
                }]}}]}));
                self.frame(json!({"choices":[{"delta":{"tool_calls":[{
                    "index":0,"function":{"arguments":fragments[1]}
                }]},"finish_reason":"tool_calls"}]}));
                self.frame(json!({"choices":[],"usage":{
                    "prompt_tokens":120,"prompt_tokens_details":{"cached_tokens":20},
                    "completion_tokens":64,"completion_tokens_details":{"reasoning_tokens":16}
                }}));
                self.data("[DONE]");
            }
            Format::OpenAiResponses => {
                let mut item = json!({"id":"item","type":"function_call","call_id":"lookup","name":"find_page","arguments":""});
                self.frame(
                    json!({"type":"response.output_item.added","output_index":0,"item":item}),
                );
                for fragment in fragments {
                    self.frame(json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":fragment}));
                }
                item["arguments"] = Value::String(fragments.concat());
                self.frame(
                    json!({"type":"response.output_item.done","output_index":0,"item":item}),
                );
                self.frame(
                    json!({"type":"response.completed","response":{"status":"completed","usage":{
                        "input_tokens":120,"input_tokens_details":{"cached_tokens":20},
                        "output_tokens":64,"output_tokens_details":{"reasoning_tokens":16}
                    }}}),
                );
            }
            Format::Anthropic => {
                self.frame(
                    json!({"type":"content_block_start","index":2,"content_block":{
                        "type":"tool_use","id":"lookup","name":"find_page","input":{}
                    }}),
                );
                for fragment in fragments {
                    self.frame(json!({"type":"content_block_delta","index":2,
                        "delta":{"type":"input_json_delta","partial_json":fragment}}));
                }
                self.frame(json!({"type":"content_block_stop","index":2}));
                self.frame(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":64}}));
                self.frame(json!({"type":"message_stop"}));
            }
            Format::Gemini => {
                self.frame(json!({"candidates":[{"content":{"parts":[{"functionCall":{
                    "id":"lookup","name":"find_page","args":{"topic":"分页"}
                }}]},"finishReason":"STOP"}],"usageMetadata":{
                    "promptTokenCount":120,"cachedContentTokenCount":20,"candidatesTokenCount":48,"thoughtsTokenCount":16
                }}));
            }
        }
    }

    pub fn verify(&self, events: &[Event]) -> Result<()> {
        let [
            prefix @ ..,
            Event::ToolRound(round),
            Event::Finished {
                reason: Some(reason),
            },
        ] = events
        else {
            return Err("missing tool round or final event".into());
        };
        let expected_reason = match self.format {
            Format::OpenAiCompatible => "tool_calls",
            Format::Anthropic => "tool_use",
            _ => "stop",
        };
        if prefix != self.expected
            || round.calls != std::slice::from_ref(&self.call)
            || reason != expected_reason
        {
            return Err(format!(
                "{:?} event order, content, tool, usage or terminal mismatch",
                self.format
            )
            .into());
        }
        Ok(())
    }
}
