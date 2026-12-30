//! COPY uploads are project-local and immutable. A build holds its inputs from
//! admission through its last step, including time spent pulling the base.

use std::{
    fs::File,
    path::PathBuf,
    time::{Duration, SystemTime},
};

use axum::{
    body::Body,
    http::{Method, StatusCode},
};
use sha2::{Digest as _, Sha256};
use virtx_core::{MAX_COPY_BYTES, Step};

use super::Store;
use crate::lock::Locked;
use futures_util::StreamExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::time::{Instant, timeout_at};

pub struct Contexts(Vec<Locked>);

impl Store {
    pub(crate) fn context_path(&self, digest: &str) -> Option<PathBuf> {
        let hex = digest.strip_prefix("sha256:")?;
        (hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then(|| self.root.join("context/sha256").join(format!("{hex}.tar")))
    }

    pub async fn hold_contexts(&self, steps: &[Step]) -> anyhow::Result<Contexts> {
        let mut paths = std::collections::HashSet::new();
        for step in steps {
            if let Step::Uploaded { copy } = step {
                paths.insert(
                    self.context_path(&copy.digest)
                        .ok_or_else(|| anyhow::anyhow!("invalid COPY digest"))?,
                );
            }
        }
        let store = self.clone();
        let mut held = Contexts(Vec::new());
        if paths.is_empty() {
            return Ok(held);
        }
        tokio::task::spawn_blocking(move || {
            let _change = store.change()?;
            for path in paths {
                let file = File::open(path).map_err(|_| anyhow::anyhow!("missing COPY context"))?;
                file.lock_shared()?;
                held.0.push(Locked::new(file));
            }
            Ok(held)
        })
        .await?
    }

    /// HEAD renews the upload's grace period so it can be reused by the next build.
    pub async fn copy_context(
        &self,
        method: Method,
        digest: String,
        body: Body,
    ) -> Result<StatusCode, Failure> {
        let path = self.context_path(&digest).ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "invalid",
                "invalid COPY digest".into(),
            )
        })?;
        let upload = if method == Method::PUT {
            // Each project has its own slots. HEAD never waits behind a body.
            let permit = self
                .uploads
                .clone()
                .acquire_owned()
                .await
                .expect("the upload pool stays open");
            let dir = self.root.join("context/sha256");
            let part = tokio::task::spawn_blocking(move || {
                let part = tempfile::Builder::new().suffix(".part").tempfile_in(dir)?;
                part.as_file().lock()?;
                Ok::<_, std::io::Error>(part.into_parts())
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            let (file, name) = part;
            let mut file = tokio::fs::File::from_std(file);
            receive(body, &mut file, &digest).await?;
            Some((name, file.into_std().await, permit))
        } else {
            None
        };
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let _change = store.change().map_err(internal)?;
            if path.try_exists().map_err(internal)? {
                File::options()
                    .write(true)
                    .open(path)
                    .and_then(|file| file.set_modified(SystemTime::now()))
                    .map_err(internal)?;
                return Ok(StatusCode::NO_CONTENT);
            }
            let Some((name, file, _permit)) = upload else {
                return Ok(StatusCode::NOT_FOUND);
            };
            drop(file);
            name.persist(path).map_err(internal)?;
            Ok(StatusCode::CREATED)
        })
        .await
        .map_err(internal)?
    }
}

type Failure = (StatusCode, &'static str, String);

fn internal(error: impl std::fmt::Display) -> Failure {
    eprintln!("storing a COPY context: {error}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "could not store the COPY context".into(),
    )
}

/// Give each nonempty chunk its own deadline. An empty frame is no progress.
async fn receive(body: Body, file: &mut tokio::fs::File, digest: &str) -> Result<(), Failure> {
    const IDLE: Duration = Duration::from_secs(30);
    let mut until = Instant::now() + IDLE;
    let mut stream = body.into_data_stream();
    let mut remaining = MAX_COPY_BYTES;
    let mut hash = Sha256::new();
    while let Some(chunk) = timeout_at(until, stream.next()).await.map_err(|_| {
        (
            StatusCode::REQUEST_TIMEOUT,
            "timeout",
            "COPY upload made no progress for 30 seconds".into(),
        )
    })? {
        let chunk = chunk.map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                "invalid",
                format!("reading COPY upload: {e}"),
            )
        })?;
        if chunk.is_empty() {
            continue;
        }
        remaining = remaining.checked_sub(chunk.len()).ok_or_else(|| {
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                "COPY exceeds 512 MiB, split the source into smaller COPY steps".into(),
            )
        })?;
        hash.update(&chunk);
        file.write_all(&chunk).await.map_err(internal)?;
        until = Instant::now() + IDLE;
    }
    if format!("sha256:{:x}", hash.finalize()) != digest {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid",
            "COPY digest does not match the upload".into(),
        ));
    }
    file.flush().await.map_err(internal)
}
