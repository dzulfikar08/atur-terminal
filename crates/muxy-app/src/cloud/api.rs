//! The Atur Cloud calls the desktop makes. Every call blocks: run them on a
//! background executor, never on the UI thread.

use std::io::Read;
use std::time::Duration;

use muxy_ui::tr;
use reqwest::StatusCode;
use reqwest::blocking::Client;
use serde_json::{Value, json};

use super::account::Account;

const MAX_BODY: u64 = 2 * 1024 * 1024;

/// Why a call failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ApiError {
    /// The cloud no longer knows the session (it ends after a day idle).
    SignedOut,
    /// The cloud's own words, or what went wrong on the way.
    Failed(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignedOut => f.write_str("signed out"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

type Result<T> = std::result::Result<T, ApiError>;

fn failed(error: impl std::fmt::Display) -> ApiError {
    ApiError::Failed(error.to_string())
}

fn client(base: &str) -> Result<Client> {
    Client::builder()
        .user_agent(concat!("AturTerminal/", env!("CARGO_PKG_VERSION")))
        .https_only(!base.starts_with("http://"))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(failed)
}

/// What the cloud said was wrong: its `error` or `message`, else the status.
fn problem(status: StatusCode, body: &Value) -> String {
    // A refused field: `message` names it, `error` only says it was one.
    let keys = if body["error"] == "Invalid request" {
        ["message", "error"]
    } else {
        ["error", "message"]
    };
    for key in keys {
        if let Some(text) = body[key].as_str().filter(|text| !text.is_empty()) {
            return text.chars().take(300).collect();
        }
    }
    format!("The cloud answered {status}")
}

fn call(
    base: &str,
    token: Option<&str>,
    method: reqwest::Method,
    path: &str,
    body: Option<&Value>,
) -> Result<Value> {
    let mut request = client(base)?.request(method, format!("{base}{path}"));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_string());
    }
    let response = request
        .send()
        .map_err(|error| failed(error.without_url()))?;
    let status = response.status();
    let mut bytes = Vec::new();
    response
        .take(MAX_BODY)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    let parsed = serde_json::from_slice::<Value>(&bytes);
    if status == StatusCode::UNAUTHORIZED && token.is_some() {
        return Err(ApiError::SignedOut);
    }
    let value = match parsed {
        Ok(value) => value,
        // A success that isn't JSON (a proxy's page) is no answer, not an
        // empty list.
        Err(_) if status.is_success() && !bytes.is_empty() => {
            return Err(ApiError::Failed(
                tr!("Atur answered with something that isn't JSON").to_string(),
            ));
        }
        Err(_) => Value::Null,
    };
    if !status.is_success() {
        return Err(ApiError::Failed(problem(status, &value)));
    }
    Ok(value)
}

/// Swaps the one-time code of a browser sign-in for a session.
pub(crate) fn exchange(base: &str, code: &str, verifier: &str) -> Result<Account> {
    let reply = call(
        base,
        None,
        reqwest::Method::POST,
        "/auth/native/exchange",
        Some(&json!({ "code": code, "verifier": verifier })),
    )?;
    let token = reply["session_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| failed("The cloud sent no session"))?;
    Ok(Account {
        token: token.to_owned(),
        email: reply["user"]["email"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    })
}

/// The signed-in user's calls.
#[derive(Clone, Debug)]
pub(crate) struct Api {
    base: String,
    token: String,
}

impl Api {
    pub(crate) fn new(base: impl Into<String>, account: &Account) -> Self {
        Self {
            base: base.into(),
            token: account.token.clone(),
        }
    }

    fn call(&self, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<Value> {
        call(&self.base, Some(&self.token), method, path, body)
    }

    /// Ends this device's session; a failure leaves it to expire.
    pub(crate) fn sign_out(&self) -> Result<()> {
        self.call(reqwest::Method::POST, "/auth/sign-out", None)
            .map(drop)
    }

    pub(crate) fn automations(&self) -> Result<Value> {
        self.call(reqwest::Method::GET, "/api/me/automations", None)
    }

    pub(crate) fn runs(&self, id: &str) -> Result<Value> {
        self.call(
            reqwest::Method::GET,
            &format!("/api/me/automations/{}/runs?limit=20", segment(id)),
            None,
        )
    }

    pub(crate) fn machines(&self) -> Result<Value> {
        self.call(reqwest::Method::GET, "/api/me/machines", None)
    }

    /// Every connected machine's threads, agents and projects.
    pub(crate) fn threads(&self) -> Result<Value> {
        self.call(reqwest::Method::GET, "/api/threads", None)
    }

    pub(crate) fn automation(&self, id: &str) -> Result<Value> {
        self.call(
            reqwest::Method::GET,
            &format!("/api/me/automations/{}", segment(id)),
            None,
        )
    }

    pub(crate) fn create(&self, body: &Value) -> Result<Value> {
        self.call(reqwest::Method::POST, "/api/me/automations", Some(body))
    }

    pub(crate) fn update(&self, id: &str, body: &Value) -> Result<Value> {
        self.call(
            reqwest::Method::PATCH,
            &format!("/api/me/automations/{}", segment(id)),
            Some(body),
        )
    }

    pub(crate) fn delete(&self, id: &str) -> Result<()> {
        self.call(
            reqwest::Method::DELETE,
            &format!("/api/me/automations/{}", segment(id)),
            None,
        )
        .map(drop)
    }

    pub(crate) fn run(&self, id: &str) -> Result<Value> {
        self.call(
            reqwest::Method::POST,
            &format!("/api/me/automations/{}/run", segment(id)),
            None,
        )
    }

    pub(crate) fn rotate_secret(&self, id: &str) -> Result<Value> {
        self.call(
            reqwest::Method::POST,
            &format!("/api/me/automations/{}/rotate-secret", segment(id)),
            None,
        )
    }
}

/// An ID as one path segment, so one with a slash can't reach another route.
fn segment(id: &str) -> String {
    id.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    /// Serves `status` and `body` once, returning the address and what the
    /// client sent.
    fn serve(
        status: &'static str,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let base = format!("http://localhost:{}", listener.local_addr().unwrap().port());
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !seen.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = stream.read(&mut chunk).unwrap();
                if count == 0 {
                    break;
                }
                seen.extend_from_slice(&chunk[..count]);
            }
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            String::from_utf8_lossy(&seen).into_owned()
        });
        (base, thread)
    }

    fn api(base: &str) -> Api {
        Api::new(
            base,
            &Account {
                token: "tok".into(),
                email: String::new(),
            },
        )
    }

    #[test]
    fn calls_carry_the_bearer_token() {
        let (base, seen) = serve("200 OK", r#"{"automations":[]}"#);
        let reply = api(&base).automations().unwrap();
        assert_eq!(reply["automations"], json!([]));
        let request = seen.join().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get /api/me/automations "));
        assert!(request.contains("authorization: bearer tok"));
    }

    #[test]
    fn a_401_means_the_session_ended() {
        let (base, _) = serve("401 Unauthorized", r#"{"error":"Unauthorized"}"#);
        assert_eq!(api(&base).automations(), Err(ApiError::SignedOut));
    }

    #[test]
    fn the_clouds_own_words_are_shown_for_other_errors() {
        let (base, _) = serve("400 Bad Request", r#"{"error":"prompt is required"}"#);
        assert_eq!(
            api(&base).run("a"),
            Err(ApiError::Failed("prompt is required".into()))
        );
        let (base, _) = serve("500 Internal Server Error", "<html>");
        assert!(matches!(api(&base).run("a"), Err(ApiError::Failed(text)) if text.contains("500")));
    }

    #[test]
    fn a_failed_exchange_is_not_a_signed_out_session() {
        let (base, _) = serve("400 Bad Request", r#"{"error":"invalid_code"}"#);
        assert_eq!(
            exchange(&base, "c", "v"),
            Err(ApiError::Failed("invalid_code".into()))
        );
        let (base, seen) = serve(
            "200 OK",
            r#"{"session_token":"abc","user":{"id":"1","email":"me@x.org","username":"me"}}"#,
        );
        let account = exchange(&base, "c", "v").unwrap();
        assert_eq!(
            (account.token.as_str(), account.email.as_str()),
            ("abc", "me@x.org")
        );
        let request = seen.join().unwrap();
        assert!(request.starts_with("POST /auth/native/exchange "));
        assert!(!request.to_ascii_lowercase().contains("authorization"));
    }

    #[test]
    fn an_id_cannot_leave_its_path_segment() {
        assert_eq!(segment("a1-b_2"), "a1-b_2");
        assert_eq!(segment("../x/y"), "%2E%2E%2Fx%2Fy");
    }
}
