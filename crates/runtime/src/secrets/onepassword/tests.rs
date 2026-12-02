//! Contract tests against a scripted transport that speaks the SDK protocol.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use serde_json::{json, Value};

use super::*;

type Responses = Arc<Mutex<VecDeque<Result<Vec<u8>, TransportError>>>>;

/// Records decoded requests and replays scripted responses.
#[derive(Clone, Default)]
struct Script {
    requests: Arc<Mutex<Vec<Value>>>,
    responses: Responses,
}

impl Script {
    fn reply(&self, success: bool, payload: Value) -> &Self {
        let payload = serde_json::to_vec(&payload).unwrap();
        let body = json!({ "success": success, "payload": payload });
        self.responses
            .lock()
            .unwrap()
            .push_back(Ok(serde_json::to_vec(&body).unwrap()));
        self
    }

    fn fail(&self, error: TransportError) -> &Self {
        self.responses.lock().unwrap().push_back(Err(error));
        self
    }

    /// `(kind, decoded inner payload)` of every request.
    fn requests(&self) -> Vec<(String, Value)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| {
                let payload = base64::engine::general_purpose::STANDARD
                    .decode(request["payload"].as_str().unwrap())
                    .unwrap();
                (
                    request["kind"].as_str().unwrap().to_owned(),
                    serde_json::from_slice(&payload).unwrap(),
                )
            })
            .collect()
    }
}

impl Transport for Script {
    fn send(&self, message: &[u8]) -> Result<Zeroizing<Vec<u8>>, TransportError> {
        let request: Value = serde_json::from_slice(message).unwrap();
        assert_eq!(request["account_name"], "my.1password.com");
        self.requests.lock().unwrap().push(request);
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request")
            .map(Zeroizing::new)
    }
}

fn client(script: &Script) -> DesktopClient {
    DesktopClient::new(Box::new(script.clone()), "my.1password.com".into())
}

#[test]
fn resolve_all_initializes_once_and_maps_each_reference() {
    let script = Script::default();
    script.reply(true, json!(7)).reply(
        true,
        json!({ "individualResponses": {
            "op://Private/GitHub/token": { "content": { "secret": "ghp_x", "itemId": "i", "vaultId": "v" } },
            "op://Private/Missing/token": { "error": { "type": "itemNotFound", "message": "no item Missing" } },
        }}),
    );
    let mut client = client(&script);
    let results = client
        .resolve_all(&[
            "op://Private/GitHub/token",
            "op://Private/Missing/token",
            "op://Private/GitHub/token",
        ])
        .unwrap();
    assert_eq!(
        results["op://Private/GitHub/token"]
            .as_ref()
            .unwrap()
            .expose(),
        "ghp_x"
    );
    let missing = results["op://Private/Missing/token"].as_ref().unwrap_err();
    assert_eq!(missing.kind, SecretErrorKind::NotFound);
    assert!(!missing.to_string().contains("Missing"), "{missing}");

    let requests = script.requests();
    assert_eq!(requests[0].0, "init_client");
    assert_eq!(requests[0].1["integrationName"], "Clipboard Transformer");
    assert_eq!(requests[0].1["programmingLanguage"], "Rust");
    assert_eq!(requests[0].1["sdkVersion"], "0050001");
    assert_eq!(requests[0].1["account_name"], "my.1password.com");
    assert_eq!(requests[1].0, "invoke");
    assert_eq!(requests[1].1["invocation"]["clientId"], 7);
    assert_eq!(
        requests[1].1["invocation"]["parameters"],
        json!({
            "name": "SecretsResolveAll",
            "parameters": { "secret_references": [
                "op://Private/GitHub/token",
                "op://Private/Missing/token",
            ]},
        })
    );

    script.reply(true, json!(null));
    drop(client);
    let requests = script.requests();
    assert_eq!(requests[2], ("release_client".to_owned(), json!(7)));
}

#[test]
fn expired_desktop_session_reinitializes_once_and_retries() {
    let script = Script::default();
    script
        .reply(true, json!(1))
        .reply(
            false,
            json!({ "name": "DesktopSessionExpired", "message": "expired" }),
        )
        .reply(true, json!(2))
        .reply(
            true,
            json!([{ "name": "API_TOKEN", "value": "t", "concealed": true }]),
        );
    let mut client = client(&script);
    let variables = client.environment("01234567").unwrap();
    assert_eq!(variables.len(), 1);
    assert_eq!(variables[0].0, "API_TOKEN");
    assert_eq!(variables[0].1.expose(), "t");
    let requests = script.requests();
    let kinds = requests
        .iter()
        .map(|(kind, _)| kind.as_str())
        .collect::<Vec<_>>();
    assert_eq!(kinds, ["init_client", "invoke", "init_client", "invoke"]);
    assert_eq!(requests[3].1["invocation"]["clientId"], 2);
    assert_eq!(
        requests[3].1["invocation"]["parameters"],
        json!({
            "name": "EnvironmentsListSecrets",
            "parameters": { "environment_name_id": "01234567", "reveal": true },
        })
    );
    script.reply(true, json!(null));
}

#[test]
fn remote_errors_keep_the_name_but_not_the_message() {
    let script = Script::default();
    script
        .reply(true, json!(1))
        .reply(
            false,
            json!({ "name": "RateLimitExceeded", "message": "vault Private is busy" }),
        )
        .reply(true, json!(null));
    let error = client(&script).environment("env").unwrap_err();
    assert_eq!(error.kind, SecretErrorKind::ProviderFailure);
    assert!(error.to_string().contains("RateLimitExceeded"), "{error}");
    assert!(!error.to_string().contains("Private"), "{error}");
}

#[test]
fn init_errors_show_the_message() {
    let script = Script::default();
    script.reply(
        false,
        json!({ "name": "Other", "message": "account not found" }),
    );
    let error = client(&script).environment("env").unwrap_err();
    assert!(error.to_string().contains("account not found"), "{error}");
}

#[test]
fn transport_failures_are_actionable() {
    let script = Script::default();
    script.fail(TransportError::ChannelClosed);
    let error = client(&script).resolve_all(&["op://a/b/c"]).unwrap_err();
    assert_eq!(error.kind, SecretErrorKind::ProviderUnavailable);
    assert!(
        error.to_string().contains("Integrate with other apps"),
        "{error}"
    );
}

#[test]
fn base64_payloads_are_accepted() {
    let script = Script::default();
    let body = json!({
        "success": true,
        "payload": base64::engine::general_purpose::STANDARD.encode(b"5"),
    });
    script
        .responses
        .lock()
        .unwrap()
        .push_back(Ok(serde_json::to_vec(&body).unwrap()));
    script.reply(true, json!([])).reply(true, json!(null));
    assert!(client(&script).environment("env").unwrap().is_empty());
}

#[test]
fn malformed_responses_are_errors_not_panics() {
    let script = Script::default();
    script
        .responses
        .lock()
        .unwrap()
        .push_back(Ok(b"not json".to_vec()));
    let error = client(&script).environment("env").unwrap_err();
    assert_eq!(error.kind, SecretErrorKind::ProviderFailure);
}

#[test]
fn return_codes_follow_the_sdks() {
    let (closed, dropped) = if cfg!(target_os = "macos") {
        (-3, -7)
    } else {
        (-2, -5)
    };
    assert_eq!(
        TransportError::from_return_code(closed),
        TransportError::ChannelClosed
    );
    assert_eq!(
        TransportError::from_return_code(dropped),
        TransportError::ConnectionDropped
    );
    assert_eq!(
        TransportError::from_return_code(-99),
        TransportError::Internal(-99)
    );
}
