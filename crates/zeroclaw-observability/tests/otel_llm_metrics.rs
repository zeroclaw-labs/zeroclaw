// Own test binary: the OTel observer installs process-global providers.
#![cfg(feature = "observability-otel")]

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::routing::post;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use opentelemetry_proto::tonic::metrics::v1::metric::Data;
use opentelemetry_proto::tonic::metrics::v1::number_data_point;
use prost::Message as _;
use tokio::sync::mpsc;
use zeroclaw_config::schema::{ObservabilityBackend, ObservabilityConfig};
use zeroclaw_observability::{ObserverEvent, create_observer};

type Export = (String, Bytes);

async fn capture(
    State(sender): State<mpsc::UnboundedSender<Export>>,
    uri: Uri,
    body: Bytes,
) -> StatusCode {
    let _ = sender.send((uri.path().to_owned(), body));
    StatusCode::OK
}

fn llm_response(model: &str, turn_id: &str, millis: u64) -> ObserverEvent {
    ObserverEvent::LlmResponse {
        model_provider: "ollama".into(),
        model: model.into(),
        duration: Duration::from_millis(millis),
        success: true,
        error_message: None,
        input_tokens: None,
        output_tokens: None,
        messages: None,
        channel: Some("cli".into()),
        agent_alias: Some("main".into()),
        parent_agent_alias: None,
        turn_id: Some(turn_id.into()),
    }
}

fn attr_map(attrs: &[KeyValue]) -> BTreeMap<String, String> {
    attrs
        .iter()
        .map(|kv| {
            let value = match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                Some(Value::StringValue(s)) => s.clone(),
                Some(Value::BoolValue(b)) => b.to_string(),
                Some(Value::IntValue(i)) => i.to_string(),
                Some(Value::DoubleValue(d)) => d.to_string(),
                other => format!("{other:?}"),
            };
            (kv.key.clone(), value)
        })
        .collect()
}

fn expected_metric_attrs(model: &str) -> BTreeMap<String, String> {
    [
        ("gen_ai.agent.name", "main"),
        ("gen_ai.operation.name", "llm.response"),
        ("gen_ai.provider.name", "ollama"),
        ("gen_ai.request.model", model),
        ("gen_ai.response.model", model),
        ("success", "true"),
        ("zeroclaw.channel", "cli"),
        ("zeroclaw.parent_agent_alias", ""),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn llm_metrics_aggregate_across_turns_and_durations() {
    let (sender, mut receiver) = mpsc::unbounded_channel::<Export>();
    let app = Router::new()
        .route("/v1/metrics", post(capture))
        .route("/v1/traces", post(capture))
        .with_state(sender);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("OTLP capture listener");
    let address = listener.local_addr().expect("capture address");
    let server = zeroclaw_spawn::spawn!(async move {
        axum::serve(listener, app)
            .await
            .expect("OTLP capture server");
    });

    let observer = create_observer(&ObservabilityConfig {
        backend: ObservabilityBackend::Otel,
        otel_endpoint: Some(format!("http://{address}")),
        ..ObservabilityConfig::default()
    });
    observer.record_event(&llm_response("qwen", "turn-1", 100));
    observer.record_event(&llm_response("qwen", "turn-2", 300));
    observer.record_event(&llm_response("llama", "turn-3", 200));
    tokio::time::timeout(
        Duration::from_secs(30),
        tokio::task::spawn_blocking(move || observer.flush()),
    )
    .await
    .expect("OTLP flush timeout")
    .expect("OTLP flush task");

    let mut exports = Vec::new();
    while let Ok(export) = receiver.try_recv() {
        exports.push(export);
    }
    server.abort();

    let metrics_body = exports
        .iter()
        .filter(|(path, _)| path == "/v1/metrics")
        .map(|(_, body)| body.clone())
        .last()
        .expect("one OTLP metrics export");
    let metrics = ExportMetricsServiceRequest::decode(metrics_body).expect("metrics protobuf");
    let metrics: Vec<_> = metrics
        .resource_metrics
        .iter()
        .flat_map(|r| &r.scope_metrics)
        .flat_map(|s| &s.metrics)
        .collect();

    let calls = metrics
        .iter()
        .find(|m| m.name == "zeroclaw.llm.calls")
        .expect("zeroclaw.llm.calls");
    let Some(Data::Sum(calls)) = &calls.data else {
        panic!("zeroclaw.llm.calls should be a sum");
    };
    let calls: BTreeMap<_, _> = calls
        .data_points
        .iter()
        .map(|p| {
            let value = match p.value {
                Some(number_data_point::Value::AsInt(v)) => v,
                other => panic!("unexpected counter value {other:?}"),
            };
            (attr_map(&p.attributes), value)
        })
        .collect();
    assert_eq!(
        calls,
        BTreeMap::from([
            (expected_metric_attrs("llama"), 1),
            (expected_metric_attrs("qwen"), 2),
        ])
    );

    let duration = metrics
        .iter()
        .find(|m| m.name == "zeroclaw.llm.duration")
        .expect("zeroclaw.llm.duration");
    let Some(Data::Histogram(duration)) = &duration.data else {
        panic!("zeroclaw.llm.duration should be a histogram");
    };
    assert_eq!(duration.data_points.len(), 2);
    for (model, count, sum) in [("qwen", 2, 0.4), ("llama", 1, 0.2)] {
        let point = duration
            .data_points
            .iter()
            .find(|p| attr_map(&p.attributes) == expected_metric_attrs(model))
            .unwrap_or_else(|| panic!("{model} duration series: {:?}", duration.data_points));
        assert_eq!(point.count, count);
        assert!((point.sum.expect("histogram sum") - sum).abs() < 1e-9);
    }

    let mut spans = Vec::new();
    for (_, body) in exports.iter().filter(|(path, _)| path == "/v1/traces") {
        let traces = ExportTraceServiceRequest::decode(body.clone()).expect("trace protobuf");
        for span in traces
            .resource_spans
            .iter()
            .flat_map(|r| &r.scope_spans)
            .flat_map(|s| &s.spans)
            .filter(|s| s.name == "llm.response")
        {
            let attrs = attr_map(&span.attributes);
            spans.push((
                attrs.get("zeroclaw.turn_id").cloned(),
                attrs.get("duration_s").cloned(),
            ));
        }
    }
    spans.sort();
    assert_eq!(
        spans,
        vec![
            (Some("turn-1".into()), Some("0.1".into())),
            (Some("turn-2".into()), Some("0.3".into())),
            (Some("turn-3".into()), Some("0.2".into())),
        ]
    );
}
