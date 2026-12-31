use serde_json::{Value, json};

pub fn envelopes() -> impl Iterator<Item = Value> {
    let samples = [
        json!({"type":"ThinkingDelta", "text":"摘要"}),
        json!({"type":"TextDelta", "text":"中🪨\n文"}),
        json!({"type":"ToolStarted", "call_id":"c", "tool":"read_file", "detail":null}),
        json!({"type":"ApprovalRequested", "call_id":"c", "request_id":"r", "operation":"write", "target":"测试.txt", "arguments":["x"], "impact":"update", "risk":"L2"}),
        json!({"type":"ToolCompleted", "call_id":"c", "success":true, "output":null}),
        json!({"type":"BlobRef", "call_id":"c", "blob":{"hash":"a".repeat(64), "bytes":"50000000", "media_type":"text/plain", "preview":"一行"}}),
        json!({"type":"UsageUpdated", "usage":{
            "request_id":"r", "provider":"fixture", "model":"local", "role":"Planner", "confidence":"Reported",
            "input_tokens":15, "output_tokens":0, "reasoning_tokens":null, "cache_read_tokens":null,
            "cache_write_tokens":null, "uncached_tokens":null, "context_used":15, "context_limit":null,
            "cost":{"confidence":"Estimated", "source":"local", "price_version":"1", "price_effective_from_ms":null, "input_tier":null, "input_price":"0.01", "output_price":null,
                "cache_read_price":null, "cache_write_price":null, "currency":"USD", "display_currency":"CNY",
                "exchange_rate":"7.2", "multiplier":"1", "original_cost":"0.00000015", "display_cost":"0.00000108"}
        }}),
        json!({"type":"PlanUpdated", "step_id":"s", "description":"check", "state":"Pending"}),
        json!({"type":"WorktreeUpdated", "path":"工作树", "branch":"main", "dirty":false}),
        json!({"type":"CheckpointSaved", "checkpoint_id":"k"}),
        json!({"type":"TaskStateChanged", "state":"AwaitingApproval"}),
        json!({"type":"Error", "code":"E_BUSY", "message":"忙", "retryable":true}),
    ];
    samples.into_iter().enumerate().map(|(i, payload)| {
        json!({"event_id":format!("e{i}"), "session_id":"s", "task_id":"t", "turn_id":"n",
            "sequence":(u64::MAX-i as u64).to_string(), "timestamp":"1800000000000", "payload":payload})
    })
}
