use std::ffi::OsString;

use clap::{Parser, Subcommand};

use crate::Client;
use crate::cli::{
    build::{self, BuildArgs},
    inspect::{self, InspectArgs},
    job::Interrupted,
    load::{self, LoadArgs},
    ls::{self, LsArgs},
    prune::{self, PruneArgs},
    pull::{self, PullArgs},
    push::{self, PushArgs},
    rm::{self, RmArgs},
    save::{self, SaveArgs},
    server::{self, ServerArgs},
    sign_in::{ProviderArgs, SignInCommand},
    tag::{self, TagArgs},
};

#[derive(Debug, Parser)]
#[command(
    name = "virtx",
    version,
    about = "Build and manage a virtx server's images, and sign in to its provider"
)]
pub(crate) struct Cli {
    #[command(flatten)]
    server: ServerArgs,

    #[command(flatten)]
    provider: ProviderArgs,

    #[command(subcommand)]
    command: Command,
}

// What each command does, said once for both spellings.
const BUILD: &str = "Build an image from a Dockerfile";
const LS: &str = "List images";
const INSPECT: &str = "Print images as JSON, each by a ref (`name:tag`), image ID or digest";
const RM: &str = "Untag refs (`name:tag`), removing an image with its last ref, or remove \
                  images by image ID or digest with every ref on them";
const PULL: &str = "Pull an image from a registry, tagged as it is named";
const PUSH: &str = "Push an image to the registry its ref names";
const SAVE: &str = "Write an image to an OCI archive";
const LOAD: &str = "Tag the image in an OCI archive, uploading what the server lacks";
const TAG: &str = "Point a ref at an image, moving the ref if it is in use";

#[derive(Debug, Subcommand)]
enum Command {
    /// Manage images: the commands below, as `image <COMMAND>`.
    Image {
        #[command(subcommand)]
        command: ImageCommand,
    },

    #[command(about = BUILD)]
    Build(BuildArgs),

    #[command(about = LS)]
    Images(LsArgs),

    #[command(about = INSPECT)]
    Inspect(InspectArgs),

    #[command(about = RM)]
    Rmi(RmArgs),

    #[command(about = PULL)]
    Pull(PullArgs),

    #[command(about = PUSH)]
    Push(PushArgs),

    #[command(about = TAG)]
    Tag(TagArgs),

    #[command(about = SAVE)]
    Save(SaveArgs),

    #[command(about = LOAD)]
    Load(LoadArgs),

    #[command(flatten)]
    SignIn(SignInCommand),
}

impl Command {
    /// The image command this is, or the command of signing in.
    fn into_image(self) -> Result<ImageCommand, SignInCommand> {
        Ok(match self {
            Command::Image { command } => command,
            Command::Build(args) => ImageCommand::Build(args),
            Command::Images(args) => ImageCommand::Ls(args),
            Command::Inspect(args) => ImageCommand::Inspect(args),
            Command::Rmi(args) => ImageCommand::Rm(args),
            Command::Pull(args) => ImageCommand::Pull(args),
            Command::Push(args) => ImageCommand::Push(args),
            Command::Tag(args) => ImageCommand::Tag(args),
            Command::Save(args) => ImageCommand::Save(args),
            Command::Load(args) => ImageCommand::Load(args),
            Command::SignIn(command) => return Err(command),
        })
    }
}

/// What `virtx` is asked to do: an image command on the server `ServerArgs` reaches, or a
/// command of signing in, of the provider `ProviderArgs` names.
pub(crate) enum Asked {
    Images(ServerArgs, ImageCommand),
    SignIn(ProviderArgs, SignInCommand),
}

/// Read the command line `argv` spells, the program name first; or, printing why, answer clap's
/// exit code: for an argument it could not read, or a `--help`.
pub(crate) fn parse(
    argv: impl IntoIterator<Item = impl Into<OsString> + Clone>,
) -> Result<Asked, u8> {
    let cli = Cli::try_parse_from(argv).map_err(|error| {
        let _ = error.print();
        u8::try_from(error.exit_code()).unwrap_or(2)
    })?;
    Ok(match cli.command.into_image() {
        Ok(command) => Asked::Images(cli.server, command),
        Err(command) => Asked::SignIn(cli.provider, command),
    })
}

#[derive(Debug, PartialEq, Subcommand)]
pub(crate) enum ImageCommand {
    #[command(about = BUILD)]
    Build(BuildArgs),

    #[command(about = LS)]
    Ls(LsArgs),

    #[command(about = INSPECT)]
    Inspect(InspectArgs),

    #[command(about = RM)]
    Rm(RmArgs),

    #[command(about = PULL)]
    Pull(PullArgs),

    #[command(about = PUSH)]
    Push(PushArgs),

    #[command(about = TAG)]
    Tag(TagArgs),

    #[command(about = SAVE)]
    Save(SaveArgs),

    #[command(about = LOAD)]
    Load(LoadArgs),

    /// Remove every image no ref points at and no sandbox uses.
    Prune(PruneArgs),
}

/// Run `command` on the server `server` reaches, and answer the exit code: 0 when done, 1 when it
/// failed, 130 when Ctrl-C cancelled it.
pub(crate) async fn run(server: ServerArgs, command: ImageCommand) -> u8 {
    // Rust starts with SIGPIPE ignored, so `virtx images | head` would fail on the write after
    // `head` exits, where a shell tool ends quietly.
    #[cfg(unix)]
    // SAFETY: `signal` is process-wide and may be called from any thread at any time.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let token = server::token();
    let tokenless = token.is_none() && server::host(&server).is_some();
    match execute(&server, token, command).await {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("virtx: {}", said(&error, tokenless));
            if error.is::<Interrupted>() { 130 } else { 1 }
        }
    }
}

async fn execute(
    server: &ServerArgs,
    token: Option<String>,
    command: ImageCommand,
) -> anyhow::Result<()> {
    let client = server::connect(server, token).await?;
    let done = dispatch(&client, command).await;
    client.close().await;
    done
}

async fn dispatch(client: &Client, command: ImageCommand) -> anyhow::Result<()> {
    match command {
        ImageCommand::Build(args) => build::build(client, args).await,
        ImageCommand::Ls(args) => ls::ls(client, args).await,
        ImageCommand::Inspect(args) => inspect::inspect(client, args).await,
        ImageCommand::Rm(args) => rm::rm(client, args).await,
        ImageCommand::Pull(args) => pull::pull(client, args).await,
        ImageCommand::Push(args) => push::push(client, args).await,
        ImageCommand::Tag(args) => tag::tag(client, args).await,
        ImageCommand::Save(args) => save::save(client, args).await,
        ImageCommand::Load(args) => load::load(client, args).await,
        ImageCommand::Prune(args) => prune::prune(client, args).await,
    }
}

/// What `error` says to a person: its [`report`], a refusal in a registry's shape spelled as its
/// codes and messages, and, where the server refused a request for its credentials (`401` or
/// `403`) and `tokenless`, a host reached without a token, where a token goes.
fn said(error: &anyhow::Error, tokenless: bool) -> String {
    let mut said = spelled(error, |cause| {
        let refusal = cause.downcast_ref::<crate::Error>()?;
        let crate::Error::Refusal { status, body, .. } = refusal else {
            return None;
        };
        let why = registry_errors(body.as_deref()?)?;
        let reason = ::http::StatusCode::from_u16(*status)
            .ok()
            .and_then(|status| status.canonical_reason())
            .unwrap_or("");
        Some(format!("the server answered {status} {reason}: {why}"))
    });
    let unauthorized = error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<crate::Error>())
        .any(|refused| matches!(refused.status(), Some(401 | 403)));
    if tokenless && unauthorized {
        said.push_str(&format!("; set {} to a token or an API key", server::TOKEN));
    }
    said
}

/// The codes and messages of `body`, a registry's `{"errors": [{"code", "message"}]}`, as
/// `CODE message`, joined by `; `: none for a body in any other shape, or with no errors.
fn registry_errors(body: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Errors {
        errors: Vec<ErrorItem>,
    }
    #[derive(serde::Deserialize)]
    struct ErrorItem {
        code: String,
        #[serde(default)]
        message: String,
    }
    let Errors { errors } = serde_json::from_str(body).ok()?;
    let errors: Vec<_> = errors
        .iter()
        .map(|e| format!("{} {}", e.code, e.message).trim().to_owned())
        .collect();
    (!errors.is_empty()).then(|| errors.join("; "))
}

/// The error and its causes, as `cause: cause`, each cause its parent already spells skipped.
pub(crate) fn report(error: &anyhow::Error) -> String {
    spelled(error, |_| None)
}

/// The error and its causes as [`report`] gives them, a cause that `spell` spells as it says.
fn spelled(
    error: &anyhow::Error,
    spell: impl Fn(&(dyn std::error::Error + 'static)) -> Option<String>,
) -> String {
    let mut text = String::new();
    for cause in error.chain() {
        let cause = spell(cause).unwrap_or_else(|| cause.to_string());
        if text.ends_with(&cause) {
            continue;
        }
        if !text.is_empty() {
            text.push_str(": ");
        }
        text.push_str(&cause);
    }
    text
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn parse(args: &[&str]) -> ImageCommand {
        let mut argv = vec!["virtx"];
        argv.extend_from_slice(args);
        Cli::try_parse_from(argv)
            .unwrap()
            .command
            .into_image()
            .unwrap()
    }

    #[test]
    fn the_commands_of_signing_in_are_the_parser_s_and_listed() {
        let help = Cli::try_parse_from(["virtx", "help", "login"]).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        assert!(
            help.to_string()
                .contains("Sign in, approving the code shown")
        );
        let listed = Cli::try_parse_from(["virtx", "--help"])
            .unwrap_err()
            .to_string();
        for command in ["login", "token", "whoami", "logout"] {
            assert!(listed.contains(command), "{command} in --help");
        }
    }

    #[test]
    fn a_provider_is_named_before_or_after_the_command_of_signing_in() {
        for argv in [
            &[
                "virtx",
                "--issuer",
                "https://idp.example",
                "--client-id",
                "virtx",
                "token",
                "--json",
            ][..],
            &[
                "virtx",
                "token",
                "--json",
                "--issuer",
                "https://idp.example",
                "--client-id",
                "virtx",
            ],
        ] {
            let cli = Cli::try_parse_from(argv).unwrap();
            assert_eq!(cli.provider.issuer.as_deref(), Some("https://idp.example"));
            assert_eq!(cli.provider.client_id.as_deref(), Some("virtx"));
            assert_eq!(
                cli.command.into_image().unwrap_err(),
                SignInCommand::Token { json: true }
            );
        }
        let login = Cli::try_parse_from(["virtx", "login", "https://virtx.example"]).unwrap();
        assert!(matches!(
            login.command.into_image(),
            Err(SignInCommand::Login { url: Some(url), force: false, .. })
                if url == "https://virtx.example"
        ));
        let forced = Cli::try_parse_from(["virtx", "login", "--force"]).unwrap();
        assert!(matches!(
            forced.command.into_image(),
            Err(SignInCommand::Login {
                url: None,
                force: true,
                ..
            })
        ));
        let no_browser = Cli::try_parse_from(["virtx", "login", "--no-browser"]).unwrap();
        assert!(matches!(
            no_browser.command.into_image(),
            Err(SignInCommand::Login {
                no_browser: true,
                ..
            })
        ));
    }

    #[test]
    fn build_takes_tag_file_and_context() {
        assert_eq!(
            parse(&[
                "image",
                "build",
                "-t",
                "jq:1",
                "-f",
                "ci/Dockerfile",
                "-q",
                "app"
            ]),
            ImageCommand::Build(BuildArgs {
                secret: Vec::new(),
                tag: "jq:1".into(),
                file: Some("ci/Dockerfile".into()),
                quiet: true,
                path: "app".into(),
            })
        );
        assert_eq!(
            parse(&["image", "build", "-t", "jq"]),
            ImageCommand::Build(BuildArgs {
                secret: Vec::new(),
                tag: "jq".into(),
                file: None,
                quiet: false,
                path: Path::new(".").into(),
            })
        );
        // The server takes no build without a ref to tag it with.
        assert!(Cli::try_parse_from(["virtx", "build", "."]).is_err());
    }

    #[test]
    fn rm_needs_at_least_one_image() {
        assert!(Cli::try_parse_from(["virtx", "image", "rm"]).is_err());
        assert_eq!(
            parse(&["image", "rm", "-f", "a:1", "sha256:ab"]),
            ImageCommand::Rm(RmArgs {
                images: vec!["a:1".into(), "sha256:ab".into()],
                force: true
            })
        );
    }

    #[test]
    fn both_spellings_are_the_same_command() {
        let pairs: [(&[&str], &[&str]); 9] = [
            (
                &["build", "-t", "a:1", "dir"],
                &["image", "build", "-t", "a:1", "dir"],
            ),
            (&["images", "-q"], &["image", "ls", "-q"]),
            (&["inspect", "a:1"], &["image", "inspect", "a:1"]),
            (&["rmi", "-f", "a:1"], &["image", "rm", "-f", "a:1"]),
            (&["pull", "alpine:3.20"], &["image", "pull", "alpine:3.20"]),
            (&["tag", "a:1", "b"], &["image", "tag", "a:1", "b"]),
            (
                &["push", "-u", "me", "a:1"],
                &["image", "push", "-u", "me", "a:1"],
            ),
            (
                &["save", "-o", "a.tar", "a:1"],
                &["image", "save", "-o", "a.tar", "a:1"],
            ),
            (
                &["load", "-i", "a.tar", "-t", "a:1"],
                &["image", "load", "-i", "a.tar", "-t", "a:1"],
            ),
        ];
        for (alias, command) in pairs {
            assert_eq!(parse(alias), parse(command), "{alias:?}");
        }
    }

    #[test]
    fn prune_is_an_image_command_alone() {
        assert_eq!(
            parse(&["image", "prune", "-f"]),
            ImageCommand::Prune(PruneArgs { force: true })
        );
        assert!(Cli::try_parse_from(["virtx", "prune"]).is_err());
    }

    #[test]
    fn a_host_and_a_server_to_start_are_one_or_the_other() {
        let cli = Cli::try_parse_from(["virtx", "-H", "https://x", "images"]).unwrap();
        assert_eq!(cli.server.host.as_deref(), Some("https://x"));
        assert!(
            Cli::try_parse_from(["virtx", "-H", "https://x", "--server", "./s", "images"]).is_err()
        );
    }

    #[test]
    fn a_flag_wins_over_the_environment_and_a_host_over_a_server() {
        // The environment is the process's, so this runs again as a process of its own with
        // the variables set, and checks that the process ran one test: a name that matches
        // none passes.
        const HOST: &str = "https://from-the-environment";
        const PROJECT: &str = "from-the-environment";
        if std::env::var("VIRTX_HOST").as_deref() != Ok(HOST) {
            let ran = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cli::command::tests::a_flag_wins_over_the_environment_and_a_host_over_a_server",
                    "--quiet",
                ])
                .env("VIRTX_HOST", HOST)
                .env("VIRTX_STDIO", "/nonexistent/virtx-stdio")
                .env("VIRTX_PROJECT", PROJECT)
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&ran.stdout);
            assert!(ran.status.success() && said.contains(" 1 passed"), "{said}");
            return;
        }
        let cli = Cli::try_parse_from(["virtx", "images"]).unwrap();
        assert_eq!(server::host(&cli.server).as_deref(), Some(HOST));
        assert_eq!(server::project(&cli.server).as_deref(), Some(PROJECT));
        let cli = Cli::try_parse_from(["virtx", "--project", "demo", "images"]).unwrap();
        assert_eq!(server::project(&cli.server).as_deref(), Some("demo"));
        let cli = Cli::try_parse_from(["virtx", "-H", "https://x", "images"]).unwrap();
        assert_eq!(server::host(&cli.server).as_deref(), Some("https://x"));
        let cli = Cli::try_parse_from(["virtx", "--server", "./s", "images"]).unwrap();
        assert_eq!(server::host(&cli.server), None);
        assert_eq!(cli.server.server.as_deref(), Some(Path::new("./s")));
    }

    #[test]
    fn a_project_is_named_before_or_after_the_command() {
        let before = Cli::try_parse_from(["virtx", "--project", "demo", "pull", "a:1"]).unwrap();
        let after = Cli::try_parse_from(["virtx", "pull", "a:1", "--project", "demo"]).unwrap();
        assert_eq!(before.server, after.server);
        assert_eq!(before.server.project.as_deref(), Some("demo"));
    }

    #[test]
    fn the_server_is_named_before_or_after_the_command() {
        let before = Cli::try_parse_from(["virtx", "--server", "./s", "images"]).unwrap();
        let after = Cli::try_parse_from(["virtx", "images", "--server", "./s"]).unwrap();
        assert_eq!(before.server, after.server);
        assert_eq!(before.server.server.as_deref(), Some(Path::new("./s")));
    }

    #[tokio::test]
    async fn a_host_refusing_a_request_without_a_token_says_where_one_goes() {
        use axum::Router;
        use tokio::net::TcpListener;

        // The hosted registry's `401`, in its own shape, to every request.
        let refuse = async || {
            (
                ::http::StatusCode::UNAUTHORIZED,
                [("content-type", "application/json")],
                r#"{"errors":[{"code":"UNAUTHORIZED","message":"Unauthorized"}]}"#,
            )
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let router = Router::new().fallback(refuse);
        tokio::spawn(async move { axum::serve(listener, router).await });
        let server = ServerArgs {
            host: Some(url),
            project: None,
            server: None,
        };
        let ls = || {
            ImageCommand::Ls(LsArgs {
                digests: false,
                quiet: true,
            })
        };

        let error = execute(&server, None, ls()).await.unwrap_err();
        let message = said(&error, true);
        assert!(
            message.contains("401 Unauthorized")
                && message.contains("UNAUTHORIZED Unauthorized")
                && message.ends_with("; set VIRTX_TOKEN to a token or an API key"),
            "{message}"
        );

        // A token went out, and was refused: the refusal alone.
        let error = execute(&server, Some("vx_sk_x".into()), ls())
            .await
            .unwrap_err();
        let message = said(&error, false);
        assert!(message.contains("UNAUTHORIZED Unauthorized"), "{message}");
        assert!(!message.contains("VIRTX_TOKEN"), "{message}");
    }

    #[test]
    fn a_registry_s_refusal_reads_as_its_codes_and_messages() {
        let refusal = |body: &str| {
            anyhow::Error::new(crate::Error::Refusal {
                retry_after: None,
                status: 401,
                description: "not the server's answer (application/json, 61 bytes)".into(),
                body: Some(body.into()),
            })
            .context("listing")
        };
        let refused = refusal(r#"{"errors":[{"code":"UNAUTHORIZED","message":"Unauthorized"}]}"#);
        assert_eq!(
            said(&refused, false),
            "listing: the server answered 401 Unauthorized: UNAUTHORIZED Unauthorized"
        );
        let two =
            refusal(r#"{"errors":[{"code":"DENIED","message":"no"},{"code":"NAME_UNKNOWN"}]}"#);
        assert_eq!(
            said(&two, false),
            "listing: the server answered 401 Unauthorized: DENIED no; NAME_UNKNOWN"
        );
        // No errors, or another shape: the refusal as the wire read it.
        for body in [r#"{"errors":[]}"#, r#"{"detail":"no"}"#, "<html></html>"] {
            assert_eq!(
                said(&refusal(body), false),
                "listing: the server answered 401 Unauthorized; \
                 not the server's answer (application/json, 61 bytes)"
            );
        }
    }

    #[test]
    fn only_a_refusal_of_credentials_without_a_token_says_where_one_goes() {
        const HINT: &str = "; set VIRTX_TOKEN to a token or an API key";
        let refusal = |status| {
            anyhow::Error::new(crate::Error::Refusal {
                retry_after: None,
                status,
                description: "not the server's answer (text/html, 9 bytes)".into(),
                body: Some("<p>no</p>".into()),
            })
            .context("listing")
        };
        assert_eq!(
            said(&refusal(401), true),
            format!(
                "listing: the server answered 401 Unauthorized; \
                 not the server's answer (text/html, 9 bytes){HINT}"
            )
        );
        let forbidden = anyhow::Error::new(crate::Error::Status(
            403,
            "forbidden: not yours".into(),
            crate::Members::default(),
        ));
        assert!(said(&forbidden, true).ends_with(HINT));
        assert!(!said(&refusal(401), false).contains("VIRTX_TOKEN"));
        assert!(!said(&refusal(404), true).contains("VIRTX_TOKEN"));
        let gone = anyhow::Error::new(crate::Error::Transport("connection reset".into()));
        assert_eq!(said(&gone, true), "connection reset");
    }

    #[test]
    fn a_report_spells_each_cause_once() {
        let error = anyhow::anyhow!("inner").context("outer");
        assert_eq!(report(&error), "outer: inner");
        let repeated = anyhow::anyhow!("no such image").context("removing: no such image");
        assert_eq!(report(&repeated), "removing: no such image");
    }
}
