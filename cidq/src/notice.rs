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

pub fn land_other_base(sha: &str) -> String {
    format!("{LAND}: main moved; it is not the commit {sha} was built on")
}

pub fn land_main_moved_during_push() -> String {
    format!("{LAND}: main moved during the push")
}

pub fn half_rules(prefix: &str) -> String {
    format!(
        "{prefix}: QUEUE_LAND_SIGNATURE_RULES and QUEUE_LAND_UNSIGNED_PATHS: set both or neither"
    )
}

pub fn land_rules_hold(commits: usize) -> String {
    format!("{LAND}: main's rules on unsigned commits hold for {commits} commit(s)")
}

pub fn land_rules_refused(why: &str) -> String {
    format!("{LAND}: REFUSED, nothing pushed: {why}")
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

/// The line a command says at its start when a generator is configured and the generator lane is not.
pub fn generator_without_lane(
    prefix: &str,
    get: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let set = |name: &str| get(name).is_some_and(|v| !v.trim().is_empty());
    (set("QUEUE_GENERATED_CMD") && !set("QUEUE_GENERATOR_LANE")).then(|| {
        format!(
            "{prefix}: QUEUE_GENERATED_CMD is set and QUEUE_GENERATOR_LANE is not: a failed generator rejects nobody"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_of_land_are_prefixed_and_worded_as_the_wrapper_reads_them() {
        let sha = "a".repeat(40);
        assert_eq!(land_not_a_commit(), "queue-land: not a full commit id");
        assert_eq!(land_usage(), "queue-land: usage: queue-land <sha40>");
        assert_eq!(
            land_alternate(),
            "queue-land: the local copy's objects are this fetch's alternate"
        );
        assert_eq!(
            land_not_a_batch_tip("abc"),
            "queue-land: abc is not the tip of a queue-batch ref"
        );
        assert_eq!(
            land_already_part("abc"),
            "queue-land: abc is already part of main"
        );
        assert_eq!(
            land_tree_was_green("t1", "c1"),
            "queue-land: tree t1 was green at c1"
        );
        assert_eq!(
            land_not_success("ci.yml", "abc", "failure"),
            "queue-land: the ci.yml runs on abc are 'failure', not success"
        );
        assert_eq!(
            land_main_moved("abc"),
            "queue-land: main moved; abc is not a fast-forward of it"
        );
        assert_eq!(
            land_main_moved_during_push(),
            "queue-land: main moved during the push"
        );
        assert_eq!(land_push_refused(), "queue-land: the push was refused");
        assert_eq!(land_done(&sha), format!("queue-land: main is now {sha}"));
    }

    #[test]
    fn the_lines_of_land_remote_are_prefixed_with_its_own_name() {
        assert_eq!(
            remote_not_a_commit(),
            "queue-land-remote: not a full commit id"
        );
        assert_eq!(
            remote_usage(),
            "queue-land-remote: usage: queue-land-remote <sha40>"
        );
        assert_eq!(
            remote_part_of_main("abc"),
            "queue-land-remote: abc is part of main"
        );
        assert_eq!(remote_main_moved(), "queue-land-remote: main moved");
        assert_eq!(
            remote_not_on_main(3, "abc"),
            "queue-land-remote: the unit ended (3) and abc is not on main"
        );
    }

    #[test]
    fn the_shared_lines_name_the_prefix_of_the_program_that_says_them() {
        assert_eq!(
            missing_variable("queue-land", "QUEUE_FORGE"),
            "queue-land: QUEUE_FORGE: parameter null or not set"
        );
        assert_eq!(
            no_workflow("queue-land-remote"),
            "queue-land-remote: QUEUE_CI_WORKFLOWS: names no workflow, so every batch would be green"
        );
        assert_eq!(
            unit_without_sha("queue-land"),
            "queue-land: QUEUE_LAND_UNIT: must contain {sha}"
        );
    }
}
