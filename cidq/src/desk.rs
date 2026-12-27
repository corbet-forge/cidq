//! The runner desk (`QUEUE_DESK_URL`): a service which knows whether a machine gave a job up. Such a job ends at the
//! forge as a failed one, and only the desk can tell the two apart. `GET <url>/lost?repository=owner/name&job=<id>&handle=<h>`
//! answers `{"result":"lost"|"not_lost"|"unknown","why":...}`. No secret goes there.
use cidf::http::{Http, Method, Request};
use cidf::{Job, RepoId};
use std::sync::Arc;

/// How long "unknown" is asked about again before the job counts as red: the desk looks at an ended job of its own
/// within about ninety seconds, and one which was never its own stays unknown.
pub const UNKNOWN_SECONDS: i64 = 120;

/// The desk and what may be repeated on its word.
#[derive(Clone)]
pub struct Desk {
    /// The base address, without the `/lost`.
    pub url: String,
    /// `QUEUE_REPEAT_LABELS`: a run is repeated only when every job in it asks for nothing outside this list. A
    /// repeat deletes the run's artifacts and runs the jobs which need the lost one, so a release must not be in it.
    pub repeat_labels: Vec<String>,
    pub http: Arc<dyn Http>,
}

/// What the desk says about one ended job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The machine gave it up, or fell silent: the word the desk gives for why.
    Lost(String),
    NotLost,
    Unknown,
    /// No answer which can be read.
    CouldNotAsk,
}

impl Desk {
    /// The label because of which no job of a run with these jobs is repeated; `None`: they may be.
    pub fn forbidding_label(&self, jobs: &[Job]) -> Option<String> {
        jobs.iter().find_map(|job| {
            if job.runs_on.is_empty() {
                return Some("(none said)".to_owned());
            }
            job.runs_on
                .iter()
                .find(|label| !self.repeat_labels.contains(label))
                .cloned()
        })
    }

    pub fn ask(&self, repo: &RepoId, job: &Job) -> Answer {
        let request = Request {
            method: Method::Get,
            url: format!(
                "{}/lost?repository={}/{}&job={}&handle={}",
                self.url.trim_end_matches('/'),
                repo.owner,
                repo.name,
                job.id,
                query_value(&job.handle)
            ),
            headers: Vec::new(),
            body: None,
        };
        let Ok(answer) = self.http.send(&request) else {
            return Answer::CouldNotAsk;
        };
        if answer.status != 200 {
            return Answer::CouldNotAsk;
        }
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(&answer.body) else {
            return Answer::CouldNotAsk;
        };
        let text = |key: &str| body.get(key).and_then(|v| v.as_str());
        match text("result") {
            // the reason goes into the log: only the letters of a word
            Some("lost") => Answer::Lost(
                text("why")
                    .unwrap_or_default()
                    .chars()
                    .filter(|c| c.is_ascii_lowercase() || *c == '_')
                    .take(40)
                    .collect(),
            ),
            Some("not_lost") => Answer::NotLost,
            Some("unknown") => Answer::Unknown,
            _ => Answer::CouldNotAsk,
        }
    }
}

fn query_value(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
