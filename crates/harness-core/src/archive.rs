use harness_ai::ModelId;
use harness_ext::{Artefact, ToolOutput};
use harness_store::{ContentStore, Manifest, Origin, Record, StoreError};
use harness_types::Id;
use std::fmt::Write;

/// Where artefacts and their origins are kept (FR-4.6).
#[derive(Clone, Debug)]
pub struct Archive {
    /// The artefacts.
    pub content: ContentStore,
    /// Where they came from.
    pub manifest: Manifest,
}

/// The answer that asked for some tool calls.
#[derive(Clone, Copy)]
pub struct Asked<'a> {
    pub model: &'a ModelId,
    pub step: Id,
}

/// Records what a call made and tells the model the identifiers. The model and step come from the
/// agent, not from the tool. If something cannot be recorded the call fails, since a result
/// nobody can trace must not be used.
pub fn record(
    archive: Option<&Archive>,
    (tool, version): (&str, &str),
    asked: Asked<'_>,
    mut output: ToolOutput,
) -> ToolOutput {
    if output.is_error {
        output.artefacts.clear();
    }
    for artefact in &output.artefacts {
        let Some(archive) = archive else {
            return ToolOutput::error(
                "this made an artefact, but no archive is set up to record it",
            );
        };
        match add(archive, tool, version, asked, artefact) {
            Ok(id) => {
                let _ = write!(output.text, "\n[artefact {id}]");
            }
            Err(error) => {
                return ToolOutput::error(format!("the result could not be recorded: {error}"));
            }
        }
    }
    output
}

fn add(
    archive: &Archive,
    tool: &str,
    version: &str,
    asked: Asked<'_>,
    artefact: &Artefact,
) -> Result<harness_types::ContentHash, StoreError> {
    let record = Record {
        content: artefact.content,
        parents: artefact.parents.clone(),
        origin: Origin::Tool {
            tool: tool.into(),
            version: version.into(),
            settings: artefact.settings.clone(),
            model: asked.model.to_string(),
            step: asked.step,
            why: artefact.why.clone(),
        },
    };
    archive.manifest.add(&record, &archive.content)
}
