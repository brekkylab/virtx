use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, bail};
use clap::builder::FalseyValueParser;
use clap::{Args, Subcommand};
use serde_json::json;

use super::provider::{self, Asked, Provider, Tokens};
use super::session::{self, Kept, Session, SignIn};

/// How long an ID token kept has to have left to be given again: more than the minute before
/// it runs out in which an SDK asks for another.
const FRESH_FOR: u64 = 120;

/// Which provider and client a command of signing in is of, where not the one a server names
/// or the one last signed in to. Global, so they go before or after the command.
#[derive(Debug, Args)]
#[command(next_help_heading = "Signing in")]
pub(in crate::cli) struct ProviderArgs {
    /// The OpenID Connect provider: the `issuer` of the server's `oidc`.
    #[arg(long, global = true, env = "VIRTX_OIDC_ISSUER")]
    pub(in crate::cli) issuer: Option<String>,
    /// The client to sign in as: the `client_id` of the server's `oidc`.
    #[arg(long, global = true, env = "VIRTX_OIDC_CLIENT_ID")]
    pub(in crate::cli) client_id: Option<String>,
    /// The client's secret, for a provider that gives its public clients one.
    #[arg(long, global = true, env = "VIRTX_OIDC_CLIENT_SECRET")]
    pub(in crate::cli) client_secret: Option<String>,
}

#[derive(Debug, PartialEq, Subcommand)]
pub(in crate::cli) enum SignInCommand {
    /// Sign in, approving the code shown: unless a session kept still gives a token.
    Login {
        /// The server to sign in to, which says who its provider is.
        url: Option<String>,
        /// What is asked of the provider: `offline_access` for a session that lasts.
        #[arg(long, default_value = "openid email profile offline_access")]
        scope: String,
        /// Sign in again though a session kept still gives a token: as another account, with
        /// another `--scope`, or in place of that session.
        #[arg(long)]
        force: bool,
        /// Show the page to approve the code at without opening it in a browser.
        // An empty value, `0`, `false`, `no` and the like leave it off.
        #[arg(long, env = "VIRTX_NO_BROWSER", value_parser = FalseyValueParser::new())]
        no_browser: bool,
    },
    /// Print an ID token, refreshed.
    Token {
        /// Print `{"token": ..., "expires_in": <seconds>}`, as the SDKs read it.
        #[arg(long)]
        json: bool,
    },
    /// Say who is signed in.
    Whoami,
    /// Sign out, ending the session.
    Logout,
}

/// Run `command` of `provider`, and answer its exit code. Its HTTP blocks, so it runs on no
/// runtime's thread.
pub(in crate::cli) fn run(provider: &ProviderArgs, command: SignInCommand) -> u8 {
    let run = || {
        let dir = session::dir()?;
        let server = match &command {
            SignInCommand::Login { url, .. } => url.as_deref(),
            _ => None,
        };
        let sign_in = sign_in(provider, server, &dir)?;
        let refused = std::env::var_os(http_over_x::TOKEN_REFUSED).is_some();
        match command {
            SignInCommand::Login {
                scope,
                force,
                no_browser,
                ..
            } => login(&dir, &sign_in, &scope, force, opener(no_browser, open)),
            SignInCommand::Token { json } => {
                let kept = token(&dir, &sign_in, refused)?;
                match json {
                    true => {
                        let expires_in = kept.expires_at.saturating_sub(now());
                        println!(
                            "{}",
                            json!({ "token": kept.token, "expires_in": expires_in })
                        );
                    }
                    false => println!("{}", kept.token),
                }
                Ok(())
            }
            SignInCommand::Whoami => {
                let kept = token(&dir, &sign_in, false)?;
                println!("{}", who(&kept.token));
                Ok(())
            }
            SignInCommand::Logout => logout(&dir, &sign_in),
        }
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("virtx: {e:#}");
            1
        }
    }
}

/// The provider `provider` names, or else the one `server` says to sign in to, or else the one
/// last signed in to.
fn sign_in(provider: &ProviderArgs, server: Option<&str>, dir: &Path) -> anyhow::Result<SignIn> {
    let (issuer, client_id) = match (&provider.issuer, &provider.client_id, server) {
        (Some(issuer), Some(client_id), _) => (issuer.clone(), client_id.clone()),
        (None, None, Some(server)) => provider::advertised(server)?
            .with_context(|| format!("{server} names no provider to sign in to"))?,
        (None, None, None) => {
            return session::signed_in(dir)
                .context("not signed in; run virtx login <the server's URL>");
        }
        _ => bail!("a provider is named by both --issuer and --client-id"),
    };
    Ok(SignIn {
        issuer,
        client_id,
        client_secret: provider.client_secret.clone(),
    })
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn discover(sign_in: &SignIn) -> anyhow::Result<Provider> {
    let secret = sign_in.client_secret.as_deref();
    Provider::discover(&sign_in.issuer, &sign_in.client_id, secret)
}

/// Whom `id_token` names, for a person to read.
fn who(id_token: &str) -> String {
    let claims = provider::claims(id_token).unwrap_or_default();
    let named = claims["email"].as_str().or(claims["sub"].as_str());
    named.unwrap_or("?").to_owned()
}

/// Keep what the provider issued as the session's, and give its ID token.
fn keep(session: &Session, tokens: Tokens) -> anyhow::Result<Kept> {
    let token = tokens
        .id_token
        .context("the provider issued no ID token: the scope asked has no `openid`")?;
    let expires_at = provider::claims(&token)?["exp"]
        .as_u64()
        .context("the ID token says not when it runs out")?;
    if let Some(refresh) = &tokens.refresh_token {
        session.keep(refresh)?;
    }
    let kept = Kept { token, expires_at };
    session.keep_id(&kept)?;
    Ok(kept)
}

/// Show a person the `page` to approve `code` on, and `open` the URL it reads as where that is
/// a web page: `http` or `https`. The provider answers the page, and what opens one takes a
/// path, or another scheme's URL, as readily.
fn announce(code: &str, page: &str, open: impl FnOnce(&str)) {
    eprintln!("To sign in, open this page and approve the code {code}:");
    eprintln!();
    eprintln!("    {page}");
    eprintln!();
    match reqwest::Url::parse(page)
        .ok()
        .filter(|page| matches!(page.scheme(), "http" | "https"))
    {
        Some(page) => open(page.as_str()),
        None => {
            eprintln!("virtx did not open it: it is not an http or https page.");
            eprintln!();
        }
    }
}

/// Sign in to `sign_in`'s provider asking for `scope`, the page to approve the code on opened
/// by `open` -- unless the sign-in is not `force`d and the session kept for it, of this issuer,
/// refreshes, as the client and with the secret `sign_in` gives, whatever its ID token has
/// left: that session is kept, the provider the one signed in to.
fn login(
    dir: &Path,
    sign_in: &SignIn,
    scope: &str,
    force: bool,
    open: impl FnOnce(&str),
) -> anyhow::Result<()> {
    // Sessions are named lossily (`http://` as `https://`), so the one kept is this provider's
    // only if its ID token names this issuer.
    let ours = Session::new(dir, sign_in)
        .kept_id()
        .and_then(|kept| provider::claims(&kept.token).ok())
        .is_some_and(|claims| claims["iss"] == sign_in.issuer.as_str());
    if !force
        && ours
        && let Ok(kept) = token(dir, sign_in, true)
    {
        session::keep_sign_in(dir, sign_in)?;
        eprintln!(
            "Already signed in as {}; run virtx login --force to sign in again.",
            who(&kept.token)
        );
        return Ok(());
    }
    let provider = discover(sign_in)?;
    let codes = provider.device(scope)?;
    let page = codes
        .verification_uri_complete
        .as_deref()
        .unwrap_or(&codes.verification_uri);
    announce(&codes.user_code, page, open);

    let mut interval = Duration::from_secs(codes.interval.max(1));
    let deadline = Instant::now() + Duration::from_secs(codes.expires_in);
    while Instant::now() < deadline {
        sleep(interval);
        match provider.ask(&codes.device_code)? {
            Asked::Pending => {}
            Asked::SlowDown => interval += Duration::from_secs(5),
            Asked::Issued(tokens) => {
                let session = Session::new(dir, sign_in);
                let _lock = session.lock()?;
                // Another session's tokens are not this one's to refresh with.
                session.forget()?;
                let kept = keep(&session, tokens)?;
                session::keep_sign_in(dir, sign_in)?;
                eprintln!("Signed in as {}.", who(&kept.token));
                return Ok(());
            }
        }
    }
    bail!("the code expired; run virtx login again")
}

/// An ID token: the one kept while it has more than [`FRESH_FOR`] left, unless `refused`, by a
/// server or by `login`, or else one refreshed from the session kept. All under the lock.
fn token(dir: &Path, sign_in: &SignIn, refused: bool) -> anyhow::Result<Kept> {
    let session = Session::new(dir, sign_in);
    let _lock = session.lock()?;
    if !refused
        && let Some(kept) = session.kept_id()
        && kept.expires_at.saturating_sub(now()) > FRESH_FOR
    {
        return Ok(kept);
    }
    let refresh = session.kept()?.context("not signed in; run virtx login")?;
    match discover(sign_in)?.refresh(&refresh)? {
        Some(tokens) => keep(&session, tokens),
        None => {
            // Kept as it is: under the lock no other run of this replaced it, so the session
            // has ended, and `virtx login` puts a new one in its place.
            let _ = session.forget_id();
            bail!("the session has ended; run virtx login")
        }
    }
}

fn logout(dir: &Path, sign_in: &SignIn) -> anyhow::Result<()> {
    let session = Session::new(dir, sign_in);
    let _lock = session.lock()?;
    // With no session kept there is none to end.
    let revoked = match session.kept()? {
        Some(refresh) => discover(sign_in).and_then(|provider| provider.revoke(&refresh)),
        None => Ok(true),
    };
    // Forgotten here whatever the provider answered.
    session.forget()?;
    session.forget_id()?;
    match revoked {
        Ok(true) => eprintln!("Signed out."),
        Ok(false) => eprintln!(
            "Signed out here; the provider offers no way to end a session, so it ends when it expires."
        ),
        Err(why) => bail!(
            "signed out here, but the provider could not be told to end the session: {why:#}; \
             a copy of its refresh token works until it expires"
        ),
    }
    Ok(())
}

/// `open`, or with `no_browser` an opener that does nothing.
fn opener(no_browser: bool, open: impl FnOnce(&str)) -> impl FnOnce(&str) {
    move |page| {
        if !no_browser {
            open(page);
        }
    }
}

/// Open `url` in the person's browser, if there is one to open it in: the page is printed
/// above for when there is not.
fn open(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    //! Against the fixture where a provider is asked: its server, and the provider that names
    //! to sign in to, which approves a device at the second ask and replaces the refresh token
    //! with each refresh.

    use super::*;

    /// The fixture's server, and the provider it says to sign in to.
    fn fixture() -> (String, SignIn) {
        let url = std::env::var("VIRTX_TEST_URL")
            .expect("VIRTX_TEST_URL is not set: run these under `cargo xtask fixture`");
        let (issuer, client_id) = provider::advertised(&url).unwrap().unwrap();
        let sign_in = SignIn {
            issuer,
            client_id,
            client_secret: None,
        };
        (url, sign_in)
    }

    #[test]
    #[ignore = "against the fixture's provider, as `cargo xtask test` runs it"]
    fn signing_in_keeps_a_session_its_tokens_are_refreshed_from_until_signed_out() {
        let (url, sign_in) = fixture();
        let dir = std::env::temp_dir().join(format!("virtx-cli-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let mut opened = None;
        let open = |page: &str| opened = Some(page.to_owned());
        login(&dir, &sign_in, "openid", false, open).unwrap();
        // The page the provider answered, a web page.
        assert_eq!(opened, Some(format!("{}/approve", sign_in.issuer)));
        assert_eq!(session::signed_in(&dir).unwrap().issuer, sign_in.issuer);

        // The one signing in issued has a minute left: refreshed, and the one after it kept.
        let first = token(&dir, &sign_in, false).unwrap();
        assert_eq!(who(&first.token), "test@example.com");
        assert!(first.expires_at - now() > FRESH_FOR);
        let again = token(&dir, &sign_in, false).unwrap();
        assert_eq!(again.token, first.token);
        // Another client of the provider has a session of its own: none, not signed in as it.
        let another = SignIn {
            client_id: "another".into(),
            ..sign_in.clone()
        };
        let unsigned = token(&dir, &another, false).err().unwrap();
        assert!(unsigned.to_string().contains("not signed in"));
        // The server takes it.
        let listed = reqwest::blocking::Client::new()
            .get(format!("{url}volumes/"))
            .bearer_auth(&first.token)
            .header(
                "virtx-project",
                std::env::var("VIRTX_TEST_PROJECT").unwrap(),
            )
            .send()
            .unwrap();
        assert_eq!(listed.status(), 200);
        // Refused by a server, it is refreshed whatever it has left.
        let renewed = token(&dir, &sign_in, true).unwrap();
        assert_ne!(renewed.token, first.token);

        // Signing out ends the session at the provider too.
        let session = Session::new(&dir, &sign_in);
        let refresh = session.kept().unwrap().unwrap();
        logout(&dir, &sign_in).unwrap();
        assert!(
            discover(&sign_in)
                .unwrap()
                .refresh(&refresh)
                .unwrap()
                .is_none()
        );
        let ended = token(&dir, &sign_in, false).err().unwrap();
        assert!(ended.to_string().contains("not signed in"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Sign out of a session at a provider of the test's own, which answers a revocation with
    /// `status`, or names no endpoint for one where it is `None`.
    fn logout_of(status: Option<u16>) -> anyhow::Result<()> {
        use axum::{Json, Router, http::StatusCode, routing};
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let mut document = json!({ "issuer": issuer, "token_endpoint": format!("{issuer}/token") });
        let mut app = Router::new();
        if let Some(status) = status {
            document["revocation_endpoint"] = json!(format!("{issuer}/revoke"));
            let status = StatusCode::from_u16(status).unwrap();
            app = app.route("/revoke", routing::post(move || async move { status }));
        }
        let app = app.route(
            "/.well-known/openid-configuration",
            routing::get(move || async move { Json(document) }),
        );
        runtime.spawn(async move { axum::serve(listener, app).await });
        signs_out(issuer)
    }

    /// Sign out of a session kept of `issuer`, which leaves none kept whatever comes of it.
    fn signs_out(issuer: String) -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("virtx-cli-out-{}", uuid::Uuid::new_v4()));
        let sign_in = SignIn {
            issuer,
            client_id: "virtx".into(),
            client_secret: None,
        };
        let session = Session::new(&dir, &sign_in);
        session.keep("refresh").unwrap();
        let kept = Kept {
            token: "id".into(),
            expires_at: u64::MAX,
        };
        session.keep_id(&kept).unwrap();
        let said = logout(&dir, &sign_in);
        assert!(session.kept().unwrap().is_none() && session.kept_id().is_none());
        // Nothing is left to end, so nothing is asked.
        logout(&dir, &sign_in).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        said
    }

    #[test]
    fn logout_fails_where_the_provider_did_not_end_the_session() {
        logout_of(Some(200)).unwrap();
        // No endpoint to ask is no failure.
        logout_of(None).unwrap();

        for (said, why) in [
            (logout_of(Some(500)), "/revoke answered 500"),
            (logout_of(Some(400)), "/revoke answered 400"),
            // Nothing listens there.
            (
                signs_out("http://127.0.0.1:1".into()),
                "reading http://127.0.0.1:1/",
            ),
        ] {
            let said = said.unwrap_err().to_string();
            assert!(said.starts_with("signed out here, but"), "{said}");
            assert!(said.contains(why), "{said}");
        }
    }

    #[test]
    #[ignore = "against the fixture's provider, as `cargo xtask test` runs it"]
    fn login_asks_for_no_code_while_a_session_kept_gives_a_token_unless_forced() {
        let (_, sign_in) = fixture();
        let dir = std::env::temp_dir().join(format!("virtx-cli-again-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let session = Session::new(&dir, &sign_in);
        let signs_in = |force| {
            let mut opened = false;
            login(&dir, &sign_in, "openid", force, |_| opened = true).unwrap();
            opened
        };

        assert!(signs_in(false), "the first asks for a code");
        // Each after it refreshes the session, and asks for no code.
        let signed_in = session.kept().unwrap().unwrap();
        // Another provider signed in to since: this one is the one signed in to again.
        let elsewhere = SignIn {
            issuer: "https://idp.invalid".into(),
            ..sign_in.clone()
        };
        session::keep_sign_in(&dir, &elsewhere).unwrap();
        assert!(!signs_in(false), "a session that gives a token is kept");
        assert_eq!(session::signed_in(&dir).unwrap().issuer, sign_in.issuer);
        let refreshed = session.kept().unwrap().unwrap();
        assert_ne!(refreshed, signed_in);

        assert!(signs_in(true), "forced, it signs in again");
        let forced = session.kept().unwrap().unwrap();
        assert_ne!(forced, refreshed);

        // Ended at the provider while the ID token kept has a day left: signed in again.
        assert!(!signs_in(false));
        assert!(session.kept_id().unwrap().expires_at - now() > FRESH_FOR);
        let lasting = session.kept().unwrap().unwrap();
        assert!(discover(&sign_in).unwrap().revoke(&lasting).unwrap());
        assert!(
            signs_in(false),
            "a session ended at the provider is signed in again"
        );
        assert_ne!(session.kept().unwrap().unwrap(), lasting);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An ID token that names `issuer` as its `iss`, as one that provider issued does; its header
    /// is `{}` (`e30`) and its signature none, which nothing here checks.
    fn naming(issuer: &str) -> String {
        claiming(json!({ "iss": issuer }))
    }

    /// An ID token whose claims are `claims`, with the same header and signature as `naming`'s.
    fn claiming(claims: serde_json::Value) -> String {
        use base64::Engine as _;
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        format!("e30.{claims}.x")
    }

    #[test]
    fn who_is_the_email_else_the_sub_else_a_question_mark() {
        for (token, named) in [
            (
                claiming(json!({ "email": "a@example.com", "sub": "u1" })),
                "a@example.com",
            ),
            (claiming(json!({ "sub": "u1" })), "u1"),
            // An `email` that is not a string is passed over.
            (claiming(json!({ "email": 7, "sub": "u1" })), "u1"),
            (claiming(json!({ "name": "A" })), "?"),
            ("not-a-token".to_owned(), "?"),
        ] {
            assert_eq!(who(&token), named, "{token}");
        }
    }

    #[test]
    #[ignore = "against the fixture's provider, as `cargo xtask test` runs it"]
    fn login_sends_no_refresh_token_of_a_session_another_issuer_signed_in_to() {
        let (_, sign_in) = fixture();
        let dir = std::env::temp_dir().join(format!("virtx-cli-issuer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        login(&dir, &sign_in, "openid", false, |_| {}).unwrap();
        // The session kept under the fixture's name is of its issuer over `https`, which is
        // named the same.
        let session = Session::new(&dir, &sign_in);
        let https = sign_in.issuer.replacen("http://", "https://", 1);
        let kept = Kept {
            token: naming(&https),
            expires_at: now() + 3600,
        };
        session.keep_id(&kept).unwrap();
        let theirs = session.kept().unwrap().unwrap();

        let mut opened = false;
        login(&dir, &sign_in, "openid", false, |_| opened = true).unwrap();
        assert!(opened, "a session of another issuer is signed in again");
        // The provider replaces a refresh token it is sent: this one was not sent.
        let refreshed = discover(&sign_in).unwrap().refresh(&theirs).unwrap();
        assert!(refreshed.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sign_in_the_provider_has_not_taken_is_not_kept() {
        let dir = std::env::temp_dir().join(format!("virtx-cli-secret-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // Nothing answers at a `.invalid` name.
        let with_secret = SignIn {
            issuer: "https://idp.invalid".into(),
            client_id: "virtx".into(),
            client_secret: Some("secret".into()),
        };
        session::keep_sign_in(&dir, &with_secret).unwrap();
        let session = Session::new(&dir, &with_secret);
        session.keep("r-kept").unwrap();
        let kept = Kept {
            token: naming(&with_secret.issuer),
            expires_at: now() + 3600,
        };
        session.keep_id(&kept).unwrap();

        let without = SignIn {
            client_secret: None,
            ..with_secret.clone()
        };
        assert!(login(&dir, &without, "openid", false, |_| unreachable!()).is_err());
        let secret = session::signed_in(&dir).unwrap().client_secret;
        assert_eq!(secret, with_secret.client_secret);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "against the fixture's provider, as `cargo xtask test` runs it"]
    fn runs_at_once_refresh_a_session_once_and_share_what_it_gave() {
        let (_, sign_in) = fixture();
        let dir = std::env::temp_dir().join(format!("virtx-cli-at-once-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        login(&dir, &sign_in, "openid", false, |_| {}).unwrap();

        // The one signing in issued has a minute left, so each would refresh it; the provider takes
        // a refresh token once.
        let tokens: Vec<_> = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| token(&dir, &sign_in, false)))
                .collect();
            let ran = runs.into_iter().map(|run| run.join().unwrap());
            ran.map(|kept| kept.unwrap().token).collect()
        });
        assert!(tokens.iter().all(|token| *token == tokens[0]), "{tokens:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_page_to_approve_on_is_opened_only_where_it_is_a_web_page() {
        let device = "https://idp.example/device?user_code=ABCD";
        let local = "http://127.0.0.1:8080/approve";
        for (page, opens) in [
            (device, Some(device)),
            (local, Some(local)),
            // As the URL it was read as.
            (" HTTPS://idp.example/device?user_code=ABCD", Some(device)),
            ("file:///System/Applications/Calculator.app", None),
            ("/System/Applications/Calculator.app", None),
            (r"C:\Windows\System32\calc.exe", None),
            (r"\\files.example\share\setup.exe", None),
            ("ssh://idp.example", None),
            ("-a Calculator", None),
        ] {
            let mut opened = None;
            announce("ABCD", page, |page| opened = Some(page.to_owned()));
            assert_eq!(opened.as_deref(), opens, "{page}");
        }
    }

    #[test]
    fn no_browser_opens_no_page() {
        let page = "https://idp.example/device?user_code=ABCD";
        for no_browser in [false, true] {
            let mut opened = false;
            announce("ABCD", page, opener(no_browser, |_| opened = true));
            assert_eq!(opened, !no_browser);
        }
    }

    #[test]
    #[ignore = "against the fixture's provider, as `cargo xtask test` runs it"]
    fn a_session_the_provider_has_ended_says_to_sign_in_again() {
        let (_, sign_in) = fixture();
        let dir = std::env::temp_dir().join(format!("virtx-cli-ended-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let session = Session::new(&dir, &sign_in);
        session.keep("r-stale").unwrap();
        let ended = token(&dir, &sign_in, false).err().unwrap();
        assert!(ended.to_string().contains("the session has ended"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
