//! `cidq dependents` as a program, for what depends on its environment.
use std::path::Path;
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A git hook names its repository in `GIT_DIR`; that must not be the one the copies are made in.
#[test]
fn the_callers_repository_is_left_alone_when_the_environment_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let bare = dir.path().join("forge/o/p.git");
    let work = dir.path().join("work");
    let victim = dir.path().join("victim");
    for path in [&bare, &work, &victim] {
        std::fs::create_dir_all(path).unwrap();
    }
    git(&bare, &["init", "-q", "--bare"]);
    git(&work, &["init", "-q"]);
    git(&work, &["commit", "-q", "--allow-empty", "-m", "theirs"]);
    git(
        &work,
        &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
    );
    git(&victim, &["init", "-q"]);
    git(&victim, &["commit", "-q", "--allow-empty", "-m", "mine"]);
    git(
        &victim,
        &["remote", "add", "origin", "https://mine.invalid/x.git"],
    );
    git(&victim, &["checkout", "-q", "-b", "work"]);
    let state = || {
        (
            git(&victim, &["config", "remote.origin.url"]),
            git(&victim, &["for-each-ref"]),
        )
    };
    let before = state();
    let declaration = dir.path().join("repositories.json");
    std::fs::write(&declaration, r#"{"repositories": {"o/p": {}}}"#).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_cidq"))
        .args(["dependents", "plan"])
        .arg(&declaration)
        .arg(dir.path().join("store"))
        .arg("o/p")
        .env(
            "QUEUE_FORGE",
            format!("file://{}", dir.path().join("forge").display()),
        )
        .env("GIT_DIR", victim.join(".git"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(state(), before);
}

/// A second run finds nothing moved and fetches nothing, a damaged copy is read anew, and a listed repository
/// which the forge does not have is a failure, never guessed away.
#[test]
fn what_was_read_is_kept_and_what_cannot_be_read_fails() {
    let dir = tempfile::tempdir().unwrap();
    let bare = dir.path().join("forge/o/p.git");
    let work = dir.path().join("work");
    for path in [&bare, &work] {
        std::fs::create_dir_all(path).unwrap();
    }
    git(&bare, &["init", "-q", "--bare"]);
    git(&work, &["init", "-q"]);
    std::fs::write(work.join("Cargo.lock"), "version = 4\n").unwrap();
    git(&work, &["add", "Cargo.lock"]);
    git(&work, &["commit", "-q", "-m", "c"]);
    git(
        &work,
        &["push", "-q", bare.to_str().unwrap(), "HEAD:refs/heads/main"],
    );
    let declaration = dir.path().join("repositories.json");
    std::fs::write(&declaration, r#"{"repositories": {"o/p": {}}}"#).unwrap();
    let plan = |trace: &Path| {
        let out = Command::new(env!("CARGO_BIN_EXE_cidq"))
            .args(["dependents", "plan"])
            .arg(&declaration)
            .arg(dir.path().join("store"))
            .arg("o/p")
            .env(
                "QUEUE_FORGE",
                format!("file://{}", dir.path().join("forge").display()),
            )
            .env("GIT_TRACE", trace)
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    };
    let fetched = |trace: &Path| {
        std::fs::read_to_string(trace)
            .unwrap()
            .contains("upload-pack --filter")
            || std::fs::read_to_string(trace)
                .unwrap()
                .contains("built-in: git fetch")
    };
    let first = dir.path().join("first.trace");
    let (code, out) = plan(&first);
    assert_eq!(code, 0, "{out}");
    assert!(fetched(&first));
    let second = dir.path().join("second.trace");
    assert_eq!(plan(&second), (0, out.clone()));
    assert!(!fetched(&second));
    std::fs::remove_dir_all(dir.path().join("store/o/p.git/objects")).unwrap();
    let third = dir.path().join("third.trace");
    assert_eq!(plan(&third), (0, out));
    assert!(fetched(&third));

    std::fs::write(
        &declaration,
        r#"{"repositories": {"o/p": {}, "o/gone": {}}}"#,
    )
    .unwrap();
    let (code, out) = plan(&dir.path().join("fourth.trace"));
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("unread o/gone: "), "{out}");
    assert!(out.contains("1 not read"), "{out}");
}
