//! The transport: a read which the forge fails on its side (a `5xx`), or which the network loses, is asked again.
use cidf::http::{Http, Method, Redirects, Request, Response, Settings};
use cidf::{Error, TransportKind};
use std::time::Duration;

/// The transport to the forge. No bound on a whole exchange: one which moves a byte goes on, one in which none moves
/// for `stall` ends.
pub(crate) fn transport(stall: Duration) -> Settings {
    Settings {
        user_agent: concat!("cidq/", env!("CARGO_PKG_VERSION")).to_owned(),
        timeout: Duration::MAX,
        stall: Some(stall),
        redirects: Redirects::None,
        ..Settings::default()
    }
}

/// How long a connection to the forge may stay without a byte.
pub(crate) const SILENT: Duration = Duration::from_secs(60);

/// How often a read is tried in all.
const READ_TRIES: u32 = 3;

/// Repeats a GET or HEAD which got a `5xx`, no connection, a broken one or no answer in time, at most [`READ_TRIES`]
/// times with `pause` between them. The last answer is handed on as it is. Nothing else is repeated: a write may have
/// been applied, and a refused certificate stays refused. Where the run waits for the forge ([`crate::reach`]), a
/// forge which does not answer is waited for, and a write which was never sent is sent then.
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
        let answer = if crate::reach::waits() {
            crate::reach::patiently(|| self.inner.send(request), |a| unanswered(a, read))
        } else {
            let mut tries = 1;
            loop {
                let answer = self.inner.send(request);
                if !read || !unanswered(&answer, read) || tries == READ_TRIES {
                    break answer;
                }
                std::thread::sleep(self.pause);
                tries += 1;
            }
        };
        let refused = match &answer {
            Ok(response) => matches!(response.status, 401 | 403),
            // loud, since a run which ends on it says nothing else about why
            Err(Error::Transport {
                kind: TransportKind::Certificate,
                detail,
            }) => {
                println!("queue: the certificate of the forge does not hold: {detail}");
                true
            }
            Err(_) => false,
        };
        if read && (refused || unanswered(&answer, read)) {
            crate::reach::note_failed();
        }
        answer
    }
}

/// Whether this is no answer: nothing of the forge was reached, or it failed on its side. A write counts only where
/// no connection was made, so nothing was sent.
fn unanswered(answer: &cidf::Result<Response>, read: bool) -> bool {
    match answer {
        Ok(response) => read && response.status >= 500,
        Err(Error::Transport { kind, .. }) => match kind {
            TransportKind::Connect => true,
            TransportKind::Timeout | TransportKind::Reset => read,
            _ => false,
        },
        Err(_) => false,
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
    fn a_read_which_fails_while_the_forge_answers_is_asked_three_times_and_counted() {
        crate::reach::wait_for_the_forge_asking(Duration::ZERO, || true);
        let before = crate::reach::failed();
        assert_eq!(ask(Method::Get, &[502; 9]), (502, 6));
        assert_eq!(ask(Method::Get, &[404, 404]), (404, 1));
        assert_eq!(crate::reach::failed(), before + 1);
    }

    #[test]
    fn a_waiting_request_goes_on_until_the_forge_answers() {
        let asked = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = asked.clone();
        crate::reach::wait_for_the_forge_asking(Duration::ZERO, move || {
            count.set(count.get() + 1);
            count.get() > 10
        });
        let mut http = RetryReads::new(
            Broken(Mutex::new(2), TransportKind::Connect),
            Duration::ZERO,
        );
        for method in [Method::Get, Method::Post] {
            *http.inner.0.lock().unwrap() = 2;
            asked.set(0);
            let request = Request::new(method, "https://forge.invalid/x");
            assert_eq!(http.send(&request).unwrap().status, 200);
        }
        // a write which may have arrived is not sent again
        http.inner.1 = TransportKind::Timeout;
        *http.inner.0.lock().unwrap() = 2;
        let request = Request::new(Method::Post, "https://forge.invalid/x");
        assert!(http.send(&request).is_err());
        assert_eq!(*http.inner.0.lock().unwrap(), 1);
    }

    #[test]
    fn the_transport_ends_a_silent_connection_and_nothing_else() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/x", silent.local_addr().unwrap());
        let mut settings = transport(Duration::from_secs(1));
        assert_eq!(settings.timeout, Duration::MAX);
        settings.ambient_proxy = false;
        let started = std::time::Instant::now();
        let answer = cidf::http::Client::with(settings).send(&Request::new(Method::Get, &url));
        assert!(unanswered(&answer, true), "{answer:?}");
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn a_write_and_a_refusal_are_not_repeated() {
        assert_eq!(ask(Method::Post, &[502, 502]), (502, 1));
        assert_eq!(ask(Method::Get, &[404, 404]), (404, 1));
    }
}
