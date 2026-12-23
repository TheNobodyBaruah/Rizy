//! Columnar files and queries over them (FR-4.5).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_store::{ContentHash, ContentStore, StoreError, TableWriter, query};
use serde_json::{Value, json};
use std::{path::Path, process::Command};

fn write(store: &ContentStore) -> ContentHash {
    let columns = [("target", "text"), ("pic50", "number"), ("row", "integer")];
    let mut table = TableWriter::new(store, &columns).unwrap();
    for start in [0, 500] {
        let row =
            |n| json!({ "target": format!("T{}", n % 2), "pic50": f64::from(n) / 100.0, "row": n });
        let rows: Vec<Value> = (start..start + 500).map(row).collect();
        table.write(&rows).unwrap();
    }
    table.finish().unwrap()
}

const SQL: &str = "SELECT target, max(pic50) AS best, count(*) AS rows FROM assay GROUP BY target ORDER BY target";

#[tokio::test]
async fn a_table_can_be_queried() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(dir.path()).unwrap();
    let table = write(&store);
    assert_eq!(table, write(&store), "the same rows have the same address");
    let rows = query(&store, &[("assay", table)], SQL).await.unwrap();
    let expected = [
        json!({ "target": "T0", "best": 9.98, "rows": 500 }),
        json!({ "target": "T1", "best": 9.99, "rows": 500 }),
    ];
    assert_eq!(rows, expected);
}

#[test]
fn a_row_that_does_not_fit_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(dir.path()).unwrap();
    for row in [
        json!({ "n": "twelve" }),
        json!({ "n": 1, "extra": 2 }),
        json!({ "m": 1 }),
    ] {
        let mut table = TableWriter::new(&store, &[("n", "integer")]).unwrap();
        assert!(table.write(std::slice::from_ref(&row)).is_err(), "{row}");
    }
    assert!(TableWriter::new(&store, &[("n", "colour")]).is_err());
}

#[tokio::test]
#[ignore = "started by another test"]
async fn queries_repeatedly() {
    let Ok(place) = std::env::var("RIZY_TABLE") else {
        return;
    };
    let (root, table) = place.split_once('|').unwrap();
    let store = ContentStore::open(Path::new(root)).unwrap();
    for _ in 0..20 {
        let rows = query(&store, &[("assay", table.parse().unwrap())], SQL)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
    }
}

#[test]
fn processes_query_one_file_at_the_same_time() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(dir.path()).unwrap();
    let place = format!("{}|{}", dir.path().display(), write(&store));
    let start = || {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["queries_repeatedly", "--exact", "--ignored"]);
        command.env("RIZY_TABLE", &place).spawn().unwrap()
    };
    for mut process in [start(), start(), start()] {
        assert!(process.wait().unwrap().success());
    }
}

#[tokio::test]
async fn a_query_can_only_read_its_own_tables() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(&dir.path().join("content")).unwrap();
    let table = write(&store);
    let file = store.file(table).unwrap();
    let copy = dir.path().join("copy.parquet");
    for sql in [
        format!("COPY assay TO '{}'", copy.display()),
        format!(
            "CREATE EXTERNAL TABLE other STORED AS PARQUET LOCATION '{}'",
            file.display()
        ),
        format!("SELECT * FROM '{}'", file.display()),
        "DROP TABLE assay".into(),
        "SET datafusion.execution.batch_size = 1".into(),
        "nonsense".into(),
    ] {
        let result = query(&store, &[("assay", table)], &sql).await;
        assert!(matches!(result, Err(StoreError::Table(_))), "{sql}");
    }
    assert!(!copy.exists());
}

#[tokio::test]
async fn an_answer_that_is_too_large_fails_instead_of_filling_the_memory() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(dir.path()).unwrap();
    let table = write(&store);
    let everything = "SELECT a.* FROM assay a CROSS JOIN assay b CROSS JOIN assay c";
    let error = query(&store, &[("assay", table)], everything)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("LIMIT"), "{error}");
}

#[tokio::test]
async fn the_usual_functions_are_there() {
    let dir = tempfile::tempdir().unwrap();
    let store = ContentStore::open(dir.path()).unwrap();
    let table = write(&store);
    let sql = "SELECT round(9 - log10(100.0), 1) AS p, lower(target) AS t, median(row) AS m FROM assay GROUP BY target ORDER BY target LIMIT 1";
    let rows = query(&store, &[("assay", table)], sql).await.unwrap();
    assert_eq!((&rows[0]["p"], &rows[0]["t"]), (&json!(7.0), &json!("t0")));
}
