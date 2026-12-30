//! The client where no request is sent, and over HTTP to the fixture's server.

use virtx::{Auth, Client, Error, Source};

mod common;

#[test]
fn another_library_is_refused() {
    common::open();
    let error = virtx::load("/nonexistent/libvirtx_core").unwrap_err();
    assert!(matches!(error, Error::Library(_)));
    // The one open is opened again without complaint.
    #[cfg(not(feature = "embedded"))]
    virtx::load(common::library()).unwrap();
}

#[test]
fn a_client_over_http_sends_its_token_and_project() {
    common::open();
    let common::Fixture {
        url,
        token,
        project,
        ..
    } = common::fixture();
    let token = Auth::Bearer {
        token: token.clone(),
    };
    let client = Client::connect(url, token, Some(project)).unwrap();
    let volume = client
        .create_volume(Some(&common::unique("over-http")))
        .wait()
        .unwrap();
    let listed = client.list_volume().wait().unwrap();
    assert!(listed.iter().any(|v| v.name() == volume.name()));
    volume.remove().wait().unwrap();

    let anonymous = Client::connect(url, Auth::None, Some(project)).unwrap();
    let refused = anonymous.list_volume().wait().unwrap_err();
    assert_eq!(refused.status(), Some(401), "{refused}");
    assert!(matches!(refused, Error::Status { .. }));
    assert_eq!(refused.body(), None);
}

/// The registry answers with OCI's `errors` instead of the protocol's `error`.
/// A client pointed at it keeps that response separately from its message.
#[test]
fn a_refusal_outside_the_protocol_keeps_its_body() {
    common::open();
    let fixture = common::fixture();
    let registry = format!("{}images/oci/v2/", fixture.url);
    let auth = Auth::Bearer {
        token: fixture.token.clone(),
    };
    let client = Client::connect(registry, auth, Some(&fixture.project)).unwrap();
    let error = client.list_volume().wait().unwrap_err();
    assert_eq!(error.status(), Some(404), "{error}");
    assert_eq!(error.source_kind(), Source::Server);
    assert_eq!(error.written(), None);
    assert_eq!(error.code(), None);
    let body: serde_json::Value = serde_json::from_str(error.body().unwrap()).unwrap();
    assert_eq!(body["errors"][0]["code"], "NAME_UNKNOWN");
    let display = error.to_string();
    assert!(!display.contains("NAME_UNKNOWN"));
    let message: String = match error {
        Error::Status {
            status: 404,
            code: None,
            message,
            written: None,
            ..
        } => message,
        other => panic!("expected an HTTP 404 refusal, got {other:?}"),
    };
    assert_eq!(message, display);
}
