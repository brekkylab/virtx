//! A build, declared: a base and the [`Step`]s over it.

use std::fmt;

use anyhow::Context as _;
use serde::{Deserialize, Deserializer, Serialize};

/// Which spelling of this format a declaration is written in.
///
/// Versions how a build is *written down*, not how it is named: a store digesting this type
/// may change its digest independently, without making either's stored values unreadable.
const FORMAT_VERSION: u32 = 1;

/// A base and the [`Step`]s over it: a declaration only, which each console server builds its
/// own way.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipe {
    /// Serialized first, so a declaration from a newer virtx is refused by version rather than
    /// by whichever member it disagrees on.
    #[serde(rename = "v", deserialize_with = "known_version")]
    version: u32,

    /// The base, as the caller spelled it.
    ///
    /// A document with an empty base is refused on read, as there is no build without one.
    #[serde(deserialize_with = "some_base")]
    pub base: String,

    /// The steps, in the order they will run.
    pub steps: Vec<Step>,
}

impl Recipe {
    /// A declaration over `base`, with no steps yet.
    ///
    /// `base` is spelled as a registry does; an image built from nothing uses `scratch`, as in
    /// a Dockerfile. Prefer a digest to a tag: a store names this build by the declared string,
    /// not what it resolved to, so a moved tag keeps serving the image built before it moved.
    ///
    /// ```
    /// # use virtx_core::{Recipe, Step};
    /// let declared = Recipe::new("alpine:3.20")
    ///     .step("apk add --no-cache jq")
    ///     .step(Step::env("TZ", "UTC"));
    ///
    /// assert_eq!(declared.base, "alpine:3.20");
    /// assert_eq!(declared.steps.len(), 2);
    /// ```
    pub fn new(base: impl Into<String>) -> Self {
        Recipe {
            version: FORMAT_VERSION,
            base: base.into(),
            steps: Vec::new(),
        }
    }

    /// Resolve relative COPY sources on the client, rejecting them without a context.
    pub fn in_context(mut self, context: Option<&std::path::Path>) -> anyhow::Result<Recipe> {
        use std::path::Path;
        for step in &mut self.steps {
            let Step::Copy { from, .. } = step else {
                continue;
            };
            if context.is_none() && Path::new(from.as_str()).is_absolute() {
                continue;
            }
            let context = context.with_context(|| {
                format!("COPY {from}: a relative source needs a build context, not `-`")
            })?;
            anyhow::ensure!(
                !Path::new(from.as_str())
                    .components()
                    .any(|part| part == std::path::Component::ParentDir),
                "COPY {from}: outside the build context"
            );
            let joined = context.join(from.as_str());
            anyhow::ensure!(
                joined.starts_with(context),
                "COPY {from}: outside the build context"
            );
            *from = joined
                .to_str()
                .with_context(|| format!("COPY {}: not UTF-8", joined.display()))?
                .to_owned();
        }
        Ok(self)
    }

    /// A declaration read from what a Dockerfile says.
    ///
    /// Takes text rather than a path, since its origin (a file, a request, a rendered template)
    /// is the caller's business; refusal line numbers point into the text given.
    ///
    /// One stage, and only `FROM`, `RUN`, `ENV`, `WORKDIR` and `COPY`. Anything else is refused
    /// at its line: an image with `CMD` or `USER` is not what this would build, and there is no
    /// side channel to report what was skipped. A `COPY` keeps its source as written: a relative
    /// one is relative to a build context this text does not know, which the caller resolves.
    ///
    /// ```
    /// # use virtx_core::{Recipe, Step};
    /// let declared = Recipe::from_dockerfile("FROM alpine:3.20\nRUN apk add jq\n")?;
    ///
    /// assert_eq!(declared.base, "alpine:3.20");
    /// assert_eq!(declared.steps, [Step::run("apk add jq")]);
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    pub fn from_dockerfile(content: impl AsRef<str>) -> anyhow::Result<Self> {
        // Lines into instructions: comments and blanks dropped, `\` continuations joined. A
        // comment inside a continuation is dropped without ending it, as `docker build` does
        // (annotated package lists rely on it). Collected first so a file ending
        // mid-continuation is one case here, not a second copy of the dispatch below.
        let mut instructions: Vec<(usize, String)> = Vec::new();
        let mut current: Option<(usize, String)> = None;
        for (index, raw) in content.as_ref().lines().enumerate() {
            let trimmed = raw.trim();
            if trimmed.starts_with('#') || (trimmed.is_empty() && current.is_none()) {
                continue;
            }
            let (body, continues) = match trimmed.strip_suffix('\\') {
                Some(body) => (body.trim_end(), true),
                None => (trimmed, false),
            };
            match current.as_mut() {
                Some((_, text)) if !body.is_empty() => {
                    text.push(' ');
                    text.push_str(body);
                }
                Some(_) => {}
                None => current = Some((index + 1, body.to_string())),
            }
            if !continues
                && let Some(instruction) = current.take()
                && !instruction.1.is_empty()
            {
                instructions.push(instruction);
            }
        }
        // Ended mid-continuation: keep it so it is still checked, not silently dropped.
        if let Some(instruction) = current.take() {
            instructions.push(instruction);
        }

        let mut base: Option<String> = None;
        let mut steps: Vec<Step> = Vec::new();
        for (line, text) in instructions {
            let (instruction, rest) = match text.split_once(char::is_whitespace) {
                Some((instruction, rest)) => (instruction.to_uppercase(), rest.trim()),
                None => (text.to_uppercase(), ""),
            };
            match instruction.as_str() {
                "FROM" => {
                    anyhow::ensure!(
                        base.is_none(),
                        "Dockerfile:{line}: a second FROM — this builds one stage only, and a \
                         multi-stage Dockerfile would silently build the last stage over the \
                         wrong base"
                    );
                    anyhow::ensure!(!rest.is_empty(), "Dockerfile:{line}: FROM names no image");
                    anyhow::ensure!(
                        !rest.contains(" AS ") && !rest.contains(" as "),
                        "Dockerfile:{line}: a named stage — this builds one stage only"
                    );
                    base = Some(rest.to_string());
                }
                // No steps before a base. After the `FROM` arm, the one instruction allowed
                // first.
                _ if base.is_none() => anyhow::bail!(
                    "Dockerfile:{line}: {instruction} before any FROM — a build has to start \
                     from a base"
                ),
                "RUN" => {
                    // An empty one would run `sh -c ""` and exit 0, a do-nothing step that
                    // usually means a broken edited continuation, worth reporting.
                    anyhow::ensure!(!rest.is_empty(), "Dockerfile:{line}: RUN names no command");
                    steps.push(
                        run(rest).with_context(|| format!("Dockerfile:{line}: invalid RUN"))?,
                    );
                }
                // One or more `ENV k=v` only. The legacy `ENV k v` is refused rather than
                // guessed at: `ENV JAVA_OPTS -Dfoo=bar` has an `=` in it, but no pair.
                "ENV" => {
                    anyhow::ensure!(!rest.is_empty(), "Dockerfile:{line}: ENV names no variable");
                    // Split on whitespace outside quotes: `ENV MESSAGE="hello world"` is one
                    // pair, not a pair plus a bare `world"`.
                    let mut pairs: Vec<String> = Vec::new();
                    let mut pair = String::new();
                    let mut quote: Option<char> = None;
                    for c in rest.chars() {
                        match quote {
                            Some(q) => {
                                quote = (c != q).then_some(q);
                                pair.push(c);
                            }
                            None if c == '"' || c == '\'' => {
                                quote = Some(c);
                                pair.push(c);
                            }
                            None if c.is_whitespace() => {
                                if !pair.is_empty() {
                                    pairs.push(std::mem::take(&mut pair));
                                }
                            }
                            None => pair.push(c),
                        }
                    }
                    if !pair.is_empty() {
                        pairs.push(pair);
                    }
                    for pair in pairs {
                        let (key, value) = pair.split_once('=').with_context(|| {
                            format!(
                                "Dockerfile:{line}: ENV with a bare word ({pair}) — this reads \
                                 `ENV k=v` only, not the legacy `ENV k v`"
                            )
                        })?;
                        // Strip one matching pair of surrounding quotes only:
                        // `ENV TZ="Asia/Seoul"` loses them, `ENV A=""x""` keeps the inner pair.
                        let value = value
                            .strip_prefix('"')
                            .and_then(|v| v.strip_suffix('"'))
                            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                            .unwrap_or(value);
                        steps.push(Step::env(key, value));
                    }
                }
                "WORKDIR" => {
                    anyhow::ensure!(
                        !rest.is_empty(),
                        "Dockerfile:{line}: WORKDIR names no directory"
                    );
                    steps.push(Step::Workdir(rest.to_string()));
                }
                // One source and one destination, as words or as a JSON array for paths with
                // spaces. No flags: a copy is owned by root and keeps each file's mode.
                "COPY" => {
                    anyhow::ensure!(
                        !rest.starts_with("--"),
                        "Dockerfile:{line}: COPY with a flag — this copies as root, keeping \
                         each file's mode, and takes none"
                    );
                    let words: Vec<String> = match rest.starts_with('[') {
                        true => serde_json::from_str(rest).with_context(|| {
                            format!(
                                "Dockerfile:{line}: COPY's array is not a JSON array of strings"
                            )
                        })?,
                        false => rest.split_whitespace().map(str::to_owned).collect(),
                    };
                    let [from, to] = <[String; 2]>::try_from(words).map_err(|_| {
                        anyhow::anyhow!(
                            "Dockerfile:{line}: COPY takes one source and one destination"
                        )
                    })?;
                    steps.push(Step::Copy { from, to });
                }
                other => anyhow::bail!(
                    "Dockerfile:{line}: {other} is not one of FROM, RUN, ENV, WORKDIR and \
                     COPY, which is all a declaration has"
                ),
            }
        }
        let base = base.context("this Dockerfile has no FROM, so there is no base to build on")?;
        Ok(Recipe::new(base).steps(steps))
    }

    /// One step, after everything declared so far.
    ///
    /// Takes anything convertible into a [`Step`], including a bare command:
    /// `.step("apk add jq")` is a `RUN`.
    pub fn step(mut self, step: impl Into<Step>) -> Self {
        self.steps.push(step.into());
        self
    }

    /// Append every step in `steps`, in order.
    pub fn steps(mut self, steps: impl IntoIterator<Item = impl Into<Step>>) -> Self {
        self.steps.extend(steps.into_iter().map(Into::into));
        self
    }
}

/// Refuse a version this virtx does not speak.
///
/// A missing version is refused too (by serde): it is not one of our declarations, and
/// assuming version 1 would invent its provenance.
fn known_version<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let found = u32::deserialize(d)?;
    if found != FORMAT_VERSION {
        return Err(serde::de::Error::custom(format!(
            "this image is written in format {found}, and this virtx reads {FORMAT_VERSION}"
        )));
    }
    Ok(found)
}

/// Refuse an empty base, which is not a base to build on.
fn some_base<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let base = String::deserialize(d)?;
    if base.is_empty() {
        return Err(serde::de::Error::custom(
            "this image names no base, and there is no build without one",
        ));
    }
    Ok(base)
}

/// A file visible to just one RUN. Its contents travel separately from the recipe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretMount {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

impl SecretMount {
    pub fn path(&self) -> String {
        self.target
            .clone()
            .unwrap_or_else(|| format!("/run/secrets/{}", self.id))
    }
}

fn run(mut command: &str) -> anyhow::Result<Step> {
    let mut mounts = Vec::new();
    while let Some(rest) = command.strip_prefix("--mount=") {
        let (options, tail) = rest
            .split_once(char::is_whitespace)
            .context("missing command")?;
        let (mut kind, mut id, mut target) = (None, None, None);
        for option in options.split(',') {
            let (key, value) = option.split_once('=').context("expected name=value")?;
            let slot = match key {
                "type" => &mut kind,
                "id" => &mut id,
                "target" | "dst" | "destination" => &mut target,
                _ => anyhow::bail!("unknown mount option {key}"),
            };
            anyhow::ensure!(
                slot.replace(value).is_none(),
                "duplicate mount option {key}"
            );
        }
        anyhow::ensure!(kind == Some("secret"), "expected type=secret");
        mounts.push(SecretMount {
            id: id.context("missing secret id")?.into(),
            target: target.map(String::from),
        });
        command = tail.trim_start();
    }
    anyhow::ensure!(
        !command.is_empty() && !command.starts_with("--mount"),
        "expected a RUN command"
    );
    if mounts.is_empty() {
        return Ok(Step::run(command));
    }
    check_mounts(&mounts)?;
    Ok(Step::RunWithSecrets {
        command: command.into(),
        mounts,
    })
}

pub(super) fn check_mounts(mounts: &[SecretMount]) -> anyhow::Result<()> {
    anyhow::ensure!(!mounts.is_empty(), "RUN needs a secret mount");
    let mut paths = std::collections::BTreeSet::new();
    for mount in mounts {
        let id = &mount.id;
        anyhow::ensure!(
            !matches!(id.as_str(), "" | "." | "..")
                && id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
            "invalid secret id"
        );
        let path = mount.path();
        anyhow::ensure!(
            path.starts_with('/')
                && !path.contains(['\0', ','])
                && !path.contains(char::is_whitespace)
                && path[1..]
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".."))
                && !matches!(path.split('/').nth(1), Some("dev" | "sys" | "proc")),
            "invalid secret target {path}"
        );
        anyhow::ensure!(paths.insert(path), "duplicate secret target");
    }
    Ok(())
}

/// One instruction of a build.
///
/// The declared form, not the wire form (where `RUN` becomes an argv prefixed by the
/// accumulated environment and `ENV` becomes nothing), so a build is named by the digest of
/// what it *declares*: identical declarations get the same image.
///
/// Serialized by name (`{"run": …}`, `{"env": {…}}`), not position, so a new variant cannot
/// change what a stored [`Recipe`] means.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    /// A command, run through `sh -c` with the environment accumulated so far.
    Run(String),

    /// A distinct instruction so older servers cannot run it without its files.
    RunWithSecrets {
        command: String,
        mounts: Vec<SecretMount>,
    },

    /// A variable for every later [`Run`](Self::Run) and the built image's config.
    Env { key: String, value: String },

    /// Where later steps run, and the built image's working directory.
    Workdir(String),

    /// The file or directory at `from` on the client,
    /// put at `to` in the image, owned by root and with each file's mode: a file at `to`, or
    /// in it where `to` ends with `/` or is a directory; a directory's contents under `to`.
    /// A relative `to` is under the working directory.
    ///
    /// The client uploads its contents before sending the recipe.
    Copy { from: String, to: String },

    /// The wire form of a COPY after the client has uploaded its source.
    #[serde(untagged)]
    Uploaded { copy: CopyContent },
}

/// A tar in this project's build context store and its destination in the image.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyContent {
    pub digest: String,
    pub to: String,
}

impl Step {
    /// A command, run through `sh -c` with every earlier [`env`](Self::env).
    pub fn run(cmd: impl Into<String>) -> Self {
        Step::Run(cmd.into())
    }

    /// A variable for every later [`run`](Self::run) and the built image's config.
    pub fn env(key: impl Into<String>, value: impl Into<String>) -> Self {
        Step::Env {
            key: key.into(),
            value: value.into(),
        }
    }

    /// Where later steps run, and the built image's working directory.
    pub fn workdir(dir: impl Into<String>) -> Self {
        Step::Workdir(dir.into())
    }

    /// The file or directory at `from` on the client, put at `to` in the image.
    pub fn copy(from: impl Into<String>, to: impl Into<String>) -> Self {
        Step::Copy {
            from: from.into(),
            to: to.into(),
        }
    }
}

/// A bare string is a `RUN`.
///
/// `RUN` is the only instruction that is a single string, so a lone command is unambiguous.
/// Other steps have no conversion; use [`Step::env`], [`Step::workdir`] and [`Step::copy`].
impl From<&str> for Step {
    fn from(command: &str) -> Self {
        Step::run(command)
    }
}

impl From<String> for Step {
    fn from(command: String) -> Self {
        Step::Run(command)
    }
}

impl fmt::Display for Step {
    /// As the Dockerfile instruction, so build progress shows lines the caller recognises.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::RunWithSecrets { command, mounts } => {
                write!(f, "RUN")?;
                for mount in mounts {
                    write!(f, " --mount=type=secret,id={}", mount.id)?;
                    if let Some(target) = &mount.target {
                        write!(f, ",target={target}")?;
                    }
                }
                write!(f, " {command}")
            }
            Step::Run(command) => write!(f, "RUN {command}"),
            Step::Env { key, value } => write!(f, "ENV {key}={value}"),
            Step::Workdir(dir) => write!(f, "WORKDIR {dir}"),
            Step::Uploaded { copy } => write!(f, "COPY {} {}", copy.digest, copy.to),
            Step::Copy { from, to } => write!(f, "COPY {from} {to}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_run_names_its_secret_files_without_their_contents() {
        let line = "RUN --mount=type=secret,id=npm --mount=type=secret,id=key,target=/key install";
        let recipe = Recipe::from_dockerfile(format!("FROM alpine\n{line}")).unwrap();
        assert_eq!(recipe.steps[0].to_string(), line);
        assert_eq!(
            serde_json::to_value(&recipe.steps[0]).unwrap(),
            json!({"run_with_secrets": {"command":"install","mounts":[{"id":"npm"},{"id":"key","target":"/key"}]}})
        );
        for options in [
            "type=cache,id=a",
            "type=secret",
            "type=secret,id=..",
            "type=secret,id=a,id=b",
            "type=secret,id=a,target=/one,destination=/two",
            "type=secret,id=a,target=/../key",
            "type=secret,id=a,target=relative",
            "type=secret,id=a,target=/proc/self/fd/1",
        ] {
            assert!(
                refused(&format!("FROM alpine\nRUN --mount={options} install"))
                    .contains("Dockerfile:2")
            );
        }
    }

    /// Why `content` is refused.
    fn refused(content: &str) -> String {
        Recipe::from_dockerfile(content).unwrap_err().to_string()
    }

    #[test]
    fn a_copy_can_name_the_context_itself_but_not_its_parent() {
        let context = std::env::current_dir().unwrap();
        let outside = context.parent().unwrap().join("outside");
        for (source, allowed) in [
            (".", true),
            ("../outside", false),
            (outside.to_str().unwrap(), false),
        ] {
            let recipe = Recipe::new("scratch").step(Step::copy(source, "/"));
            assert_eq!(recipe.in_context(Some(&context)).is_ok(), allowed);
        }
    }

    #[test]
    fn an_uploaded_copy_names_only_content_and_destination() {
        let step = Step::Uploaded {
            copy: CopyContent {
                digest: "sha256:abc".into(),
                to: "/bin/".into(),
            },
        };
        let json = serde_json::json!({"copy":{"digest":"sha256:abc","to":"/bin/"}});
        assert_eq!(serde_json::to_value(&step).unwrap(), json);
        assert_eq!(serde_json::from_value::<Step>(json).unwrap(), step);
        let ambiguous = serde_json::json!({"copy":{"from":"/a", "digest":"sha256:abc","to":"/b"}});
        assert!(serde_json::from_value::<Step>(ambiguous).is_err());
    }

    #[test]
    fn a_dockerfile_reads_into_its_base_and_its_steps_in_order() {
        let read = Recipe::from_dockerfile(
            "FROM alpine:3.20\nRUN apk add jq\nENV TZ=UTC\nWORKDIR /work\nRUN jq --version\n",
        )
        .unwrap();
        let declared = Recipe::new("alpine:3.20")
            .step("apk add jq")
            .step(Step::env("TZ", "UTC"))
            .step(Step::workdir("/work"))
            .step("jq --version");
        assert_eq!(read, declared);
    }

    #[test]
    fn an_instruction_is_read_in_any_case() {
        let read = Recipe::from_dockerfile("from alpine\nRun true\nworkdir /w").unwrap();
        assert_eq!(
            read,
            Recipe::new("alpine").step("true").step(Step::workdir("/w"))
        );
    }

    #[test]
    fn comments_and_blank_lines_are_dropped_and_continued_lines_joined() {
        let read = Recipe::from_dockerfile(
            "# a comment\n\nFROM alpine\nRUN apk add \\\n    # git, for the clone\n    git \\\n    jq\n",
        )
        .unwrap();
        assert_eq!(read.steps, [Step::run("apk add git jq")]);
    }

    #[test]
    fn a_dockerfile_ending_mid_continuation_is_still_read_whole() {
        assert_eq!(
            refused("FROM alpine\nRUN \\\n"),
            "Dockerfile:2: RUN names no command"
        );
    }

    #[test]
    fn env_takes_each_pair_and_strips_one_pair_of_quotes() {
        let read = Recipe::from_dockerfile(
            "FROM alpine\nENV A=1 MESSAGE=\"hello world\" TZ='Asia/Seoul' B=\"\"x\"\"",
        )
        .unwrap();
        assert_eq!(
            read.steps,
            [
                Step::env("A", "1"),
                Step::env("MESSAGE", "hello world"),
                Step::env("TZ", "Asia/Seoul"),
                Step::env("B", "\"x\""),
            ]
        );
    }

    #[test]
    fn what_a_build_would_not_follow_is_refused_at_its_line() {
        for (content, why) in [
            ("FROM a\nFROM b", "Dockerfile:2: a second FROM"),
            ("FROM a AS build", "Dockerfile:1: a named stage"),
            ("FROM a as build", "Dockerfile:1: a named stage"),
            ("FROM", "Dockerfile:1: FROM names no image"),
            ("RUN true\nFROM a", "Dockerfile:1: RUN before any FROM"),
            ("FROM a\nENV", "Dockerfile:2: ENV names no variable"),
            (
                "FROM a\nENV JAVA_OPTS -Dfoo=bar",
                "Dockerfile:2: ENV with a bare word (JAVA_OPTS)",
            ),
            (
                "FROM a\nWORKDIR",
                "Dockerfile:2: WORKDIR names no directory",
            ),
            (
                "FROM a\nCMD [\"sh\"]",
                "Dockerfile:2: CMD is not one of FROM, RUN, ENV, WORKDIR and COPY",
            ),
            // A continued instruction is at the line it starts on, and those after it count on.
            (
                "FROM a\nRUN a \\\n  b\nUSER me",
                "Dockerfile:4: USER is not one of",
            ),
            (
                "FROM a\nCOPY",
                "Dockerfile:2: COPY takes one source and one destination",
            ),
            (
                "FROM a\nCOPY a",
                "Dockerfile:2: COPY takes one source and one destination",
            ),
            (
                "FROM a\nCOPY a b c",
                "Dockerfile:2: COPY takes one source and one destination",
            ),
            (
                "FROM a\nCOPY --chown=1 a b",
                "Dockerfile:2: COPY with a flag",
            ),
            (
                "FROM a\nCOPY [\"a\", 1]",
                "Dockerfile:2: COPY's array is not",
            ),
            ("# nothing\n", "this Dockerfile has no FROM"),
        ] {
            let refused = refused(content);
            assert!(refused.starts_with(why), "{content:?}: {refused}");
        }
    }

    #[test]
    fn copy_takes_its_source_as_written_and_an_array_for_paths_with_spaces() {
        let read = Recipe::from_dockerfile(
            "FROM a\nCOPY bin/app /usr/local/bin/\nCOPY [\"my dir\", \"/opt/my dir\"]\n",
        )
        .unwrap();
        assert_eq!(
            read.steps,
            [
                Step::copy("bin/app", "/usr/local/bin/"),
                Step::copy("my dir", "/opt/my dir"),
            ]
        );
    }

    #[test]
    fn a_recipe_is_written_with_its_version_and_reads_back_as_it_was() {
        let recipe = Recipe::new("alpine:3.20")
            .step("true")
            .step(Step::env("A", "1"))
            .step(Step::workdir("/w"))
            .step(Step::copy("/src/app", "/app"));
        let written = serde_json::to_value(&recipe).unwrap();
        assert_eq!(
            written,
            json!({
                "v": 1,
                "base": "alpine:3.20",
                "steps": [
                    {"run": "true"},
                    {"env": {"key": "A", "value": "1"}},
                    {"workdir": "/w"},
                    {"copy": {"from": "/src/app", "to": "/app"}},
                ],
            })
        );
        assert_eq!(serde_json::from_value::<Recipe>(written).unwrap(), recipe);
    }

    #[test]
    fn a_recipe_of_another_version_or_none_is_refused() {
        let other = serde_json::from_value::<Recipe>(json!({"v": 2, "base": "a", "steps": []}))
            .unwrap_err()
            .to_string();
        assert!(other.contains("format 2"), "{other}");
        let unversioned = serde_json::from_value::<Recipe>(json!({"base": "a", "steps": []}));
        assert!(unversioned.is_err());
    }

    #[test]
    fn a_recipe_with_an_empty_base_is_refused() {
        let empty = serde_json::from_value::<Recipe>(json!({"v": 1, "base": "", "steps": []}))
            .unwrap_err()
            .to_string();
        assert!(empty.contains("names no base"), "{empty}");
    }

    #[test]
    fn a_step_shows_as_its_dockerfile_instruction() {
        assert_eq!(Step::run("apk add jq").to_string(), "RUN apk add jq");
        assert_eq!(Step::env("TZ", "UTC").to_string(), "ENV TZ=UTC");
        assert_eq!(Step::workdir("/work").to_string(), "WORKDIR /work");
        assert_eq!(
            Step::copy("/src/app", "/app").to_string(),
            "COPY /src/app /app"
        );
        assert_eq!(Step::from(String::from("true")), Step::run("true"));
    }
}
