use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use ephyra::prelude::*;
use ephyra::{any, gens};
use serde_json::{Value, json};

struct Bridge {
    child: Child,
    input: ChildStdin,
    output: Receiver<std::io::Result<String>>,
}

impl Bridge {
    fn start() -> Self {
        let path = std::env::var_os("CSY_PBT_BRIDGE")
            .expect("CSY_PBT_BRIDGE must name the binary built by mise run test-ephyra");
        let mut child = Command::new(path)
            .args(["-test.run=^TestEphyraBridge$", "-test.timeout=0"])
            .env("EPHYRA_BRIDGE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start Go bridge");
        let stdout = child.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            input: child.stdin.take().unwrap(),
            output,
            child,
        }
    }

    fn query(&mut self, request: Value) -> Result<Value, Box<dyn std::error::Error>> {
        serde_json::to_writer(&mut self.input, &request)?;
        writeln!(self.input)?;
        self.input.flush()?;
        let line = self.output.recv_timeout(Duration::from_secs(10))??;
        Ok(serde_json::from_str(&line)?)
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

thread_local! {
    // Reuse one process per test thread, including during shrinking and replay.
    static BRIDGE: RefCell<Option<Bridge>> = const { RefCell::new(None) };
}

fn query(request: Value) -> Value {
    BRIDGE.with_borrow_mut(|bridge| {
        let result = bridge.get_or_insert_with(Bridge::start).query(request);
        if result.is_err() {
            // A crashed or hung subject needs a fresh process for shrinking.
            *bridge = None;
        }
        result.expect("Go bridge failed or exceeded the 10-second request timeout")
    })
}

fn bytes(response: &Value, field: &str) -> Vec<u8> {
    STANDARD.decode(response[field].as_str().unwrap()).unwrap()
}

#[ephyra::generator]
fn unicode_text() -> impl Gen<Value = String> {
    gens::string_len(gens::char(), 0..=512)
}

#[ephyra::generator]
fn markdown_fragments() -> impl Gen<Value = Vec<Vec<u8>>> {
    let fragments = gens::one_of(vec![
        gens::vec(any::<u8>()).len(0..=32).boxed(),
        gens::pick_from(vec![
            b"**bold**".to_vec(),
            b"_italic_".to_vec(),
            b"`code`".to_vec(),
            b"```\nblock\n```".to_vec(),
            b"[label](https://example.com/a)".to_vec(),
            b"\\\\\\_*[]()~`>#+-=|{}.!%".to_vec(),
            b"\x00TGMARKTOKEN00".to_vec(),
            b"\r\n".to_vec(),
        ])
        .boxed(),
    ]);
    gens::vec(fragments).len(0..=128)
}

#[ephyra::test(tests = 1000)]
fn utf16_ranges_match_reference(
    #[ephyra(gen = unicode_text())] text: String,
    offset: i64,
    length: i64,
) {
    // Include arbitrary machine integers as well as positions near the text.
    // Most unrestricted i64 pairs would only exercise immediate rejection.
    let units = text.encode_utf16().count() as i64;
    for (offset, length) in [
        (offset, length),
        (offset.rem_euclid(units + 2), length.rem_euclid(units + 2)),
        (0, units),
    ] {
        let response = query(json!({
            "operation": "entity", "text": text, "offset": offset, "length": length,
        }));
        // Build a table independently from Rust's UTF-16 and UTF-8 encoders.
        // Surrogate interiors deliberately have no byte boundary.
        let mut boundaries = vec![Some(0)];
        for (index, ch) in text.char_indices() {
            if ch.len_utf16() == 2 {
                boundaries.push(None);
            }
            boundaries.push(Some(index + ch.len_utf8()));
        }
        let expected = usize::try_from(offset).ok().and_then(|start| {
            let end = offset.checked_add(length)?;
            let end = usize::try_from(end).ok()?;
            if length <= 0 {
                return None;
            }
            Some(((*boundaries.get(start)?)?, (*boundaries.get(end)?)?))
        });
        assert_eq!(response["ok"], expected.is_some());
        if let Some((start, end)) = expected {
            assert_eq!(response["start"], start);
            assert_eq!(response["end"], end);
        }
    }
}

#[ephyra::test(tests = 1000)]
fn truncation_preserves_unicode_prefix(#[ephyra(gen = unicode_text())] text: String, limit: i64) {
    for limit in [limit, limit.rem_euclid(text.chars().count() as i64 + 2)] {
        let response = query(json!({"operation": "truncate", "text": text, "limit": limit}));
        let expected: String = text
            .chars()
            .take(usize::try_from(limit).unwrap_or(0))
            .collect();
        assert_eq!(bytes(&response, "text"), expected.as_bytes());
    }
}

#[ephyra::test(tests = 1000)]
fn markdown_normalization_is_idempotent(
    #[ephyra(gen = markdown_fragments())] fragments: Vec<Vec<u8>>,
) {
    let input: Vec<u8> = fragments.concat();
    let once = bytes(
        &query(json!({"operation": "normalize", "bytes": input})),
        "text",
    );
    let twice = bytes(
        &query(json!({"operation": "normalize", "bytes": once})),
        "text",
    );
    assert_eq!(once, twice);
}

#[ephyra::test(tests = 1000)]
fn markdown_outputs_are_safe(#[ephyra(gen = markdown_fragments())] fragments: Vec<Vec<u8>>) {
    let response = query(json!({"operation": "markdown", "bytes": fragments.concat()}));
    for field in ["plain", "formatted"] {
        let output = bytes(&response, field);
        assert!(!output.contains(&0), "{field} contains NUL");
        assert!(
            std::str::from_utf8(&output).is_ok(),
            "{field} is invalid UTF-8"
        );
    }
}

#[ephyra::generator]
fn markdown_content() -> impl Gen<Value = String> {
    // Exclude syntax delimiters so generated leaves remain literal content
    // inside emphasis, code, and link labels. Arbitrary bytes are tested above.
    gens::string_len(
        gens::pick_from(
            "aAzZ09 .!#+-=|{}\u{03bb}\u{4e2d}\u{1f642}"
                .chars()
                .collect(),
        ),
        0..=128,
    )
}

fn markdown_example(leaf: &str, style: u8) -> (String, String, String) {
    let content = format!("left{leaf}right");
    let mut escaped = String::new();
    for ch in content.chars() {
        if ".!#+-=|{}".contains(ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    match style {
        0 => (content.clone(), content.clone(), escaped),
        1 => (
            format!("**{content}**"),
            content.clone(),
            format!("*{escaped}*"),
        ),
        2 => (
            format!("__{content}__"),
            content.clone(),
            format!("*{escaped}*"),
        ),
        3 => (
            format!("_{content}_"),
            content.clone(),
            format!("_{escaped}_"),
        ),
        4 => (
            format!("`{content}`"),
            content.clone(),
            format!("`{content}`"),
        ),
        5 => (
            format!("```\n{content}\n```"),
            format!("\n{content}\n"),
            format!("```\n{content}\n```"),
        ),
        6 => (
            format!("[{content}](https://example.com/path)"),
            format!("{content} (https://example.com/path)"),
            format!("[{escaped}](https://example.com/path)"),
        ),
        _ => unreachable!(),
    }
}

#[ephyra::test(tests = 1000)]
fn markdown_preserves_generated_content(
    #[ephyra(gen = markdown_content())] leaf: String,
    #[ephyra(gen = gens::int(0u8..=6))] style: u8,
) {
    let (input, plain, formatted) = markdown_example(&leaf, style);
    let response = query(json!({"operation": "markdown", "bytes": input.as_bytes()}));
    assert_eq!(bytes(&response, "plain"), plain.trim().as_bytes());
    assert_eq!(bytes(&response, "formatted"), formatted.as_bytes());
}

#[ephyra::test(tests = 1000)]
fn markdown_preserves_adjacent_constructs(
    #[ephyra(gen = gens::vec((gens::int(0u8..=6), markdown_content())).len(0..=32))] fragments: Vec<
        (u8, String),
    >,
    newlines: bool,
) {
    let examples: Vec<_> = fragments
        .iter()
        .map(|(style, leaf)| markdown_example(leaf, *style))
        .collect();
    let separator = if newlines { "\n" } else { " " };
    let input = examples
        .iter()
        .map(|e| e.0.as_str())
        .collect::<Vec<_>>()
        .join(separator);
    let plain = examples
        .iter()
        .map(|e| e.1.as_str())
        .collect::<Vec<_>>()
        .join(separator);
    let formatted = examples
        .iter()
        .map(|e| e.2.as_str())
        .collect::<Vec<_>>()
        .join(separator);
    let response = query(json!({"operation": "markdown", "bytes": input.as_bytes()}));
    assert_eq!(bytes(&response, "plain"), plain.trim().as_bytes());
    assert_eq!(bytes(&response, "formatted"), formatted.as_bytes());
}

#[ephyra::test(tests = 1000)]
fn username_allowlists_normalize_and_fail_closed(
    #[ephyra(gen = gens::vec(any::<u64>()).len(0..=64))] ids: Vec<u64>,
) {
    let mut expected = BTreeSet::new();
    let mut tokens = vec![String::new(), " @ ".into()];
    for id in ids {
        expected.insert(format!("user_{id}"));
        tokens.push(format!(" \t@UsEr_{id}\n"));
        tokens.push(format!("user_{id}"));
    }
    let text = tokens.join(",");
    let response = query(json!({"operation": "usernames", "text": text}));
    assert_eq!(response["ok"], true);
    let actual: BTreeSet<_> = response["names"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(actual, expected);

    // A late invalid token must reject the whole configuration, not retain
    // the valid prefix as an accidentally permissive partial allowlist.
    let invalid = query(json!({"operation": "usernames", "text": format!("{text},bad!name")}));
    assert_eq!(invalid["ok"], false);
    assert!(invalid["names"].is_null());
}

#[ephyra::generator]
fn stock_symbols() -> impl Gen<Value = String> {
    gens::one_of(vec![
        gens::string_len(gens::pick_from("aAzZ09.-".chars().collect()), 0..=12).boxed(),
        gens::string_len(gens::pick_from("aAzZ09.-_!@$/:".chars().collect()), 0..=12).boxed(),
    ])
}

#[ephyra::test(tests = 1000)]
fn stock_commands_follow_grammar(
    #[ephyra(gen = stock_symbols())] symbol: String,
    #[ephyra(gen = gens::int(0u8..=5))] prefix: u8,
    #[ephyra(gen = gens::int(0u8..=7))] suffix: u8,
) {
    let prefix = ["!s ", "!sa ", " !s ", "!s\t", "!sExtra ", "!s"][prefix as usize];
    let suffix = [
        "",
        " 7d",
        " 30D",
        " 60d",
        " 90d",
        " 1d",
        " extra",
        " 7d extra",
    ][suffix as usize];
    let text = format!("{prefix}{symbol}{suffix}");
    let response = query(json!({"operation": "stock", "text": text}));
    let words: Vec<_> = text.split_ascii_whitespace().collect();
    for (command, ok_field, symbol_field) in [
        ("!s", "ok", "symbol"),
        ("!sa", "analysis_ok", "analysis_symbol"),
    ] {
        let expected = match words.as_slice() {
            [cmd, symbol, rest @ ..]
                if *cmd == command
                    && text.starts_with(&format!("{command} "))
                    && (1..=10).contains(&symbol.len())
                    && symbol
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c)) =>
            {
                let days = match rest {
                    [] => Some(0),
                    [range] if command == "!s" => match range.to_ascii_lowercase().as_str() {
                        "7d" => Some(7),
                        "30d" => Some(30),
                        "60d" => Some(60),
                        "90d" => Some(90),
                        _ => None,
                    },
                    _ => None,
                };
                days.map(|days| (symbol.to_ascii_uppercase(), days))
            }
            _ => None,
        };
        assert_eq!(response[ok_field], expected.is_some(), "{text:?}");
        if let Some((symbol, days)) = expected {
            assert_eq!(response[symbol_field], symbol, "{text:?}");
            if command == "!s" {
                assert_eq!(response["days"], days, "{text:?}");
            }
        }
    }
}

#[ephyra::test(tests = 1000)]
fn stock_commands_reject_one_invalid_symbol_character(
    #[ephyra(gen = gens::string_len(gens::pick_from("aAzZ09.-".chars().collect()), 1..=9))]
    symbol: String,
    #[ephyra(gen = gens::pick_from("_!@$/:?[]\\".chars().collect()))] invalid: char,
    position: u8,
) {
    let at = usize::from(position) % (symbol.len() + 1);
    let malformed = format!("{}{invalid}{}", &symbol[..at], &symbol[at..]);
    for (command, ok_field, symbol_field) in [
        ("!s", "ok", "symbol"),
        ("!sa", "analysis_ok", "analysis_symbol"),
    ] {
        let valid = query(json!({"operation": "stock", "text": format!("{command} {symbol}")}));
        assert_eq!(valid[ok_field], true);
        assert_eq!(valid[symbol_field], symbol.to_ascii_uppercase());
        // Length, whitespace, command prefix, and argument count stay valid:
        // only the injected character can account for this rejection.
        let rejected =
            query(json!({"operation": "stock", "text": format!("{command} {malformed}")}));
        assert_eq!(rejected[ok_field], false, "{command} {malformed}");
    }
}

#[ephyra::test(tests = 1000)]
fn tweet_rewrites_preserve_order_deduplicate_and_cap(
    #[ephyra(gen = gens::vec((gens::int(0u8..=3), gens::int(0u8..=15))).len(0..=32))] tweets: Vec<
        (u8, u8),
    >,
) {
    let mut text = String::from("see https://example.com/alice/status/99 ");
    let mut expected = Vec::new();
    for (host, id) in tweets {
        let source = ["x.com", "www.X.com", "twitter.com", "mobile.twitter.com"][host as usize];
        let proxy = if host < 2 {
            "fixupx.com"
        } else {
            "fxtwitter.com"
        };
        text.push_str(&format!(
            "https://{source}/alice/status/{id}?tracking={id}#ignored). "
        ));
        let rewritten = format!("https://{proxy}/alice/status/{id}");
        if expected.len() < 5 && !expected.contains(&rewritten) {
            expected.push(rewritten);
        }
    }
    let response = query(json!({"operation": "xlinks", "text": text}));
    // Go's nil slice is JSON null; the observable empty result is still empty.
    let actual: Vec<String> =
        serde_json::from_value(response["links"].clone()).unwrap_or_else(|_| {
            assert!(response["links"].is_null());
            Vec::new()
        });
    assert_eq!(actual, expected);
}

#[ephyra::test(tests = 1000)]
fn wrapped_urls_preserve_path_and_leave_only_the_question(
    #[ephyra(gen = gens::vec(gens::int(0u8..=3)).len(0..=8))] wrappers: Vec<u8>,
    #[ephyra(gen = gens::vec(gens::int(0u8..=2)).len(0..=8))] path_brackets: Vec<u8>,
    page: u64,
) {
    let mut path = format!("Function_({page})");
    for bracket in path_brackets {
        let (open, close) = [('(', ')'), ('[', ']'), ('{', '}')][bracket as usize];
        path = format!("{open}{path}{close}");
    }
    let url = format!("https://example.com/{path}");
    let mut token = url.clone();
    for wrapper in wrappers {
        let (open, close) = [('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')][wrapper as usize];
        token = format!("{open}{token}{close}");
    }
    let response = query(json!({
        "operation": "urls", "text": format!("please {token}. explain"), "limit": 3,
    }));
    assert_eq!(response["urls"], json!([url]));
    assert_eq!(response["question"], "please explain");
}

#[ephyra::test(tests = 1000)]
fn url_brackets_preserve_sibling_groups_and_components(
    #[ephyra(gen = gens::vec(gens::vec(gens::int(0u8..=2)).len(0..=4)).len(0..=8))] groups: Vec<
        Vec<u8>,
    >,
    #[ephyra(gen = gens::vec(gens::int(0u8..=3)).len(0..=8))] wrappers: Vec<u8>,
    #[ephyra(gen = gens::int(0u8..=2))] component: u8,
) {
    let mut content = String::from("page");
    for (index, group) in groups.iter().enumerate() {
        let mut sibling = format!("part{index}");
        for bracket in group {
            let (open, close) = [('(', ')'), ('[', ']'), ('{', '}')][*bracket as usize];
            sibling = format!("{open}{sibling}{close}");
        }
        content.push_str(&sibling);
    }
    let url = match component {
        0 => format!("https://example.com/{content}"),
        1 => format!("https://example.com/path?query={content}"),
        2 => format!("https://example.com/path#fragment={content}"),
        _ => unreachable!(),
    };
    let mut token = url.clone();
    for wrapper in wrappers {
        let (open, close) = [('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')][wrapper as usize];
        token = format!("{open}{token}{close}");
    }
    let response = query(json!({
        "operation": "urls", "text": format!("please {token}. explain"), "limit": 3,
    }));
    assert_eq!(response["urls"], json!([url]));
    assert_eq!(response["question"], "please explain");
}

#[ephyra::generator]
fn request_traces() -> impl Gen<Value = Vec<(u8, i16)>> {
    gens::vec((gens::int(0u8..=3), any::<i16>())).len(0..=128)
}

#[ephyra::test(tests = 1000)]
fn rate_limits_match_a_request_history_model(
    #[ephyra(gen = request_traces())] trace: Vec<(u8, i16)>,
    #[ephyra(gen = gens::int(1u8..=8))] limit: u8,
    window: u16,
) {
    let limit = i64::from(limit);
    let window = i64::from(window) + 1;
    let mut steps = Vec::new();
    for (key, clock) in trace {
        // Repeated requests, exact expiry, either side of expiry, and
        // backward clock jumps. All times are absolute nanosecond offsets.
        let at = match clock.rem_euclid(5) {
            0 => 0,
            1 => window - 1,
            2 => window,
            3 => window + 1,
            _ => i64::from(clock),
        };
        steps.push(json!({"key": key.to_string(), "at": at}));
    }
    let response = query(json!({
        "operation": "rate_trace", "limit": limit, "window": window, "steps": steps,
    }));
    let mut histories: HashMap<&str, Vec<i64>> = HashMap::new();
    let mut expected = Vec::new();
    for step in &steps {
        let at = step["at"].as_i64().unwrap();
        let history = histories.entry(step["key"].as_str().unwrap()).or_default();
        if history.first().is_some_and(|start| at - start >= window) {
            history.clear();
        }
        if (history.len() as i64) < limit {
            history.push(at);
            expected.push(json!({"ok": true, "retry": 0}));
        } else {
            let expiry = history[0] + window;
            expected.push(json!({"ok": false, "retry": (expiry - at).clamp(0, window)}));
        }
    }
    assert_eq!(response, json!(expected));
}
