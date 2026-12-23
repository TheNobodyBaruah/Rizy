use crate::{
    Level, Line, Segment, Started, Step, TraceError, VERSION, io_error,
    prune::shared_lock,
    read::{Traces, each_line},
};
use harness_store::Id;
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

/// Writes one segment of a session's trace. Lines are only ever added.
#[derive(Debug)]
pub struct SegmentWriter {
    name: String,
    file: File,
    session: Id,
    level: Level,
    /// Every step of the session that has a line.
    known: HashSet<Id>,
    /// Whether the last write failed, so the file may not end with a line break.
    torn: bool,
}

impl SegmentWriter {
    /// Starts a new file for `session`. `reason` says why it starts here.
    ///
    /// # Errors
    /// Returns [`TraceError`] if it cannot be written, or an earlier one cannot be read.
    pub fn create(
        traces: &Traces,
        session: Id,
        level: Level,
        reason: &str,
    ) -> Result<Self, TraceError> {
        let _lock = shared_lock(traces)?;
        let mut known = HashSet::new();
        for name in traces.files(Some(session))? {
            each_line(traces.root(), &name, 0, |_, line| {
                if let Line::Started(started) = line {
                    known.insert(started.step_id);
                }
                Ok(())
            })?;
        }
        let name = format!("{session}/{}.jsonl", Id::generate());
        let path = traces.root().join(&name);
        let fail = |error| io_error(&name, error);
        make_private_folder(&traces.root().join(session.to_string())).map_err(fail)?;
        let mut options = OpenOptions::new();
        options.append(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path).map_err(fail)?;
        // Marks it as being written, for as long as this process lives.
        file.lock_shared().map_err(fail)?;
        let mut writer = Self {
            name,
            file,
            session,
            level,
            known,
            torn: false,
        };
        writer.write(&Line::Segment(Segment {
            schema: schema(),
            session_id: session,
            level,
            reason: reason.into(),
            started_ms: now_ms(),
        }))?;
        Ok(writer)
    }

    /// Notes that a step begins.
    ///
    /// # Errors
    /// Returns [`TraceError::DuplicateStep`] if there is such a step,
    /// [`TraceError::UnknownParent`] if its parent has no line in this session's trace,
    /// or [`TraceError::Io`] if it cannot be written.
    pub fn start(&mut self, step: Id, parent: Option<Id>) -> Result<(), TraceError> {
        if let Some(parent) = parent.filter(|parent| !self.known.contains(parent)) {
            return Err(TraceError::UnknownParent { step, parent });
        }
        if self.known.contains(&step) {
            return Err(TraceError::DuplicateStep(step));
        }
        self.write(&Line::Started(Started {
            step_id: step,
            parent_step_id: parent,
        }))?;
        self.known.insert(step);
        Ok(())
    }

    /// Writes a step that has started.
    ///
    /// # Errors
    /// Returns [`TraceError`] if the step or its parent never started, if it holds more or less
    /// than this segment's level, or if it cannot be written.
    pub fn finish(&mut self, step: &Step) -> Result<(), TraceError> {
        let id = step.step_id;
        if !self.known.contains(&id) || step.session_id != self.session {
            return Err(TraceError::UnknownStep(id));
        }
        if let Some(parent) = step
            .parent_step_id
            .filter(|parent| !self.known.contains(parent))
        {
            return Err(TraceError::UnknownParent { step: id, parent });
        }
        if step.trace_level != self.level || !step.fits_level() {
            return Err(TraceError::WrongLevel(id));
        }
        self.write(&Line::Step(Box::new(step.clone())))
    }

    pub(crate) fn knows(&self, step: Id) -> bool {
        self.known.contains(&step)
    }

    pub(crate) fn level(&self) -> Level {
        self.level
    }

    fn write(&mut self, line: &Line) -> Result<(), TraceError> {
        append(&mut self.file, line, &mut self.torn).map_err(|error| io_error(&self.name, error))
    }
}

/// Adds a line in one write. If only part of it gets there, the next line starts with a line
/// break, so that no other line is harmed.
pub fn append(file: &mut File, line: &Line, torn: &mut bool) -> std::io::Result<()> {
    let mut text = serde_json::to_vec(line)?;
    text.push(b'\n');
    if std::mem::replace(torn, true) {
        text.insert(0, b'\n');
    }
    file.write_all(&text)?;
    *torn = false;
    Ok(())
}

pub fn make_private_folder(folder: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)
}

pub fn schema() -> String {
    format!("rizy.trace/{VERSION}")
}

pub fn now_ms() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}
