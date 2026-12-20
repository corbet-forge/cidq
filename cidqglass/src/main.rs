//! `queue-break-glass`: the one manual path to main. `--version` prints `queue-break-glass <version>`.
use cidqglass::break_glass;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    for flag in ["--version", "-V"] {
        if args.first().map(String::as_str) == Some(flag) {
            println!("queue-break-glass {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::from(0);
        }
    }
    if matches!(
        args.first().map(String::as_str),
        Some("--help" | "-h" | "help")
    ) {
        println!("usage: queue-break-glass [--forge URL] [--repo OWNER/NAME] [--user NAME] [--token-sops FILE] [--log FILE] [--config FILE] -- COMMAND...");
        return ExitCode::from(0);
    }
    let get = |name: &str| std::env::var(name).ok();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let code = break_glass::main_run(&args, &get, &cwd, None);
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
