//! Settings: each read from the flag, then the environment variable, then the declared file, then derivation
//! or a built-in default. The token file and the log have no built-in default: each comes only from its flag,
//! its environment variable, or the declared file's key, and a missing one is exit 2 before the forge is
//! touched. A clean environment works with none of the flags or variables: the repo is derived from the
//! checkout's origin, the user from the token, and the token and log from the declared file.
//!
//! The declared file is one JSON object with the keys `forge`, `repo`, `user`, `token_sops`, `log`; absent is
//! fine, unreadable or invalid is exit 2.
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The declared file, by default.
pub const DEFAULT_CONFIG_NAME: &str = "queue-break-glass.json";

#[derive(Debug, Clone, PartialEq)]
pub struct Declared {
    pub forge: Option<String>,
    pub repo: Option<String>,
    pub user: Option<String>,
    pub token_sops: Option<String>,
    pub log: Option<String>,
}

impl Declared {
    pub fn empty() -> Self {
        Self {
            forge: None,
            repo: None,
            user: None,
            token_sops: None,
            log: None,
        }
    }

    fn pick(&self, key: &str) -> Option<String> {
        match key {
            "forge" => self.forge.clone(),
            "repo" => self.repo.clone(),
            "user" => self.user.clone(),
            "token_sops" => self.token_sops.clone(),
            "log" => self.log.clone(),
            _ => None,
        }
    }
}

/// Read the declared file at `path`: absent is fine; unreadable or invalid is an error naming the path.
pub fn read_declared(path: &Path) -> Result<Declared, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Declared::empty()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(obj) = value.as_object() else {
        return Err(format!("{}: not a JSON object", path.display()));
    };
    let get = |key: &str| -> Result<Option<String>, String> {
        match obj.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(format!("{}: {key} is not a string", path.display())),
        }
    };
    Ok(Declared {
        forge: get("forge")?,
        repo: get("repo")?,
        user: get("user")?,
        token_sops: get("token_sops")?,
        log: get("log")?,
    })
}

/// The default declared-file path: `$XDG_CONFIG_HOME/queue-break-glass.json`, else
/// `~/.config/queue-break-glass.json`. `$HOME` unset falls back to the passwd entry.
pub fn default_config_path(get: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    if let Some(xdg) = get("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join(DEFAULT_CONFIG_NAME));
    }
    crate::gitproc::home_dir(get).map(|h| h.join(".config").join(DEFAULT_CONFIG_NAME))
}

/// Resolve one setting: flag, then environment, then the declared file.
pub fn resolve(
    flag: Option<String>,
    env_name: &str,
    declared: &Declared,
    key: &str,
    get: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(v) = flag.filter(|v| !v.is_empty()) {
        return Some(v);
    }
    if let Some(v) = get(env_name).filter(|v| !v.is_empty()) {
        return Some(v);
    }
    declared.pick(key).filter(|v| !v.is_empty())
}

/// The fully resolved settings, before derivation of repo/user from git and the forge.
#[derive(Debug, Clone)]
pub struct Settings {
    pub forge: String,
    pub repo_flag: Option<String>,
    pub user_flag: Option<String>,
    pub token_sops: Option<PathBuf>,
    pub log: Option<PathBuf>,
    pub command: Vec<String>,
}

impl Settings {
    pub fn forge(&self) -> &str {
        &self.forge
    }
}

/// A flag-level refusal: usage (exit 2), no command (exit 2), or a setting that cannot be read (exit 2).
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsError {
    Usage,
    NoCommand,
    MissingValue(&'static str),
    BadConfig(String),
    NoTokenSops,
    NoLog,
    NoForge,
}

impl SettingsError {
    pub fn code(&self) -> i32 {
        match self {
            SettingsError::MissingValue(_) => 1,
            _ => 2,
        }
    }
    pub fn line(&self) -> String {
        match self {
            SettingsError::Usage => crate::notice::usage(),
            SettingsError::NoCommand => crate::notice::no_command(),
            SettingsError::MissingValue(name) => {
                format!("{}: {name}: unbound variable", crate::notice::NAME)
            }
            SettingsError::BadConfig(msg) => format!("{}: {msg}", crate::notice::NAME),
            SettingsError::NoTokenSops => format!(
                "{}: no token file: name it with --token-sops FILE, QUEUE_BREAK_TOKEN_SOPS, or the token_sops key of the declared file",
                crate::notice::NAME
            ),
            SettingsError::NoLog => format!(
                "{}: no log file: name it with --log FILE, QUEUE_BREAK_LOG, or the log key of the declared file",
                crate::notice::NAME
            ),
            SettingsError::NoForge => format!(
                "{}: no forge: name its web address with --forge URL, QUEUE_FORGE, or the forge key of the declared file",
                crate::notice::NAME
            ),
        }
    }
}

/// The parsed flags (before `--`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Flags {
    pub forge: Option<String>,
    pub repo: Option<String>,
    pub user: Option<String>,
    pub token_sops: Option<String>,
    pub log: Option<String>,
    pub config: Option<String>,
    pub command: Vec<String>,
}

/// Parse the arguments after the program name, as the shell loop did, extended with `--forge`,
/// `--token-sops`, `--log` and `--config`. A bad flag is usage (exit 2); no command after `--` is exit 2.
pub fn parse_flags(args: &[String]) -> Result<Flags, SettingsError> {
    let mut flags = Flags::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--forge" => {
                let Some(v) = args.get(i + 1) else {
                    return Err(SettingsError::MissingValue("$2"));
                };
                flags.forge = Some(v.clone());
                i += 2;
            }
            "--repo" => {
                let Some(v) = args.get(i + 1) else {
                    return Err(SettingsError::MissingValue("$2"));
                };
                flags.repo = Some(v.clone());
                i += 2;
            }
            "--user" => {
                let Some(v) = args.get(i + 1) else {
                    return Err(SettingsError::MissingValue("$2"));
                };
                flags.user = Some(v.clone());
                i += 2;
            }
            "--token-sops" => {
                let Some(v) = args.get(i + 1) else {
                    return Err(SettingsError::MissingValue("$2"));
                };
                flags.token_sops = Some(v.clone());
                i += 2;
            }
            "--log" => {
                let Some(v) = args.get(i + 1) else {
                    return Err(SettingsError::MissingValue("$2"));
                };
                flags.log = Some(v.clone());
                i += 2;
            }
            "--config" => {
                let Some(v) = args.get(i + 1) else {
                    return Err(SettingsError::MissingValue("$2"));
                };
                flags.config = Some(v.clone());
                i += 2;
            }
            "--" => {
                let command: Vec<String> = args[i + 1..].to_vec();
                if command.is_empty() {
                    return Err(SettingsError::NoCommand);
                }
                flags.command = command;
                return Ok(flags);
            }
            _ => return Err(SettingsError::Usage),
        }
    }
    Err(SettingsError::NoCommand)
}

/// Load the declared file named by `--config`, else the default; then resolve every setting.
pub fn load(
    flags: &Flags,
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<Settings, SettingsError> {
    let config_path = match &flags.config {
        Some(p) => Some(PathBuf::from(p)),
        None => default_config_path(get),
    };
    let declared = match config_path {
        Some(ref p) => read_declared(p).map_err(SettingsError::BadConfig)?,
        None => Declared::empty(),
    };
    let forge = resolve(flags.forge.clone(), "QUEUE_FORGE", &declared, "forge", get);
    let repo_flag = resolve(
        flags.repo.clone(),
        "QUEUE_BREAK_REPO",
        &declared,
        "repo",
        get,
    );
    let user_flag = resolve(
        flags.user.clone(),
        "QUEUE_BREAK_USER",
        &declared,
        "user",
        get,
    );
    let token_sops = resolve(
        flags.token_sops.clone(),
        "QUEUE_BREAK_TOKEN_SOPS",
        &declared,
        "token_sops",
        get,
    )
    .map(PathBuf::from);
    if token_sops.is_none() {
        return Err(SettingsError::NoTokenSops);
    }
    let log =
        resolve(flags.log.clone(), "QUEUE_BREAK_LOG", &declared, "log", get).map(PathBuf::from);
    if log.is_none() {
        return Err(SettingsError::NoLog);
    }
    let Some(forge) = forge else {
        return Err(SettingsError::NoForge);
    };
    Ok(Settings {
        forge,
        repo_flag,
        user_flag,
        token_sops,
        log,
        command: flags.command.clone(),
    })
}

/// Run `sops --decrypt --extract '["api_token"]' <file>` as a process; the token is its stdout, trimmed of
/// the trailing newline `sops` adds. It is never on a command line beyond the file path and never logged.
pub fn read_token(file: &Path) -> Result<String, String> {
    let out = std::process::Command::new("sops")
        .args(["--decrypt", "--extract", r#"["api_token"]"#])
        .arg(file)
        .output()
        .map_err(|e| format!("sops: {e}"))?;
    if !out.status.success() {
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if detail.is_empty() {
            "sops failed".to_owned()
        } else {
            format!("sops failed: {detail}")
        });
    }
    let token = String::from_utf8_lossy(&out.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_owned();
    if token.is_empty() {
        return Err("sops printed no token".to_owned());
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn flags_parse_and_bad_flags_are_usage() {
        let f = parse_flags(&["--repo".into(), "O/N".into(), "--".into(), "true".into()]).unwrap();
        assert_eq!(f.repo.as_deref(), Some("O/N"));
        assert_eq!(f.command, ["true"]);
        assert_eq!(parse_flags(&["--bogus".into()]), Err(SettingsError::Usage));
        assert_eq!(parse_flags(&[]), Err(SettingsError::NoCommand));
        assert_eq!(
            parse_flags(&["--repo".into()]),
            Err(SettingsError::MissingValue("$2"))
        );
        assert_eq!(SettingsError::MissingValue("$2").code(), 1);
        assert_eq!(
            parse_flags(&["--repo=O/N".into(), "--".into(), "true".into()]),
            Err(SettingsError::Usage)
        );
    }

    #[test]
    fn precedence_is_flag_then_env_then_declared() {
        let map = env(&[("QUEUE_FORGE", "https://env.example"), ("HOME", "/h")]);
        let get = |n: &str| map.get(n).cloned();
        let declared = Declared {
            forge: Some("https://declared.example".into()),
            ..Declared::empty()
        };
        assert_eq!(
            resolve(
                Some("https://flag.example".into()),
                "QUEUE_FORGE",
                &declared,
                "forge",
                &get
            )
            .as_deref(),
            Some("https://flag.example")
        );
        assert_eq!(
            resolve(None, "QUEUE_FORGE", &declared, "forge", &get).as_deref(),
            Some("https://env.example")
        );
        let empty = env(&[("HOME", "/h")]);
        let get2 = |n: &str| empty.get(n).cloned();
        assert_eq!(
            resolve(None, "QUEUE_FORGE", &declared, "forge", &get2).as_deref(),
            Some("https://declared.example")
        );
        assert_eq!(
            resolve(None, "QUEUE_FORGE", &Declared::empty(), "forge", &get2),
            None
        );
    }

    #[test]
    fn a_declared_file_is_read_and_absent_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("nope.json");
        assert_eq!(read_declared(&absent).unwrap(), Declared::empty());
        let present = dir.path().join("c.json");
        std::fs::write(&present, r#"{"forge":"https://x","repo":"O/N"}"#).unwrap();
        let d = read_declared(&present).unwrap();
        assert_eq!(d.forge.as_deref(), Some("https://x"));
        assert_eq!(d.repo.as_deref(), Some("O/N"));
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "not json").unwrap();
        assert!(read_declared(&bad).is_err());
        let wrong = dir.path().join("wrong.json");
        std::fs::write(&wrong, r#"{"forge":3}"#).unwrap();
        assert!(read_declared(&wrong).is_err());
    }

    #[test]
    fn the_default_config_is_neutral() {
        let map = env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/c")]);
        let get = |n: &str| map.get(n).cloned();
        assert_eq!(
            default_config_path(&get),
            Some(PathBuf::from("/c/queue-break-glass.json"))
        );
        let map2 = env(&[("HOME", "/h")]);
        let get2 = |n: &str| map2.get(n).cloned();
        assert_eq!(
            default_config_path(&get2),
            Some(PathBuf::from("/h/.config/queue-break-glass.json"))
        );
    }

    #[test]
    fn no_token_path_no_log_path_and_no_forge_are_exit_two_naming_the_flag_and_the_key() {
        let map = env(&[("HOME", "/h")]);
        let get = |n: &str| map.get(n).cloned();
        let flags = Flags {
            command: vec!["true".into()],
            ..Flags::default()
        };
        let err = load(&flags, &get).unwrap_err();
        assert_eq!(err, SettingsError::NoTokenSops);
        assert_eq!(err.code(), 2);
        assert!(err.line().contains("--token-sops"), "{}", err.line());
        assert!(err.line().contains("token_sops"), "{}", err.line());

        let map = env(&[("HOME", "/h"), ("QUEUE_BREAK_TOKEN_SOPS", "/t")]);
        let get = |n: &str| map.get(n).cloned();
        let err = load(&flags, &get).unwrap_err();
        assert_eq!(err, SettingsError::NoLog);
        assert_eq!(err.code(), 2);
        assert!(err.line().contains("--log"), "{}", err.line());
        assert!(err.line().contains("log"), "{}", err.line());

        let map = env(&[
            ("HOME", "/h"),
            ("QUEUE_BREAK_TOKEN_SOPS", "/t"),
            ("QUEUE_BREAK_LOG", "/l"),
        ]);
        let get = |n: &str| map.get(n).cloned();
        let err = load(&flags, &get).unwrap_err();
        assert_eq!(err, SettingsError::NoForge);
        assert_eq!(err.code(), 2);
        assert!(err.line().contains("--forge"), "{}", err.line());
        assert!(err.line().contains("the forge key"), "{}", err.line());
    }

    #[test]
    fn the_log_flag_overrides_the_declared_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("c.json");
        std::fs::write(
            &config,
            r#"{"forge":"https://x","token_sops":"/t","log":"/declared.log"}"#,
        )
        .unwrap();
        let map = env(&[("HOME", "/h")]);
        let get = |n: &str| map.get(n).cloned();
        let flags = Flags {
            config: Some(config.display().to_string()),
            log: Some("/flag.log".into()),
            command: vec!["true".into()],
            ..Flags::default()
        };
        let s = load(&flags, &get).unwrap();
        assert_eq!(s.token_sops.as_deref(), Some(Path::new("/t")));
        assert_eq!(s.log.as_deref(), Some(Path::new("/flag.log")));

        // and both from the declared file alone
        let flags = Flags {
            config: Some(config.display().to_string()),
            command: vec!["true".into()],
            ..Flags::default()
        };
        let s = load(&flags, &get).unwrap();
        assert_eq!(s.log.as_deref(), Some(Path::new("/declared.log")));
    }
}
