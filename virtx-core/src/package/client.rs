//! The client's end of `/packages/` and the sandboxes made of each.

use http_over_x::segment;

use super::{Package, PackagePutArgs, PackageSandboxCreateArgs};
use crate::{Client, Error, Sandbox};

/// The path of the package `package` names: by its id, or its name in the project set.
fn package(package: &str) -> String {
    format!("/packages/{}", segment(package))
}

/// Every package in the project.
pub(crate) async fn list(client: &Client) -> Result<Vec<Package>, Error> {
    Ok(client.wire().get("/packages/", client.headers()).await?)
}

/// Keep `args` as the package `name`, made or replaced in whole.
pub(crate) async fn put(
    client: &Client,
    name: &str,
    args: &PackagePutArgs,
) -> Result<Package, Error> {
    Ok(client
        .wire()
        .put(&package(name), client.headers(), args)
        .await?)
}

/// The package `name` names.
pub(crate) async fn get(client: &Client, name: &str) -> Result<Package, Error> {
    Ok(client.wire().get(&package(name), client.headers()).await?)
}

/// Remove the package `name` names, leaving the sandboxes made of it.
pub(crate) async fn remove(client: &Client, name: &str) -> Result<(), Error> {
    Ok(client
        .wire()
        .delete(&package(name), client.headers())
        .await?)
}

/// Make a sandbox of the package `name` names, as `args` says.
pub(crate) async fn create_sandbox(
    client: &Client,
    name: &str,
    args: &PackageSandboxCreateArgs,
) -> Result<Sandbox, Error> {
    let path = format!("{}/sandboxes/", package(name));
    Ok(client.wire().post(&path, client.headers(), args).await?)
}

/// The sandboxes made of the package `name` names that the client made.
pub(crate) async fn list_sandbox(client: &Client, name: &str) -> Result<Vec<Sandbox>, Error> {
    let path = format!("{}/sandboxes/", package(name));
    Ok(client.wire().get(&path, client.headers()).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The path of a package is `/packages/` and its name, encoded as one segment: a name of
    /// letters, digits, `.`, `_` and `-` as it is, a space or a slash in it percent-encoded.
    #[test]
    fn a_package_path_is_its_name_as_one_segment() {
        assert_eq!(package("demo"), "/packages/demo");
        assert_eq!(package("base_1.2"), "/packages/base_1.2");
        assert_eq!(
            package("0f3c9a7e-2b1d-4c5e-8f6a-9b0c1d2e3f4a"),
            "/packages/0f3c9a7e-2b1d-4c5e-8f6a-9b0c1d2e3f4a"
        );
        assert_eq!(package("a b"), "/packages/a%20b");
        assert_eq!(package("a/b"), "/packages/a%2Fb");
    }
}
