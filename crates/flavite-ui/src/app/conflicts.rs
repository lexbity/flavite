use super::*;

impl App {
    /// The tab whose document lives at `note_path` (vault-relative or
    /// native display form), if any.
    #[must_use]
    pub fn tab_for_note_path(&self, note_path: &str) -> Option<TabId> {
        let native = std::path::PathBuf::from(note_path);
        self.notes.tabs().map(|(tab, _)| tab).find(|tab| {
            self.notes.state(tab).is_some_and(|state| {
                state.locator.to_path(self.root()) == native
                    || state.locator.components().join("/") == note_path.replace('\\', "/")
            })
        })
    }

    /// Resolve a conflicted buffer through the core policy (W12). A merge
    /// preparation opens the merge-confirmation dialog with the typed
    /// receipt; nothing is applied without explicit confirmation.
    pub fn resolve_conflict(&mut self, tab: TabId, resolution: &str) {
        let Some(flavite) = self.flavite.as_mut() else {
            return;
        };
        let Some(state) = self.notes.state(&tab) else {
            return;
        };
        let path = state.locator.to_path(&self.root);
        let request_id = flavite.command_registry().next_request_id();
        let invocation = flavite_api::Invocation::new(
            request_id,
            "conflict.resolve",
            serde_json::json!({ "path": path, "resolution": resolution }),
            flavite_api::Origin::Gui,
        );
        match flavite.execute(invocation) {
            flavite_api::ExecutionResult::Local(flavite_api::LocalResult::Success(success)) => {
                if resolution == "merge"
                    && let Some(prepared) = prepared_merge_from(&success.data, &self.root)
                {
                    self.dialog = Some(crate::host::dialogs::Dialog::Merge { tab, prepared });
                    self.status = "Merge prepared; confirm to apply".into();
                    return;
                }
                self.dialog = None;
                self.status = match resolution {
                    "reload" => "Reloaded from disk; my edits were kept in local history".into(),
                    "keep_mine" => "My edits kept; save to persist them".into(),
                    _ => "Conflict resolution completed".into(),
                };
            }
            flavite_api::ExecutionResult::ActionRequired { code, .. } => {
                self.status = format!("Conflict resolution needs attention: {code}");
            }
            other => {
                self.status = format!("Conflict resolution did not complete: {other:?}");
            }
        }
    }

    /// Apply the confirmed merged text against the prepared receipt.
    pub fn apply_prepared_merge(&mut self) {
        let Some(crate::host::dialogs::Dialog::Merge { prepared, .. }) = self.dialog.clone() else {
            return;
        };
        let Some(flavite) = self.flavite.as_mut() else {
            return;
        };
        let request_id = flavite.command_registry().next_request_id();
        let invocation = flavite_api::Invocation::new(
            request_id,
            "conflict.apply_merge",
            serde_json::json!({
                "path": prepared.path,
                "buffer_id": prepared.buffer_id,
                "revision": prepared.revision,
                "disk_hash": prepared.disk_hash,
                "merged": prepared.merged,
            }),
            flavite_api::Origin::Gui,
        );
        match flavite.execute(invocation) {
            flavite_api::ExecutionResult::Local(local) => {
                self.dialog = None;
                if local.is_success() {
                    self.status = "Merged text applied as one guarded edit".into();
                } else {
                    self.status = format!(
                        "Merge not applied: {}",
                        crate::operation::describe_result(&local)
                    );
                }
            }
            other => {
                self.status = format!("Merge not applied: {other:?}");
            }
        }
    }

    /// Restore or discard a retained recovery copy through the API (W12).
    pub fn resolve_recovery(&mut self, path: &str, restore: bool) {
        let Some(flavite) = self.flavite.as_mut() else {
            return;
        };
        let command = if restore {
            "recovery.restore"
        } else {
            "recovery.discard"
        };
        let request_id = flavite.command_registry().next_request_id();
        let invocation = flavite_api::Invocation::new(
            request_id,
            command,
            serde_json::json!({ "path": path }),
            flavite_api::Origin::Gui,
        );
        match flavite.execute(invocation) {
            flavite_api::ExecutionResult::Pending { request_id } => {
                self.operations.accept(
                    request_id,
                    if restore {
                        "recovery restore"
                    } else {
                        "recovery discard"
                    },
                );
                self.dialog = None;
                self.status = "Recovery command accepted".into();
            }
            flavite_api::ExecutionResult::Local(local) => {
                self.dialog = None;
                self.status = if local.is_success() {
                    if restore {
                        "Recovered changes restored into the note".into()
                    } else {
                        "Recovered copy discarded".into()
                    }
                } else {
                    format!(
                        "Recovery command failed: {}",
                        crate::operation::describe_result(&local)
                    )
                };
            }
            other => {
                self.status = format!("Recovery command did not complete: {other:?}");
            }
        }
    }
}

/// Build a [`PreparedMerge`] from a `MergeReady` success payload.
pub(super) fn prepared_merge_from(
    data: &serde_json::Value,
    root: &std::path::Path,
) -> Option<crate::host::dialogs::PreparedMerge> {
    let path = data.get("path")?.as_str()?;
    let buffer_id = data.get("buffer_id")?.as_u64()?;
    let revision = data.get("revision")?.as_u64()?;
    let disk_hash = data.get("disk_hash")?.as_str()?.to_owned();
    let merged = data.get("merged")?.as_str()?.to_owned();
    let conflicts = data
        .get("conflicts")
        .and_then(serde_json::Value::as_array)
        .map(|hunks| {
            hunks
                .iter()
                .map(serde_json::Value::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // Display paths stay vault-relative; identity uses the native path.
    let display = std::path::PathBuf::from(path)
        .strip_prefix(root)
        .map(|relative| relative.display().to_string())
        .unwrap_or_else(|_| path.to_owned());
    Some(crate::host::dialogs::PreparedMerge {
        path: display,
        buffer_id,
        revision,
        disk_hash,
        merged,
        conflicts,
    })
}
