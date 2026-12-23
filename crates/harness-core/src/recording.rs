//! How the agent's own terms are recorded (FR-5.2).

use crate::Outcome;
use harness_route::Decision;
use harness_trace::{self as trace, Considered, Resolution, Skipped, TraceError};
use serde::Serialize;

/// The name that a value has in files.
pub fn name(value: impl Serialize) -> String {
    let value = serde_json::to_value(value).unwrap_or_default();
    value.as_str().unwrap_or_default().into()
}

pub fn resolution(decision: &Decision) -> Resolution {
    let choice = decision.outcome.as_ref().ok();
    let considered = decision
        .considered
        .iter()
        .map(|(scope, result)| Considered {
            scope: name(scope),
            result: result.clone(),
        });
    let skipped = decision.skipped.iter().map(|(rule, reason)| Skipped {
        rule: rule.clone(),
        reason: reason.clone(),
    });
    Resolution {
        stage: decision.stage.clone(),
        required: decision.require.iter().map(ToString::to_string).collect(),
        model: choice.map(|choice| choice.model.to_string()),
        winning_scope: choice.map(|choice| name(choice.scope)),
        winning_rule: choice.and_then(|choice| choice.rule.clone()),
        applied_rule: decision.rule.clone(),
        considered: considered.collect(),
        skipped: skipped.collect(),
        reason: choice.map(|choice| choice.reason.clone()),
        downgraded_from: choice.and_then(|choice| choice.downgraded_from.clone()),
        refused: decision.outcome.as_ref().err().map(ToString::to_string),
    }
}

/// How a step ended, for the record.
pub fn ending<T>(result: &Result<T, Outcome>) -> trace::Outcome {
    match result {
        Ok(_) => trace::Outcome::Answered,
        Err(Outcome::Cancelled) => trace::Outcome::Cancelled,
        Err(Outcome::Refused(_) | Outcome::BudgetSpent { .. }) => trace::Outcome::Refused,
        Err(_) => trace::Outcome::Failed,
    }
}

pub fn unrecorded(error: &TraceError) -> Outcome {
    let reason = format!("the step could not be recorded: {error}");
    Outcome::Failed { reason }
}
