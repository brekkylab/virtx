//! The client's end of `/projects/` and the members of each project.

use super::{
    ProjectCreateArgs, ProjectListOutputItem, ProjectMemberListOutputItem, ProjectMemberSetArgs,
};
use http_over_x::segment;

use crate::{Client, Error};

/// The path of the project `name` names: a project of the user's by name, or any by its id.
fn project(name: &str) -> String {
    format!("/projects/{}", segment(name))
}

/// Every project the client has a role in.
pub(crate) async fn list(client: &Client) -> Result<Vec<ProjectListOutputItem>, Error> {
    Ok(client.wire().get("/projects/", client.headers()).await?)
}

/// Make a project as `args` says, the client its owner.
pub(crate) async fn create(
    client: &Client,
    args: &ProjectCreateArgs,
) -> Result<ProjectListOutputItem, Error> {
    Ok(client
        .wire()
        .post("/projects/", client.headers(), args)
        .await?)
}

/// The project `name`, with the client's role in it.
pub(crate) async fn get(client: &Client, name: &str) -> Result<ProjectListOutputItem, Error> {
    Ok(client.wire().get(&project(name), client.headers()).await?)
}

/// Delete the project `name` and everything in it.
pub(crate) async fn remove(client: &Client, name: &str) -> Result<(), Error> {
    Ok(client
        .wire()
        .delete(&project(name), client.headers())
        .await?)
}

/// The members of the project `name`.
pub(crate) async fn list_member(
    client: &Client,
    name: &str,
) -> Result<Vec<ProjectMemberListOutputItem>, Error> {
    Ok(client
        .wire()
        .get(&format!("{}/members/", project(name)), client.headers())
        .await?)
}

/// Give `user` the role `args` says in the project `name`.
pub(crate) async fn set_member(
    client: &Client,
    name: &str,
    user: &str,
    args: &ProjectMemberSetArgs,
) -> Result<ProjectMemberListOutputItem, Error> {
    let path = format!("{}/members/{}", project(name), segment(user));
    Ok(client.wire().put(&path, client.headers(), args).await?)
}

/// Take `user`'s role in the project `name` away.
pub(crate) async fn remove_member(client: &Client, name: &str, user: &str) -> Result<(), Error> {
    Ok(client
        .wire()
        .delete(
            &format!("{}/members/{}", project(name), segment(user)),
            client.headers(),
        )
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The path of a project is `/projects/` and its name, encoded as one segment: a name of
    /// letters, digits, `.`, `_` and `-` as it is, a space or a slash in it percent-encoded.
    #[test]
    fn a_project_path_is_its_name_as_one_segment() {
        assert_eq!(project("demo"), "/projects/demo");
        assert_eq!(project("team_a.v2"), "/projects/team_a.v2");
        assert_eq!(
            project("0f3c9a7e-2b1d-4c5e-8f6a-9b0c1d2e3f4a"),
            "/projects/0f3c9a7e-2b1d-4c5e-8f6a-9b0c1d2e3f4a"
        );
        assert_eq!(project("a b"), "/projects/a%20b");
        assert_eq!(project("a/b"), "/projects/a%2Fb");
    }
}
