# 1Password secret integration

## Status

Implemented in `crates/runtime/src/secrets/` behind the `onepassword` Cargo
feature. The remaining delivery gates are tracked in
[`TODO.md`](../../TODO.md).

## User-facing goal

Clipboard Transformer will optionally load credentials from 1Password without
requiring the `op` CLI:

- a whole `.env` value may be an `op://vault/item/field` secret reference;
- a whole string value in the authored YAML or TOML configuration may be the
  same reference, including plugin settings;
- the user may provide a 1Password Environment ID, whose variables become an
  input to the application's effective environment.

References and the Environment ID are safe configuration metadata. Resolved
values are in-memory secrets and must never be written to the generated schema,
state/cache files, logs, diagnostics, notifications, or configuration output.

The initial feature resolves only a complete string value beginning with
`op://`. It deliberately does not implement interpolation inside a larger
string. This keeps secret handling explicit and avoids unexpected changes to
regular expressions, shell commands, URLs, and configuration diagnostics.

## Configuration contract

The host-owned settings belong under `config.onepassword`:

```yaml
config:
  onepassword:
    # 1Password account name or UUID used by desktop-app authorization.
    account: example.1password.com
    # Optional Environment ID copied from 1Password Developer > Environments.
    environment: 01234567-89ab-cdef-0123-456789abcdef
```

Both values are literal metadata; they cannot themselves be secret references.
`onepassword` is absent by default, so existing installations retain their
current behavior and do not pay an authorization prompt or network cost.

## Extensible provider boundary

1Password is the first secret provider, not a special case embedded throughout
the config loader. The runtime owns a small internal `secrets` boundary with
these conceptual operations:

- resolve one complete, provider-native reference into a secret value;
- optionally load a named provider environment into key/value variables; and
- report an explicit, redacted error category when an operation is unsupported
  or fails.

Each provider declares whether it supports reference resolution and/or an
environment import. The host, rather than a provider, owns parsing, source
tracking, precedence, reload behaviour, redaction, and the rule/plugin-facing
effective environment. A provider receives only its literal configuration and
the already-classified reference or environment selector. It must not inspect
or rewrite arbitrary authored configuration.

`op://` remains 1Password's native reference syntax. Do not claim that it is a
cross-manager standard. A second provider may first use its native syntax; if
users need provider selection inside one value, introduce a documented neutral
envelope such as `secret://<provider>/<opaque-reference>` at that time. It must
preserve the opaque provider portion byte-for-byte and never guess a provider
from a URL-shaped string.

Provider credentials are bootstrap inputs and cannot be resolved through the
same provider. They must come from the original process environment, an
operating-system credential store, or an explicit future interactive flow. This
prevents circular configuration such as needing a Bitwarden token in order to
read the Bitwarden token.

Keep this boundary inside `crates/runtime` initially. Provider implementations
can use Cargo features and isolated build inputs, so adding one does not force
another provider's SDK or bridge into every build. Extracting a separate crate
needs evidence from at least two implementations; do not manufacture a public
plugin API before that need exists.

## Candidate providers after the first increment

The first delivery is 1Password plus the local `os` provider below. The
provider boundary is deliberately intended to accommodate later, separately
approved integrations:

- Bitwarden Secrets Manager;
- Infisical;
- HashiCorp Vault or OpenBao;
- AWS Secrets Manager; and
- Consul KV only for compatibility with an existing, suitably protected Consul
  deployment, not as a recommended new secrets-management system.

These are candidates, not a promise to ship every integration. Each needs its
own audit, authentication/bootstrap contract, reference syntax, environment
capabilities, error handling, release-size budget, and provider-contract tests.
Do not generalize 1Password desktop authorization, `op://`, or Environments to
any of them.

## Local operating-system secret provider

Add an `os` provider for application-owned local secrets. A complete
`secret://os/<name>` value resolves the named value from the host credential
store; it is not a request to search the user's general password-manager
records. A future explicit `secrets set <name>`, `secrets delete <name>`, and
metadata-only `secrets list` CLI surface owns mutation. It must never provide a
command that prints a stored value.

This provider reuses the credential-storage contract in
[`plugin-authentication.md`](plugin-authentication.md), rather than inventing
a second keychain wrapper or JSON file. Its preferred backends are macOS
Keychain, Windows Credential Manager, and Linux Secret Service. When none is
available, it uses the same versioned, permission-restricted, atomically
written state-file fallback and the same actionable warning/`doctor` status.

The shared store has namespaced identities. Plugin authentication retains its
existing `(plugin_id, connection_id)` namespace; local secret references use
an application namespace plus `<name>`. A plugin does not receive a generic
keychain read/write API and cannot resolve or enumerate `secret://os/` values.
The common storage implementation is reusable, but authorization boundaries
remain distinct.

## Loading and precedence

For a file-backed desktop or CLI configuration, load in this order:

1. Read literal `config.onepassword` from the root config file alone; imports
   contribute rules only and never carry provider metadata.
2. If 1Password is configured, authenticate through the installed 1Password
   desktop app and fetch the configured Environment.
3. Parse the adjacent `.env`, resolving complete references in one batch.
4. Build the existing effective environment with the established precedence:
   original process environment, adjacent `.env`, 1Password Environment,
   then the Unix login-shell snapshot where applicable.
5. Load the config. Each local file resolves its complete references after it
   is parsed and before its imports expand, so every value is attributed to
   the file that declared it. A file that is, or was reached through, a URL
   import keeps references as text and produces a warning. Then initialize
   plugins and compile rules.

Commands that print configuration (`rules view`, `rules list`, `groups`) load
with references kept as text and skip the `.env`, so they never prompt.

The inline CLI configuration path remains self-contained and does not gain
implicit filesystem access. It may resolve `op://` configuration values only
when explicit 1Password metadata is supplied through a future CLI option; the
initial file-backed feature must not silently invent that metadata source.

A config-file change or explicit desktop Reload re-fetches the Environment and
re-resolves references. The background watcher must not poll 1Password on a
timer merely to discover remote secret rotation. A later polling feature needs
its own interval, failure policy, and user-visible security review.

## Authentication and SDK boundary

Use the 1Password desktop-app authorization flow that the official SDKs use.
The 1Password app authorizes the calling process locally; no personal password,
session token, or `op` CLI invocation is handled by Clipboard Transformer.

1Password publishes no Rust SDK. Do not depend on `corteq-onepassword`,
`onepassword-sdk-unofficial`, or another unofficial Rust wrapper. The first is
AGPL-3.0-or-later, supports only service-account tokens, lacks the Environment
API and Windows support, and downloads a native library during Cargo builds.
The second has a single maintainer and no Windows transport. Port the small
desktop transport from the official MIT-licensed SDKs instead.

The first implementation targets local desktop-app authorization. Service
accounts are a separate product/security decision: their token provisioning,
least-privilege scope, headless use, and logging/redaction contract must be
designed before support is added. The official SDKs serve them through a
separately shipped core (a WASM module in Go, a native library in Python), not
through the desktop transport below.

## Desktop IPC transport

The official Go, Python, and JavaScript SDKs (v0.5.0, v0.5.0, and v0.6.0 as of
December 2026) share one desktop transport. Each loads a library that ships
inside the 1Password desktop app, `libop_sdk_ipc_client` (`.dylib`, `.so`, or
`op_sdk_ipc_client.dll`), from fixed install locations:

- macOS: `/Applications/1Password.app/Contents/Frameworks/` and the same path
  under `~/Applications`;
- Linux: `/usr/bin/1password/`, `/opt/1Password/`, `/snap/bin/1password/`;
- Windows: `%USERPROFILE%\AppData\Local\1Password\`, its `app\8\`
  subdirectory, and `app\8\` under both Program Files directories.

The library exports two C functions:

```c
int32_t op_sdk_ipc_send_message(const uint8_t *msg, size_t msg_len,
                                uint8_t **out_buf, size_t *out_len,
                                size_t *out_cap);
void op_sdk_ipc_free_response(uint8_t *buf, size_t len, size_t cap);
```

A request is UTF-8 JSON `{"kind", "account_name", "payload"}`, where `kind` is
`init_client`, `invoke`, or `release_client` and `payload` is the base64 of an
inner JSON document. A response is JSON `{"success", "payload"}`, where
`payload` is an array of byte values holding UTF-8 JSON (a result, or an error
with a `name` such as `DesktopSessionExpired`, `RateLimitExceeded`, or
`AuthExpired`). The caller frees every response buffer immediately with the
returned length and capacity. A non-zero return code is a transport failure:
-3/-7 on macOS and -2/-5 elsewhere mean the integration is disabled or the
connection dropped; any other code is internal.

- `init_client` takes the client configuration (`programmingLanguage`,
  `sdkVersion`, `integrationName`, `integrationVersion`, `os`, `architecture`,
  and related fields) and returns a numeric client ID.
- `invoke` takes `{"invocation": {"clientId", "parameters": {"name",
  "parameters"}}}`. The first increment needs `SecretsResolveAll`
  (`secret_references`) and `EnvironmentsListSecrets` (`environment_name_id`,
  `reveal`); `EnvironmentsGetVariables` is deprecated upstream.
- `release_client` takes the client ID.

On `DesktopSessionExpired` the SDKs initialize a new client once and retry the
invocation. Keep that behavior, and keep the SDKs' 50 MiB request limit.

Implement this in Rust with `libloading` behind a Cargo feature: no Go
toolchain, CGO, static archive, sidecar process, or shipped bridge library.
The 1Password app authorizes the Clipboard Transformer process that loaded the
library, so its prompt identifies Clipboard Transformer. The ABI and protocol
are not a published contract. Pin the official SDK release the port follows,
record it in the transport module, and re-check the three SDKs before each
release that touches this code. A missing library, missing symbol, or
unexpected response shape is a redacted, actionable "1Password desktop
integration unavailable" error, never a crash.

The library and its IPC channel live outside the Flatpak sandbox. The Flatpak
build does not offer this provider until a sandbox-compatible path is verified.

## Security and failure behavior

- The transport passes length-delimited UTF-8 bytes; no NUL-terminated secret
  protocol or shell command is used.
- Rust owns all logging. It logs operation class and redacted error category,
  never secret values, references, Environment values, or secret-derived
  fingerprints.
- Library-owned buffers are freed immediately through
  `op_sdk_ipc_free_response`. Rust avoids cloning
  secrets and clears temporary mutable buffers where practical; ordinary Rust
  `String` values cannot promise complete zeroization, so their lifetime stays
  tightly bounded.
- A failed secret resolution never stops startup, reload, or a CLI command. It
  is a redacted config warning: an unresolved `.env` variable is left unset,
  and the config entry holding an unresolved value (its innermost rule, or
  else its top-level entry such as `plugins.<id>`) is skipped.
- The feature does not alter the process environment. It updates only the
  existing in-memory effective-environment layer used by plugin expansion and
  child commands.

## Delivery gates

Before enabling the feature in a release:

1. Build a proof of concept for macOS arm64, macOS x86_64, Windows x86_64, and
   Linux x86_64 against the library shipped with the current 1Password app.
2. Verify 1Password prompts identify the packaged Clipboard Transformer binary
   and that lock/inactivity revocation behaves as documented.
3. Test success and redacted failures for a reference, Environment, unavailable
   1Password app, denied authorization, malformed reference, and a changed
   Environment ID.
4. Add source-tracking/config-loader coverage, desktop reload coverage, and
   contract tests against a mock `op_sdk_ipc_*` library. Keep a separately
   documented manual live test.
5. Measure release artifact size and cold/warm startup RSS against a build
   without the feature. Establish a budget before widening the transport API.
6. Update the generated config schema, `docs/configuration.md`, CLI help where
   applicable, and the Clipboard Transformer rule-maintainer skill in the same
   implementation change.
7. Before shipping a second provider, add provider-contract tests for the
   capability matrix, unsupported Environment imports, opaque-reference
   handling, bootstrap-cycle rejection, and redacted errors. Do not infer that
   one provider's authentication or URI form applies to another.
