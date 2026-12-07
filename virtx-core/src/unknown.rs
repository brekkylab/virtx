//! Members a type does not know. What a server answers is read past them, so one that adds a
//! member leaves its clients reading the rest: the types a package is made of take them. What a
//! caller sends is refused for one, as a typo would be, where it comes in: a server's request
//! body, and the C ABI's arguments.

use serde::de::DeserializeOwned;
use serde_ignored::Path;

/// The first member of `json` that reading it as a `T` passes over, named by its path, as
/// `sandbox.volumes[0].mode`. `None` for JSON that is no `T`, whose failure is told where it is
/// read.
pub fn unknown_member<T: DeserializeOwned>(json: &[u8]) -> Option<String> {
    let mut first = None;
    let mut reader = serde_json::Deserializer::from_slice(json);
    let read = serde_ignored::deserialize::<_, _, T>(&mut reader, |path| {
        first.get_or_insert_with(|| named(&path));
    });
    read.ok().and(first)
}

fn named(path: &Path) -> String {
    match path {
        Path::Root => String::new(),
        Path::Seq { parent, index } => format!("{}[{index}]", named(parent)),
        Path::Map { parent, key } => match named(parent) {
            parent if parent.is_empty() => key.clone(),
            parent => format!("{parent}.{key}"),
        },
        Path::Some { parent }
        | Path::NewtypeStruct { parent }
        | Path::NewtypeVariant { parent } => named(parent),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PackageAccess, PackagePutArgs, SandboxResizeArgs};

    /// A member passed over is named by its path, inside a list and a way in as well; JSON with
    /// none, or that is no such type, names none.
    #[test]
    fn a_member_passed_over_is_named_by_its_path() {
        let put = |json: &str| unknown_member::<PackagePutArgs>(json.as_bytes());
        let sandbox = r#""sandbox": {"image": {"type": "tag", "tag": "app:1"}"#;
        assert_eq!(put(&format!("{{{sandbox}}}}}")), None);
        assert_eq!(
            put(&format!(
                r#"{{{sandbox}, "volumes": [{{"volume": "v", "path": "/v", "mode": 1}}]}}}}"#
            )),
            Some("sandbox.volumes[0].mode".into())
        );
        assert_eq!(
            put(&format!(
                r#"{{{sandbox}}}, "limits": {{"per_subjet": 1}}}}"#
            )),
            Some("limits.per_subjet".into())
        );
        let jwt = r#""type": "jwt", "issuer": "https://idp.example", "audience": "app""#;
        assert_eq!(
            put(&format!(
                r#"{{{sandbox}}}, "access": [{{{jwt}, "subject": "a"}}]}}"#
            )),
            Some("access[0].subject".into())
        );
        assert_eq!(put(r#"{"max": {"cpus": 2}}"#), None, "no package");
        assert_eq!(
            unknown_member::<Option<SandboxResizeArgs>>(br#"{"cpus": 2}"#),
            Some("cpus".into())
        );
        assert_eq!(
            unknown_member::<PackageAccess>(br#"{"type": "public", "realm": "r"}"#),
            Some("realm".into()),
            "of a type no client knows"
        );
    }
}
