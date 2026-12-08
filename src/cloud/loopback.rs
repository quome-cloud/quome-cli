//! The loopback listener `quome connect` opens for the console's connect page.
//! Contract (the console's connect page): `OPTIONS /callback` preflight, then one
//! `POST /callback` with the matching `state`, answered with a `state` echo.
//! The body is the delegation (`Callback`), or a refusal: `{"state", "refused": "<code>"}`
//! from the console when it will not make this link (see `refusal_message`).
//! Requests may come from the issuer's or the console's origin; the CORS
//! allow-origin names whichever allowed origin the request's `Origin` header
//! names, and the first allowed origin (the issuer's) otherwise.
use crate::errors::QuomeError;
use serde::Deserialize;
use std::io::Read;
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

/// Largest accepted request body.
pub const MAX_BODY: usize = 64 * 1024;
/// Longest refusal text kept, in characters.
const MAX_REASON: usize = 200;
/// How long `connect` waits for the browser.
pub const TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Callback {
    pub state: String,
    pub vrc: String,
    pub delegation_id: String,
    pub agent_principal: String,
    /// RFC 3339. The connect page sends unix seconds; a string is kept as given.
    #[serde(deserialize_with = "expiry_rfc3339")]
    pub expires_at: String,
    /// Only for a link that carried a hybrid key (`hx`): the kid the sign-in service
    /// registered it under.
    #[serde(default)]
    pub hybrid_kid: Option<String>,
}

fn expiry_rfc3339<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Expiry {
        Unix(i64),
        Text(String),
    }
    match Expiry::deserialize(d)? {
        Expiry::Text(s) => Ok(s),
        Expiry::Unix(n) => chrono::DateTime::from_timestamp(n, 0)
            .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .ok_or_else(|| serde::de::Error::custom("expires_at out of range")),
    }
}

/// Longest a single request may take to arrive in full.
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(5);

/// What ended a wait other than a delegation.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ended {
    /// The approval page refused (`error`): its cleaned reason.
    Page(String),
    /// The console refused the link (`refused`): the code when it is a plain one.
    Console(Option<String>),
}

/// A refusal code fit to print: `^[a-z_]{1,32}$`.
fn plain_code(v: &serde_json::Value) -> Option<String> {
    let c = v.as_str()?;
    let ok = (1..=32).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    ok.then(|| c.to_string())
}

/// The plain message for a console refusal `code` (`None`: not a plain code).
/// `org` is the organization slug the command named, when it named one. Nothing
/// else the page sent is ever printed.
pub fn refusal_message(code: Option<&str>, org: Option<&str>) -> String {
    let named = |o: &str| format!("organization \"{o}\"");
    let this_org = org.map_or("this organization".to_string(), named);
    let turned_on = "Quome turns it on per organization; ask your Quome contact.";
    match code {
        Some("models_off") => {
            format!("The console refused: Models is not on for {this_org}. {turned_on}")
        }
        Some("machines_off") => format!(
            "The console refused: serving models from machines is not on for {this_org}. {turned_on}"
        ),
        Some("computers_off") => format!(
            "The console refused: linking computers is not on for {this_org}. {turned_on}"
        ),
        Some("not_admin") => format!(
            "The console refused: only an Owner or Admin of {} can approve this. \
             Ask one of them to run this command.",
            org.map_or("the organization".to_string(), named)
        ),
        Some("not_member") => format!(
            "The console refused: you are not a member of {}. \
             Ask an Owner or Admin there to invite you, or run the command again with \
             --org set to an organization you belong to.",
            org.map_or("the organization this link names".to_string(), named)
        ),
        Some(c) => format!("The console refused this link ({c})"),
        None => "The console refused this link".to_string(),
    }
}

pub struct Listener {
    server: Server,
    port: u16,
    request_deadline: Duration,
}

/// `scheme://host[:port]` of a URL, the value of the CORS allow-origin header.
pub fn origin_of(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => u.origin().ascii_serialization(),
        Err(_) => url.trim_end_matches('/').to_string(),
    }
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

fn reply(req: Request, status: u16, origin: &str, body: Option<String>) {
    let mut resp = Response::from_string(body.unwrap_or_default()).with_status_code(status);
    resp.add_header(header("Access-Control-Allow-Origin", origin));
    resp.add_header(header("Content-Type", "application/json"));
    let _ = req.respond(resp);
}

impl Listener {
    /// Listen on 127.0.0.1 with an OS-assigned port.
    pub fn bind() -> Result<Listener, QuomeError> {
        let server = Server::http("127.0.0.1:0")
            .map_err(|e| QuomeError::CloudState(format!("cannot listen on loopback: {e}")))?;
        let port = server
            .server_addr()
            .to_ip()
            .map(|a| a.port())
            .ok_or_else(|| QuomeError::CloudState("cannot listen on loopback".into()))?;
        Ok(Listener {
            server,
            port,
            request_deadline: REQUEST_DEADLINE,
        })
    }

    pub fn with_request_deadline(mut self, d: Duration) -> Listener {
        self.request_deadline = d;
        self
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Serve until one good `POST /callback` arrives or `timeout` passes. Bad
    /// requests are refused and the wait goes on. Each request is handled on
    /// its own thread with a read deadline, so a stalled client cannot block
    /// the others or the overall timeout. Blocking.
    ///
    /// `origins` are the allowed CORS origins, the default first (the issuer's,
    /// then the console's). A console refusal ends the wait with
    /// `QuomeError::ConsoleRefused`.
    pub fn wait(
        &self,
        state: &str,
        origins: &[String],
        timeout: Duration,
    ) -> Result<Callback, QuomeError> {
        let deadline = Instant::now() + timeout;
        let (tx, rx) = std::sync::mpsc::channel::<Result<Callback, Ended>>();
        loop {
            if let Ok(done) = rx.try_recv() {
                return done.map_err(|e| match e {
                    Ended::Page(m) => QuomeError::CloudState(format!(
                        "The approval page refused the request: {m}"
                    )),
                    Ended::Console(code) => QuomeError::ConsoleRefused(code),
                });
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(timed_out());
            }
            match self
                .server
                .recv_timeout(left.min(Duration::from_millis(50)))
            {
                Ok(Some(req)) => {
                    let (tx, state) = (tx.clone(), state.to_string());
                    let origin = allow_origin(&req, origins);
                    let limit = self.request_deadline;
                    std::thread::spawn(move || {
                        if let Some(done) = handle(req, &state, &origin, Instant::now() + limit) {
                            let _ = tx.send(done);
                        }
                    });
                }
                Ok(None) => {}
                Err(e) => return Err(QuomeError::CloudState(format!("loopback listener: {e}"))),
            }
        }
    }
}

/// What a wait that ran out says (a caller may recognize it to say more).
pub const TIMED_OUT: &str = "timed out after 5 minutes waiting for the browser";

fn timed_out() -> QuomeError {
    QuomeError::CloudState(TIMED_OUT.into())
}

/// Strip control characters and cut to `MAX_REASON` characters.
fn clean_reason(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(MAX_REASON)
        .collect::<String>()
        .trim()
        .to_string()
}

/// The text of a refusal: its description, else its error code.
fn refusal_reason(v: &serde_json::Value) -> String {
    let pick = |k: &str| v[k].as_str().map(clean_reason).filter(|s| !s.is_empty());
    pick("error_description")
        .or_else(|| pick("error"))
        .unwrap_or_else(|| "no reason given".into())
}

/// The allow-origin for `req`: its `Origin` when that is one of `origins`,
/// else the first of `origins`.
fn allow_origin(req: &Request, origins: &[String]) -> String {
    req.headers()
        .iter()
        .find(|h| h.field.equiv("Origin"))
        .map(|h| h.value.as_str())
        .and_then(|o| origins.iter().find(|a| a.as_str() == o))
        .or_else(|| origins.first())
        .cloned()
        .unwrap_or_default()
}

/// Answer one request; `Some` only for the accepted callback (`Ok`) or a
/// refusal carrying the expected state (`Err`).
fn handle(
    mut req: Request,
    state: &str,
    origin: &str,
    by: Instant,
) -> Option<Result<Callback, Ended>> {
    let path = req.url().split('?').next().unwrap_or("").to_string();
    if path != "/callback" {
        reply(req, 404, origin, None);
        return None;
    }
    match req.method() {
        Method::Options => {
            let mut resp = Response::empty(204);
            for (k, v) in [
                ("Access-Control-Allow-Origin", origin),
                ("Access-Control-Allow-Methods", "POST"),
                ("Access-Control-Allow-Headers", "content-type"),
                ("Access-Control-Allow-Private-Network", "true"),
            ] {
                resp.add_header(header(k, v));
            }
            let _ = req.respond(resp);
            None
        }
        Method::Post => {
            let is_json = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Content-Type"))
                .is_some_and(|h| {
                    h.value
                        .as_str()
                        .to_ascii_lowercase()
                        .starts_with("application/json")
                });
            if !is_json {
                reply(req, 415, origin, None);
                return None;
            }
            if req.body_length().is_some_and(|n| n > MAX_BODY) {
                reply(req, 413, origin, None);
                return None;
            }
            let mut body = Vec::new();
            let read = req
                .as_reader()
                .take(MAX_BODY as u64 + 1)
                .read_to_end(&mut body);
            if Instant::now() > by {
                return None; // too slow: drop the request unanswered
            }
            if read.is_err() {
                reply(req, 400, origin, None);
                return None;
            }
            if body.len() > MAX_BODY {
                reply(req, 413, origin, None);
                return None;
            }
            let v: serde_json::Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => {
                    reply(req, 400, origin, None);
                    return None;
                }
            };
            if let Some(code) = v.get("refused") {
                if v["state"].as_str() != Some(state) {
                    reply(req, 403, origin, None);
                    return None;
                }
                let code = plain_code(code);
                let echo = serde_json::json!({ "state": state }).to_string();
                reply(req, 200, origin, Some(echo));
                return Some(Err(Ended::Console(code)));
            }
            if v.get("error").is_some() {
                if v["state"].as_str() != Some(state) {
                    reply(req, 400, origin, None);
                    return None;
                }
                let echo = serde_json::json!({ "state": state }).to_string();
                reply(req, 200, origin, Some(echo));
                return Some(Err(Ended::Page(refusal_reason(&v))));
            }
            if v["state"].as_str() != Some(state) {
                reply(req, 403, origin, None);
                return None;
            }
            match serde_json::from_value::<Callback>(v) {
                Ok(cb) => {
                    let echo = serde_json::json!({ "state": state }).to_string();
                    reply(req, 200, origin, Some(echo));
                    Some(Ok(cb))
                }
                Err(_) => {
                    reply(req, 400, origin, None);
                    None
                }
            }
        }
        _ => {
            reply(req, 405, origin, None);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN: &str = "https://auth.example.com";
    const CONSOLE: &str = "https://console.example.com";

    fn origins() -> Vec<String> {
        vec![ORIGIN.to_string(), CONSOLE.to_string()]
    }

    fn start(timeout: Duration) -> (u16, std::thread::JoinHandle<Result<Callback, QuomeError>>) {
        let l = Listener::bind().unwrap();
        let port = l.port();
        let h = std::thread::spawn(move || l.wait("abc123", &origins(), timeout));
        (port, h)
    }

    fn refused(state: &str, code: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"state": state, "refused": code})
    }

    #[tokio::test]
    async fn preflight_from_the_console_echoes_the_console_origin() {
        let (port, h) = start(Duration::from_secs(10));
        let c = reqwest::Client::new();
        let r = c
            .request(reqwest::Method::OPTIONS, url(port))
            .header("Origin", CONSOLE)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 204);
        assert_eq!(r.headers()["access-control-allow-origin"], CONSOLE);
        // An origin outside the allowed set gets the issuer's, as before.
        let r = c
            .request(reqwest::Method::OPTIONS, url(port))
            .header("Origin", "https://elsewhere.example.com")
            .send()
            .await
            .unwrap();
        assert_eq!(r.headers()["access-control-allow-origin"], ORIGIN);
        let r = c
            .post(url(port))
            .header("Origin", ORIGIN)
            .json(&good())
            .send()
            .await
            .unwrap();
        assert_eq!(r.headers()["access-control-allow-origin"], ORIGIN);
        h.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_console_refusal_with_the_right_state_ends_the_wait() {
        let (port, h) = start(Duration::from_secs(10));
        let r = reqwest::Client::new()
            .post(url(port))
            .header("Origin", CONSOLE)
            .json(&refused("abc123", "models_off".into()))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["access-control-allow-origin"], CONSOLE);
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(v, serde_json::json!({"state":"abc123"}));
        match h.join().unwrap().unwrap_err() {
            QuomeError::ConsoleRefused(code) => assert_eq!(code.as_deref(), Some("models_off")),
            e => panic!("expected ConsoleRefused, got {e:?}"),
        }
    }

    #[tokio::test]
    async fn a_console_refusal_with_a_wrong_state_is_403_and_the_wait_goes_on() {
        let (port, h) = start(Duration::from_secs(10));
        let c = reqwest::Client::new();
        for body in [
            refused("nope", "models_off".into()),
            serde_json::json!({"refused": "models_off"}),
        ] {
            let r = c
                .post(url(port))
                .header("Origin", CONSOLE)
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 403);
        }
        assert!(!h.is_finished());
        c.post(url(port)).json(&good()).send().await.unwrap();
        assert_eq!(h.join().unwrap().unwrap().delegation_id, "d1");
    }

    #[tokio::test]
    async fn odd_refusal_codes_are_not_kept() {
        for (code, want) in [
            (serde_json::json!("brand_new_code"), Some("brand_new_code")),
            (serde_json::json!("Models_Off"), None),
            (serde_json::json!("x".repeat(33)), None),
            (serde_json::json!("\u{1b}[31mred"), None),
            (serde_json::json!(""), None),
            (serde_json::json!(7), None),
            (serde_json::json!({"text": "Click here"}), None),
        ] {
            let (port, h) = start(Duration::from_secs(10));
            let r = reqwest::Client::new()
                .post(url(port))
                .json(&refused("abc123", code.clone()))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 200, "{code}");
            match h.join().unwrap().unwrap_err() {
                QuomeError::ConsoleRefused(c) => assert_eq!(c.as_deref(), want, "{code}"),
                e => panic!("expected ConsoleRefused, got {e:?}"),
            }
        }
    }

    #[test]
    fn refusal_messages_are_plain_and_name_the_org() {
        let m = |c: &str| refusal_message(Some(c), None);
        assert_eq!(
            m("models_off"),
            "The console refused: Models is not on for this organization. \
             Quome turns it on per organization; ask your Quome contact."
        );
        assert_eq!(
            m("not_admin"),
            "The console refused: only an Owner or Admin of the organization can approve this. \
             Ask one of them to run this command."
        );
        assert!(m("machines_off").contains("serving models from machines is not on"));
        assert!(m("computers_off").contains("linking computers is not on"));
        assert!(m("not_member").contains("not a member of the organization this link names"));
        assert_eq!(m("brand_new"), "The console refused this link (brand_new)");
        assert_eq!(refusal_message(None, None), "The console refused this link");
        let acme = |c: &str| refusal_message(Some(c), Some("acme"));
        for c in [
            "models_off",
            "machines_off",
            "computers_off",
            "not_admin",
            "not_member",
        ] {
            assert!(acme(c).contains("organization \"acme\""), "{}", acme(c));
        }
    }

    fn url(port: u16) -> String {
        format!("http://127.0.0.1:{port}/callback")
    }

    fn good() -> serde_json::Value {
        serde_json::json!({"state":"abc123","vrc":"V","delegation_id":"d1",
            "agent_principal":"p1","expires_at":"2027-01-01T00:00:00Z"})
    }

    #[tokio::test]
    async fn options_returns_the_four_cors_headers() {
        let (port, h) = start(Duration::from_secs(10));
        let c = reqwest::Client::new();
        let r = c
            .request(reqwest::Method::OPTIONS, url(port))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 204);
        let hv = |n: &str| r.headers().get(n).unwrap().to_str().unwrap().to_string();
        assert_eq!(hv("access-control-allow-origin"), ORIGIN);
        assert_eq!(hv("access-control-allow-methods"), "POST");
        assert_eq!(hv("access-control-allow-headers"), "content-type");
        assert_eq!(hv("access-control-allow-private-network"), "true");
        // still waiting: finish with a good POST
        c.post(url(port)).json(&good()).send().await.unwrap();
        h.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn good_post_echoes_state_with_acao() {
        let (port, h) = start(Duration::from_secs(10));
        let r = reqwest::Client::new()
            .post(url(port))
            .json(&good())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["access-control-allow-origin"], ORIGIN);
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(v, serde_json::json!({"state":"abc123"}));
        let cb = h.join().unwrap().unwrap();
        assert_eq!(cb.delegation_id, "d1");
        assert_eq!(cb.vrc, "V");
    }

    // The identity service returns a delegation's `expires_at` as unix seconds,
    // and the connect page forwards it unchanged.
    #[tokio::test]
    async fn unix_seconds_expiry_is_accepted_as_rfc3339() {
        let (port, h) = start(Duration::from_secs(10));
        let mut body = good();
        body["expires_at"] = serde_json::json!(1798761600);
        let r = reqwest::Client::new()
            .post(url(port))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let cb = h.join().unwrap().unwrap();
        assert_eq!(cb.expires_at, "2027-01-01T00:00:00Z");
    }

    #[tokio::test]
    async fn bad_requests_are_refused_and_listening_continues() {
        let (port, h) = start(Duration::from_secs(10));
        let c = reqwest::Client::new();
        let mut wrong = good();
        wrong["state"] = "nope".into();
        assert_eq!(
            c.post(url(port))
                .json(&wrong)
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(c.get(url(port)).send().await.unwrap().status(), 405);
        assert_eq!(c.put(url(port)).send().await.unwrap().status(), 405);
        let other = format!("http://127.0.0.1:{port}/other");
        assert_eq!(
            c.post(other).json(&good()).send().await.unwrap().status(),
            404
        );
        let big = serde_json::json!({"state":"abc123","vrc":"x".repeat(70 * 1024)});
        assert_eq!(
            c.post(url(port)).json(&big).send().await.unwrap().status(),
            413
        );
        let r = c
            .post(url(port))
            .body("not json")
            .header("content-type", "application/json")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
        assert!(!h.is_finished());
        assert_eq!(
            c.post(url(port))
                .json(&good())
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        h.join().unwrap().unwrap();
    }

    fn refusal(state: &str, desc: &str) -> serde_json::Value {
        serde_json::json!({"state":state,"error":"access_denied","error_description":desc})
    }

    #[tokio::test]
    async fn a_refusal_with_the_right_state_ends_the_wait() {
        let (port, h) = start(Duration::from_secs(10));
        let r = reqwest::Client::new()
            .post(url(port))
            .json(&refusal("abc123", "Not allowed"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let e = h.join().unwrap().unwrap_err().to_string();
        assert!(
            e.contains("The approval page refused the request: Not allowed"),
            "{e}"
        );
    }

    #[tokio::test]
    async fn a_refusal_without_a_description_names_the_error() {
        let (port, h) = start(Duration::from_secs(10));
        let body = serde_json::json!({"state":"abc123","error":"invalid_scope"});
        reqwest::Client::new()
            .post(url(port))
            .json(&body)
            .send()
            .await
            .unwrap();
        let e = h.join().unwrap().unwrap_err().to_string();
        assert!(e.contains("refused the request: invalid_scope"), "{e}");
    }

    #[tokio::test]
    async fn a_refusal_with_a_wrong_or_missing_state_is_ignored() {
        let (port, h) = start(Duration::from_secs(10));
        let c = reqwest::Client::new();
        let r = c
            .post(url(port))
            .json(&refusal("nope", "x"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
        let body = serde_json::json!({"error":"access_denied"});
        assert_eq!(
            c.post(url(port)).json(&body).send().await.unwrap().status(),
            400
        );
        assert!(!h.is_finished());
        c.post(url(port)).json(&good()).send().await.unwrap();
        h.join().unwrap().unwrap();
    }

    #[test]
    fn a_long_or_control_character_reason_is_cleaned() {
        let v = refusal("s", &format!("a\u{1b}[31mb\n\r\tc{}", "z".repeat(500)));
        let r = refusal_reason(&v);
        assert!(r.starts_with("a[31mbc"), "{r}");
        assert!(!r.chars().any(|c| c.is_control()));
        assert_eq!(r.chars().count(), 200);
    }

    #[test]
    fn times_out_when_nobody_calls() {
        let (_port, h) = start(Duration::from_millis(200));
        assert!(h.join().unwrap().is_err());
    }

    #[test]
    fn origin_drops_path_and_keeps_port() {
        assert_eq!(
            origin_of("https://auth.quome.cloud/x"),
            "https://auth.quome.cloud"
        );
        assert_eq!(origin_of("http://127.0.0.1:8080"), "http://127.0.0.1:8080");
    }

    fn stalled(port: u16, declared: usize, sent: &str) -> std::net::TcpStream {
        use std::io::Write;
        let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        c.set_nodelay(true).unwrap();
        let head = format!(
            "POST /callback HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {declared}\r\n\r\n{sent}"
        );
        c.write_all(head.as_bytes()).unwrap();
        c.flush().unwrap();
        c
    }

    #[tokio::test]
    async fn a_stalled_request_does_not_wedge_the_listener() {
        let (port, h) = start(Duration::from_secs(10));
        // over 1024 bytes tiny_http leaves the body to us, so this is the wedging case
        let _stall = stalled(port, 5000, "{\"state\":");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let r = reqwest::Client::new()
            .post(url(port))
            .json(&good())
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(h.join().unwrap().unwrap().delegation_id, "d1");
    }

    #[tokio::test]
    async fn a_request_finishing_after_its_deadline_is_dropped() {
        use std::io::Write;
        let l = Listener::bind()
            .unwrap()
            .with_request_deadline(Duration::from_millis(300));
        let port = l.port();
        let h = std::thread::spawn(move || l.wait("abc123", &origins(), Duration::from_secs(10)));
        let late =
            serde_json::json!({"state":"abc123","vrc":"V".repeat(2000),"delegation_id":"late",
            "agent_principal":"p","expires_at":"e"})
            .to_string();
        let (a, b) = late.split_at(10);
        let mut s = stalled(port, late.len(), a);
        tokio::time::sleep(Duration::from_millis(700)).await;
        s.write_all(b.as_bytes()).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        if h.is_finished() {
            panic!("finished: {:?}", h.join().unwrap());
        }
        let r = reqwest::Client::new()
            .post(url(port))
            .json(&good())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(h.join().unwrap().unwrap().delegation_id, "d1");
    }
}
