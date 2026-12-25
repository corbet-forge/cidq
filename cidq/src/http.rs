//! The transport: a read which the forge fails on its side (a `5xx`) is asked again, and a run says all of what
//! started it.
use cidf::http::{Http, Method, Request, Response};
use cidf::{Api, Forge, Token};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// The forge client for whoever reads runs: [`cidf::connect`] over [`Events`].
pub fn connect(forge: Forge, http: Arc<dyn Http>, token: Option<Token>) -> Box<dyn Api> {
    cidf::connect(forge, Arc::new(Events(http)), token)
}

/// The forge names what started a run in two fields, `event` and `trigger_event`, and leaves `event` empty for a run
/// somebody dispatched. The client reads `event` alone, so every name the forge gives is put there, separated by a
/// space.
struct Events(Arc<dyn Http>);

impl Http for Events {
    fn send(&self, request: &Request) -> cidf::Result<Response> {
        let mut answer = self.0.send(request)?;
        if answer.status == 200 && request.url.contains("/actions/runs") {
            if let Ok(mut body) = serde_json::from_slice::<Value>(&answer.body) {
                match body.get_mut("workflow_runs").and_then(Value::as_array_mut) {
                    Some(runs) => runs.iter_mut().for_each(name_events),
                    None => name_events(&mut body),
                }
                answer.body = body.to_string().into_bytes();
            }
        }
        Ok(answer)
    }
}

fn name_events(run: &mut Value) {
    let mut names: Vec<String> = Vec::new();
    for field in ["event", "trigger_event"] {
        let name = match run.get(field) {
            None | Some(Value::Null) => continue,
            Some(Value::String(name)) => name.clone(),
            Some(other) => other.to_string(),
        };
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    if !names.is_empty() {
        run["event"] = Value::String(names.join(" "));
    }
}

/// How often a read is tried in all.
const READ_TRIES: u32 = 3;

/// Repeats a GET or HEAD answered with a `5xx`, at most [`READ_TRIES`] times with `pause` between them. The last
/// answer is handed on as it is. Nothing else is repeated: a write may have been applied.
pub struct RetryReads<H> {
    inner: H,
    pause: Duration,
}

impl<H: Http> RetryReads<H> {
    pub fn new(inner: H, pause: Duration) -> Self {
        Self { inner, pause }
    }
}

impl<H: Http> Http for RetryReads<H> {
    fn send(&self, request: &Request) -> cidf::Result<Response> {
        let read = matches!(request.method, Method::Get | Method::Head);
        let mut tries = 1;
        loop {
            let answer = self.inner.send(request)?;
            if !read || answer.status < 500 || tries == READ_TRIES {
                return Ok(answer);
            }
            std::thread::sleep(self.pause);
            tries += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Answers with these statuses in turn, then with 200.
    struct Statuses(Mutex<Vec<u16>>);

    impl Http for Statuses {
        fn send(&self, request: &Request) -> cidf::Result<Response> {
            let mut left = self.0.lock().unwrap();
            let status = if left.is_empty() { 200 } else { left.remove(0) };
            Ok(Response {
                status,
                headers: Vec::new(),
                body: Vec::new(),
                url: request.url.clone(),
            })
        }
    }

    fn ask(method: Method, statuses: &[u16]) -> (u16, usize) {
        let http = RetryReads::new(Statuses(Mutex::new(statuses.to_vec())), Duration::ZERO);
        let request = Request::new(method, "https://forge.invalid/x");
        let status = http.send(&request).unwrap().status;
        let left = http.inner.0.lock().unwrap().len();
        (status, left)
    }

    #[test]
    fn a_run_carries_both_names_the_forge_gives_for_its_start() {
        use serde_json::json;
        for (event, trigger, both) in [
            (
                json!(""),
                json!("workflow_dispatch"),
                json!("workflow_dispatch"),
            ),
            (json!("push"), json!("push"), json!("push")),
            (
                json!("push"),
                json!("pull_request"),
                json!("push pull_request"),
            ),
            (json!("push"), Value::Null, json!("push")),
            (json!("push"), json!(7), json!("push 7")),
            (json!(""), json!(""), json!("")),
        ] {
            let mut run = json!({"id": 1, "event": event, "trigger_event": trigger});
            name_events(&mut run);
            assert_eq!(run["event"], both);
        }
    }

    #[test]
    fn a_read_the_forge_fails_is_asked_again_a_bounded_number_of_times() {
        assert_eq!(ask(Method::Get, &[500, 502]), (200, 0));
        assert_eq!(ask(Method::Get, &[503, 503, 503, 503]), (503, 1));
    }

    #[test]
    fn a_write_and_a_refusal_are_not_repeated() {
        assert_eq!(ask(Method::Post, &[502, 502]), (502, 1));
        assert_eq!(ask(Method::Get, &[404, 404]), (404, 1));
    }
}
