//! Redacts a capture before it is stored.
//!
//! It runs on the thread of the request, and most of what it reads has nothing
//! to hide, so it avoids paying memory for that. In every pass that returns a
//! `Cow`, a borrowed result is the whole input, unchanged: callers keep what
//! they had. An [`At`] pointer is only written out when something is recorded.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Map, Value};

use crate::capture::{BodyCapture, Capture, ErrorEntry, Header, Message, OutgoingCall, Redaction};

const EXACT_KEYS: &[&str] = &["pin", "cvv", "cvc", "cvv2", "otp", "pan"];
const CONTAINS_KEYS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "apikey",
    "privatekey",
    "cardnumber",
    "authorization",
];
const DEFAULT_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-auth-token",
];

const MASKED: &str = "[redacted]";

const SHORTEST_NUMBER: usize = 13;
const LONGEST_NUMBER: usize = 19;
// A key that an escaped quote opens is read only up to this length. Without a
// cap every such quote would reread the rest of the string.
const LONGEST_ESCAPED_KEY: usize = 256;
// URLs can quote URLs without end. Past this depth the whole value is masked,
// which keeps the recursion, and the stack, bounded.
const DEEPEST_URL: u8 = 3;
// Stands for a `+` while a value is first read with it. It splits digit groups,
// as the `+` does.
const KEPT_PLUS: &str = "\u{e000}";

/// Rules used to redact one capture.
#[derive(Clone, Debug)]
pub struct Redactor {
    headers: BTreeSet<String>,
    extra_keys: BTreeSet<String>,
}

impl Redactor {
    /// Default header and key rules, plus caller extras.
    pub fn new(extra_headers: &[String], extra_keys: &[String]) -> Self {
        let mut headers = BTreeSet::new();
        for name in DEFAULT_HEADERS {
            headers.insert((*name).to_owned());
        }
        for name in extra_headers {
            headers.insert(name.to_ascii_lowercase());
        }
        let mut keys = BTreeSet::new();
        for key in extra_keys {
            keys.insert(normalize_key(key));
        }
        Self {
            headers,
            extra_keys: keys,
        }
    }

    /// Rule names reported by `/api/meta`.
    pub fn rule_names(&self) -> &'static [&'static str] {
        &[
            "sensitive_header",
            "sensitive_key",
            "clabe",
            "pan",
            "truncated_digits",
        ]
    }

    /// Redacts `capture` in place and records each hit.
    pub fn apply(&self, capture: &mut Capture) {
        let mut redactions = Vec::new();
        let top = At::Top;
        let path = top.key("path");
        rewrite(&mut capture.path, |text| {
            then(mask_decoded(text, path, &mut redactions), |text| {
                mask_secrets(text, path, &mut redactions)
            })
        });
        let request = top.key("request");
        rewrite(&mut capture.query, |text| {
            self.redact_pairs(text, request.key("query"), 0, &mut redactions)
        });
        self.redact_headers(
            &mut capture.request.headers,
            request.key("headers"),
            &mut redactions,
        );
        self.redact_body(
            &mut capture.request.body,
            request.key("body"),
            &mut redactions,
        );
        if let Some(response) = capture.response.as_mut() {
            self.redact_message(response, top.key("response"), &mut redactions);
        }
        let logs = top.key("logs");
        for (index, log) in capture.logs.iter_mut().enumerate() {
            let entry = logs.index(index);
            rewrite(&mut log.message, |text| {
                self.redact_text(text, entry.key("message"), &mut redactions)
            });
            self.redact_object(&mut log.fields, entry.key("fields"), &mut redactions);
        }
        let queries = top.key("queries");
        for (index, query) in capture.queries.iter_mut().enumerate() {
            let entry = queries.index(index);
            mask_field(&mut query.sql, entry.key("sql"), &mut redactions);
        }
        let outgoing = top.key("outgoing");
        for (index, call) in capture.outgoing.iter_mut().enumerate() {
            self.redact_outgoing(call, outgoing.index(index), &mut redactions);
        }
        let errors = top.key("errors");
        for (index, error) in capture.errors.iter_mut().enumerate() {
            self.redact_error(error, errors.index(index), &mut redactions);
        }
        let groups = top.key("n_plus_one");
        for (index, group) in capture.n_plus_one.iter_mut().enumerate() {
            let entry = groups.index(index);
            mask_field(&mut group.sql, entry.key("sql"), &mut redactions);
            mask_field(
                &mut group.fingerprint,
                entry.key("fingerprint"),
                &mut redactions,
            );
        }
        capture.redactions = redactions;
    }

    fn redact_message(&self, message: &mut Message, at: At<'_>, redactions: &mut Vec<Redaction>) {
        self.redact_headers(&mut message.headers, at.key("headers"), redactions);
        self.redact_body(&mut message.body, at.key("body"), redactions);
    }

    fn redact_outgoing(
        &self,
        call: &mut OutgoingCall,
        at: At<'_>,
        redactions: &mut Vec<Redaction>,
    ) {
        rewrite(&mut call.url, |text| {
            self.redact_text(text, at.key("url"), redactions)
        });
        self.redact_message(&mut call.request, at.key("request"), redactions);
        if let Some(response) = call.response.as_mut() {
            self.redact_message(response, at.key("response"), redactions);
        }
        if let Some(error) = call.error.as_mut() {
            rewrite(error, |text| {
                self.redact_text(text, at.key("error"), redactions)
            });
        }
    }

    fn redact_error(&self, error: &mut ErrorEntry, at: At<'_>, redactions: &mut Vec<Redaction>) {
        rewrite(&mut error.message, |text| {
            self.redact_text(text, at.key("message"), redactions)
        });
        if let Some(target) = error.target.as_mut() {
            mask_field(target, at.key("target"), redactions);
        }
        if let Some(location) = error.location.as_mut() {
            mask_field(location, at.key("location"), redactions);
        }
        let backtrace = at.key("backtrace");
        for (index, frame) in error.backtrace.iter_mut().enumerate() {
            let entry = backtrace.index(index);
            mask_field(&mut frame.function, entry.key("function"), redactions);
            if let Some(file) = frame.file.as_mut() {
                mask_field(file, entry.key("file"), redactions);
            }
        }
    }

    fn redact_headers(&self, headers: &mut [Header], at: At<'_>, redactions: &mut Vec<Redaction>) {
        for header in headers.iter_mut() {
            let name = ascii_lowercase(&header.name);
            let at = at.key(&name);
            if self.headers.contains(name.as_ref()) {
                header.value = MASKED.to_owned();
                record(at, "sensitive_header", redactions);
            } else {
                rewrite(&mut header.value, |text| {
                    self.redact_text(text, at, redactions)
                });
            }
        }
    }

    /// A query string or a form body. A pair is rewritten only when something
    /// in it is masked, so the rest stays as it arrived.
    fn redact_pairs<'a>(
        &self,
        text: &'a str,
        at: At<'_>,
        depth: u8,
        redactions: &mut Vec<Redaction>,
    ) -> Cow<'a, str> {
        let mut output = String::with_capacity(text.len());
        for (index, pair) in text.split('&').filter(|pair| !pair.is_empty()).enumerate() {
            if index > 0 {
                output.push('&');
            }
            output.push_str(&self.redact_pair(pair, at, depth, redactions));
        }
        if output == text {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(output)
        }
    }

    fn redact_pair<'a>(
        &self,
        pair: &'a str,
        at: At<'_>,
        depth: u8,
        redactions: &mut Vec<Redaction>,
    ) -> Cow<'a, str> {
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        if self.has_nothing_to_mask(pair, raw_key, raw_value) {
            return Cow::Borrowed(pair);
        }
        let key = form_decode(raw_key);
        let value = form_decode(raw_value);
        let mut hits = Vec::new();
        let read = mask_every_reading(raw_key, at, &mut hits);
        let shown_key = mask_secrets(&read, at, &mut hits);
        record_under(&shown_key, at, hits, redactions);
        let under = at.key(&shown_key);
        let shown_value = if self.sensitive_key(&key) {
            record(under, "sensitive_key", redactions);
            MASKED.to_owned()
        } else {
            let read = mask_every_reading(raw_value, under, redactions);
            self.redact_nested(&read, under, depth, redactions)
                .into_owned()
        };
        if shown_key == key.as_str() && shown_value == value {
            return Cow::Borrowed(pair);
        }
        let encoded = |raw: &str, was: &str, now: &str| {
            if was == now {
                raw.to_owned()
            } else {
                utf8_percent_encode(now, FORM_SET).to_string()
            }
        };
        Cow::Owned(format!(
            "{}={}",
            encoded(raw_key, &key, &shown_key),
            encoded(raw_value, &value, &shown_value)
        ))
    }

    /// Most pairs: too few digits for a card in any reading, no URL, plain or
    /// encoded, and an ordinary key.
    fn has_nothing_to_mask(&self, pair: &str, raw_key: &str, raw_value: &str) -> bool {
        !may_hold_a_card(pair)
            && !raw_key.contains(['%', '+'])
            && scheme_separator(raw_value, 0).is_none()
            && !raw_value.contains("%3A")
            && !raw_value.contains("%3a")
            && !self.sensitive_key(raw_key)
    }

    /// Text that may quote URLs, like an error message: first the secrets of
    /// each URL, then card numbers anywhere.
    fn redact_text<'a>(
        &self,
        text: &'a str,
        at: At<'_>,
        redactions: &mut Vec<Redaction>,
    ) -> Cow<'a, str> {
        self.redact_nested(text, at, 0, redactions)
    }

    fn redact_nested<'a>(
        &self,
        text: &'a str,
        at: At<'_>,
        depth: u8,
        redactions: &mut Vec<Redaction>,
    ) -> Cow<'a, str> {
        if depth >= DEEPEST_URL && scheme_separator(text, 0).is_some() {
            record(at, "sensitive_key", redactions);
            return Cow::Owned(MASKED.to_owned());
        }
        let mut output = String::new();
        let mut copied = 0;
        let mut searched = 0;
        while let Some((separator, length)) = scheme_separator(text, searched) {
            let start = text[copied..separator]
                .rfind(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-')))
                .map_or(copied, |before| {
                    let rest = &text[copied + before..];
                    copied + before + rest.chars().next().map_or(1, char::len_utf8)
                });
            let end = url_end(text, separator);
            // Punctuation that closes the sentence around the URL is not part of it.
            let trimmed = text[start..end].trim_end_matches(['.', ',', ';', ':', ')', ']', '}']);
            let stop = (start + trimmed.len()).max(separator + length);
            output.push_str(&text[copied..start]);
            let url = &text[start..stop];
            output.push_str(&self.redact_url(url, at, depth + 1, redactions));
            copied = stop;
            searched = end.max(stop);
        }
        if copied == 0 {
            return mask_secrets(text, at, redactions);
        }
        output.push_str(&text[copied..]);
        mask_field(&mut output, at, redactions);
        Cow::Owned(output)
    }

    /// Credentials, the keys of the query and of the fragment, and card numbers
    /// written encoded. The pass over the whole text masks the others.
    fn redact_url(
        &self,
        url: &str,
        at: At<'_>,
        depth: u8,
        redactions: &mut Vec<Redaction>,
    ) -> String {
        let (rest, fragment) = match url.split_once('#') {
            Some((rest, fragment)) => (rest, Some(fragment)),
            None => (url, None),
        };
        let (base, query) = match rest.split_once('?') {
            Some((base, query)) => (base, Some(query)),
            None => (rest, None),
        };
        let mut base = base.to_owned();
        let authority = scheme_separator(&base, 0).map(|(at, length)| at + length);
        if let Some(authority) = authority {
            let end = base[authority..]
                .find('/')
                .map_or(base.len(), |length| authority + length);
            if let Some(user) = base[authority..end].rfind('@') {
                base.replace_range(authority..authority + user, MASKED);
                record(at, "sensitive_key", redactions);
            }
        }
        let from = authority.unwrap_or(0);
        let mut output = base[..from].to_owned();
        output.push_str(&mask_decoded(&base[from..], at, redactions));
        if let Some(query) = query {
            output.push('?');
            output.push_str(&self.redact_pairs(query, at.key("query"), depth, redactions));
        }
        if let Some(fragment) = fragment {
            output.push('#');
            let shown = if fragment.contains('=') {
                self.redact_pairs(fragment, at.key("fragment"), depth, redactions)
            } else {
                mask_decoded(fragment, at, redactions)
            };
            output.push_str(&shown);
        }
        output
    }

    /// Redacts the values under sensitive keys, and card numbers in the keys
    /// and in every value.
    fn redact_object(
        &self,
        map: &mut Map<String, Value>,
        at: At<'_>,
        redactions: &mut Vec<Redaction>,
    ) {
        if !map.keys().any(|key| may_hold_a_card(key)) {
            for (key, child) in map.iter_mut() {
                self.redact_value(key, child, at.key(key), redactions);
            }
            return;
        }
        let mut copies = HashMap::new();
        for (key, mut child) in std::mem::take(map) {
            let mut hits = Vec::new();
            let masked = mask_secrets(&key, at, &mut hits).into_owned();
            let shown = unused_name(masked, map, &mut copies);
            // The path names the masked key, never the original.
            record_under(&shown, at, hits, redactions);
            self.redact_value(&key, &mut child, at.key(&shown), redactions);
            map.insert(shown, child);
        }
    }

    fn redact_value(
        &self,
        key: &str,
        value: &mut Value,
        at: At<'_>,
        redactions: &mut Vec<Redaction>,
    ) {
        if self.sensitive_key(key) {
            *value = Value::String(MASKED.to_owned());
            record(at, "sensitive_key", redactions);
        } else {
            walk_json(value, at, self, redactions);
        }
    }

    fn redact_body(&self, body: &mut BodyCapture, at: At<'_>, redactions: &mut Vec<Redaction>) {
        let Some(text) = body.text.as_deref() else {
            return;
        };
        let content_type = ascii_lowercase(body.content_type.as_deref().unwrap_or(""));
        // The cut is masked on the text as it arrived, before anything rewrites
        // it, and once more on the result.
        let mut shown = Cow::Borrowed(text);
        if body.truncated {
            shown = then(shown, |text| mask_edge_digits(text, at, redactions));
        }
        shown = then(shown, |text| {
            self.redact_content(&content_type, text, at, redactions)
        });
        if body.truncated {
            shown = then(shown, |text| mask_edge_digits(text, at, redactions));
        }
        let changed = match shown {
            Cow::Owned(next) => Some(next),
            Cow::Borrowed(_) => None,
        };
        if let Some(next) = changed {
            body.text = Some(next);
        }
    }

    /// The text of a body, read as its content type says.
    fn redact_content<'a>(
        &self,
        content_type: &str,
        text: &'a str,
        at: At<'_>,
        redactions: &mut Vec<Redaction>,
    ) -> Cow<'a, str> {
        if is_json(content_type) {
            Cow::Owned(redact_json_text(text, at, self, redactions))
        } else if is_form(content_type) {
            self.redact_pairs(text, at, 0, redactions)
        } else if text.trim_start().starts_with(['{', '[']) {
            // Some senders label JSON as text. It stays as it arrived unless
            // something in it is masked.
            let before = redactions.len();
            let walked = redact_json_text(text, at, self, redactions);
            if redactions.len() == before {
                Cow::Borrowed(text)
            } else {
                Cow::Owned(walked)
            }
        } else {
            self.redact_text(text, at, redactions)
        }
    }

    fn sensitive_key(&self, key: &str) -> bool {
        with_normalized_key(key, |normalized| {
            self.extra_keys.contains(normalized)
                || EXACT_KEYS.contains(&normalized)
                || CONTAINS_KEYS
                    .iter()
                    .any(|needle| normalized.contains(needle))
        })
    }
}

/// Where a value sits in the capture, as a JSON pointer. Each step borrows the
/// one above, and nothing is written until [`At::pointer`].
#[derive(Clone, Copy)]
enum At<'a> {
    Top,
    Key(&'a At<'a>, &'a str),
    Index(&'a At<'a>, usize),
}

impl At<'_> {
    fn key<'a>(&'a self, name: &'a str) -> At<'a> {
        At::Key(self, name)
    }

    fn index(&self, index: usize) -> At<'_> {
        At::Index(self, index)
    }

    fn pointer(&self) -> String {
        let mut pointer = String::new();
        self.write(&mut pointer);
        pointer
    }

    fn write(&self, pointer: &mut String) {
        match *self {
            Self::Top => {}
            Self::Key(above, name) => {
                above.write(pointer);
                pointer.push('/');
                for ch in name.chars() {
                    match ch {
                        '~' => pointer.push_str("~0"),
                        '/' => pointer.push_str("~1"),
                        other => pointer.push(other),
                    }
                }
            }
            Self::Index(above, index) => {
                above.write(pointer);
                // Writing to a String cannot fail.
                let _ = write!(pointer, "/{index}");
            }
        }
    }
}

fn record(at: At<'_>, rule: &str, redactions: &mut Vec<Redaction>) {
    redactions.push(Redaction {
        path: at.pointer(),
        rule: rule.to_owned(),
    });
}

/// Runs a pass over `field`, which only changes when the pass changes it.
fn rewrite(field: &mut String, pass: impl FnOnce(&str) -> Cow<'_, str>) {
    let changed = match pass(field) {
        Cow::Owned(next) => Some(next),
        Cow::Borrowed(_) => None,
    };
    if let Some(next) = changed {
        *field = next;
    }
}

/// Runs one more pass over the result of another.
fn then<'a>(first: Cow<'a, str>, pass: impl FnOnce(&str) -> Cow<'_, str>) -> Cow<'a, str> {
    let changed = match pass(&first) {
        Cow::Owned(next) => Some(next),
        Cow::Borrowed(_) => None,
    };
    changed.map_or(first, Cow::Owned)
}

fn mask_field(field: &mut String, at: At<'_>, redactions: &mut Vec<Redaction>) {
    rewrite(field, |text| mask_secrets(text, at, redactions));
}

/// `text` in ASCII lowercase, which header names and content types mostly are.
fn ascii_lowercase(text: &str) -> Cow<'_, str> {
    if text.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Cow::Owned(text.to_ascii_lowercase())
    } else {
        Cow::Borrowed(text)
    }
}

const FORM_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'*')
    .remove(b'-')
    .remove(b'.')
    .remove(b'_');

fn redact_json_text(
    text: &str,
    at: At<'_>,
    redactor: &Redactor,
    redactions: &mut Vec<Redaction>,
) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(mut value) => {
            walk_json(&mut value, at, redactor, redactions);
            serde_json::to_string(&value)
                .unwrap_or_else(|_| tolerant_json(text, at, redactor, redactions))
        }
        Err(_) => tolerant_json(text, at, redactor, redactions),
    }
}

fn walk_json(value: &mut Value, at: At<'_>, redactor: &Redactor, redactions: &mut Vec<Redaction>) {
    match value {
        Value::Number(number) => {
            // Up to twelve digits there is no card, and most numbers stop here.
            if number
                .as_i64()
                .is_some_and(|whole| whole.unsigned_abs() < 1_000_000_000_000)
            {
                return;
            }
            let text = number.to_string();
            if let Cow::Owned(masked) = mask_secrets(&text, at, redactions) {
                *value = Value::String(masked);
            }
        }
        Value::Object(map) => redactor.redact_object(map, at, redactions),
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                walk_json(item, at.index(index), redactor, redactions);
            }
        }
        Value::String(text) => {
            rewrite(text, |text| redactor.redact_text(text, at, redactions));
        }
        _ => {}
    }
}

fn tolerant_json(
    text: &str,
    at: At<'_>,
    redactor: &Redactor,
    redactions: &mut Vec<Redaction>,
) -> String {
    let mut output = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let quotes = unescaped_quotes(text);
    let mut later = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'"' {
            // `quotes[later]` becomes the quote that closes a key opened here.
            while quotes.get(later).is_some_and(|quote| *quote <= index) {
                later += 1;
            }
            let escaped = later == 0 || quotes[later - 1] != index;
            if let Some(&key_end) = quotes.get(later)
                && (!escaped || key_end - index - 1 <= LONGEST_ESCAPED_KEY)
            {
                let key = &text[index + 1..key_end];
                let after = skip_ws(text, key_end + 1);
                if after < text.len()
                    && text.as_bytes()[after] == b':'
                    && redactor.sensitive_key(key)
                {
                    output.push_str(&text[index..=key_end]);
                    output.push(':');
                    output.push_str(&format!("\"{MASKED}\""));
                    let shown = mask_secrets(key, at, &mut Vec::new());
                    record(at.key(&shown), "sensitive_key", redactions);
                    index = skip_value(text, skip_ws(text, after + 1));
                    continue;
                }
            }
        }
        output.push(text[index..].chars().next().unwrap_or(' '));
        index += text[index..]
            .chars()
            .next()
            .map(|c| c.len_utf8())
            .unwrap_or(1);
    }
    // The strings it copied get the same rule as the strings of JSON that parses.
    rewrite(&mut output, |text| {
        redactor.redact_text(text, at, redactions)
    });
    output
}

// Every quote that an even number of backslashes precedes, in order.
fn unescaped_quotes(text: &str) -> Vec<usize> {
    let mut quotes = Vec::new();
    let mut escaped = false;
    for (index, byte) in text.bytes().enumerate() {
        if byte == b'"' && !escaped {
            quotes.push(index);
        }
        escaped = byte == b'\\' && !escaped;
    }
    quotes
}

fn closing_quote(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = open + 1;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index += 2;
            continue;
        }
        if bytes[index] == b'"' {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn skip_ws(text: &str, mut index: usize) -> usize {
    while index < text.len() && text.as_bytes()[index].is_ascii_whitespace() {
        index += 1;
    }
    index
}

fn skip_value(text: &str, index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    let bytes = text.as_bytes();
    match bytes[index] {
        b'"' => closing_quote(text, index)
            .map(|end| end + 1)
            .unwrap_or(text.len()),
        b'{' | b'[' => skip_container(text, index),
        _ => {
            let mut end = index;
            while end < bytes.len() && !matches!(bytes[end], b',' | b'}' | b']') {
                end += 1;
            }
            end
        }
    }
}

fn skip_container(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut depth = 0_i32;
    let mut index = start;
    let mut in_string = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if byte == b'\\' {
                index += 2;
                continue;
            }
            if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return index + 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    text.len()
}

/// Masks the card numbers and CLABEs in `text`.
fn mask_secrets<'a>(text: &'a str, at: At<'_>, redactions: &mut Vec<Redaction>) -> Cow<'a, str> {
    let bytes = text.as_bytes();
    let mut output = String::new();
    let mut copied = 0;
    let mut index = 0;
    let mut pointer = None;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let end = run_end(bytes, index);
        // Most runs are too short to hold a number, and cost nothing.
        if may_hold_a_card(&text[index..end]) {
            let run = Run::read(bytes, index, end);
            for secret in run.secrets() {
                output.push_str(&text[copied..run.positions[secret.first]]);
                output.push_str(&mask_digits(&run.digits[secret.first..secret.end]));
                copied = run.positions[secret.end - 1] + 1;
                let path = pointer.get_or_insert_with(|| at.pointer());
                if !redactions
                    .iter()
                    .any(|item| item.path == *path && item.rule == secret.rule)
                {
                    redactions.push(Redaction {
                        path: path.clone(),
                        rule: secret.rule.to_owned(),
                    });
                }
            }
        }
        index = end;
    }
    // A secret always ends after the first byte, so zero means there was none.
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    output.push_str(&text[copied..]);
    Cow::Owned(output)
}

/// The first byte after the run that starts with the digit at `start`: digits
/// that single spaces or hyphens may split into groups.
fn run_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while let Some(&byte) = bytes.get(end) {
        let splits =
            matches!(byte, b' ' | b'-') && bytes.get(end + 1).is_some_and(u8::is_ascii_digit);
        if !(byte.is_ascii_digit() || splits) {
            break;
        }
        end += 1;
    }
    end
}

/// Digits that single spaces or hyphens may split into groups.
struct Run {
    digits: String,
    /// Where each digit is in the text.
    positions: Vec<usize>,
    /// The index in `digits` where each group starts.
    groups: Vec<usize>,
}

/// Digits `first..end` of a run, which have to be masked.
struct Secret {
    first: usize,
    end: usize,
    rule: &'static str,
}

impl Run {
    /// The run in `start..end`, as [`run_end`] delimits it.
    fn read(bytes: &[u8], start: usize, end: usize) -> Self {
        let mut run = Self {
            digits: String::with_capacity(end - start),
            positions: Vec::with_capacity(end - start),
            groups: vec![0],
        };
        for (position, &byte) in bytes.iter().enumerate().take(end).skip(start) {
            if byte.is_ascii_digit() {
                run.digits.push(char::from(byte));
                run.positions.push(position);
            } else {
                run.groups.push(run.digits.len());
            }
        }
        run
    }

    /// In order and without overlaps. A card number can sit among other
    /// numbers, so each stretch of whole groups is checked, and in each group
    /// the longest tail, for a number glued to digits in front of it. Last
    /// comes the longest tail of what is still left of the run.
    fn secrets(&self) -> Vec<Secret> {
        let length = self.digits.len();
        let mut found = Vec::new();
        for (group, &first) in self.groups.iter().enumerate() {
            let mut ends = self.groups[group + 1..].iter().copied().chain([length]);
            for end in ends.clone().take_while(|end| end - first <= LONGEST_NUMBER) {
                if let Some(rule) = classify(&self.digits[first..end]) {
                    merge(&mut found, Secret { first, end, rule });
                }
            }
            if let Some(end) = ends.next()
                && let Some(glued) = self.tail(first + 1, end)
            {
                merge(&mut found, glued);
            }
        }
        // It starts after what is already hidden. One that reached back would
        // grow that mask over the numbers that follow a card, and a shorter
        // tail after it would never be tried.
        let covered = found.last().map_or(0, |secret| secret.end);
        found.extend(self.tail(covered, length));
        found
    }

    /// The longest number that ends at `end` and starts at `from` or later.
    fn tail(&self, from: usize, end: usize) -> Option<Secret> {
        (from.max(end.saturating_sub(LONGEST_NUMBER))..end).find_map(|first| {
            classify(&self.digits[first..end]).map(|rule| Secret { first, end, rule })
        })
    }
}

/// Adds a secret that does not start before the last one, joining an overlap.
fn merge(found: &mut Vec<Secret>, secret: Secret) {
    match found.last_mut() {
        Some(last) if secret.first < last.end => {
            last.end = last.end.max(secret.end);
            if secret.rule == "clabe" {
                last.rule = secret.rule;
            }
        }
        _ => found.push(secret),
    }
}

/// Masks the digits that touch the cut of a truncated body, however they are
/// written: plain or percent-encoded, with a space, a hyphen or a `+` between
/// groups, or the escape of one.
fn mask_edge_digits<'a>(
    text: &'a str,
    at: At<'_>,
    redactions: &mut Vec<Redaction>,
) -> Cow<'a, str> {
    let bytes = text.as_bytes();
    // The cut can leave half an escape.
    let end = bytes.len()
        - match bytes {
            [.., b'%'] => 1,
            [.., b'%', hex] if hex.is_ascii_hexdigit() => 2,
            _ => 0,
        };
    let mut start = end;
    while start > 0 {
        if ends_with_digit_escape(&bytes[..start]) {
            start -= 3;
        } else if bytes[start - 1].is_ascii_digit()
            || matches!(bytes[start - 1], b' ' | b'-' | b'+')
        {
            start -= 1;
        } else {
            break;
        }
    }
    // The mask begins at the first digit, plain or encoded.
    while start < end {
        match &bytes[start..end] {
            [b'%', b'3', b'0'..=b'9', ..] => break,
            [byte, ..] if byte.is_ascii_digit() => break,
            [b'%', ..] => start += 3,
            _ => start += 1,
        }
    }
    if start >= end {
        return Cow::Borrowed(text);
    }
    let mut output = text[..start].to_owned();
    output.push_str(MASKED);
    record(at, "truncated_digits", redactions);
    Cow::Owned(output)
}

/// Whether `bytes` ends with the escape of a digit or of what splits digit
/// groups: a space, a `+` or a hyphen.
fn ends_with_digit_escape(bytes: &[u8]) -> bool {
    matches!(
        bytes,
        [.., b'%', b'2', b'0' | b'B' | b'b' | b'D' | b'd'] | [.., b'%', b'3', b'0'..=b'9']
    )
}

/// Whether `text` has digits enough for a card number. Decoding never adds any.
fn may_hold_a_card(text: &str) -> bool {
    text.bytes()
        .filter(u8::is_ascii_digit)
        .nth(SHORTEST_NUMBER - 1)
        .is_some()
}

fn classify(digits: &str) -> Option<&'static str> {
    if digits.len() == 18 && clabe_ok(digits) {
        return Some("clabe");
    }
    if (SHORTEST_NUMBER..=LONGEST_NUMBER).contains(&digits.len()) && luhn_ok(digits) {
        return Some("pan");
    }
    None
}

fn mask_digits(digits: &str) -> String {
    let last = digits.chars().rev().take(4).collect::<String>();
    let last: String = last.chars().rev().collect();
    format!("•••• {last}")
}

fn clabe_ok(digits: &str) -> bool {
    let bytes = digits.as_bytes();
    if bytes.len() != 18 || !bytes.iter().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let weights = [3_u32, 7, 1];
    let mut sum = 0_u32;
    for (index, byte) in bytes[..17].iter().enumerate() {
        let digit = u32::from(byte - b'0');
        sum += (digit * weights[index % 3]) % 10;
    }
    let expected = (10 - (sum % 10)) % 10;
    u32::from(bytes[17] - b'0') == expected
}

fn luhn_ok(digits: &str) -> bool {
    let mut sum = 0_u32;
    let mut double = false;
    for byte in digits.bytes().rev() {
        if !byte.is_ascii_digit() {
            return false;
        }
        let mut digit = u32::from(byte - b'0');
        if double {
            digit *= 2;
            if digit > 9 {
                digit -= 9;
            }
        }
        sum += digit;
        double = !double;
    }
    sum.is_multiple_of(10)
}

/// What a key is compared by: lowercase, without `_`, `-` or spaces.
fn normalized_chars(key: &str) -> impl Iterator<Item = char> {
    key.chars()
        .filter(|ch| !matches!(ch, '_' | '-' | ' '))
        .flat_map(char::to_lowercase)
}

fn normalize_key(key: &str) -> String {
    normalized_chars(key).collect()
}

/// Runs `check` on the normalized key, which stays on the stack unless it is
/// longer than keys usually are.
fn with_normalized_key(key: &str, check: impl FnOnce(&str) -> bool) -> bool {
    let mut buffer = [0_u8; 64];
    let mut used = 0;
    for ch in normalized_chars(key) {
        if used + ch.len_utf8() > buffer.len() {
            return check(&normalize_key(key));
        }
        used += ch.encode_utf8(&mut buffer[used..]).len();
    }
    match std::str::from_utf8(&buffer[..used]) {
        Ok(normalized) => check(normalized),
        // Only whole characters were written; never skip the check anyway.
        Err(_) => check(&normalize_key(key)),
    }
}

/// `name`, numbered when the object already has it: two card numbers can share
/// their last four digits. `copies` remembers the last number given to each
/// name, so that no number is tried twice.
fn unused_name(
    name: String,
    taken: &Map<String, Value>,
    copies: &mut HashMap<String, u32>,
) -> String {
    if !taken.contains_key(&name) {
        return name;
    }
    let last = copies.entry(name.clone()).or_insert(1);
    loop {
        *last += 1;
        let numbered = format!("{name} ({last})");
        if !taken.contains_key(&numbered) {
            return numbered;
        }
    }
}

/// Files the hits found in a key under the masked key, so that no record
/// repeats the original.
fn record_under(shown: &str, at: At<'_>, hits: Vec<Redaction>, redactions: &mut Vec<Redaction>) {
    if hits.is_empty() {
        return;
    }
    let path = at.key(shown).pointer();
    redactions.extend(hits.into_iter().map(|hit| Redaction {
        path: path.clone(),
        rule: hit.rule,
    }));
}

/// Reads a piece of a query or a form as written, then with its escapes
/// decoded, and masks each reading. Decoding joins digits, which can hide a
/// number that shows while they are apart. The result has `+` as a space.
fn mask_every_reading(raw: &str, at: At<'_>, redactions: &mut Vec<Redaction>) -> String {
    let written = mask_secrets(raw, at, redactions);
    let apart = percent_decode(&written.replace('+', KEPT_PLUS));
    mask_secrets(&apart, at, redactions).replace(KEPT_PLUS, " ")
}

/// Where the next `://` at or after `from` is, and how long it is: JSON can
/// escape its slashes, as PHP does. It looks for the colon first, which is much
/// faster on long text without URLs.
fn scheme_separator(text: &str, from: usize) -> Option<(usize, usize)> {
    let mut from = from;
    loop {
        let colon = from + text.get(from..)?.find(':')?;
        let after = &text[colon + 1..];
        if after.starts_with("//") {
            return Some((colon, 3));
        }
        if after.starts_with("\\/\\/") {
            return Some((colon, 5));
        }
        from = colon + 1;
    }
}

/// Where the URL that holds `separator` ends. A card number is written with
/// spaces, so a space between two digits does not end it.
fn url_end(text: &str, separator: usize) -> usize {
    let bytes = text.as_bytes();
    let digit = |index: usize| bytes.get(index).is_some_and(u8::is_ascii_digit);
    text[separator..]
        .char_indices()
        .map(|(offset, ch)| (separator + offset, ch))
        .find(|&(index, ch)| {
            let between_digits = ch == ' ' && digit(index - 1) && digit(index + 1);
            !between_digits && (ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | '<' | '>'))
        })
        .map_or(text.len(), |(index, _)| index)
}

/// Masks a percent-encoded part of a URL. It stays encoded unless a card number
/// shows up once it is decoded.
fn mask_decoded<'a>(text: &'a str, at: At<'_>, redactions: &mut Vec<Redaction>) -> Cow<'a, str> {
    // Masking part of a text could split a number that the whole text shows, so
    // this only acts where there is something to decode.
    if !text.contains('%') {
        return Cow::Borrowed(text);
    }
    // As written first: decoding can join numbers that were apart.
    let written = mask_secrets(text, at, redactions);
    let decoded = percent_decode(&written);
    match mask_secrets(&decoded, at, redactions) {
        Cow::Owned(masked) => Cow::Owned(masked),
        Cow::Borrowed(_) => written,
    }
}

// In a query string and in a form, `+` is a space.
fn form_decode(value: &str) -> String {
    percent_decode(&value.replace('+', " "))
}

fn percent_decode(value: &str) -> String {
    percent_encoding::percent_decode_str(value)
        .decode_utf8_lossy()
        .into_owned()
}

fn is_json(content_type: &str) -> bool {
    content_type.contains("application/json") || content_type.contains("+json")
}

fn is_form(content_type: &str) -> bool {
    content_type.contains("application/x-www-form-urlencoded")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::Capture;
    use proptest::prop_assert;

    fn redacted_json(body: String) -> String {
        let mut capture: Capture =
            serde_json::from_str(include_str!("../tests/fixtures/capture_v1.json")).unwrap();
        capture.request.body.content_type = Some("application/json".to_owned());
        capture.request.body.text = Some(body);
        capture.request.body.truncated = false;
        Redactor::new(&[], &[]).apply(&mut capture);
        capture.request.body.text.unwrap_or_default()
    }

    // Short numbers are skipped without being written out: this is the border.
    #[test]
    fn cards_sent_as_json_numbers_are_masked() {
        for (number, shown) in [
            ("4222222222222", "\"•••• 2222\""),
            ("-4222222222222", "\"-•••• 2222\""),
            ("4242424242424242", "\"•••• 4242\""),
            ("999999999999", "999999999999"),
            ("-999999999999", "-999999999999"),
        ] {
            assert_eq!(
                redacted_json(format!("{{\"n\":{number}}}")),
                format!("{{\"n\":{shown}}}")
            );
        }
    }

    // A key is compared on the stack up to a length, and on the heap past it.
    #[test]
    fn sensitive_keys_are_found_whatever_their_length() {
        for filler in ["x", "é", "_x"] {
            for length in 0..90 {
                let key = format!("{}Pass_Word", filler.repeat(length));
                assert_eq!(
                    redacted_json(format!("{{\"{key}\":\"hunter2\"}}")),
                    format!("{{\"{key}\":\"[redacted]\"}}")
                );
            }
        }
    }

    #[test]
    fn known_pan_and_clabe() {
        assert!(luhn_ok("4242424242424242"));
        assert!(clabe_ok("032180000118359719"));
        assert!(!luhn_ok("4242424242424243"));
    }

    proptest::proptest! {
        #[test]
        fn random_wrappers_do_not_keep_a_pan(prefix in "[a-z]{0,8}", suffix in "[a-z]{0,8}") {
            let pan = "4242424242424242";
            let mut capture: Capture = serde_json::from_str(include_str!("../tests/fixtures/capture_v1.json")).unwrap();
            capture.request.body.content_type = Some("text/plain".to_owned());
            capture.request.body.text = Some(format!("{prefix} {pan} {suffix}"));
            capture.request.body.truncated = false;
            Redactor::new(&[], &[]).apply(&mut capture);
            let text = capture.request.body.text.unwrap_or_default();
            prop_assert!(!text.contains(pan));
        }
    }
}
