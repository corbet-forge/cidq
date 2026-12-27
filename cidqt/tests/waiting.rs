use cidqt::waiting::{extract_commit_date, parse_rfc3339, parse_waiting_refs, run};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

const NOW: i64 = 1_760_000_000;

struct StubForge {
    addr: String,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl StubForge {
    fn start(
        expected_token: &'static str,
        refs_resp: (u16, String),
        commits: HashMap<String, (u16, String)>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut start = String::new();
                if reader.read_line(&mut start).unwrap_or(0) == 0 {
                    continue;
                }
                let mut auth = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((name, val)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("authorization") {
                            auth = val.trim().to_owned();
                        }
                    }
                }
                let mut parts = start.split_whitespace();
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                let (code, body) = if auth != format!("token {expected_token}") {
                    (401, r#"{"message":"unauthorized"}"#.to_owned())
                } else if method == "GET"
                    && target == "/api/v1/repos/org/repo/git/refs/heads/queue/"
                {
                    refs_resp.clone()
                } else if method == "GET"
                    && target == "/api/v1/repos/org/repo/git/refs/heads/queue-rejected/"
                    && commits.contains_key("aside")
                {
                    (
                        200,
                        r#"[{"ref":"refs/heads/queue-rejected/cin/y","object":{"sha":"aside"}}]"#
                            .to_owned(),
                    )
                } else if method == "GET"
                    && target == "/api/v1/repos/org/repo/git/refs/queue-batches/"
                    && commits.contains_key("rec")
                {
                    (200, r#"[{"ref":"refs/queue-batches/queue-batch/7-1","object":{"sha":"rec"}},{"ref":"refs/queue-batches/queue-batch/6-1","object":{"sha":"old"}}]"#.to_owned())
                } else if method == "GET" && target.contains("/actions/runs") {
                    if target.ends_with("/jobs") {
                        (
                            200,
                            r#"[{"name":"build","attempt":3},{"name":"lint","attempt":1}]"#
                                .to_owned(),
                        )
                    } else {
                        (200, r#"{"workflow_runs":[{"id":5,"prettyref":"queue-batch/7-1"},{"id":6,"prettyref":"hold/x"}]}"#.to_owned())
                    }
                } else if method == "GET" {
                    if let Some(sha) = target.strip_prefix("/api/v1/repos/org/repo/git/commits/") {
                        commits
                            .get(sha)
                            .cloned()
                            .unwrap_or_else(|| (404, r#"{"message":"not found"}"#.to_owned()))
                    } else {
                        (404, r#"{"message":"not found"}"#.to_owned())
                    }
                } else {
                    (404, r#"{"message":"not found"}"#.to_owned())
                };
                let reason = match code {
                    200 => "200 OK",
                    401 => "401 Unauthorized",
                    404 => "404 Not Found",
                    500 => "500 Internal Server Error",
                    502 => "502 Bad Gateway",
                    _ => "500 Internal Server Error",
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.flush();
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for StubForge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn invoke(vars: &[(&str, &str)]) -> (i32, String, String) {
    let map: HashMap<String, String> = vars
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    let env = |name: &str| map.get(name).cloned();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let code = run(&env, &mut stdout, &mut stderr);
    (
        code,
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    )
}

fn write_token(dir: &tempfile::TempDir, content: &str) -> String {
    let path = dir.path().join("token");
    std::fs::write(&path, content).unwrap();
    path.to_string_lossy().into_owned()
}

fn commit_date(ts: i64, body_kind: &str) -> (u16, String) {
    let dt = format_utc(ts);
    let body = match body_kind {
        "committer" => json!({"commit": {"committer": {"date": dt}}}).to_string(),
        "created" => json!({"created": dt}).to_string(),
        "null_committer" => {
            json!({"commit": {"committer": {"date": null}}, "created": dt}).to_string()
        }
        "empty_committer" => {
            json!({"commit": {"committer": {"date": ""}}, "created": dt}).to_string()
        }
        _ => unreachable!(),
    };
    (200, body)
}

fn format_utc(ts: i64) -> String {
    // Use known anchor timestamps for readability; compute via civil-from-days formula.
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let hh = secs / 3600;
    let mm = (secs % 3600) / 60;
    let ss = secs % 60;
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

#[test]
fn missing_or_invalid_env_exits_two() {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_token(&dir, "secret\n");

    let (code, out, err) = invoke(&[("QUEUE_REPO", "org/repo"), ("QUEUE_READ_TOKEN_FILE", &tok)]);
    assert_eq!(code, 2);
    assert_eq!(out, "");
    assert_eq!(err, "queue-wait: missing QUEUE_FORGE\n");

    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", "https://example.test"),
        ("QUEUE_REPO", ""),
        ("QUEUE_READ_TOKEN_FILE", &tok),
    ]);
    assert_eq!(code, 2);
    assert_eq!(out, "");
    assert_eq!(err, "queue-wait: missing QUEUE_REPO\n");

    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", "https://example.test"),
        ("QUEUE_REPO", "org/repo"),
    ]);
    assert_eq!(code, 2);
    assert_eq!(out, "");
    assert_eq!(
        err,
        "queue-wait: no read credential (QUEUE_READ_TOKEN_FILE=unset)\n"
    );

    let missing_tok = dir.path().join("nope").to_string_lossy().into_owned();
    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", "https://example.test"),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &missing_tok),
    ]);
    assert_eq!(code, 2);
    assert_eq!(out, "");
    assert_eq!(
        err,
        format!("queue-wait: no read credential (QUEUE_READ_TOKEN_FILE={missing_tok})\n")
    );

    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", "https://example.test"),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &tok),
        ("QUEUE_WAIT_MAX", "not-a-number"),
    ]);
    assert_eq!(code, 2);
    assert_eq!(out, "");
    assert_eq!(err, "queue-wait: invalid QUEUE_WAIT_MAX\n");

    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", "https://example.test"),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &tok),
        ("QUEUE_NOW", "bad"),
    ]);
    assert_eq!(code, 2);
    assert_eq!(out, "");
    assert_eq!(err, "queue-wait: invalid QUEUE_NOW\n");
}

#[test]
fn empty_queue_via_array_and_404_exits_zero() {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_token(&dir, "secret\n");
    let now = NOW.to_string();

    for resp in [(200, "[]".to_owned()), (404, String::new())] {
        let forge = StubForge::start("secret", resp, HashMap::new());
        let (code, out, err) = invoke(&[
            ("QUEUE_FORGE", &forge.addr),
            ("QUEUE_REPO", "org/repo"),
            ("QUEUE_READ_TOKEN_FILE", &tok),
            ("QUEUE_NOW", &now),
        ]);
        assert_eq!(code, 0);
        assert_eq!(out, "queue-wait: ok (oldest 0s, limit 7200s)\n");
        assert_eq!(err, "");
    }
}

#[test]
fn young_ref_exits_zero_and_prints_table_line() {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_token(&dir, "  secret \r\n");
    let now = NOW.to_string();
    let mut commits = HashMap::new();
    commits.insert("a".to_owned(), commit_date(NOW - 600, "committer"));
    let refs = json!([{"ref": "refs/heads/queue/cin/x", "object": {"sha": "a"}}]).to_string();
    let forge = StubForge::start("secret", (200, refs), commits);

    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", &format!("{}/", forge.addr)),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &tok),
        ("QUEUE_NOW", &now),
    ]);
    assert_eq!(code, 0);
    assert_eq!(
        out,
        "600 queue/cin/x\nqueue-wait: ok (oldest 600s, limit 7200s)\n"
    );
    assert_eq!(err, "");
}

#[test]
fn a_rejected_ref_is_listed_with_its_age_and_counts_against_no_limit() {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_token(&dir, "secret");
    let now = NOW.to_string();
    let mut commits = HashMap::new();
    commits.insert("aside".to_owned(), commit_date(NOW - 90_000, "committer"));
    let forge = StubForge::start("secret", (200, "[]".to_owned()), commits);

    let (code, out, _) = invoke(&[
        ("QUEUE_FORGE", &forge.addr),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &tok),
        ("QUEUE_NOW", &now),
    ]);
    assert_eq!(code, 0);
    assert_eq!(
        out,
        "queue-wait: rejected 90000 queue-rejected/cin/y\nqueue-wait: ok (oldest 0s, limit 7200s)\n"
    );
}

#[test]
fn over_limit_sorts_oldest_first_with_created_fallback_and_higher_limit_passes() {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_token(&dir, "secret\n");
    let now = NOW.to_string();
    let mut commits = HashMap::new();
    commits.insert("a".to_owned(), commit_date(NOW - 600, "committer"));
    commits.insert("b".to_owned(), commit_date(NOW - 10_800, "committer"));
    commits.insert("c".to_owned(), commit_date(NOW - 20, "created"));
    commits.insert("d".to_owned(), commit_date(NOW - 600, "null_committer"));
    commits.insert("e".to_owned(), commit_date(NOW - 15, "empty_committer"));
    let refs = json!([
        {"ref": "refs/heads/queue/cin/x", "object": {"sha": "a"}},
        {"ref": "refs/heads/queue/lane/old", "object": {"sha": "b"}},
        {"ref": "refs/heads/queue/lane/new", "object": {"sha": "c"}},
        {"ref": "refs/heads/queue/zz/tie", "object": {"sha": "d"}},
        {"ref": "refs/heads/queue/lane/empty", "object": {"sha": "e"}}
    ])
    .to_string();
    let forge = StubForge::start("secret", (200, refs), commits);

    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", &forge.addr),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &tok),
        ("QUEUE_NOW", &now),
    ]);
    assert_eq!(code, 1);
    assert_eq!(
        out,
        "10800 queue/lane/old\n600 queue/zz/tie\n600 queue/cin/x\n20 queue/lane/new\n15 queue/lane/empty\n"
    );
    assert_eq!(
        err,
        "queue-wait: the oldest ref has waited 10800s, more than 7200s\n"
    );

    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", &forge.addr),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &tok),
        ("QUEUE_NOW", &now),
        ("QUEUE_WAIT_MAX", "20000"),
    ]);
    assert_eq!(code, 0);
    assert_eq!(
        out,
        "10800 queue/lane/old\n600 queue/zz/tie\n600 queue/cin/x\n20 queue/lane/new\n15 queue/lane/empty\nqueue-wait: ok (oldest 10800s, limit 20000s)\n"
    );
    assert_eq!(err, "");
}

#[test]
fn single_object_ref_response_is_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_token(&dir, "secret\n");
    let now = NOW.to_string();
    let mut commits = HashMap::new();
    commits.insert("b".to_owned(), commit_date(NOW - 10_800, "committer"));
    let refs = json!({"ref": "refs/heads/queue/cin/x", "object": {"sha": "b"}}).to_string();
    let forge = StubForge::start("secret", (200, refs), commits);

    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", &forge.addr),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &tok),
        ("QUEUE_NOW", &now),
    ]);
    assert_eq!(code, 1);
    assert_eq!(out, "10800 queue/cin/x\n");
    assert_eq!(
        err,
        "queue-wait: the oldest ref has waited 10800s, more than 7200s\n"
    );
}

#[test]
fn other_ref_families_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_token(&dir, "secret\n");
    let now = NOW.to_string();
    let refs = json!([
        {"ref": "refs/heads/queue-batch/1", "object": {"sha": "b"}},
        {"ref": "refs/heads/queue-rejected/cin/y", "object": {"sha": "b"}},
        {"ref": "refs/heads/main", "object": {"sha": "b"}}
    ])
    .to_string();
    let forge = StubForge::start("secret", (200, refs), HashMap::new());

    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", &forge.addr),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &tok),
        ("QUEUE_NOW", &now),
    ]);
    assert_eq!(code, 0);
    assert_eq!(out, "queue-wait: ok (oldest 0s, limit 7200s)\n");
    assert_eq!(err, "");
}

#[test]
fn forge_errors_and_bad_payloads_exit_two_without_leaking_token() {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_token(&dir, "super-secret-token\n");
    let now = NOW.to_string();

    let cases = vec![
        (
            "refs 502",
            (502, "gateway".to_owned()),
            HashMap::new(),
            "queue-wait: the forge could not be asked for the queue refs\n",
        ),
        (
            "refs bad json",
            (200, "not json".to_owned()),
            HashMap::new(),
            "queue-wait: the forge could not be asked for the queue refs\n",
        ),
        (
            "commit 404",
            (
                200,
                json!([{"ref": "refs/heads/queue/cin/x", "object": {"sha": "zz"}}]).to_string(),
            ),
            HashMap::new(),
            "queue-wait: the forge could not be asked for the commit zz of refs/heads/queue/cin/x\n",
        ),
        (
            "commit 500",
            (
                200,
                json!([{"ref": "refs/heads/queue/cin/x", "object": {"sha": "e1"}}]).to_string(),
            ),
            HashMap::from([("e1".to_owned(), (500, "boom".to_owned()))]),
            "queue-wait: the forge could not be asked for the commit e1 of refs/heads/queue/cin/x\n",
        ),
        (
            "commit missing date",
            (
                200,
                json!([{"ref": "refs/heads/queue/cin/x", "object": {"sha": "e2"}}]).to_string(),
            ),
            HashMap::from([("e2".to_owned(), (200, "{}".to_owned()))]),
            "queue-wait: the forge could not be asked for the commit e2 of refs/heads/queue/cin/x\n",
        ),
        (
            "commit unparseable date",
            (
                200,
                json!([{"ref": "refs/heads/queue/cin/x", "object": {"sha": "e3"}}]).to_string(),
            ),
            HashMap::from([(
                "e3".to_owned(),
                (200, json!({"created": "not-a-date"}).to_string()),
            )]),
            "queue-wait: the forge could not be asked for the commit e3 of refs/heads/queue/cin/x\n",
        ),
    ];

    for (label, refs_resp, commits, want_err) in cases {
        let forge = StubForge::start("super-secret-token", refs_resp, commits);
        let (code, out, err) = invoke(&[
            ("QUEUE_FORGE", &forge.addr),
            ("QUEUE_REPO", "org/repo"),
            ("QUEUE_READ_TOKEN_FILE", &tok),
            ("QUEUE_NOW", &now),
        ]);
        assert_eq!(code, 2, "{label}");
        assert_eq!(out, "", "{label}");
        assert_eq!(err, want_err, "{label}");
        assert!(!out.contains("super-secret-token"), "{label}");
        assert!(!err.contains("super-secret-token"), "{label}");
    }

    // Wrong credential -> 401 -> exit 2, token not leaked.
    let forge = StubForge::start("other-token", (200, "[]".to_owned()), HashMap::new());
    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", &forge.addr),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &tok),
        ("QUEUE_NOW", &now),
    ]);
    assert_eq!(code, 2);
    assert_eq!(out, "");
    assert_eq!(
        err,
        "queue-wait: the forge could not be asked for the queue refs\n"
    );
    assert!(!err.contains("super-secret-token"));
}

#[test]
fn numeric_rfc3339_offsets_and_future_timestamp_clamping() {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_token(&dir, "secret\n");
    let now_ts = parse_rfc3339("2026-06-01T12:00:00Z").unwrap();
    let now = now_ts.to_string();
    let mut commits = HashMap::new();
    // 12:30:00+01:00 == 11:30:00Z -> age 1800s
    commits.insert(
        "plus".to_owned(),
        (
            200,
            json!({"commit": {"committer": {"date": "2026-06-01T12:30:00+01:00"}}}).to_string(),
        ),
    );
    // 07:00:00-04:00 == 11:00:00Z -> age 3600s
    commits.insert(
        "minus".to_owned(),
        (
            200,
            json!({"commit": {"committer": {"date": "2026-06-01T07:00:00-04:00"}}}).to_string(),
        ),
    );
    // 13:00:00Z is in the future -> clamped to 0s
    commits.insert(
        "future".to_owned(),
        (
            200,
            json!({"commit": {"committer": {"date": "2026-06-01T13:00:00Z"}}}).to_string(),
        ),
    );
    let refs = json!([
        {"ref": "refs/heads/queue/tz/plus", "object": {"sha": "plus"}},
        {"ref": "refs/heads/queue/tz/minus", "object": {"sha": "minus"}},
        {"ref": "refs/heads/queue/tz/future", "object": {"sha": "future"}}
    ])
    .to_string();
    let forge = StubForge::start("secret", (200, refs), commits);

    let (code, out, err) = invoke(&[
        ("QUEUE_FORGE", &forge.addr),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &tok),
        ("QUEUE_NOW", &now),
    ]);
    assert_eq!(code, 0);
    assert_eq!(
        out,
        "3600 queue/tz/minus\n1800 queue/tz/plus\n0 queue/tz/future\nqueue-wait: ok (oldest 3600s, limit 7200s)\n"
    );
    assert_eq!(err, "");
}

#[test]
fn helpers_reject_malformed_inputs() {
    assert!(parse_waiting_refs(b"123").is_none());
    assert!(parse_waiting_refs(br#"[{"ref": 42}]"#).is_none());
    assert!(parse_waiting_refs(br#"[{"ref":"refs/heads/queue/a/b","object":{}}]"#).is_none());
    assert_eq!(parse_waiting_refs(br#"[]"#), Some(vec![]));
    assert_eq!(
        parse_rfc3339("2026-06-01T12:00:00+01:00"),
        parse_rfc3339("2026-06-01T11:00:00Z")
    );
    assert_eq!(
        parse_rfc3339("2026-06-01T07:00:00-04:00"),
        parse_rfc3339("2026-06-01T11:00:00Z")
    );
    assert!(parse_rfc3339("not-a-date").is_none());
    let v: Value =
        json!({"commit": {"committer": {"date": 123}}, "created": "2026-06-01T00:00:00Z"});
    assert_eq!(extract_commit_date(&v), None);
}

/// A batch whose entry still waits is listed beside it; the record of one whose entries are gone is not.
#[test]
fn an_unsettled_batch_is_listed_while_an_entry_of_it_waits() {
    let dir = tempfile::tempdir().unwrap();
    let tok = write_token(&dir, "secret\n");
    let record = |message: &str| {
        let date = format_utc(NOW - 9000);
        (
            200,
            json!({"commit": {"committer": {"date": date}, "message": message}}).to_string(),
        )
    };
    let commits = HashMap::from([
        ("aaaa".to_owned(), commit_date(NOW - 100, "committer")),
        (
            "rec".to_owned(),
            record("0123456789012345678901234567890123456789\nbranch: queue-batch/7-1\nentries: a/b aaaa\n"),
        ),
        (
            "old".to_owned(),
            record("sha\nbranch: queue-batch/6-1\nentries: a/b gone\n"),
        ),
    ]);
    let refs = json!([{"ref": "refs/heads/queue/a/b", "object": {"sha": "aaaa"}}]).to_string();
    let forge = StubForge::start("secret", (200, refs), commits);
    let now = NOW.to_string();
    let (code, out, _) = invoke(&[
        ("QUEUE_FORGE", &forge.addr),
        ("QUEUE_REPO", "org/repo"),
        ("QUEUE_READ_TOKEN_FILE", &tok),
        ("QUEUE_NOW", &now),
    ]);
    assert_eq!(code, 1, "{out}");
    assert_eq!(
        out,
        "9000 queue-batch/7-1 (a batch which is not settled; job build of run 5 at attempt 3)\n100 queue/a/b\n"
    );
}
