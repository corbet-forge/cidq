//! The transport of `cidq run`: a read which the forge fails on its side (a `5xx`) is asked again.
use cidf::http::{Http, Method, Request, Response};
use std::time::Duration;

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
