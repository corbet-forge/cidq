//! Git as a process: git is the transport, never a library inside it.
use std::path::Path;
use std::process::{Command, ExitStatus};

/// The exit code a shell would report for a status: the code, or 128 plus the signal.
pub fn code_of(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// `git remote get-url origin` in `dir`, captured. Its error goes through unchanged.
pub fn remote_origin(dir: &Path) -> (i32, String) {
    let out = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(dir)
        .output();
    match out {
        Ok(out) => (
            code_of(out.status),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ),
        Err(_) => (127, String::new()),
    }
}

/// The `owner/name` of a remote address: https, `ssh://` and scp forms; the last two path parts, `.git` removed.
/// Nothing derivable is `None`.
pub fn repo_of_remote(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let path = if let Some(rest) = url.split_once("://").map(|(_, rest)| rest) {
        // scheme://[user@]host[:port]/owner/name
        let after_host = rest.split_once('/').map(|(_, p)| p)?;
        after_host
    } else if url.contains(':') {
        // [user@]host:owner/name
        url.split_once(':')?.1
    } else {
        url
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.rsplitn(3, '/');
    let name = parts.next()?.trim();
    let owner = parts.next()?.trim();
    if owner.is_empty()
        || name.is_empty()
        || owner.contains([' ', '\t'])
        || name.contains([' ', '\t'])
    {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

/// The home directory: `$HOME`, else the passwd entry of the uid.
pub fn home_dir(get: &dyn Fn(&str) -> Option<String>) -> Option<std::path::PathBuf> {
    if let Some(home) = get("HOME").filter(|v| !v.is_empty()) {
        return Some(std::path::PathBuf::from(home));
    }
    // No HOME (a clean environment): the passwd entry. Read /etc/passwd; the 6th colon field is the home.
    let uid = current_uid();
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    for line in passwd.lines() {
        let mut fields = line.split(':');
        let _name = fields.next();
        let _password = fields.next();
        let Some(entry_uid) = fields.next() else {
            continue;
        };
        if entry_uid.trim().parse::<u32>().ok() != Some(uid) {
            continue;
        }
        let _gid = fields.next();
        let _gecos = fields.next();
        let home = fields.next()?.trim();
        if !home.is_empty() {
            return Some(std::path::PathBuf::from(home));
        }
    }
    None
}

// The uid is read from /proc/self/status, which is always present on Linux; no libc dependency is needed.
fn current_uid() -> u32 {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(first) = rest.split_whitespace().next() {
                    if let Ok(uid) = first.parse() {
                        return uid;
                    }
                }
            }
        }
    }
    u32::MAX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_is_derived_from_every_remote_form() {
        assert_eq!(
            repo_of_remote("https://git.example.com/owner/name.git\n"),
            Some("owner/name".to_owned())
        );
        assert_eq!(
            repo_of_remote("https://git.example.com/owner/name"),
            Some("owner/name".to_owned())
        );
        assert_eq!(
            repo_of_remote("ssh://git@git.example.com/owner/name.git"),
            Some("owner/name".to_owned())
        );
        assert_eq!(
            repo_of_remote("ssh://git@git.example.com:2222/owner/name.git"),
            Some("owner/name".to_owned())
        );
        assert_eq!(
            repo_of_remote("git@git.example.com:owner/name.git"),
            Some("owner/name".to_owned())
        );
        assert_eq!(
            repo_of_remote("git.example.com:owner/name"),
            Some("owner/name".to_owned())
        );
        assert_eq!(repo_of_remote(""), None);
        assert_eq!(repo_of_remote("https://git.example.com/name.git"), None);
        assert_eq!(repo_of_remote("justtext"), None);
    }

    #[test]
    fn home_comes_from_the_environment_when_it_is_set() {
        let get = |name: &str| (name == "HOME").then(|| "/nonexistent/home".to_owned());
        assert_eq!(
            home_dir(&get),
            Some(std::path::PathBuf::from("/nonexistent/home"))
        );
    }
}
