# Flavite

<div align="center">
  <img src="./docs/flavite-logo.png" alt="Flavite logo" width="240" />
</div>

[![CI](https://github.com/lexbity/flavite/actions/workflows/ci.yml/badge.svg)](https://github.com/lexbity/flavite/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.90%2B-dea584?logo=rust)](https://www.rust-lang.org/)

A local-first, desktop Zettelkasten workspace. Write notes in Markdown, link
them, and explore the resulting knowledge graph — all in one movable,
split-pane layout. Notes are plain files; Flavite never replaces your editor
or your vault.

![Flavite workspace: two notes side by side with the knowledge graph](docs/screenshots/workspace-split.png)

## Features

- **Movable tab workspace** — drag, split, merge, maximize, and reopen tabs
  across recursively split tab groups. Layout is saved per vault, in the
  vault (`.flavite/workspace-layouts.json`).
- **Shared editing** — multiple views of one note share text and Undo history,
  while keeping independent carets, selections, and scroll.
- **Rendered reading** — toggle Edit/Read (Ctrl/Cmd+E) on the same tab;
  CommonMark plus Flavite extensions, with guarded task/property edits.
- **Advanced editing (Context Mode)** — a non-modal, keyboard-driven,
  selection-first command layer: add carets/ranges, preview matches before
  turning them into selections, then transform, sort, dedupe, or surround
  across the whole selection set in one undo step.
  See [docs/APP-FEATURES.md](docs/APP-FEATURES.md).
- **Knowledge graph visualization** — an interactive visualization of your
  vault's link structure (GPU, with a canvas fallback): filter by
  neighbourhood/direction/unresolved links, pin nodes, browse the same
  graph as a keyboard-navigable list, and insert links at the remembered
  caret, with saved vs. unsaved provenance on every occurrence.
- **Context tools** — Preview, Backlinks, Outline, and Properties follow an
  explicit source; pin them when you want a fixed entity.
- **Safe mutations** — Session-owned writes, revision guards, conflict and
  recovery handling, atomic saves. No silent target rebasing.
- **Local and private** — no network, no accounts, no telemetry. Layouts and
  preferences ride inside the vault; nothing leaves your machine.

## Download

The fastest way to try Flavite is the prebuilt Linux AppImage from
[itch.io](https://lexbity.itch.io/flavite): download, make it executable
(`chmod +x flavite_*.AppImage`), and run it — no installation required.
Tagged releases also publish the same binaries as tarballs, a `.deb`, and
an AppImage on [GitHub Releases](https://github.com/lexbity/flavite/releases);
all three binaries (`flavite`, `flavite-cli`, `flavite-text-search-worker`)
must stay in the same directory. Windows support is planned; there are no
macOS/Windows binaries yet.

## Quick start (from source)

Prerequisites: Rust toolchain (pinned in `rust-toolchain.toml`; rustup picks
it up automatically) and [`just`](https://github.com/casey/just).

```sh
git clone https://github.com/lexbity/flavite
cd flavite

# Build the desktop app and the CLI
cargo build -p flavite-app -p flavite-cli -p flavite-text-search-worker

# Run the desktop app on a folder of Markdown notes
FLAVITE_VAULT=/path/to/your/vault ./target/debug/flavite
# …or just run it and pick a vault folder on the start screen
./target/debug/flavite

# Headless: initialize a vault, check its health
./target/debug/flavite-cli init --path /path/to/your/vault
./target/debug/flavite-cli doctor --path /path/to/your/vault
```

Flavite never seeds sample content; point it at an existing folder of Markdown
files (or an empty folder — it is adopted as a vault on first open). Full
setup instructions, platform notes, and troubleshooting:
[docs/SETUP.md](docs/SETUP.md).

## Querying

`flavite-cli query` and `flavite-cli search` accept a query expression:

```sh
flavite-cli query "tag:rust AND NOT unresolved" --path /path/to/vault
flavite-cli search "zettelkasten" --path /path/to/vault
```

The expression language (`tag:`, `text:`, `unresolved`, `AND`/`OR`/`NOT`,
quoting, parentheses) is documented in [docs/QueryLanguage.md](docs/QueryLanguage.md).
CLI commands and flags: [docs/CLI-GUIDE.md](docs/CLI-GUIDE.md).

## Data locations

Notes stay wherever your vault folder is. Most user state is **vault-rooted**
under `<vault>/.flavite/`:

- Identity: `vault.toml`
- Graph pins: `graph.json`
- Workspace layouts: `workspace-layouts.json` (versioned, with last-good
  `.bak` backups)
- Preferences / settings (theme, interface scale, font size, line width,
  shortcut overrides, vault tuning): `settings.toml`
- Installed themes: `themes/<id>/`
- Recovery journal: `journal/`
- Durable replacement operations: `operations/replace/`

Device-local state lives outside the vault, under the OS data dir:

- Remembered last vault: `flavite/app/app-launch.json`
- Vault registry, root guards, instance locks: `flavite/vaults/`,
  `flavite/roots/`
- Unsaved-buffer recovery checkpoints and durable-operation keys:
  `flavite/vaults/<vault-uuid>/recovery/` and `…/operations/`
- Source-format hints: `flavite/workspace/<vault-uuid>/encoding-hints.json`

The production binaries do not read `FLAVITE_DATA_DIR` (test harnesses pass
an explicit data directory in code instead). Note saves are
atomic (temp sibling file, then replace); recovery uses the core
journal/safety contracts. Resetting a layout never touches notes.

## Development

> Status: pre-release / in active development. The workspace shell and editor
> are usable; production packaging, some workflows, and native accessibility
> evidence are still in progress.

- `just setup` — first command after clone: installs components, nightly,
  and cargo tools. No git hooks are installed; gating lives in CI.
- `just gate` — fmt + clippy + tests + arch check (≤ 5 min budget).
- `just ci-gate` — the full CI-level gate (coverage, docs, deny/audit,
  fuzz smoke, network-denied, MSRV).

Visual (Linux) checks require Xvfb and friends:

```sh
just ui-visual-setup
just workspace-visual read-structure
```

## License

Apache-2.0 (see the workspace `license` field in `Cargo.toml`). The
`LICENSE` file carries the Apache-2.0 text.
