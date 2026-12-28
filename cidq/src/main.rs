//! `cidq`: the landing queue. `cidq land <sha40>`, `cidq land-remote <sha40>`, `cidq waiting` and
//! `cidq regen [--config <path>] [--list | --check]`; `cidq dependents …`; `cidq adopt`; see the README.
use cidq::land;
use std::process::ExitCode;

const USAGE: &str = "usage: cidq land <sha40> | cidq land-remote <sha40> | cidq run | cidq waiting | cidq regen [--config <path>] [--list | --check] | cidq qbatch <round> [--dry-classify | --settle] | cidq qbatch --retry <name>… | cidq dependents plan|test <repositories.json> <store> <owner/name>[=<git dir>@<revision>]... | cidq dependents test --commits <file.toml> <store> | cidq adopt [--dry-run]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env = |name: &str| std::env::var(name).ok();
    let code = match args.first().map(String::as_str) {
        Some("land") if args.len() <= 2 => land::land(args.get(1).map(String::as_str), &env),
        Some("land-remote") if args.len() <= 2 => {
            land::land_remote(args.get(1).map(String::as_str), &env)
        }
        Some("run") if args.len() == 1 => cidq::run::run(&env),
        Some("waiting") if args.len() == 1 => {
            let mut stdout = std::io::stdout().lock();
            let mut stderr = std::io::stderr().lock();
            cidqt::waiting::run(&env, &mut stdout, &mut stderr)
        }
        Some("dependents") => {
            let mut stdout = std::io::stdout().lock();
            let mut stderr = std::io::stderr().lock();
            cidqt::dependents::run(&args[1..], &env, &mut stdout, &mut stderr)
        }
        Some("regen") => {
            let mut stdout = std::io::stdout().lock();
            let mut stderr = std::io::stderr().lock();
            cidqt::regen::run(&args[1..], &env, &mut stdout, &mut stderr)
        }
        Some("qbatch") if args.len() == 2 && !args[1].starts_with("--") => {
            cidq::qbatch::run(&env, &args[1], false, &cidq::qbatch::utc_now_label())
        }
        Some("qbatch") if args.len() == 3 && args[2] == "--dry-classify" => {
            cidq::qbatch::run(&env, &args[1], true, &cidq::qbatch::utc_now_label())
        }
        Some("qbatch") if args.len() == 3 && args[2] == "--settle" => {
            cidq::qbatch::settle(&env, &args[1])
        }
        Some("qbatch") if args.len() >= 2 && args[1] == "--retry" => {
            cidq::qbatch::retry(&env, &args[2..])
        }
        Some("adopt") if args.len() == 1 => cidq::adopt::run(&env, false),
        Some("adopt") if args.len() == 2 && args[1] == "--dry-run" => cidq::adopt::run(&env, true),
        Some("--version" | "-V") => {
            println!("cidq {}", env!("CARGO_PKG_VERSION"));
            0
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            0
        }
        _ => {
            eprintln!("{USAGE}");
            2
        }
    };
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}
