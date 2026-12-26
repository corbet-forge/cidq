//! The decision "green": a pure function of the runs the forge lists for a commit.
use cidf::{Run, RunStatus};

/// The workflows a setting names: separated by spaces, empty words dropped.
pub fn workflows(setting: &str) -> Vec<String> {
    setting
        .split(' ')
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The events whose runs say whether a commit is green. A run of any other event may have run another commit than the one
/// it is listed under, with a workflow somebody else wrote (`pull_request`, `pull_request_target`), so an event which
/// is not named here does not count.
pub const EVENTS: [&str; 2] = ["push", "workflow_dispatch"];

/// The names the forge gives for what started `run`. It has two fields for that and leaves `event` empty for a run
/// somebody dispatched.
pub fn events(run: &Run) -> impl Iterator<Item = &str> {
    [run.event.as_str(), run.trigger_event.as_str()]
        .into_iter()
        .filter(|name| !name.is_empty())
}

/// Whether `run` may say that its commit is green: each of its [`events`] is one of [`EVENTS`]. No name is none of them.
pub fn counts(run: &Run) -> bool {
    events(run).next().is_some() && events(run).all(|name| EVENTS.contains(&name))
}

/// Whether every workflow in `wanted` has at least one run among `runs` and every such run is a success. A run of a
/// workflow that is not wanted does not count. When `refs` is given, only the runs on one of those refs count: a
/// fast-forward batch's commit is the worker's own and carries the runs of the worker's hold ref, which are not the
/// batch's verdict. With nothing wanted nothing is missing, so that is green.
pub fn green(runs: &[Run], wanted: &[String], refs: Option<&[String]>) -> bool {
    let counted: Vec<&Run> = runs
        .iter()
        .filter(|r| refs.is_none_or(|refs| refs.contains(&r.git_ref)))
        .collect();
    wanted.iter().all(|w| {
        let mut of = counted.iter().filter(|r| r.workflow == *w).peekable();
        of.peek().is_some() && of.all(|r| r.status == RunStatus::Success)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(workflow: &str, status: RunStatus, git_ref: &str) -> Run {
        Run {
            id: 1,
            workflow: workflow.to_owned(),
            status,
            git_ref: git_ref.to_owned(),
            commit: "0".repeat(40),
            event: String::new(),
            trigger_event: String::new(),
            number: 0,
            title: String::new(),
            web_url: String::new(),
            created: String::new(),
            updated: String::new(),
            event_payload: String::new(),
        }
    }

    fn want(setting: &str) -> Vec<String> {
        workflows(setting)
    }

    #[test]
    fn a_run_counts_when_every_name_the_forge_gives_for_its_start_counts() {
        for (event, trigger, does) in [
            ("push", "push", true),
            ("push", "", true),
            ("", "workflow_dispatch", true),
            ("push", "workflow_dispatch", true),
            ("", "", false),
            (" ", "", false),
            ("pull_request", "pull_request", false),
            ("push", "pull_request", false),
            ("pull_request_target", "workflow_dispatch", false),
            ("schedule", "schedule", false),
            ("", "an_event_nobody_knows", false),
        ] {
            let mut r = run("ci.yml", RunStatus::Success, "main");
            r.event = event.to_owned();
            r.trigger_event = trigger.to_owned();
            assert_eq!(counts(&r), does, "{event:?} {trigger:?}");
        }
    }

    #[test]
    fn a_setting_is_split_on_spaces_and_empty_words_are_dropped() {
        assert_eq!(want(" ci.yml  render.yml "), ["ci.yml", "render.yml"]);
        assert!(want("").is_empty());
    }

    #[test]
    fn every_wanted_workflow_needs_a_run_and_every_run_a_success() {
        let ok = run("ci.yml", RunStatus::Success, "b");
        assert!(green(std::slice::from_ref(&ok), &want("ci.yml"), None));
        assert!(!green(
            std::slice::from_ref(&ok),
            &want("ci.yml other.yml"),
            None
        ));
        assert!(!green(&[], &want("ci.yml"), None));
        let bad = run("ci.yml", RunStatus::Cancelled, "b");
        assert!(!green(&[ok.clone(), bad], &want("ci.yml"), None));
        let running = run("ci.yml", RunStatus::Running, "b");
        assert!(!green(&[ok], &want("ci.yml"), None) == green(&[running], &want("ci.yml"), None));
    }

    #[test]
    fn a_run_of_a_workflow_that_is_not_wanted_does_not_count() {
        let ok = run("ci.yml", RunStatus::Success, "b");
        let other = run("deploy.yml", RunStatus::Failure, "b");
        assert!(green(&[ok, other], &want("ci.yml"), None));
    }

    #[test]
    fn with_refs_only_the_runs_of_those_refs_count() {
        let batch = ["queue-batch/1-1".to_owned()];
        let hold_red = run("ci.yml", RunStatus::Failure, "hold/x");
        let batch_ok = run("ci.yml", RunStatus::Success, "queue-batch/1-1");
        assert!(green(
            &[hold_red.clone(), batch_ok],
            &want("ci.yml"),
            Some(&batch)
        ));
        // a green run of another ref is not the batch's verdict
        let hold_ok = run("ci.yml", RunStatus::Success, "hold/x");
        assert!(!green(&[hold_ok], &want("ci.yml"), Some(&batch)));
        assert!(!green(&[hold_red], &want("ci.yml"), Some(&batch)));
    }

    #[test]
    fn nothing_wanted_is_green() {
        assert!(green(&[], &[], None));
    }
}
