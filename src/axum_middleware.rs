//! Axum integration (feature `axum`), mirroring the Go SDK's HTTP middlewares:
//! one SERVER span per request (W3C trace context extracted from headers), error
//! status on 4xx/5xx, an error span for 5xx on never-sampled routes, and 5xx
//! responses submitted to the Errors view.
//!
//! Usage:
//! ```ignore
//! use axum::{middleware::from_fn, Router};
//!
//! middle_monitor_sdk::init_simple();
//! let app: Router = Router::new()
//!     .route("/", axum::routing::get(handler))
//!     .layer(from_fn(middle_monitor_sdk::axum_middleware::middleware));
//! ```

use std::net::SocketAddr;

use axum::{
    body::{to_bytes, Body},
    extract::{ConnectInfo, MatchedPath, Request},
    http::header::CONTENT_LENGTH,
    middleware::Next,
    response::Response,
};
use opentelemetry::{
    global,
    propagation::Extractor,
    trace::{Span, SpanKind, Status, Tracer, TracerProvider as _},
    KeyValue,
};

use crate::client::get_message_from_exception_body;
use crate::client_ip::resolve_client_ip;
use crate::config::{should_sample_log, should_sample_trace, Config, LogLevel};
use crate::{get_global_client, MiddleMonitorClient};

const BODY_CAPTURE_LIMIT: usize = 4096;
// 5xx bodies larger than this are not buffered for message extraction (streaming safety).
const MAX_BUFFERED_RESPONSE: u64 = 64 * 1024;

struct HeaderExtractor<'a>(&'a axum::http::HeaderMap);

impl<'a> Extractor for HeaderExtractor<'a> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }
    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|k| k.as_str()).collect()
    }
}

fn span_attributes(method: &str, route: &str, url: &str) -> Vec<KeyValue> {
    vec![
        KeyValue::new("http.method", method.to_string()),
        KeyValue::new("http.route", route.to_string()),
        KeyValue::new("http.url", url.to_string()),
    ]
}

/// Maps a response status onto the levels the log sampling rules are written in:
/// 5xx is the service failing, 4xx is the caller at fault.
fn http_status_to_level(status: u16) -> LogLevel {
    if status >= 500 {
        LogLevel::Error
    } else if status >= 400 {
        LogLevel::Warn
    } else {
        LogLevel::Info
    }
}

/// Builds the log line. The cause is already extracted for the Errors view;
/// carrying it here is what makes a 5xx line readable without opening the trace.
/// The `HTTP <status>` fallback is dropped: it would only repeat the status.
fn request_log_message(method: &str, route: &str, status: u16, cause: &str) -> String {
    let base = format!("{} {} {}", method, route, status);
    if cause.is_empty() || cause == format!("HTTP {}", status) {
        return base;
    }
    format!("{}: {}", base, cause)
}

/// Records one entry per instrumented request, so the Logs view carries
/// per-service request volume — the half of the correlation that host CPU/memory
/// metrics cannot provide on their own.
///
/// Gated by the log sampling rules, which is what keeps this from becoming an
/// access-log firehose: with the defaults only failed requests get through (4xx as
/// WARN, 5xx as ERROR), never the 2xx traffic.
fn log_http_request(
    client: &MiddleMonitorClient,
    cfg: &Config,
    method: &str,
    route: &str,
    status: u16,
    duration_ms: u128,
    has_error: bool,
    cause: &str,
    client_ip: &str,
) {
    let level = http_status_to_level(status);
    if !should_sample_log(cfg, route, &level, status, has_error) {
        return;
    }
    let message = request_log_message(method, route, status, cause);
    let mut attrs = std::collections::HashMap::new();
    attrs.insert("http.method".to_string(), method.to_string());
    attrs.insert("http.route".to_string(), route.to_string());
    attrs.insert("http.status_code".to_string(), status.to_string());
    attrs.insert("duration_ms".to_string(), duration_ms.to_string());
    // Absent unless cfg.client_ip allows it — see resolve_client_ip.
    if !client_ip.is_empty() {
        attrs.insert("client.ip".to_string(), client_ip.to_string());
    }
    let _ = client.log(&level, &message, Some(&attrs));
}

pub async fn middleware(req: Request, next: Next) -> Response {
    let client = match get_global_client() {
        Some(c) => c,
        None => return next.run(req).await,
    };
    let cfg = client.config.clone();

    // MatchedPath gives the route template when the middleware is layered on a Router.
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| req.uri().path().to_string());
    let method = req.method().to_string();
    let url = req.uri().to_string();

    // Resolved before the request is consumed by the handler. The socket address is
    // only there when the app was served with into_make_service_with_connect_info;
    // without it a directly exposed app records nothing, a proxied one still does.
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    let client_ip = resolve_client_ip(
        &cfg,
        |name| {
            req.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.to_string())
        },
        peer,
    );

    let parent_cx =
        global::get_text_map_propagator(|prop| prop.extract(&HeaderExtractor(req.headers())));

    let sampled = should_sample_trace(&cfg, &route, false);
    let tracer = global::tracer_provider().tracer("middle-monitor-sdk");
    let span_name = format!("{} {}", method, route);

    let mut span = if sampled {
        Some(
            tracer
                .span_builder(span_name.clone())
                .with_kind(SpanKind::Server)
                .with_attributes(span_attributes(&method, &route, &url))
                .start_with_context(&tracer, &parent_cx),
        )
    } else {
        None
    };

    let start = std::time::Instant::now();
    let response = next.run(req).await;
    let duration_ms = start.elapsed().as_millis();

    let status = response.status().as_u16();
    let has_error = status >= 400;
    let is_server_error = status >= 500;

    if let Some(ref mut span) = span {
        span.set_attribute(KeyValue::new("http.status_code", status as i64));
        span.set_attribute(KeyValue::new("error", has_error));
        if has_error {
            span.set_status(Status::error(format!("HTTP {}", status)));
        } else {
            span.set_status(Status::Ok);
        }
        span.end();
    } else if is_server_error && should_sample_trace(&cfg, &route, true) {
        // Never-sampled route (e.g. /health) that failed: still export an error span
        let mut attrs = span_attributes(&method, &route, &url);
        attrs.push(KeyValue::new("http.status_code", status as i64));
        attrs.push(KeyValue::new("error", true));
        let mut error_span = tracer
            .span_builder(span_name)
            .with_kind(SpanKind::Server)
            .with_attributes(attrs)
            .start_with_context(&tracer, &parent_cx);
        error_span.set_status(Status::error(format!("HTTP {}", status)));
        error_span.end();
    }

    if !is_server_error {
        log_http_request(
            &client,
            &cfg,
            &method,
            &route,
            status,
            duration_ms,
            has_error,
            "",
            &client_ip,
        );
        return response;
    }

    // Buffer small 5xx bodies to extract the "error" JSON field for the Errors view.
    // Large or unsized (streaming) bodies pass through untouched with a generic message.
    let content_length = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());

    let (message, response) = match content_length {
        Some(len) if len <= MAX_BUFFERED_RESPONSE => {
            let (parts, body) = response.into_parts();
            match to_bytes(body, MAX_BUFFERED_RESPONSE as usize).await {
                Ok(bytes) => {
                    let capped = &bytes[..bytes.len().min(BODY_CAPTURE_LIMIT)];
                    let message = get_message_from_exception_body(capped, status);
                    (message, Response::from_parts(parts, Body::from(bytes)))
                }
                Err(_) => (
                    format!("HTTP {}", status),
                    Response::from_parts(parts, Body::empty()),
                ),
            }
        }
        _ => (format!("HTTP {}", status), response),
    };

    log_http_request(
        &client,
        &cfg,
        &method,
        &route,
        status,
        duration_ms,
        has_error,
        &message,
        &client_ip,
    );

    // The body was buffered above for the log line too, so this check comes after.
    if cfg.disable_http_error_reporting {
        return response;
    }

    // Fire and forget: never delay the response on the Errors API.
    tokio::spawn(async move {
        let _ = client
            .submit_application_error(
                "http",
                &message,
                "handler",
                0,
                status,
                Some(&method),
                Some(&url),
                None,
            )
            .await;
    });

    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{middleware::from_fn, routing::get, Router};
    use tower::ServiceExt;

    const FAIL_BODY: &str = r#"{"error":"db down"}"#;

    fn make_app() -> Router {
        Router::new()
            .route("/ok", get(|| async { "ok" }))
            .route(
                "/fail",
                get(|| async {
                    axum::http::Response::builder()
                        .status(500)
                        .header("content-type", "application/json")
                        .header(CONTENT_LENGTH, FAIL_BODY.len())
                        .body(Body::from(FAIL_BODY))
                        .unwrap()
                }),
            )
            .layer(from_fn(middleware))
    }

    async fn body_string(response: Response) -> String {
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn passes_through_2xx_untouched() {
        crate::init_simple();
        let response = make_app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/ok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(body_string(response).await, "ok");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn preserves_5xx_body_after_buffering() {
        crate::init_simple();
        let response = make_app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/fail")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 500);
        // The middleware buffers the body to extract the message; the client must
        // still receive it intact.
        assert_eq!(body_string(response).await, FAIL_BODY);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn propagates_w3c_traceparent_without_error() {
        crate::init_simple();
        let response = make_app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/ok")
                    .header(
                        "traceparent",
                        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
}

#[cfg(test)]
mod request_log_tests {
    use super::*;
    use crate::config::new_config;

    fn cfg() -> Config {
        new_config(
            "http://localhost:19999".to_string(),
            "svc".to_string(),
            None,
        )
    }

    #[test]
    fn status_maps_to_the_level_the_sampling_rules_use() {
        assert_eq!(http_status_to_level(200), LogLevel::Info);
        assert_eq!(http_status_to_level(301), LogLevel::Info);
        assert_eq!(http_status_to_level(404), LogLevel::Warn);
        assert_eq!(http_status_to_level(499), LogLevel::Warn);
        assert_eq!(http_status_to_level(500), LogLevel::Error);
        assert_eq!(http_status_to_level(503), LogLevel::Error);
    }

    /// A 5xx line must name the cause, otherwise the Logs view only repeats what
    /// the status code already says.
    #[test]
    fn message_carries_the_cause() {
        assert_eq!(
            request_log_message("POST", "/api/orders", 500, "pq: duplicate key"),
            "POST /api/orders 500: pq: duplicate key"
        );
    }

    #[test]
    fn message_drops_the_generic_fallback() {
        assert_eq!(
            request_log_message("GET", "/api/x", 500, "HTTP 500"),
            "GET /api/x 500"
        );
        assert_eq!(
            request_log_message("GET", "/api/x", 500, ""),
            "GET /api/x 500"
        );
    }

    /// Successful traffic must stay out of the Logs view — that volume is what
    /// traces count — while failed requests must get through, since they are the
    /// signal the host CPU/memory correlation looks for.
    #[test]
    fn default_sampling_keeps_2xx_out_and_failures_in() {
        let cfg = cfg();
        let decide = |status: u16, has_error: bool, route: &str| {
            should_sample_log(
                &cfg,
                route,
                &http_status_to_level(status),
                status,
                has_error,
            )
        };

        assert!(!decide(200, false, "/api/orders"));
        assert!(decide(429, true, "/api/orders"));
        assert!(decide(500, true, "/api/orders"));
        // Health probes run every few seconds on every service: capturing them
        // would dominate the view and shift the correlation baseline.
        assert!(!decide(200, false, "/health"));
    }
}
