//! A volume, and the client its requests go through.

use virtx_core::{FileRoot, RemoteSource, VolumeListOutputItem as VolumeInfo, VolumeSource};

use crate::{Call, Client, files};

/// A volume the server holds, as making it or asking for it answered, and the client that
/// reaches it: its files, through [`Files`](crate::Files), and the sources in it.
///
/// Cloning holds the same client once more. Dropping it leaves the volume as it is; it goes
/// with [`remove`](Self::remove).
#[derive(Clone)]
pub struct Volume {
    client: Client,
    info: VolumeInfo,
}

impl Volume {
    pub(crate) fn new(client: Client, info: VolumeInfo) -> Volume {
        Volume { client, info }
    }

    /// The client its requests go through.
    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn name(&self) -> &str {
        &self.info.name
    }

    /// What the server answered about it: its size, as it was then.
    pub fn info(&self) -> &VolumeInfo {
        &self.info
    }

    /// The sources in it, without their credentials.
    pub fn sources(&self) -> Call<Vec<VolumeSource>> {
        self.client.list_volume_source(&self.info.name)
    }

    /// Add `source` at `path` in it, a directory the source creates.
    pub fn add_source(&self, path: impl AsRef<str>, source: RemoteSource) -> Call<VolumeSource> {
        self.client
            .create_volume_source(&self.info.name, path, source)
    }

    /// Take away the source at `path`, leaving what it reaches as it is.
    pub fn remove_source(&self, path: impl AsRef<str>) -> Call<()> {
        self.client.remove_volume_source(&self.info.name, path)
    }

    /// Delete it and everything in it.
    pub fn remove(&self) -> Call<()> {
        self.client.remove_volume(&self.info.name)
    }
}

impl files::sealed::Root for Volume {
    fn client(&self) -> &Client {
        &self.client
    }

    fn root(&self) -> FileRoot {
        FileRoot::Volume(self.info.name.clone())
    }
}

impl std::fmt::Debug for Volume {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Volume").field(&self.info).finish()
    }
}
