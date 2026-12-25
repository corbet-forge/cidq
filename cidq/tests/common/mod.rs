use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

/// A stub the tests will run. A child process writes it, so this process never holds it open for writing: a spawn of
/// another test thread would inherit that handle and the run of the stub would fail with "Text file busy".
pub fn exec_file(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success(), "{}", path.display());
}
