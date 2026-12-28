use std::fmt;

use serde::{Deserialize, Serialize};

/// What a source in a volume reaches, and the credentials to reach it.
///
/// A refresh token is taken, not minted: the consent round trip belongs to whatever set the
/// source up. Where each service is reached is the server's own setting, never a request's,
/// since a token endpoint is sent the client secret.
///
/// As JSON:
///
/// ```text
/// {"type": "notion", "api_key": "..."}
/// {"type": "gdrive", "client_id": "...", "client_secret": "...", "refresh_token": "..."}
/// {"type": "onedrive", "client_id": "...", "refresh_token": "..."}
/// ```
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RemoteSource {
    /// The pages a Notion integration can reach.
    Notion { api_key: String },

    /// A Google Drive.
    Gdrive {
        client_id: String,
        client_secret: String,
        refresh_token: String,
    },

    /// A OneDrive. `client_secret` is for a confidential app; a public one, as a personal
    /// account's usually is, has none.
    Onedrive {
        client_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_secret: Option<String>,
        refresh_token: String,
    },
}

impl RemoteSource {
    pub fn source_type(&self) -> SourceType {
        match self {
            Self::Notion { .. } => SourceType::Notion,
            Self::Gdrive { .. } => SourceType::Gdrive,
            Self::Onedrive { .. } => SourceType::Onedrive,
        }
    }
}

/// Only the type: a credential has no place in a log.
impl fmt::Debug for RemoteSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteSource")
            .field("type", &self.source_type())
            .field("credentials", &"[redacted]")
            .finish()
    }
}

/// A [`RemoteSource`]'s type, without its credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceType {
    Notion,
    Gdrive,
    Onedrive,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_reads_as_its_type_and_its_credentials_stay_out_of_debug() {
        let sources = [
            (
                r#"{"type": "notion", "api_key": "secret"}"#,
                SourceType::Notion,
            ),
            (
                r#"{"type": "gdrive", "client_id": "i", "client_secret": "secret", "refresh_token": "secret"}"#,
                SourceType::Gdrive,
            ),
            (
                r#"{"type": "onedrive", "client_id": "i", "refresh_token": "secret"}"#,
                SourceType::Onedrive,
            ),
        ];
        for (json, source_type) in sources {
            let source: RemoteSource = serde_json::from_str(json).unwrap();
            assert_eq!(source.source_type(), source_type);
            assert!(!format!("{source:?}").contains("secret"), "{json}");
        }
    }

    #[test]
    fn a_onedrive_source_without_a_secret_is_written_without_one() {
        let source = RemoteSource::Onedrive {
            client_id: "i".into(),
            client_secret: None,
            refresh_token: "r".into(),
        };
        assert_eq!(
            serde_json::to_value(&source).unwrap(),
            serde_json::json!({"type": "onedrive", "client_id": "i", "refresh_token": "r"})
        );
    }

    #[test]
    fn a_source_with_what_its_type_does_not_take_is_refused() {
        for json in [
            r#"{"type": "notion", "api_key": "k", "client_id": "i"}"#,
            r#"{"type": "dropbox", "token": "t"}"#,
            r#"{"type": "gdrive", "client_id": "i"}"#,
        ] {
            assert!(
                serde_json::from_str::<RemoteSource>(json).is_err(),
                "{json}"
            );
        }
    }
}
