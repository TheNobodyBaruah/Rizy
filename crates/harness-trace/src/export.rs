use crate::{Exit, Judgement, Step, TraceConfig, TraceError, Traces};
use harness_store::{ContentHash, ContentStore, DataClass, Database, Id, StepFilter, TableWriter};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const COLUMNS: &[(&str, &str)] = &[
    ("step", "text"),
    ("parent", "text"),
    ("session", "text"),
    ("branch", "text"),
    ("campaign", "text"),
    ("turn", "integer"),
    ("agent", "text"),
    ("role", "text"),
    ("depth", "integer"),
    ("stage", "text"),
    ("model", "text"),
    ("scope", "text"),
    ("result", "text"),
    ("stop_reason", "text"),
    ("input_tokens", "integer"),
    ("output_tokens", "integer"),
    ("cache_read_tokens", "integer"),
    ("cache_write_tokens", "integer"),
    ("usd", "number"),
    ("started_ms", "integer"),
    ("first_token_ms", "integer"),
    ("total_ms", "integer"),
    ("tool_calls", "integer"),
    ("tool_errors", "integer"),
    ("oracles_failed", "integer"),
    ("data_class", "text"),
    ("level", "text"),
    ("replay_mode", "text"),
    ("replayed_model", "text"),
];

const ROWS_AT_ONCE: usize = 500;

impl Traces {
    /// Writes the steps that `filter` finds to a columnar file in `target`, one row each and
    /// without content. `declared` says how sensitive the export may be.
    ///
    /// # Errors
    /// Returns [`TraceError::TooSensitive`] and writes nothing if a step is more sensitive than
    /// that. A step without a class counts as proprietary.
    pub fn export(
        &self,
        config: &TraceConfig,
        index: &Database,
        filter: &StepFilter,
        declared: DataClass,
        target: &ContentStore,
    ) -> Result<ContentHash, TraceError> {
        if declared > config.export_class {
            let allowed = config.export_class;
            return Err(TraceError::ExportNotAllowed { allowed, declared });
        }
        let mut table = TableWriter::new(target, COLUMNS)?;
        let mut rows = Vec::with_capacity(ROWS_AT_ONCE);
        // One session at a time: the steps of a session follow one another.
        let mut last: Option<(Id, HashMap<Id, HashSet<String>>)> = None;
        for step in self.find(index, filter)? {
            let step = step?;
            let class = step.data_class.unwrap_or(DataClass::Proprietary);
            if class > declared {
                return Err(TraceError::TooSensitive {
                    step: step.step_id,
                    class,
                    declared,
                });
            }
            if last
                .as_ref()
                .is_none_or(|(session, _)| *session != step.session_id)
            {
                last = Some((step.session_id, self.failed_oracles(step.session_id)?));
            }
            let mut oracles: HashSet<_> = step.verdicts.iter().filter_map(failed).collect();
            let graded = last
                .iter()
                .filter_map(|(_, found)| found.get(&step.step_id));
            oracles.extend(graded.flatten().map(String::as_str));
            rows.push(row(&step, oracles.len()));
            if rows.len() == ROWS_AT_ONCE {
                table.write(&rows)?;
                rows.clear();
            }
        }
        table.write(&rows)?;
        Ok(table.finish()?)
    }

    fn failed_oracles(&self, session: Id) -> Result<HashMap<Id, HashSet<String>>, TraceError> {
        let mut failures: HashMap<Id, HashSet<String>> = HashMap::new();
        for graded in self.verdicts(session)? {
            if let Some(oracle) = failed(&graded.judgement) {
                failures
                    .entry(graded.step_id)
                    .or_default()
                    .insert(oracle.into());
            }
        }
        Ok(failures)
    }
}

/// The oracle that the step failed.
fn failed(judgement: &Judgement) -> Option<&str> {
    match judgement {
        Judgement::Oracle {
            oracle,
            pass: false,
            ..
        } => Some(oracle),
        _ => None,
    }
}

fn row(step: &Step, oracles_failed: usize) -> Value {
    let resolution = step.resolution.as_ref();
    let usage = step.usage;
    json!({
        "step": step.step_id.to_string(),
        "parent": step.parent_step_id.map(|id| id.to_string()),
        "session": step.session_id.to_string(),
        "branch": step.branch,
        "campaign": step.campaign,
        "turn": step.turn,
        "agent": step.agent.id.to_string(),
        "role": step.agent.role,
        "depth": step.agent.depth,
        "stage": resolution.map(|r| &r.stage),
        "model": resolution.and_then(|r| r.model.as_ref()),
        "scope": resolution.and_then(|r| r.winning_scope.as_ref()),
        "result": step.result,
        "stop_reason": step.stop_reason,
        "input_tokens": usage.map(|u| u.input),
        "output_tokens": usage.map(|u| u.output),
        "cache_read_tokens": usage.map(|u| u.cache_read),
        "cache_write_tokens": usage.map(|u| u.cache_write),
        "usd": step.usd,
        "started_ms": step.timing.started_ms,
        "first_token_ms": step.timing.first_token_ms,
        "total_ms": step.timing.total_ms,
        "tool_calls": step.tools.len(),
        "tool_errors": step.tools.iter().filter(|tool| tool.exit != Exit::Ok).count(),
        "oracles_failed": oracles_failed,
        "data_class": step.data_class,
        "level": step.trace_level,
        "replay_mode": step.replayed.as_ref().map(|replayed| replayed.mode),
        "replayed_model": step.replayed.as_ref().and_then(|replayed| replayed.model.as_ref()),
    })
}
