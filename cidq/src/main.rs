//! `cidq`: the landing queue. `cidq land <sha40>` and `cidq land-remote <sha40>`; see the README.
use cidq::land;
use std::process::ExitCode;

const USAGE: &str = "usage: cidq land <sha40> | cidq land-remote <sha40>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env = |name: &str| std::env::var(name).ok();
    let code = match args.first().map(String::as_str) {
        Some("land") if args.len() <= 2 => land::land(args.get(1).map(String::as_str), &env),
        Some("land-remote") if args.len() <= 2 => {
            land::land_remote(args.get(1).map(String::as_str), &env)
        }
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
