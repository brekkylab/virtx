//! COPY uploads are project-local and immutable. A build holds its inputs from
//! admission through its last step, including time spent pulling the base.

use std::{fs::File, io::Write, path::PathBuf, time::SystemTime};

use axum::{
    body::{Body, to_bytes},
    http::{Method, StatusCode},
};
use sha2::{Digest as _, Sha256};
use virtx_core::{MAX_COPY_BYTES, Step};

use super::{Error, Result, Store, write_atomically};
use crate::lock::Locked;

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
    pub async fn copy_context(&self, method: Method, digest: String, body: Body) -> StatusCode {
        let Some(path) = self.context_path(&digest) else {
            return StatusCode::BAD_REQUEST;
        };
        // Bound the number of full tar bodies in memory, including those waiting
        // for the store lock. HEAD needs no slot.
        static UPLOADS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        let upload = if method == Method::PUT {
            let permit = UPLOADS.acquire().await.expect("the upload pool stays open");
            let Ok(bytes) = to_bytes(body, MAX_COPY_BYTES).await else {
                return StatusCode::PAYLOAD_TOO_LARGE;
            };
            Some((bytes, permit))
        } else {
            None
        };
        let store = self.clone();
        let answer = tokio::task::spawn_blocking(move || -> Result<StatusCode> {
            if let Some((bytes, _)) = &upload
                && format!("sha256:{:x}", Sha256::digest(bytes)) != digest
            {
                return Ok(StatusCode::BAD_REQUEST);
            }
            let _change = store.change()?;
            if path.is_file() {
                File::options()
                    .write(true)
                    .open(path)
                    .and_then(|file| file.set_modified(SystemTime::now()))
                    .map_err(|e| Error::io("renewing a COPY context", e))?;
                return Ok(StatusCode::NO_CONTENT);
            }
            let Some((bytes, _permit)) = upload else {
                return Ok(StatusCode::NOT_FOUND);
            };
            write_atomically(&path, |file| {
                file.write_all(&bytes)
                    .map_err(|e| Error::io("writing a COPY context", e))
            })?;
            Ok(StatusCode::CREATED)
        })
        .await;
        match answer {
            Ok(Ok(status)) => status,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}
