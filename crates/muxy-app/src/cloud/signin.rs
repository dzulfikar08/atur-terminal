//! Signing in to Atur Cloud through the browser.
//!
//! The app makes a PKCE verifier and a random state, listens once on
//! `127.0.0.1` and opens `/desktop/sign-in` in the browser. After the user
//! approves, the browser is sent back to `http://127.0.0.1:<port>/callback`
//! with a one-time code, which [`super::api::exchange`] swaps for a session
//! token together with the verifier.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

/// How long the browser has to come back.
pub(crate) const TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_REQUEST_LINE: usize = 8 * 1024;
const MAX_CODE: usize = 512;
const MAX_STATE: usize = 128;
const POLL: Duration = Duration::from_millis(50);
const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// Connections read at once; more are closed unread, so idle ones from
/// another program can't hold the listener while the browser waits.
const MAX_READING: usize = 16;

/// Why a sign-in did not finish.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SignInError {
    /// The user said no in the browser.
    Denied,
    /// The browser never came back.
    TimedOut,
    /// The sign-in window was closed.
    Cancelled,
    Failed(String),
}

/// A PKCE pair: the secret the app keeps and the hash it gives the cloud.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Pkce {
    pub(crate) verifier: String,
    pub(crate) challenge: String,
}

impl std::fmt::Debug for Pkce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pkce")
            .field("challenge", &self.challenge)
            .finish_non_exhaustive()
    }
}

impl Pkce {
    /// The verifier is the 32 bytes as unpadded base64url; the challenge is
    /// the unpadded base64url of its SHA-256 (43 characters).
    pub(crate) fn from_bytes(bytes: [u8; 32]) -> Self {
        let verifier = URL_SAFE_NO_PAD.encode(bytes);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Self {
            verifier,
            challenge,
        }
    }

    pub(crate) fn generate() -> io::Result<Self> {
        random_bytes().map(Self::from_bytes)
    }
}

fn random_bytes<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0_u8; N];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// What the browser's request to the listener says.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Callback {
    Approved {
        code: String,
        state: String,
    },
    Denied {
        state: String,
    },
    /// Anything else, such as a favicon request or a POST.
    Other,
}

/// Reads a request line (`GET /callback?code=..&state=.. HTTP/1.1`). Only a
/// `GET` of `/callback` counts.
pub(crate) fn parse_callback(request_line: &str) -> Callback {
    let mut parts = request_line.split(' ');
    let (Some("GET"), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Callback::Other;
    };
    if !version.starts_with("HTTP/") || !target.starts_with('/') {
        return Callback::Other;
    }
    let Ok(url) = reqwest::Url::parse(&format!("http://127.0.0.1{target}")) else {
        return Callback::Other;
    };
    if url.path() != "/callback" {
        return Callback::Other;
    }
    let mut code = None;
    let mut state = None;
    let mut error = false;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "state" => state = Some(value.into_owned()),
            "error" => error = true,
            _ => {}
        }
    }
    let Some(state) = state.filter(|state| state.len() <= MAX_STATE) else {
        return Callback::Other;
    };
    if error {
        return Callback::Denied { state };
    }
    match code {
        Some(code) if !code.is_empty() && code.len() <= MAX_CODE => {
            Callback::Approved { code, state }
        }
        _ => Callback::Other,
    }
}

/// The page that sends the user to approve the sign-in.
pub(crate) fn authorize_url(base: &str, challenge: &str, port: u16, state: &str) -> String {
    format!("{base}/desktop/sign-in?challenge={challenge}&port={port}&state={state}")
}

/// A sign-in that has started: the listener the browser comes back to, and
/// the secrets that tie the answer to this app.
#[derive(Debug)]
pub(crate) struct SignIn {
    listener: TcpListener,
    pkce: Pkce,
    state: String,
    port: u16,
}

impl SignIn {
    /// Listens on a free port of `127.0.0.1`.
    pub(crate) fn start() -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        Ok(Self {
            listener,
            pkce: Pkce::generate()?,
            state: URL_SAFE_NO_PAD.encode(random_bytes::<16>()?),
            port,
        })
    }

    #[cfg(test)]
    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    /// The address to open in the browser.
    pub(crate) fn url(&self, base: &str) -> String {
        authorize_url(base, &self.pkce.challenge, self.port, &self.state)
    }

    pub(crate) fn verifier(&self) -> &str {
        &self.pkce.verifier
    }

    /// Waits for the browser, up to `timeout`, and returns the one-time code.
    /// Requests that aren't the callback, or carry another state, are
    /// answered and ignored: only the real answer ends the wait.
    pub(crate) fn wait_for_code(
        &self,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> Result<String, SignInError> {
        let deadline = Instant::now() + timeout;
        let (answers, outcome) = mpsc::channel();
        let reading = Arc::new(AtomicUsize::new(0));
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Err(SignInError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(SignInError::TimedOut);
            }
            if let Ok(result) = outcome.try_recv() {
                return result;
            }
            match self.listener.accept() {
                Ok((stream, _)) => self.read_apart(stream, &answers, &reading),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(POLL);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(SignInError::Failed(error.to_string())),
            }
        }
    }

    /// Reads a connection on its own thread, so a client that sends nothing
    /// only holds its thread for [`READ_TIMEOUT`].
    fn read_apart(
        &self,
        stream: TcpStream,
        answers: &mpsc::Sender<Result<String, SignInError>>,
        reading: &Arc<AtomicUsize>,
    ) {
        if reading.fetch_add(1, Ordering::SeqCst) >= MAX_READING {
            reading.fetch_sub(1, Ordering::SeqCst);
            return;
        }
        let (state, answers, done) = (self.state.clone(), answers.clone(), Arc::clone(reading));
        let spawned = std::thread::Builder::new()
            .name("sign-in callback".into())
            .spawn(move || {
                if let Some(result) = answer(stream, &state) {
                    let _ = answers.send(result);
                }
                done.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            reading.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// A short code the browser's consent page shows too, so the user can
    /// tell this sign-in from one someone else started.
    pub(crate) fn confirmation(&self) -> String {
        confirmation(&self.pkce.challenge)
    }
}

/// The first eight characters of the challenge as `XXXX-XXXX`, as the
/// consent page (apps/app DesktopSignInPage.tsx) shows them.
pub(crate) fn confirmation(challenge: &str) -> String {
    let head: String = challenge.chars().take(8).collect();
    let (first, second) = head.split_at(head.len().min(4));
    format!("{first}-{second}")
}

/// Answers one connection; the outcome when it was the callback.
fn answer(mut stream: TcpStream, expected: &str) -> Option<Result<String, SignInError>> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let _ = stream.set_write_timeout(Some(READ_TIMEOUT));
    let line = read_request_line(&mut stream)?;
    match parse_callback(&line) {
        Callback::Approved { code, state } if state == expected => {
            respond(&mut stream, 200, DONE_PAGE);
            Some(Ok(code))
        }
        Callback::Denied { state } if state == expected => {
            respond(&mut stream, 200, DENIED_PAGE);
            Some(Err(SignInError::Denied))
        }
        Callback::Approved { .. } | Callback::Denied { .. } => {
            respond(&mut stream, 400, MISMATCH_PAGE);
            None
        }
        Callback::Other => {
            respond(&mut stream, 404, NOT_FOUND_PAGE);
            None
        }
    }
}

/// The first line of the request, or none when the client sent no line.
fn read_request_line(stream: &mut TcpStream) -> Option<String> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 512];
    while bytes.len() < MAX_REQUEST_LINE && !bytes.contains(&b'\n') {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => bytes.extend_from_slice(&chunk[..count]),
        }
    }
    let end = bytes.iter().position(|byte| *byte == b'\n')?;
    let line = String::from_utf8(bytes[..end].to_vec()).ok()?;
    Some(line.trim_end_matches('\r').to_owned())
}

const DONE_PAGE: &str = "You can close this tab and go back to Atur Terminal.";
const DENIED_PAGE: &str = "Sign-in was cancelled. You can close this tab.";
const MISMATCH_PAGE: &str = "This sign-in was not started by this window. Close this tab.";
const NOT_FOUND_PAGE: &str = "Not found.";

fn respond(stream: &mut TcpStream, status: u16, message: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Not Found",
    };
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Atur</title></head>\
         <body style=\"font-family:system-ui,sans-serif;margin:3rem\"><p>{message}</p></body></html>"
    );
    let mut head = String::new();
    let _ = write!(
        head,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

/// A flag the sign-in window sets when it closes.
pub(crate) fn cancel_flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends `request` to the listener, returning the whole answer.
    fn send(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    }

    fn get(port: u16, target: &str) -> String {
        send(port, &format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n"))
    }

    #[test]
    fn pkce_has_the_shapes_the_cloud_checks() {
        let pair = Pkce::from_bytes([7; 32]);
        assert_eq!(pair.verifier.len(), 43);
        assert_eq!(pair.challenge.len(), 43);
        let url_safe = |text: &str| {
            text.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        assert!(url_safe(&pair.verifier) && url_safe(&pair.challenge));
        assert_eq!(
            pair.challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(pair.verifier.as_bytes()))
        );
        // RFC 7636 appendix B's example.
        let rfc = URL_SAFE_NO_PAD.encode(Sha256::digest(
            b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
        ));
        assert_eq!(rfc, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_ne!(Pkce::generate().unwrap(), Pkce::generate().unwrap());
        assert!(!format!("{pair:?}").contains(&pair.verifier));
    }

    #[test]
    fn the_confirmation_is_the_challenges_first_eight_characters() {
        assert_eq!(confirmation("AbCd_-12rest"), "AbCd-_-12");
        let pair = Pkce::generate().unwrap();
        let code = confirmation(&pair.challenge);
        assert_eq!(code.len(), 9);
        // The challenge is base64url, so it may hold dashes of its own.
        assert_eq!(&code[4..5], "-");
        assert_eq!(format!("{}{}", &code[..4], &code[5..]), pair.challenge[..8]);
    }

    #[test]
    fn the_sign_in_address_carries_challenge_port_and_state() {
        let sign_in = SignIn::start().unwrap();
        let url = sign_in.url("https://app.diatur.com");
        let parsed = reqwest::Url::parse(&url).unwrap();
        assert_eq!(parsed.path(), "/desktop/sign-in");
        let query: std::collections::HashMap<_, _> = parsed.query_pairs().collect();
        assert_eq!(query["challenge"].len(), 43);
        assert_eq!(query["port"], sign_in.port().to_string());
        assert!(sign_in.port() >= 1024);
        assert!(!query["state"].is_empty());
    }

    #[test]
    fn callbacks_are_read_from_the_request_line() {
        let ok = parse_callback;
        assert_eq!(
            ok("GET /callback?code=abc&state=xyz HTTP/1.1"),
            Callback::Approved {
                code: "abc".into(),
                state: "xyz".into()
            }
        );
        assert_eq!(
            ok("GET /callback?error=access_denied&state=xyz HTTP/1.1"),
            Callback::Denied {
                state: "xyz".into()
            }
        );
        for other in [
            "POST /callback?code=abc&state=xyz HTTP/1.1",
            "GET /favicon.ico HTTP/1.1",
            "GET /callback2?code=abc&state=xyz HTTP/1.1",
            "GET /callback?code=abc HTTP/1.1",
            "GET /callback?state=xyz HTTP/1.1",
            "GET /callback?code=&state=xyz HTTP/1.1",
            "GET http://evil/callback?code=a&state=b HTTP/1.1",
            "GET /callback?code=abc&state=xyz",
            "",
        ] {
            assert_eq!(ok(other), Callback::Other, "{other}");
        }
        let long = "x".repeat(MAX_CODE + 1);
        assert_eq!(
            ok(&format!("GET /callback?code={long}&state=s HTTP/1.1")),
            Callback::Other
        );
    }

    #[test]
    fn the_code_arrives_and_the_browser_is_told_to_close_the_tab() {
        let sign_in = Arc::new(SignIn::start().unwrap());
        let port = sign_in.port();
        let state = sign_in.state.clone();
        let waiting = Arc::clone(&sign_in);
        let thread = std::thread::spawn(move || {
            waiting.wait_for_code(Duration::from_secs(10), &AtomicBool::new(false))
        });
        let answer = get(port, &format!("/callback?code=one-time&state={state}"));
        assert!(answer.starts_with("HTTP/1.1 200"));
        assert!(answer.contains("You can close this tab"));
        assert_eq!(thread.join().unwrap(), Ok("one-time".to_owned()));
    }

    #[test]
    fn a_callback_with_another_state_is_refused_and_the_wait_goes_on() {
        let sign_in = Arc::new(SignIn::start().unwrap());
        let port = sign_in.port();
        let state = sign_in.state.clone();
        let waiting = Arc::clone(&sign_in);
        let thread = std::thread::spawn(move || {
            waiting.wait_for_code(Duration::from_secs(10), &AtomicBool::new(false))
        });
        let forged = get(port, "/callback?code=stolen&state=other");
        assert!(forged.starts_with("HTTP/1.1 400"));
        assert!(get(port, "/favicon.ico").starts_with("HTTP/1.1 404"));
        let forged_post = send(
            port,
            &format!("POST /callback?code=x&state={state} HTTP/1.1\r\n\r\n"),
        );
        assert!(forged_post.starts_with("HTTP/1.1 404"));
        let real = get(port, &format!("/callback?code=real&state={state}"));
        assert!(real.starts_with("HTTP/1.1 200"));
        assert_eq!(thread.join().unwrap(), Ok("real".to_owned()));
    }

    #[test]
    fn a_refusal_in_the_browser_ends_the_sign_in() {
        let sign_in = Arc::new(SignIn::start().unwrap());
        let port = sign_in.port();
        let state = sign_in.state.clone();
        let waiting = Arc::clone(&sign_in);
        let thread = std::thread::spawn(move || {
            waiting.wait_for_code(Duration::from_secs(10), &AtomicBool::new(false))
        });
        let answer = get(
            port,
            &format!("/callback?error=access_denied&state={state}"),
        );
        assert!(answer.starts_with("HTTP/1.1 200"));
        assert_eq!(thread.join().unwrap(), Err(SignInError::Denied));
    }

    #[test]
    fn nobody_answering_times_out_and_closing_the_window_cancels() {
        let sign_in = SignIn::start().unwrap();
        let started = Instant::now();
        assert_eq!(
            sign_in.wait_for_code(Duration::from_millis(150), &AtomicBool::new(false)),
            Err(SignInError::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(
            sign_in.wait_for_code(Duration::from_secs(60), &AtomicBool::new(true)),
            Err(SignInError::Cancelled)
        );
    }

    #[test]
    fn a_client_that_connects_and_says_nothing_does_not_end_the_wait() {
        let sign_in = Arc::new(SignIn::start().unwrap());
        let port = sign_in.port();
        let state = sign_in.state.clone();
        let waiting = Arc::clone(&sign_in);
        let thread = std::thread::spawn(move || {
            waiting.wait_for_code(Duration::from_secs(20), &AtomicBool::new(false))
        });
        let idle = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let real = get(port, &format!("/callback?code=late&state={state}"));
        assert!(real.starts_with("HTTP/1.1 200"));
        assert_eq!(thread.join().unwrap(), Ok("late".to_owned()));
        drop(idle);
    }
}
