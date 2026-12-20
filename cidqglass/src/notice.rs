//! The text of every line `queue-break-glass` says, in one place. A consumer's hook reads the pid in
//! `QUEUE_BREAK_GLASS`, not these words, but the open and closed lines are part of the manual path's record.

/// The program's name, as it prefixes its lines.
pub const NAME: &str = "queue-break-glass";

pub fn usage() -> String {
    format!(
        "usage: {NAME} [--forge URL] [--repo OWNER/NAME] [--user NAME] [--token-sops FILE] [--log FILE] [--config FILE] -- COMMAND..."
    )
}

pub fn no_command() -> String {
    format!("{NAME}: no command")
}

pub fn open(user: &str, repo: &str) -> String {
    format!("{NAME}: main is open for {user} on {repo}")
}

pub fn closed() -> String {
    format!("{NAME}: closed")
}

/// A closing request that failed: main is still open. `before` is the previous whitelist as JSON.
pub fn still_open(user: &str, repo: &str, reason: &str, before: &str, command_code: i32) -> String {
    format!(
        "{NAME}: main is STILL OPEN for {user} on {repo}: the closing request failed ({reason}); \
         set push_whitelist_usernames back to {before}; the command ended with {command_code}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_are_prefixed_with_the_programs_name() {
        assert_eq!(no_command(), "queue-break-glass: no command");
        assert_eq!(
            open("bob", "O/N"),
            "queue-break-glass: main is open for bob on O/N"
        );
        assert_eq!(closed(), "queue-break-glass: closed");
        assert!(usage().starts_with("usage: queue-break-glass "));
    }

    #[test]
    fn the_still_open_line_names_the_state_the_fix_and_the_commands_code() {
        let line = still_open("bob", "O/N", "curl: (22) HTTP 500", "[\"ann\"]", 7);
        assert!(line.contains("main is STILL OPEN for bob on O/N"), "{line}");
        assert!(
            line.contains("push_whitelist_usernames back to [\"ann\"]"),
            "{line}"
        );
        assert!(line.contains("the command ended with 7"), "{line}");
    }
}
