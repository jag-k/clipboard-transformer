# TODO

Active project backlog. Completed work belongs in commits, pull requests, and
release notes rather than this file.

## Release readiness

- [ ] Style the release DMG with a deterministic Finder-free build or a
  prebuilt `.DS_Store`; keep signing, notarization, and stapling unchanged.
- [ ] Add Authenticode signing for the Windows MSI and portable executables.
  Apply to SignPath Foundation first; use Azure Artifact Signing when the
  developer or organization is region-eligible, otherwise use an OV
  certificate backed by a cloud HSM. Do not pay an EV premium solely for
  SmartScreen. Timestamp every signature and verify signed artifacts in CI.
- [ ] Add `<screenshots>` to the Flatpak AppStream metainfo: the tray menu,
  a notification, and a rule-config example, with captions and stable,
  release-tagged image URLs. Software centers such as KDE Discover show an
  empty gallery without them, and Flathub requires them.

## Runtime and tooling

- [ ] Add an optional, provider-based secret-resolution boundary. The first
  increment is complete `op://` resolution in `.env` and authored configuration,
  configured 1Password Environments, and application-local `secret://os/`
  references backed by the native credential store. The accepted design leaves
  room for later Bitwarden Secrets Manager, Infisical, Vault/OpenBao, Consul KV,
  and AWS Secrets Manager providers; use the
  [1Password integration plan](.agents/plans/onepassword-integration.md). Port
  the official SDKs' desktop IPC transport to Rust; do not invoke the `op` CLI,
  add a Go bridge, or adopt an unofficial Rust SDK.
- [ ] Add a configuration option to disable automatic config hot reload,
  including filesystem watches and periodic import polling, while keeping
  explicit manual reload available.
- [ ] Design explicit authored, validated, and compiled rule representations
  before exposing a stable inspection or editor API. Preserve import source
  locations and do not retain duplicate trees in the desktop process without a
  measured need.
- [ ] Give undo its own, smaller in-memory budget. `UndoState` keeps both the
  previous and the transformed `ClipboardItem` resident for every retained
  history entry, and today it is bounded only by `max_history_bytes`
  (512 MiB by default) with `max_item_bytes` at 100 MiB, so a few large rich
  copies can hold hundreds of megabytes in a tray process. Keep the on-disk
  history budget as is; either cap resident undo payloads separately or load
  them from the history file on demand.
- [ ] Run the rule-reload RSS probe (`just probe-rule-reload-memory`,
  `crates/runtime/tests/rules_memory.rs`) on a schedule in CI with a fixed
  growth allowance. It is `#[ignore]`d and manual today, so a hot-reload
  memory regression has no automatic signal.
- [ ] Move to zbus 6 and ashpd 0.14 once ksni, the Linux tray backend,
  depends on zbus 6, then drop the RUSTSEC-2026-0370, -0371, and -0372 ignores
  in `deny.toml`. Upgrading before ksni only adds a second zbus.
- [ ] Remove the production-unused `menu_source()` helper from
  `crates/runtime/src/platform/tray.rs` (only its own tests call it; the app
  uses `TrayStateHandle::source`), and replace the
  `#[path = "tray_model.rs"] mod model;` indirection with an ordinary module
  layout.

## Future work

- [ ] Build a project website with clearer user-facing documentation, examples,
  downloads, and links to the full configuration and plugin references. Keep
  the repository README short and GUI-first; the website must not become a
  second, drifting source of truth for configuration semantics.
- [ ] Add host-managed plugin authentication in a future Plugin API revision.
  The accepted boundary is summarized in
  `.agents/plans/plugin-authentication.md`.
- [ ] Turn `crates/i18n` into real localization. It currently detects the
  locale and localizes only time formatting through `timeago` and `chrono`;
  tray labels, notification text, and `pluralize_rules` are still English-only.
  Add message catalogs with proper plural rules so every user-visible string
  in the tray and notifications goes through it. Move the locale-aware
  absolute time in `ct_i18n::absolute_time` from chrono to ICU4X at the same
  time, then drop chrono and its RUSTSEC-2026-0543 ignore in `deny.toml`.
- [ ] Prototype a browser/WebExtension host for the portable core. Keep
  clipboard events, persistence, networking, and plugin execution honest about
  browser capability boundaries.
