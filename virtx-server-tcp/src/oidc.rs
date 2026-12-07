//! The users a token issuer names: a request's token may be a token the config's `oidc` issuer
//! signed for its client, and the user is the claim the config picks. The issuer is an OpenID
//! Connect provider, or any whose keys are at a URL the config gives.
//!
//! The issuer's keys are found through its discovery document, or at the config's `jwks_uri`,
//! and kept; a token signed with a key not among them has them fetched again, at most once in
//! [`REFETCH_AFTER`], or in [`RETRY_AFTER`] after a fetch failed. A token with no `kid` is
//! checked against every key of its `alg`.
//!
//! The config's issuer is reached wherever it is. One a package names is reached where
//! [`PublicAddresses`] lets it alone, since a member says where it is.

use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::jwk::{JwkSet, KeyAlgorithm};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::{Mutex, RwLock};
use virtx_uvm::PublicAddresses;

use crate::access::Principal;

/// How long the keys last fetched stand before a key unknown has them fetched again.
const REFETCH_AFTER: Duration = Duration::from_secs(60);

/// How long after a failed fetch a key unknown has them fetched again: a provider briefly
/// down leaves every token refused no longer than this.
const RETRY_AFTER: Duration = Duration::from_secs(5);

/// The most of a discovery document or a key set read: an issuer a member names sends no more
/// for the server to keep.
const LONGEST_DOCUMENT: usize = 1 << 20;

/// The config's `oidc`.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The issuer, as its tokens' `iss` has it: its discovery document is under it.
    pub issuer: String,
    /// The client the tokens are for: their `aud`.
    pub client_id: String,
    /// Where the issuer's keys are, as a JWK set: in place of its discovery document, for an
    /// issuer that has none.
    #[serde(default)]
    pub jwks_uri: Option<String>,
    /// The claim that names the user. `email` is taken only with `email_verified` `true`.
    #[serde(default = "email")]
    pub username_claim: String,
}

fn email() -> String {
    "email".to_owned()
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: String,
}

/// The provider's keys last fetched.
struct Keys {
    set: JwkSet,
    /// When a key not among them may have them fetched again.
    due: Instant,
}

impl Keys {
    /// The keys a token of `kid` and `alg` may be signed with: the one of its `kid`, or with
    /// none, each of its `alg` or of no `alg`.
    fn of(&self, kid: Option<&str>, alg: Algorithm) -> Vec<DecodingKey> {
        let alg = KeyAlgorithm::from(alg);
        self.set
            .keys
            .iter()
            .filter(|jwk| match kid {
                Some(kid) => jwk.common.key_id.as_deref() == Some(kid),
                None => jwk.common.key_algorithm.is_none_or(|of| of == alg),
            })
            .filter_map(|jwk| DecodingKey::from_jwk(jwk).ok())
            .collect()
    }
}

/// The claims of `token`, if one of `keys` signed it and `validation` takes it: `Ok(None)` if
/// none of them signed it, `Err` if one did but it is refused.
fn verified(
    token: &str,
    keys: &[DecodingKey],
    validation: &Validation,
) -> Result<Option<Value>, ()> {
    for key in keys {
        match jsonwebtoken::decode::<Value>(token, key, validation) {
            Ok(data) => return Ok(Some(data.claims)),
            // The signature is checked before the claims: these say this key did not sign it.
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::InvalidSignature
                        | ErrorKind::InvalidAlgorithm
                        | ErrorKind::InvalidKeyFormat
                        | ErrorKind::InvalidEcdsaKey
                        | ErrorKind::InvalidEddsaKey
                        | ErrorKind::InvalidRsaKey(_)
                ) => {}
            Err(_) => return Err(()),
        }
    }
    Ok(None)
}

/// An issuer of JSON Web Tokens, and the keys it signs them with, fetched as a token needs
/// them: from its discovery document, or from where it is said they are.
pub struct Issuer {
    issuer: String,
    jwks_uri: Option<String>,
    /// Where it is reached, if not anywhere.
    reach: Option<PublicAddresses>,
    keys: RwLock<Keys>,
    /// Held while the keys are fetched, so one fetch runs at a time.
    fetching: Mutex<()>,
}

impl Issuer {
    /// `issuer`, its keys at `jwks_uri` where it is given, and otherwise where its discovery
    /// document says: reached where `reach` lets it, or anywhere for none.
    pub fn new(issuer: String, jwks_uri: Option<String>, reach: Option<PublicAddresses>) -> Issuer {
        Issuer {
            issuer,
            jwks_uri,
            reach,
            keys: RwLock::new(Keys {
                set: JwkSet { keys: Vec::new() },
                due: Instant::now(),
            }),
            fetching: Mutex::new(()),
        }
    }

    /// The claims of `token`, if this issuer signed it with a key pair for `audience`, and it
    /// is current.
    pub async fn claims(&self, token: &str, audience: &str) -> Option<Map<String, Value>> {
        let header = jsonwebtoken::decode_header(token).ok()?;
        // Signed with a key pair only: a shared secret is no issuer's signature.
        if matches!(
            header.alg,
            Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512
        ) {
            return None;
        }
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[audience]);
        // Each is checked only where the token has it, unless it is required.
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.validate_nbf = true;
        let (kid, alg) = (header.kid.as_deref(), header.alg);
        let known = self.keys.read().await.of(kid, alg);
        let claims = match verified(token, &known, &validation).ok()? {
            Some(claims) => claims,
            None => verified(token, &self.fetched(kid, alg).await, &validation).ok()??,
        };
        match claims {
            Value::Object(claims) => Some(claims),
            _ => None,
        }
    }

    /// The keys a token of `kid` and `alg` may be signed with, fetched again if they are due.
    async fn fetched(&self, kid: Option<&str>, alg: Algorithm) -> Vec<DecodingKey> {
        // Fetched outside `keys`, so tokens of keys known are checked meanwhile.
        let _fetching = self.fetching.lock().await;
        {
            let keys = self.keys.read().await;
            if Instant::now() < keys.due {
                return keys.of(kid, alg);
            }
        }
        let fetched = self.fetch().await;
        let mut keys = self.keys.write().await;
        match fetched {
            Ok(set) => {
                keys.set = set;
                keys.due = Instant::now() + REFETCH_AFTER;
            }
            Err(e) => {
                eprintln!("fetching the keys of {}: {e:#}", self.issuer);
                keys.due = Instant::now() + RETRY_AFTER;
            }
        }
        keys.of(kid, alg)
    }

    async fn fetch(&self) -> anyhow::Result<JwkSet> {
        if let Some(keys) = &self.jwks_uri {
            return self.get(keys).await.context("its keys");
        }
        let issuer = self.issuer.trim_end_matches('/');
        let url = format!("{issuer}/.well-known/openid-configuration");
        let discovery: Discovery = self.get(&url).await.context("its discovery document")?;
        if discovery.issuer != self.issuer {
            bail!("its discovery document is of {}", discovery.issuer);
        }
        self.get(&discovery.jwks_uri).await.context("its keys")
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, url: &str) -> anyhow::Result<T> {
        let url = Url::parse(url)?;
        let mut http = reqwest::Client::builder().timeout(Duration::from_secs(10));
        if let Some(reach) = &self.reach {
            let host = url.host_str().context("no host")?;
            let port = url.port_or_known_default().context("no port")?;
            let addresses = reach
                .resolve(host, port)
                .await
                .with_context(|| format!("{host}:{port}"))?;
            // Connected at the addresses checked alone: a proxy would resolve the host in their
            // place, and a redirect send it to one unchecked.
            http = http
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .resolve_to_addrs(host, &addresses);
        }
        let mut response = http.build()?.get(url).send().await?.error_for_status()?;
        if response
            .content_length()
            .is_some_and(|length| length > LONGEST_DOCUMENT as u64)
        {
            bail!("it is longer than {LONGEST_DOCUMENT} bytes");
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > LONGEST_DOCUMENT {
                bail!("it is longer than {LONGEST_DOCUMENT} bytes");
            }
            body.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice(&body)?)
    }
}

/// The users of the config's issuer: each token it signs for the config's client names one.
pub struct Oidc {
    config: Config,
    issuer: Issuer,
}

impl Oidc {
    pub fn new(config: Config) -> Oidc {
        let issuer = Issuer::new(config.issuer.clone(), config.jwks_uri.clone(), None);
        Oidc { config, issuer }
    }

    /// Who `token` is from, and what it carries, if the provider signed it for the client and
    /// it is current.
    pub async fn principal(&self, token: &str) -> Option<Principal> {
        let claims = self.issuer.claims(token, &self.config.client_id).await?;
        let claim = &self.config.username_claim;
        // An address the provider does not say it verified is whatever its holder typed.
        if claim == "email" && claims.get("email_verified") != Some(&Value::Bool(true)) {
            return None;
        }
        let user = claims.get(claim)?.as_str()?.to_owned();
        Some(Principal { user, claims })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::SystemTime;

    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::json;

    use super::*;

    /// A P-256 key, and its public half as a JWK's `x` and `y`.
    pub(crate) const KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgTFNNLGR4z9BOxmmG
kWTAwIsXQv7M5AnnFYbw7KqIAduhRANCAARm+2fsK24SWK8QJjqyNzhrBvlhw8UG
rABUOPQZw+SIzclThn/7Vcn7i0rAcmmlVj8sdMeJsFeMZ3CehtnTDGVK
-----END PRIVATE KEY-----
";
    pub(crate) const X: &str = "Zvtn7CtuElivECY6sjc4awb5YcPFBqwAVDj0GcPkiM0";
    pub(crate) const Y: &str = "yVOGf_tVyfuLSsByaaVWPyx0x4mwV4xncJ6G2dMMZUo";

    #[tokio::test]
    async fn an_issuer_with_no_discovery_document_is_taken_at_its_keys() {
        let keys = json!({"keys": [{
            "kty": "EC", "crv": "P-256", "kid": "k1", "alg": "ES256", "use": "sig", "x": X, "y": Y,
        }]});
        let served = axum::Router::new().route(
            "/keys",
            axum::routing::get(move || async move { keys.to_string() }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/keys", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, served).await });

        let issuer = "https://gateway.example";
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some("k1".into());
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        let claims =
            json!({"iss": issuer, "aud": "node", "exp": now.as_secs() + 600, "sub": "agent"});
        let key = EncodingKey::from_ec_pem(KEY.as_bytes()).unwrap();
        let token = jsonwebtoken::encode(&header, &claims, &key).unwrap();
        let oidc = Oidc::new(Config {
            issuer: issuer.into(),
            client_id: "node".into(),
            username_claim: "sub".into(),
            jwks_uri: Some(url),
        });
        let principal = oidc.principal(&token).await.unwrap();
        assert_eq!(principal.user, "agent");
        assert_eq!(principal.claims["aud"], "node");
        task.abort();
    }

    #[tokio::test]
    async fn a_token_of_another_issuer_or_keys_another_issuer_names_are_refused() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        let keys = json!({"keys": [{
            "kty": "EC", "crv": "P-256", "kid": "k1", "alg": "ES256", "use": "sig", "x": X, "y": Y,
        }]});
        // Two issuers here, both with the keys here: one whose discovery document names it, one
        // whose names another.
        let discovery = |issuer: String| {
            let document = json!({"issuer": issuer, "jwks_uri": format!("{at}/keys")});
            axum::routing::get(move || async move { document.to_string() })
        };
        let served = axum::Router::new()
            .route(
                "/keys",
                axum::routing::get(move || async move { keys.to_string() }),
            )
            .route(
                "/own/.well-known/openid-configuration",
                discovery(format!("{at}/own")),
            )
            .route(
                "/another/.well-known/openid-configuration",
                discovery("https://elsewhere.example".into()),
            );
        let task = tokio::spawn(async move { axum::serve(listener, served).await });

        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some("k1".into());
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        let key = EncodingKey::from_ec_pem(KEY.as_bytes()).unwrap();
        let signed = |issuer: &str| {
            let claims =
                json!({"iss": issuer, "aud": "node", "exp": now.as_secs() + 600, "sub": "agent"});
            jsonwebtoken::encode(&header, &claims, &key).unwrap()
        };
        let oidc = |issuer: String| {
            Oidc::new(Config {
                issuer,
                client_id: "node".into(),
                username_claim: "sub".into(),
                jwks_uri: None,
            })
        };

        let own = oidc(format!("{at}/own"));
        assert!(own.principal(&signed(&format!("{at}/own"))).await.is_some());
        assert!(
            own.principal(&signed(&format!("{at}/another")))
                .await
                .is_none()
        );
        // Its keys would check the token, but the document they are named in is another's.
        let another = oidc(format!("{at}/another"));
        assert!(
            another
                .principal(&signed(&format!("{at}/another")))
                .await
                .is_none()
        );
        task.abort();
    }

    /// A package's issuer, and where it says its keys are, is reached on the addresses the
    /// internet routes, and on this host only where it is named: an address named outright, by a
    /// name or by a discovery document. A redirect is not followed.
    #[tokio::test]
    async fn a_package_s_issuer_reaches_no_private_address_unnamed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let at = format!("http://127.0.0.1:{port}");
        // Where a redirect would send a fetch, on the loopback but not named.
        let elsewhere = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        elsewhere.set_nonblocking(true).unwrap();
        let moved = format!("http://{}/keys", elsewhere.local_addr().unwrap());
        let keys = json!({"keys": [{
            "kty": "EC", "crv": "P-256", "kid": "k1", "alg": "ES256", "use": "sig", "x": X, "y": Y,
        }]});
        let discovery =
            json!({"issuer": format!("{at}/inside"), "jwks_uri": "http://10.0.0.5:8080/keys"});
        let served = axum::Router::new()
            .route(
                "/keys",
                axum::routing::get(move || async move { keys.to_string() }),
            )
            .route(
                "/moved",
                axum::routing::get(
                    move || async move { axum::response::Redirect::temporary(&moved) },
                ),
            )
            .route(
                "/inside/.well-known/openid-configuration",
                axum::routing::get(move || async move { discovery.to_string() }),
            );
        let task = tokio::spawn(async move { axum::serve(listener, served).await });
        let unnamed = PublicAddresses::default();
        let named = PublicAddresses::new([format!("127.0.0.1:{port}")]).unwrap();
        let issuer = |issuer: &str, jwks: Option<String>, reach: &PublicAddresses| {
            Issuer::new(issuer.into(), jwks, Some(reach.clone()))
        };

        for jwks in [
            format!("{at}/keys"),
            format!("http://localhost:{port}/keys"),
        ] {
            let refused = issuer("https://idp.example", Some(jwks), &unnamed)
                .fetch()
                .await
                .unwrap_err();
            assert!(
                format!("{refused:#}").contains("not a public address"),
                "{refused:#}"
            );
        }
        let fetched = issuer("https://idp.example", Some(format!("{at}/keys")), &named)
            .fetch()
            .await
            .unwrap();
        assert_eq!(fetched.keys.len(), 1);
        let refused = issuer(&format!("{at}/inside"), None, &named)
            .fetch()
            .await
            .unwrap_err();
        assert!(
            format!("{refused:#}").contains("10.0.0.5:8080: it is not a public address"),
            "{refused:#}"
        );
        issuer("https://idp.example", Some(format!("{at}/moved")), &named)
            .fetch()
            .await
            .unwrap_err();
        assert!(elsewhere.accept().is_err(), "the redirect was followed");
        task.abort();
    }

    /// A token the provider signed for the client is refused all the same if its `iss` or `aud`
    /// is not a string, or its header's `crit` names a claim.
    #[tokio::test]
    async fn a_token_whose_iss_or_aud_is_no_string_or_whose_crit_names_a_claim_is_refused() {
        let keys = json!({"keys": [{
            "kty": "EC", "crv": "P-256", "kid": "k1", "alg": "ES256", "use": "sig", "x": X, "y": Y,
        }]});
        let served = axum::Router::new().route(
            "/keys",
            axum::routing::get(move || async move { keys.to_string() }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/keys", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, served).await });

        let issuer = "https://gateway.example";
        let oidc = Oidc::new(Config {
            issuer: issuer.into(),
            client_id: "node".into(),
            username_claim: "sub".into(),
            jwks_uri: Some(url),
        });
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        let key = EncodingKey::from_ec_pem(KEY.as_bytes()).unwrap();
        let signed = |iss: Value, aud: Value, crit: Option<&str>| {
            let mut header = Header::new(Algorithm::ES256);
            header.kid = Some("k1".into());
            header.crit = crit.map(|claim| vec![claim.to_owned()]);
            let claims =
                json!({"iss": iss, "aud": aud, "exp": now.as_secs() + 600, "sub": "agent"});
            jsonwebtoken::encode(&header, &claims, &key).unwrap()
        };

        assert!(
            oidc.principal(&signed(issuer.into(), "node".into(), None))
                .await
                .is_some()
        );
        for token in [
            signed(issuer.into(), 1234.into(), None),
            signed(issuer.into(), json!(["another", 5]), None),
            signed(1234.into(), "node".into(), None),
            signed(issuer.into(), "node".into(), Some("exp")),
        ] {
            assert!(oidc.principal(&token).await.is_none(), "{token}");
        }
        task.abort();
    }

    /// A token the provider signed for the client is refused if it has no `exp`, `iss`, `aud`
    /// or `sub`, or its `nbf` is to come; one with no `kid` is checked against the keys of its
    /// `alg`.
    #[tokio::test]
    async fn a_token_without_a_claim_or_not_yet_valid_is_refused_and_one_without_kid_taken() {
        let keys = json!({"keys": [{
            "kty": "EC", "crv": "P-256", "kid": "k1", "alg": "ES256", "use": "sig", "x": X, "y": Y,
        }]});
        let served = axum::Router::new().route(
            "/keys",
            axum::routing::get(move || async move { keys.to_string() }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/keys", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, served).await });

        let issuer = "https://gateway.example";
        let oidc = Oidc::new(Config {
            issuer: issuer.into(),
            client_id: "node".into(),
            username_claim: "sub".into(),
            jwks_uri: Some(url),
        });
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let key = EncodingKey::from_ec_pem(KEY.as_bytes()).unwrap();
        let claims = json!({"iss": issuer, "aud": "node", "exp": now + 600, "sub": "agent"});
        let signed = |kid: Option<&str>, claims: &Value| {
            let mut header = Header::new(Algorithm::ES256);
            header.kid = kid.map(str::to_owned);
            jsonwebtoken::encode(&header, claims, &key).unwrap()
        };

        assert!(oidc.principal(&signed(Some("k1"), &claims)).await.is_some());
        assert!(oidc.principal(&signed(None, &claims)).await.is_some());
        for claim in ["exp", "iss", "aud", "sub"] {
            let mut without = claims.clone();
            without.as_object_mut().unwrap().remove(claim);
            assert!(
                oidc.principal(&signed(Some("k1"), &without))
                    .await
                    .is_none(),
                "without {claim}"
            );
        }
        let mut to_come = claims.clone();
        to_come["nbf"] = json!(now + 600);
        assert!(
            oidc.principal(&signed(Some("k1"), &to_come))
                .await
                .is_none()
        );
        task.abort();
    }

    /// A key set longer than [`LONGEST_DOCUMENT`] is not read, whether it says its length or
    /// not.
    #[tokio::test]
    async fn a_key_set_too_long_is_not_read() {
        let long = format!(
            r#"{{"keys": [], "padding": "{}"}}"#,
            "x".repeat(LONGEST_DOCUMENT)
        );
        let streamed = long.clone();
        let served = axum::Router::new()
            .route(
                "/said",
                axum::routing::get(move || async move { long.clone() }),
            )
            .route(
                "/streamed",
                axum::routing::get(move || async move {
                    let chunks = streamed
                        .into_bytes()
                        .chunks(4096)
                        .map(|chunk| Ok::<_, std::io::Error>(chunk.to_vec()))
                        .collect::<Vec<_>>();
                    axum::body::Body::from_stream(futures_util::stream::iter(chunks))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, served).await });

        for path in ["said", "streamed"] {
            let refused = Issuer::new(
                "https://idp.example".into(),
                Some(format!("{at}/{path}")),
                None,
            )
            .fetch()
            .await
            .unwrap_err();
            assert!(
                format!("{refused:#}").contains("longer than"),
                "{refused:#}"
            );
        }
        task.abort();
    }
}
