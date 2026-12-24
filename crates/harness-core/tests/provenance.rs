//! Recording where tool results come from (FR-4.6).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use harness_core::{Archive, EventKind, Outcome};
use harness_ext::{Artefact, ToolOutput};
use harness_store::{ContentHash, ContentStore, Manifest, Origin, Record};
use serde_json::json;
use tempfile::TempDir;

fn archive() -> (TempDir, Archive) {
    let dir = tempfile::tempdir().unwrap();
    let content = ContentStore::open(&dir.path().join("content")).unwrap();
    let manifest = Manifest::open(&dir.path().join("manifest")).unwrap();
    (dir, Archive { content, manifest })
}

/// Makes one artefact out of `parent`.
fn maker(archive: &Archive, parent: ContentHash) -> Fake {
    let content = archive.content.put(b"ranking").unwrap();
    fake("rank", move |_, _| async move {
        let (settings, why) = (json!({ "top": 5 }), "to pick five".into());
        let artefact = Artefact {
            content,
            parents: vec![parent],
            settings,
            why,
        };
        Ok(ToolOutput::text("ranked").with_artefact(artefact))
    })
}

fn last_result(rig: &Rig) -> String {
    let transcript = rig.transcript();
    transcript[transcript.len() - 2].clone()
}

#[tokio::test]
async fn a_result_names_the_model_and_turn_that_asked_for_it() {
    let (_dir, archive) = archive();
    let content = archive.content.put(b"assay").unwrap();
    let origin = Origin::Source {
        from: "the user".into(),
    };
    let raw = Record {
        content,
        parents: vec![],
        data_class: None,
        origin,
    };
    let raw = archive.manifest.add(&raw, &archive.content).unwrap();
    let tools = vec![maker(&archive, raw)];
    let kept = archive.clone();
    let mut rig = rig_with(
        vec![Step::Calls(vec![("rank", n(1))])],
        tools,
        "",
        |config| {
            config.archive = Some(kept);
        },
    );
    assert_eq!(rig.run("go").await, Outcome::Done);
    let result = last_result(&rig);
    let id = result
        .split("[artefact ")
        .nth(1)
        .and_then(|rest| rest.strip_suffix(']'));
    let lineage = archive
        .manifest
        .lineage(id.expect(&result).parse().unwrap())
        .unwrap();
    assert_eq!(lineage[1].0, raw);
    let events = rig.drain();
    let started = events.iter().find_map(|event| match event.kind {
        EventKind::TurnStarted { step, .. } => Some(step),
        _ => None,
    });
    let asked = rig.provider.request(0).model.to_string();
    let Origin::Tool {
        tool,
        version,
        settings,
        model,
        step,
        why,
    } = &lineage[0].1.origin
    else {
        panic!()
    };
    assert_eq!(
        (tool.as_str(), version.as_str(), why.as_str()),
        ("rank", "1.2.0", "to pick five")
    );
    assert_eq!(
        (model, Some(*step), settings),
        (&asked, started, &json!({ "top": 5 }))
    );
}

#[tokio::test]
async fn a_result_that_cannot_be_traced_is_not_used() {
    let (_dir, archive) = archive();
    let unknown = ContentHash::of(b"from nowhere");
    for archive_set in [true, false] {
        let tools = vec![maker(&archive, unknown)];
        let kept = archive_set.then(|| archive.clone());
        let mut rig = rig_with(
            vec![Step::Calls(vec![("rank", n(1))])],
            tools,
            "",
            |config| {
                config.archive = kept;
            },
        );
        rig.run("go").await;
        let result = last_result(&rig);
        assert!(
            result.starts_with("error: ") && !result.contains("ranked"),
            "{result}"
        );
    }
}

#[tokio::test]
async fn what_a_failed_call_made_is_not_recorded() {
    let (dir, archive) = archive();
    let content = archive.content.put(b"half").unwrap();
    let fails = fake("fails", move |_, _| async move {
        let (settings, why) = (json!({}), "to try".into());
        let artefact = Artefact {
            content,
            parents: vec![],
            settings,
            why,
        };
        Ok(ToolOutput::error("ran out of memory").with_artefact(artefact))
    });
    let mut rig = rig_with(
        vec![Step::Calls(vec![("fails", n(1))])],
        vec![fails],
        "",
        |config| {
            config.archive = Some(archive);
        },
    );
    rig.run("go").await;
    assert_eq!(last_result(&rig), "error: ran out of memory");
    assert_eq!(
        std::fs::read_dir(dir.path().join("manifest"))
            .unwrap()
            .count(),
        0
    );
}

/// Otherwise something secret would be published under another name.
#[tokio::test]
async fn a_result_is_as_sensitive_as_what_it_was_made_from() {
    use harness_store::DataClass::{self, *};
    for (parent, session, result) in [
        (Some(Public), Some(Public), Some(Public)),
        (Some(Internal), Some(Public), Some(Internal)),
        (Some(Proprietary), Some(Public), Some(Proprietary)),
        (Some(Public), Some(Proprietary), Some(Proprietary)),
        (Some(Proprietary), None, Some(Proprietary)),
        (None, Some(Public), None),
        (Some(Public), None, None),
    ] {
        let _: Option<DataClass> = result;
        let (_dir, archive) = archive();
        let raw = Record {
            content: archive.content.put(b"assay").unwrap(),
            parents: vec![],
            data_class: parent,
            origin: Origin::Source {
                from: "the user".into(),
            },
        };
        let raw = archive.manifest.add(&raw, &archive.content).unwrap();
        let (tools, kept) = (vec![maker(&archive, raw)], archive.clone());
        let steps = vec![Step::Calls(vec![("rank", n(1))])];
        let mut rig = rig_with(steps, tools, "", |config| {
            config.archive = Some(kept);
            config.data_class = session;
        });
        assert_eq!(rig.run("go").await, Outcome::Done);
        let said = last_result(&rig);
        let id = said.split("[artefact ").nth(1).expect(&said);
        let id = id.strip_suffix(']').unwrap().parse().unwrap();
        let record = archive.manifest.get(id).unwrap();
        assert_eq!(record.data_class, result, "{parent:?} in {session:?}");
    }
}
