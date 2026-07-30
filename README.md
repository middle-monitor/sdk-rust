# Middle-Monitor Rust SDK

Rust SDK for capturing and reporting errors to Middle-Monitor.

**Documentation:** [middlemonitor.io/docs#sdk](https://middlemonitor.io/docs#sdk)

## Installation

Add to your `Cargo.toml`:

```toml
[dependencies]
middle-monitor-sdk = { git = "https://github.com/middle-monitor/sdk-rust.git" }
```

Or from a local path:

```toml
[dependencies]
middle-monitor-sdk = { path = "../sdks/rust" }
```

## Usage

### Basic setup

```rust
use middle_monitor_sdk::{new_config, MiddleMonitorClient};

#[tokio::main]
async fn main() {
    let client = MiddleMonitorClient::new(new_config(
        "https://api.middlemonitor.io".to_string(),
        "my-service".to_string(),
        Some("your_token".to_string()),
    ));

    match risky_operation() {
        Ok(_) => println!("Success"),
        Err(e) => {
            client.report_error(&e.to_string(), None, None).await.ok();
        }
    }
}
```

### Custom error

```rust
client.report_custom_error(
    "DatabaseError",
    "Failed to connect to database",
    "/path/to/db.rs",
    123,
).await?;
```

### Axum middleware

Enable the `axum` feature:

```toml
middle-monitor-sdk = { version = "0.1", features = ["axum"] }
```

One line to enable automatic capture: one trace per request, error status on 4xx/5xx, and 5xx responses reported to the Errors view.

```rust
use axum::{middleware::from_fn, routing::get, Router};

middle_monitor_sdk::init_simple();
let app: Router = Router::new()
    .route("/", get(handler))
    .layer(from_fn(middle_monitor_sdk::axum_middleware::middleware));
```

### Request logs

The middleware also writes one log line per failed request, so the Logs view carries traffic without the application calling `log` itself:

```text
GET /api/orders 500: pq: duplicate key
```

Carried as attributes: `http.method`, `http.route`, `http.status_code`, `duration_ms`. What gets through is decided by the log sampling rules — the defaults keep 2xx traffic out (that volume is what traces are for) and health probes out of the baseline:

| Response | Level | Logged by default |
|---|---|---|
| 2xx / 3xx | INFO | No |
| 4xx | WARN | Yes |
| 5xx | ERROR | Yes |
| `/health`, `/metrics`, `/ready` | — | No |

```rust
let mut cfg = new_config(api_url, service, token);
cfg.sampling.logs.levels = vec![LogLevel::Info];                       // every request
cfg.sampling.logs.always_capture_routes = vec!["/api/pay/*".into()];   // every hit on a route
init(Some(cfg));
```

### Correlating with host metrics

Every export is labelled with `host.name`, which is what lets Middle-Monitor line up a CPU or memory spike on a host with the traffic of the services running on it. Inside a container the OS hostname is the container ID and matches no host, so set the real one:

```yaml
environment:
  MIDDLE_MONITOR_HOSTNAME: host4   # as the host is named in Middle-Monitor
```

### Environment variables

The SDK automatically reads `MIDDLE_MONITOR_API_URL` if set:

```bash
export MIDDLE_MONITOR_API_URL=https://api.middlemonitor.io
```
