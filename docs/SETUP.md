# Setup and installation

How to build, install, and first-run Flavite from source. Every command and
path here reflects the current codebase.

## Prerequisites

| Requirement | Details |
|---|---|
| Rust toolchain | Pinned to **1.98.1** by `rust-toolchain.toml` (rustup installs it automatically on first build). Components used: `rustfmt`, `clippy`, `llvm-tools-preview`. The workspace MSRV is 1.90.0 (enforced by CI, not by the pin). |
| `just` | Command runner for the development recipes. |
| Display server (desktop app only) | `flavite` needs Wayland (`WAYLAND_DISPLAY`/`WAYLAND_SOCKET`) or X11 (`DISPLAY`). Without one it prints an error and exits 1, pointing you to `flavite-cli` for headless use. |
| GPU (graph view) | The graph view defaults to an instanced wgpu (Vulkan) renderer. Without a working adapter the app still runs — notes and editing are never disabled — but see [Graph backend](#graph-backend) for the software fallback. |

Headless use (`flavite-cli`) needs none of the display/GPU requirements.

## Download (binaries)

Prebuilt Linux binaries are published on
[itch.io](https://lexbity.itch.io/flavite): download the AppImage, make it
executable (`chmod +x flavite_*.AppImage`), and run it — no installation
required. Tagged releases publish the same three binaries as tarballs, a
`.deb`, and an AppImage to
[GitHub Releases](https://github.com/lexbity/flavite/releases) (see
[RELEASING.md](RELEASING.md) for artifact details). Keep
`flavite-text-search-worker` beside the other binaries. There are no
macOS/Windows binaries yet.

## Install from source

```sh
git clone https://github.com/lexbity/flavite
cd flavite
cargo build -p flavite-app -p flavite-cli -p flavite-text-search-worker
```

This produces three binaries in `target/debug/`:

- `flavite` — the desktop app (crate `flavite-app`).
- `flavite-cli` — the headless CLI (crate `flavite-cli`).
- `flavite-text-search-worker` — the isolated regex helper. Keep this binary
  in the same directory as the desktop and CLI binaries; the applications
  resolve that exact sibling and never search `PATH` or accept a configured
  executable path. If it is absent or has a mismatched protocol version,
  regex Find/Replace reports that state and literal matching remains usable.

For a faster daily-driver build use
`cargo build --release -p flavite-app -p flavite-cli -p flavite-text-search-worker`.
When installing the executables manually, install the helper into the same
`bin` directory as both Flavite binaries.

## Developer setup (one command after clone)

If you plan to work on Flavite itself, run:

```sh
just setup
```

This runs the justfile `ensure-mold` recipe first, then `cargo xtask setup`.
Both are idempotent and install:

1. The **mold linker** (`ensure-mold`): `.cargo/config.toml` passes
   `-C link-arg=-fuse-ld=mold` for linux targets, so a missing mold fails
   every link. gcc resolves the flag through an `ld.mold` executable (a bare
   `mold` binary is not enough); the recipe apt-installs mold on Debian-style
   systems and verifies `ld.mold` resolves. Non-Debian hosts must install
   mold manually (pacman: `mold`) or build without it via `just build-nomold`
   / `RUSTFLAGS=` (system ld).
2. The pinned Rust components (`rustfmt`, `clippy`, `llvm-tools-preview`).
3. The **nightly** toolchain (minimal profile) — used by `cargo-fuzz`.
4. Cargo tools, if missing: `cargo-fuzz`, `cargo-deny`, `cargo-audit`,
   `cargo-llvm-cov`, and `cargo-shear` (nightly) — prebuilt via a pinned
   `cargo-binstall` where available.

No git hooks are installed: gating lives in CI (`just gate` / `just ci-gate`),
not in a local pre-push hook.

Individual steps tolerate failure with a warning and continue; setup ends by
suggesting `just gate` to verify the workspace.

## First run

The desktop app never creates note content for you. A folder of Markdown
files is **adopted as a vault on first open**:

- With no `--vault` argument and no `FLAVITE_VAULT` set, `flavite` opens the
  start screen: type a vault folder path and press **Open**, use the
  **Choose folder…** native dialog, or use **Open last vault** if one is
  remembered on this device.
- With `--vault PATH` (or the `FLAVITE_VAULT` env var), the app opens that
  vault directly. A non-existent path cannot be adopted; the folder must
  exist.

To create a vault explicitly, use the CLI:

```sh
flavite-cli init --path /path/to/vault    # creates the directory if needed, writes vault.toml
```

First open of a vault writes `<vault>/.flavite/vault.toml` (its identity) and
registers it in the OS data dir.

## Verify the installation

```sh
# Vault health check (exit code 0 = healthy, nonzero only on ERROR-level findings)
flavite-cli doctor --path /path/to/vault
flavite-cli doctor --path /path/to/vault --json   # machine-readable report

# Workspace-level verification (developer installs)
just gate      # fmt + clippy + tests + arch check, ~5 min
```

`doctor` checks SQLite integrity, tantivy index generation, broken/ambiguous
links, duplicate IDs, attachments, and more. Warnings are reported but do not
fail the command.

## Platform notes

### Linux

- Wayland and X11 are both supported for the app (winit decides).
- Development-only visual harnesses need extra packages:
  `just ui-visual-setup` installs `xvfb`, `xdotool`, `imagemagick`,
  `python3-pil`, `tesseract-ocr` via apt (Debian-style systems; elsewhere
  install them manually).
- CI uses `just gpu-setup` (mesa-vulkan-drivers / lavapipe) on machines
  without a GPU.
- **Linker (mold).** Debug/dev builds link through [mold](https://github.com/rui314/mold) —
  `.cargo/config.toml` passes `-C link-arg=-fuse-ld=mold` for linux targets, because the gate builds
  ~200 static-linked test binaries and BFD `ld` is orders of magnitude slower on them. `just setup`
  (and the spike-* probe recipes) run the `ensure-mold` recipe first: it apt-installs mold on
  Debian-style systems and verifies `ld.mold` resolves (it is a hard requirement there — without it
  every build fails at link time; gcc looks the flag up as `ld.mold`, a bare `mold` binary is not
  enough). Release builds are exempt: zig cc links them, and release.yml sets an empty `RUSTFLAGS`.
  **Fallback without mold:** prefix any cargo command with an empty
  `RUSTFLAGS=` to override the tracked config and link with the system `ld`:

  ```sh
  RUSTFLAGS= just build     # or: RUSTFLAGS= cargo build --locked
  RUSTFLAGS= cargo test --locked -p flavite-buffer
  ```

  The empty-but-set `RUSTFLAGS` replaces the config's rustflags wholesale (verified: no
  `-fuse-ld=mold` reaches rustc, the system linker is used). Toggling it invalidates the dev
  fingerprint cache — expect one full rebuild after switching either way, and both artifact sets
  coexist in `target/` until `just gc` / `just clean` reclaims the stale one. A convenience recipe
  `just build-nomold` wraps the build case. Disk note: dev artifacts also build without dependency
  debuginfo (root `Cargo.toml` `[profile.dev.package."*"]`), which keeps a full workspace test
  graph at ~17 GB instead of ~74 GB.

### macOS / Windows

Not shipped platforms: release artifacts are Linux-only (see
[RELEASING.md](RELEASING.md)). The desktop app needs a Wayland/X11 display,
so a macOS/Windows build would additionally need window-system work before
it could run; there is nothing to download for these platforms yet.

## Graph backend

The graph view has two interchangeable renderers publishing identical
geometry:

| Backend | Selection |
|---|---|
| GPU (default) | Instanced wgpu shader. |
| Canvas | Software renderer. Force with `FLAVITE_GRAPH_BACKEND=canvas`. |

A failed GPU initialization never disables the network or note editing —
switching to `canvas` is a workaround for driver problems, not a necessity.

## Environment variables (user-relevant)

| Variable | Effect |
|---|---|
| `FLAVITE_VAULT` | Default vault folder for the desktop app. Overridden by `--vault PATH`. Unset: start screen / fallback root. |
| `FLAVITE_DATA_DIR` | **Not read by the production binaries.** The data dir comes from the OS (`ProjectDirs`); test harnesses pass an explicit data directory in code instead. |
| `FLAVITE_GRAPH_BACKEND` | `gpu` (default) or `canvas` for the graph renderer. |

Additional variables exist for test harnesses and crash-simulation
(`FLAVITE_HARNESS_*`, `FLAVITE_RENAME_KILL_ROOT`, `FLAVITE_W12_CRASH_ROOT`,
`FLAVITE_TANTIVY_KILL_CHILD_ROOT`, `FLAVITE_RECOVERY_KILL_CHILD_ROOT`, …).
Do not set these outside test scenarios: several are destructive hooks that
kill processes or inject UI faults.

## Where state lives

| What | Where |
|---|---|
| Your notes | Your vault folder (plain Markdown). |
| Vault identity | `<vault>/.flavite/vault.toml` |
| Graph pins | `<vault>/.flavite/graph.json` |
| Workspace layout | `<vault>/.flavite/workspace-layouts.json` (plus last-good `.bak`) |
| Preferences / settings | `<vault>/.flavite/settings.toml` |
| Installed themes | `<vault>/.flavite/themes/<id>/` |
| Recovery journal | `<vault>/.flavite/journal/` |
| Durable replacement jobs | `<vault>/.flavite/operations/replace/` |
| Remembered last vault | `<data>/flavite/app/app-launch.json` |
| Vault registry / root guards / instance locks | `<data>/flavite/vaults/`, `<data>/flavite/roots/` |
| Recovery checkpoints / operation keys | `<data>/flavite/vaults/<vault-uuid>/recovery/`, `<data>/flavite/vaults/<vault-uuid>/operations/` |

Everything under `<vault>/.flavite/` is vault-rooted: it travels with the
vault and is never machine-pinned. Everything under `<data>` is device-local.
`<data>` is the OS data directory for the app (`ProjectDirs` for
`com.flavite/Flavite` — e.g. `~/.local/share/Flavite` on Linux). The
production binaries do not override it from the environment.

## Troubleshooting

| Symptom | Cause / fix |
|---|---|
| `flavite` exits with "no display server is available" | Linux only: no Wayland/X11 environment. Run inside a desktop session, or use `flavite-cli` headlessly. (Windows/macOS need no display env vars.) |
| "Vault does not exist at …" (CLI) | The path does not exist or is not a directory. Create/adopt it first (`flavite-cli init` or the app's start screen). |
| Graph view blank / GPU errors | Try `FLAVITE_GRAPH_BACKEND=canvas`. Editing is unaffected either way. |
| `doctor` reports "search index has not been built yet" | The index cache has not been created for this vault yet; it builds on first indexed use. |
| Setup step fails | `just setup` continues past failed steps with a warning; re-run it after fixing the underlying tool. |

## See also

- [APP-FEATURES.md](APP-FEATURES.md) — advanced editing reference:
  Context Mode, selection sets, transforms, settings profiles.
- [CLI-GUIDE.md](CLI-GUIDE.md) — full CLI reference.
- [QueryLanguage.md](QueryLanguage.md) — query expression syntax.

### Source-search platform boundary

The regex helper enforces its resource boundary on both supported paths:
Unix via process-group kill plus the helper's own `RLIMIT_AS` address-space
ceiling (128 MiB), Windows via a parent-created Job Object carrying a
128 MiB process-memory limit, assigned to the helper while it is still
suspended (before it runs any code). On Windows the helper additionally
fails closed at startup unless it is already inside a job, so a bare launch
refuses to evaluate. Literal Find/Replace never touches the helper and
remains available when it is missing. A bare child process without resource
limits is not a supported fallback on any platform.

Shortcut names use canonical named keys such as `Enter`, `Escape`, `Delete`
and `ArrowUp/ArrowDown/ArrowLeft/ArrowRight`. Removed spellings
`Return/Esc/Del/Up/Down/Left/Right` must be changed explicitly in overrides.
