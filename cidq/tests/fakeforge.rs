#[path = "../src/bin/fakeforge.rs"]
mod fakeforge;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_fakeforge_program_writes_its_port_and_serves() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("child_script"), r#"{"token":"t"}"#).unwrap();
    let mut child = Kill(
        Command::new(std::env::current_exe().unwrap())
            .args(["child_script", "child_log", "child_port"])
            .current_dir(dir.path())
            .env("FAKEFORGE_MAIN_CHILD", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let port_file = dir.path().join("child_port");
    let deadline = Instant::now() + Duration::from_secs(10);
    let port: u16 = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            panic!("the fakeforge program ended before writing its port: {status}");
        }
        if let Ok(text) = std::fs::read_to_string(&port_file) {
            if let Ok(port) = text.trim().parse() {
                break port;
            }
        }
        assert!(
            Instant::now() < deadline,
            "the fakeforge program wrote no port"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let target = "/api/v1/repos/o/r/actions/runs?head_sha=abc";
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET {target} HTTP/1.1\r\nHost: forge\r\nAuthorization: token t\r\n\r\n"
    )
    .unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
    let logged = std::fs::read_to_string(dir.path().join("child_log")).unwrap();
    // the log line carries an epoch-ms stamp prefix (additive, for the break-glass proof)
    let unstamped = logged
        .lines()
        .map(|l| l.split_once(' ').map(|(_, r)| r).unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(format!("{unstamped}\n"), format!("GET {target}\ttoken t\n"));
}
