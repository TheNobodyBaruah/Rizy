//! Both wire formats, against traffic written by hand from each provider's documentation.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod conformance;

use conformance::{
    Scenario, check,
    transport::{Canned, Recorder, Replaying},
};
use harness_ai::{
    ApiKey, Capability, Catalogue, Completion, Content, HttpProvider, Message, ModelDescriptor,
    ModelId, Opaque, Provider, ProviderError, Request, Role, SseReader, StopReason, Transport,
    Usage, compile,
};
use harness_testkit::Recording;
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;

const CONFIG: &str = r#"
[[provider]]
name = "nim"
format = "openai_compatible"
base_url = "https://nim.test/v1"
api_key_env = "NIM_KEY"

[[provider]]
name = "anthropic"
format = "anthropic"
base_url = "https://anthropic.test/v1"

[[model]]
id = "nim/lab/model"
capabilities = ["tools", "vision", "reasoning"]
context_window = 1000
usd_per_mtok_in = 0
usd_per_mtok_out = 0

[[model]]
id = "anthropic/model"
capabilities = ["tools", "vision", "reasoning", "reasoning_opaque", "prompt_caching"]
context_window = 1000
usd_per_mtok_in = 0
usd_per_mtok_out = 0
"#;

const VENDORS: [&str; 2] = ["nim", "anthropic"];

fn model(vendor: &str) -> ModelDescriptor {
    let models = Catalogue::from_toml(CONFIG).unwrap().models;
    models
        .into_iter()
        .find(|m| m.id.vendor() == vendor)
        .unwrap()
}

fn provider(model: &ModelDescriptor, transport: Arc<Canned>) -> HttpProvider {
    let endpoints = Catalogue::from_toml(CONFIG).unwrap().providers;
    let endpoint = endpoints
        .into_iter()
        .find(|e| e.name == model.id.vendor())
        .unwrap();
    HttpProvider::new(
        endpoint,
        Some(ApiKey::new("k3y")),
        vec![model.clone()],
        transport,
    )
    .unwrap()
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("event: x\ndata: {e}\n\n"))
        .collect()
}

fn openai(scenario: Scenario) -> String {
    let delta = |d: Value| json!({"choices": [{"index": 0, "delta": d, "finish_reason": null}]});
    let finish = |r: &str| json!({"choices": [{"index": 0, "delta": {}, "finish_reason": r}]});
    let call = |i: u32, id: &str, args: &str| {
        delta(json!({"tool_calls": [{
            "index": i, "id": id, "type": "function", "function": {"name": "get_weather", "arguments": args}
        }]}))
    };
    let args = |i: u32, a: &str| {
        delta(json!({"tool_calls": [{"index": i, "function": {"arguments": a}}]}))
    };
    let usage = json!({"choices": [], "usage": {
        "prompt_tokens": 12, "completion_tokens": 7, "prompt_tokens_details": {"cached_tokens": 4}
    }});
    let mut events = vec![delta(json!({"role": "assistant", "content": ""}))];
    if scenario == Scenario::Reasoning {
        events.extend(["7 x ", "143"].map(|t| delta(json!({"reasoning_content": t}))));
    }
    if matches!(scenario, Scenario::ToolCalls | Scenario::CutOff) {
        events.push(call(0, "functions.get_weather:0", ""));
        events.push(args(0, "{\"city\":\"Guwa"));
        if scenario == Scenario::CutOff {
            return sse(&events);
        }
        events.push(args(0, "hati\",\"unit\":\"C\"}"));
        events.push(call(1, "functions.get_weather:1", "{\"city\":\"Oslo\","));
        events.push(args(1, "\"unit\":\"C\"}"));
        // NIM documents only "stop" and "length", even after tool calls.
        events.push(finish("stop"));
    } else {
        events.extend(["caf\u{e9} ", "\u{1F600}"].map(|t| delta(json!({"content": t}))));
        events.push(finish("stop"));
    }
    events.push(usage);
    sse(&events) + "data: [DONE]\n\n"
}

fn anthropic(scenario: Scenario) -> String {
    let start =
        |i: u32, b: Value| json!({"type": "content_block_start", "index": i, "content_block": b});
    let delta = |i: u32, d: Value| json!({"type": "content_block_delta", "index": i, "delta": d});
    let stop = |i: u32| json!({"type": "content_block_stop", "index": i});
    let tool = |i: u32, id: &str| {
        start(
            i,
            json!({"type": "tool_use", "id": id, "name": "get_weather", "input": {}}),
        )
    };
    let args = |i: u32, a: &str| delta(i, json!({"type": "input_json_delta", "partial_json": a}));
    let mut events = vec![
        json!({"type": "message_start", "message": {"usage": {
            "input_tokens": 8, "cache_read_input_tokens": 4, "cache_creation_input_tokens": 2, "output_tokens": 1
        }}}),
        json!({"type": "ping"}),
        json!({"type": "an_event_added_later"}),
    ];
    let mut reason = "end_turn";
    if matches!(scenario, Scenario::ToolCalls | Scenario::CutOff) {
        events.extend([tool(0, "toolu_a"), args(0, ""), args(0, "{\"city\":\"Guwa")]);
        if scenario == Scenario::CutOff {
            return sse(&events);
        }
        events.extend([
            args(0, "hati\",\"unit\":\"C\"}"),
            stop(0),
            tool(1, "toolu_b"),
        ]);
        events.extend([
            args(1, "{\"city\":\"Oslo\","),
            args(1, "\"unit\":\"C\"}"),
            stop(1),
        ]);
        reason = "tool_use";
    } else {
        let thinking = |t: &str| delta(0, json!({"type": "thinking_delta", "thinking": t}));
        if scenario == Scenario::Reasoning {
            events.push(start(
                0,
                json!({"type": "thinking", "thinking": "", "signature": ""}),
            ));
            events.extend([thinking("7 x "), thinking("143")]);
            events.push(delta(
                0,
                json!({"type": "signature_delta", "signature": "c2ln"}),
            ));
            events.push(stop(0));
        }
        events.push(start(1, json!({"type": "text", "text": ""})));
        let text = |t: &str| delta(1, json!({"type": "text_delta", "text": t}));
        events.extend([text("caf\u{e9} "), text("\u{1F600}"), stop(1)]);
    }
    events.push(json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": 7}}));
    events.push(json!({"type": "message_stop"}));
    sse(&events)
}

fn traffic(vendor: &str, scenario: Scenario) -> String {
    if vendor == "nim" {
        openai(scenario)
    } else {
        anthropic(scenario)
    }
}

async fn ask(vendor: &str, status: u16, body: &str) -> Result<Completion, ProviderError> {
    let model = model(vendor);
    let request = Scenario::Text.request(&model);
    let (send, _receive) = mpsc::channel(1000);
    provider(&model, Arc::new(Canned::new(status, body)))
        .stream(&request, send)
        .await
}

/// Sends a request and returns what went over the wire.
async fn sent(
    model: &ModelDescriptor,
    request: &Request,
) -> (String, Vec<(String, String)>, Value) {
    let transport = Arc::new(Canned::new(200, ""));
    let (send, _receive) = mpsc::channel(1000);
    provider(model, transport.clone())
        .stream(request, send)
        .await
        .unwrap();
    let request = transport.seen.lock().unwrap().remove(0);
    (
        request.url,
        request.headers,
        serde_json::from_str(&request.body).unwrap(),
    )
}

#[tokio::test]
async fn both_formats_pass_the_conformance_suite() {
    for vendor in VENDORS {
        let model = model(vendor);
        let found = check(&model, |scenario| {
            let limited = scenario == Scenario::RateLimited;
            let status = if limited { 429 } else { 200 };
            let body = if limited {
                "{}".into()
            } else {
                traffic(vendor, scenario)
            };
            Box::new(provider(&model, Arc::new(Canned::new(status, &body))))
        })
        .await;
        assert!(found.is_empty(), "{vendor}: {found:#?}");
    }
}

#[tokio::test]
async fn usage_separates_cached_tokens() {
    let usage = |vendor| async move {
        ask(vendor, 200, &traffic(vendor, Scenario::Text))
            .await
            .unwrap()
            .usage
    };
    let expected = Usage {
        input: 8,
        output: 7,
        cache_read: 4,
        cache_write: 0,
    };
    assert_eq!(usage("nim").await, Some(expected));
    assert_eq!(
        usage("anthropic").await,
        Some(Usage {
            cache_write: 2,
            ..expected
        })
    );
}

#[tokio::test]
async fn an_answer_cut_by_the_output_limit_has_no_tool_call() {
    for (vendor, from, to) in [
        (
            "nim",
            "\"finish_reason\":\"stop\"",
            "\"finish_reason\":\"length\"",
        ),
        (
            "anthropic",
            "\"stop_reason\":\"tool_use\"",
            "\"stop_reason\":\"max_tokens\"",
        ),
    ] {
        let body = traffic(vendor, Scenario::ToolCalls);
        assert!(body.contains(from));
        let answer = ask(vendor, 200, &body.replace(from, to)).await.unwrap();
        assert_eq!(
            (answer.stop_reason, answer.content),
            (StopReason::MaxTokens, vec![]),
            "{vendor}"
        );
    }
}

#[tokio::test]
async fn an_error_inside_the_stream_aborts_and_says_why() {
    let error =
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}});
    for vendor in VENDORS {
        let whole = traffic(vendor, Scenario::Text);
        let (start, _) = whole.split_at(
            whole
                .find("event: x\ndata")
                .map_or(0, |_| whole.match_indices("event: x").nth(1).unwrap().0),
        );
        for bad in [
            sse(std::slice::from_ref(&error)),
            "data: {broken\n\n".into(),
        ] {
            let answer = ask(vendor, 200, &format!("{start}{bad}")).await.unwrap();
            assert_eq!(answer.stop_reason, StopReason::Aborted, "{vendor}");
            assert!(
                answer.abort_reason.is_some_and(|r| !r.is_empty()),
                "{vendor}"
            );
        }
        let cut = ask(vendor, 200, start).await.unwrap();
        assert!(
            cut.abort_reason.unwrap().contains("ended early"),
            "{vendor}"
        );
    }
}

#[tokio::test]
async fn http_errors_become_typed_errors() {
    for vendor in VENDORS {
        let long =
            r#"{"error":{"message":"prompt is too long: exceeds the maximum context length"}}"#;
        assert!(matches!(
            ask(vendor, 400, long).await,
            Err(ProviderError::ContextOverflow(_))
        ));
        assert!(matches!(
            ask(vendor, 401, "no").await,
            Err(ProviderError::Unauthorized(_))
        ));
        assert!(matches!(
            ask(vendor, 503, "").await,
            Err(ProviderError::RateLimited { .. })
        ));
        let error = ask(vendor, 422, r#"{"error":{"message":"bad field"}}"#)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ProviderError::Rejected { status: 422, message } if message == "bad field"),
            "{error:?}"
        );
        assert!(matches!(
            ask(vendor, 202, "").await,
            Err(ProviderError::Rejected { status: 202, .. })
        ));

        let model = model(vendor);
        let mut limited = Canned::new(429, "");
        limited.headers = vec![("retry-after".into(), "7".into())];
        let request = Scenario::Text.request(&model);
        let (send, _receive) = mpsc::channel(1);
        let error = provider(&model, Arc::new(limited))
            .stream(&request, send)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ProviderError::RateLimited { retry_after: Some(d), .. } if d == Duration::from_secs(7))
        );
    }
}

#[tokio::test]
async fn an_unknown_model_is_refused_without_a_request() {
    let model = model("nim");
    let transport = Arc::new(Canned::new(200, ""));
    let mut request = Scenario::Text.request(&model);
    request.model = "nim/other".parse().unwrap();
    let (send, _receive) = mpsc::channel(1);
    let error = provider(&model, transport.clone())
        .stream(&request, send)
        .await
        .unwrap_err();
    assert!(matches!(error, ProviderError::UnknownModel(_)), "{error}");
    assert!(transport.seen.lock().unwrap().is_empty());
}

#[test]
fn a_key_is_never_printed_or_sent_unencrypted() {
    assert!(!format!("{:?}", ApiKey::new("k3y")).contains("k3y"));
    let endpoint = |url: &str| {
        let text = CONFIG.replace("https://nim.test/v1", url);
        Catalogue::from_toml(&text).unwrap().providers.remove(0)
    };
    let build = |url: &str, key: Option<ApiKey>| {
        HttpProvider::new(endpoint(url), key, vec![], Arc::new(Canned::new(200, "")))
    };
    let key = || Some(ApiKey::new("k3y"));
    for url in [
        "http://nim.test/v1",
        "http://127.0.0.1.evil.test/v1",
        "http://localhost@evil.test/v1",
    ] {
        assert!(build(url, key()).is_err(), "{url}");
        assert!(build(url, None).is_ok(), "{url}");
    }
    for url in [
        "https://nim.test/v1",
        "http://127.0.0.1:8000/v1",
        "http://localhost/v1",
        "http://[::1]:1/v1",
    ] {
        assert!(build(url, key()).is_ok(), "{url}");
    }
}

/// A conversation with every kind of block, whose assistant message `author` wrote.
fn conversation(model: &ModelDescriptor, author: &str) -> Request {
    let mut request = Scenario::ToolCalls.request(model);
    request.system = Some("Be brief.".into());
    let author: ModelId = author.parse().unwrap();
    request.messages.push(Message {
        role: Role::Assistant,
        model: Some(author.clone()),
        content: vec![
            Content::Reasoning {
                text: "hmm".into(),
                opaque: Some(Opaque {
                    issuer: author,
                    data: "c2ln".into(),
                    encrypted: false,
                }),
            },
            Content::Text {
                text: "Checking.".into(),
            },
            Content::ToolCall {
                id: "functions.get_weather:0".into(),
                name: "get_weather".into(),
                arguments: json!({"city": "Oslo"}),
            },
        ],
    });
    request.messages.push(Message {
        role: Role::User,
        model: None,
        content: vec![
            Content::ToolResult {
                call_id: "functions.get_weather:0".into(),
                output: "3 C".into(),
                is_error: true,
            },
            Content::Text {
                text: "Go on.".into(),
            },
        ],
    });
    request
}

#[tokio::test]
async fn openai_compatible_requests_have_the_documented_shape() {
    let model = model("nim");
    let (url, headers, body) = sent(&model, &conversation(&model, "nim/lab/model")).await;
    assert_eq!(url, "https://nim.test/v1/chat/completions");
    assert!(headers.contains(&("authorization".into(), "Bearer k3y".into())));
    let tool = &Scenario::ToolCalls.request(&model).tools[0];
    assert_eq!(
        body,
        json!({
            "model": "lab/model",
            "max_tokens": 4096,
            "stream": true,
            "stream_options": {"include_usage": true},
            "tools": [{"type": "function", "function": {
                "name": "get_weather", "description": tool.description, "parameters": tool.input_schema
            }}],
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "Look up the weather in Guwahati and in Oslo, both in one step."},
                {"role": "assistant", "content": "Checking.", "reasoning_content": "hmm", "tool_calls": [{
                    "id": "functions.get_weather:0", "type": "function",
                    "function": {"name": "get_weather", "arguments": "{\"city\":\"Oslo\"}"}
                }]},
                {"role": "tool", "tool_call_id": "functions.get_weather:0", "content": "3 C"},
                {"role": "user", "content": "Go on."},
            ],
        })
    );
    let (_, _, body) = sent(&model, &Scenario::Vision.request(&model)).await;
    let image = &body["messages"][0]["content"][1];
    assert!(
        image["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,iVBOR")
    );
    assert!(body.get("tools").is_none());
}

#[tokio::test]
async fn anthropic_requests_have_the_documented_shape() {
    let mut model = model("anthropic");
    let request = conversation(&model, "anthropic/model");
    let (url, headers, body) = sent(&model, &request).await;
    assert_eq!(url, "https://anthropic.test/v1/messages");
    assert!(headers.contains(&("x-api-key".into(), "k3y".into())));
    assert!(headers.iter().any(|(name, _)| name == "anthropic-version"));
    let cache = json!({"type": "ephemeral"});
    let tool = &request.tools[0];
    assert_eq!(
        body,
        json!({
            "model": "model",
            "max_tokens": 4096,
            "stream": true,
            "thinking": {"type": "adaptive", "display": "summarized"},
            "system": [{"type": "text", "text": "Be brief.", "cache_control": cache}],
            "tools": [{"name": "get_weather", "description": tool.description, "input_schema": tool.input_schema}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Look up the weather in Guwahati and in Oslo, both in one step."}]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "hmm", "signature": "c2ln"},
                    {"type": "text", "text": "Checking."},
                    {"type": "tool_use", "id": "functions.get_weather:0", "name": "get_weather", "input": {"city": "Oslo"}},
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "functions.get_weather:0", "content": "3 C", "is_error": true},
                    {"type": "text", "text": "Go on.", "cache_control": cache},
                ]},
            ],
        })
    );
    // A gateway that rejects cache breakpoints is configured without the capability.
    model.capabilities.remove(&Capability::PromptCaching);
    let (_, _, body) = sent(&model, &request).await;
    assert!(!body.to_string().contains("cache_control"));
}

#[tokio::test]
async fn encrypted_reasoning_and_unshown_reasoning_go_back_as_they_came() {
    let mut events = anthropic(Scenario::Reasoning);
    events = events.replace("7 x ", "").replace("\"143\"", "\"\"");
    let redacted = json!({"type": "content_block_start", "index": 9, "content_block": {"type": "redacted_thinking", "data": "ZW5j"}});
    let position = events.match_indices("event: x").nth(1).unwrap().0;
    events.insert_str(position, &sse(&[redacted]));
    let content = ask("anthropic", 200, &events).await.unwrap().content;

    let model = model("anthropic");
    let mut request = Scenario::Text.request(&model);
    request.messages.push(Message {
        role: Role::Assistant,
        model: Some(model.id.clone()),
        content,
    });
    let (_, _, body) = sent(&model, &request).await;
    let blocks = &body["messages"][1]["content"];
    assert_eq!(
        blocks[0],
        json!({"type": "redacted_thinking", "data": "ZW5j"})
    );
    assert_eq!(
        blocks[1],
        json!({"type": "thinking", "thinking": "", "signature": "c2ln"})
    );
}

#[test]
fn switching_models_strips_reasoning_and_translates_identifiers_in_a_copy() {
    let model = model("anthropic");
    let request = conversation(&model, "nim/lab/model");
    let stored = serde_json::to_string(&request).unwrap();
    let compiled = compile(&request.messages, &model.id);
    assert_eq!(
        serde_json::to_string(&request).unwrap(),
        stored,
        "the original must not change"
    );
    assert!(
        stored.contains("c2ln"),
        "the stored session keeps the signature"
    );

    let assistant = &compiled[1].content;
    assert!(
        !assistant
            .iter()
            .any(|c| matches!(c, Content::Reasoning { .. }))
    );
    let Content::ToolCall { id, .. } = &assistant[1] else {
        panic!("{assistant:?}")
    };
    let Content::ToolResult { call_id, .. } = &compiled[2].content[0] else {
        panic!()
    };
    assert_eq!(id, call_id);
    assert!(
        id.len() <= 40
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
        "{id}"
    );
    assert_eq!(
        compile(&request.messages, &model.id),
        compiled,
        "translation is stable"
    );

    let own = compile(&request.messages, &"nim/lab/model".parse().unwrap());
    assert_eq!(
        own, request.messages,
        "a model gets its own messages back exactly"
    );
}

#[test]
fn a_message_left_empty_by_stripping_is_dropped() {
    let model = model("anthropic");
    let mut request = conversation(&model, "nim/lab/model");
    request.messages[1].content.truncate(1);
    assert_eq!(compile(&request.messages, &model.id).len(), 2);
}

#[test]
fn sse_events_survive_any_split_and_line_ending() {
    let text = ": comment\r\n\r\nevent: x\r\ndata: {\"a\":\r\ndata: \"\u{1F600}\"}\r\n\r\ndata:[DONE]\n\ndata: cut";
    for size in 1..text.len() {
        let mut reader = SseReader::default();
        let events: Vec<_> = text
            .as_bytes()
            .chunks(size)
            .flat_map(|c| reader.push(c))
            .collect();
        assert_eq!(
            events,
            ["{\"a\":\n\"\u{1F600}\"}", "[DONE]"],
            "chunks of {size}"
        );
    }
}

#[tokio::test]
async fn a_recorded_answer_replays_the_same_and_holds_no_key() {
    let model = model("nim");
    let request = Scenario::Text.request(&model);
    let endpoint = Catalogue::from_toml(CONFIG).unwrap().providers.remove(0);
    let key = format!("nvapi-{}", "a1B2".repeat(10));
    let ask = |transport: Arc<dyn Transport>| {
        let key = Some(ApiKey::new(key.as_str()));
        let provider =
            HttpProvider::new(endpoint.clone(), key, vec![model.clone()], transport).unwrap();
        let request = &request;
        async move {
            let (send, _receive) = mpsc::channel(1000);
            provider.stream(request, send).await.unwrap()
        }
    };
    let mut live = Canned::new(200, &traffic("nim", Scenario::Text));
    live.headers = vec![("set-cookie".into(), "account=me".into())];
    let recorder = Recorder {
        inner: Arc::new(live),
        recording: Arc::default(),
    };
    let recording = recorder.recording.clone();
    let original = ask(Arc::new(recorder)).await;

    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("roundtrip.json");
    recording.lock().unwrap().save(&path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(!text.contains(&key) && !text.contains("account=me"));
    let replay = Recording::load(&path).unwrap().replay();
    assert_eq!(ask(Arc::new(Replaying(Mutex::new(replay)))).await, original);
}

#[tokio::test]
async fn either_or_both_names_for_reasoning_are_understood() {
    let named = traffic("nim", Scenario::Reasoning);
    for extra in ["\"reasoning\":\"7 x \",", "\"reasoning\":null,"] {
        // One delta carries both names, as some servers send for compatibility.
        let both = named.replacen(
            "\"reasoning_content\"",
            &format!("{extra}\"reasoning_content\""),
            1,
        );
        let answer = ask("nim", 200, &both).await.unwrap();
        assert_eq!(answer, ask("nim", 200, &named).await.unwrap(), "{extra}");
    }
    let renamed = named.replace("\"reasoning_content\"", "\"reasoning\"");
    assert_eq!(
        ask("nim", 200, &renamed).await.unwrap(),
        ask("nim", 200, &named).await.unwrap()
    );
}

#[tokio::test]
async fn a_message_with_nothing_to_send_is_left_out() {
    // What remains when an answer breaks off before its reasoning is signed.
    let unsigned = Content::Reasoning {
        text: "hm".into(),
        opaque: None,
    };
    let model = model("anthropic");
    let mut request = Scenario::Text.request(&model);
    let own = Some(model.id.clone());
    request.messages.push(Message {
        role: Role::Assistant,
        model: own,
        content: vec![unsigned],
    });
    let (_, _, body) = sent(&model, &request).await;
    assert_eq!(body["messages"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_busy_provider_is_quoted() {
    let body = r#"{"error":{"message":"screening is temporarily unavailable"}}"#;
    for vendor in VENDORS {
        let error = ask(vendor, 503, body).await.unwrap_err().to_string();
        for part in ["503", "screening is temporarily unavailable"] {
            assert!(error.contains(part), "missing {part:?}: {error}");
        }
    }
}
