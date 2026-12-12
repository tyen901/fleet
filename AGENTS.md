# Fleet contributor guide

Use [ARCHITECTURE.md](ARCHITECTURE.md) when changing shared workflows, sync,
inventory, or error handling at app boundaries.

## Building

The default build requires Git access to the pinned Flux and Swifty dependencies.
Run `cargo build --workspace --locked` or `npm run build`. For the UI alone,
use `cargo build -p fleet --no-default-features --locked` or `npm run build:no-flux`.
Both the desktop app and CLI accept `--config-dir <path>` for isolated settings
and profiles.

## Verification

- For Rust changes, run the affected tests and `cargo fmt --check`. For
  cross-crate changes, use `cargo build --workspace --locked` and
  `cargo clippy --workspace --all-targets -- -D warnings`.
- For CSS changes, run `npm run lint:css` and `npm run lint:design`.
- For desktop UI or CSS changes, run `npm run render:ui` on Windows. It builds
  Fleet and launches a separate instance with disposable configuration. Use that
  instance and its debugging endpoint, then inspect every image in
  `target/ui-render/captures/`.

## Desktop UI

Reuse Fleet's components and tokens for spacing and typography. Follow existing
button and field patterns, confirm actions inline, and give icon buttons an
accessible label and tooltip. Keep copy to action names, needed values, and
messages users can act on.

Define desktop UI copy in [en-US.ftl](apps/fleet/locales/en-US.ftl) and use
`dioxus_i18n::t!` in components. Reuse a message key when the meaning is the
same. Use Fluent variables for interpolated values so translations can
reorder them.

## Git

Use `feature/*` for new branches and short, imperative commit subjects.
In PRs, describe the behavior and verification. Include captures for UI changes.
