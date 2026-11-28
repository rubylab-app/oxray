//! Registering `Oxray::tracing_layer` must not change what the app's own layers
//! receive, and must not make the app evaluate events that nobody reads.

use std::collections::BTreeSet;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::routing::get;
use oxray::{Mode, Oxray};
use tower::ServiceExt;
use tracing::{Event, Subscriber};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::Context;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, Layer};

const TEST_NAME: &str = "registering_the_layer_leaves_the_apps_logging_alone";
const CHILD: &str = "OXRAY_APP_LOGS_SETUP";

const SETUPS: [&str; 7] = [
    "info-fmt-then-oxray",
    "oxray-then-info-fmt",
    "bare-fmt-then-oxray",
    "oxray-then-bare-fmt",
    "global-info-filter",
    "user-filtered-oxray",
    "boxed-layers",
];

const APP_TARGETS: [&str; 8] = [
    "app",
    "hyper::probe",
    "h2::probe",
    "tokio::probe",
    "tower::probe",
    "rustls::probe",
    "reqwest::probe",
    "oxray::probe",
];

macro_rules! every_level {
    ($($target:literal),+) => {$(
        tracing::error!(target: $target, "probe");
        tracing::warn!(target: $target, "probe");
        tracing::info!(target: $target, "probe");
        tracing::debug!(target: $target, "probe");
        tracing::trace!(target: $target, "probe");
    )+};
}

#[derive(Clone, Default)]
struct Seen(Arc<Mutex<BTreeSet<String>>>);

impl Seen {
    fn take(&self) -> BTreeSet<String> {
        self.0
            .lock()
            .map(|mut seen| std::mem::take(&mut *seen))
            .unwrap_or_default()
    }

    fn add(&self, entry: String) {
        if let Ok(mut seen) = self.0.lock() {
            seen.insert(entry);
        }
    }

    fn evaluate(&self, label: &str) -> bool {
        self.add(label.to_owned());
        true
    }
}

impl<S: Subscriber> Layer<S> for Seen {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        self.add(format!("{} {}", metadata.target(), metadata.level()));
    }
}

fn install(setup: &str, oxray: &Oxray, app: Seen) -> bool {
    let registry = tracing_subscriber::registry();
    let info = || EnvFilter::new("info");
    match setup {
        "info-fmt-then-oxray" => registry
            .with(app.with_filter(info()))
            .with(oxray.tracing_layer())
            .try_init(),
        "oxray-then-info-fmt" => registry
            .with(oxray.tracing_layer())
            .with(app.with_filter(info()))
            .try_init(),
        "bare-fmt-then-oxray" => registry.with(app).with(oxray.tracing_layer()).try_init(),
        "oxray-then-bare-fmt" => registry.with(oxray.tracing_layer()).with(app).try_init(),
        "global-info-filter" => registry
            .with(info())
            .with(app)
            .with(oxray.tracing_layer())
            .try_init(),
        "user-filtered-oxray" => registry
            .with(app.with_filter(info()))
            .with(oxray.tracing_layer().with_filter(LevelFilter::INFO))
            .try_init(),
        "boxed-layers" => registry
            .with(vec![
                app.with_filter(info()).boxed(),
                oxray.tracing_layer().boxed(),
            ])
            .try_init(),
        _ => return false,
    }
    .is_ok()
}

fn app_wants_every_level(setup: &str) -> bool {
    matches!(setup, "bare-fmt-then-oxray" | "oxray-then-bare-fmt")
}

fn expected_app_events(setup: &str) -> BTreeSet<String> {
    let levels: &[&str] = if app_wants_every_level(setup) {
        &["ERROR", "WARN", "INFO", "DEBUG", "TRACE"]
    } else {
        &["ERROR", "WARN", "INFO"]
    };
    APP_TARGETS
        .iter()
        .flat_map(|target| levels.iter().map(move |level| format!("{target} {level}")))
        .collect()
}

// Field values are only evaluated for an enabled event, so this shows what the
// process pays for.
fn evaluated_fields(spent: &Seen) -> BTreeSet<String> {
    spent.take();
    tracing::debug!(target: "hyper::cost", paid = spent.evaluate("dependency debug"), "cost");
    tracing::trace!(target: "hyper::cost", paid = spent.evaluate("dependency trace"), "cost");
    tracing::debug!(target: "app::cost", paid = spent.evaluate("app debug"), "cost");
    tracing::trace!(target: "app::cost", paid = spent.evaluate("app trace"), "cost");
    spent.take()
}

fn expected_evaluated_fields(setup: &str, mode: Mode) -> BTreeSet<String> {
    let labels: &[&str] = if app_wants_every_level(setup) {
        &[
            "dependency debug",
            "dependency trace",
            "app debug",
            "app trace",
        ]
    } else if mode == Mode::Dev
        && matches!(
            setup,
            "info-fmt-then-oxray" | "oxray-then-info-fmt" | "boxed-layers"
        )
    {
        &["app debug"]
    } else {
        &[]
    };
    labels.iter().map(|label| (*label).to_owned()).collect()
}

async fn captured_logs(oxray: &Oxray) -> Option<BTreeSet<String>> {
    let app = Router::new()
        .route(
            "/logs",
            get(|| async {
                every_level!("app", "hyper::probe");
                "ok"
            }),
        )
        .merge(oxray.router())
        .layer(oxray.layer());
    let request = http::Request::builder()
        .uri("/logs")
        .body(Body::empty())
        .ok()?;
    let response = app.oneshot(request).await.ok()?;
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .ok()?;
    Some(
        oxray
            .latest_capture()?
            .logs
            .iter()
            .map(|log| format!("{} {}", log.target, log.level))
            .collect(),
    )
}

async fn check_setup(setup: &str, oxray: Oxray) {
    let app = Seen::default();
    assert!(install(setup, &oxray, app.clone()), "install {setup}");

    every_level!(
        "app",
        "hyper::probe",
        "h2::probe",
        "tokio::probe",
        "tower::probe",
        "rustls::probe",
        "reqwest::probe",
        "oxray::probe"
    );
    assert_eq!(app.take(), expected_app_events(setup), "app events");

    assert_eq!(
        evaluated_fields(&Seen::default()),
        expected_evaluated_fields(setup, oxray.mode()),
        "evaluated fields"
    );
    app.take();

    if oxray.mode() == Mode::Dev && setup != "global-info-filter" {
        let lowest: &[&str] = if setup == "user-filtered-oxray" {
            &["ERROR", "WARN", "INFO"]
        } else {
            &["ERROR", "WARN", "INFO", "DEBUG"]
        };
        let expected: BTreeSet<String> =
            lowest.iter().map(|level| format!("app {level}")).collect();
        assert_eq!(captured_logs(&oxray).await, Some(expected), "captured logs");
        let during: BTreeSet<String> = app
            .take()
            .into_iter()
            .filter(|entry| !entry.starts_with("oxray "))
            .collect();
        let expected: BTreeSet<String> = expected_app_events(setup)
            .into_iter()
            .filter(|entry| entry.starts_with("app ") || entry.starts_with("hyper::probe "))
            .collect();
        assert_eq!(during, expected, "app events during a request");
    }
}

#[test]
fn registering_the_layer_leaves_the_apps_logging_alone() {
    if let Ok(setup) = std::env::var(CHILD) {
        let oxray = Oxray::builder().build().unwrap();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(check_setup(&setup, oxray));
        return;
    }
    let mut failures = Vec::new();
    for off in [false, true] {
        for setup in SETUPS {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", TEST_NAME]).env(CHILD, setup);
            if off {
                child.env("OXRAY", "off");
            } else {
                child.env_remove("OXRAY");
            }
            let output = child.output().unwrap();
            if !output.status.success() {
                let report = String::from_utf8_lossy(&output.stdout);
                let reason: Vec<&str> = report
                    .lines()
                    .skip_while(|line| !line.contains("panicked at"))
                    .skip(1)
                    .take(1)
                    .collect();
                failures.push(format!("OXRAY off={off} {setup}: {}", reason.join(" ")));
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}
