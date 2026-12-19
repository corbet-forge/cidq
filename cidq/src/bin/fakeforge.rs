//! `cidq-fakeforge`: a scripted fake of the part of a Forgejo's HTTP interface the queue reads, for the tests and the proof of
//! this package. It answers from a script file and writes one line per request to a log, so a proof can compare what two
//! programs asked in order, method, path, query and credential.
//!
//! ```text
//! cidq-fakeforge SCRIPT.json LOG PORTFILE
//! ```
//!
//! The script is a JSON object:
//!
//! | Key | Meaning |
//! |---|---|
//! | `token` | the credential the requests must carry (`Authorization: token <value>` or `Bearer <value>`); another one is answered 401 |
//! | `runs` | an object from a commit id to the list of run objects the listing of that commit answers |
//! | `runs_status` | when set, every listing of runs answers this status with the body of `runs_body` (default empty) |
//! | `runs_body` | the raw body for `runs_status` |
//!
//! A listing honours `page` and `limit` when it is sent: page N holds runs (N-1)*`limit` up to N*`limit`; without
//! `page` the whole table answers, as a Forgejo 17 does. Every other path answers 404. The server listens on a free port of
//! 127.0.0.1, writes the port to PORTFILE and runs until it is killed. One line is logged per request:
//! `METHOD PATH?QUERY` and, after a tab, the value of the `Authorization` header.
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [script, log, port_file] = &args[..] else {
        eprintln!("usage: cidq-fakeforge SCRIPT.json LOG PORTFILE");
        std::process::exit(2);
    };
    let script: Value =
        serde_json::from_slice(&std::fs::read(script).expect("the script")).expect("a JSON script");
    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let port = listener.local_addr().expect("an address").port();
    std::fs::write(port_file, format!("{port}\n")).expect("the port file");
    for stream in listener.incoming().flatten() {
        let _ = serve(stream, &script, log);
    }
}

fn serve(stream: TcpStream, script: &Value, log: &str) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut start = String::new();
    reader.read_line(&mut start)?;
    let mut auth = String::new();
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            match name.to_ascii_lowercase().as_str() {
                "authorization" => auth = value.trim().to_owned(),
                "content-length" => length = value.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let mut parts = start.split_whitespace();
    let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let mut file = OpenOptions::new().create(true).append(true).open(log)?;
    writeln!(file, "{method} {target}\t{auth}")?;
    let (status, text) = answer(script, method, target, &auth);
    let mut out = stream;
    write!(
        out,
        "HTTP/1.1 {status}\r\nContent-Type: application/json;charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    )?;
    out.flush()
}

fn answer(script: &Value, method: &str, target: &str, auth: &str) -> (&'static str, String) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if let Some(token) = script.get("token").and_then(Value::as_str) {
        if auth != format!("token {token}") && auth != format!("Bearer {token}") {
            return (
                "401 Unauthorized",
                json!({"message": "token is required"}).to_string(),
            );
        }
    }
    if method == "GET" && path.ends_with("/actions/runs") {
        if let Some(status) = script.get("runs_status").and_then(Value::as_u64) {
            let body = script
                .get("runs_body")
                .and_then(Value::as_str)
                .unwrap_or("");
            return (reason(status), body.to_owned());
        }
        let pair = |name: &str| {
            query
                .split('&')
                .find_map(|p| p.strip_prefix(name).and_then(|r| r.strip_prefix('=')))
        };
        let all: Vec<Value> = pair("head_sha")
            .and_then(|sha| script.get("runs")?.get(sha)?.as_array().cloned())
            .unwrap_or_default();
        let page: usize = pair("page").and_then(|p| p.parse().ok()).unwrap_or(0);
        let limit: usize = pair("limit")
            .and_then(|p| p.parse().ok())
            .unwrap_or(usize::MAX);
        let shown: Vec<Value> = if page == 0 {
            all.clone()
        } else {
            all.iter()
                .skip((page - 1).saturating_mul(limit))
                .take(limit)
                .cloned()
                .collect()
        };
        return (
            "200 OK",
            json!({"total_count": all.len(), "workflow_runs": shown}).to_string(),
        );
    }
    ("404 Not Found", json!({"message": "not found"}).to_string())
}

fn reason(status: u64) -> &'static str {
    match status {
        200 => "200 OK",
        401 => "401 Unauthorized",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        500 => "500 Internal Server Error",
        502 => "502 Bad Gateway",
        _ => "500 Internal Server Error",
    }
}
