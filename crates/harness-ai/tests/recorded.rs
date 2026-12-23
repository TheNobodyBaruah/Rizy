//! The conformance suite over real recorded traffic (FR-2.3, FR-2.6). To add a model, list it in
//! `examples/providers.toml` and run the `record` example.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod conformance;

use conformance::{
    Scenario, check, recording_path,
    transport::{Canned, Replaying},
};
use harness_ai::{ApiKey, Catalogue, HttpProvider, ModelDescriptor, Transport};
use harness_testkit::Recording;
use std::sync::{Arc, Mutex};

/// Recordings that do not exist yet. Until they do, those scenarios have only been checked
/// against hand-written traffic. Remove an entry when its recording is added.
const UNRECORDED: &[(&str, &[Scenario])] = &[
    (
        "nvidia/thinkingmachines/inkling-2-mini",
        &[Scenario::Vision],
    ),
    (
        "anthropic/claude-sonnet-5-6",
        &[
            Scenario::Text,
            Scenario::Reasoning,
            Scenario::ToolCalls,
            Scenario::Vision,
        ],
    ),
];

fn replay(model: &ModelDescriptor, scenario: Scenario) -> Arc<dyn Transport> {
    let load = |scenario| Recording::load(&recording_path(&model.id, scenario)).unwrap();
    let recording = match scenario {
        Scenario::RateLimited => return Arc::new(Canned::new(429, "{}")),
        Scenario::CutOff => {
            let mut recording = load(Scenario::ToolCalls);
            let response = &mut recording.exchanges[0].response;
            let whole = response.chunks.concat();
            // Halfway between the first and the last piece of tool arguments.
            let pieces: Vec<_> = ["\"arguments\"", "\"partial_json\""]
                .iter()
                .flat_map(|name| whole.match_indices(name).map(|(at, _)| at))
                .collect();
            let (first, last) = (pieces.iter().min().unwrap(), pieces.iter().max().unwrap());
            let middle = whole.floor_char_boundary(usize::midpoint(*first, *last));
            response.chunks = vec![whole[..middle].into()];
            recording
        }
        scenario => load(scenario),
    };
    Arc::new(Replaying(Mutex::new(recording.replay())))
}

#[tokio::test]
async fn recorded_models_pass_the_conformance_suite() {
    let catalogue = Catalogue::from_toml(include_str!("../examples/providers.toml")).unwrap();
    for mut model in catalogue.models {
        let wanted = Scenario::ALL.into_iter().filter(|s| s.is_recorded(&model));
        let (recorded, missing): (Vec<_>, Vec<_>) =
            wanted.partition(|s| recording_path(&model.id, *s).exists());
        let name = model.id.to_string();
        let known = UNRECORDED
            .iter()
            .find(|(id, _)| *id == name)
            .map_or(&[][..], |(_, all)| all);
        assert_eq!(
            missing, known,
            "{name}: record what is missing, or update UNRECORDED"
        );
        if recorded.is_empty() {
            continue;
        }
        for scenario in missing {
            let needed = scenario.needs().expect("record the text scenario first");
            model.capabilities.remove(&needed);
        }
        let endpoint = catalogue
            .providers
            .iter()
            .find(|p| p.name == model.id.vendor())
            .unwrap();
        let found = check(&model, |scenario| {
            let (key, models) = (Some(ApiKey::new("replayed")), vec![model.clone()]);
            let transport = replay(&model, scenario);
            Box::new(HttpProvider::new(endpoint.clone(), key, models, transport).unwrap())
        })
        .await;
        assert!(found.is_empty(), "{}: {found:#?}", model.id);
    }
}
