//! Local servers over a real loopback connection (FR-2.4).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod conformance;

use conformance::Scenario;
use harness_ai::{
    Capability, HttpProvider, HttpTransport, Provider, ProviderError, StopReason, discover,
};
use std::sync::Arc;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
};

/// Serves one response per connection, then stops listening. The last one breaks off.
async fn serve(listener: TcpListener) {
    let models = r#"{"data":[{"id":"small"},{"id":"big","max_model_len":32768}]}"#;
    let list = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{models}",
        models.len()
    );
    let data = "data: {\"choices\":[{\"delta\":{\"content\":\"one\"},\"finish_reason\":null}]}\n\n";
    let broken = format!(
        "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n{data}\r\n",
        data.len()
    );
    for response in [list, broken] {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
        }
        socket.write_all(response.as_bytes()).await.unwrap();
        socket.flush().await.unwrap();
        // Read whatever is left, so closing does not reset the connection before the reply.
        let mut rest = [0; 65536];
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            socket.read(&mut rest),
        )
        .await;
    }
}

#[tokio::test]
async fn a_local_server_is_found_used_and_missed_cleanly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(serve(listener));
    let transport = Arc::new(HttpTransport::new().unwrap());

    let nobody = "http://127.0.0.1:9/v1";
    let mut found = discover(&*transport, &[("absent", nobody), ("local", &url)]).await;
    assert_eq!(found.len(), 1);
    let (endpoint, models) = found.remove(0);
    let names: Vec<_> = models.iter().map(|m| m.id.to_string()).collect();
    assert_eq!(names, ["local/small", "local/big"]);
    assert!(
        models
            .iter()
            .all(|m| m.capabilities.is_empty() && m.usd_per_mtok_out == 0.0)
    );
    assert!(!models[0].capabilities.contains(&Capability::Tools));
    assert_eq!(
        (models[0].context_window, models[1].context_window),
        (4096, 32768)
    );

    let request = Scenario::Text.request(&models[0]);
    let provider = HttpProvider::new(endpoint, None, models, transport).unwrap();
    let (send, _receive) = mpsc::channel(10);
    let answer = provider.stream(&request, send.clone()).await.unwrap();
    assert_eq!(answer.stop_reason, StopReason::Aborted);
    assert_eq!(answer.content.len(), 1, "the text that arrived is kept");
    server.await.unwrap();

    let error = provider.stream(&request, send).await.unwrap_err();
    assert!(matches!(error, ProviderError::Unreachable(_)), "{error}");
}

#[tokio::test]
async fn a_server_that_hangs_up_is_told_apart_from_one_that_is_not_there() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 65536];
        assert_ne!(socket.read(&mut request).await.unwrap(), 0);
    });
    let endpoint = harness_ai::Endpoint {
        name: "local".into(),
        format: harness_ai::WireFormat::OpenaiCompatible,
        base_url: url,
        api_key_env: None,
        local: true,
    };
    let model = harness_ai::ModelDescriptor {
        id: "local/m".parse().unwrap(),
        capabilities: Default::default(),
        context_window: 4096,
        usd_per_mtok_in: 0.0,
        usd_per_mtok_out: 0.0,
    };
    let request = Scenario::Text.request(&model);
    let transport = Arc::new(HttpTransport::new().unwrap());
    let provider = HttpProvider::new(endpoint, None, vec![model], transport).unwrap();
    let (send, _receive) = mpsc::channel(10);
    let error = provider.stream(&request, send.clone()).await.unwrap_err();
    assert!(matches!(error, ProviderError::NoReply(_)), "{error}");
    server.await.unwrap();
    let error = provider.stream(&request, send).await.unwrap_err();
    assert!(matches!(error, ProviderError::Unreachable(_)), "{error}");
}
