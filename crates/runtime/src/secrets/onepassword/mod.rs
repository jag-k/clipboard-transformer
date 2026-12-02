//! 1Password provider over the desktop app's SDK IPC transport.
//!
//! This is a Rust port of the desktop transport shared by the official
//! MIT-licensed 1Password SDKs. It follows `onepassword-sdk-go` v0.5.0
//! (`internal/shared_lib_core*.go`, `client_builder.go`) and
//! `onepassword-sdk-python` v0.5.0 (`desktop_core.py`). The ABI and protocol
//! are not a published contract: re-check those files before each release that
//! touches this module.
//!
//! The 1Password app authorizes the process that loaded its library, so the
//! prompt names Clipboard Transformer. No password, token, or `op` CLI is
//! involved. Errors keep only 1Password's error *names* and reference error
//! *types*, never its messages, which may echo vault or item names.

mod native;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use base64::Engine as _;
use serde::Deserialize;
use serde_json::json;
use zeroize::Zeroizing;

use super::{SecretError, SecretErrorKind, SecretValue};

/// The SDKs refuse requests above this size.
const MESSAGE_LIMIT: usize = 50 * 1024 * 1024;
const INTEGRATION_NAME: &str = "Clipboard Transformer";
/// The protocol version this port speaks: the build number of the ported
/// `onepassword-sdk-go` v0.5.0 (`internal/release/version-build`). 1Password
/// rejects a client whose `sdkVersion` is not a known SDK build.
const PORTED_SDK_BUILD: &str = "0050001";

/// Sends one request to the desktop app and returns its raw response.
pub(crate) trait Transport: Send + Sync {
    fn send(&self, message: &[u8]) -> Result<Zeroizing<Vec<u8>>, TransportError>;
}

/// A non-zero return code or a missing library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TransportError {
    /// The library could not be found or loaded.
    Unavailable(&'static str),
    /// "Integrate with other apps" is off, or the channel closed.
    ChannelClosed,
    /// The app dropped the connection, usually because it is not running.
    ConnectionDropped,
    /// Any other return code.
    Internal(i32),
}

impl TransportError {
    /// Maps a non-zero return code exactly as the official SDKs do.
    fn from_return_code(code: i32) -> Self {
        let (closed, dropped) = if cfg!(target_os = "macos") {
            (-3, -7)
        } else {
            (-2, -5)
        };
        match code {
            code if code == closed => Self::ChannelClosed,
            code if code == dropped => Self::ConnectionDropped,
            code => Self::Internal(code),
        }
    }

    fn into_secret_error(self) -> SecretError {
        let context = match self {
            Self::Unavailable(reason) => reason.to_owned(),
            Self::ChannelClosed => {
                "turn on Settings > Developer > Integrate with other apps in 1Password".to_owned()
            }
            Self::ConnectionDropped => "1Password closed the connection; make sure the app is \
                 running and Settings > Developer > Integrate with other apps is on"
                .to_owned(),
            Self::Internal(code) => format!("1Password returned code {code}"),
        };
        SecretError::with_context(SecretErrorKind::ProviderUnavailable, context)
    }
}

/// Why a single call failed.
#[derive(Debug)]
enum CallError {
    Transport(TransportError),
    /// `success: false`. Holds 1Password's error name when it has one, and,
    /// only for `init_client`, its message.
    Remote {
        name: Option<String>,
        message: Option<String>,
    },
    Malformed,
}

impl CallError {
    fn is_session_expired(&self) -> bool {
        matches!(self, Self::Remote { name: Some(name), .. } if name == "DesktopSessionExpired")
    }

    fn into_secret_error(self) -> SecretError {
        match self {
            Self::Transport(error) => error.into_secret_error(),
            Self::Malformed => SecretError::with_context(
                SecretErrorKind::ProviderFailure,
                "unexpected response from the 1Password desktop app",
            ),
            Self::Remote { name, message } => {
                let context = match (name, message) {
                    (_, Some(message)) => format!("1Password: {message}"),
                    (Some(name), None) => format!("1Password: {name}"),
                    (None, None) => "1Password returned an error".to_owned(),
                };
                SecretError::with_context(SecretErrorKind::ProviderFailure, context)
            }
        }
    }
}

#[derive(Deserialize)]
struct RawResponse {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    payload: Payload,
}

/// Python and JavaScript read the response payload as an array of byte
/// values; Go also accepts a base64 string. Accept both.
#[derive(Deserialize, Default)]
#[serde(untagged)]
enum Payload {
    Bytes(Vec<u8>),
    Base64(String),
    #[default]
    Missing,
}

impl Payload {
    fn into_bytes(self) -> Option<Zeroizing<Vec<u8>>> {
        match self {
            Self::Bytes(bytes) => Some(Zeroizing::new(bytes)),
            Self::Base64(text) => {
                let text = Zeroizing::new(text);
                base64::engine::general_purpose::STANDARD
                    .decode(text.as_bytes())
                    .ok()
                    .map(Zeroizing::new)
            }
            Self::Missing => None,
        }
    }
}

#[derive(Deserialize)]
struct RemoteError {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

/// A desktop-app client for one account.
pub(crate) struct DesktopClient {
    transport: Box<dyn Transport>,
    account: String,
    client_id: Option<u64>,
}

impl DesktopClient {
    pub(crate) fn new(transport: Box<dyn Transport>, account: String) -> Self {
        Self {
            transport,
            account,
            client_id: None,
        }
    }

    fn call(&self, kind: &str, payload: &[u8]) -> Result<Zeroizing<Vec<u8>>, CallError> {
        let request = Zeroizing::new(
            serde_json::to_vec(&json!({
                "kind": kind,
                "account_name": self.account,
                "payload": base64::engine::general_purpose::STANDARD.encode(payload),
            }))
            .map_err(|_| CallError::Malformed)?,
        );
        let response = self
            .transport
            .send(&request)
            .map_err(CallError::Transport)?;
        let response: RawResponse =
            serde_json::from_slice(&response).map_err(|_| CallError::Malformed)?;
        let payload = response.payload.into_bytes().ok_or(CallError::Malformed)?;
        if response.success {
            return Ok(payload);
        }
        let error = serde_json::from_slice::<RemoteError>(&payload).ok();
        let name = error
            .as_ref()
            .and_then(|error| error.name.clone())
            .filter(|name| is_identifier(name));
        // Only client initialization carries no reference, so only its
        // message is safe to show. It may also be plain text.
        let message = (kind == "init_client")
            .then(|| match error {
                Some(error) => error.message,
                None => std::str::from_utf8(&payload)
                    .ok()
                    .map(|text| text.trim().chars().take(240).collect()),
            })
            .flatten();
        Err(CallError::Remote { name, message })
    }

    fn init(&mut self) -> Result<u64, CallError> {
        let config =
            serde_json::to_vec(&client_config(&self.account)).map_err(|_| CallError::Malformed)?;
        let response = self.call("init_client", &config)?;
        let id = serde_json::from_slice::<u64>(&response).map_err(|_| CallError::Malformed)?;
        self.client_id = Some(id);
        Ok(id)
    }

    fn client_id(&mut self) -> Result<u64, CallError> {
        match self.client_id {
            Some(id) => Ok(id),
            None => self.init(),
        }
    }

    fn invoke_once(
        &mut self,
        method: &str,
        parameters: &serde_json::Value,
    ) -> Result<Zeroizing<Vec<u8>>, CallError> {
        let client_id = self.client_id()?;
        let request = Zeroizing::new(
            serde_json::to_vec(&json!({
                "invocation": {
                    "clientId": client_id,
                    "parameters": { "name": method, "parameters": parameters },
                }
            }))
            .map_err(|_| CallError::Malformed)?,
        );
        if request.len() > MESSAGE_LIMIT {
            return Err(CallError::Malformed);
        }
        self.call("invoke", &request)
    }

    /// Invokes a method, re-initializing the client once when the desktop
    /// session expired, as the official SDKs do.
    fn invoke(
        &mut self,
        method: &str,
        parameters: serde_json::Value,
    ) -> Result<Zeroizing<Vec<u8>>, SecretError> {
        match self.invoke_once(method, &parameters) {
            Err(error) if error.is_session_expired() => {
                self.client_id = None;
                self.invoke_once(method, &parameters)
            }
            result => result,
        }
        .map_err(CallError::into_secret_error)
    }

    /// Resolves complete `op://` references. The outer error fails the whole
    /// batch; inner errors are per reference.
    pub(crate) fn resolve_all(
        &mut self,
        references: &[&str],
    ) -> Result<BTreeMap<String, Result<SecretValue, SecretError>>, SecretError> {
        let unique = references.iter().copied().collect::<BTreeSet<_>>();
        let response = self.invoke("SecretsResolveAll", json!({ "secret_references": unique }))?;
        let parsed: ResolveAllResponse = serde_json::from_slice(&response).map_err(|_| {
            SecretError::with_context(
                SecretErrorKind::ProviderFailure,
                "unexpected SecretsResolveAll response from 1Password",
            )
        })?;
        let mut responses = parsed.individual_responses;
        Ok(unique
            .into_iter()
            .map(|reference| {
                let result = match responses.remove(reference) {
                    Some(IndividualResponse {
                        content: Some(content),
                        ..
                    }) => Ok(SecretValue::new(content.secret)),
                    Some(IndividualResponse {
                        error: Some(error), ..
                    }) => Err(reference_error(&error.kind)),
                    _ => Err(SecretError::with_context(
                        SecretErrorKind::ProviderFailure,
                        "1Password returned no result for this reference",
                    )),
                };
                (reference.to_owned(), result)
            })
            .collect())
    }

    /// Returns the revealed variables of a 1Password Environment.
    pub(crate) fn environment(
        &mut self,
        environment: &str,
    ) -> Result<Vec<(String, SecretValue)>, SecretError> {
        let response = self.invoke(
            "EnvironmentsListSecrets",
            json!({ "environment_name_id": environment, "reveal": true }),
        )?;
        let secrets: Vec<EnvironmentSecret> = serde_json::from_slice(&response).map_err(|_| {
            SecretError::with_context(
                SecretErrorKind::ProviderFailure,
                "unexpected EnvironmentsListSecrets response from 1Password",
            )
        })?;
        Ok(secrets
            .into_iter()
            .map(|secret| (secret.name, SecretValue::new(secret.value)))
            .collect())
    }
}

impl Drop for DesktopClient {
    fn drop(&mut self) {
        if let Some(id) = self.client_id.take() {
            if let Ok(payload) = serde_json::to_vec(&id) {
                let _ = self.call("release_client", &payload);
            }
        }
    }
}

#[derive(Deserialize)]
struct ResolveAllResponse {
    #[serde(rename = "individualResponses", default)]
    individual_responses: BTreeMap<String, IndividualResponse>,
}

#[derive(Deserialize)]
struct IndividualResponse {
    #[serde(default)]
    content: Option<ResolvedReference>,
    #[serde(default)]
    error: Option<ResolveReferenceError>,
}

#[derive(Deserialize)]
struct ResolvedReference {
    secret: String,
}

#[derive(Deserialize)]
struct ResolveReferenceError {
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
struct EnvironmentSecret {
    name: String,
    value: String,
}

/// Maps a `ResolveReferenceError` type to a redacted error.
fn reference_error(kind: &str) -> SecretError {
    let error_kind = match kind {
        "parsing" => SecretErrorKind::InvalidReference,
        "vaultNotFound" | "itemNotFound" | "fieldNotFound" | "noMatchingSections" => {
            SecretErrorKind::NotFound
        }
        _ => SecretErrorKind::ProviderFailure,
    };
    let kind = if is_identifier(kind) { kind } else { "other" };
    SecretError::with_context(error_kind, format!("1Password: {kind}"))
}

fn is_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// The `init_client` configuration, field for field as the Go SDK sends it.
fn client_config(account: &str) -> serde_json::Value {
    json!({
        "serviceAccountToken": "",
        "programmingLanguage": "Rust",
        "sdkVersion": PORTED_SDK_BUILD,
        "integrationName": INTEGRATION_NAME,
        "integrationVersion": env!("CARGO_PKG_VERSION"),
        "requestLibraryName": "",
        "requestLibraryVersion": "",
        "os": go_os(),
        "osVersion": "0.0.0",
        "architecture": go_arch(),
        "account_name": account,
    })
}

/// The SDKs report Go's `GOOS` names.
fn go_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

/// The SDKs report Go's `GOARCH` names.
fn go_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    }
}

/// 1Password configured for one account. The library and client are created
/// on first use, so a configuration without `op://` references and without an
/// Environment never prompts.
pub(crate) struct OnePasswordProvider {
    account: String,
    client: Mutex<Option<DesktopClient>>,
}

impl OnePasswordProvider {
    pub(crate) fn new(account: String) -> Self {
        Self {
            account,
            client: Mutex::new(None),
        }
    }

    fn with_client<T>(
        &self,
        operation: impl FnOnce(&mut DesktopClient) -> Result<T, SecretError>,
    ) -> Result<T, SecretError> {
        let mut client = self
            .client
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if client.is_none() {
            if crate::platform::environment::running_in_flatpak() {
                return Err(SecretError::with_context(
                    SecretErrorKind::ProviderUnavailable,
                    "the Flatpak build cannot reach the 1Password desktop app",
                ));
            }
            let transport =
                native::NativeTransport::load().map_err(TransportError::into_secret_error)?;
            *client = Some(DesktopClient::new(
                Box::new(transport),
                self.account.clone(),
            ));
        }
        operation(client.as_mut().expect("client initialized above"))
    }

    pub(crate) fn resolve_all(
        &self,
        references: &[&str],
    ) -> Result<BTreeMap<String, Result<SecretValue, SecretError>>, SecretError> {
        self.with_client(|client| client.resolve_all(references))
    }

    pub(crate) fn environment(
        &self,
        environment: &str,
    ) -> Result<Vec<(String, SecretValue)>, SecretError> {
        self.with_client(|client| client.environment(environment))
    }
}

/// Whether the 1Password desktop integration library is installed, without
/// loading it or contacting the app.
pub(crate) fn library_installed() -> bool {
    native::library_installed()
}

#[cfg(test)]
mod tests;
