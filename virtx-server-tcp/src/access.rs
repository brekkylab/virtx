//! Who may send a request, and which project's [`Home`] it reaches. [`Access`] lets a request
//! in from where a browser may call, asks its [`Identity`] who the token is, asks its
//! [`Membership`] which project the request names and what they are in it, and takes that
//! project's home, made by its [`Homes`] as it is first reached.
//!
//! The server's own are [`Access::configured`]'s: the config's token issuer ([`Oidc`]), the
//! projects kept beside their directories ([`TcpMembership`]), each home in its directory
//! ([`ProjectStore`]), and the registries its image jobs reach ([`Config::registries`]). A
//! server built on this one gives its own of any, such as a membership kept in a database.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use http::{HeaderMap, Method, StatusCode, header};
use virtx_core::{DEFAULT_PROJECT, PROJECT_HEADER, Package, PackageAccess, Role};
use virtx_uvm::{
    ImageStore, ProjectError, ProjectId, ProjectStore, PublicAddresses, PublicImages,
    PublicRegistries, RegistryProxy, RegistryServer, Sandbox,
};

use crate::config::Config;
use crate::endpoints::{Home, Refused, refusal, refused};
use crate::grant::{self, Grant, Maker};
use crate::oidc::{Issuer, Oidc};
use crate::project::{Membership, TcpMembership};

/// Where a home's images are served as a registry.
pub const REGISTRY_PATH: &str = "/images/oci";

/// Who a request is from, as its token was verified: its user, and the claims the token
/// carries, for a [`Membership`] to decide from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub user: String,
    pub claims: serde_json::Map<String, serde_json::Value>,
}

impl Principal {
    /// `user`, with no claims.
    pub fn new(user: impl Into<String>) -> Principal {
        Principal {
            user: user.into(),
            claims: serde_json::Map::new(),
        }
    }
}

/// Who a server's tokens are from: it authenticates, and the [`Membership`] authorizes.
pub trait Identity: Send + Sync {
    /// Who a request carrying `token` is from: `None` for a token that is no one's, or for none
    /// where one is needed.
    fn identify<'a>(&'a self, token: Option<&'a str>) -> BoxFuture<'a, Option<Principal>>;
}

impl Identity for Oidc {
    fn identify<'a>(&'a self, token: Option<&'a str>) -> BoxFuture<'a, Option<Principal>> {
        Box::pin(async move { self.principal(token?).await })
    }
}

/// What makes a project's home, as the project is first reached.
pub trait Homes: Send + Sync {
    /// Project `id`'s home: `None` where it is to have none, which no request then reaches.
    fn make<'a>(&'a self, id: &'a ProjectId) -> BoxFuture<'a, anyhow::Result<Option<Home>>>;
}

/// Each home in the project's directory, its images its own.
impl Homes for ProjectStore {
    fn make<'a>(&'a self, id: &'a ProjectId) -> BoxFuture<'a, anyhow::Result<Option<Home>>> {
        Box::pin(async move {
            let dir = self.path(id);
            let images = ImageStore::new(dir.join("images"))?;
            let registry = Arc::new(RegistryServer::new(images.clone(), REGISTRY_PATH)?);
            let project = *id;
            let made = move || Home::new(project, images, registry, &dir);
            Ok(Some(tokio::task::spawn_blocking(made).await??))
        })
    }
}

/// An issuer, and where its keys are where it is said.
type IssuerKeys = (String, Option<String>);

/// The most issuers [`Access`] keeps: a member names any they like.
const ISSUERS_KEPT: usize = 1024;

/// The issuers kept, each with when it was last asked for, counted in asks.
#[derive(Default)]
struct Issuers {
    kept: HashMap<IssuerKeys, (Arc<Issuer>, u64)>,
    asks: u64,
}

pub struct Access {
    /// The `Origin`s a browser may call from.
    origins: Vec<String>,
    identity: Arc<dyn Identity>,
    membership: Arc<dyn Membership>,
    /// Where the projects' directories are, each deleted as its project is removed.
    store: ProjectStore,
    maker: Arc<dyn Homes>,
    /// Each project's home, by id, made as it is first reached.
    /// `None` for a project being removed or removed, which no request reaches.
    homes: Mutex<HashMap<ProjectId, Option<Arc<Home>>>>,
    /// Held while a home is made, so that each is made once.
    making: tokio::sync::Mutex<()>,
    /// What the image jobs of the homes it makes connect to registries through.
    registries: Arc<dyn RegistryProxy>,
    /// Docker Hub's mirror, which the homes' anonymous pulls of Docker Hub's images go to first.
    mirror: Option<Arc<str>>,
    /// Where the homes' anonymous pulls are shared, in place of what each home was made with.
    public: Option<Arc<dyn PublicImages>>,
    /// The issuers packages' access names, by issuer and where its keys are, each made as a
    /// token is first checked against it.
    issuers: Mutex<Issuers>,
    /// Where those issuers are reached.
    issuers_reach: PublicAddresses,
}

impl Access {
    /// Requests from the `origins` a browser may call from, sent by whom `identity` says, to the
    /// projects `membership` names, kept in `store`, the home of each made by `maker` as it is
    /// first reached. The homes' image jobs connect to registries on public addresses alone,
    /// through [`PublicRegistries`] with none named, unless [`Access::through`] says otherwise,
    /// and packages' issuers are reached there alone, unless [`Access::issuers_through`] says
    /// otherwise.
    pub fn new(
        origins: Vec<String>,
        identity: Arc<dyn Identity>,
        membership: Arc<dyn Membership>,
        store: ProjectStore,
        maker: Arc<dyn Homes>,
    ) -> Access {
        Access {
            origins,
            identity,
            membership,
            store,
            maker,
            homes: Mutex::default(),
            making: tokio::sync::Mutex::default(),
            registries: Arc::new(PublicRegistries::default()),
            mirror: None,
            public: None,
            issuers: Mutex::default(),
            issuers_reach: PublicAddresses::default(),
        }
    }

    /// This, the issuers packages name from here on reached where `addresses` lets them.
    pub fn issuers_through(mut self, addresses: PublicAddresses) -> Access {
        self.issuers_reach = addresses;
        self
    }

    /// This, the image jobs of the homes it makes from here on -- a pull, a push, a build's
    /// base -- connecting to registries through `registries`.
    pub fn through(mut self, registries: Arc<dyn RegistryProxy>) -> Access {
        self.registries = registries;
        self
    }

    /// This, the anonymous pulls of the homes it makes from here on -- a pull, a build's base --
    /// of Docker Hub's images going to its mirror at `mirror` first (`mirror.gcr.io`, say),
    /// through the registry proxy as any other connection. None is no mirror, as an access has
    /// by default. See [`RegistryClient::with_mirror`](virtx_uvm::RegistryClient::with_mirror).
    pub fn mirroring(mut self, mirror: Option<&str>) -> Access {
        self.mirror = mirror.map(Arc::from);
        self
    }

    /// This, the anonymous pulls of the homes it makes from here on shared through `public`, in
    /// place of what [`Homes`] made each with ([`Home::sharing`]). None leaves each as it was
    /// made.
    pub fn sharing(mut self, public: Option<Arc<dyn PublicImages>>) -> Access {
        self.public = public;
        self
    }

    /// What `config` says: the users of its issuer, the projects kept at its home, each home in
    /// its directory, the registries the homes' image jobs reach, Docker Hub's mirror, and,
    /// where `share_public_images` says so, the projects' anonymous pulls shared between them
    /// ([`SharedPulls`](crate::shared::SharedPulls)). The home of each project there is made now,
    /// so that its sandboxes left from before are swept as the server starts.
    pub async fn configured(config: &Config) -> anyhow::Result<Access> {
        let store = ProjectStore::new(config.home());
        let access = Access::new(
            config.origins.clone(),
            Arc::new(Oidc::new(config.oidc.clone())),
            Arc::new(TcpMembership::new(config.home())),
            store.clone(),
            Arc::new(store),
        )
        .through(Arc::new(config.registries()?))
        .mirroring(config.registry_mirror.as_deref())
        .sharing(config.public_images())
        .issuers_through(config.issuers()?);
        for id in access.store.list()? {
            access.home_of(&id).await?;
        }
        Ok(access)
    }

    pub fn origins(&self) -> &[String] {
        &self.origins
    }

    pub fn membership(&self) -> &dyn Membership {
        &*self.membership
    }

    pub fn store(&self) -> &ProjectStore {
        &self.store
    }

    /// Every home made.
    pub fn homes(&self) -> Vec<Arc<Home>> {
        self.homes
            .lock()
            .unwrap()
            .values()
            .flatten()
            .cloned()
            .collect()
    }

    /// `403` for a request with `headers` from an `Origin` not let in.
    pub fn origin(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        self.origin_among(headers, &[])
    }

    /// `403` for a request with `headers` from an `Origin` neither the server lets in nor one
    /// of `also`.
    fn origin_among(&self, headers: &HeaderMap, also: &[String]) -> Result<(), StatusCode> {
        if let Some(origin) = headers.get(header::ORIGIN)
            && !(self.origins.iter().chain(also))
                .any(|allowed| allowed.as_bytes() == origin.as_bytes())
        {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(())
    }

    /// The home a request to `path` with `method` and `headers` reaches: a member's, as
    /// [`home`](Access::home) says; otherwise, to a sandbox made of a package by one its access
    /// let in, theirs, with its [`Grant`], where the request names the sandbox's project by its
    /// id and carries a token the same way in lets in, of the same subject, from an origin the
    /// server or the package lets in. Refused as a member's request is, otherwise: `401` for a
    /// token that is no one's here.
    pub async fn reach(
        &self,
        method: &Method,
        path: &str,
        headers: &HeaderMap,
    ) -> Result<(Arc<Home>, Option<Grant>), StatusCode> {
        let refused = match self.home(headers).await {
            Ok((_, home)) => return Ok((home, None)),
            Err(refused) => refused,
        };
        let (Some(token), Some(id)) = (bearer(headers), grant::sandbox_of(method, path)) else {
            return Err(refused);
        };
        let named = headers
            .get(PROJECT_HEADER)
            .and_then(|named| named.to_str().ok());
        let Some(project) = named.and_then(|named| named.parse::<ProjectId>().ok()) else {
            return Err(refused);
        };
        let known = self.membership.project(&project).await.map_err(|e| {
            eprintln!("reading project {project}: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        if known.is_none() {
            return Err(refused);
        }
        let home = self.home_of(&project).await.map_err(|e| {
            eprintln!("making project {project}'s home: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        let Some(home) = home else {
            return Err(refused);
        };
        let Some(grant) = home.grant(id).await.map_err(|refused| refused.status())? else {
            return Err(refused);
        };
        let Maker::LetIn { way, subject } = &grant.maker else {
            return Err(refused);
        };
        if self.let_in_by(way, token).await.as_ref() != Some(subject) {
            return Err(refused);
        }
        self.origin_among(headers, &grant.origins)?;
        Ok((home, Some(grant)))
    }

    /// The home of the package `named` names, the package, and who makes a sandbox of it, or
    /// finds those they made, with `headers`: a member of its project, with their token, or one
    /// its access lets in. Named by its id, or by its name in the project the request names by
    /// its id, it is reached with no member's token; by its name in a project named by its name,
    /// by members alone. Refused `404` for no such package,
    /// `401` for no credentials or a token no one's, `403` for one that is someone's but not
    /// one the package takes, and from an origin neither the server nor the package lets in.
    pub(crate) async fn maker(
        &self,
        headers: &HeaderMap,
        named: &str,
    ) -> Result<(Arc<Home>, Package, Maker), Refused> {
        let token = bearer(headers);
        let none = || {
            refused(
                StatusCode::NOT_FOUND,
                "not_found",
                format!("no package here is {named}"),
            )
        };
        let by_id =
            (named.split_once('.')).and_then(|(project, _)| project.parse::<ProjectId>().ok());
        let named_project = (headers.get(PROJECT_HEADER))
            .and_then(|named| named.to_str().ok())
            .and_then(|named| named.parse::<ProjectId>().ok());
        let (home, who, member) = match by_id.or(named_project) {
            Some(project) => {
                if self.membership.project(&project).await?.is_none() {
                    return Err(none());
                }
                let home = self.home_of(&project).await.map_err(|e| {
                    eprintln!("making project {project}'s home: {e:#}");
                    refusal(StatusCode::INTERNAL_SERVER_ERROR)
                })?;
                let home = home.ok_or_else(none)?;
                let who = self.identity.identify(token).await;
                let member = match &who {
                    Some(who) => self.membership.role(&project, who).await?.is_some(),
                    None => false,
                };
                (home, who, member)
            }
            None => {
                let (who, home) = self.home(headers).await.map_err(refusal)?;
                (home, Some(who), true)
            }
        };
        let package = home.package(named).await?;
        self.origin_among(headers, &package.origins)
            .map_err(refusal)?;
        if member && let Some(who) = who {
            return Ok((home, package, Maker::Member { user: who.user }));
        }
        let mut someone_s = who.is_some();
        if let Some(token) = token {
            for way in &package.access {
                let PackageAccess::Jwt {
                    issuer,
                    audience,
                    jwks,
                    ..
                } = way
                else {
                    continue;
                };
                let issuer = self.issuer(issuer, jwks.as_deref());
                let Some(carried) = issuer.claims(token, audience).await else {
                    continue;
                };
                someone_s = true;
                if let Some(subject) = subject_of(way, &carried) {
                    let way = way.clone();
                    return Ok((home, package, Maker::LetIn { way, subject }));
                }
            }
        }
        Err(refusal(match someone_s {
            true => StatusCode::FORBIDDEN,
            false => StatusCode::UNAUTHORIZED,
        }))
    }

    /// The subject `token` is to `way`, where `way` lets it in.
    async fn let_in_by(&self, way: &PackageAccess, token: &str) -> Option<String> {
        let PackageAccess::Jwt {
            issuer,
            audience,
            jwks,
            ..
        } = way
        else {
            return None;
        };
        let issuer = self.issuer(issuer, jwks.as_deref());
        subject_of(way, &issuer.claims(token, audience).await?)
    }

    /// The issuer `issuer`, its keys at `jwks` where it says, made as it is first asked for. The
    /// one asked for longest ago makes room past [`ISSUERS_KEPT`], its keys fetched again as a
    /// token next needs them.
    fn issuer(&self, issuer: &str, jwks: Option<&str>) -> Arc<Issuer> {
        let key = (issuer.to_owned(), jwks.map(str::to_owned));
        let mut issuers = self.issuers.lock().unwrap();
        issuers.asks += 1;
        let asked = issuers.asks;
        if !issuers.kept.contains_key(&key) && issuers.kept.len() >= ISSUERS_KEPT {
            let oldest = (issuers.kept.iter())
                .min_by_key(|(_, (_, asked))| *asked)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                issuers.kept.remove(&oldest);
            }
        }
        let (kept, last) = issuers.kept.entry(key).or_insert_with(|| {
            let reach = Some(self.issuers_reach.clone());
            let made = Issuer::new(issuer.to_owned(), jwks.map(str::to_owned), reach);
            (Arc::new(made), asked)
        });
        *last = asked;
        Arc::clone(kept)
    }

    /// Who a request with `headers` is from: `403` from an `Origin` not let in, and `401` for a
    /// token that is no one's.
    pub async fn principal(&self, headers: &HeaderMap) -> Result<Principal, StatusCode> {
        self.origin(headers)?;
        self.identity
            .identify(bearer(headers))
            .await
            .ok_or(StatusCode::UNAUTHORIZED)
    }

    /// The project `named` names to `who`, and their role in it, if they have one: their own,
    /// [`DEFAULT_PROJECT`], where it is `None`; the project of that id, where it is one; and
    /// otherwise the one the [`Membership`] resolves the name to. The membership decides both.
    pub async fn project(
        &self,
        who: &Principal,
        named: Option<&str>,
    ) -> Result<Option<(ProjectId, Role)>, ProjectError> {
        let named = named.unwrap_or(DEFAULT_PROJECT);
        let id = match named.parse::<ProjectId>() {
            Ok(id) => id,
            Err(_) => match self.membership.resolve(who, named).await? {
                Some(id) => id,
                None => return Ok(None),
            },
        };
        Ok(self.membership.role(&id, who).await?.map(|role| (id, role)))
    }

    /// Who a request with `headers` is from, and the home of the project it names, as
    /// [`project`](Access::project) reads it: as [`principal`](Access::principal) refuses, `400`
    /// for a project that is no string, and `403` for one its sender has no role in -- or that
    /// does not exist, or has no home, which is not told apart.
    pub async fn home(&self, headers: &HeaderMap) -> Result<(Principal, Arc<Home>), StatusCode> {
        let who = self.principal(headers).await?;
        let named = match headers.get(PROJECT_HEADER) {
            Some(named) => Some(named.to_str().map_err(|_| StatusCode::BAD_REQUEST)?),
            None => None,
        };
        let (id, _) = self
            .project(&who, named)
            .await
            .map_err(|e| {
                eprintln!("reaching {}'s project {named:?}: {e:#}", who.user);
                StatusCode::INTERNAL_SERVER_ERROR
            })?
            .ok_or(StatusCode::FORBIDDEN)?;
        let home = self.home_of(&id).await.map_err(|e| {
            eprintln!("making project {id}'s home: {e:#}");
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        Ok((who, home.ok_or(StatusCode::FORBIDDEN)?))
    }

    /// Project `id`'s home, made as it is first reached, by a request or by this: `None` once it
    /// is being removed, or where it is to have none. It asks no one whether `id` is a project's:
    /// that is the caller's to know, or its [`Homes`]' to refuse. A `Homes` that makes a home for
    /// any id, as `ProjectStore` does, makes one, and its directory, for an id no project has.
    pub async fn home_of(&self, id: &ProjectId) -> anyhow::Result<Option<Arc<Home>>> {
        if let Some(home) = self.homes.lock().unwrap().get(id) {
            return Ok(home.clone());
        }
        let _making = self.making.lock().await;
        if let Some(home) = self.homes.lock().unwrap().get(id) {
            return Ok(home.clone());
        }
        let Some(made) = self.maker.make(id).await? else {
            return Ok(None);
        };
        let mut made = made.through(Arc::clone(&self.registries), self.mirror.clone());
        if let Some(public) = &self.public {
            made = made.sharing(Some(Arc::clone(public)));
        }
        match self.homes.lock().unwrap().entry(*id) {
            // Taken away for its removal while it was made.
            Entry::Occupied(taken) => Ok(taken.get().clone()),
            Entry::Vacant(vacant) => Ok(vacant.insert(Some(Arc::new(made))).clone()),
        }
    }

    /// Take project `id`'s home away, closed and its image jobs cancelled, for it to be removed:
    /// no request reaches it from now on, or until [`release`](Access::release) where the
    /// removal fails. `false`, and nothing taken, while a sandbox lives or is being made in it,
    /// or it is being removed already.
    pub fn close(&self, id: &ProjectId) -> bool {
        let mut homes = self.homes.lock().unwrap();
        match homes.get(id) {
            Some(None) => return false,
            Some(Some(home)) if !home.close() => return false,
            None if Sandbox::lives_under(&self.store.path(id)) => return false,
            _ => {}
        }
        if let Some(Some(home)) = homes.insert(*id, None) {
            home.close_all();
        }
        true
    }

    /// Take project `id`'s home away for good, whatever lives in it, for the caller to delete
    /// its directory: no request reaches it from now on, one already in it starts no sandbox or
    /// image job, and every image job in it is cancelled and every sandbox in it closed, as
    /// [`Home::close_all`] does. One kept there and not known again ([`UnknownSandbox`]) is let
    /// go of, its disk held by this process no more. Blocks until each machine has stopped. Left
    /// to the caller: the directory and what else is in it -- its images and volumes, and the
    /// disk and record of each sandbox let go of -- what a backend keeps of it, and a sandbox
    /// another process holds there ([`Sandbox::lives_under`]).
    /// [`release`](Access::release) lets requests reach it again.
    ///
    /// [`UnknownSandbox`]: virtx_uvm::UnknownSandbox
    pub fn forget(&self, id: &ProjectId) {
        let taken = self.homes.lock().unwrap().insert(*id, None).flatten();
        if let Some(home) = taken {
            home.forget();
        }
    }

    /// Let requests reach project `id` again, once its removal has failed.
    pub fn release(&self, id: &ProjectId) {
        self.homes.lock().unwrap().remove(id);
    }
}

/// The subject of a token carrying `carried`, where it carries each of `way`'s claims: its `sub`.
fn subject_of(
    way: &PackageAccess,
    carried: &serde_json::Map<String, serde_json::Value>,
) -> Option<String> {
    let PackageAccess::Jwt { claims, .. } = way else {
        return None;
    };
    let theirs = claims
        .iter()
        .all(|(name, value)| carried.get(name) == Some(value));
    let subject = carried.get("sub").and_then(|sub| sub.as_str());
    subject.filter(|_| theirs).map(str::to_owned)
}

/// The bearer token `headers` carry, if any.
pub fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
}

/// The users a set of tokens names, each token the user it names: for a test's requests, as
/// different users would send them.
#[cfg(test)]
pub(crate) struct TokenIsUser(pub std::collections::HashSet<String>);

#[cfg(test)]
impl Identity for TokenIsUser {
    fn identify<'a>(&'a self, token: Option<&'a str>) -> BoxFuture<'a, Option<Principal>> {
        Box::pin(async move {
            token
                .filter(|user| self.0.contains(*user))
                .map(Principal::new)
        })
    }
}

#[cfg(test)]
mod tests {
    use http::HeaderValue;
    use serde_json::json;
    use virtx_core::Role;

    use super::*;

    fn headers(token: Option<&str>, project: Option<&str>, origin: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(token) = token {
            let value = HeaderValue::from_str(&format!("Bearer {token}")).unwrap();
            headers.insert(header::AUTHORIZATION, value);
        }
        if let Some(project) = project {
            headers.insert(PROJECT_HEADER, HeaderValue::from_str(project).unwrap());
        }
        if let Some(origin) = origin {
            headers.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
        }
        headers
    }

    /// Past [`ISSUERS_KEPT`], the issuer asked for longest ago makes room, and one asked for
    /// again since stays.
    #[test]
    fn the_issuers_kept_are_the_most_recently_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let store = ProjectStore::new(dir.path());
        let access = Access::new(
            Vec::new(),
            Arc::new(TokenIsUser(Default::default())),
            Arc::new(TcpMembership::new(dir.path())),
            store.clone(),
            Arc::new(store),
        );
        let named = |n: usize| format!("https://{n}.example");
        let first = access.issuer(&named(0), None);
        let second = access.issuer(&named(1), None);
        for n in 2..ISSUERS_KEPT {
            access.issuer(&named(n), None);
        }
        assert!(Arc::ptr_eq(&first, &access.issuer(&named(0), None)));

        access.issuer(&named(ISSUERS_KEPT), None);
        assert_eq!(access.issuers.lock().unwrap().kept.len(), ISSUERS_KEPT);
        assert!(Arc::ptr_eq(&first, &access.issuer(&named(0), None)));
        assert!(!Arc::ptr_eq(&second, &access.issuer(&named(1), None)));
    }

    #[test]
    fn a_config_names_its_provider() {
        let refused = Config::parse(json!({ "listen": "127.0.0.1:0" }))
            .err()
            .unwrap();
        assert!(refused.to_string().contains("oidc"), "{refused}");
    }

    /// The registry proxy of the access a config makes lets a job through to a registry on this
    /// host's loopback that its `private_registries` names, and refuses one beside it.
    #[tokio::test]
    async fn a_config_s_private_registries_are_let_through_its_registry_proxy() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let dir = tempfile::tempdir().unwrap();
        let listeners = [(); 2].map(|_| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let [named, other] = listeners
            .each_ref()
            .map(|listener| listener.local_addr().unwrap().to_string());
        let config = Config::parse(json!({
            "listen": "127.0.0.1:0",
            "home": dir.path(),
            "oidc": { "issuer": "https://idp.example", "client_id": "virtx" },
            "private_registries": [named],
        }))
        .unwrap();
        let access = Access::configured(&config).await.unwrap();
        let pass = access.registries.pass();
        let answered = async |host: &str| {
            let at = pass.url().strip_prefix("http://").unwrap();
            let mut stream = tokio::net::TcpStream::connect(at).await.unwrap();
            let request = format!("CONNECT {host} HTTP/1.1\r\nHost: {host}\r\n\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut status = [0; 12];
            stream.read_exact(&mut status).await.unwrap();
            String::from_utf8(status.to_vec()).unwrap()
        };
        assert_eq!(answered(&named).await, "HTTP/1.1 200");
        assert_eq!(answered(&other).await, "HTTP/1.1 403");
    }

    #[tokio::test]
    async fn a_member_reaches_their_project_and_none_other_and_their_own_by_no_name() {
        let dir = tempfile::tempdir().unwrap();
        let users = [
            "alice@example.com",
            "bob@example.com",
            "a+b@x.com",
            "a-b@x.com",
        ]
        .map(str::to_owned)
        .into();
        let projects = Arc::new(TcpMembership::new(dir.path()));
        let alice_is = Principal::new("alice@example.com");
        let demo = projects.create(&alice_is, "demo").await.unwrap().id;
        let store = ProjectStore::new(dir.path());
        let access = Access::new(
            Vec::new(),
            Arc::new(TokenIsUser(users)),
            projects,
            store.clone(),
            Arc::new(store),
        );
        let home = async |token, project| access.home(&headers(token, project, None)).await;
        let (alice, bob) = (Some("alice@example.com"), Some("bob@example.com"));
        let id = demo.to_string();

        assert_eq!(
            home(None, Some("demo")).await.err(),
            Some(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            home(Some("mallory"), Some("demo")).await.err(),
            Some(StatusCode::UNAUTHORIZED)
        );
        let (who, reached) = home(alice, Some("demo")).await.unwrap();
        assert_eq!(who, alice_is);
        assert_eq!(reached.root, access.store().path(&demo));
        // By its id, the same home.
        assert!(Arc::ptr_eq(
            &home(alice, Some(&id)).await.unwrap().1,
            &reached
        ));
        assert_eq!(
            home(bob, Some(&id)).await.err(),
            Some(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            home(alice, Some("nowhere")).await.err(),
            Some(StatusCode::FORBIDDEN)
        );
        let elsewhere = headers(alice, Some("demo"), Some("https://evil.example"));
        assert_eq!(
            access.home(&elsewhere).await.err(),
            Some(StatusCode::FORBIDDEN)
        );

        // Naming none, each reaches a project of their own, made as first reached, theirs alone.
        let (_, own) = home(alice, None).await.unwrap();
        let own_id = access
            .membership()
            .resolve(&alice_is, DEFAULT_PROJECT)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(own.root, access.store().path(&own_id));
        assert!(Arc::ptr_eq(
            &home(alice, Some(DEFAULT_PROJECT)).await.unwrap().1,
            &own
        ));
        let kept = access.membership().project(&own_id).await.unwrap().unwrap();
        assert_eq!(
            (
                kept.name.as_str(),
                kept.members.into_iter().collect::<Vec<_>>()
            ),
            (
                DEFAULT_PROJECT,
                vec![("alice@example.com".to_owned(), Role::Owner)]
            )
        );
        let own_id = own_id.to_string();
        assert_eq!(
            home(bob, Some(&own_id)).await.err(),
            Some(StatusCode::FORBIDDEN)
        );
        let (_, theirs) = home(bob, None).await.unwrap();
        assert!(!Arc::ptr_eq(&theirs, &own));
        // Users whose names differ only in what a name has not have each their own.
        let (_, plus) = home(Some("a+b@x.com"), None).await.unwrap();
        let (_, minus) = home(Some("a-b@x.com"), None).await.unwrap();
        assert!(!Arc::ptr_eq(&plus, &minus));
    }

    /// A project is closed for its removal only while no sandbox of this process or another lives
    /// in it; closed, a request already in its home starts nothing, and removed, it gets no home
    /// again.
    #[tokio::test]
    async fn a_project_is_closed_only_while_no_sandbox_lives_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let projects = Arc::new(TcpMembership::new(dir.path()));
        let alice = Principal::new("alice");
        let demo = projects.create(&alice, "demo").await.unwrap().id;
        let unreached = projects.create(&alice, "unreached").await.unwrap().id;
        let store = ProjectStore::new(dir.path());
        let access = Access::new(
            Vec::new(),
            Arc::new(TokenIsUser(["alice".to_owned()].into())),
            projects,
            store.clone(),
            Arc::new(store.clone()),
        );
        let (_, home) = access
            .home(&headers(Some("alice"), Some("demo"), None))
            .await
            .unwrap();

        // An upper disk another process's sandbox holds, in a project with a home here or not.
        for id in [demo, unreached] {
            let sandbox = store.path(&id).join("sandbox");
            std::fs::create_dir_all(&sandbox).unwrap();
            let held = std::fs::File::create(sandbox.join("other.ext4.lock")).unwrap();
            held.lock().unwrap();
            assert!(!access.close(&id));
            drop(held);
        }

        assert!(access.close(&demo));
        let pull = http::Request::post("/images/jobs/pull/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(r#"{"reference": "alpine:3.20"}"#))
            .unwrap();
        let in_home = crate::endpoints::router().layer(axum::Extension(home));
        let Ok(refused) = tower::ServiceExt::oneshot(in_home, pull).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert!(!access.close(&demo));
        assert!(access.home_of(&demo).await.unwrap().is_none());
    }

    /// A project is forgotten whatever its home holds: a sandbox kept in it and not known again,
    /// which keeps it from being closed, is let go of, its files left for the caller, and its
    /// home leaves the homes made and is reached by no request again.
    #[tokio::test]
    async fn a_project_is_forgotten_with_a_sandbox_not_known_again_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let projects = Arc::new(TcpMembership::new(dir.path()));
        let alice = Principal::new("alice");
        let demo = projects.create(&alice, "demo").await.unwrap().id;
        let store = ProjectStore::new(dir.path());
        let access = Access::new(
            Vec::new(),
            Arc::new(TokenIsUser(["alice".to_owned()].into())),
            projects,
            store.clone(),
            Arc::new(store.clone()),
        );
        // A sandbox kept by a server before, its record not read.
        let sandbox = store.path(&demo).join("sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::write(sandbox.join("lost.ext4"), b"").unwrap();
        std::fs::write(sandbox.join("lost.json"), b"not a record").unwrap();
        let (_, home) = access
            .home(&headers(Some("alice"), Some("demo"), None))
            .await
            .unwrap();
        assert_eq!(home.sandboxes().counts().unknown, 1);
        assert!(!access.close(&demo));

        access.forget(&demo);
        assert!(access.homes().is_empty());
        assert!(access.home_of(&demo).await.unwrap().is_none());
        let lock = std::fs::File::open(sandbox.join("lost.ext4.lock")).unwrap();
        assert!(lock.try_lock().is_ok(), "its disk held still");
        assert!(sandbox.join("lost.ext4").exists());
        assert!(sandbox.join("lost.json").exists());
        let pull = http::Request::post("/images/jobs/pull/")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(r#"{"reference": "alpine:3.20"}"#))
            .unwrap();
        let in_home = crate::endpoints::router().layer(axum::Extension(home));
        let Ok(refused) = tower::ServiceExt::oneshot(in_home, pull).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    }

    /// Who makes a sandbox of a package named by its id, or by its name in the project named by its
    /// id: a member of its project with their token, or one its access lets in -- a token of its issuer's for its audience carrying its claims,
    /// its subject the token's -- from the server's origins or the package's. Refused `401` with
    /// no token or one no one's, `403` with someone's the package does not take, and `404` for
    /// no such package. One let in names no sandbox, and is held to the package's limits.
    #[tokio::test]
    async fn a_package_s_sandbox_is_made_by_its_members_and_whom_its_access_lets_in() {
        use std::time::SystemTime;

        use jsonwebtoken::{Algorithm, EncodingKey, Header};
        use virtx_core::{
            PackageAccess, PackageLimits, PackagePutArgs, PackageSandboxCreateArgs,
            SandboxCreateArgs, SandboxResizeArgs,
        };
        use virtx_uvm::PackageStore;

        use crate::grant::{Grant, Grants, Maker};
        use crate::oidc::tests::{KEY, X, Y};

        let keys = json!({"keys": [{
            "kty": "EC", "crv": "P-256", "kid": "k1", "alg": "ES256", "use": "sig", "x": X, "y": Y,
        }]});
        let served = axum::Router::new().route(
            "/keys",
            axum::routing::get(move || async move { keys.to_string() }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let jwks = format!("http://{}/keys", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, served).await });

        let dir = tempfile::tempdir().unwrap();
        let projects = Arc::new(TcpMembership::new(dir.path()));
        let demo = projects
            .create(&Principal::new("alice"), "demo")
            .await
            .unwrap()
            .id;
        let store = ProjectStore::new(dir.path());
        let access = Access::new(
            vec!["https://allowed.example".to_owned()],
            Arc::new(TokenIsUser(["alice".to_owned(), "bob".to_owned()].into())),
            projects,
            store.clone(),
            Arc::new(store.clone()),
        )
        // Its issuer is served on the loopback.
        .issuers_through(PublicAddresses::new(["127.0.0.1"]).unwrap());
        let home = access.home_of(&demo).await.unwrap().unwrap();
        let mut claims = serde_json::Map::new();
        claims.insert("repository".into(), json!("owner/app"));
        let way = PackageAccess::Jwt {
            issuer: "https://idp.example".into(),
            audience: "app".into(),
            jwks: Some(jwks),
            claims,
        };
        let args = PackagePutArgs::new(SandboxCreateArgs::new("app:1"))
            .access(way.clone())
            .origin("https://app.example")
            .limits(PackageLimits {
                sandboxes: Some(2),
                per_subject: Some(1),
            });
        let packages = PackageStore::new(&store.path(&demo)).unwrap();
        let (package, _) = packages
            .steady()
            .put("app", args, &[], || format!("{demo}.p1"))
            .unwrap();

        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        let signed = |audience: &str, repository: &str| {
            let mut header = Header::new(Algorithm::ES256);
            header.kid = Some("k1".into());
            let claims = json!({
                "iss": "https://idp.example", "aud": audience, "exp": now.as_secs() + 600,
                "sub": "user-1", "repository": repository,
            });
            let key = EncodingKey::from_ec_pem(KEY.as_bytes()).unwrap();
            jsonwebtoken::encode(&header, &claims, &key).unwrap()
        };
        let maker = async |token: Option<&str>, project, origin, named: &str| {
            let headers = headers(token, project, origin);
            let made = access.maker(&headers, named).await;
            made.map(|(_, _, maker)| maker)
                .map_err(|refused| refused.status())
        };
        let id = package.id.as_str();
        let let_in = |subject: &str| Maker::LetIn {
            way: way.clone(),
            subject: subject.into(),
        };
        let member = Ok(Maker::Member {
            user: "alice".into(),
        });

        assert_eq!(maker(Some("alice"), None, None, id).await, member);
        assert_eq!(
            maker(Some("alice"), Some("demo"), None, "app").await,
            member
        );
        let good = signed("app", "owner/app");
        assert_eq!(
            maker(Some(&good), None, None, id).await,
            Ok(let_in("user-1"))
        );
        for origin in ["https://app.example", "https://allowed.example"] {
            assert_eq!(
                maker(Some(&good), None, Some(origin), id).await,
                Ok(let_in("user-1")),
                "{origin}"
            );
        }

        let refused = async |token, origin, named| maker(token, None, origin, named).await.err();
        let forbidden = Some(StatusCode::FORBIDDEN);
        assert_eq!(
            refused(Some("bob"), None, id).await,
            forbidden,
            "someone's, no member"
        );
        let other = signed("app", "owner/other");
        assert_eq!(
            refused(Some(&other), None, id).await,
            forbidden,
            "not its claims"
        );
        assert_eq!(
            refused(Some(&good), Some("https://evil.example"), id).await,
            forbidden
        );
        let unauthorized = Some(StatusCode::UNAUTHORIZED);
        assert_eq!(refused(None, None, id).await, unauthorized, "no one");
        assert_eq!(refused(Some("mallory"), None, id).await, unauthorized);
        let elsewhere = signed("another", "owner/app");
        assert_eq!(
            refused(Some(&elsewhere), None, id).await,
            unauthorized,
            "not its audience"
        );
        let none = format!("{demo}.none");
        assert_eq!(
            refused(None, None, &none).await,
            Some(StatusCode::NOT_FOUND)
        );
        let nobody_s = ProjectId::new();
        let theirs = format!("{nobody_s}.p1");
        assert_eq!(
            refused(None, None, &theirs).await,
            Some(StatusCode::NOT_FOUND),
            "no such project"
        );
        assert!(!store.path(&nobody_s).exists(), "no such project's home");
        let by_id = demo.to_string();
        assert_eq!(
            maker(Some(&good), Some(&by_id), None, "app").await,
            Ok(let_in("user-1")),
            "by name in the project named by its id"
        );
        assert_eq!(
            maker(Some(&good), Some("demo"), None, "app").await.err(),
            unauthorized,
            "by name in the project named by its name, members alone"
        );
        assert_eq!(
            refused(Some(&good), None, "app").await,
            unauthorized,
            "by name in no project named, members alone"
        );

        // One let in names no sandbox, and makes none past the package's limits, with those
        // granted: a member's counted toward none.
        let make = async |subject: &str, name: Option<&str>| {
            let args = PackageSandboxCreateArgs {
                name: name.map(str::to_owned),
                ports: Vec::new(),
            };
            let made = home.make_of(&package, let_in(subject), args).await;
            made.err().map(|refused| refused.status())
        };
        assert_eq!(make("a", Some("dev")).await, Some(StatusCode::BAD_REQUEST));
        let grants = Grants::new(&store.path(&demo)).unwrap();
        let given = |sandbox: &str, maker| Grant {
            sandbox: sandbox.into(),
            package: package.id.clone(),
            maker,
            max: SandboxResizeArgs::default(),
            origins: Vec::new(),
        };
        let alice = Maker::Member {
            user: "alice".into(),
        };
        grants.keep(&given("of-alice", alice)).unwrap();
        grants.keep(&given("of-a", let_in("a"))).unwrap();
        let quota = Some(StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(make("a", None).await, quota, "its own");
        grants.keep(&given("of-c", let_in("c"))).unwrap();
        assert_eq!(make("b", None).await, quota, "all of theirs");
        task.abort();
    }

    /// The sandboxes made of a package are found again by who made them: one let in finds those
    /// of their issuer and subject alone, whichever way in let them in, and a member every one.
    #[tokio::test]
    async fn a_package_s_sandbox_is_found_again_by_who_made_it_alone() {
        use virtx_core::{
            PackageAccess, PackageLimits, PackagePutArgs, PackageSandboxCreateArgs,
            SandboxCreateArgs, SandboxResizeArgs,
        };
        use virtx_uvm::PackageStore;

        use crate::grant::{Grant, Grants, Maker};

        let dir = tempfile::tempdir().unwrap();
        let projects = Arc::new(TcpMembership::new(dir.path()));
        let demo = projects
            .create(&Principal::new("alice"), "demo")
            .await
            .unwrap()
            .id;
        let store = ProjectStore::new(dir.path());
        // Sandboxes held as the home is made, each answered as one not known again.
        let held = store.path(&demo).join("sandbox");
        std::fs::create_dir_all(&held).unwrap();
        for id in [
            "of-a",
            "of-a2",
            "of-a-by-ci",
            "of-a-elsewhere",
            "of-b",
            "of-alice",
        ] {
            std::fs::write(held.join(format!("{id}.ext4")), b"").unwrap();
            std::fs::write(held.join(format!("{id}.json")), "not json").unwrap();
        }
        let access = Access::new(
            Vec::new(),
            Arc::new(TokenIsUser(["alice".to_owned()].into())),
            projects,
            store.clone(),
            Arc::new(store.clone()),
        );
        let home = access.home_of(&demo).await.unwrap().unwrap();
        let packages = PackageStore::new(&store.path(&demo)).unwrap();
        let limited = PackagePutArgs::new(SandboxCreateArgs::new("app:1")).limits(PackageLimits {
            sandboxes: None,
            per_subject: Some(4),
        });
        let (package, _) = packages
            .steady()
            .put("app", limited, &[], || format!("{demo}.p1"))
            .unwrap();
        let other = PackagePutArgs::new(SandboxCreateArgs::new("app:1"));
        let (other, _) = packages
            .steady()
            .put("other", other, &[], || format!("{demo}.p2"))
            .unwrap();
        let way = |issuer: &str, audience: &str| PackageAccess::Jwt {
            issuer: issuer.into(),
            audience: audience.into(),
            jwks: None,
            claims: Default::default(),
        };
        let let_in = |way: &PackageAccess, subject: &str| Maker::LetIn {
            way: way.clone(),
            subject: subject.into(),
        };
        let (app, ci) = (
            way("https://idp.example", "app"),
            way("https://idp.example", "ci"),
        );
        let elsewhere = way("https://other.example", "app");
        let grants = Grants::new(&store.path(&demo)).unwrap();
        let alice = Maker::Member {
            user: "alice".into(),
        };
        for (sandbox, maker) in [
            ("of-a", let_in(&app, "a")),
            ("of-a2", let_in(&app, "a")),
            ("of-a-by-ci", let_in(&ci, "a")),
            ("of-a-elsewhere", let_in(&elsewhere, "a")),
            ("of-b", let_in(&app, "b")),
            ("of-alice", alice.clone()),
        ] {
            let grant = Grant {
                sandbox: sandbox.into(),
                package: package.id.clone(),
                maker,
                max: SandboxResizeArgs::default().vcpus(2),
                origins: vec!["https://app.example".into()],
            };
            grants.keep(&grant).unwrap();
        }

        let found = async |maker: Maker| {
            let found = home.made_of(&package, &maker).await.ok().unwrap();
            found
                .into_iter()
                .map(|sandbox| sandbox.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            found(let_in(&app, "a")).await,
            ["of-a", "of-a-by-ci", "of-a2"],
            "of the same issuer and subject, by any way in"
        );
        assert_eq!(found(let_in(&elsewhere, "a")).await, ["of-a-elsewhere"]);
        assert_eq!(found(let_in(&app, "b")).await, ["of-b"]);
        assert!(
            found(let_in(&app, "alice")).await.is_empty(),
            "a member's is no subject's"
        );
        assert_eq!(
            found(alice).await,
            [
                "of-a",
                "of-a-by-ci",
                "of-a-elsewhere",
                "of-a2",
                "of-alice",
                "of-b"
            ]
        );
        let others = home.made_of(&other, &let_in(&app, "a")).await.ok().unwrap();
        assert!(others.is_empty(), "another package's");

        // "a" of this issuer has three sandboxes: under four, one more is not refused its room,
        // and one of the other issuer's is counted apart.
        let args = PackageSandboxCreateArgs::default();
        let made = home.make_of(&package, let_in(&app, "a"), args).await;
        let status = made.err().map(|refused| refused.status());
        assert_ne!(status, Some(StatusCode::TOO_MANY_REQUESTS));
    }

    /// Homes made only for the projects listed, none for any other.
    struct Only(ProjectStore, Vec<ProjectId>);

    impl Homes for Only {
        fn make<'a>(&'a self, id: &'a ProjectId) -> BoxFuture<'a, anyhow::Result<Option<Home>>> {
            Box::pin(async move {
                if !self.1.contains(id) {
                    return Ok(None);
                }
                self.0.make(id).await
            })
        }
    }

    #[tokio::test]
    async fn a_project_its_homes_make_none_of_is_reached_by_no_request() {
        let dir = tempfile::tempdir().unwrap();
        let projects = Arc::new(TcpMembership::new(dir.path()));
        let alice = Principal::new("alice");
        let kept = projects.create(&alice, "kept").await.unwrap().id;
        let gone = projects.create(&alice, "gone").await.unwrap().id;
        let store = ProjectStore::new(dir.path());
        let access = Access::new(
            Vec::new(),
            Arc::new(TokenIsUser(["alice".to_owned()].into())),
            projects,
            store.clone(),
            Arc::new(Only(store.clone(), vec![kept])),
        );
        let home = async |project| {
            access
                .home(&headers(Some("alice"), Some(project), None))
                .await
        };

        // Made as first reached, and no sooner.
        assert!(access.homes().is_empty());
        let (_, reached) = home("kept").await.unwrap();
        assert!(Arc::ptr_eq(&home("kept").await.unwrap().1, &reached));
        assert_eq!(access.homes().len(), 1);
        assert_eq!(home("gone").await.err(), Some(StatusCode::FORBIDDEN));
        assert!(!store.path(&gone).join("images").exists());
    }

    /// A project's home is reached by its id as a request reaches it, made by whichever comes
    /// first, and none for a project being removed or one its homes make none of.
    #[tokio::test]
    async fn a_project_s_home_is_reached_by_its_id_as_by_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let projects = Arc::new(TcpMembership::new(dir.path()));
        let alice = Principal::new("alice");
        let first = projects.create(&alice, "first").await.unwrap().id;
        let second = projects.create(&alice, "second").await.unwrap().id;
        let none = projects.create(&alice, "none").await.unwrap().id;
        let store = ProjectStore::new(dir.path());
        let access = Access::new(
            Vec::new(),
            Arc::new(TokenIsUser(["alice".to_owned()].into())),
            projects,
            store.clone(),
            Arc::new(Only(store.clone(), vec![first, second])),
        );
        let requested = async |project| {
            let headers = headers(Some("alice"), Some(project), None);
            access.home(&headers).await.unwrap().1
        };

        // By its id first, then by a request: the one home.
        let home = access.home_of(&first).await.unwrap().unwrap();
        assert_eq!(home.root, store.path(&first));
        assert!(Arc::ptr_eq(&requested("first").await, &home));
        // By a request first, then by its id: the one home.
        let home = requested("second").await;
        let by_id = access.home_of(&second).await.unwrap().unwrap();
        assert!(Arc::ptr_eq(&by_id, &home));

        assert!(access.home_of(&none).await.unwrap().is_none());
        assert!(access.close(&first));
        assert!(access.home_of(&first).await.unwrap().is_none());
    }
}
