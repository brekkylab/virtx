//! The token service a registry names for anonymous pulls. A credentialed read or any write
//! uses the ordinary client, never a trust decision learned during an anonymous pull.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use http::header::WWW_AUTHENTICATE;
use http_auth::parser::ChallengeParser;
use oci_client::secrets::RegistryAuth;
use oci_client::transport::{self, Body, EffectiveUrl, NoRedirect, Transport};
use oci_client::{Client, client::ClientConfig};
use reqwest::Url;
use tokio::sync::OnceCell;
use tower::ServiceExt;

use super::{Reference, execute};
use crate::public_addresses::PublicAddresses;

pub(super) enum Issuers {
    Direct,
    Proxied(Option<Transport>),
}

pub(super) struct RegistryClients {
    pub(super) default: Client,
    transport: Transport,
    issuers: Issuers,
    anonymous: Mutex<HashMap<String, Arc<OnceCell<Client>>>>,
}

impl RegistryClients {
    pub(super) fn new(transport: Transport, issuers: Issuers) -> Self {
        Self {
            default: Client::new_with_transport(ClientConfig::default(), transport.clone()),
            transport,
            issuers,
            anonymous: Mutex::default(),
        }
    }

    pub(super) async fn reader(&self, reference: &Reference, auth: &RegistryAuth) -> Client {
        if !matches!(auth, RegistryAuth::Anonymous)
            || matches!(self.issuers, Issuers::Proxied(None))
        {
            return self.default.clone();
        }
        let registry = reference.resolve_registry();
        let cell = self
            .anonymous
            .lock()
            .unwrap()
            .entry(registry.to_owned())
            .or_default()
            .clone();
        cell.get_or_try_init(|| self.discover(registry))
            .await
            .cloned()
            .unwrap_or_else(|()| self.default.clone())
    }

    async fn discover(&self, registry: &str) -> Result<Client, ()> {
        let url = format!("https://{registry}/v2/");
        let request = http::Request::get(&url)
            .extension(NoRedirect)
            .body(Body::empty())
            .map_err(|_| ())?;
        // Through the ordinary transport and its egress policy, with no auth, and not following
        // redirects. Read the headers only, whether the registry challenges or not.
        let response = self
            .transport
            .clone()
            .oneshot(request)
            .await
            .map_err(|_| ())?;
        let Some(issuer) = token_origin(&url, &response) else {
            return Ok(self.default.clone());
        };
        // A private-registry exception belongs to that registry, not to issuers that an
        // unrelated one might name. This route either goes through a public-only policy
        // proxy, or connects only to public addresses that have already been checked.
        let tokens = match &self.issuers {
            Issuers::Proxied(Some(tokens)) => tokens.clone(),
            Issuers::Proxied(None) => return Err(()),
            Issuers::Direct => {
                let http = public_issuer(&issuer).await.ok_or(())?;
                Transport::new(tower::service_fn(move |request| {
                    execute(http.clone(), request, true)
                }))
            }
        };
        let origin = issuer.origin();
        let ordinary = self.transport.clone();
        let transport = Transport::new(tower::service_fn(move |request: transport::Request| {
            let discovered_token = request.extensions().get::<NoRedirect>().is_some()
                && Url::parse(&request.uri().to_string()).is_ok_and(|url| url.origin() == origin);
            let transport = if discovered_token { &tokens } else { &ordinary };
            transport.clone().oneshot(request)
        }));
        let mut config = ClientConfig::default();
        config
            .trusted_token_origins
            .insert(registry.to_owned(), vec![issuer]);
        Ok(Client::new_with_transport(config, transport))
    }
}

async fn public_issuer(issuer: &Url) -> Option<reqwest::Client> {
    let host = issuer.host_str()?;
    let addresses = PublicAddresses::default()
        .resolve(host, issuer.port_or_known_default()?)
        .await
        .ok()?;
    if addresses.is_empty() {
        return None;
    }
    reqwest::Client::builder()
        .user_agent(ClientConfig::default().user_agent)
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, &addresses)
        .build()
        .ok()
}

/// Trust an origin, not a redirect or an arbitrary URI in a header. The exchange itself
/// still goes through oci-client's realm validation and refuses token redirects.
fn token_origin(requested: &str, response: &transport::Response) -> Option<Url> {
    let requested = Url::parse(requested).ok()?;
    let effective = response.extensions().get::<EffectiveUrl>()?;
    if response.status() != http::StatusCode::UNAUTHORIZED
        || requested.scheme() != "https"
        || requested != Url::parse(&effective.0.to_string()).ok()?
    {
        return None;
    }
    let header = response.headers().get(WWW_AUTHENTICATE)?.to_str().ok()?;
    let challenge = ChallengeParser::new(header)
        .find_map(|c| c.ok().filter(|c| c.scheme.eq_ignore_ascii_case("Bearer")))?;
    let mut realms = challenge
        .params
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("realm"));
    let raw = realms.next()?.1.to_unescaped();
    let (_, rest) = raw.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if realms.next().is_some()
        || authority.is_empty()
        || authority.contains('@')
        || raw.contains('\\')
        || raw.bytes().any(|b| b.is_ascii_control() || b == b' ')
    {
        return None;
    }
    let realm = Url::parse(&raw).ok()?;
    if realm.scheme() != "https"
        || realm.host().is_none()
        || realm.fragment().is_some()
        || realm.origin() == requested.origin()
    {
        return None;
    }
    Url::parse(&realm.origin().ascii_serialization()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use oci_client::RegistryOperation;
    use oci_client::errors::OciDistributionError;

    fn challenge(url: &str, status: u16, realm: &str) -> transport::Response {
        http::Response::builder()
            .status(status)
            .extension(EffectiveUrl(url.parse().unwrap()))
            .header(
                WWW_AUTHENTICATE,
                format!("Bearer realm=\"{realm}\",service=\"registry\""),
            )
            .body(Body::empty())
            .unwrap()
    }

    #[test]
    fn only_a_direct_https_challenge_names_a_new_issuer() {
        let registry = "https://registry.example/v2/";
        let realm = "https://auth.example:444/team/token?version=1";
        let origin =
            |effective, status, realm| token_origin(registry, &challenge(effective, status, realm));
        assert_eq!(
            origin(registry, 401, realm).unwrap().as_str(),
            "https://auth.example:444/"
        );
        for bad in [
            "http://auth.example/token",
            "/token",
            "https:///auth.example/token",
            "https://user@auth.example/token",
            "https://@auth.example/token",
            "https://auth.example/token#fragment",
            "https://registry.example/token",
            "https://bad host/token",
        ] {
            assert!(origin(registry, 401, bad).is_none(), "{bad}");
        }
        for status in [200, 302, 403] {
            assert!(origin(registry, status, realm).is_none());
        }
        assert!(origin("https://other.example/v2/", 401, realm).is_none());
        let mut response = challenge(registry, 401, realm);
        response.extensions_mut().remove::<EffectiveUrl>();
        assert!(token_origin(registry, &response).is_none());
        let mut response = challenge(registry, 401, realm);
        response.headers_mut().insert(
            WWW_AUTHENTICATE,
            r#"Bearer realm="https://issuer.example/token",realm="https://second.example/token""#
                .parse()
                .unwrap(),
        );
        assert!(token_origin(registry, &response).is_none());
    }

    #[tokio::test]
    async fn an_unproxied_discovered_issuer_must_resolve_to_public_addresses() {
        for host in ["127.0.0.1", "[::1]", "localhost"] {
            assert!(
                public_issuer(&Url::parse(&format!("https://{host}/")).unwrap())
                    .await
                    .is_none(),
                "{host}"
            );
        }
    }

    #[tokio::test]
    async fn anonymous_pulls_use_only_the_issuer_named_by_their_own_registry() {
        for (registry, issuer) in [
            ("registry.gitlab.com", "gitlab.com"),
            ("lscr.io", "ghcr.io"),
            ("docker.elastic.co", "docker-auth.elastic.co"),
            ("registry.suse.com", "scc.suse.com"),
            ("registry.team.example:8443", "accounts.team.example:9443"),
        ] {
            let calls = Arc::new(Mutex::new(Vec::new()));
            let log = calls.clone();
            let service = tower::service_fn(move |req: transport::Request| {
                let authority = req.uri().authority().unwrap().to_string();
                let uri = req.uri().to_string();
                let direct = req.extensions().get::<NoRedirect>().is_some();
                assert_eq!(req.uri().scheme_str(), Some("https"));
                // Neither the unauthenticated probe nor the token request sends a credential.
                assert!(!req.headers().contains_key(http::header::AUTHORIZATION));
                log.lock().unwrap().push((authority.clone(), direct));
                async move {
                    if authority == issuer {
                        assert!(direct);
                        assert_eq!(req.uri().path(), "/token");
                        assert!(req.uri().query().unwrap().contains("scope="));
                        Ok::<_, transport::BoxError>(
                            http::Response::builder()
                                .extension(EffectiveUrl(req.uri().clone()))
                                .body(Body::from(r#"{"token":"anonymous-fixture"}"#))
                                .unwrap(),
                        )
                    } else {
                        assert_eq!(req.uri().path(), "/v2/");
                        Ok(challenge(&uri, 401, &format!("https://{issuer}/token")))
                    }
                }
            });
            // A mock policy proxy; no external requests are made.
            let registry_service = service.clone();
            let ordinary = Transport::new(tower::service_fn(move |request: transport::Request| {
                assert_ne!(
                    request.uri().authority().unwrap().as_str(),
                    issuer,
                    "a discovered token must not use the ordinary proxy"
                );
                registry_service.clone().oneshot(request)
            }));
            let tokens = Transport::new(tower::service_fn(move |request: transport::Request| {
                assert_eq!(request.uri().authority().unwrap().as_str(), issuer);
                service.clone().oneshot(request)
            }));
            let confined = RegistryClients::new(ordinary.clone(), Issuers::Proxied(None));
            let clients = RegistryClients::new(ordinary, Issuers::Proxied(Some(tokens)));
            let reference =
                Reference::with_tag(registry.into(), "sample/image".into(), "latest".into());
            let reader = clients.reader(&reference, &RegistryAuth::Anonymous).await;
            assert_eq!(
                reader
                    .auth(
                        &reference,
                        &RegistryAuth::Anonymous,
                        RegistryOperation::Pull
                    )
                    .await
                    .unwrap()
                    .as_deref(),
                Some("anonymous-fixture")
            );
            let log = calls.lock().unwrap().clone();
            assert_eq!(
                log,
                [
                    (registry.into(), true),
                    (registry.into(), false),
                    (issuer.into(), true)
                ]
            );

            // Same issuer advertised by another registry: this client's trust does not cross.
            let other = Reference::with_tag(
                "other.example".into(),
                "sample/image".into(),
                "latest".into(),
            );
            assert!(matches!(
                reader
                    .auth(&other, &RegistryAuth::Anonymous, RegistryOperation::Pull)
                    .await,
                Err(OciDistributionError::UntrustedTokenRealm { .. })
            ));

            // A custom proxy that does not supply a confined route gets no new trust.
            let unconfigured = confined.reader(&reference, &RegistryAuth::Anonymous).await;
            assert!(matches!(
                unconfigured
                    .auth(
                        &reference,
                        &RegistryAuth::Anonymous,
                        RegistryOperation::Pull
                    )
                    .await,
                Err(OciDistributionError::UntrustedTokenRealm { .. })
            ));

            let auth = RegistryAuth::Basic("sample".into(), "unused".into());
            let credentialed = clients.reader(&reference, &auth).await;
            assert!(matches!(
                credentialed
                    .auth(&reference, &auth, RegistryOperation::Pull)
                    .await,
                Err(OciDistributionError::UntrustedTokenRealm { .. })
            ));
            assert_eq!(
                calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(h, _)| h == issuer)
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn a_redirect_from_the_token_service_is_not_followed() {
        let registry = "r.example";
        let reference =
            Reference::with_tag(registry.into(), "sample/image".into(), "latest".into());
        let transport = Transport::new(tower::service_fn(
            move |req: transport::Request| async move {
                let uri = req.uri();
                let response = match uri.authority().unwrap().as_str() {
                    "r.example" => challenge(&uri.to_string(), 401, "https://issuer.example/token"),
                    "issuer.example" => {
                        assert!(req.extensions().get::<NoRedirect>().is_some());
                        http::Response::builder()
                            .status(302)
                            .header(http::header::LOCATION, "https://other.example/token")
                            .extension(EffectiveUrl(uri.clone()))
                            .body(Body::empty())
                            .unwrap()
                    }
                    host => panic!("unexpected connection to {host}"),
                };
                Ok::<_, transport::BoxError>(response)
            },
        ));
        let reader = RegistryClients::new(transport.clone(), Issuers::Proxied(Some(transport)))
            .reader(&reference, &RegistryAuth::Anonymous)
            .await;
        assert!(matches!(
            reader
                .auth(
                    &reference,
                    &RegistryAuth::Anonymous,
                    RegistryOperation::Pull
                )
                .await,
            Err(OciDistributionError::AuthenticationFailure { status: 302, .. })
        ));
    }
}
