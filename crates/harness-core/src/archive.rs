use harness_ai::ModelId;
use harness_ext::{Artefact, ToolOutput};
use harness_store::{ContentStore, Manifest, Origin, Record, StoreError};
use harness_types::{ContentHash, DataClass, Id};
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
    /// How sensitive the session is.
    pub data_class: Option<DataClass>,
}

/// Records what a call made and tells the model the identifiers. The model and step come from the
/// agent, not from the tool. If something cannot be recorded the call fails, since a result
/// nobody can trace must not be used. Also returns the identifiers.
pub fn record(
    archive: Option<&Archive>,
    (tool, version): (&str, &str),
    asked: Asked<'_>,
    mut output: ToolOutput,
) -> (ToolOutput, Vec<ContentHash>) {
    let mut written = Vec::new();
    if output.is_error {
        output.artefacts.clear();
    }
    for artefact in &output.artefacts {
        let Some(archive) = archive else {
            let problem = "this made an artefact, but no archive is set up to record it";
            return (ToolOutput::error(problem), written);
        };
        match add(archive, tool, version, asked, artefact) {
            Ok(id) => {
                written.push(id);
                let _ = write!(output.text, "\n[artefact {id}]");
            }
            Err(error) => {
                let problem = format!("the result could not be recorded: {error}");
                return (ToolOutput::error(problem), written);
            }
        }
    }
    (output, written)
}

fn add(
    archive: &Archive,
    tool: &str,
    version: &str,
    asked: Asked<'_>,
    artefact: &Artefact,
) -> Result<ContentHash, StoreError> {
    let mut classes = vec![asked.data_class];
    for parent in &artefact.parents {
        classes.push(archive.manifest.get(*parent)?.data_class);
    }
    let record = Record {
        content: artefact.content,
        parents: artefact.parents.clone(),
        data_class: DataClass::of_all(classes),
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
