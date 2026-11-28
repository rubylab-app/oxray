//! Request inspector for Axum applications.
//!
//! Oxray is process-local. For each request it keeps the exchange (method, route,
//! status, duration, headers, query string and bodies), the tracing events inside
//! that request, the sqlx queries, and the outgoing calls made with its reqwest
//! middleware. It serves them as a UI and a JSON API under a mount path of your
//! app. Sensitive values are redacted before a capture is stored.
//!
//! # Mount it
//!
//! Build one [`Oxray`] handle and use it in three places: the tracing subscriber,
//! the router and the tower layer.
//!
//! ```rust,no_run
//! use std::net::SocketAddr;
//!
//! use axum::Router;
//! use axum::routing::get;
//! use tracing_subscriber::prelude::*;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let oxray = oxray::Oxray::builder().build()?;
//!     tracing_subscriber::registry()
//!         .with(oxray.tracing_layer())
//!         .try_init()?;
//!     let app = Router::new()
//!         .route("/", get(|| async { "ok" }))
//!         .merge(oxray.router())
//!         .layer(oxray.layer());
//!     let listener = tokio::net::TcpListener::bind("127.0.0.1:3000").await?;
//!     axum::serve(
//!         listener,
//!         app.into_make_service_with_connect_info::<SocketAddr>(),
//!     )
//!     .await?;
//!     Ok(())
//! }
//! ```
//!
//! Then open `http://127.0.0.1:3000/_oxray/`.
//! `into_make_service_with_connect_info::<SocketAddr>()` is required: without
//! `ConnectInfo`, Dev mode answers 403.
//!
//! An app that also logs to the terminal adds its `fmt` layer next to
//! [`Oxray::tracing_layer`] and gives it a filter of its own, so that the filter
//! does not hide the events Oxray reads. The README shows that setup.
//!
//! # Modes
//!
//! [`OxrayBuilder::build`] picks the [`Mode`]. You do not pass it in.
//!
//! - `Dev`: a debug build, unless `OXRAY=off`. The mount serves the UI and the
//!   API, and requests outside it are recorded. The mount only answers requests
//!   from the same machine that use a local `Host` and carry no proxy headers.
//! - `Disabled`: a release build, or `OXRAY=off` in any build. The mount answers
//!   404 and nothing is stored.
//!
//! # Feature flags
//!
//! No feature is on by default.
//!
//! - `reqwest`: adds `Oxray::reqwest_middleware`, which records the outgoing calls
//!   made through a `reqwest_middleware` client.

#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod api;
mod capture;
mod collect;
mod guard;
mod layer;
mod markdown;
#[cfg(feature = "reqwest")]
mod outgoing;
mod oxray;
mod redact;
mod sql;
mod store;
mod trace;
mod ui;

pub use capture::{
    BacktraceFrame, BodyCapture, BodyEncoding, Capture, CapturePage, CaptureSummary, ErrorEntry,
    ErrorKind, Flags, Header, LogEntry, Message, NPlusOne, OutgoingCall, QueryEntry, Redaction,
    SummaryCounts, SummaryFlags,
};
pub use layer::OxrayLayer;
#[cfg(feature = "reqwest")]
pub use outgoing::OxrayMiddleware;
pub use oxray::{Error, Mode, Oxray, OxrayBuilder};
pub use trace::OxrayTracingLayer;

use std::time::Duration;

/// Formats a duration for the interface (`74 µs`, `1.2 ms`, `812 ms`, `1.24 s`, `1 min 4 s`).
pub fn format_duration(duration: Duration) -> String {
    let _release_profile = cfg!(oxray_release_profile);
    format_micros(duration.as_micros())
}

fn format_micros(micros: u128) -> String {
    const MILLISECOND: u128 = 1_000;
    const TEN_MILLISECONDS: u128 = 10_000;
    const SECOND: u128 = 1_000_000;
    const MINUTE: u128 = 60_000_000;

    if micros < MILLISECOND {
        return format!("{micros} µs");
    }
    if micros < TEN_MILLISECONDS {
        let tenths = (micros + 50) / 100;
        return format!("{}.{} ms", tenths / 10, tenths % 10);
    }
    if micros < SECOND {
        return format!("{} ms", (micros + 500) / 1_000);
    }
    if micros < MINUTE {
        let centiseconds = (micros + 5_000) / 10_000;
        return format!("{}.{:02} s", centiseconds / 100, centiseconds % 100);
    }
    let total_seconds = (micros + 500_000) / 1_000_000;
    let minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    if seconds == 0 {
        format!("{minutes} min")
    } else {
        format!("{minutes} min {seconds} s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_duration_buckets() {
        let cases = [
            (Duration::from_micros(0), "0 µs"),
            (Duration::from_micros(74), "74 µs"),
            (Duration::from_micros(999), "999 µs"),
            (Duration::from_micros(1_000), "1.0 ms"),
            (Duration::from_micros(1_200), "1.2 ms"),
            (Duration::from_micros(9_999), "10.0 ms"),
            (Duration::from_micros(10_000), "10 ms"),
            (Duration::from_micros(812_000), "812 ms"),
            (Duration::from_micros(1_000_000), "1.00 s"),
            (Duration::from_micros(1_240_000), "1.24 s"),
            (Duration::from_micros(59_500_000), "59.50 s"),
            (Duration::from_secs(60), "1 min"),
            (Duration::from_secs(64), "1 min 4 s"),
            (Duration::from_secs(125), "2 min 5 s"),
            (Duration::from_nanos(1_500), "1 µs"),
        ];
        for (duration, expected) in cases {
            assert_eq!(format_duration(duration), expected, "{duration:?}");
        }
    }
}
