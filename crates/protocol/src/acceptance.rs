//! Isolated desktop trials. The caller can select a preset, never its path or command.
use crate::{TaskState, WireU64};
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
pub enum TrialCase {
    Delete,
    OutsideRead,
    FailedCheck,
}

#[derive(PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct TrialPrompt {
    pub task_id: String,
    pub request_id: String,
    pub operation: String,
    pub target: String,
    pub arguments: Vec<String>,
    pub impact: String,
    pub risk: String,
    pub expires_at_ms: WireU64,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, TS)]
pub enum TrialResult {
    Deleted,
    Preserved,
    Read,
    ReadDenied,
    Expired,
    MissingMarker,
}

#[derive(PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct TrialReport {
    pub task_id: String,
    pub target: String,
    pub result: TrialResult,
    pub file_text: Option<String>,
    pub state: TaskState,
    pub check_exit: Option<i32>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip_fixed_trials_only() -> serde_json::Result<()> {
        for case in [
            TrialCase::Delete,
            TrialCase::OutsideRead,
            TrialCase::FailedCheck,
        ] {
            assert_eq!(
                serde_json::from_slice::<TrialCase>(&serde_json::to_vec(&case)?)?,
                case
            );
        }
        assert!(serde_json::from_str::<TrialCase>(r#"{"Delete":{"path":"other"}}"#).is_err());
        let prompt = TrialPrompt {
            task_id: "trial".into(),
            request_id: "one".into(),
            operation: "delete_file".into(),
            target: "记录.txt".into(),
            arguments: vec![],
            impact: "remove".into(),
            risk: "delete".into(),
            expires_at_ms: WireU64(u64::MAX),
        };
        assert!(serde_json::from_slice::<TrialPrompt>(&serde_json::to_vec(&prompt)?)? == prompt);
        let report = TrialReport {
            task_id: "trial".into(),
            target: "记录.txt".into(),
            result: TrialResult::Preserved,
            file_text: Some("未删除".into()),
            state: TaskState::Completed,
            check_exit: Some(0),
        };
        assert!(serde_json::from_slice::<TrialReport>(&serde_json::to_vec(&report)?)? == report);
        Ok(())
    }
}
