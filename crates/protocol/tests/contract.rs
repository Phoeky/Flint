mod fixtures;

use flint_protocol::{
    AgentBackend, AgentMode, BackendCapabilities, BackendControl, CostSnapshot, EngineKind,
    EventDelta, InlineText, Payload, SessionCursor, WireU64,
};
use serde_json::{from_value, json, to_value};

#[test]
fn all_twelve_deltas_round_trip_as_tagged_envelopes() -> serde_json::Result<()> {
    for expected in fixtures::envelopes() {
        let delta: EventDelta = serde_json::from_str(&expected.to_string())?;
        assert_eq!(to_value(delta)?, expected);
    }
    Ok(())
}

#[test]
fn cost_snapshot_accepts_legacy_json_without_effective_date() -> serde_json::Result<()> {
    let legacy = json!({
        "confidence": "Estimated",
        "source": "local",
        "price_version": "1",
        "input_price": "0.01",
        "output_price": null,
        "cache_read_price": null,
        "cache_write_price": null,
        "currency": "USD",
        "display_currency": "CNY",
        "exchange_rate": "7.2",
        "multiplier": "1",
        "original_cost": "0.00000015",
        "display_cost": "0.00000108"
    });
    let cost: CostSnapshot = from_value(legacy)?;
    assert_eq!(cost.price_effective_from_ms, None);
    Ok(())
}

#[test]
fn tool_started_accepts_legacy_json_without_detail() -> serde_json::Result<()> {
    let legacy = json!({"type":"ToolStarted", "call_id":"c", "tool":"read_file"});
    let payload: Payload = from_value(legacy)?;
    assert_eq!(
        payload,
        Payload::ToolStarted {
            call_id: "c".into(),
            tool: "read_file".into(),
            detail: None,
        }
    );
    Ok(())
}

#[test]
fn wire_rejects_lossy_or_noncanonical_cursors_and_unknown_events() -> serde_json::Result<()> {
    for bad in ["-1", "+1", "01", " 42", "1.5", "18446744073709551616", ""] {
        assert!(from_value::<WireU64>(json!(bad)).is_err());
    }
    assert!(from_value::<WireU64>(json!(9007199254740993_u64)).is_err());
    assert!(from_value::<Payload>(json!({"type":"Unrecognized"})).is_err());
    let cursor = SessionCursor {
        session_id: "s".into(),
        after: Some(WireU64(u64::MAX)),
    };
    assert_eq!(to_value(cursor)?["after"], "18446744073709551615");
    Ok(())
}

#[test]
fn inline_limit_counts_utf8_bytes_on_both_sides() -> serde_json::Result<()> {
    let base = "中".repeat(1365);
    for suffix in ["", "a", "ab"] {
        let value = format!("{base}{suffix}");
        let fits = value.len() <= 4096;
        assert_eq!(from_value::<InlineText>(json!(value)).is_ok(), fits);
        assert_eq!(InlineText::try_from(value).is_ok(), fits);
    }
    assert_eq!(
        to_value(InlineText::try_from(base).expect("4095 bytes"))?
            .as_str()
            .map(str::len),
        Some(4095)
    );
    Ok(())
}

#[test]
fn backend_is_object_safe_and_uncontrolled_cli_cannot_claim_auto_mode() -> serde_json::Result<()> {
    fn thread_safe<T: Send + Sync + ?Sized>() {}
    thread_safe::<dyn AgentBackend>();
    let cli = BackendCapabilities {
        kind: EngineKind::Cli,
        modes: vec![AgentMode::Ask, AgentMode::SandboxAuto, AgentMode::FullAuto],
        can_pause: false,
        can_resume: false,
        can_intercept_effects: false,
    };
    assert!(cli.supports(AgentMode::Ask));
    assert!(!cli.supports(AgentMode::SandboxAuto));
    assert!(!cli.supports(AgentMode::FullAuto));
    assert!(!cli.supports(AgentMode::Plan));
    let denied = json!({"type":"Reply", "task_id":"t", "request_id":"r", "approved":false});
    assert_eq!(
        to_value(from_value::<BackendControl>(denied.clone())?)?,
        denied
    );
    assert!(
        from_value::<BackendControl>(json!({"type":"Reply","task_id":"t","approved":true}))
            .is_err()
    );
    Ok(())
}

#[test]
fn history_cursor_and_blob_previews_round_trip_without_accepting_extra_authority()
-> serde_json::Result<()> {
    use flint_protocol::{HistoryPage, HistoryQuery};
    let input = json!({"session_id":"对话", "before":u32::MAX, "limit":50});
    assert_eq!(to_value(from_value::<HistoryQuery>(input.clone())?)?, input);
    let unexpected = json!({"session_id":"对话", "before":null, "limit":50, "path":"other"});
    assert!(from_value::<HistoryQuery>(unexpected).is_err());
    let page = json!({"session_id":"对话", "next_before":19, "turns":[{
        "number":19,"user_text":"问题", "assistant_text":"回答", "ask_state":"Answered",
        "task_id":"task-19", "turn_id":"turn-19",
        "artifacts":[{"call_id":"item", "kind":"Diff", "body":{"type":"External", "blob":{
             "hash":"b".repeat(64),"bytes":u64::MAX.to_string(),"media_type":"text/x-diff","preview":"摘要"}}}]
    },{
        "number":18,"user_text":"旧问题", "assistant_text":"旧回答", "ask_state":null,
        "task_id":null, "turn_id":null, "artifacts":[]
    }]});
    assert_eq!(to_value(from_value::<HistoryPage>(page.clone())?)?, page);
    Ok(())
}
