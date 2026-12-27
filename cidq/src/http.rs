//! The transport: a read which the forge fails on its side (a `5xx`), or which the network loses, is asked again.
use cidf::http::{Http, Method, Request, Response};
use cidf::{Error, TransportKind};
use std::time::Duration;

/// How often a read is tried in all.
const READ_TRIES: u32 = 3;

/// Repeats a GET or HEAD which got a `5xx`, no connection, a broken one or no answer in time, at most [`READ_TRIES`]
/// times with `pause` between them. The last answer is handed on as it is. Nothing else is repeated: a write may have
/// been applied, and a refused certificate stays refused.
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
            let answer = self.inner.send(request);
            let lost = match &answer {
                Ok(response) => response.status >= 500,
                Err(Error::Transport { kind, .. }) => matches!(
                    kind,
                    TransportKind::Timeout | TransportKind::Connect | TransportKind::Reset
                ),
                Err(_) => false,
            };
            if !read || !lost || tries == READ_TRIES {
                return answer;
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
    fn a_read_the_forge_fails_is_asked_again_a_bounded_number_of_times() {
        assert_eq!(ask(Method::Get, &[500, 502]), (200, 0));
        assert_eq!(ask(Method::Get, &[503, 503, 503, 503]), (503, 1));
    }

    /// Fails this often with a broken transfer of this kind, then answers 200.
    struct Broken(Mutex<u32>, TransportKind);

    impl Http for Broken {
        fn send(&self, request: &Request) -> cidf::Result<Response> {
            let mut left = self.0.lock().unwrap();
            if *left == 0 {
                return Statuses(Mutex::new(Vec::new())).send(request);
            }
            *left -= 1;
            Err(Error::Transport {
                kind: self.1,
                detail: "gone".to_owned(),
            })
        }
    }

    #[test]
    fn a_read_the_network_loses_is_asked_again_and_a_write_or_a_certificate_is_not() {
        let send = |method, fails, kind| {
            let http = RetryReads::new(Broken(Mutex::new(fails), kind), Duration::ZERO);
            let request = Request::new(method, "https://forge.invalid/x");
            let answered = http.send(&request).is_ok();
            let left = *http.inner.0.lock().unwrap();
            (answered, left)
        };
        assert_eq!(send(Method::Get, 2, TransportKind::Timeout), (true, 0));
        assert_eq!(send(Method::Get, 4, TransportKind::Reset), (false, 1));
        assert_eq!(send(Method::Post, 2, TransportKind::Connect), (false, 1));
        assert_eq!(send(Method::Get, 2, TransportKind::Certificate), (false, 1));
    }

    #[test]
    fn a_write_and_a_refusal_are_not_repeated() {
        assert_eq!(ask(Method::Post, &[502, 502]), (502, 1));
        assert_eq!(ask(Method::Get, &[404, 404]), (404, 1));
    }
}
