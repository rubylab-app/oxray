//! With Oxray off, an app behaves as it does without Oxray and Oxray keeps
//! nothing, whichever of its entry points the app uses.

#![cfg(feature = "reqwest")]

use std::error::Error;
use std::net::SocketAddr;
use std::process::Command;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ConnectInfo;
use axum::routing::{get, post};
use http::{Request, StatusCode};
use oxray::{Mode, Oxray};
use reqwest_middleware::ClientWithMiddleware;
use tower::ServiceExt;
use tracing_subscriber::prelude::*;

const TEST_NAME: &str = "every_entry_point_is_inert_when_oxray_is_off";
const CHILD: &str = "OXRAY_INERT_CHILD";

type Reply = (StatusCode, Vec<(String, String)>, Bytes);
type Fallible<T> = Result<T, Box<dyn Error>>;

async fn upstream() -> Fallible<SocketAddr> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let app = Router::new().route("/echo", post(|body: Bytes| async move { body }));
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(address)
}

// A failed call becomes the text of the reply, so the assertions show it.
async fn call_upstream(client: ClientWithMiddleware, url: String) -> String {
    let sent = client
        .post(url)
        .header("authorization", "Bearer not-a-real-token")
        .body("outgoing body")
        .send()
        .await;
    match sent {
        Ok(response) => response
            .text()
            .await
            .unwrap_or_else(|error| error.to_string()),
        Err(error) => error.to_string(),
    }
}

fn routes(client: ClientWithMiddleware, url: String) -> Router {
    Router::new().route(
        "/work",
        get(move || {
            let (client, url) = (client.clone(), url.clone());
            async move {
                tracing::info!("working");
                call_upstream(client, url).await
            }
        }),
    )
}

async fn send(app: Router, path: &str) -> Fallible<Reply> {
    let mut request = Request::builder()
        .uri(path)
        .header("host", "127.0.0.1")
        .body(Body::empty())?;
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 9))));
    let response = app.oneshot(request).await?;
    let status = response.status();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| (name.to_string(), format!("{value:?}")))
        .collect();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    Ok((status, headers, body))
}

async fn check_inert() -> Fallible<()> {
    let oxray = Oxray::builder().build()?;
    assert_eq!(oxray.mode(), Mode::Disabled);
    tracing_subscriber::registry()
        .with(oxray.tracing_layer())
        .try_init()?;
    let url = format!("http://{}/echo", upstream().await?);
    let plain = reqwest_middleware::ClientBuilder::new(reqwest::Client::new()).build();
    let wrapped = reqwest_middleware::ClientBuilder::new(reqwest::Client::new())
        .with(oxray.reqwest_middleware())
        .build();

    let mut expected = send(routes(plain, url.clone()), "/work").await?;
    let app = routes(wrapped.clone(), url.clone())
        .merge(oxray.router())
        .layer(oxray.layer());
    let mut with = send(app.clone(), "/work").await?;
    let outside_a_request = call_upstream(wrapped, url).await;

    assert_eq!(expected.0, StatusCode::OK);
    assert_eq!(expected.2, "outgoing body");
    with.1.retain(|(name, _)| name != "date");
    expected.1.retain(|(name, _)| name != "date");
    assert_eq!(with, expected, "the response with Oxray");
    assert_eq!(outside_a_request, "outgoing body");
    for path in [
        "/_oxray",
        "/_oxray/",
        "/_oxray/api/captures",
        "/_oxray/api/captures/unknown/markdown",
        "/_oxray/api/meta",
        "/_oxray/assets/favicon.svg",
    ] {
        assert_eq!(
            send(app.clone(), path).await?.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert!(oxray.latest_capture().is_none());
    assert!(oxray.capture("unknown").is_none());
    assert_eq!(oxray.pending_outgoing(), 0, "outgoing calls kept");
    Ok(())
}

#[test]
fn every_entry_point_is_inert_when_oxray_is_off() {
    if std::env::var_os(CHILD).is_some() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(check_inert())
            .unwrap();
        return;
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST_NAME])
        .env("OXRAY", "off")
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}
