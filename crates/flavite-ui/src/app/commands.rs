use super::*;

impl App {
    /// The acknowledged writing target identity, fully validated against the
    /// live editor view (the same predicate the pump revalidates).
    #[must_use]
    pub fn valid_writing_target(&self) -> Option<(TabId, u64, u64, u64, usize)> {
        let target = self.workspace.writing_target()?;
        if !crate::host::reading::is_edit(self, target.tab) {
            return None;
        }
        let remains = self.notes.incarnation(target.tab) == Some(target.incarnation)
            && self.note_editor_view(target.tab).is_some_and(|view| {
                view.buffer_id == target.buffer_id && view.revision == target.revision
            })
            && self
                .workspace
                .tab(&target.tab)
                .is_some_and(|view| view.interaction().sequence == target.interaction_sequence);
        remains.then_some((
            target.tab,
            target.incarnation,
            target.buffer_id,
            target.revision,
            target.caret_text_byte,
        ))
    }

    /// Begin one semantic insertion gesture from a picker or context action
    /// (W05). The caret is never manufactured: an unmet precondition is an
    /// honest refusal.
    pub fn request_link_insert(&mut self, locator: NoteLocator) {
        let expected = self.flavite.as_ref().and_then(|api| {
            api.link_target_identity(&locator.components().join("/"))
                .ok()
        });
        self.request_link_insert_expected(locator, expected, None);
    }

    pub(crate) fn request_link_insert_expected(
        &mut self,
        locator: NoteLocator,
        expected: Option<flavite_api::LinkTargetIdentity>,
        completion: Option<flavite_api::CompletionRequest>,
    ) {
        let Some(expected) = expected else {
            self.status = "Target identities are updating or missing; choose the note again".into();
            return;
        };
        let Some(flavite) = &self.flavite else {
            self.status = "Open a vault before inserting links".into();
            return;
        };
        // Link insertion is a single-caret act (FEUX-0002 FR-9): a multi-
        // member set has no one insertion point. Checked before the writing
        // target (which only exists for single carets) so the refusal names
        // the actual cause.
        if self
            .workspace
            .tab(&self.workspace.focused_tab())
            .is_some_and(|view| view.interaction().selections.len() > 1)
        {
            self.status = "Choose one caret to insert a link.".into();
            return;
        }
        let Some((tab, incarnation, buffer_id, revision, caret)) = self.valid_writing_target()
        else {
            self.status = "Writing target: none — focus an editor caret to insert a link".into();
            return;
        };
        if self
            .notes
            .locator_of(tab)
            .is_some_and(|source| source == locator)
        {
            self.status =
                "Links to the note you are editing are refused; choose another note".into();
            return;
        }
        let target_path = locator.components().join("/");
        let target_display = locator.title().to_owned();
        let source = crate::host::linking::GestureSource {
            replacement_start: completion.as_ref().map(|value| value.start),
            tab,
            incarnation,
            buffer_id,
            revision,
            caret,
        };
        if let Err(reason) = self
            .linking
            .begin(source, target_path.clone(), target_display.clone())
        {
            self.status = reason;
            return;
        }
        let client = match self.linking.client {
            Some(client) => client,
            None => {
                let client = flavite.new_link_client();
                self.linking.client = Some(client);
                client
            }
        };
        let request_id = flavite.command_registry().next_request_id();
        self.linking.stamp_request(request_id);
        let Some(sequence) = self.linking.pending_sequence() else {
            return;
        };
        let invocation = Invocation::with_preconditions(
            request_id,
            "link.prepare",
            serde_json::json!({
                "intent": { "client": client, "sequence": sequence },
                "source": { "buffer_id": buffer_id, "revision": revision, "caret": caret },
                "target_path": target_path.clone(),
                "completion": completion,
                "expected_target": expected,
                "stable_link_policy": if self.appearance.prefer_stable_links() {
                    "prefer_stable"
                } else {
                    "disabled"
                },
            }),
            Origin::Gui,
            flavite_api::Preconditions::new()
                .with_buffer_id(buffer_id)
                .with_revision(revision)
                .requires_write(),
        );
        match flavite.execute(invocation) {
            ExecutionResult::Pending { request_id } => {
                self.operations.accept(request_id, "link.prepare");
                self.status = format!("Preparing link to {target_display}…");
            }
            ExecutionResult::Local(LocalResult::Error(error)) => {
                self.linking
                    .finish(crate::host::linking::GestureState::Failed {
                        code: error.code.clone(),
                        repair: error.message.clone(),
                    });
                self.status = crate::operation::describe_local_error(error);
            }
            ExecutionResult::Rejected(rejected) => {
                self.linking
                    .finish(crate::host::linking::GestureState::Failed {
                        code: format!("{:?}", rejected.reason),
                        repair: "prepare the link again".into(),
                    });
                self.status = format!(
                    "Link not inserted: {}",
                    crate::operation::describe_rejection(&rejected.reason)
                );
            }
            other => {
                self.linking
                    .finish(crate::host::linking::GestureState::Failed {
                        code: "link.prepare_unexpected".into(),
                        repair: "prepare the link again".into(),
                    });
                self.status = format!("Link not inserted: {other:?}");
            }
        }
    }

    pub(crate) fn acknowledge_editor_interaction(
        &mut self,
        interaction: flavite_workspace::EditorInteraction,
        text: &str,
    ) -> Result<(), &'static str> {
        self.flavite
            .as_ref()
            .ok_or("Vault unavailable")?
            .acknowledge_editor_interaction(&mut self.workspace, interaction, text)
    }

    pub(super) fn run_core_command(&mut self, command_id: &'static str) -> Task<Message> {
        if matches!(command_id, "buffer.undo" | "buffer.redo") {
            let tab = self.workspace.focused_tab();
            let Some(target) = crate::host::context_mode::EditorTarget::capture(self, tab) else {
                return Task::none();
            };
            let sequence = self
                .workspace
                .tab(&tab)
                .map_or(1, |view| view.interaction().sequence.saturating_add(1));
            return crate::host::input::handle(
                self,
                tab,
                target.incarnation,
                flavite_editor::input::CapturedInput {
                    buffer: target.buffer,
                    observed_revision: target.revision,
                    sequence,
                    action: if command_id == "buffer.undo" {
                        flavite_editor::keymap::KeyAction::Undo
                    } else {
                        flavite_editor::keymap::KeyAction::Redo
                    },
                    text: String::new(),
                    extend: false,
                    document_boundary: false,
                    vertical: None,
                    preferred_x: Vec::new(),
                    clipboard_acquired: false,
                },
            );
        }
        let Some(flavite) = &self.flavite else {
            self.status = "Open a vault before running commands".into();
            return Task::none();
        };
        let args = match command_id {
            "note.save" => {
                let focused = self.workspace.focused_tab();
                let Some(state) = self.notes.state(&focused) else {
                    self.status = format!("{command_id} requires a note tab");
                    return Task::none();
                };
                serde_json::json!(state.locator.to_path(&self.root))
            }
            "note.close" => {
                // Palette close goes through the full W12 decision path.
                let focused = self.workspace.focused_tab();
                let _ = self.request_close_tab(focused);
                return Task::none();
            }
            "vault.reconcile" => serde_json::json!({ "scope": "full", "mode": "fast" }),
            _ => serde_json::Value::Null,
        };
        let request_id = flavite.command_registry().next_request_id();
        let invocation = Invocation::new(request_id, command_id, args, Origin::Gui);
        match flavite.execute(invocation) {
            ExecutionResult::Local(LocalResult::Success(_)) => {
                self.status = match command_id {
                    "note.save" => "Note saved".into(),
                    "note.close" => "Note closed".into(),
                    "vault.reconcile" => "Vault refreshed".into(),
                    "buffer.undo" => "Undo".into(),
                    "buffer.redo" => "Redo".into(),
                    _ => format!("{command_id} completed"),
                };
            }
            ExecutionResult::Local(LocalResult::Error(error)) => {
                self.status = format!("{command_id} failed: {}", error.message);
            }
            ExecutionResult::Local(LocalResult::Void) => {
                self.status = format!("{command_id} completed");
            }
            ExecutionResult::Pending { request_id } => {
                self.operations.accept(request_id, command_id);
                self.status = format!("{command_id} pending");
            }
            ExecutionResult::ActionRequired { code, .. } => {
                self.status = format!("{command_id} needs a decision: {code}");
            }
            ExecutionResult::Superseded { by_request, .. } => {
                self.status = format!("{command_id} superseded by request {by_request}");
            }
            ExecutionResult::Rejected(rejected) => {
                self.status = format!("{command_id} rejected: {:?}", rejected.reason);
            }
        }
        Task::none()
    }

    /// The combined catalog snapshot for the palette: core specs plus the
    /// host commands, in stable order.
    pub(super) fn palette_matches(&self) -> Vec<flavite_api::CommandSpec> {
        let mut specs = host_commands::ui_specs(&self.appearance.shortcut_overrides());
        if let Some(flavite) = &self.flavite {
            specs.extend(flavite.command_registry().specs());
        }
        matching_specs(specs, &self.palette_query)
    }

    pub(super) fn run_palette_selection(&mut self, index: usize) -> Task<Message> {
        let matches = self.palette_matches();
        let Some(spec) = matches.get(index.min(matches.len().saturating_sub(1))) else {
            self.palette_open = false;
            return Task::none();
        };
        let id = spec.id;
        self.palette_open = false;
        self.palette_query.clear();
        self.palette_selected = 0;
        let editor_target = self.context_mode.palette_target.take();
        if let Some(command) = flavite_edit_context::ContextCommand::ALL
            .iter()
            .find(|c| c.id() == id)
        {
            if let Some(target) = editor_target {
                return crate::host::context_mode::handle(
                    self,
                    crate::host::context_mode::ContextMessage::Run(target, *command),
                );
            }
            if id.starts_with("editor.") {
                self.status = "The command's editor is no longer available".into();
                return Task::none();
            }
        }
        if let Some(command) = host_commands::UI_COMMANDS.iter().find(|c| c.id == id) {
            return host_commands::dispatch(self, command.id)
                .chain(crate::host::context_mode::resume_focus(self));
        }
        self.run_core_command(id)
            .chain(crate::host::context_mode::resume_focus(self))
    }

    /// Fuzzy-matched catalog entries for the picker.
    #[must_use]
    pub fn picker_matches(&self) -> std::sync::Arc<[NoteCatalogEntry]> {
        self.catalog_host
            .note_candidates
            .matching_entries(&self.picker.query)
    }

    pub(super) fn run_picker_selection(&mut self, index: usize) -> Task<Message> {
        let matches = self.picker_matches();
        let replace = self.picker.replace_tab.take();
        self.picker = Picker::default();
        let Some(entry) = matches.get(index.min(matches.len().saturating_sub(1))) else {
            return Task::none();
        };
        let Ok(locator) = NoteLocator::from_relative(&entry.path) else {
            self.status = format!(
                "The picker entry is not a valid note path: {}",
                entry.path.display()
            );
            return Task::none();
        };
        if let Some(tab) = replace {
            // Explicit same-tab intent (W10): the shared D-03 helper owns
            // the in-tab navigation/close-safety contract.
            crate::host::open_intents::replace_tab(self, tab, locator);
            return Task::none();
        }
        self.open_intent(crate::host::open_intents::OpenIntent::reuse(locator, None));
        Task::none()
    }

    /// Filtered profile chooser rows: `(id, name)` pairs matching the
    /// current query (case-insensitive substring on the display name).
    #[must_use]
    pub fn profile_picker_matches(&self) -> Vec<(String, String)> {
        let Some(state) = &self.profile_picker else {
            return Vec::new();
        };
        let query = state.query.trim().to_lowercase();
        self.settings
            .profiles
            .iter()
            .filter(|profile| query.is_empty() || profile.name().to_lowercase().contains(&query))
            .map(|profile| (profile.profile_id().to_string(), profile.name().to_string()))
            .collect()
    }

    /// Apply the profile at `index` in the chooser rows and close the
    /// overlay. Routes through the Settings message arm so status and the
    /// `ProfileApplied` diagnostics event are shared (FEUX-0003 E-15).
    pub(super) fn run_profile_picker_selection(&mut self, index: usize) -> Task<Message> {
        let matches = self.profile_picker_matches();
        self.profile_picker = None;
        let Some((id, _)) = matches.get(index.min(matches.len().saturating_sub(1))) else {
            return Task::none();
        };
        self.update(Message::Settings(
            crate::host::settings::SettingsMessage::ProfilesApply { id: id.clone() },
        ))
    }

    /// Rebuild the accessibility routing map from current state.
    pub fn refresh_semantics(&mut self) {
        self.a11y_nodes = crate::accessibility::tree::build_node_map(self);
    }

    /// Adopt-time keymap rejection hook: emit
    /// [`crate::host::editor_diagnostics::EventKind::KeymapLayerRejected`] once when the last settings
    /// adoption refused the whole user keymap layer (FR-5 / E-6). Every
    /// adoption path (attach, focus-gained, apply, backup restore) calls
    /// this right after `appearance.load`/`apply_resolved`.
    pub fn record_keymap_adoption(&mut self) {
        if let Some(reasons) = self.appearance.take_keymap_rejection() {
            self.diagnostics.record(
                None,
                crate::host::editor_diagnostics::ModeEnum::Off,
                crate::host::editor_diagnostics::EventKind::KeymapLayerRejected,
                crate::host::editor_diagnostics::Outcome::Refused,
                Some(reasons as u32),
                None,
            );
        }
    }

    /// Bridge vault channels and operation replies.
    pub fn subscription(_state: &Self) -> Subscription<Message> {
        Subscription::batch([
            subscription::pump().map(|_| Message::Pump),
            keyboard::listen().map(Message::Keyboard),
            iced::event::listen_with(|event, _status, _id| match event {
                iced::Event::Mouse(mouse_event) => Some(Message::Mouse(mouse_event)),
                _ => None,
            }),
            iced::window::events().map(|(_, event)| Message::WindowEvent(event)),
            iced::system::theme_changes().map(Message::SystemTheme),
        ])
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(super) fn ratio_to_ppm(ratio: f32) -> u32 {
    let ppm = (ratio * 1_000_000.0).round() as i64;
    ppm.clamp(
        i64::from(flavite_workspace::MIN_RATIO_PPM),
        i64::from(flavite_workspace::MAX_RATIO_PPM),
    ) as u32
}
