//! Card numbers next to other numbers are masked, and redaction stays linear.

use std::time::{Duration, Instant};

use oxray::{Capture, Header, Oxray};
use proptest::prelude::*;

const CARD_NUMBERS: [&str; 5] = [
    "4242424242424242",
    "5555555555554444",
    "378282246310005",
    "4222222222222",
    "032180000118359719",
];

fn fixture() -> Capture {
    serde_json::from_str(include_str!("fixtures/capture_v1.json")).unwrap_or_else(|error| {
        unreachable!("the fixture is a capture: {error}");
    })
}

fn redacted_body(oxray: &Oxray, content_type: &str, text: &str, truncated: bool) -> String {
    let mut capture = fixture();
    capture.request.body.content_type = Some(content_type.to_owned());
    capture.request.body.text = Some(text.to_owned());
    capture.request.body.truncated = truncated;
    oxray.redact(&mut capture);
    capture.request.body.text.unwrap_or_default()
}

fn digits(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

#[test]
fn a_number_after_a_card_does_not_hide_the_card() {
    let oxray = Oxray::builder().build().unwrap();
    for (text, expected) in [
        ("card 4242424242424242 12/25", "card •••• 4242 12/25"),
        ("4242424242424242 100 MXN", "•••• 4242 100 MXN"),
        ("card 4242424242424242 123", "card •••• 4242 123"),
        ("card 4242 4242 4242 4242 12/25", "card •••• 4242 12/25"),
        ("ref 12 4242424242424242", "ref 12 •••• 4242"),
        (
            "pan 4242-4242-4242-4242 - 3 intentos",
            "pan •••• 4242 - 3 intentos",
        ),
        ("clabe 032180000118359719 2", "clabe •••• 9719 2"),
        ("4242424242424242 5555555555554444", "•••• 4242 •••• 4444"),
        ("amex 378282246310005 1234", "amex •••• 0005 1234"),
        ("amex 3782 822463 10005 1234", "amex •••• 0005 1234"),
        ("visa13 4222222222222 7", "visa13 •••• 2222 7"),
        ("order 12 34 56", "order 12 34 56"),
    ] {
        assert_eq!(
            redacted_body(&oxray, "text/plain", text, false),
            expected,
            "{text}"
        );
    }
}

#[test]
fn headers_and_json_strings_get_the_same_rule() {
    let oxray = Oxray::builder().build().unwrap();
    assert_eq!(
        redacted_body(
            &oxray,
            "application/json",
            r#"{"note":"4242424242424242 12/25"}"#,
            false
        ),
        r#"{"note":"•••• 4242 12/25"}"#
    );
    let mut capture = fixture();
    capture.request.headers = vec![Header {
        name: "x-note".to_owned(),
        value: "4242424242424242 12".to_owned(),
    }];
    oxray.redact(&mut capture);
    assert_eq!(capture.request.headers[0].value, "•••• 4242 12");
    assert!(
        capture
            .redactions
            .iter()
            .any(|hit| hit.rule == "pan" && hit.path == "/request/headers/x-note")
    );
}

// The second card has a digit glued in front. A longer tail that reaches into
// the first card also passes the check by chance.
#[test]
fn a_card_glued_to_a_digit_after_another_card_is_masked() {
    let oxray = Oxray::builder().build().unwrap();
    assert_eq!(
        redacted_body(
            &oxray,
            "text/plain",
            "4242424242424242 24242424242424242",
            false
        ),
        "•••• 4242 2•••• 4242"
    );
}

#[test]
fn a_card_glued_to_digits_is_masked_in_the_middle_of_a_run() {
    let oxray = Oxray::builder().build().unwrap();
    assert_eq!(
        redacted_body(
            &oxray,
            "text/plain",
            "771210-59378282246310005 4222222222222",
            false
        ),
        "771210-59•••• 0005 •••• 2222"
    );
}

// The tolerant scanner also reads a key that an escaped quote opens.
#[test]
fn a_key_opened_by_an_escaped_quote_is_still_redacted() {
    let oxray = Oxray::builder().build().unwrap();
    let out = redacted_body(
        &oxray,
        "application/json",
        r#"{"note":"x \"pin": 987654"#,
        true,
    );
    assert!(!out.contains("987654"), "{out}");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn digit_groups_around_a_card_never_expose_it(
        card in proptest::sample::select(&CARD_NUMBERS[..]),
        before in proptest::collection::vec("[0-9]{1,6}", 0..4),
        after in proptest::collection::vec("[0-9]{1,6}", 0..4),
        separator in proptest::sample::select(&[" ", "-"][..]),
        grouped in any::<bool>(),
    ) {
        let oxray = Oxray::builder().build().unwrap();
        let written = if grouped {
            card.as_bytes()
                .chunks(4)
                .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
                .collect::<Vec<_>>()
                .join(separator)
        } else {
            card.to_owned()
        };
        let mut groups = before;
        groups.push(written);
        groups.extend(after);
        let text = groups.join(separator);
        let out = redacted_body(&oxray, "text/plain", &text, false);
        prop_assert!(!digits(&out).contains(&card[..12]), "{text} -> {out}");
    }
}

fn fastest(oxray: &Oxray, content_type: &str, text: &str, truncated: bool) -> Duration {
    (0..5)
        .map(|_| {
            let started = Instant::now();
            redacted_body(oxray, content_type, text, truncated);
            started.elapsed()
        })
        .min()
        .unwrap_or_default()
}

// Four times the input costs about four times as long when the scan is linear,
// and about sixteen when it is quadratic. A ratio holds on a slow machine too.
fn assert_linear(content_type: &str, truncated: bool, make: impl Fn(usize) -> String) {
    let oxray = Oxray::builder().build().unwrap_or_else(|error| {
        unreachable!("the default builder is valid: {error}");
    });
    let small = fastest(&oxray, content_type, &make(4 * 1024), truncated);
    let large = fastest(&oxray, content_type, &make(16 * 1024), truncated);
    assert!(
        large < small * 9,
        "4 KiB took {small:?} and 16 KiB took {large:?}"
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
