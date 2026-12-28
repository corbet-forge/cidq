use std::process::{Command, Output};

const USAGE: &str = "usage: cidq land <sha40> | cidq land-remote <sha40> | cidq run | cidq waiting | cidq regen [--config <path>] [--list | --check] | cidq qbatch <round> [--dry-classify | --settle] | cidq qbatch --retry <name>… | cidq dependents plan|test <repositories.json> <store> <owner/name>[=<git dir>@<revision>]... | cidq dependents test --commits <file.toml> <store> | cidq adopt [--dry-run]";

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cidq"))
        .args(args)
        .env_clear()
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

#[test]
fn version_prints_the_package_version_on_stdout() {
    for flag in ["--version", "-V"] {
        let out = run(&[flag]);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(
            stdout(&out),
            format!("cidq {}\n", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(stderr(&out), "");
    }
}

#[test]
fn help_prints_the_usage_on_stdout() {
    for flag in ["--help", "-h", "help"] {
        let out = run(&[flag]);
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(stdout(&out), format!("{USAGE}\n"));
        assert_eq!(stderr(&out), "");
    }
}

#[test]
fn no_or_unknown_command_prints_the_usage_on_stderr_and_exits_two() {
    for args in [&[][..], &["bogus"][..], &["land-remote-typo"][..]] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(stdout(&out), "", "{args:?}");
        assert_eq!(stderr(&out), format!("{USAGE}\n"), "{args:?}");
    }
}

#[test]
fn an_extra_argument_is_usage_and_exits_two() {
    let sha = "a".repeat(40);
    for subcommand in ["land", "land-remote"] {
        let out = run(&[subcommand, &sha, "extra"]);
        assert_eq!(out.status.code(), Some(2), "{subcommand}");
        assert_eq!(stdout(&out), "", "{subcommand}");
        assert_eq!(stderr(&out), format!("{USAGE}\n"), "{subcommand}");
    }
}

#[test]
fn a_missing_commit_prints_the_subcommands_usage_and_exits_one() {
    for (subcommand, line) in [
        ("land", "queue-land: usage: queue-land <sha40>\n"),
        (
            "land-remote",
            "queue-land-remote: usage: queue-land-remote <sha40>\n",
        ),
    ] {
        let out = run(&[subcommand]);
        assert_eq!(out.status.code(), Some(1), "{subcommand}");
        assert_eq!(stdout(&out), "", "{subcommand}");
        assert_eq!(stderr(&out), line, "{subcommand}");
    }
}

#[test]
fn a_valid_commit_reaches_each_subcommand() {
    let sha = "a".repeat(40);
    for (subcommand, line) in [
        (
            "land",
            "queue-land: QUEUE_FORGE: parameter null or not set\n",
        ),
        (
            "land-remote",
            "queue-land-remote: QUEUE_SYSTEMCTL: parameter null or not set\n",
        ),
    ] {
        let out = run(&[subcommand, &sha]);
        assert_eq!(out.status.code(), Some(1), "{subcommand}");
        assert_eq!(stdout(&out), "", "{subcommand}");
        assert_eq!(stderr(&out), line, "{subcommand}");
    }
}

#[test]
fn waiting_with_an_extra_argument_is_usage_and_exits_two() {
    let out = run(&["waiting", "extra"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(stdout(&out), "");
    assert_eq!(stderr(&out), format!("{USAGE}\n"));
}

#[test]
fn regen_without_a_config_names_the_config_flag_and_exits_two() {
    let out = run(&["regen"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(stdout(&out), "");
    assert_eq!(
        stderr(&out),
        "regen-generated: no --config given and QUEUE_REGEN_CONFIG is unset\n"
    );
}

#[test]
fn regen_with_bad_flags_is_usage_and_exits_two() {
    let usage_line = "regen-generated: usage: cidq regen [--config <path>] [--list | --check]\n";
    for args in [
        &["regen", "--list", "--check"][..],
        &["regen", "--bogus"][..],
        &["regen", "--config"][..],
        &["regen", "extra"][..],
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(stdout(&out), "", "{args:?}");
        assert_eq!(stderr(&out), usage_line, "{args:?}");
    }
}

#[test]
fn qbatch_usage_and_arity_are_enforced() {
    // No round, too many rounds, and a `--dry-classify` in the round's place are usage
    // (exit 2, usage on stderr) — never a round named `--dry-classify`.
    for args in [
        &["qbatch"][..],
        &["qbatch", "r1", "extra", "extra"][..],
        &["qbatch", "--dry-classify"][..],
        &["qbatch", "--settle"][..],
        &["qbatch", "r1", "--bogus"][..],
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(stdout(&out), "", "{args:?}");
        assert_eq!(stderr(&out), format!("{USAGE}\n"), "{args:?}");
    }
}

#[test]
fn qbatch_reaches_the_subcommand_and_requires_the_state_variable() {
    // A well-formed round reaches the driver, which names the missing state variable.
    for args in [
        &["qbatch", "r1"][..],
        &["qbatch", "r1", "--dry-classify"][..],
    ] {
        let out = run(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(stdout(&out), "", "{args:?}");
        assert!(
            stderr(&out).contains("QUEUE_QBATCH_STATE"),
            "stderr names the state variable for {args:?}: {}",
            stderr(&out)
        );
    }
}

#[test]
fn waiting_reaches_the_subcommand_and_requires_queue_forge() {
    let out = run(&["waiting"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(stdout(&out), "");
    assert_eq!(stderr(&out), "queue-wait: missing QUEUE_FORGE\n");
}

#[test]
fn a_generator_without_its_lane_is_said_at_the_start() {
    let said = "queue-qbatch: QUEUE_GENERATED_CMD is set and QUEUE_GENERATOR_LANE is not";
    for args in [&["qbatch", "1"][..], &["qbatch", "1", "--settle"]] {
        let with = |lane: &str| {
            Command::new(env!("CARGO_BIN_EXE_cidq"))
                .args(args)
                .env_clear()
                .env("QUEUE_GENERATED_CMD", "gen")
                .env("QUEUE_GENERATOR_LANE", lane)
                .output()
                .unwrap()
        };
        assert!(stderr(&with("")).starts_with(said), "{args:?}");
        assert!(!stderr(&with("names")).contains(said), "{args:?}");
    }
}

/// The queue has no person built in: a command which commits names both variables and does nothing.
#[test]
fn a_committing_command_without_an_identity_is_exit_2() {
    let line = "QUEUE_GIT_NAME and QUEUE_GIT_EMAIL: parameter null or not set";
    let state = tempfile::tempdir().unwrap();
    let dir = state.path().join("state");
    for (prefix, args) in [
        ("queue-run", &["run"][..]),
        ("queue-qbatch", &["qbatch", "1"]),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_cidq"))
            .args(args)
            .env_clear()
            .envs([
                ("QUEUE_FORGE", "https://forge.invalid"),
                ("QUEUE_REPO", "o/r"),
                ("QUEUE_TOKEN", "t"),
                ("QUEUE_LAND_CMD", "true"),
                ("QUEUE_QBATCH_CHAINS", "chains"),
                ("QUEUE_QBATCH_PUSH_CMD", "true"),
                ("QUEUE_QBATCH_CHECK_CMD", "true"),
                ("QUEUE_QBATCH_VERDICTS_FILE", "verdicts"),
                ("QUEUE_GIT_NAME", "t"),
            ])
            .env("QUEUE_QBATCH_STATE", &dir)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(stderr(&out), format!("{prefix}: {line}\n"));
        assert!(!dir.exists(), "nothing is made");
    }
}
