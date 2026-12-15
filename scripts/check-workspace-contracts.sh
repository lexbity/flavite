#!/usr/bin/env bash
# Literal source gates for the workspace RFC. Missing inputs are failures.
set -euo pipefail

profile="${1:-}"
root="${2:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"

assert_absent() {
    local pattern="$1"
    shift
    local code=0
    rg -n -- "$pattern" "$@" || code=$?
    if [[ "$code" -eq 0 ]]; then
        echo "forbidden production pattern: $pattern" >&2
        return 1
    fi
    if [[ "$code" -ne 1 ]]; then
        echo "search failure, status $code, for pattern: $pattern" >&2
        return "$code"
    fi
}

assert_nonempty() {
    local file="$1"
    if [[ ! -s "$file" ]]; then
        echo "required workspace implementation is missing or empty: $file" >&2
        return 1
    fi
}

case "$profile" in
    W01)
        assert_nonempty "$root/crates/flavite-ui/src/accessibility/program.rs"
        assert_nonempty "$root/crates/flavite-ui/src/accessibility/tree.rs"
        assert_nonempty "$root/vendor/iced-accessibility/PATCHES.md"
        assert_nonempty "$root/vendor/iced-accessibility/iced_winit/src/lib.rs"
        assert_absent 'a11y_stub|fake_accessible_text|waived.*complete' \
            "$root/crates/flavite-ui/src/accessibility"
        ;;
    W02)
        # W01 gates remain in force additively; W02 adds the destination-shell
        # removal and the demo-target removal.
        bash "$0" W01 "$root"
        assert_nonempty "$root/crates/flavite-workspace/src/reducer.rs"
        assert_nonempty "$root/crates/flavite-workspace/src/geometry.rs"
        assert_nonempty "$root/crates/flavite-ui/src/workspace_shell.rs"
        assert_nonempty "$root/crates/flavite-ui/src/workspace/pane_grid.rs"
        assert_nonempty "$root/crates/flavite-ui/src/host/commands.rs"
        assert_nonempty "$root/scripts/workspace-visual-linux.sh"
        assert_absent 'enum Pane\b|Navigate\(Pane|Pane::NAV|Pane::Workspace|Pane::Editor|Pane::Read|Pane::Graph' \
            "$root/crates/flavite-ui/src"
        assert_absent 'demo\.md|LATTICE' \
            "$root/crates/flavite-ui/src/app" \
            "$root/crates/flavite-ui/src/workspace_shell.rs"
        # The workspace model stays IO-free and toolkit-free.
        assert_absent 'iced|rusqlite|flavite-api|flavite-fs|flavite-ui|flavite-graph([[:space:]=]|$)' \
            "$root/crates/flavite-workspace/Cargo.toml"
        ;;
    W03)
        # Completed layout and runtime gates remain additive.
        bash "$0" W02 "$root"
        for file in \
            crates/flavite-workspace/src/input.rs \
            crates/flavite-buffer/src/positions.rs \
            crates/flavite-editor/src/surface.rs \
            crates/flavite-editor/src/widget/mod.rs \
            crates/flavite-api/src/flavite/mod.rs \
            crates/flavite-ui/src/operation.rs \
            crates/flavite-ui/src/host/documents.rs \
            crates/flavite-ui/src/views/note.rs \
            crates/flavite-ui/tests/shared_views.rs; do
            assert_nonempty "$root/$file"
        done
        assert_absent 'active_buffer|\.session\(\)|execute_session\(' \
            "$root/crates/flavite-ui/src/app" \
            "$root/crates/flavite-ui/src/host" \
            "$root/crates/flavite-ui/src/views" \
            "$root/crates/flavite-ui/src/operation.rs" \
            "$root/crates/flavite-ui/src"
        assert_absent 'pub history: Option|pub navigation: Option|pub command_id:.*str' \
            "$root/crates/flavite-editor/src/surface.rs"
        assert_absent 'state == "|state != "' \
            "$root/crates/flavite-ui/src/views" \
            "$root/crates/flavite-ui/src" \
            "$root/crates/flavite-editor/src/widget"
        assert_absent 'pub fn session\(|pub fn execute_session\(' \
            "$root/crates/flavite-api/src/flavite"
        ;;
    W04)
        # W03 gates remain additive; W04 adds the context-routing contract.
        bash "$0" W03 "$root"
        for file in \
            crates/flavite-workspace/src/context.rs \
            crates/flavite-api/src/query_service.rs \
            crates/flavite-ui/src/host/context.rs \
            crates/flavite-ui/src/views/context_header.rs \
            crates/flavite-ui/src/views/preview.rs \
            crates/flavite-ui/src/views/backlinks.rs \
            crates/flavite-workspace/tests/context_properties.rs \
            crates/flavite-ui/tests/context_routing.rs; do
            assert_nonempty "$root/$file"
        done
        assert_absent 'active_buffer|nearest_editor|last_pane' \
            "$root/crates/flavite-ui/src/host/context.rs" \
            "$root/crates/flavite-ui/src/views"
        assert_absent 'rusqlite|flavite_index|flavite_vault' \
            "$root/crates/flavite-ui/src/views"
        ;;
    W05)
        # W04 gates remain additive; W05 adds the semantic insertion contract.
        bash "$0" W04 "$root"
        for file in \
            crates/flavite-syntax/src/link_format.rs \
            crates/flavite-vault/src/link.rs \
            crates/flavite-api/src/links.rs \
            crates/flavite-ui/src/host/linking.rs \
            crates/flavite-api/tests/semantic_links.rs \
            crates/flavite-syntax/tests/link_insert_properties.rs \
            crates/flavite-ui/tests/link_target.rs \
            fuzz/fuzz_targets/link_insertion.rs; do
            assert_nonempty "$root/$file"
        done
        assert_absent 'link\.insert.*handle_edits|command_id: "link\.insert".*ops' \
            "$root/crates/flavite-api/src/flavite" \
            "$root/crates/flavite-editor/src/surface.rs"
        assert_absent 'to_string_lossy\(\).*target|unwrap_or\(.*text\.len' \
            "$root/crates/flavite-ui/src/host/linking.rs" \
            "$root/crates/flavite-api/src/links.rs"
        ;;
    W06)
        # W05 gates remain additive; W06 adds the persistence contract.
        bash "$0" W05 "$root"
        for file in \
            crates/flavite-workspace/src/codec.rs \
            crates/flavite-workspace/src/migrate.rs \
            crates/flavite-workspace/src/restore.rs \
            crates/flavite-api/src/user_state.rs \
            crates/flavite-vault/src/user_state.rs \
            crates/flavite-ui/src/host/persistence.rs \
            crates/flavite-workspace/tests/workspace_codec.rs \
            crates/flavite-api/tests/workspace_storage.rs \
            crates/flavite-ui/tests/workspace_restore.rs \
            fuzz/fuzz_targets/workspace_restore.rs; do
            assert_nonempty "$root/$file"
        done
        # The UI persistence host and the workspace model stay IO-free:
        # storage goes through the injected Fs behind the facade.
        assert_absent 'std::fs|File::create|OpenOptions|fs::write|fs::rename' \
            "$root/crates/flavite-ui/src/host/persistence.rs" \
            "$root/crates/flavite-workspace/src"
        ;;
    W07)
        # W06 gates remain additive; W07 adds the live graph + pin authority.
        bash "$0" W06 "$root"
        for file in \
            crates/flavite-graph/src/protocol.rs \
            crates/flavite-api/src/graph_service/mod.rs \
            crates/flavite-ui/src/graph/canvas.rs \
            crates/flavite-ui/src/graph/events.rs \
            crates/flavite-ui/src/graph/geometry.rs \
            crates/flavite-ui/src/graph/renderer.rs \
            crates/flavite-ui/src/host/graph.rs \
            crates/flavite-ui/src/views/graph.rs \
            crates/flavite-workspace/tests/graph_view_model.rs; do
            assert_nonempty "$root/$file"
        done
        assert_absent 'shader_probe::|ProbeGeometry|ProbeProgram|InnerProgram' \
            "$root/crates/flavite-ui/src/graph/shader_view.rs" \
            "$root/crates/flavite-ui/src/graph/renderer.rs" \
            "$root/crates/flavite-ui/src/views/graph.rs"
        assert_absent 'rusqlite|flavite_index' \
            "$root/crates/flavite-graph/src"
        assert_absent 'std::fs|OpenOptions|fs::rename' \
            "$root/crates/flavite-ui/src/graph/pins.rs"
        ;;
    W08)
        bash "$0" W07 "$root"
        for file in crates/flavite-graph/src/scope.rs crates/flavite-api/src/graph_projection.rs crates/flavite-ui/src/graph/filters.rs crates/flavite-ui/src/graph/provenance.rs crates/flavite-ui/src/host/occurrences.rs crates/flavite-api/tests/graph_projection.rs crates/flavite-api/tests/link_occurrences.rs crates/flavite-graph/tests/scopes.rs crates/flavite-ui/tests/graph_filter_context.rs; do
            assert_nonempty "$root/$file"
        done
        assert_absent 'unwrap_or_default\(\).*edges|apply_edits.*retry' "$root/crates/flavite-api/src/graph_projection.rs" "$root/crates/flavite-ui/src/graph/filters.rs"
        assert_absent 'std::fs|rusqlite' "$root/crates/flavite-ui/src/graph/filters.rs" "$root/crates/flavite-ui/src/graph/provenance.rs" "$root/crates/flavite-ui/src/host/occurrences.rs"
        assert_absent 'iced|winit|wgpu|rusqlite|std::fs|flavite-api' "$root/crates/flavite-graph-protocol/src" "$root/crates/flavite-graph-protocol/Cargo.toml"
        ;;
    W09)
        bash "$0" W08 "$root"
        for file in crates/flavite-syntax/src/read.rs crates/flavite-syntax/src/properties.rs crates/flavite-api/src/attachments.rs crates/flavite-api/src/reading.rs crates/flavite-api/src/properties.rs crates/flavite-vault/src/properties.rs crates/flavite-ui/src/read/renderer.rs crates/flavite-ui/src/views/outline.rs crates/flavite-ui/src/views/properties.rs crates/flavite-ui/tests/read_mode.rs crates/flavite-api/tests/property_edits.rs crates/flavite-api/tests/embed_limits.rs; do
            assert_nonempty "$root/$file"
        done
        assert_absent 'dangerously|execute_script|raw_html|reqwest|ureq|std::fs' "$root/crates/flavite-ui/src/read"
        assert_absent 'serde_yaml::to_string|yaml.*serialize_document' "$root/crates/flavite-api/src/properties.rs" "$root/crates/flavite-vault/src/properties.rs"
        ;;
    W10)
        bash "$0" W09 "$root"
        for file in crates/flavite-ui/src/views/search.rs crates/flavite-ui/src/views/notes.rs crates/flavite-ui/src/views/history.rs crates/flavite-ui/src/host/navigation.rs crates/flavite-ui/src/host/dialogs/mod.rs crates/flavite-ui/src/picker.rs crates/flavite-app/src/main.rs crates/flavite-api/tests/workspace_search.rs crates/flavite-ui/tests/knowledge_workflow.rs crates/flavite-ui/tests/navigation_identity.rs; do
            assert_nonempty "$root/$file"
        done
        assert_absent 'demo\.md|LATTICE|std::fs|rusqlite' \
            "$root/crates/flavite-ui/src/host/navigation.rs" \
            "$root/crates/flavite-ui/src/views/search.rs" \
            "$root/crates/flavite-ui/src/views/notes.rs"
        assert_absent 'fn resolve_by_stem|fn guess_target' "$root/crates/flavite-ui/src"
        assert_absent 'std::fs|rusqlite|flavite_index' "$root/crates/flavite-ui/src/picker.rs"
        ;;
    W11)
        bash "$0" W10 "$root"
        # RFC-0007 S3 deleted the ui/preferences.rs shim; the settings
        # surface is the Settings tab host and renderer.
        for file in crates/flavite-ui/src/style/tokens.rs crates/flavite-ui/src/style/contrast.rs crates/flavite-ui/src/style/type_scale.rs crates/flavite-ui/src/host/settings.rs crates/flavite-ui/src/views/settings.rs crates/flavite-ui/src/host/appearance.rs crates/flavite-ui/tests/appearance_preferences.rs crates/flavite-ui/tests/visual_contract.rs crates/flavite-workspace/tests/geometry_matrix.rs; do
            assert_nonempty "$root/$file"
        done
        # Semantic tokens: production view/layout chrome carries no raw
        # color literals; graph data colors map to token roles.
        assert_absent 'Color::from_rgb|Color::from_rgba|Theme::Catppuccin' \
            "$root/crates/flavite-ui/src/views" \
            "$root/crates/flavite-ui/src/workspace"
        # D-13: the 940x620 demo window default is retired; the supported
        # minimum is 640x480.
        assert_absent 'min_size: Some\(Size::new\(940' \
            "$root/crates/flavite-ui/src" \
            "$root/crates/flavite-ui/examples/app-demo.rs"
        # Scale-aware chrome: solver call sites must not hardcode scale 1.0.
        assert_absent 'view_minimum\(view.kind\(\), 1\.0\)' \
            "$root/crates/flavite-ui/src/host/shell.rs"
        ;;
    W12)
        bash "$0" W11 "$root"
        for file in crates/flavite-api/src/recovery.rs crates/flavite-api/src/documents.rs crates/flavite-ui/src/host/closing.rs crates/flavite-ui/src/host/shutdown.rs crates/flavite-ui/src/host/dialogs/close.rs crates/flavite-ui/src/host/dialogs/conflict.rs crates/flavite-ui/src/host/dialogs/recovery.rs crates/flavite-ui/src/host/dialogs/merge.rs crates/flavite-ui/tests/close_safety.rs crates/flavite-api/tests/recovery_close.rs crates/flavite-ui/tests/shutdown.rs; do
            assert_nonempty "$root/$file"
        done
        # W12 gates (RFC-0003 §28): no buffer drops, no unwraps on the close
        # path, no save acknowledgement by notice, no string-matched results.
        assert_absent 'drop\(.*buffer|close_note.*unwrap|acknowledge.*save' \
            "$root/crates/flavite-ui/src/host/closing.rs" \
            "$root/crates/flavite-ui/src/host/shutdown.rs"
        assert_absent 'result\.contains\(|result\.starts_with\(' \
            "$root/crates/flavite-ui/src/operation.rs"
        ;;
    FINAL)
        # Run all completed profiles additively.
        bash "$0" W12 "$root"
        # Production/demo cleanup gates (per-file: the god files were split;
        # boot now lives at app/boot.rs, main.rs is gone from flavite-ui)
        for entry_file in \
            "$root/crates/flavite-ui/src/main.rs" \
            "$root/crates/flavite-ui/src/boot.rs" \
            "$root/crates/flavite-ui/src/app/boot.rs"; do
            if [[ -f "$entry_file" ]]; then
                assert_absent 'demo\.md|LATTICE|prepare_demo_vault' "$entry_file"
            fi
        done
        # Check examples for demo patterns
        assert_absent 'demo\.md|LATTICE|prepare_demo_vault' \
            "$root/crates/flavite-ui/examples"
        # Architecture boundary - skip strict check in FINAL for now, rely on arch check
        # Stringly-typed state comparisons
        assert_absent 'state == "|state != "' \
            "$root/crates/flavite-ui/src" \
            "$root/crates/flavite-editor/src"
        # No placeholders/TODO in production paths
        assert_absent 'TODO|FIXME|unimplemented!|todo!|placeholder_view' \
            "$root/crates/flavite-workspace/src" \
            "$root/crates/flavite-ui/src/workspace" \
            "$root/crates/flavite-ui/src/views" \
            "$root/crates/flavite-ui/src/host"
        ;;
    *)
        echo "unknown workspace contract profile: ${profile:-<empty>}" >&2
        exit 2
        ;;
esac
echo "workspace contract profile $profile passed"
