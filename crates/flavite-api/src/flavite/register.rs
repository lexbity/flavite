use super::handlers::*;
use super::*;

impl Flavite {
    /// Register built-in commands.
    ///
    /// Every command has one canonical ID, schema, and handler.
    pub(super) fn register_builtin_commands(&self) -> Result<(), FlaviteError> {
        let registrations: Vec<HandlerRegistration> = vec![
            (
                "note.open",
                "Open note",
                ArgSchema::typed::<OpenArgs>(),
                handle_open,
            ),
            (
                "note.close",
                "Close note",
                ArgSchema::typed::<crate::documents::CloseArgs>(),
                handle_close,
            ),
            (
                "note.save",
                "Save note",
                ArgSchema::typed::<PathBuf>(),
                handle_save,
            ),
            (
                "property.set",
                "Set note property",
                ArgSchema::typed::<crate::PropertyEditArgs>(),
                handle_property,
            ),
            (
                "task.toggle",
                "Toggle note task",
                ArgSchema::typed::<crate::TaskEditArgs>(),
                handle_task,
            ),
            (
                "apply_edits",
                "Apply edits",
                ArgSchema::typed::<ApplyEditsArgs>(),
                handle_edits,
            ),
            (
                "note.reopen_encoding",
                "Reopen note with encoding",
                ArgSchema::typed::<crate::note_encoding::ReopenEncodingArgs>(),
                crate::note_encoding::handle_reopen_encoding,
            ),
            (
                "note.convert_encoding",
                "Convert note encoding",
                ArgSchema::typed::<crate::note_encoding::ConvertEncodingArgs>(),
                crate::note_encoding::handle_convert_encoding,
            ),
            (
                "text.prepare_replace",
                "Prepare literal replacement",
                ArgSchema::typed::<crate::text_edit::PrepareReplaceArgs>(),
                crate::text_edit::handle_prepare_replace,
            ),
            (
                "text.find",
                "Find matches in the current buffer",
                ArgSchema::typed::<crate::text_edit::FindArgs>(),
                crate::text_edit::handle_find,
            ),
            (
                "text.apply_replace",
                "Apply prepared replacement",
                ArgSchema::typed::<crate::text_edit::ApplyReplaceArgs>(),
                crate::text_edit::handle_apply_replace,
            ),
            (
                "text.replace_plan",
                "Compute replace plan over scope spans (FEUX-0006 E-5)",
                ArgSchema::typed::<crate::text_edit::ReplacePlanArgs>(),
                crate::text_edit::handle_replace_plan,
            ),
            (
                "source_find.start",
                "Find in vault source",
                ArgSchema::typed::<crate::replace::SourceFindStartArgs>(),
                crate::replace::handle_source_find_start,
            ),
            (
                "source_find.page",
                "Source find continuation page",
                ArgSchema::typed::<crate::replace::SourceFindPageArgs>(),
                crate::replace::handle_source_find_page,
            ),
            (
                "source_find.close",
                "Close source find session",
                ArgSchema::typed::<crate::replace::SourceFindCloseArgs>(),
                crate::replace::handle_source_find_close,
            ),
            (
                "replace.preview",
                "Preview vault replacement",
                ArgSchema::typed::<crate::replace::ReplacePreviewArgs>(),
                crate::replace::handle_replace_preview,
            ),
            (
                "replace.preview_close",
                "Release a replacement preview",
                ArgSchema::typed::<crate::replace::ReplacePreviewCloseArgs>(),
                crate::replace::handle_preview_close,
            ),
            (
                "replace.select",
                "Select preview notes",
                ArgSchema::typed::<crate::replace::ReplaceSelectArgs>(),
                crate::replace::handle_replace_select,
            ),
            (
                "replace.status",
                "Replacement preview status",
                ArgSchema::typed::<crate::replace::ReplaceStatusArgs>(),
                crate::replace::handle_replace_status,
            ),
            (
                "replace.apply",
                "Apply the sealed replacement preview",
                ArgSchema::typed::<crate::replace::ReplaceApplyArgs>(),
                crate::replace::handle_replace_apply,
            ),
            (
                "replace.cancel",
                "Cancel a replacement job",
                ArgSchema::typed::<crate::replace::ReplaceCancelArgs>(),
                crate::replace::handle_replace_cancel,
            ),
            (
                "replace.resume",
                "Resume a replacement job",
                ArgSchema::typed::<crate::replace::ReplaceResumeArgs>(),
                crate::replace::handle_replace_resume,
            ),
            (
                "replace.job_status",
                "Replacement job status",
                ArgSchema::typed::<crate::replace::ReplaceJobStatusArgs>(),
                crate::replace::handle_replace_job_status,
            ),
            (
                "replace.revert",
                "Revert an applied replacement job",
                ArgSchema::typed::<crate::replace::ReplaceRevertArgs>(),
                crate::replace::handle_replace_revert,
            ),
            (
                "link.prepare",
                "Prepare link insertion",
                ArgSchema::typed::<crate::links::LinkPrepareArgs>(),
                handle_link_prepare,
            ),
            (
                "link.prepare_remove",
                "Prepare connection removal",
                ArgSchema::typed::<crate::links::LinkRemovalArgs>(),
                handle_link_prepare_remove,
            ),
            (
                "link.remove",
                "Remove connection occurrence",
                ArgSchema::typed::<crate::links::LinkInsertArgs>(),
                handle_link_remove,
            ),
            (
                "link.insert",
                "Insert link",
                ArgSchema::custom(crate::links::validate_link_insert_args),
                handle_link_insert,
            ),
            (
                "buffer.seal_undo_group",
                "Close editor typing group",
                ArgSchema::typed::<BufferRevisionArgs>(),
                handle_seal_undo_group,
            ),
            (
                "editor.issue_operation",
                "Issue an editor operation ticket",
                ArgSchema::typed::<crate::editor_commands::IssueOperationArgs>(),
                crate::editor_commands::handle_issue_operation,
            ),
            (
                "editor.cancel_operation",
                "Cancel a pending editor operation",
                ArgSchema::typed::<crate::editor_commands::CancelOperationArgs>(),
                crate::editor_commands::handle_cancel_operation,
            ),
            (
                "editor.cancel_selection",
                "Cancel a pending match collection",
                ArgSchema::typed::<crate::editor_commands::CancelSelectionArgs>(),
                crate::editor_commands::handle_cancel_selection,
            ),
            (
                "editor.type",
                "Type at selections",
                ArgSchema::typed::<crate::editor_commands::EditorTypeArgs>(),
                crate::editor_commands::handle_editor_type,
            ),
            (
                "editor.backspace",
                "Backspace at selections",
                ArgSchema::typed::<crate::editor_commands::EditorKeyInputArgs>(),
                crate::editor_commands::handle_editor_backspace,
            ),
            (
                "editor.forward_delete",
                "Delete forward at selections",
                ArgSchema::typed::<crate::editor_commands::EditorKeyInputArgs>(),
                crate::editor_commands::handle_editor_forward_delete,
            ),
            (
                "editor.newline",
                "Newline at selections",
                ArgSchema::typed::<crate::editor_commands::EditorKeyInputArgs>(),
                crate::editor_commands::handle_editor_newline,
            ),
            (
                "editor.delete",
                "Delete selection",
                ArgSchema::typed::<crate::editor_commands::EditorDeleteArgs>(),
                crate::editor_commands::handle_editor_delete,
            ),
            (
                "editor.keep_primary",
                "Keep primary selection",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_keep_primary,
            ),
            (
                "editor.collapse",
                "Collapse selections to carets",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_collapse,
            ),
            (
                "editor.clear_selection",
                "Clear selection",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_clear_selection,
            ),
            (
                "editor.change",
                "Change selection",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_editor_change,
            ),
            (
                "editor.cut",
                "Cut selection",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_editor_cut,
            ),
            (
                "editor.paste",
                "Paste to every selection",
                ArgSchema::typed::<crate::editor_commands::EditorPasteArgs>(),
                crate::editor_commands::handle_editor_paste,
            ),
            (
                "editor.copy",
                "Copy selection",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_editor_copy,
            ),
            (
                "editor.select_word",
                "Select word",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_select_word,
            ),
            (
                "editor.select_line",
                "Select line",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_select_line,
            ),
            (
                "editor.insert_start",
                "Type before selection",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_insert_start,
            ),
            (
                "editor.insert_end",
                "Type after selection",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_insert_end,
            ),
            (
                "editor.insert_line_start",
                "Type at line start",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_insert_line_start,
            ),
            (
                "editor.insert_line_end",
                "Type at line end",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_insert_line_end,
            ),
            (
                "editor.open_above",
                "Open line above",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_open_above,
            ),
            (
                "editor.open_below",
                "Open line below",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_open_below,
            ),
            (
                "editor.toggle_caret",
                "Toggle caret at position",
                ArgSchema::typed::<crate::editor_commands::EditorToggleCaretArgs>(),
                crate::editor_commands::handle_toggle_caret,
            ),
            (
                "editor.move",
                "Move every selection",
                ArgSchema::typed::<crate::editor_commands::EditorMoveArgs>(),
                crate::editor_commands::handle_editor_move,
            ),
            (
                "editor.find_char",
                "Find one character from every selection",
                ArgSchema::typed::<crate::editor_commands::EditorFindCharArgs>(),
                crate::editor_commands::handle_find_char,
            ),
            (
                "editor.add_caret_above",
                "Add caret on the row above",
                ArgSchema::typed::<crate::editor_commands::EditorAddCaretsArgs>(),
                crate::editor_commands::handle_add_caret_above,
            ),
            (
                "editor.add_caret_below",
                "Add caret on the row below",
                ArgSchema::typed::<crate::editor_commands::EditorAddCaretsArgs>(),
                crate::editor_commands::handle_add_caret_below,
            ),
            (
                "editor.rotate_primary",
                "Rotate the primary selection",
                ArgSchema::typed::<crate::editor_commands::EditorRotateArgs>(),
                crate::editor_commands::handle_rotate_primary,
            ),
            (
                "editor.flip_selections",
                "Flip every selection",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_flip_selections,
            ),
            (
                "editor.trim_selections",
                "Trim every selection",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_trim_selections,
            ),
            (
                "editor.invert_selections",
                "Invert selections line-bounded",
                ArgSchema::typed::<crate::editor_commands::EditorSelectionOnlyArgs>(),
                crate::editor_commands::handle_invert_selections,
            ),
            (
                "editor.select_matches",
                "Select all matches of a query",
                ArgSchema::typed::<crate::editor_commands::EditorSelectMatchesArgs>(),
                crate::editor_commands::handle_select_matches,
            ),
            (
                "editor.split_selection",
                "Select the gaps between matches",
                ArgSchema::typed::<crate::editor_commands::EditorSelectMatchesArgs>(),
                crate::editor_commands::handle_split_selection,
            ),
            (
                "editor.keep_matching",
                "Keep selections containing matches",
                ArgSchema::typed::<crate::editor_commands::EditorKeepMatchingArgs>(),
                crate::editor_commands::handle_keep_matching,
            ),
            // FEUX-0004 X01: Transform family
            (
                "editor.case_upper",
                "Uppercase",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_case_upper,
            ),
            (
                "editor.case_lower",
                "Lowercase",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_case_lower,
            ),
            (
                "editor.case_swap",
                "Swap case",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_case_swap,
            ),
            (
                "editor.case_title",
                "Title case",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_case_title,
            ),
            (
                "editor.number_inc",
                "Increment number",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_number_inc,
            ),
            (
                "editor.number_dec",
                "Decrement number",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_number_dec,
            ),
            (
                "editor.number_sequence",
                "Number sequence",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_number_sequence,
            ),
            // FEUX-0004 X01: Lines family
            (
                "editor.lines_sort_asc",
                "Sort lines ascending",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_lines_sort_asc,
            ),
            (
                "editor.lines_sort_desc",
                "Sort lines descending",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_lines_sort_desc,
            ),
            (
                "editor.lines_sort_numeric",
                "Sort lines numeric",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_lines_sort_numeric,
            ),
            (
                "editor.lines_join",
                "Join lines",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_lines_join,
            ),
            (
                "editor.lines_duplicate",
                "Duplicate lines",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_lines_duplicate,
            ),
            (
                "editor.lines_dedupe",
                "Deduplicate lines",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_lines_dedupe,
            ),
            (
                "editor.lines_shuffle",
                "Shuffle lines",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_lines_shuffle,
            ),
            (
                "editor.lines_move_up",
                "Move lines up",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_lines_move_up,
            ),
            (
                "editor.lines_move_down",
                "Move lines down",
                ArgSchema::typed::<crate::editor_commands::EditorMutateArgs>(),
                crate::editor_commands::handle_lines_move_down,
            ),
            // FEUX-0005 X01: Indent family
            (
                "editor.indent",
                "Indent",
                ArgSchema::typed::<crate::editor_commands::EditorIndentArgs>(),
                crate::editor_commands::handle_editor_indent,
            ),
            (
                "editor.dedent",
                "Dedent",
                ArgSchema::typed::<crate::editor_commands::EditorIndentArgs>(),
                crate::editor_commands::handle_editor_dedent,
            ),
            // FEUX-0005 X02: Whitespace conversion
            (
                "editor.tabs_to_spaces",
                "Tabs → Spaces",
                ArgSchema::typed::<crate::editor_commands::EditorReWhitespaceArgs>(),
                crate::editor_commands::handle_editor_tabs_to_spaces,
            ),
            (
                "editor.spaces_to_tabs",
                "Spaces → Tabs",
                ArgSchema::typed::<crate::editor_commands::EditorReWhitespaceArgs>(),
                crate::editor_commands::handle_editor_spaces_to_tabs,
            ),
            // FEUX-0004 X03: Align and Goto-line
            (
                "editor.lines_align",
                "Align lines",
                ArgSchema::typed::<crate::editor_commands::EditorLinesAlignArgs>(),
                crate::editor_commands::handle_lines_align,
            ),
            (
                "editor.goto_line",
                "Go to line",
                ArgSchema::typed::<crate::editor_commands::EditorGotoLineArgs>(),
                crate::editor_commands::handle_goto_line,
            ),
            (
                "editor.surround_add",
                "Surround add",
                ArgSchema::typed::<crate::editor_commands::EditorSurroundAddArgs>(),
                crate::editor_commands::handle_surround_add,
            ),
            (
                "editor.surround_delete",
                "Surround delete",
                ArgSchema::typed::<crate::editor_commands::EditorSurroundDeleteArgs>(),
                crate::editor_commands::handle_surround_delete,
            ),
            (
                "editor.surround_change",
                "Surround change",
                ArgSchema::typed::<crate::editor_commands::EditorSurroundChangeArgs>(),
                crate::editor_commands::handle_surround_change,
            ),
            (
                "buffer.history_page",
                "List editing history",
                ArgSchema::typed::<EditingHistoryArgs>(),
                handle_editing_history,
            ),
            (
                "buffer.restore_state",
                "Restore editing state",
                ArgSchema::typed::<RestoreEditingStateArgs>(),
                handle_restore_editing_state,
            ),
            (
                "buffer.undo",
                "Undo",
                ArgSchema::typed::<HistoryOperationArgs>(),
                handle_undo,
            ),
            (
                "buffer.redo",
                "Redo",
                ArgSchema::typed::<HistoryOperationArgs>(),
                handle_redo,
            ),
            (
                "vault.reconcile",
                "Reconcile vault",
                ArgSchema::typed::<ReconcileArgs>(),
                handle_reconcile,
            ),
            (
                "note.rename",
                "Rename note",
                ArgSchema::typed::<RenameArgs>(),
                handle_rename,
            ),
            (
                "conflict.resolve",
                "Resolve conflict",
                ArgSchema::typed::<ResolveArgs>(),
                handle_resolve,
            ),
            (
                "note.create",
                "Create note",
                ArgSchema::typed::<PathBuf>(),
                handle_create,
            ),
            (
                "note.history",
                "Note history",
                ArgSchema::typed::<HistoryArgs>(),
                handle_history,
            ),
            (
                "note.restore_history",
                "Restore history snapshot",
                ArgSchema::typed::<RestoreHistoryArgs>(),
                handle_restore_history,
            ),
            (
                "recovery.restore",
                "Restore retained recovery snapshot",
                ArgSchema::typed::<crate::recovery::RecoveryNoteArgs>(),
                crate::recovery::handle_restore,
            ),
            (
                "recovery.discard",
                "Discard retained recovery snapshot",
                ArgSchema::typed::<crate::recovery::RecoveryNoteArgs>(),
                crate::recovery::handle_discard,
            ),
            (
                "recovery.flush",
                "Durably retain unsaved changes now",
                ArgSchema::typed::<crate::recovery::FlushRecoveryArgs>(),
                crate::recovery::handle_flush,
            ),
            (
                "note.discard_edits",
                "Discard unsaved edits (restores disk content)",
                ArgSchema::typed::<crate::recovery::RecoveryNoteArgs>(),
                crate::documents::handle_discard_edits,
            ),
            (
                "conflict.apply_merge",
                "Apply a confirmed conflict merge",
                ArgSchema::typed::<crate::documents::ApplyMergeArgs>(),
                crate::documents::handle_apply_merge,
            ),
            (
                "theme.install",
                "Install a theme package",
                ArgSchema::typed::<crate::themes::InstallThemeArgs>(),
                crate::themes::handle_theme_unroutable,
            ),
            (
                "theme.list",
                "List installed themes",
                ArgSchema::typed::<crate::themes::ListThemesArgs>(),
                crate::themes::handle_theme_unroutable,
            ),
            (
                "theme.uninstall",
                "Remove an installed theme",
                ArgSchema::typed::<crate::themes::UninstallThemeArgs>(),
                crate::themes::handle_theme_unroutable,
            ),
            // Settings commands (RFC-0007 §4.5)
            (
                "settings.list",
                "List all settings",
                ArgSchema::typed::<crate::settings_cmds::SettingsListArgs>(),
                crate::settings_cmds::handle_settings_unroutable,
            ),
            (
                "search.start",
                "Start a saved-content search session",
                ArgSchema::typed::<crate::search_sessions::SearchQueryOptions>(),
                handle_facade_routed,
            ),
            (
                "search.page",
                "Fetch one search-session page",
                ArgSchema::typed::<crate::search_sessions::PageToken>(),
                handle_facade_routed,
            ),
            (
                "search.refresh",
                "Refresh a search session",
                ArgSchema::typed::<crate::search_sessions::SearchQueryOptions>(),
                handle_facade_routed,
            ),
            (
                "search.close",
                "Close a search session",
                ArgSchema::typed::<crate::search_sessions::SearchSessionId>(),
                handle_facade_routed,
            ),
            (
                "settings.get",
                "Get a setting value",
                ArgSchema::typed::<crate::settings_cmds::SettingsGetArgs>(),
                crate::settings_cmds::handle_settings_unroutable,
            ),
            (
                "settings.set",
                "Set a setting value",
                ArgSchema::typed::<crate::settings_cmds::SettingsSetArgs>(),
                crate::settings_cmds::handle_settings_unroutable,
            ),
            (
                "settings.reset",
                "Reset a setting to default",
                ArgSchema::typed::<crate::settings_cmds::SettingsResetArgs>(),
                crate::settings_cmds::handle_settings_unroutable,
            ),
        ];
        for (id, title, args, handler) in registrations {
            let spec = if id.starts_with("theme.") {
                // Theme commands write vault state; install/uninstall are gated
                // on read-only vaults in the command handler, but still require
                // the Themes capability.
                if matches!(id, "theme.install" | "theme.uninstall") {
                    CommandSpec::new(id, title, args)
                        .write()
                        .requires(crate::Capability::Themes)
                } else {
                    CommandSpec::new(id, title, args).requires(crate::Capability::Themes)
                }
            } else if id.starts_with("settings.") {
                // Settings commands gate on Settings capability
                if matches!(id, "settings.set" | "settings.reset") {
                    CommandSpec::new(id, title, args)
                        .write()
                        .requires(crate::Capability::Settings)
                } else {
                    CommandSpec::new(id, title, args).requires(crate::Capability::Settings)
                }
            } else if matches!(
                id,
                "link.prepare" | "link.prepare_remove" | "link.insert" | "link.remove"
            ) {
                // Link editing reads the connection target (ReadNotes) and
                // writes the source buffer (WriteNotes) — both gates ride
                // the registry's requires mechanism (§6.3).
                CommandSpec::new(id, title, args)
                    .write()
                    .requires(crate::Capability::WriteNotes {
                        scope: crate::WriteScope::Vault,
                    })
                    .requires(crate::Capability::ReadNotes)
            } else if READ_NOTES_COMMAND_IDS.contains(&id) {
                CommandSpec::new(id, title, args).requires(crate::Capability::ReadNotes)
            } else {
                CommandSpec::new(id, title, args)
                    .write()
                    .requires(crate::Capability::WriteNotes {
                        scope: crate::WriteScope::Vault,
                    })
            };
            self.command_registry
                .register(spec, handler)
                .map_err(|error| FlaviteError::Registration(format!("{error:?}")))?;
        }
        Ok(())
    }
}
