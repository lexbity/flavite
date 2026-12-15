# Flavite justfile — single entry point for every gate recipe (§10.3).
# A4: full G0 (fmt + clippy + test + arch check, ends with gc) + G1 (ci-gate).

# Run rustfmt in check mode. (cargo fmt takes no --locked; it never resolves
# dependencies — the --locked guarantee applies to the build recipes below.)
fmt:
    cargo fmt --all -- --check

# Apply rustfmt to all files.
fmt-fix:
    cargo fmt --all

# Run clippy with warnings escalated to errors.
clippy:
    cargo clippy --workspace --all-targets --locked -- -D warnings

# Build with the system ld instead of mold: the empty-but-set RUSTFLAGS
# overrides the tracked -fuse-ld=mold in .cargo/config.toml (verified — the
# flag never reaches rustc). For hosts where mold cannot be installed.
# Toggling fingerprints the dev graph: one full rebuild per switch.
build-nomold:
    RUSTFLAGS= cargo build --locked

# Run all workspace tests. On failure, the failed-test lines are appended to
# $GITHUB_STEP_SUMMARY in CI (audit L1) and the full log is kept in
# target/last-test.log.
test:
    #!/usr/bin/env bash
    set -o pipefail
    mkdir -p target # tee target below must work even when CARGO_TARGET_DIR is set elsewhere
    if ! cargo test --workspace --locked 2>&1 | tee target/last-test.log; then
        if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
            {
                echo "### cargo test — failed tests"
                echo '```'
                grep -E "FAILED$|panicked at|failures:$|^error" target/last-test.log | head -50
                echo '```'
            } >> "$GITHUB_STEP_SUMMARY"
        fi
        exit 1
    fi

# Type-check the workspace.
check:
    cargo check --workspace --locked

# Architecture check (drift + edges + layering, §10.2).
arch-check:
    cargo xtask arch check

# Generate architecture artifacts (§10.2).
arch-gen:
    cargo xtask arch gen

# Nightly D14 latency probe (20k notes; Save p99 during VerifyContent).
reconcile-bench:
    cargo bench -p flavite-vault --bench reconcile_concurrency

# Scale/perf gates (AC-4/NFR-2, AC-6/NFR-4, AC-16): all tests marked
# #[ignore = "perf ..."] across the workspace, run in release. Wall-clock
# budgets are meaningless on a shared per-PR runner, so they live here
# (weekly advisory job), not in `just gate`. Includes the RFC-0004 S6
# graph-mirror synchronize wall, the RFC-0005 S4 materialization and
# allocation gates, and the flavite-graph 50k-node build smoke.
bench-scale:
    cargo test --workspace --release -- --ignored --nocapture

# RFC-0008 S1: scoped release benches for the edit/shaping paths (S1-T3).
# Runs the ignored `perf_keystroke.rs` (buffer) and `perf_shaping.rs`
# (editor) benches in release. Absolute hard-fail gates engage only with
# FLAVITE_REFERENCE_PERF set (selection_performance.rs convention).
bench-edit:
    cargo test -p flavite-buffer -p flavite-editor --release --locked -- --ignored --nocapture

# Architecture debt gates from RFC-0002 §7; zero matches are required.
lint-arch:
    #!/usr/bin/env bash
    set -euo pipefail
    check_absent() {
        local pattern="$1"
        shift
        local status=0
        rg -n --no-messages "$pattern" "$@" || status=$?
        if [ "$status" -eq 0 ]; then
            echo "lint-arch: forbidden match for $pattern" >&2
            exit 1
        elif [ "$status" -ne 1 ]; then
            echo "lint-arch: search failed for $pattern (status $status)" >&2
            exit "$status"
        fi
    }
    check_absent 'fn apply_attachment\b' crates
    # The Session-global `open_buffers` map (C1-adjacent) is gone; the name
    # may still appear in prose (the memo NFR-1 bound references it).
    check_absent 'self\.open_buffers|open_buffers\s*:' crates/flavite-vault/src/session/mod.rs
    check_absent 'not yet implemented' crates/flavite-vault/src/rename
    check_absent 'JournalRecovery\b' crates
    check_absent 'normalize_target_key' crates
    check_absent 'DirectoryMoveNotSupported' crates/flavite-vault/src/actor.rs
    check_absent 'Ambiguous' crates/flavite-editor/src/links.rs
    check_absent 'drift_found_total=' crates/flavite-api/src/doctor.rs
    check_absent '\[\.\.?[^]]*1024\]' crates/flavite-index/src
    check_absent 'nothing enforces' crates/flavite-api/src/capability.rs
    check_absent 'expected_identities' crates
    # RFC-0004 grep gates: the catalog leaves the host turn (S5/D9) and the
    # change feed keeps one writer/one whole-vault call site (S1/S2).
    check_absent '\.note_catalog\(' crates/flavite-ui/src
    check_absent 'INSERT INTO changes\(' crates/flavite-index/src
    check_absent 'UPDATE notes SET id_conflict=CASE' crates/flavite-index/src/pool.rs
    # FR-10: `re_resolve_all` is backstop-only — exactly one production
    # invocation in pool.rs, inside `backstop_walk` (the apply paths never
    # walk; the doc-comment mentions are not invocations).
    re_resolve_count=$(rg -c '\.re_resolve_all\(' crates/flavite-index/src/pool.rs || true)
    if [ "${re_resolve_count:-0}" != "1" ]; then
        echo "lint-arch: .re_resolve_all( invocations in pool.rs = ${re_resolve_count:-0}, expected exactly 1 (backstop_walk)" >&2
        exit 1
    fi
    # RFC-0005 S5 grep gates: the 250 ms poll cadence is dead (the event
    # spine owns freshness; the 5 s sweep is recovery only), and the graph
    # pump holds ONE revalidated long-lived connection — the read-only open
    # appears exactly once in graph_service/worker.rs (inside
    # MaybeConnection; the god file was split after RFC-0005) and never
    # inside the run_service_attempt pump body.
    check_absent 'Directive::Poll' crates
    check_absent 'GRAPH_POLL_INTERVAL' crates
    # RFC-0005 S6: the §12.1 UI pulse relay is dead — no host layer kicks
    # the graph service; the writer broadcast and the stamp watch own
    # freshness.
    check_absent 'graph_notify_changed' crates
    test "$(rg -c 'open_with_flags' crates/flavite-api/src/graph_service/worker.rs)" -eq 1
    ! awk '/fn run_service_attempt\(/,/^}$/' crates/flavite-api/src/graph_service/worker.rs \
        | rg -q 'open_with_flags'
    echo "lint-arch passed (RFC-0002 debt gates + RFC-0004/0005 greps)."

# S3 watcher-truth probe (PLAN-C C1, §9 S3-1): per-OS watcher evidence with a
# D5 nomination-property self-check. CI runs scenarios 1–3 on Linux headless.
# The probe jobs do not run `just setup`, so mold must be ensured here.
spike-watcher *args: ensure-mold
    cargo run -p xtask --bin s3_watcher_probe -- {{args}}

# S3 filesystem-semantics probe (PLAN-C C2, §9 S3-2): rename/symlink/fsync/
# placeholder/advisory-lock/no-clobber evidence feeding the `Fs` trait contract.
# Scenario 5 (advisory lock after kill -9) is proven by spawning the probe
# binary, not by `cargo test`.
spike-fs *args: ensure-mold
    cargo run -p xtask --bin s3_fs_probe -- {{args}}

# S4 search probe (PLAN-C C3, §9 S4): CJK bigram-tokenizer quality vs a plain
# pipeline, deferred commits under 1 s autosave load, `committed_generation`
# replay after a crash, and atomic checkpoint publication (D12 go/no-go on
# tantivy vs FTS5). CI re-runs the scaled-down (2k-note) self-check on Linux.
spike-search *args: ensure-mold
    cargo run -p xtask --bin s4_search_probe -- {{args}}

# S4 DB probe (PLAN-C C4, §9 S4): WAL single-writer + read-pool behavior under
# reconcile load — read p99 during writes, write throughput, batch-apply and
# generation-bump timing, tantivy writer ops during reconcile, open-time
# generation check. Evidence for C7 (`pool.rs`, `tantivy.rs`) and C8 batch
# sizing. CI re-runs the scaled-down (2k-note) self-check on Linux.
spike-db *args: ensure-mold
    cargo run -p xtask --bin s4_db_probe -- {{args}}

# G0 — local fast gate (§10.3): fmt + clippy + test + arch check + workspace
# source contracts. ≤ 5 min budget. Runs on every OS: the contracts script is
# headless and platform-independent (needs `rg`, installed by `just setup`).
gate: fmt clippy test fault-tests lint-arch arch-check workspace-contracts
    @just gc
    @echo "G0 passed (fmt + clippy + test + arch check + workspace contracts)."

# Journal crash schedules are part of G0 so durability regressions fail locally.
fault-tests:
    cargo test -p flavite-vault --features fault --locked journal::executor

# G1 — CI gate (§10.3): G0 + the three G1 extra groups below.
# The extras are named recipes so CI runs each group on a FRESH runner with
# its own disk budget instead of stacking every build into one target/ (the
# single linux-extras job died with ENOSPC during `cc` linking on 2026-11-11).
# Local `just ci-gate` runs gate + all three groups verbatim, and CI runs
# exactly these recipes, so CI == local at the recipe level (D-9).
# Order: cheapest, highest-signal checks first; the expensive instrumented
# coverage build and the 60 s-per-target fuzz smoke run last, so a cheap
# failure fails fast (audit 2026-11-08, C2/D-9).
ci-gate: gate ci-extras-supply-chain ci-extras-coverage ci-extras-msrv-fuzz
    @echo "G1 passed."

# G1 extras group 1 — doc build + supply-chain metadata checks (deny/audit/
# shear). No instrumented build; cheapest group, runs first.
ci-extras-supply-chain:
    @echo "=== G1: doc build ==="
    just doc
    @echo "=== G1: cargo-deny ==="
    cargo deny check
    @echo "=== G1: cargo-audit ==="
    cargo audit
    @echo "=== G1: cargo-shear ==="
    cargo shear

# G1 extras group 2 — instrumented coverage build (the heaviest disk user:
# full-workspace llvm-cov artifacts) + coverage floors + network-denied test
# run. `just gc` between the two reclaims the instrumented build before the
# network-denied rebuild (§10.10).
ci-extras-coverage:
    @echo "=== G1: coverage ==="
    mkdir -p target/llvm-cov
    cargo llvm-cov --workspace --locked --lcov --output-path target/llvm-cov/lcov.info
    just cov-check
    @echo "=== G1: reclaim disk (gc) before network-denied rebuild ==="
    df -h /
    just gc
    df -h /
    @echo "=== G1: network-denied ==="
    # line-tables-only: full debug info was only needed for the llvm-cov phase
    # above; the plain test rebuild does not, and this keeps the rebuild small
    # on the disk-limited runner (ENOSPC mid-link, 2026-11-11).
    CARGO_PROFILE_DEV_DEBUG=line-tables-only just network-denied

# G1 extras group 3 — MSRV check + fuzz compile + fuzz smoke 60 s/target.
# `just gc` after the MSRV check so the fuzz workspace builds into freed space.
ci-extras-msrv-fuzz:
    @echo "=== G1: MSRV build ==="
    just msrv
    @echo "=== G1: reclaim disk (gc) before fuzz build ==="
    just gc
    @echo "=== G1: fuzz build (all targets compile) ==="
    just fuzz-build
    @echo "=== G1: fuzz smoke (60 s/target) ==="
    just fuzz-smoke-ci

# Build documentation with warnings as errors (§10.4).
doc:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked

# MSRV build (§10.4, §10.8): check against the workspace rust-version.
msrv:
    cargo +1.90.0 check --workspace --locked

# Network-denied test run (§10.3, AC-26): build first, then run the same tests
# under unshare with no network. A seeded connection attempt must fail the
# assertion.
# Ubuntu 24.04+/26.04 block unprivileged user namespaces (AppArmor), so plain
# `unshare -n` fails with EPERM on current GitHub runners; fall back to
# creating the netns via passwordless sudo and dropping back to the invoking
# user inside it with setpriv, so the tests still run unprivileged.
# The namespace run MUST see the same environment as the build above: cargo
# fingerprints include CARGO_INCREMENTAL / CARGO_PROFILE_* / RUSTFLAGS, so the
# old minimal `env HOME=... PATH=...` list (sudo's env_reset drops the rest)
# flipped incremental back on and forced a full SECOND workspace build inside
# the netns — ENOSPC mid-link on disk-limited runners (linux-extras-coverage,
# 2026-11-11: ld died with SIGBUS, query-cache.bin "No space left on device").
# Forward the whole environment via `env -0` instead.
# Target selection is --lib --bins --tests: plain `cargo test` also links
# examples (app-demo pulls in all of iced/wgpu — the heaviest link on the
# runner) and benches, and never executes them. Examples/benches/doc-tests
# stay covered by `just clippy --all-targets` and `just test` in the gate jobs.
network-denied:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo test --workspace --locked --no-run --lib --bins --tests
    echo "=== network-denied: running tests under unshare -n ==="
    mapfile -d '' -t forwarded_env < <(env -0)
    run_denied() {
        if command -v unshare >/dev/null 2>&1 && unshare -n true 2>/dev/null; then
            unshare -n cargo test --workspace --locked --lib --bins --tests
        elif command -v sudo >/dev/null 2>&1 && sudo -n unshare -n true 2>/dev/null; then
            sudo -n unshare -n setpriv --reuid="$(id -u)" --regid="$(id -g)" --clear-groups \
                env "${forwarded_env[@]}" cargo test --workspace --locked --lib --bins --tests
        else
            echo "network-denied: unshare not available/permitted on this host, skipping (CI provides it)"
            return 0
        fi
    }
    if ! run_denied; then
        echo "network-denied: tests failed under network namespace"
        exit 1
    fi

# Coverage check (§10.5): requires lcov.info from `cargo llvm-cov`.
# On failure the checker output is appended to $GITHUB_STEP_SUMMARY in CI.
cov-check lcov="target/llvm-cov/lcov.info":
    #!/usr/bin/env bash
    set -euo pipefail
    if ! out=$(cargo xtask cov-check --lcov {{lcov}} 2>&1); then
        echo "$out" >&2
        if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
            {
                echo "### cov-check FAILED (below floor or waiver expired)"
                echo '```'
                echo "$out" | tail -30
                echo '```'
            } >> "$GITHUB_STEP_SUMMARY"
        fi
        exit 1
    fi
    echo "$out"

# Run maintained fuzz targets over generated input (§10.6).
# Rename planning remains excluded while its fuzz target is a prototype; smoke
# membership is intentionally listed here (fuzz/Cargo.toml still builds the
# prototype target). Smoke runs copy only tracked, unignored seeds into a
# fresh corpus so the large ignored corpora never load inside a smoke window.
# 30 s per target locally; G1 uses fuzz-smoke-ci (60 s).
# All fuzz recipes pin --target x86_64-unknown-linux-gnu: cargo-fuzz defaults
# to x86_64-unknown-linux-musl, but current nightlies hard-error on
# -Zsanitizer=address with statically linked musl ("sanitizer is incompatible
# with statically linked libc") and the musl std is not installed by the
# minimal toolchain profile. The host gnu target is always present and
# asan-compatible.
fuzz-smoke:
    #!/usr/bin/env bash
    set -euo pipefail
    cd fuzz
    smoke_root="$(mktemp -d)"
    trap 'rm -rf "$smoke_root"' EXIT
    targets="encoding image_limits parser path_safety scanner frontmatter_patcher parity workspace_layout link_insertion workspace_restore graph_scope read_structure text_match text_worker_protocol replace_plan"
    failed=0
    for target in $targets; do
        corpus_dir="$smoke_root/$target"
        mkdir -p "$corpus_dir"
        while IFS= read -r -d '' seed; do
            cp "$seed" "$corpus_dir/$(basename "$seed")"
        done < <(git ls-files -z --cached --others --exclude-standard -- "corpus/$target" "seeds/$target")
        echo "=== fuzz-smoke: $target (30s) ==="
        if ! cargo +nightly fuzz run "$target" --target x86_64-unknown-linux-gnu "$corpus_dir" -- -max_total_time=30 -rss_limit_mb=4096; then
            echo "FUZZ SMOKE FAILED: $target"
            failed=1
        fi
    done
    exit $failed

# Compile every fuzz target without running them. Drift gate: a target that
# no longer compiles must fail here, not inside a 1 h nightly run (DEBT-7).
fuzz-build:
    #!/usr/bin/env bash
    set -euo pipefail
    cd fuzz
    cargo +nightly fuzz build --target x86_64-unknown-linux-gnu

# G1 variant: 60 s per target (§10.3).
fuzz-smoke-ci:
    #!/usr/bin/env bash
    set -euo pipefail
    cd fuzz
    smoke_root="$(mktemp -d)"
    trap 'rm -rf "$smoke_root"' EXIT
    targets="encoding image_limits parser path_safety scanner frontmatter_patcher parity workspace_layout link_insertion workspace_restore graph_scope read_structure text_match text_worker_protocol replace_plan"
    failed=0
    for target in $targets; do
        corpus_dir="$smoke_root/$target"
        mkdir -p "$corpus_dir"
        while IFS= read -r -d '' seed; do
            cp "$seed" "$corpus_dir/$(basename "$seed")"
        done < <(git ls-files -z --cached --others --exclude-standard -- "corpus/$target" "seeds/$target")
        echo "=== fuzz-smoke-ci: $target (60s) ==="
        if ! cargo +nightly fuzz run "$target" --target x86_64-unknown-linux-gnu "$corpus_dir" -- -max_total_time=60 -rss_limit_mb=4096; then
            echo "FUZZ SMOKE FAILED: $target"
            if [ -n "${GITHUB_STEP_SUMMARY:-}" ]; then
                echo "- ❌ fuzz smoke failed: \`$target\` (crash artifact in fuzz/artifacts/)" >> "$GITHUB_STEP_SUMMARY"
            fi
            failed=1
        fi
    done
    exit $failed

# Developer onboarding (§10.8): install tools + nightly. Idempotent.
# No git hooks are installed — gating lives in CI, not pre-push.
# mold is ensured FIRST (ensure-mold): every link on linux targets goes
# through it, including the tool source-build fallbacks inside xtask setup —
# those must never run with `-fuse-ld=mold` unresolvable (CI 2026-11-21:
# setup died linking proc-macro2 build scripts because install_mold ran
# after the tool installs).
setup: ensure-mold
    cargo xtask setup

# Ensure the mold linker is installed AND resolvable as `ld.mold` — the name
# gcc looks up for `-fuse-ld=mold` (a bare `mold` binary is not enough: with
# the flag unresolvable, gcc's collect2 fails every link with "cannot find
# 'ld'"; reproduced locally 2026-11-21). `.cargo/config.toml` passes the flag
# for linux targets, so this runs before ANY build: `just setup` depends on
# it, and so do the spike-* probe recipes (their CI jobs do not run full
# setup). Ubuntu 26.04 runners ship stale apt lists (see xtask setup's
# ensure_pillow), so a failed install retries once after apt-get update.
# Non-Debian hosts without mold fail loudly: mold is a hard requirement on
# Linux (docs/SETUP.md); `just build-nomold` / `RUSTFLAGS=` are the escape
# hatches. Idempotent.
ensure-mold:
    #!/usr/bin/env bash
    set -euo pipefail
    if command -v mold >/dev/null 2>&1 && command -v ld.mold >/dev/null 2>&1; then
        exit 0
    fi
    if ! command -v apt-get >/dev/null 2>&1; then
        echo "mold (ld.mold) is required to link linux targets (.cargo/config.toml)" >&2
        echo "-fuse-ld=mold; install it manually (apt/pacman: mold), or build without" >&2
        echo "it via 'just build-nomold' / 'RUSTFLAGS= <cargo command>' (system ld; docs/SETUP.md)" >&2
        exit 1
    fi
    if ! sudo apt-get install -y mold; then
        sudo apt-get update
        sudo apt-get install -y mold
    fi
    command -v mold >/dev/null || {
        echo "apt reported success but 'mold' is not on PATH" >&2
        exit 1
    }
    command -v ld.mold >/dev/null || {
        echo "apt reported success but 'ld.mold' is missing (gcc resolves" >&2
        echo "-fuse-ld=mold through it); the distro mold package is too old" >&2
        exit 1
    }

# Headless GPU setup (PLAN-B §5, B2): install lavapipe so a CI runner with no
# graphics card can still create a wgpu device.
#
# `crates/flavite-ui/tests/shader_validation.rs` has two halves. The naga half
# runs everywhere; the *link* half needs a real driver, and with no adapter it
# can only skip. CI sets FLAVITE_REQUIRE_WGPU_ADAPTER=1 next to this recipe so
# that "skipped" becomes a hard failure — this recipe is what supplies the
# device that makes the requirement satisfiable. Idempotent, and a no-op
# where apt-get is absent (macOS/Windows runners never install it).
gpu-setup:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v apt-get >/dev/null 2>&1; then
        echo "gpu-setup: apt-get not found — nothing to install (non-Debian host)."
        exit 0
    fi
    sudo apt-get update
    sudo apt-get install -y --no-install-recommends mesa-vulkan-drivers vulkan-tools
    if command -v vulkaninfo >/dev/null 2>&1; then
        vulkaninfo --summary 2>/dev/null \
            | grep -iE "deviceName|apiVersion" \
            | sort -u \
            || echo "gpu-setup: vulkaninfo reported no devices."
    else
        echo "gpu-setup: vulkaninfo unavailable; the adapter requirement will surface the real error."
    fi

# Linux-only rendered UI smoke: real iced window under Xvfb + lavapipe, with a
# PNG emitted to target/ui-visual/ for human/agent inspection.
ui-visual-smoke:
    xvfb-run -a -s "-screen 0 1280x900x24" bash scripts/ui-visual-smoke-linux.sh

# Linux-only dependencies for the rendered UI smoke. Kept separate from
# gpu-setup so shader validation and visual window capture remain distinct.
ui-visual-setup:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v apt-get >/dev/null 2>&1; then
        echo "ui-visual-setup: apt-get not found; install Xvfb, xdotool, and ImageMagick manually."
        exit 2
    fi
    sudo apt-get update
    sudo apt-get install -y --no-install-recommends xvfb xdotool imagemagick python3-pil tesseract-ocr

# Full cleanup (§10.10): removes target/, fuzz/target/, fuzz/artifacts/,
# profiling intermediates. Pass --dry-run to preview without removing.
# RFC-0003 §16.1: headless workspace gates. During partial implementation
# the profile argument limits scope to capabilities not yet shipped; it can
# never disable a completed slice's gate (W01 runs additively inside W02+).
workspace-contracts profile="W09":
    bash scripts/check-workspace-contracts.sh {{profile}}

workspace-gate profile="W09":
    #!/usr/bin/env bash
    set -euo pipefail
    case "{{profile}}" in
        W0[1-9]) slice="{{profile}}"; stage="${slice#W0}" ;;
        W1[012]) slice="{{profile}}"; stage="${slice#W}" ;;
        *) echo "Expected W01–W11" >&2; exit 2 ;;
    esac
    just workspace-contracts "{{profile}}"
    cargo test -p xtask --test workspace_gates
    cargo test -p flavite-ui --test runtime_accessibility
    if (( stage >= 2 )); then
        cargo test -p flavite-workspace
        cargo test -p flavite-ui --test workspace_layout
        cargo test -p flavite-api --test open_flights
    fi
    if (( stage >= 3 )); then
        cargo test -p flavite-editor
        cargo test -p flavite-ui --test shared_views
        cargo test -p flavite-api --test host_boundary
    fi
    if (( stage >= 4 )); then
        cargo test -p flavite-ui --test context_routing
        cargo test -p flavite-api --test query_service
    fi
    if (( stage >= 5 )); then
        cargo test -p flavite-syntax --test link_insert_properties
        cargo test -p flavite-api --test semantic_links
        cargo test -p flavite-ui --test link_target
    fi
    if (( stage >= 6 )); then
        cargo test -p flavite-api --test workspace_storage
        cargo test -p flavite-ui --test workspace_restore
    fi
    if (( stage >= 7 )); then
        cargo test -p flavite-graph
        cargo test -p flavite-ui --test shader_validation
    fi
    if (( stage >= 8 )); then
        cargo test -p flavite-graph-protocol
        cargo test -p flavite-api --test graph_projection --test link_occurrences
        cargo test -p flavite-index --test graph_identity
        cargo test -p flavite-buffer --test revision_history
        cargo test -p flavite-ui --test graph_filter_context
    fi
    if (( stage >= 9 )); then
        cargo test -p flavite-syntax --test read_structure
        cargo test -p flavite-api --test property_edits --test embed_limits
        cargo test -p flavite-ui --test read_mode --test embed_limits
        cargo test -p flavite-fs --features fault --test contained_read
    fi
    if (( stage >= 10 )); then
        cargo test -p flavite-ui --test knowledge_workflow --test navigation_identity
        cargo test -p flavite-api --test workspace_search
    fi
    if (( stage >= 11 )); then
        cargo test -p flavite-ui --test appearance_preferences --test visual_contract
        cargo test -p flavite-workspace --test geometry_matrix
    fi
    if (( stage >= 12 )); then
        cargo test -p flavite-ui --test close_safety --test shutdown
        cargo test -p flavite-api --test recovery_close
        just fault-tests
    fi

# RFC-0006 §11 workbench source gates: the cumulative contract checker for
# the highest completed slice (S00..S11; S01 extends S00 for source-search)
# plus the xtask gate/ownership tests.
workbench-gate SLICE:
    bash scripts/check-workbench-contracts.sh {{SLICE}}
    cargo test -p xtask --test workbench_gates --test workbench_ownership

workspace-graph-visual backend="canvas":
    bash scripts/workspace-visual-linux.sh --scenario filtered-unsaved-graph --backend {{backend}} --require-backend

# RFC-0003 §31.1: real Linux window input, semantic checkpoints, screenshots,
# and an evidence manifest.
workspace-visual *scenario="layout":
    bash scripts/workspace-visual-linux.sh --scenario {{scenario}}

# RFC-0003 §31.1: native backend IME/a11y check runner; an absent required
# backend returns incomplete/nonzero.
workspace-native:
    bash scripts/workspace-native-accessibility-linux.sh

clean *args:
    cargo xtask clean {{args}}

# Post-gate garbage collection (§10.10): threshold-based with retention —
# over budget it removes incremental caches, sweeps previous-build artifacts
# older than the retention window (keeping the current build), and only then
# considers the wholesale wipe. Runs after every gate.
gc:
    cargo xtask gc

# Budget-independent sweep of previous-build artifacts (default: older than
# 1 day — variant sets accumulate within minutes, not days, so the window is
# tight on purpose; the cost of sweeping a still-valid old artifact is one
# cheap recompile). `just gc-stale` keeps everything from the last 24h;
# `just gc-stale 0` is equivalent to a full clean.
gc-stale days="1":
    cargo xtask gc --stale-only --stale-days {{days}}

# --- Releases (GoReleaser, see .goreleaser.yaml and docs/RELEASING.md) ---
# CI (release.yml) runs these verbatim, so local == CI (D-9). All three need
# `goreleaser` on PATH; the snapshot/release recipes additionally need `zig`
# and `cargo-zigbuild` (pinned install commands in docs/RELEASING.md).

# Validate .goreleaser.yaml. Fast; runs on every PR via release.yml.
release-check:
    goreleaser check

# Full pipeline locally without publishing anything (builds both linux
# targets, tarballs, .deb, AUR PKGBUILD into dist/).
release-snapshot:
    goreleaser release --snapshot --clean

# Real release. CI only, on v* tag pushes; needs GITHUB_TOKEN with
# contents: write (release.yml provides it).
release:
    goreleaser release --clean

# Build the x86_64 AppImage from a goreleaser tarball (snapshot or release)
# into <out-dir>, then smoke-test the CLI from inside the image. CI runs this
# verbatim (release.yml). Needs no host tools: appimagetool is pinned and
# downloaded by the script itself (see scripts/package-appimage.sh).
release-appimage tarball out-dir="dist":
    bash scripts/package-appimage.sh {{tarball}} {{out-dir}}
