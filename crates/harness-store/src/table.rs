use crate::{ContentStore, StoreError};
use arrow::{
    datatypes::{DataType, Field, Schema},
    json::{ArrayWriter, ReaderBuilder},
};
use datafusion::{
    execution::{context::SQLOptions, runtime_env::RuntimeEnvBuilder},
    parquet::arrow::ArrowWriter,
    prelude::{ParquetReadOptions, SessionConfig, SessionContext},
};
use futures::StreamExt;
use harness_types::ContentHash;
use serde_json::Value;
use std::{fmt::Display, sync::Arc};
use tempfile::NamedTempFile;

/// The most memory one query may use. Larger ones fail instead of taking the machine down.
const QUERY_BYTES: usize = 1 << 30;

/// The most an answer may hold. The engine does not count finished rows as its own memory.
const ANSWER_BYTES: usize = 64 << 20;

/// Writes rows to a new columnar file, which becomes part of the content store when finished and
/// never changes after that.
pub struct TableWriter {
    store: ContentStore,
    schema: Arc<Schema>,
    writer: ArrowWriter<NamedTempFile>,
}

impl TableWriter {
    /// Starts a table with these columns. A column holds `text`, `integer`, `number` or
    /// `boolean`, and any of its values can be absent.
    ///
    /// # Errors
    /// Returns [`StoreError`] for another type, or if the file cannot be written.
    pub fn new(store: &ContentStore, columns: &[(&str, &str)]) -> Result<Self, StoreError> {
        let field = |(name, kind): &(&str, &str)| {
            let kind = match *kind {
                "text" => DataType::Utf8,
                "integer" => DataType::Int64,
                "number" => DataType::Float64,
                "boolean" => DataType::Boolean,
                other => return Err(StoreError::Table(format!("unknown type {other:?}"))),
            };
            Ok(Field::new(*name, kind, true))
        };
        let fields = columns.iter().map(field).collect::<Result<Vec<_>, _>>()?;
        let schema = Arc::new(Schema::new(fields));
        let writer = ArrowWriter::try_new(store.temporary()?, Arc::clone(&schema), None);
        Ok(Self {
            store: store.clone(),
            schema,
            writer: writer.map_err(failed)?,
        })
    }

    /// Adds rows, each an object. Memory use does not grow with the number of calls.
    ///
    /// # Errors
    /// Returns [`StoreError::Table`] if a row does not fit the columns.
    pub fn write(&mut self, rows: &[Value]) -> Result<(), StoreError> {
        let mut decoder = ReaderBuilder::new(Arc::clone(&self.schema))
            .with_strict_mode(true)
            .with_batch_size(rows.len().max(1))
            .build_decoder()
            .map_err(failed)?;
        decoder.serialize(rows).map_err(failed)?;
        if let Some(batch) = decoder.flush().map_err(failed)? {
            self.writer.write(&batch).map_err(failed)?;
        }
        // Row groups are held in memory until they are complete.
        if self.writer.in_progress_size() > 64 << 20 {
            self.writer.flush().map_err(failed)?;
        }
        Ok(())
    }

    /// Completes the table and returns its address.
    ///
    /// # Errors
    /// Returns [`StoreError`] if it cannot be written.
    pub fn finish(self) -> Result<ContentHash, StoreError> {
        let file = self.writer.into_inner().map_err(failed)?;
        self.store.put_file(file.path())
    }
}

/// Answers a SQL query over tables in the content store, each under a name of the caller's
/// choice. It runs in this process's memory and locks nothing. The query can read these tables
/// and nothing else, so it may come from a model.
///
/// # Errors
/// Returns [`StoreError`] if a table is damaged or the query is wrong, too large, or not a query.
pub async fn query(
    store: &ContentStore,
    tables: &[(&str, ContentHash)],
    sql: &str,
) -> Result<Vec<Value>, StoreError> {
    let runtime = RuntimeEnvBuilder::new().with_memory_limit(QUERY_BYTES, 1.0);
    let runtime = runtime.build_arc().map_err(failed)?;
    let context = SessionContext::new_with_config_rt(SessionConfig::new(), runtime);
    for (name, hash) in tables {
        let path = store.file(*hash)?;
        // Files in the store have no extension.
        let options = ParquetReadOptions::default().file_extension("");
        let path = path.to_string_lossy();
        context
            .register_parquet(*name, path, options)
            .await
            .map_err(failed)?;
    }
    let read_only = SQLOptions::new()
        .with_allow_ddl(false)
        .with_allow_dml(false)
        .with_allow_statements(false);
    let frame = context
        .sql_with_options(sql, read_only)
        .await
        .map_err(failed)?;
    let mut stream = frame.execute_stream().await.map_err(failed)?;
    let (mut batches, mut size) = (Vec::new(), 0);
    while let Some(batch) = stream.next().await {
        let batch = batch.map_err(failed)?;
        size += batch.get_array_memory_size();
        if size > ANSWER_BYTES {
            let limit = ANSWER_BYTES >> 20;
            return Err(StoreError::Table(format!(
                "the answer is larger than {limit} MB; add a LIMIT, or summarise in the query"
            )));
        }
        batches.push(batch);
    }
    let mut writer = ArrayWriter::new(Vec::new());
    writer
        .write_batches(&batches.iter().collect::<Vec<_>>())
        .map_err(failed)?;
    writer.finish().map_err(failed)?;
    let text = writer.into_inner();
    if text.is_empty() {
        Ok(Vec::new())
    } else {
        Ok(serde_json::from_slice(&text)?)
    }
}

fn failed(error: impl Display) -> StoreError {
    StoreError::Table(error.to_string())
}
