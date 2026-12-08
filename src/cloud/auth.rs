//! RFC 8693 token exchange with the Quome Cloud identity service: the agent signs a short-lived actor
//! token with its key and trades it, plus the VRC, for a plain bearer token.
use super::keys::AgentKey;
use super::state::Profile;
use crate::errors::QuomeError;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const VRC_TYPE: &str = "urn:quauth:params:oauth:token-type:vrc";
const JWT_TYPE: &str = "urn:ietf:params:oauth:token-type:jwt";
/// Refresh this long before the token expires.
const SKEW: Duration = Duration::from_secs(30);

pub struct TokenSource {
    http: reqwest::Client,
    issuer: String,
    resource: String,
    principal: String,
    kid: String,
    key: AgentKey,
    vrc: String,
    state: std::sync::Mutex<State>,
    /// Serializes exchanges so concurrent callers share one; never held while
    /// the cache is read on the fast path.
    exchange: Mutex<()>,
}

#[derive(Default)]
struct State {
    token_endpoint: Option<String>,
    cached: Option<(String, Instant)>,
}

/// Connect timeout for every Quome Cloud request.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Total timeout for ordinary requests.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

impl TokenSource {
    pub fn new(profile: &Profile, key: AgentKey, vrc: String) -> TokenSource {
        Self::with_timeout(profile, key, vrc, REQUEST_TIMEOUT)
    }

    pub(crate) fn with_timeout(
        profile: &Profile,
        key: AgentKey,
        vrc: String,
        timeout: Duration,
    ) -> TokenSource {
        TokenSource {
            http: reqwest::Client::builder()
                .https_only(!crate::url_policy::is_loopback_http(&profile.issuer))
                .connect_timeout(CONNECT_TIMEOUT)
                .timeout(timeout)
                .build()
                .unwrap_or_default(),
            issuer: profile.issuer.trim_end_matches('/').to_string(),
            resource: format!("{}/", profile.api_url.trim_end_matches('/')),
            principal: profile.agent_principal.clone(),
            kid: profile.kid.clone(),
            key,
            vrc,
            state: std::sync::Mutex::new(State::default()),
            exchange: Mutex::new(()),
        }
    }

    fn cached(&self) -> Option<String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match &st.cached {
            Some((tok, exp)) if Instant::now() < *exp => Some(tok.clone()),
            _ => None,
        }
    }

    /// Drop the cached token if it is still `token` (a newer one stays).
    pub fn invalidate(&self, token: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(&st.cached, Some((t, _)) if t == token) {
            st.cached = None;
        }
    }

    /// A valid access token, exchanging anew when the cached one is within 30 s of expiry.
    pub async fn access_token(&self) -> Result<String, QuomeError> {
        if let Some(t) = self.cached() {
            return Ok(t);
        }
        let _guard = self.exchange.lock().await;
        if let Some(t) = self.cached() {
            return Ok(t); // another caller exchanged while we waited
        }
        let known = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .token_endpoint
            .clone();
        let endpoint = match known {
            Some(e) => e,
            None => {
                let e = self.discover().await?;
                self.state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .token_endpoint = Some(e.clone());
                e
            }
        };
        let jwt = self.actor_token(&endpoint)?;
        let resp = self
            .http
            .post(&endpoint)
            .form(&[
                ("grant_type", GRANT_TYPE),
                ("subject_token", self.vrc.as_str()),
                ("subject_token_type", VRC_TYPE),
                ("actor_token", jwt.as_str()),
                ("actor_token_type", JWT_TYPE),
                ("resource", self.resource.as_str()),
            ])
            .send()
            .await?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        if !status.is_success() {
            return Err(map_exchange_error(status.as_u16(), &v));
        }
        let token = v["access_token"]
            .as_str()
            .ok_or(QuomeError::InvalidResponse)?
            .to_string();
        let expires_in = v["expires_in"].as_u64().unwrap_or(0);
        let ttl = Duration::from_secs(expires_in).saturating_sub(SKEW);
        self.state.lock().unwrap_or_else(|e| e.into_inner()).cached =
            Some((token.clone(), Instant::now() + ttl));
        Ok(token)
    }

    async fn discover(&self) -> Result<String, QuomeError> {
        let url = format!("{}/.well-known/openid-configuration", self.issuer);
        let resp = self.http.get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(QuomeError::ApiError(format!(
                "Quome Cloud sign-in discovery failed ({})",
                resp.status()
            )));
        }
        let v: serde_json::Value = resp.json().await?;
        v["token_endpoint"]
            .as_str()
            .map(str::to_string)
            .ok_or(QuomeError::InvalidResponse)
    }

    /// The signed actor-token JWT, audience = the token endpoint: EdDSA, or the hybrid
    /// algorithm under the hybrid key's kid when the agent was connected with one.
    fn actor_token(&self, audience: &str) -> Result<String, QuomeError> {
        let iat = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let claims = serde_json::json!({
            "iss": self.principal,
            "sub": self.principal,
            "aud": audience,
            "iat": iat,
            "exp": iat + 120,
            "jti": uuid::Uuid::new_v4().to_string(),
        });
        if let Some(h) = self.key.hybrid() {
            return super::hybrid::sign_jwt(h, &claims);
        }
        let header = serde_json::json!({"alg": "EdDSA", "typ": "JWT", "kid": self.kid});
        let signing_input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let sig = self.key.sign(signing_input.as_bytes());
        Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
    }
}

fn map_exchange_error(status: u16, v: &serde_json::Value) -> QuomeError {
    if status == 401 {
        match v["reason"].as_str() {
            Some("delegation_revoked") => return QuomeError::CloudDisconnected,
            Some("agent_not_connected") => return QuomeError::CloudNotYetConnected,
            _ => {}
        }
    }
    if status == 400 && v["error"].as_str() == Some("invalid_grant") {
        // revoked, expired, key mismatch, or a skewed local clock: the identity service does not say which
        return QuomeError::CloudInvalidGrant;
    }
    let err = v["error"].as_str().unwrap_or("unknown_error");
    QuomeError::ApiError(format!(
        "Quome Cloud rejected the token exchange ({status} {err})"
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(crate) fn profile(server: &str) -> Profile {
        Profile {
            edition: "cloud".into(),
            api_url: server.into(),
            console_url: server.into(),
            issuer: server.into(),
            agent_name: "a".into(),
            agent_principal: "agent:abc".into(),
            kid: "kid-1".into(),
            jkt: "j".into(),
            delegation_id: "d".into(),
            expires_at: "2030-01-01T00:00:00Z".into(),
            org_id: "11111111-1111-1111-1111-111111111111".into(),
            org_slug: "acme".into(),
            apps_domain: "apps.example".into(),
        }
    }

    fn sig_len(part: &str) -> usize {
        URL_SAFE_NO_PAD.decode(part).unwrap().len()
    }

    async fn mount_discovery(s: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"token_endpoint": format!("{}/oauth/token", s.uri())}),
            ))
            .mount(s)
            .await;
    }

    fn token_resp(expires_in: u64) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "AT", "token_type": "Bearer", "expires_in": expires_in,
            "scope": "x", "issued_token_type": "urn:ietf:params:oauth:token-type:access_token"
        }))
    }

    #[tokio::test]
    async fn exchange_form_and_actor_jwt() {
        let s = MockServer::start().await;
        mount_discovery(&s).await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(token_resp(3600))
            .expect(1)
            .mount(&s)
            .await;
        let key = AgentKey::generate();
        let x = key.x_b64();
        let ts = TokenSource::new(&profile(&s.uri()), key, "the-vrc".into());
        assert_eq!(ts.access_token().await.unwrap(), "AT");

        let reqs = s.received_requests().await.unwrap();
        let req = reqs
            .iter()
            .find(|r| r.url.path() == "/oauth/token")
            .unwrap();
        let body = String::from_utf8(req.body.clone()).unwrap();
        let form: std::collections::HashMap<String, String> =
            reqwest::Url::parse(&format!("http://x/?{body}"))
                .unwrap()
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
        assert_eq!(form["grant_type"], GRANT_TYPE);
        assert_eq!(form["subject_token"], "the-vrc");
        assert_eq!(form["subject_token_type"], VRC_TYPE);
        assert_eq!(form["actor_token_type"], JWT_TYPE);
        assert_eq!(form["resource"], format!("{}/", s.uri()));
        assert_eq!(form.len(), 6);

        let jwt = &form["actor_token"];
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let dec = |p: &str| -> serde_json::Value {
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(p).unwrap()).unwrap()
        };
        assert_eq!(
            dec(parts[0]),
            serde_json::json!({"alg":"EdDSA","typ":"JWT","kid":"kid-1"})
        );
        // Byte for byte, as before the opt-in hybrid key existed.
        assert_eq!(
            parts[0],
            URL_SAFE_NO_PAD.encode(r#"{"alg":"EdDSA","typ":"JWT","kid":"kid-1"}"#)
        );
        assert_eq!(sig_len(parts[2]), 64);
        let c = dec(parts[1]);
        assert_eq!(c["iss"], "agent:abc");
        assert_eq!(c["sub"], "agent:abc");
        assert_eq!(c["aud"], format!("{}/oauth/token", s.uri()));
        let (iat, exp) = (c["iat"].as_u64().unwrap(), c["exp"].as_u64().unwrap());
        assert_eq!(exp - iat, 120);
        assert!(uuid::Uuid::parse_str(c["jti"].as_str().unwrap()).is_ok());
        let vk = VerifyingKey::from_bytes(&URL_SAFE_NO_PAD.decode(x).unwrap().try_into().unwrap())
            .unwrap();
        let sig = Signature::from_bytes(
            &URL_SAFE_NO_PAD
                .decode(parts[2])
                .unwrap()
                .try_into()
                .unwrap(),
        );
        vk.verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &sig)
            .unwrap();
    }

    /// With a hybrid key the actor token names the hybrid algorithm and the key's kid, carries
    /// the same claims, and its signature is both halves over the signing input.
    #[tokio::test]
    async fn a_hybrid_key_signs_the_actor_token_with_the_hybrid_algorithm() {
        let s = MockServer::start().await;
        mount_discovery(&s).await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(token_resp(3600))
            .expect(1)
            .mount(&s)
            .await;
        let key = AgentKey::generate_hybrid().unwrap();
        let kid = key.hybrid().unwrap().kid();
        let public = key.hybrid().unwrap().public_key().to_vec();
        let ts = TokenSource::new(&profile(&s.uri()), key, "the-vrc".into());
        assert_eq!(ts.access_token().await.unwrap(), "AT");
        let reqs = s.received_requests().await.unwrap();
        let req = reqs
            .iter()
            .find(|r| r.url.path() == "/oauth/token")
            .unwrap();
        let body = String::from_utf8(req.body.clone()).unwrap();
        let form: std::collections::HashMap<String, String> =
            reqwest::Url::parse(&format!("http://x/?{body}"))
                .unwrap()
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
        assert_eq!(form.len(), 6);
        assert_eq!(form["subject_token"], "the-vrc");
        let jwt = &form["actor_token"];
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(
            String::from_utf8(URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap(),
            format!(r#"{{"alg":"QC1-Ed25519-MLDSA65","typ":"JWT","kid":"{kid}"}}"#)
        );
        let c: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(c["iss"], "agent:abc");
        assert_eq!(c["sub"], "agent:abc");
        assert_eq!(c["aud"], format!("{}/oauth/token", s.uri()));
        assert_eq!(c["exp"].as_u64().unwrap() - c["iat"].as_u64().unwrap(), 120);
        assert!(uuid::Uuid::parse_str(c["jti"].as_str().unwrap()).is_ok());
        let sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig.len(), crate::cloud::hybrid::SIGNATURE_LEN);
        let input = format!("{}.{}", parts[0], parts[1]);
        assert!(crate::cloud::hybrid::tests::verify(
            &public,
            input.as_bytes(),
            &sig
        ));
        assert!(
            jwt.len() < 8192,
            "under the exchange's limit: {}",
            jwt.len()
        );
    }

    #[tokio::test]
    async fn token_cached_until_30s_before_expiry() {
        let s = MockServer::start().await;
        mount_discovery(&s).await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(token_resp(3600))
            .expect(1)
            .mount(&s)
            .await;
        let ts = TokenSource::new(&profile(&s.uri()), AgentKey::generate(), "v".into());
        ts.access_token().await.unwrap();
        ts.access_token().await.unwrap();
    }

    #[tokio::test]
    async fn token_inside_skew_window_is_refetched() {
        let s = MockServer::start().await;
        mount_discovery(&s).await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(token_resp(20))
            .expect(2)
            .mount(&s)
            .await;
        let ts = TokenSource::new(&profile(&s.uri()), AgentKey::generate(), "v".into());
        ts.access_token().await.unwrap();
        ts.access_token().await.unwrap();
    }

    #[tokio::test]
    async fn invalid_grant_is_disconnected() {
        let s = MockServer::start().await;
        mount_discovery(&s).await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_json(serde_json::json!({"error":"invalid_grant"})),
            )
            .mount(&s)
            .await;
        let ts = TokenSource::new(&profile(&s.uri()), AgentKey::generate(), "v".into());
        let e = ts.access_token().await.unwrap_err();
        assert!(matches!(e, QuomeError::CloudInvalidGrant), "{e}");
        assert!(e.to_string().contains("expired or was revoked"), "{e}");
        assert!(
            e.to_string()
                .contains("check this computer's clock is correct"),
            "{e}"
        );
    }

    fn form_of(r: &wiremock::Request) -> std::collections::HashMap<String, String> {
        let body = String::from_utf8(r.body.clone()).unwrap();
        reqwest::Url::parse(&format!("http://x/?{body}"))
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    fn jti_of(jwt: &str) -> String {
        let c: serde_json::Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(jwt.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        c["jti"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn each_exchange_has_a_fresh_jti() {
        let s = MockServer::start().await;
        mount_discovery(&s).await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(token_resp(20))
            .expect(2)
            .mount(&s)
            .await;
        let ts = TokenSource::new(&profile(&s.uri()), AgentKey::generate(), "v".into());
        ts.access_token().await.unwrap();
        ts.access_token().await.unwrap();
        let reqs = s.received_requests().await.unwrap();
        let jtis: Vec<String> = reqs
            .iter()
            .filter(|r| r.url.path() == "/oauth/token")
            .map(|r| jti_of(&form_of(r)["actor_token"]))
            .collect();
        assert_eq!(jtis.len(), 2);
        assert_ne!(jtis[0], jtis[1]);
    }

    #[tokio::test]
    async fn token_just_outside_skew_window_is_cached() {
        let s = MockServer::start().await;
        mount_discovery(&s).await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(token_resp(40))
            .expect(1)
            .mount(&s)
            .await;
        let ts = TokenSource::new(&profile(&s.uri()), AgentKey::generate(), "v".into());
        ts.access_token().await.unwrap();
        ts.access_token().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_callers_share_one_exchange() {
        let s = MockServer::start().await;
        mount_discovery(&s).await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(token_resp(3600).set_delay(Duration::from_millis(200)))
            .expect(1)
            .mount(&s)
            .await;
        let ts = TokenSource::new(&profile(&s.uri()), AgentKey::generate(), "v".into());
        let (a, b, c) = tokio::join!(ts.access_token(), ts.access_token(), ts.access_token());
        assert_eq!(
            (a.unwrap(), b.unwrap(), c.unwrap()),
            ("AT".into(), "AT".into(), "AT".into())
        );
    }

    #[tokio::test]
    async fn invalidate_forces_a_new_exchange() {
        let s = MockServer::start().await;
        mount_discovery(&s).await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(token_resp(3600))
            .expect(2)
            .mount(&s)
            .await;
        let ts = TokenSource::new(&profile(&s.uri()), AgentKey::generate(), "v".into());
        let t = ts.access_token().await.unwrap();
        ts.invalidate("some-other-token");
        ts.access_token().await.unwrap(); // still cached
        ts.invalidate(&t);
        ts.access_token().await.unwrap();
    }

    #[tokio::test]
    async fn exchange_401_reasons_map() {
        for (reason, want_disconnected) in
            [("delegation_revoked", true), ("agent_not_connected", false)]
        {
            let s = MockServer::start().await;
            mount_discovery(&s).await;
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(
                    ResponseTemplate::new(401).set_body_json(
                        serde_json::json!({"detail":"unauthorized","reason":reason}),
                    ),
                )
                .mount(&s)
                .await;
            let ts = TokenSource::new(&profile(&s.uri()), AgentKey::generate(), "v".into());
            let e = ts.access_token().await.unwrap_err();
            if want_disconnected {
                assert!(matches!(e, QuomeError::CloudDisconnected), "{e}");
            } else {
                assert!(matches!(e, QuomeError::CloudNotYetConnected), "{e}");
            }
        }
    }

    #[tokio::test]
    async fn slow_server_times_out() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
            .mount(&s)
            .await;
        let ts = TokenSource::with_timeout(
            &profile(&s.uri()),
            AgentKey::generate(),
            "v".into(),
            Duration::from_millis(200),
        );
        let started = Instant::now();
        let e = ts.access_token().await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(
            matches!(e, QuomeError::Http(ref h) if h.is_timeout()),
            "{e}"
        );
    }
}
