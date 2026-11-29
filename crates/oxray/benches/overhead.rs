//! Local overhead samples for `cargo xtask bench`.

use std::io::Write;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::routing::post;
use http::{Request, StatusCode};
use oxray::{Mode, Oxray};
use tower::ServiceExt;
use tracing_subscriber::prelude::*;

const LOGS_PER_REQUEST: usize = 10;
const QUERIES_PER_REQUEST: usize = 5;
const REQUEST_BYTES: usize = 1024;
// The warmup also fills the store, so the samples include evicting old captures.
const WARMUP: usize = 2_000;
const SAMPLES: usize = 20_000;
const STATEMENT: &str = "\n\nSELECT id, amount, status\nFROM charges\nWHERE psp = 'acme' AND amount > 500\nORDER BY id DESC\nLIMIT 20\n";

type Fallible<T> = Result<T, Box<dyn std::error::Error>>;

fn main() -> Fallible<()> {
    let case = std::env::var("OXRAY_BENCH").unwrap_or_else(|_| "baseline".to_owned());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let times = runtime.block_on(run(&case))?;
    let mut out = std::io::stdout();
    writeln!(out, "median_ns {}", percentile(&times, 50))?;
    writeln!(out, "p99_ns {}", percentile(&times, 99))?;
    Ok(())
}

async fn run(case: &str) -> Fallible<Vec<u128>> {
    let (with_oxray, with_sql) = match case {
        "baseline" => (false, false),
        "disabled" | "dev" => (true, false),
        "dev_sql" => (true, true),
        other => return Err(format!("unknown case {other}").into()),
    };
    let mut app = if with_sql {
        Router::new().route("/echo", post(echo_with_queries))
    } else {
        Router::new().route("/echo", post(echo))
    };
    let mut handle = None;
    if with_oxray {
        let oxray = Oxray::builder().build()?;
        tracing_subscriber::registry()
            .with(oxray.tracing_layer())
            .try_init()?;
        app = app.merge(oxray.router()).layer(oxray.layer());
        handle = Some(oxray);
    }
    let mut times = sample(&app).await?;
    if let Some(oxray) = handle {
        check_recorded(&oxray, with_sql)?;
    }
    times.sort_unstable();
    Ok(times)
}

async fn sample(app: &Router) -> Fallible<Vec<u128>> {
    let mut times = Vec::with_capacity(SAMPLES);
    for index in 0..WARMUP + SAMPLES {
        let request = Request::builder()
            .method("POST")
            .uri("/echo")
            .body(Body::from(vec![1_u8; REQUEST_BYTES]))?;
        let started = Instant::now();
        let response = match app.clone().oneshot(request).await {
            Ok(response) => response,
            Err(error) => match error {},
        };
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        let elapsed = started.elapsed().as_nanos();
        if status != StatusCode::OK || body.len() != REQUEST_BYTES {
            return Err(format!("unexpected response {status}, {} bytes", body.len()).into());
        }
        if index >= WARMUP {
            times.push(elapsed);
        }
    }
    Ok(times)
}

/// A figure only means something if Oxray did the work it is meant to cost.
fn check_recorded(oxray: &Oxray, with_sql: bool) -> Fallible<()> {
    let capture = oxray.latest_capture();
    if oxray.mode() == Mode::Disabled {
        return match capture {
            None => Ok(()),
            Some(_) => Err("disabled mode stored a capture".into()),
        };
    }
    let capture = capture.ok_or("dev mode stored no capture")?;
    let queries = if with_sql { QUERIES_PER_REQUEST } else { 0 };
    // The repeated statement must also be grouped, which is part of the cost.
    let expected = (LOGS_PER_REQUEST, queries, usize::from(with_sql), 0);
    let recorded = (
        capture.logs.len(),
        capture.queries.len(),
        capture.n_plus_one.len(),
        capture.flags.dropped_events,
    );
    if recorded != expected {
        return Err(format!(
            "the last capture has (logs, queries, n+1 groups, dropped) = {recorded:?}, \
             expected {expected:?}"
        )
        .into());
    }
    Ok(())
}

fn percentile(sorted: &[u128], percent: usize) -> u128 {
    sorted[(sorted.len() - 1) * percent / 100]
}

async fn echo(body: Bytes) -> Bytes {
    for index in 0..LOGS_PER_REQUEST {
        tracing::info!(target: "bench", index, "tick");
    }
    body
}

// A real database would bury Oxray's cost under the noise of its worker thread,
// so these are the fields sqlx logs for a query. `sqlx_query_shape` checks that
// shape against sqlx itself.
async fn echo_with_queries(body: Bytes) -> Bytes {
    for _ in 0..QUERIES_PER_REQUEST {
        tracing::debug!(
            target: "sqlx::query",
            summary = "SELECT id, amount, status …",
            db.statement = STATEMENT,
            rows_affected = 0_u64,
            rows_returned = 20_u64,
            elapsed = ?Duration::from_micros(250),
            elapsed_secs = 0.000_25_f64,
        );
    }
    echo(body).await
}
