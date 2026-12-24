//! Your own monitoring, off unless `config.toml` names it: traces for an OpenTelemetry collector
//! and counters for Prometheus. The ledger is the queue, so nothing is lost while the collector
//! is away, and nothing counts twice after a restart. There are names, times and figures in it,
//! and never what somebody wrote.
use super::*;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, Response, StatusCode, body::Incoming, header, server::conn::http1};
use hyper_util::rt::TokioIo;
use sei_store::TraceStore;
use sei_types::{
    store::{UsageQuery, UsageTotal},
    trace::{Span, Trace},
};
use std::{convert::Infallible, fmt::Write as _, net::SocketAddr};
use tokio::net::{TcpListener, TcpStream};

/// How far the ledger was sent, in the Space.
const SENT: &str = "observed";
const EVERY: Duration = Duration::from_secs(5);
/// How long at most until a collector that fails is asked again.
const LATER: Duration = Duration::from_secs(300);
const WITHIN: Duration = Duration::from_secs(10);
/// How long a daemon that leaves waits for the collector.
const LEAVING: Duration = Duration::from_secs(2);
const BATCH: u32 = 200;
/// More than any answer of a collector that Sei looks at.
const ANSWER: usize = 64 * 1024;

pub(super) async fn run(shared: Arc<Shared>) {
    // Copied history is not this machine's work.
    if shared.held.is_some() {
        return;
    }
    let sending = async {
        if let Some(to) = shared.observe.otlp {
            send_all(&shared, to).await;
        }
    };
    let showing = async {
        if let Some(at) = shared.observe.metrics {
            show(&shared, at).await;
        }
    };
    tokio::join!(sending, showing);
}

async fn send_all(shared: &Shared, to: SocketAddr) {
    let path = shared.path.join(SENT);
    let kept = std::fs::read_to_string(&path).ok();
    let mut sent = match kept.and_then(|text| text.trim().parse::<i64>().ok()) {
        Some(sent) => sent,
        // What was there before somebody asked for it is not sent.
        None => loop {
            match shared.store.spent_last().await {
                Ok(last) => break last,
                Err(_) => tokio::time::sleep(EVERY).await,
            }
        },
    };
    keep(&path, sent);
    let mut wait = EVERY;
    loop {
        wait = match some(shared, to, &mut sent).await {
            Ok(true) => EVERY,
            Ok(false) => {
                tokio::time::sleep(EVERY).await;
                EVERY
            }
            Err(why) => {
                if wait == EVERY {
                    crate::log!("sei: the collector at {to} takes no traces, trying again: {why}");
                }
                let longer = (wait * 2).min(LATER);
                tokio::time::sleep(longer).await;
                longer
            }
        };
    }
}

/// A daemon that was up for one command only sends what that came to before it leaves.
pub(super) async fn last(shared: &Shared) {
    let path = shared.path.join(SENT);
    let kept = std::fs::read_to_string(path).ok();
    let kept = kept.and_then(|text| text.trim().parse::<i64>().ok());
    let (None, Some(to), Some(mut sent)) = (&shared.held, shared.observe.otlp, kept) else {
        return;
    };
    let all = async { while let Ok(true) = some(shared, to, &mut sent).await {} };
    let _ = tokio::time::timeout(LEAVING, all).await;
}

/// Whether there was something to send, and it got there.
async fn some(shared: &Shared, to: SocketAddr, sent: &mut i64) -> Result<bool, String> {
    let next = shared.store.spent_after(*sent, BATCH).await;
    let next = next.unwrap_or_default();
    let Some(last) = next.last().map(|(at, _)| *at) else {
        return Ok(false);
    };
    let traces = next.iter().map(|(_, trace)| trace);
    let status = send(to, body(traces, env!("CARGO_PKG_VERSION"))).await?;
    // It would refuse the same again.
    if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS {
        crate::log!("sei: the collector refused {} spans: {status}", next.len());
    } else if !status.is_success() {
        return Err(status.to_string());
    }
    *sent = last;
    keep(&shared.path.join(SENT), last);
    Ok(true)
}

/// Written after the collector has it. If that is lost, it gets some again, with the same IDs.
fn keep(path: &Path, sent: i64) {
    if let Err(e) = std::fs::write(path, sent.to_string()) {
        crate::log!("sei: how far traces were sent was not kept: {e}");
    }
}

async fn send(to: SocketAddr, body: String) -> Result<StatusCode, String> {
    let said = |e: &dyn std::fmt::Display| e.to_string();
    let asked = async {
        let stream = TcpStream::connect(to).await.map_err(|e| said(&e))?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| said(&e))?;
        let request = Request::post("/v1/traces")
            .header(header::HOST, to.to_string())
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONNECTION, "close")
            .body(Full::new(bytes::Bytes::from(body)))
            .map_err(|e| said(&e))?;
        let answer = async {
            let answer = sender.send_request(request).await.map_err(|e| said(&e))?;
            let status = answer.status();
            let _ = Limited::new(answer.into_body(), ANSWER).collect().await;
            Ok(status)
        };
        tokio::pin!(answer);
        tokio::select! {
            answer = &mut answer => answer,
            _ = connection => answer.await,
        }
    };
    let late = |_| "no answer in time".to_owned();
    tokio::time::timeout(WITHIN, asked).await.map_err(late)?
}

fn body<'a>(traces: impl Iterator<Item = &'a Trace>, version: &str) -> String {
    let spans: Vec<_> = traces
        .flat_map(|trace| trace.spans.iter().map(|span| of(trace, span)))
        .collect();
    json!({ "resourceSpans": [{
        "resource": { "attributes": [text("service.name", "sei"), text("service.version", version)] },
        "scopeSpans": [{ "scope": { "name": "sei" }, "spans": spans }],
    }]})
    .to_string()
}

fn text(key: &str, value: &str) -> Value {
    json!({ "key": key, "value": { "stringValue": value } })
}

/// Named as OpenTelemetry names what a model did, where it has a name for it.
fn of(trace: &Trace, span: &Span) -> Value {
    let mut all = vec![text("sei.session.id", &trace.session_id)];
    let mut say = |key: &str, value: Option<&str>| all.extend(value.map(|v| text(key, v)));
    say("sei.task.id", trace.work_item_id.as_deref());
    say("sei.run.id", trace.run_id.as_deref());
    say("sei.outcome", span.outcome.as_deref());
    let (harness, model) = match span.name.as_deref().and_then(|name| name.split_once(':')) {
        Some((harness, model)) => (Some(harness), Some(model)),
        None => (None, None),
    };
    say("gen_ai.agent.name", harness);
    say("gen_ai.request.model", model);
    say("gen_ai.operation.name", harness.map(|_| "invoke_agent"));
    let used = span.used.clone().unwrap_or_default();
    let calls = span.calls.unwrap_or_default().map(Some);
    let calls = if span.calls.is_some() {
        calls
    } else {
        [None; 2]
    };
    for (key, n) in [
        ("gen_ai.usage.input_tokens", used.input_tokens),
        ("gen_ai.usage.cache_read.input_tokens", used.cached_tokens),
        ("gen_ai.usage.output_tokens", used.output_tokens),
        ("sei.usage.cost_microusd", used.cost_microusd),
        ("sei.model.calls", calls[0]),
        ("sei.model.calls_failed", calls[1]),
    ] {
        // As text, which is how OTLP writes 64 bits in JSON.
        all.extend(n.map(|n| json!({ "key": key, "value": { "intValue": n.to_string() } })));
    }
    let bad = matches!(
        span.outcome.as_deref(),
        Some("failed" | "faulted" | "timed_out")
    );
    let nanos = |ms: i64| (i128::from(ms) * 1_000_000).to_string();
    let mut said = json!({
        "traceId": trace.trace_id, "spanId": span.span_id, "name": span.kind, "kind": 1,
        "startTimeUnixNano": nanos(span.start_ms),
        "endTimeUnixNano": nanos(span.end_ms.unwrap_or(span.start_ms)),
        "attributes": all, "status": { "code": if bad { 2 } else { 1 } },
    });
    if let Some(parent) = &span.parent_id {
        said["parentSpanId"] = json!(parent);
    }
    said
}

async fn show(shared: &Arc<Shared>, at: SocketAddr) {
    let mut told = false;
    let listener = loop {
        // The daemon before this one may still have it.
        match TcpListener::bind(at).await {
            Ok(listener) => break listener,
            Err(e) if !told => {
                told = true;
                crate::log!("sei: no metrics are shown at {at}, trying again: {e}");
            }
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    // One at a time: whoever collects them asks every few seconds.
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let answering = hyper::service::service_fn(|request: Request<Incoming>| async move {
            let shown = match (request.method().as_str(), request.uri().path()) {
                ("GET", "/metrics") => metrics(shared).await.map_err(|_| 503),
                _ => Err(404),
            };
            let mut answer = Response::new(Full::new(bytes::Bytes::new()));
            match shown {
                Ok(shown) => {
                    let kind = "text/plain; version=0.0.4; charset=utf-8";
                    let kind = header::HeaderValue::from_static(kind);
                    answer.headers_mut().insert(header::CONTENT_TYPE, kind);
                    *answer.body_mut() = Full::new(shown.into());
                }
                Err(status) => {
                    *answer.status_mut() = StatusCode::from_u16(status).unwrap_or_default();
                }
            }
            Ok::<_, Infallible>(answer)
        });
        let serving = http1::Builder::new()
            .keep_alive(false)
            .max_buf_size(16 * 1024)
            .serve_connection(TokioIo::new(stream), answering);
        let _ = tokio::time::timeout(WITHIN, serving).await;
    }
}

async fn metrics(shared: &Shared) -> Result<String, SeiError> {
    let used = shared.store.usage(UsageQuery::default()).await?;
    let running = shared.live.lock().unwrap().len();
    Ok(render(&used, running))
}

/// Which harness and model is all that they are told apart by, so there are few of them however
/// many Sessions there are.
fn render(used: &[UsageTotal], running: usize) -> String {
    let mut out = String::new();
    let mut family = |name: &str, kind: &str, help: &str, rows: Vec<(String, f64)>| {
        let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
        for (labels, value) in rows {
            let _ = writeln!(out, "{name}{labels} {value}");
        }
    };
    let plain = |text: &str| -> String {
        let fit = |c: char| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' {
                c
            } else {
                '_'
            }
        };
        text.chars().take(100).map(fit).collect()
    };
    let of = |total: &UsageTotal, more: &str| {
        format!(
            "{{harness=\"{}\",model=\"{}\"{more}}}",
            plain(&total.provider),
            plain(&total.model)
        )
    };
    let rows = |n: fn(&UsageTotal) -> f64| used.iter().map(|t| (of(t, ""), n(t))).collect();
    family(
        "sei_sessions_running",
        "gauge",
        "Turns under way.",
        vec![(String::new(), running as f64)],
    );
    family(
        "sei_turns_total",
        "counter",
        "Turns and questions beside them.",
        rows(|t| t.turns as f64),
    );
    let tokens = used.iter().flat_map(|t| {
        let kinds = [
            ("input", t.input_tokens),
            ("cached", t.cached_tokens),
            ("output", t.output_tokens),
        ];
        kinds.map(|(kind, n)| (of(t, &format!(",kind=\"{kind}\"")), n as f64))
    });
    family(
        "sei_tokens_total",
        "counter",
        "Tokens as the harness reported them. Input includes cached.",
        tokens.collect(),
    );
    family(
        "sei_cost_usd_total",
        "counter",
        "Estimated by the harness.",
        rows(|t| t.cost_microusd.unwrap_or(0) as f64 / 1e6),
    );
    family(
        "sei_usage_unknown_total",
        "counter",
        "Turns whose tokens nobody reported.",
        rows(|t| t.without_tokens as f64),
    );
    out
}
