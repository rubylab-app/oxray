//! Redaction runs on the thread of the request, so a capture with nothing to
//! hide has to cost next to no memory, however big it is. dhat counts for the
//! whole process, so this binary holds a single test.

use std::hint::black_box;

use oxray::{Capture, Header, LogEntry, Oxray, QueryEntry};
use serde_json::{Value, json};

#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

/// How many allocations `work` makes.
fn allocations(work: impl FnOnce()) -> u64 {
    let before = dhat::HeapStats::get().total_blocks;
    work();
    dhat::HeapStats::get().total_blocks - before
}

/// A capture without secrets: headers, a query, logs with fields and queries,
/// with short numbers all over. It has no URL and no response.
fn clean(entries: u64, content_type: &str, body: String) -> Capture {
    let mut capture: Capture = serde_json::from_str(include_str!("fixtures/capture_v1.json"))
        .unwrap_or_else(|error| unreachable!("the fixture is a capture: {error}"));
    capture.path = "/orders/1042".to_owned();
    capture.query = "page=2&sort_by=name".to_owned();
    capture.request.headers = [
        ("host", "127.0.0.1:3000"),
        ("content-type", content_type),
        ("user-agent", "curl/8.7.1"),
        ("x-request_id", "order 1042, try 3"),
    ]
    .map(|(name, value)| Header {
        name: name.to_owned(),
        value: value.to_owned(),
    })
    .to_vec();
    capture.request.body.content_type = Some(content_type.to_owned());
    capture.request.body.text = Some(body);
    capture.request.body.truncated = false;
    capture.response = None;
    capture.logs = (0..entries)
        .map(|step| LogEntry {
            offset_us: step,
            level: "INFO".to_owned(),
            target: "app::orders".to_owned(),
            message: "handled step 3 of order 1042".to_owned(),
            fields: [
                ("order_id".to_owned(), json!(1042)),
                ("User-Name".to_owned(), json!("ana")),
                ("items".to_owned(), json!([1, 2, { "unit_price": 1999 }])),
            ]
            .into_iter()
            .collect(),
        })
        .collect();
    capture.queries = (0..entries)
        .map(|step| QueryEntry {
            offset_us: step,
            duration_us: 100,
            sql: "select name from users where id = 7".to_owned(),
            fingerprint: "select name from users where id = ?".to_owned(),
            rows_affected: None,
            rows_returned: Some(1),
        })
        .collect();
    capture.outgoing.clear();
    capture.errors.clear();
    capture.n_plus_one.clear();
    capture.redactions.clear();
    capture
}

/// Redacts a copy of `capture`, which must come out unchanged, and counts.
fn redaction_of(oxray: &Oxray, capture: &Capture) -> u64 {
    let mut redacted = capture.clone();
    let used = allocations(|| oxray.redact(black_box(&mut redacted)));
    assert_eq!(&redacted, capture, "nothing here is secret");
    used
}

#[test]
fn a_capture_with_nothing_to_hide_costs_next_to_no_allocations() {
    let _profiler = dhat::Profiler::builder().testing().build();
    let oxray = Oxray::builder().build().unwrap();
    let text = |size: usize| {
        "order 1042 shipped on day 7. "
            .chars()
            .cycle()
            .take(size)
            .collect::<String>()
    };
    let form = |pairs: usize| {
        (0..pairs)
            .map(|index| format!("line_item{index}=blue+mug"))
            .collect::<Vec<_>>()
            .join("&")
    };

    let mut seen = Vec::new();
    for (name, capture) in [
        ("small text", clean(2, "text/plain", text(256))),
        ("large text", clean(50, "text/plain", text(64 * 1024))),
        (
            "large form",
            clean(50, "application/x-www-form-urlencoded", form(400)),
        ),
    ] {
        seen.push((name, redaction_of(&oxray, &capture)));
    }
    assert!(seen.iter().all(|(_, used)| *used <= 4), "{seen:?}");

    // JSON has to be parsed and written back. Walking it adds nothing per node.
    let items: Vec<Value> = (0..100)
        .map(|index| json!({ "item_id": index, "name": "mug", "tags": ["a", "b"], "ok": true }))
        .collect();
    let body = json!({ "items": items }).to_string();
    let parsing = allocations(|| {
        let value: Value = serde_json::from_str(&body).unwrap();
        black_box(serde_json::to_string(&value).unwrap());
    });
    let used = redaction_of(&oxray, &clean(0, "application/json", body));
    assert!(
        used <= parsing + 4,
        "{used} against {parsing} to parse and write"
    );
}
