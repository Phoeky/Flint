//! Opt-in live BYOK smoke through an OpenAI-compatible gateway. No secret is
//! hardcoded: pass a fresh store, session, endpoint, model, provider and prompt.
use flint_core::{ApiKey, ProviderFormat};
use flint_daemon::byok::{AskConfig, ByokAskBackend};
use flint_protocol::{
    AgentBackend, AgentMode, HistoryPage, HistoryQuery, ModelRole, Payload, StartTask, TaskState,
};
use futures_util::StreamExt;
use std::{env, io, path::PathBuf, time::Duration};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn backend(error: flint_protocol::BackendError) -> io::Error {
    io::Error::other(format!("live gateway rejected request: {error:?}"))
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [store, session, endpoint, model, provider, prompt] = args.as_slice() else {
        return Err(
            "usage: live_byok_gateway <new-store> <session> <endpoint> <model> <provider> <prompt>"
                .into(),
        );
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let task_id = "live-gateway-task";
    let turn_id = "live-gateway-turn";
    let config = AskConfig {
        format: ProviderFormat::OpenAiCompatible,
        endpoint: endpoint.clone(),
        api_key: ApiKey::new(["local", "gateway", "probe"].join("-")),
        provider: provider.clone(),
        model: model.clone(),
        role: ModelRole::Planner,
        system: Some("Reply briefly and exactly as requested.".into()),
        reasoning_effort: None,
        max_tokens: 64,
        timeout: Duration::from_secs(45),
        context_limit: None,
        pricing: None,
    };
    runtime.block_on(async {
        let host = ByokAskBackend::open(&PathBuf::from(store), session, config).await?;
        let mut stream = host
            .start(StartTask {
                session_id: session.clone(),
                task_id: task_id.into(),
                turn_id: turn_id.into(),
                mode: AgentMode::Ask,
                prompt: prompt.clone(),
            })
            .await
            .map_err(backend)?;
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event.map_err(backend)?);
        }
        let answer: String = events
            .iter()
            .filter_map(|event| match &event.payload {
                Payload::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let completed = matches!(
            events.last().map(|event| &event.payload),
            Some(Payload::TaskStateChanged {
                state: TaskState::Completed
            })
        );
        let request = serde_json::to_vec(&HistoryQuery {
            session_id: session.clone(),
            before: None,
            limit: 1,
        })?;
        let response = host.history().query(&request).await.map_err(backend)?;
        let page: HistoryPage = serde_json::from_slice(&response)?;
        let turn = page.turns.first().ok_or("history page is empty")?;
        if !completed
            || answer.is_empty()
            || turn.assistant_text != answer
            || turn.task_id.as_deref() != Some(task_id)
            || turn.turn_id.as_deref() != Some(turn_id)
        {
            return Err("live gateway answer, terminal event and history did not align".into());
        }
        println!(
            "live_gateway_ok events={} answer_bytes={} history_bytes={} task_id={} turn_id={}",
            events.len(),
            answer.len(),
            turn.assistant_text.len(),
            task_id,
            turn_id
        );
        host.shutdown().await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    })
}
