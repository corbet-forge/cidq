//! The text of every line the queue says, in one place. Other programs read these lines (the landing unit's wrapper greps
//! `queue-land: main is now <sha>`), so a change of a word here is a change of an interface.

/// The prefix of the lines of `land`.
pub const LAND: &str = "queue-land";
/// The prefix of the lines of `land-remote`.
pub const LAND_REMOTE: &str = "queue-land-remote";

pub fn land_not_a_commit() -> String {
    format!("{LAND}: not a full commit id")
}

pub fn land_usage() -> String {
    format!("{LAND}: usage: queue-land <sha40>")
}

pub fn missing_variable(prefix: &str, name: &str) -> String {
    format!("{prefix}: {name}: parameter null or not set")
}

pub fn no_workflow(prefix: &str) -> String {
    format!("{prefix}: QUEUE_CI_WORKFLOWS: names no workflow, so every batch would be green")
}

pub fn unit_without_sha(prefix: &str) -> String {
    format!("{prefix}: QUEUE_LAND_UNIT: must contain {{sha}}")
}

pub fn land_alternate() -> String {
    format!("{LAND}: the local copy's objects are this fetch's alternate")
}

pub fn land_not_a_batch_tip(sha: &str) -> String {
    format!("{LAND}: {sha} is not the tip of a queue-batch ref")
}

pub fn land_already_part(sha: &str) -> String {
    format!("{LAND}: {sha} is already part of main")
}

pub fn land_tree_was_green(tree: &str, commit: &str) -> String {
    format!("{LAND}: tree {tree} was green at {commit}")
}

pub fn land_not_success(workflows: &str, sha: &str, state: &str) -> String {
    format!("{LAND}: the {workflows} runs on {sha} are '{state}', not success")
}

pub fn land_main_moved(sha: &str) -> String {
    format!("{LAND}: main moved; {sha} is not a fast-forward of it")
}

pub fn land_main_moved_during_push() -> String {
    format!("{LAND}: main moved during the push")
}

pub fn land_push_refused() -> String {
    format!("{LAND}: the push was refused")
}

pub fn land_done(sha: &str) -> String {
    format!("{LAND}: main is now {sha}")
}

pub fn remote_not_a_commit() -> String {
    format!("{LAND_REMOTE}: not a full commit id")
}

pub fn remote_usage() -> String {
    format!("{LAND_REMOTE}: usage: queue-land-remote <sha40>")
}

pub fn remote_part_of_main(sha: &str) -> String {
    format!("{LAND_REMOTE}: {sha} is part of main")
}

pub fn remote_main_moved() -> String {
    format!("{LAND_REMOTE}: main moved")
}

pub fn remote_not_on_main(rc: i32, sha: &str) -> String {
    format!("{LAND_REMOTE}: the unit ended ({rc}) and {sha} is not on main")
}
