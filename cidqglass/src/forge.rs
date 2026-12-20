//! The forge, through a trait: read the rule, write the whitelist, read the login. The real client is `ureq`
//! with rustls; the tests drive a stub.
use serde_json::{json, Value};
use std::time::Duration;

/// The default forge address.
pub const DEFAULT_FORGE: &str = "https://forge.corbet.ch";

/// One exchange with the forge failed: the curl-flavoured code and line the shell script printed, so a failure
/// reads the same as it did.
#[derive(Debug, Clone)]
pub struct ForgeError {
    pub code: i32,
    pub line: String,
}

impl ForgeError {
    pub fn http(status: u16) -> Self {
        Self {
            code: 22,
            line: format!("curl: (22) The requested URL returned error: {status}"),
        }
    }
    pub fn unreadable(detail: &str) -> Self {
        Self {
            code: 5,
            line: format!("jq: parse error: {detail}"),
        }
    }
    pub fn transport(code: i32, line: String) -> Self {
        Self { code, line }
    }
}

/// The three calls `queue-break-glass` makes.
pub trait Forge {
    /// `GET /api/v1/repos/<repo>/branch_protections/main`.
    fn get_rule(&self, repo: &str) -> Result<Value, ForgeError>;
    /// `PATCH` the whitelist of the rule.
    fn patch_whitelist(&self, repo: &str, list: &Value) -> Result<(), ForgeError>;
    /// `GET /api/v1/user`: the token's own login.
    fn user_login(&self) -> Result<String, ForgeError>;
}

/// The HTTP client of the real forge: `ureq` 3 with rustls, 60 s an exchange, no redirect followed (a redirect
/// answers writes with a 302 instead of applying them).
pub struct UreqForge {
    agent: ureq::Agent,
    forge: String,
    token: String,
}

impl UreqForge {
    pub fn new(forge: &str, token: &str) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(60)))
            .user_agent(concat!("queue-break-glass/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Self {
            agent,
            forge: forge.trim_end_matches('/').to_owned(),
            token: token.to_owned(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v1{path}", self.forge)
    }

    fn send(
        &self,
        method: &str,
        url: &str,
        body: Option<&[u8]>,
    ) -> Result<(u16, Vec<u8>), ForgeError> {
        let answer = match (method, body) {
            ("PATCH", Some(bytes)) => self
                .agent
                .patch(url)
                .header("Authorization", format!("token {}", self.token))
                .header("Content-Type", "application/json")
                .send(bytes),
            ("PATCH", None) => self
                .agent
                .patch(url)
                .header("Authorization", format!("token {}", self.token))
                .header("Content-Type", "application/json")
                .send(vec![] as Vec<u8>),
            _ => self
                .agent
                .get(url)
                .header("Authorization", format!("token {}", self.token))
                .header("Content-Type", "application/json")
                .call(),
        };
        let answer = answer.map_err(ureq_error)?;
        let status = answer.status().as_u16();
        let mut body = answer.into_body();
        let bytes = body.read_to_vec().map_err(ureq_error)?;
        Ok((status, bytes))
    }
}

impl Forge for UreqForge {
    fn get_rule(&self, repo: &str) -> Result<Value, ForgeError> {
        let url = self.url(&format!("/repos/{repo}/branch_protections/main"));
        let (status, body) = self.send("GET", &url, None)?;
        if status != 200 {
            return Err(ForgeError::http(status));
        }
        serde_json::from_slice(&body).map_err(|e| ForgeError::unreadable(&e.to_string()))
    }

    fn patch_whitelist(&self, repo: &str, list: &Value) -> Result<(), ForgeError> {
        let url = self.url(&format!("/repos/{repo}/branch_protections/main"));
        let text = serde_json::to_string_pretty(&json!({"push_whitelist_usernames": list}))
            .unwrap_or_else(|_| "{}".to_owned());
        let (status, _) = self.send("PATCH", &url, Some(text.as_bytes()))?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(ForgeError::http(status))
        }
    }

    fn user_login(&self) -> Result<String, ForgeError> {
        let url = self.url("/user");
        let (status, body) = self.send("GET", &url, None)?;
        if status != 200 {
            return Err(ForgeError::http(status));
        }
        let value: Value =
            serde_json::from_slice(&body).map_err(|e| ForgeError::unreadable(&e.to_string()))?;
        match value.get("login").and_then(Value::as_str) {
            Some(login) if !login.is_empty() => Ok(login.to_owned()),
            _ => Err(ForgeError::unreadable("no login in the answer")),
        }
    }
}

/// A transport failure as curl's line and code: 7 when the connection cannot be made, 28 on a timeout, 22 for
/// any other failure.
fn ureq_error(error: ureq::Error) -> ForgeError {
    use ureq::Error;
    match error {
        Error::Timeout(_) => ForgeError::transport(28, "curl: (28) Operation timed out".to_owned()),
        Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
            ForgeError::transport(7, format!("curl: (7) Failed to connect: {io}"))
        }
        Error::HostNotFound => {
            ForgeError::transport(22, "curl: (22) Could not resolve host".to_owned())
        }
        other => ForgeError::transport(22, format!("curl: (22) {other}")),
    }
}
