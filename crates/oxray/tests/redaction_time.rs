//! Redaction takes time in proportion to its input. These tests have their own
//! binary and take turns, so that nothing competes with a measurement.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use oxray::{Capture, Oxray};

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

const SMALL: usize = 4 * 1024;
// Eight times the input costs about eight times as long when the work is linear,
// and about sixty-four when it is quadratic. A ratio also holds on a slow machine.
const LARGE: usize = 8 * SMALL;
const MOST_GROWTH: u32 = 24;

fn time(
    oxray: &Oxray,
    base: &Capture,
    content_type: &str,
    text: &str,
    truncated: bool,
) -> Duration {
    let mut capture = base.clone();
    capture.request.body.content_type = Some(content_type.to_owned());
    capture.request.body.text = Some(text.to_owned());
    capture.request.body.truncated = truncated;
    let started = Instant::now();
    oxray.redact(&mut capture);
    started.elapsed()
}

fn assert_linear(content_type: &str, truncated: bool, make: impl Fn(usize) -> String) {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let oxray = Oxray::builder().build().unwrap_or_else(|error| {
        unreachable!("the default builder is valid: {error}");
    });
    let base: Capture = serde_json::from_str(include_str!("fixtures/capture_v1.json"))
        .unwrap_or_else(|error| unreachable!("the fixture is a capture: {error}"));
    let (small_text, large_text) = (make(SMALL), make(LARGE));
    let (mut small, mut large) = (Duration::MAX, Duration::MAX);
    // They alternate, so that a slow moment of the machine reaches both.
    for _ in 0..7 {
        small = small.min(time(&oxray, &base, content_type, &small_text, truncated));
        large = large.min(time(&oxray, &base, content_type, &large_text, truncated));
    }
    assert!(
        large < small * MOST_GROWTH,
        "{SMALL} bytes took {small:?} and {LARGE} bytes took {large:?}"
    );
}

#[test]
fn truncated_json_with_escaped_quotes_is_scanned_in_linear_time() {
    assert_linear("application/json", true, |bytes| {
        let item = r#"{\"a\":\"b\"}"#;
        format!(r#"{{"payload":"{}"#, item.repeat(bytes / item.len()))
    });
}

#[test]
fn a_long_run_of_digit_groups_is_scanned_in_linear_time() {
    assert_linear("text/plain", false, |bytes| "1 ".repeat(bytes / 2));
}

#[test]
fn many_urls_in_one_text_are_scanned_in_linear_time() {
    assert_linear("text/plain", false, |bytes| {
        "see a://h/p?q=1. ".repeat(bytes / 17)
    });
}

#[test]
fn a_long_query_is_redacted_in_linear_time() {
    assert_linear("application/x-www-form-urlencoded", false, |bytes| {
        "pin=1&c=4242+4242+4242+4242&".repeat(bytes / 28)
    });
}

fn passes_luhn(number: &str) -> bool {
    let sum: u32 = number
        .bytes()
        .rev()
        .enumerate()
        .map(|(index, byte)| {
            let digit = u32::from(byte - b'0') * (1 + (index as u32 % 2));
            if digit > 9 { digit - 9 } else { digit }
        })
        .sum();
    sum.is_multiple_of(10)
}

#[test]
fn card_keys_that_end_alike_are_renamed_in_linear_time() {
    // `"<16 digits>":1,` is 21 bytes, so the large input holds 1,500 of them.
    let cards: Vec<String> = (0_u32..)
        .map(|middle| format!("4{middle:011}4444"))
        .filter(|number| passes_luhn(number))
        .take(LARGE / 21)
        .collect();
    assert_linear("application/json", false, |bytes| {
        let fields: Vec<String> = cards
            .iter()
            .take(bytes / 21)
            .map(|card| format!("\"{card}\":1"))
            .collect();
        format!("{{{}}}", fields.join(","))
    });
}
