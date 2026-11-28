//! The mounted shell injects its path and a strict content security policy.

#[path = "common/mod.rs"]
mod support;

use axum::body::Body;
use http::StatusCode;

#[tokio::test]
async fn shell_injects_the_mount_and_serves_hashed_assets() {
    let oxray = oxray::Oxray::builder().build().unwrap();
    let (status, headers, body) = support::call(
        support::stack(oxray.clone(), true),
        support::request("GET", "/_oxray", "127.0.0.1", Body::empty()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (slash_status, _, slash_body) = support::call(
        support::stack(oxray.clone(), true),
        support::request("GET", "/_oxray/", "127.0.0.1", Body::empty()),
    )
    .await;
    assert_eq!(slash_status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&slash_body).contains("oxray-mount"));
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("<base href=\"/_oxray/\">"));
    assert!(html.contains("<meta name=\"oxray-mount\" content=\"/_oxray\">"));
    assert!(headers.iter().any(|(name, value)| {
        name == "content-security-policy"
            && value == "default-src 'self'; base-uri 'self'; frame-ancestors 'none'"
    }));

    let (deep_status, _, deep_body) = support::call(
        support::stack(oxray.clone(), true),
        support::request(
            "GET",
            "/_oxray/r/0193f2c4-7a1e-7c3d-9f42-6b1d2e8a51c7",
            "127.0.0.1",
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(deep_status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&deep_body).contains("oxray-mount"));

    let (asset_status, asset_headers, asset_body) = support::call(
        support::stack(oxray, true),
        support::request(
            "GET",
            "/_oxray/assets/theme-init.js",
            "127.0.0.1",
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(asset_status, StatusCode::OK);
    assert!(!asset_body.is_empty());
    assert!(
        asset_headers.iter().any(|(name, value)| {
            name == "content-type" && value.starts_with("text/javascript")
        })
    );
}

#[tokio::test]
async fn dotted_mount_slash_serves_the_shell() {
    let oxray = oxray::Oxray::builder()
        .mount("/v1.0/oxray")
        .build()
        .unwrap();
    let (status, _, body) = support::call(
        support::stack(oxray.clone(), true),
        support::request("GET", "/v1.0/oxray/", "127.0.0.1", Body::empty()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8_lossy(&body);
    assert!(html.contains("<base href=\"/v1.0/oxray/\">"));
    assert!(html.contains("<meta name=\"oxray-mount\" content=\"/v1.0/oxray\">"));

    let (asset_status, asset_headers, asset_body) = support::call(
        support::stack(oxray.clone(), true),
        support::request(
            "GET",
            "/v1.0/oxray/assets/theme-init.js",
            "127.0.0.1",
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(asset_status, StatusCode::OK);
    assert!(!asset_body.is_empty());
    assert!(
        asset_headers.iter().any(|(name, value)| {
            name == "content-type" && value.starts_with("text/javascript")
        })
    );

    let (missing_status, _, _) = support::call(
        support::stack(oxray, true),
        support::request(
            "GET",
            "/v1.0/oxray/assets/missing.js",
            "127.0.0.1",
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(missing_status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn hashed_assets_are_immutable_and_the_rest_are_revalidated() {
    let oxray = oxray::Oxray::builder().build().unwrap();
    let (_, _, shell) = get(&oxray, "/_oxray/").await;
    let shell = String::from_utf8_lossy(&shell).into_owned();
    let scripts_and_styles = references(&shell, "\"./assets/", '"');
    let hashed: Vec<&String> = scripts_and_styles
        .iter()
        .filter(|name| name.starts_with("index-"))
        .collect();
    assert_eq!(hashed.len(), 2, "{scripts_and_styles:?}");

    let mut fonts = Vec::new();
    for name in &hashed {
        let (status, headers, body) = get(&oxray, &format!("/_oxray/assets/{name}")).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert_eq!(
            cache_control(&headers),
            Some("max-age=31536000, immutable"),
            "{name}"
        );
        if name.ends_with(".css") {
            fonts = references(&String::from_utf8_lossy(&body), "url(./", ')');
        }
    }

    assert_eq!(fonts.len(), 2, "{fonts:?}");
    for name in &fonts {
        let (status, headers, _) = get(&oxray, &format!("/_oxray/assets/{name}")).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert_eq!(
            cache_control(&headers),
            Some("max-age=31536000, immutable"),
            "{name}"
        );
    }

    for name in ["theme-init.js", "favicon.svg"] {
        let (status, headers, _) = get(&oxray, &format!("/_oxray/assets/{name}")).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert_eq!(cache_control(&headers), Some("no-cache"), "{name}");
    }

    let (status, headers, _) = get(&oxray, "/_oxray/assets/index-AAAAAAAA.js").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(cache_control(&headers), None);
}

async fn get(oxray: &oxray::Oxray, path: &str) -> (StatusCode, Vec<(String, String)>, Vec<u8>) {
    let (status, headers, body) = support::call(
        support::stack(oxray.clone(), true),
        support::request("GET", path, "127.0.0.1", Body::empty()),
    )
    .await;
    (status, headers, body.to_vec())
}

fn references(text: &str, prefix: &str, end: char) -> Vec<String> {
    text.split(prefix)
        .skip(1)
        .filter_map(|rest| rest.split(end).next())
        .map(str::to_owned)
        .collect()
}

fn cache_control(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .find(|(name, _)| name == "cache-control")
        .map(|(_, value)| value.as_str())
}
