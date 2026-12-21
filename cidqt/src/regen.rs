//! Regenerate the committed generated files from configured external commands.
//!
//! The commands are named by a JSON configuration file, so this module stays
//! independent of any particular repository: `list_cmd` names the generated
//! paths of a revision, `build_cmd` prints the directory holding freshly
//! generated files, and the optional `ccid_finder_cmd` names a `ccid`
//! executable whose rendered adapters are checked and rewritten as well.
//! Modes mirror the established shell behaviour:
//! - `--list` prints the generated paths of `origin/main`, the configured
//!   list and the renderer's own files alike;
//! - `--check` changes nothing and exits `1` when a generated file is stale;
//! - plain rewrites stale generated files (up to three rounds, until a round
//!   changes nothing), renders the adapters, and prints every path.
//!
//! Configuration problems and bad flags exit `2`.
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Hint shown in the stale message when the configuration names none.
pub const DEFAULT_STALE_HINT: &str = "cidq regen";

const NO_CCID_WARNING: &str = "regen-generated: no released ccid: the ccid adapters are skipped";
const CCID_STALE_LINE: &str = "the ccid adapters (ccid render --check names them)";
const CCID_REFUSED_LINE: &str =
    "regen-generated: ccid render failed (see above): fix .ci/ccid.toml or the adapter it refuses";
const STILL_CHANGING_LINE: &str =
    "regen-generated: the generated files still change after three rounds";
const USAGE_LINE: &str = "usage: cidq regen [--config <path>] [--list | --check]";

/// The configured commands, read from the JSON configuration file.
#[derive(Debug, Deserialize)]
pub struct Config {
    /// Command printing a JSON array of generated paths; `{repo}` and
    /// `{rev}` in each argument are substituted before it runs.
    pub list_cmd: Vec<String>,
    /// Command printing the output directory of freshly generated files.
    pub build_cmd: Vec<String>,
    /// Optional command whose trimmed stdout is the `ccid` executable path.
    #[serde(default)]
    pub ccid_finder_cmd: Option<Vec<String>>,
    /// Optional hint shown in the `--check` stale message.
    #[serde(default)]
    pub stale_hint: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    List,
    Check,
    Plain,
}

struct Options {
    config: Option<String>,
    mode: Mode,
}

/// Run `regen` for the given arguments (without the `regen` word itself),
/// taking configuration from `--config` or `QUEUE_REGEN_CONFIG`.
pub fn run(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> i32 {
    let options = match parse_args(args) {
        Ok(options) => options,
        Err(()) => {
            let _ = writeln!(stderr, "regen-generated: {USAGE_LINE}");
            return 2;
        }
    };
    let config_path = options
        .config
        .clone()
        .or_else(|| env("QUEUE_REGEN_CONFIG"))
        .filter(|path| !path.is_empty());
    let Some(config_path) = config_path else {
        let _ = writeln!(
            stderr,
            "regen-generated: no --config given and QUEUE_REGEN_CONFIG is unset"
        );
        return 2;
    };
    let config = match load_config(&config_path) {
        Ok(config) => config,
        Err(reason) => {
            let _ = writeln!(stderr, "regen-generated: --config {config_path}: {reason}");
            return 2;
        }
    };
    let Some(root) = repo_root() else {
        let _ = writeln!(stderr, "regen-generated: not inside a git repository");
        return 1;
    };
    match options.mode {
        Mode::List => list_mode(&config, &root, stdout, stderr),
        Mode::Check => check_mode(&config, &root, stdout, stderr),
        Mode::Plain => plain_mode(&config, &root, stdout, stderr),
    }
}

fn parse_args(args: &[String]) -> Result<Options, ()> {
    let mut options = Options {
        config: None,
        mode: Mode::Plain,
    };
    let mut seen_mode = false;
    let mut seen_config = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--list" | "--check" => {
                if seen_mode {
                    return Err(());
                }
                seen_mode = true;
                options.mode = if args[i] == "--list" {
                    Mode::List
                } else {
                    Mode::Check
                };
                i += 1;
            }
            "--config" => {
                if seen_config {
                    return Err(());
                }
                seen_config = true;
                i += 1;
                let value = args.get(i).ok_or(())?;
                options.config = Some(value.clone());
                i += 1;
            }
            other => match other.strip_prefix("--config=") {
                Some(value) if !seen_config && !value.is_empty() => {
                    seen_config = true;
                    options.config = Some(value.to_owned());
                    i += 1;
                }
                _ => return Err(()),
            },
        }
    }
    Ok(options)
}

fn load_config(path: &str) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|_| "cannot be read".to_owned())?;
    let config: Config = serde_json::from_str(&text).map_err(|_| "is not valid JSON".to_owned())?;
    if config.list_cmd.is_empty() {
        return Err("list_cmd is empty".to_owned());
    }
    if config.build_cmd.is_empty() {
        return Err("build_cmd is empty".to_owned());
    }
    Ok(config)
}

fn list_mode(config: &Config, root: &Path, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    let Some(rev) = git_text(Some(root), &["rev-parse", "origin/main"]) else {
        let _ = writeln!(stderr, "regen-generated: origin/main cannot be resolved");
        return 1;
    };
    let words = substituted(&config.list_cmd, root, Some(&rev));
    let Some(bytes) = capture(&words, root) else {
        let _ = writeln!(stderr, "regen-generated: the list command failed");
        return 1;
    };
    let Some(paths) = parse_string_array(&bytes) else {
        let _ = writeln!(stderr, "regen-generated: the list command failed");
        return 1;
    };
    for path in &paths {
        let _ = writeln!(stdout, "{path}");
    }
    if let Some(ccid) = find_ccid(config, root, stderr) {
        if let Some(files) = ccid_list_files(&ccid, &rev, root) {
            for path in &files {
                let _ = writeln!(stdout, "{path}");
            }
        }
    }
    0
}

fn check_mode(config: &Config, root: &Path, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    let Some(out_dir) = build_out_dir(config, root, stderr) else {
        return 1;
    };
    let mut stale: Vec<String> = Vec::new();
    for path in collect_files(&out_dir) {
        if differs(&out_dir.join(&path), &root.join(&path)) {
            stale.push(path);
        }
    }
    if let Some(ccid) = find_ccid(config, root, stderr) {
        let words = vec![
            ccid,
            "render".to_owned(),
            "--repo".to_owned(),
            ".".to_owned(),
            "--check".to_owned(),
        ];
        if !succeeds(&words, root) {
            stale.push(CCID_STALE_LINE.to_owned());
        }
    }
    if stale.is_empty() {
        let _ = writeln!(stdout, "regen-generated: the generated files are fresh");
        return 0;
    }
    let hint = config
        .stale_hint
        .as_deref()
        .filter(|hint| !hint.is_empty())
        .unwrap_or(DEFAULT_STALE_HINT);
    let _ = writeln!(stderr, "regen-generated: stale generated file(s):");
    for path in &stale {
        let _ = writeln!(stderr, "{path}");
    }
    let _ = writeln!(stderr);
    let _ = writeln!(stderr, "run {hint} and commit");
    1
}

fn plain_mode(config: &Config, root: &Path, stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    let mut list: Vec<String> = Vec::new();
    for round in 1..=3 {
        let Some(out_dir) = build_out_dir(config, root, stderr) else {
            return 1;
        };
        list = collect_files(&out_dir);
        let mut changed = false;
        for path in &list {
            let source = out_dir.join(path);
            let target = root.join(path);
            if !differs(&source, &target) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&source) else {
                let _ = writeln!(stderr, "regen-generated: cannot read generated file {path}");
                return 1;
            };
            if let Some(parent) = target.parent() {
                if std::fs::create_dir_all(parent).is_err() {
                    let _ = writeln!(
                        stderr,
                        "regen-generated: cannot write generated file {path}"
                    );
                    return 1;
                }
            }
            if std::fs::write(&target, bytes).is_err() {
                let _ = writeln!(
                    stderr,
                    "regen-generated: cannot write generated file {path}"
                );
                return 1;
            }
            changed = true;
        }
        if !changed {
            break;
        }
        if round == 3 {
            let _ = writeln!(stderr, "{STILL_CHANGING_LINE}");
            return 1;
        }
    }
    if let Some(ccid) = find_ccid(config, root, stderr) {
        let words = vec![
            ccid,
            "render".to_owned(),
            "--repo".to_owned(),
            ".".to_owned(),
        ];
        let files = capture(&words, root).and_then(|bytes| parse_render_files(&bytes));
        match files {
            Some(files) => list.extend(files),
            None => {
                let _ = writeln!(stderr, "{CCID_REFUSED_LINE}");
                return 1;
            }
        }
    }
    for path in &list {
        let _ = writeln!(stdout, "{path}");
    }
    0
}

/// The renderer named by the configuration, if one can be had. A missing or
/// failing finder only warns: the adapters are then skipped, never fatal.
fn find_ccid(config: &Config, root: &Path, stderr: &mut dyn Write) -> Option<String> {
    let found = config
        .ccid_finder_cmd
        .as_deref()
        .filter(|words| !words.is_empty())
        .and_then(|words| {
            let words = substituted(words, root, None);
            capture(&words, root)
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .map(|text| text.trim().to_owned())
                .filter(|path| !path.is_empty())
        });
    if found.is_none() {
        let _ = writeln!(stderr, "{NO_CCID_WARNING}");
    }
    found
}

/// The adapter paths a renderer names for a revision's manifest, rendered
/// into an empty directory so a half-done checkout cannot leak in.
fn ccid_list_files(ccid: &str, rev: &str, root: &Path) -> Option<Vec<String>> {
    let manifest = git_bytes(Some(root), &["show", &format!("{rev}:.ci/ccid.toml")])?;
    let tmp = tempfile::tempdir().ok()?;
    let ci_dir = tmp.path().join(".ci");
    std::fs::create_dir_all(&ci_dir).ok()?;
    std::fs::write(ci_dir.join("ccid.toml"), manifest).ok()?;
    let words = vec![
        ccid.to_owned(),
        "render".to_owned(),
        "--repo".to_owned(),
        tmp.path().to_string_lossy().into_owned(),
    ];
    let bytes = capture(&words, root)?;
    parse_render_files(&bytes)
}

fn build_out_dir(config: &Config, root: &Path, stderr: &mut dyn Write) -> Option<PathBuf> {
    let words = substituted(&config.build_cmd, root, None);
    let bytes = capture(&words, root);
    let printed = bytes
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .as_deref()
        .and_then(|text| {
            text.lines()
                .map(str::trim)
                .rfind(|line| !line.is_empty())
                .map(str::to_owned)
        });
    let printed = match printed {
        Some(printed) => printed,
        None => {
            let _ = writeln!(stderr, "regen-generated: the build command failed");
            return None;
        }
    };
    let out_dir = PathBuf::from(printed);
    let out_dir = if out_dir.is_absolute() {
        out_dir
    } else {
        root.join(out_dir)
    };
    if out_dir.is_dir() {
        Some(out_dir)
    } else {
        let _ = writeln!(stderr, "regen-generated: the build command failed");
        None
    }
}

fn repo_root() -> Option<PathBuf> {
    let text = git_text(None, &["rev-parse", "--show-toplevel"])?;
    let path = PathBuf::from(text);
    path.is_dir().then_some(path)
}

fn git_text(dir: Option<&Path>, args: &[&str]) -> Option<String> {
    git_bytes(dir, args)
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn git_bytes(dir: Option<&Path>, args: &[&str]) -> Option<Vec<u8>> {
    let mut command = Command::new("git");
    command
        .args(args)
        .stderr(Stdio::inherit())
        .stdout(Stdio::piped());
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let output = command.output().ok()?;
    output.status.success().then_some(output.stdout)
}

/// Run a configured command in the repository root, capturing stdout; its
/// stderr goes through unchanged. `None` when it fails to run or exits
/// non-zero.
fn capture(words: &[String], dir: &Path) -> Option<Vec<u8>> {
    let (program, rest) = words.split_first()?;
    let output = Command::new(program)
        .args(rest)
        .current_dir(dir)
        .stderr(Stdio::inherit())
        .stdout(Stdio::piped())
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}

/// Run a configured command in the repository root for its exit code alone;
/// stdout is dropped and stderr goes through unchanged.
fn succeeds(words: &[String], dir: &Path) -> bool {
    let (program, rest) = match words.split_first() {
        Some(pair) => pair,
        None => return false,
    };
    Command::new(program)
        .args(rest)
        .current_dir(dir)
        .stderr(Stdio::inherit())
        .stdout(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn substituted(words: &[String], root: &Path, rev: Option<&str>) -> Vec<String> {
    let repo = root.to_string_lossy();
    words
        .iter()
        .map(|word| {
            let mut word = word.replace("{repo}", &repo);
            if let Some(rev) = rev {
                word = word.replace("{rev}", rev);
            }
            word
        })
        .collect()
}

/// Every file under `out_dir`, following symlinks, as sorted
/// (byte order) paths relative to `out_dir`.
fn collect_files(out_dir: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    walk(out_dir, Path::new(""), &mut seen, &mut files);
    files.sort();
    files
}

fn walk(dir: &Path, rel: &Path, seen: &mut HashSet<PathBuf>, files: &mut Vec<String>) {
    if let Ok(canonical) = dir.canonicalize() {
        if !seen.insert(canonical) {
            return;
        }
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let child_rel = rel.join(entry.file_name());
        let Ok(metadata) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if metadata.is_dir() {
            walk(&entry.path(), &child_rel, seen, files);
        } else if metadata.is_file() {
            files.push(child_rel.to_string_lossy().into_owned());
        }
    }
}

fn differs(source: &Path, target: &Path) -> bool {
    match (std::fs::read(source), std::fs::read(target)) {
        (Ok(wanted), Ok(found)) => wanted != found,
        _ => true,
    }
}

fn parse_string_array(bytes: &[u8]) -> Option<Vec<String>> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let items = value.as_array()?;
    items
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn parse_render_files(bytes: &[u8]) -> Option<Vec<String>> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let items = value.get("files")?.as_array()?;
    items
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}
