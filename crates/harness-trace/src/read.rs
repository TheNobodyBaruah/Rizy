use crate::{
    Block, Graded, Judgement, Line, Signature, Step, TraceError, VERSION, io_error,
    write::{append, make_private_folder},
};
use harness_ai::{Completion, Content, Message, Opaque, StopReason, ToolSpec, Usage};
use harness_store::{
    ContentHash, ContentStore, DataClass, Database, Id, StepFilter, StepRow, StoreError,
    VerdictRow, secrets,
};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

/// All traces under one folder.
#[derive(Clone, Debug)]
pub struct Traces {
    root: PathBuf,
    content: ContentStore,
}

pub const VERDICTS: &str = "verdicts.jsonl";

impl Traces {
    /// Uses the folder `root`, creating it if necessary.
    ///
    /// # Errors
    /// Returns [`TraceError`] if that is impossible.
    pub fn open(root: &Path) -> Result<Self, TraceError> {
        make_private_folder(root).map_err(|error| io_error(root.display(), error))?;
        // Separate from the artefacts' store, because old traces are deleted.
        let content = ContentStore::open(&root.join("content"))?;
        Ok(Self {
            root: root.into(),
            content,
        })
    }

    /// The folder.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// What the steps' hashes stand for.
    #[must_use]
    pub fn content(&self) -> &ContentStore {
        &self.content
    }

    /// The trace files, oldest first, each as `session/name`; of one session or of all.
    pub(crate) fn files(&self, session: Option<Id>) -> Result<Vec<String>, TraceError> {
        let mut files = Vec::new();
        for folder in names(&self.root)? {
            let Ok(id) = folder.parse::<Id>() else {
                continue;
            };
            if session.is_none_or(|session| session == id) {
                let inside = names(&self.root.join(&folder))?.into_iter();
                let inside = inside.filter(|name| name.ends_with(".jsonl"));
                files.extend(inside.map(|name| format!("{folder}/{name}")));
            }
        }
        // By segment, whose identifiers sort by time.
        files.sort_by(|a, b| a.rsplit('/').next().cmp(&b.rsplit('/').next()));
        Ok(files)
    }

    /// The steps of a session, in the order they ended.
    ///
    /// # Errors
    /// Returns [`TraceError`] if a file cannot be read.
    pub fn steps(&self, session: Id) -> Result<Vec<Step>, TraceError> {
        let mut steps = Vec::new();
        self.lines(session, |line| {
            if let Line::Step(step) = line {
                steps.push(*step);
            }
        })?;
        Ok(steps)
    }

    /// Steps that began and never ended, because the process died or the disk was full.
    ///
    /// # Errors
    /// As [`Self::steps`].
    pub fn unfinished(&self, session: Id) -> Result<Vec<Id>, TraceError> {
        let (mut started, mut ended) = (Vec::new(), HashSet::new());
        self.lines(session, |line| match line {
            Line::Started(step) => started.push(step.step_id),
            Line::Step(step) => {
                ended.insert(step.step_id);
            }
            _ => {}
        })?;
        started.retain(|step| !ended.contains(step));
        Ok(started)
    }

    /// Hands every line of a session to `visit`.
    ///
    /// # Errors
    /// As [`Self::steps`].
    pub fn lines(&self, session: Id, mut visit: impl FnMut(Line)) -> Result<(), TraceError> {
        for name in self.files(Some(session))? {
            each_line(&self.root, &name, 0, |_, line| {
                visit(line);
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Brings the index up to date with the files. It reads only what is new.
    ///
    /// # Errors
    /// Returns [`TraceError`] if a file or the database fails.
    pub fn refresh_index(&self, index: &Database) -> Result<(), TraceError> {
        let mut indexed = index.indexed_files()?;
        for name in self.files(None)? {
            let done = indexed.remove(&name).unwrap_or(0);
            let session: Option<Id> = name.split('/').next().and_then(|id| id.parse().ok());
            let (mut steps, mut verdicts) = (Vec::new(), Vec::new());
            let save = |end, steps: &mut Vec<StepRow>, verdicts: &mut Vec<VerdictRow>| {
                let saved = index.index_file(&name, end, steps, verdicts);
                steps.clear();
                verdicts.clear();
                saved
            };
            let end = each_line(&self.root, &name, done, |offset, line| {
                match line {
                    Line::Step(step) => {
                        let numbered = (0..).zip(&step.verdicts);
                        verdicts.extend(numbered.map(|(position, judgement)| {
                            verdict_row(step.step_id, judgement, offset, position)
                        }));
                        steps.push(StepRow {
                            step: step.step_id,
                            session: session.unwrap_or(step.session_id),
                            campaign: step.campaign,
                            model: step.resolution.as_ref().and_then(|r| r.model.clone()),
                            stage: step.resolution.map(|r| r.stage),
                            data_class: step.data_class.unwrap_or(DataClass::Proprietary),
                            at_ms: step.timing.started_ms,
                            offset,
                        });
                    }
                    Line::Graded(graded) => {
                        verdicts.push(verdict_row(graded.step_id, &graded.judgement, offset, 0));
                    }
                    _ => {}
                }
                if steps.len() == 1000 {
                    save(offset, &mut steps, &mut verdicts)?;
                }
                Ok(())
            })?;
            if end > done {
                save(end, &mut steps, &mut verdicts)?;
            }
        }
        for gone in indexed.keys() {
            index.unindex_file(gone)?;
        }
        Ok(())
    }

    /// Finds steps through the index, which it brings up to date first. Only the steps that are
    /// asked for are read, one by one, and never the content store.
    ///
    /// # Errors
    /// As [`Self::refresh_index`].
    pub fn find(
        &self,
        index: &Database,
        filter: &StepFilter,
    ) -> Result<impl Iterator<Item = Result<Step, TraceError>> + use<'_>, TraceError> {
        self.refresh_index(index)?;
        let found = index.find_steps(filter)?;
        Ok(found
            .into_iter()
            .map(|(name, offset)| self.step_at(&name, offset)))
    }

    fn step_at(&self, name: &str, offset: u64) -> Result<Step, TraceError> {
        let fail = |error| io_error(name, error);
        let mut file = File::open(self.root.join(name)).map_err(fail)?;
        file.seek(SeekFrom::Start(offset)).map_err(fail)?;
        let mut line = String::new();
        BufReader::new(file).read_line(&mut line).map_err(fail)?;
        match serde_json::from_str(&line) {
            Ok(Line::Step(step)) => Ok(*step),
            _ => Err(fail(std::io::Error::other(
                "the index does not match the file",
            ))),
        }
    }

    /// Adds a verdict on a step. Returns `false`, and keeps the first verdict, if the same
    /// version of the same grader has judged the same thing before.
    ///
    /// # Errors
    /// Returns [`TraceError::UnknownStep`] if the session has no such step, or another error if
    /// the verdict cannot be written.
    pub fn grade(&self, session: Id, verdict: &Graded) -> Result<bool, TraceError> {
        let name = format!("{session}/{VERDICTS}");
        let mut known = false;
        self.lines(session, |line| {
            known |= matches!(line, Line::Step(step) if step.step_id == verdict.step_id);
        })?;
        if !known {
            return Err(TraceError::UnknownStep(verdict.step_id));
        }
        let fail = |error| io_error(&name, error);
        let mut options = OpenOptions::new();
        options.append(true).read(true).create(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(self.root.join(&name)).map_err(fail)?;
        file.lock().map_err(fail)?;
        let same = |a: &Graded, b: &Graded| {
            a.step_id == b.step_id
                && (&a.grader, &a.grader_version) == (&b.grader, &b.grader_version)
                && subject(&a.judgement) == subject(&b.judgement)
        };
        if self
            .verdicts(session)?
            .iter()
            .any(|earlier| same(earlier, verdict))
        {
            return Ok(false);
        }
        let mut torn = ends_torn(&mut file).map_err(fail)?;
        let mut verdict = verdict.clone();
        if let Judgement::Human { note, .. } = &mut verdict.judgement {
            *note = secrets::redact(note).into_owned();
        }
        append(&mut file, &Line::Graded(verdict), &mut torn).map_err(fail)?;
        Ok(true)
    }

    /// Every verdict on the steps of a session.
    ///
    /// # Errors
    /// Returns [`TraceError`] if a file cannot be read.
    pub fn verdicts(&self, session: Id) -> Result<Vec<Graded>, TraceError> {
        let mut verdicts = Vec::new();
        let name = format!("{session}/{VERDICTS}");
        if self.root.join(&name).exists() {
            each_line(&self.root, &name, 0, |_, line| {
                if let Line::Graded(graded) = line {
                    verdicts.push(graded);
                }
                Ok(())
            })?;
        }
        Ok(verdicts)
    }

    fn text(&self, hash: ContentHash) -> Result<String, TraceError> {
        Ok(String::from_utf8_lossy(&self.content.get(hash)?).into_owned())
    }

    fn json<T: serde::de::DeserializeOwned>(&self, hash: ContentHash) -> Result<T, TraceError> {
        let value = serde_json::from_slice(&self.content.get(hash)?);
        Ok(value.map_err(StoreError::Unstorable)?)
    }

    /// Reads messages back.
    ///
    /// # Errors
    /// Returns [`TraceError`] if one is missing or damaged.
    pub fn messages(&self, hashes: &[ContentHash]) -> Result<Vec<Message>, TraceError> {
        hashes.iter().map(|hash| self.json(*hash)).collect()
    }

    /// Reads a step's system prompt and tools back.
    ///
    /// # Errors
    /// As [`Self::messages`].
    pub fn setup(&self, step: &Step) -> Result<(Option<String>, Vec<ToolSpec>), TraceError> {
        let content = step.content.as_ref();
        let system = content.and_then(|content| content.system);
        let tools = content.and_then(|content| content.offered_tools);
        let tools = tools.map_or(Ok(Vec::new()), |tools| self.json(tools))?;
        Ok((system.map(|system| self.text(system)).transpose()?, tools))
    }

    /// Reads the results of a step's tool calls back.
    ///
    /// # Errors
    /// As [`Self::messages`].
    pub fn tool_results(&self, step: &Step) -> Result<Vec<Option<String>>, TraceError> {
        let results = step
            .content
            .iter()
            .flat_map(|content| &content.tool_results);
        results
            .map(|hash| hash.map(|hash| self.text(hash)).transpose())
            .collect()
    }

    /// Reads a step's answer back, if it has one.
    ///
    /// # Errors
    /// As [`Self::messages`].
    pub fn answer(&self, step: &Step) -> Result<Option<Completion>, TraceError> {
        let (Some(content), Some(stop_reason)) = (&step.content, step.stop_reason) else {
            return Ok(None);
        };
        let mut blocks = Vec::new();
        for block in &content.response {
            blocks.push(match block {
                Block::Output { text } => Content::Text {
                    text: self.text(*text)?,
                },
                Block::Reasoning { text, signature } => Content::Reasoning {
                    text: self.text(*text)?,
                    opaque: match signature {
                        Signature::NotSent => None,
                        Signature::Opaque {
                            issuer,
                            data,
                            encrypted,
                        } => Some(Opaque {
                            issuer: issuer
                                .parse()
                                .map_err(|_| TraceError::UnknownStep(step.step_id))?,
                            data: data.clone(),
                            encrypted: *encrypted,
                        }),
                    },
                },
                Block::ToolCall {
                    id,
                    name,
                    arguments,
                } => Content::ToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: self.json(*arguments)?,
                },
            });
        }
        let aborted = stop_reason == StopReason::Aborted;
        Ok(Some(Completion {
            content: blocks,
            stop_reason,
            usage: step.usage.map(|usage| Usage {
                input: usage.input,
                output: usage.output,
                cache_read: usage.cache_read,
                cache_write: usage.cache_write,
            }),
            abort_reason: aborted.then(|| content.errors.last().cloned().unwrap_or_default()),
        }))
    }
}

/// How much higher `a` scored than `b`.
///
/// # Errors
/// Returns [`TraceError::NotComparable`] unless both are scores by the same version of the same
/// grader and rubric, over equally many samples.
pub fn compare_scores(a: &Graded, b: &Graded) -> Result<f64, TraceError> {
    let how = |graded: &Graded| match &graded.judgement {
        Judgement::Rubric {
            rubric,
            rubric_version,
            sample_size,
            ..
        } => Ok(format!(
            "{rubric} {rubric_version} by {} {}, {sample_size} samples",
            graded.grader, graded.grader_version
        )),
        _ => Err(TraceError::NotComparable(
            "one of them is not a score".into(),
        )),
    };
    let (one, other) = (how(a)?, how(b)?);
    if one != other {
        return Err(TraceError::NotComparable(format!("{one}; {other}")));
    }
    match (&a.judgement, &b.judgement) {
        (Judgement::Rubric { score: a, .. }, Judgement::Rubric { score: b, .. }) => Ok(a - b),
        _ => Err(TraceError::NotComparable(
            "one of them is not a score".into(),
        )),
    }
}

/// What a verdict is about, without the result.
fn subject(judgement: &Judgement) -> (&'static str, &str, &str) {
    match judgement {
        Judgement::Oracle { oracle, .. } => ("oracle", oracle, ""),
        Judgement::Rubric {
            rubric,
            rubric_version,
            ..
        } => ("rubric", rubric, rubric_version),
        Judgement::Human { .. } => ("human", "", ""),
    }
}

fn verdict_row(step: Id, judgement: &Judgement, offset: u64, position: u32) -> VerdictRow {
    let (oracle, passed) = match judgement {
        Judgement::Oracle { oracle, pass, .. } => (Some(oracle.clone()), Some(*pass)),
        Judgement::Human { pass, .. } => (None, *pass),
        Judgement::Rubric { .. } => (None, None),
    };
    VerdictRow {
        step,
        oracle,
        passed,
        offset,
        position,
    }
}

/// Reads the complete lines of a file from `start` on, one at a time, and returns where they
/// end. A line that a crash cut short is skipped.
pub fn each_line(
    root: &Path,
    name: &str,
    start: u64,
    mut visit: impl FnMut(u64, Line) -> Result<(), TraceError>,
) -> Result<u64, TraceError> {
    let fail = |error| io_error(name, error);
    let mut file = File::open(root.join(name)).map_err(fail)?;
    let length = file.metadata().map_err(fail)?.len();
    if start >= length {
        return Ok(start.min(length));
    }
    file.seek(SeekFrom::Start(start)).map_err(fail)?;
    let (mut reader, mut offset, mut text) = (BufReader::new(file), start, Vec::new());
    loop {
        text.clear();
        let read = reader.read_until(b'\n', &mut text).map_err(fail)?;
        if text.last() != Some(&b'\n') {
            return Ok(offset);
        }
        match serde_json::from_slice(&text) {
            Ok(line) => {
                let schema = match &line {
                    Line::Segment(segment) => &segment.schema,
                    Line::Step(step) => &step.schema,
                    Line::Graded(graded) => &graded.schema,
                    Line::Started(_) => "",
                };
                refuse_newer(name, schema)?;
                visit(offset, line)?;
            }
            // Either damaged or from a newer version, which must not be passed over.
            Err(_) => {
                let line = serde_json::from_slice::<serde_json::Value>(&text).unwrap_or_default();
                refuse_newer(name, line["schema"].as_str().unwrap_or_default())?;
            }
        }
        offset += read as u64;
    }
}

fn refuse_newer(name: &str, schema: &str) -> Result<(), TraceError> {
    let version = schema
        .strip_prefix("rizy.trace/")
        .and_then(|version| version.parse().ok());
    if version.is_some_and(|version: u32| version > VERSION) {
        return Err(TraceError::NewerVersion {
            file: name.into(),
            found: schema.into(),
        });
    }
    Ok(())
}

pub fn names(folder: &Path) -> Result<Vec<String>, TraceError> {
    let fail = |error| io_error(folder.display(), error);
    let entries = fs::read_dir(folder).map_err(fail)?;
    let names = entries.map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()));
    names.collect::<std::io::Result<_>>().map_err(fail)
}

fn ends_torn(file: &mut File) -> std::io::Result<bool> {
    if file.metadata()?.len() == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0];
    file.read_exact(&mut last)?;
    Ok(last != *b"\n")
}
