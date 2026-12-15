use super::*;

impl App {
    /// Apply one host event.
    pub fn update(&mut self, message: Message) -> Task<Message> {
        // A raw pointer message that changed nothing observable (the
        // overwhelmingly common case while hovering or drag-selecting)
        // must not rebuild the accessibility map; the editor widget
        // redraws its own selection.
        let pointer_only = matches!(message, Message::Mouse(_));
        let geometry_only = matches!(
            message,
            Message::SidebarControlBounds(..)
                | Message::VaultSearch(crate::host::vault_search::VaultSearchMessage::Bounds(..))
        );
        self.pointer_feedback = false;
        let task = self.update_inner(message);
        crate::host::input::reconcile_buffer_revisions(self);
        crate::host::context_mode::reconcile(self);
        // A dialog opened from a task-free path (editor Navigate, graph
        // activation) still needs its input focused: the focus request
        // rides this turn's task once the dialog is mounted.
        let task = if std::mem::take(&mut self.dialog_focus_pending)
            && matches!(
                self.dialog,
                Some(crate::host::dialogs::Dialog::NewNote { .. })
            ) {
            iced::Task::batch([
                task,
                iced::widget::operation::focus(crate::host::dialogs::NEW_NOTE_INPUT_ID),
            ])
        } else {
            task
        };
        if !geometry_only && (!pointer_only || self.pointer_feedback) {
            self.refresh_semantics();
        }
        #[cfg(feature = "ui-test-support")]
        crate::harness::observe(self);
        task
    }

    pub(super) fn update_inner(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::EditorHistory(message) => {
                return crate::host::editor_history::handle(self, message);
            }
            Message::ContextMode(message) => {
                return crate::host::context_mode::handle(self, message);
            }
            Message::ContextNative {
                tab,
                incarnation,
                request,
            } => {
                use crate::host::context_mode::{ContextMessage, EditorTarget};
                use flavite_editor::context::ContextEvent;
                if self.workspace.focused_tab() != tab
                    && !matches!(request.event, ContextEvent::EnterAt(_))
                {
                    return Task::none();
                }
                let captured = EditorTarget {
                    tab,
                    incarnation,
                    buffer: request.buffer,
                    revision: request.revision,
                    selection: request.selection,
                    selections: request.selections.clone(),
                    primary: self.workspace.tab(&tab).map_or(0, |v| {
                        v.interaction()
                            .primary
                            .min(request.selections.len().saturating_sub(1))
                    }),
                    selection_version: self
                        .workspace
                        .tab(&tab)
                        .map_or(0, |v| v.interaction().selection_version),
                };
                let target = if matches!(request.event, ContextEvent::EnterAt(_)) {
                    captured
                } else if crate::host::input::accepts_context(self, tab, incarnation, &request) {
                    let Some(target) = EditorTarget::capture(self, tab) else {
                        return Task::none();
                    };
                    target
                } else {
                    self.context_mode
                        .notice("Source changed; choose the command again");
                    return Task::none();
                };
                let message = match request.event.clone() {
                    ContextEvent::Commit(input) => {
                        let task =
                            crate::host::input::commit_composition(self, target.clone(), input);
                        crate::host::input::remember_context(self, target, &request);
                        return task;
                    }
                    ContextEvent::Key(key) => {
                        let task = crate::host::context_mode::native_key(self, target.clone(), key);
                        crate::host::input::remember_context(self, target, &request);
                        return task;
                    }
                    ContextEvent::Command(command) => ContextMessage::Run(target.clone(), command),
                    ContextEvent::Menu(menu) => ContextMessage::OpenMenu(target.clone(), menu),
                    ContextEvent::EnterAt(selection) => {
                        ContextMessage::EnterAt(target.clone(), selection)
                    }
                    ContextEvent::Unbound => ContextMessage::Unbound(target.clone()),
                };
                let task = crate::host::context_mode::handle(self, message);
                if !matches!(request.event, ContextEvent::EnterAt(_)) {
                    crate::host::input::remember_context(self, target, &request);
                }
                return task;
            }
            Message::EditorInput {
                tab,
                incarnation,
                input,
            } => return crate::host::input::handle(self, tab, incarnation, input),
            Message::EditorClipboard(message) => {
                return crate::host::editor_clipboard::handle(self, message);
            }
            Message::Encoding(message) => {
                let task = crate::host::encoding::handle(self, message);
                self.refresh_semantics();
                return task;
            }
            Message::NoteSearch(message) => {
                return crate::host::note_search::handle(self, message);
            }
            Message::SelectionSearch(message) => {
                return crate::host::selection_search::handle(self, message);
            }
            Message::CommandArgs(message) => {
                return crate::host::command_args::handle(self, message);
            }
            Message::EditorDiagnostics(message) => {
                return crate::host::editor_diagnostics::handle(self, message);
            }
            message @ (Message::ToggleNoteMode(_)
            | Message::RetryReading(_)
            | Message::ToggleSourcePreview(_)
            | Message::ReadControlBounds { .. }
            | Message::ReadBlockBounds { .. }
            | Message::ReadScrolled { .. }
            | Message::ReadActivate { .. }
            | Message::OutlineNavigate { .. }
            | Message::StructureEdit { .. }
            | Message::PropertyDraft { .. }
            | Message::PropertyApply { .. }
            | Message::ExternalOpened(_)) => return crate::host::reading::handle(self, message),
            Message::AppMenu => {
                // Opening a menu disables editor input; never interrupt an
                // active composition (D-03). Entry availability is rechecked
                // by the shared command resolver (D-16).
                if !self.has_composition() {
                    self.menu_bar_visible = !self.menu_bar_visible;
                    self.strip_menu = None;
                    self.menu_selected = 0;
                }
            }
            Message::ResizeBegin(split) => {
                if !self.has_composing_view() {
                    self.resizing_split = Some(split);
                }
            }
            Message::WorkspaceBounds(bounds) => {
                if self.workspace_bounds != bounds {
                    self.workspace_bounds = bounds;
                    self.window_geometry_dirty = true;
                }
            }
            Message::GroupBounds(group, bounds) => {
                if self.workspace.group(&group).is_some() {
                    self.group_bounds.insert(group, bounds);
                }
            }
            Message::EditorBounds(tab, bounds) => {
                if self.workspace.tab(&tab).is_some() {
                    self.editor_bounds.insert(tab, bounds);
                }
            }
            Message::MenuClose => self.strip_menu = None,
            Message::VaultSearch(action) => {
                let task = crate::host::vault_search::handle(self, action);
                self.refresh_semantics();
                return task;
            }
            Message::FileBrowser(message) => {
                let task = crate::host::file_browser::handle(self, message);
                self.refresh_semantics();
                return task;
            }
            Message::ToggleSidebar => self.toggle_sidebar(),
            Message::SidebarResizeBegin => {
                if !self.has_composition() {
                    self.resizing_sidebar = true;
                }
            }
            Message::SidebarFilter(value) => {
                crate::host::file_browser::filter_changed(self, None, &value);
                self.sidebar_filter = value;
                // Rows no longer matching the filter vanish; their reported
                // rectangles (folder: and note:) must go with them or scripted
                // and a11y clicks hit stale rects.
                self.sidebar_bounds
                    .retain(|key, _| !key.starts_with("note:") && !key.starts_with("folder:"));
            }
            Message::SidebarControlBounds(key, rect) => {
                self.sidebar_bounds.insert(key, rect);
            }
            Message::SidebarToTab => {
                if self.vault_search.sidebar {
                    return self.update(Message::VaultSearch(
                        crate::host::vault_search::VaultSearchMessage::Undock,
                    ));
                }
                if let Some(group) = self.navigation_group() {
                    self.dispatch_layout(|expected_revision| LayoutAction::OpenNotes {
                        expected_revision,
                        group,
                    });
                    self.notes_filters
                        .insert(self.workspace.focused_tab(), self.sidebar_filter.clone());
                    let owner = Some(self.workspace.focused_tab());
                    self.file_browser.transfer(None, owner);
                    self.set_sidebar_open(false);
                    return iced::widget::operation::scroll_to(
                        crate::views::notes::scroll_id(owner),
                        iced::widget::scrollable::AbsoluteOffset {
                            x: 0.0,
                            y: self
                                .file_browser
                                .views
                                .get(&owner)
                                .map_or(0.0, |view| view.scroll),
                        },
                    );
                }
            }
            Message::NotesToSidebar(tab) => {
                if self
                    .workspace
                    .tab(&tab)
                    .is_some_and(|view| matches!(view.kind(), flavite_workspace::ViewKind::Notes))
                    && let Some(group) = self.workspace.group_of(tab)
                {
                    self.sidebar_filter = self.notes_filter(tab).to_owned();
                    self.file_browser.transfer(Some(tab), None);
                    if self
                        .workspace
                        .group(&group)
                        .is_some_and(|group| group.tabs().len() == 1)
                    {
                        self.dispatch_layout(|expected_revision| LayoutAction::OpenEmpty {
                            expected_revision,
                            group,
                        });
                    }
                    self.dispatch_layout(|expected_revision| LayoutAction::CloseTab {
                        expected_revision,
                        tab,
                    });
                    self.set_sidebar_open(true);
                    let y = self
                        .file_browser
                        .views
                        .get(&None)
                        .map_or(0.0, |view| view.scroll);
                    return iced::widget::operation::scroll_to(
                        crate::views::notes::scroll_id(None),
                        iced::widget::scrollable::AbsoluteOffset { x: 0.0, y },
                    );
                }
            }
            Message::CancelGesture => {
                self.gesture.cancel();
                self.drag_revision = None;
                self.resize_preview.clear();
                self.resizing_split = None;
                self.resizing_sidebar = false;
                self.sidebar_width_preview = None;
                self.strip_menu = None;
                // Escape also restores an in-flight node drag to its prior
                // position and drops click candidates (never a pin write).
                crate::host::graph::cancel_gestures(self);
            }
            Message::MenuNext(forward) => {
                if let Some((group, menu)) = self.strip_menu {
                    let entries = crate::workspace::tab_strip::menu_entries(self, group, menu);
                    let count = entries.len();
                    for _ in 0..count {
                        self.menu_selected = if forward {
                            (self.menu_selected + 1) % count
                        } else {
                            (self.menu_selected + count - 1) % count
                        };
                        if entries[self.menu_selected].action.is_some() {
                            break;
                        }
                    }
                }
            }
            Message::MenuFocus(index) => {
                self.menu_selected = index;
            }
            Message::MenuPick(index) => {
                if let Some((group, menu)) = self.strip_menu {
                    let entry = crate::workspace::tab_strip::menu_entries(self, group, menu)
                        .get(index)
                        .cloned();
                    if let Some(action) = entry.and_then(|e| e.action) {
                        self.strip_menu = None;
                        return self.update(action);
                    }
                }
            }
            Message::ActivateTab(tab) => {
                self.strip_menu = None;
                self.dispatch_layout(|revision| LayoutAction::ActivateTab {
                    expected_revision: revision,
                    tab,
                });
            }
            // W12: the tab-strip close button goes through the close plan
            // (final-view lease accounting, decisions, core policy).
            Message::CloseTab(tab) => {
                let _ = self.request_close_tab(tab);
            }
            Message::AccessibleSelection {
                tab,
                incarnation,
                revision,
                anchor,
                head,
            } => self.accessible_selection(tab, incarnation, revision, anchor, head),
            Message::SelectionCommand { tab, anchor, head } => {
                self.selection_command(tab, anchor, head);
            }
            Message::Keyboard(event) => {
                if let Some(message) = host_commands::keyboard_message(self, event) {
                    return self.update(message);
                }
            }
            Message::Mouse(event) => self.handle_mouse(event),
            Message::RequestCloseTab(tab) => {
                let _ = self.request_close_tab(tab);
            }
            Message::RequestCloseGroup(group) => {
                let _ = self.request_close_group(group);
            }
            Message::CloseDecision(decision) => {
                let _ = self.apply_close_decision(decision);
            }
            Message::CloseKeepOpen => {
                // W12: keeping the note open during a quit cancels the whole
                // quit schedule, not just the close plan.
                if self.shutdown.is_some() {
                    self.cancel_shutdown();
                } else {
                    self.cancel_close();
                }
            }
            Message::CloseDiscardArm(arm) => {
                if arm {
                    let revision = self
                        .closing
                        .as_ref()
                        .and_then(|plan| self.note_editor_view(plan.tab))
                        .map(|view| view.revision);
                    if let (Some(plan), Some(revision)) = (self.closing.as_mut(), revision) {
                        plan.discard_armed = Some(revision);
                        // Arming re-presents the document to the user (D-07):
                        // the plan is valid for the revision they now see,
                        // otherwise a re-armed discard could never proceed.
                        plan.captured_revision = revision;
                    }
                } else if let Some(plan) = self.closing.as_mut() {
                    plan.discard_armed = None;
                }
            }
            Message::ConflictResolve { tab, resolution } => {
                self.resolve_conflict(tab, &resolution);
            }
            Message::MergeApply => self.apply_prepared_merge(),
            Message::RecoveryResolve { path, restore } => {
                self.resolve_recovery(&path, restore);
            }
            Message::CloseDiscardConfirm => {
                let revision = self
                    .closing
                    .as_ref()
                    .and_then(|plan| plan.discard_armed)
                    .unwrap_or_default();
                let _ = self.apply_close_decision(crate::host::closing::CloseDecision::Discard {
                    expected_revision: revision,
                });
            }
            Message::Shutdown(message) => {
                let _ = self.update_shutdown(message);
            }
            Message::SystemTheme(mode) => self.appearance.system_theme(mode),
            Message::Settings(message) => {
                return crate::host::settings::handle(self, message);
            }
            Message::WindowEvent(iced::window::Event::CloseRequested) => {
                self.begin_shutdown();
            }
            Message::WindowEvent(iced::window::Event::Focused) => {
                if let Some(flavite) = &self.flavite
                    && let Err(error) = flavite.focus()
                {
                    self.status = format!("Vault focus reconcile failed: {error}");
                }
                // D-11 (RFC-0007): focus is the settings sync point —
                // external edits adopt here; the file watcher is not used.
                return crate::host::settings::handle(
                    self,
                    crate::host::settings::SettingsMessage::FocusGained,
                )
                .chain(crate::host::window::poll_maximized());
            }
            Message::WindowEvent(iced::window::Event::Resized(size)) => {
                self.window_size = size;
                // Maximize and unmaximize arrive as resizes; the shell
                // control's icon follows the polled state.
                return crate::host::window::poll_maximized();
            }
            Message::WindowMinimize => {
                return crate::host::window::minimize();
            }
            Message::WindowToggleMaximize => {
                return crate::host::window::toggle_maximize();
            }
            Message::WindowDrag => {
                return crate::host::window::drag();
            }
            Message::WindowResizeBegin => {
                return crate::host::window::resize_southeast();
            }
            Message::WindowClose => {
                self.begin_shutdown();
            }
            Message::WindowMaximized(maximized) => {
                self.window_maximized = maximized;
            }
            Message::OpenExternalUrl(url) => {
                return crate::host::reading::open_external(url);
            }
            Message::TabNavigateBack(group) => {
                return self.tab_navigate(group, false);
            }
            Message::TabNavigateForward(group) => {
                return self.tab_navigate(group, true);
            }
            Message::WindowEvent(iced::window::Event::Unfocused) => {
                crate::host::context_mode::window_blurred(self);
                self.gesture.cancel();
                self.drag_revision = None;
                self.resize_preview.clear();
                self.resizing_split = None;
            }
            Message::WindowEvent(_) => {}
            Message::Pump => {
                self.pump();
                self.catalog_retry_tick();
                self.refresh_semantics();
                // XPI themes: the header animation advances with the pump,
                // honoring its own per-frame delays.
                self.appearance.tick_theme_animation();
                // W12: the quit schedule advances with the pump; the exit
                // task closes the window only from ReadyToExit.
                if let Some(task) = self.shutdown_step() {
                    return task;
                }
                if let Some(task) = self.focus_fresh_search_input() {
                    return task;
                }
                return crate::host::reading::scroll_pending(self);
            }
            Message::Layout(action) => {
                // W12: while the quit schedule is being resolved the layout
                // is frozen; the close machinery mutates it exclusively.
                if self.shutdown.is_some() {
                    self.status =
                        "Quitting: resolve the quit (decide or cancel) before changing the layout"
                            .into();
                } else if !self.has_composing_view() && self.layout_fits(&action) {
                    let outcome = flavite_workspace::reduce(&self.workspace, action);
                    self.commit(outcome);
                } else {
                    self.status =
                        "This layout change needs more space or an unfinished composition to end"
                            .into();
                }
            }
            Message::NewViewInFocused(kind) => {
                if let Some(group) = self
                    .focused_group()
                    .or_else(|| self.workspace.first_group())
                {
                    self.dispatch_layout(|revision| match kind {
                        flavite_workspace::ViewKind::Empty => LayoutAction::OpenEmpty {
                            expected_revision: revision,
                            group,
                        },
                        flavite_workspace::ViewKind::Notes => LayoutAction::OpenNotes {
                            expected_revision: revision,
                            group,
                        },
                        flavite_workspace::ViewKind::Settings => LayoutAction::OpenSettings {
                            expected_revision: revision,
                            group,
                        },
                        flavite_workspace::ViewKind::Note(_) => LayoutAction::OpenEmpty {
                            expected_revision: revision,
                            group,
                        },
                        flavite_workspace::ViewKind::Graph(_) => LayoutAction::OpenGraph {
                            expected_revision: revision,
                            group,
                        },
                        flavite_workspace::ViewKind::Preview(_) => LayoutAction::OpenContext {
                            expected_revision: revision,
                            view: flavite_workspace::ContextViewKind::Preview,
                            binding: flavite_workspace::ContextBinding::FollowExplorationOrDocument,
                            group,
                        },
                        flavite_workspace::ViewKind::Outline(_) => LayoutAction::OpenContext {
                            expected_revision: revision,
                            view: flavite_workspace::ContextViewKind::Outline,
                            binding: flavite_workspace::ContextBinding::FollowDocument,
                            group,
                        },
                        flavite_workspace::ViewKind::Properties(_) => LayoutAction::OpenContext {
                            expected_revision: revision,
                            view: flavite_workspace::ContextViewKind::Properties,
                            binding: flavite_workspace::ContextBinding::FollowDocument,
                            group,
                        },
                        flavite_workspace::ViewKind::Backlinks(_) => LayoutAction::OpenContext {
                            expected_revision: revision,
                            view: flavite_workspace::ContextViewKind::Backlinks,
                            binding: flavite_workspace::ContextBinding::FollowDocument,
                            group,
                        },
                        flavite_workspace::ViewKind::Search => LayoutAction::OpenSearch {
                            expected_revision: revision,
                            group,
                        },
                        flavite_workspace::ViewKind::Replace => LayoutAction::OpenReplace {
                            expected_revision: revision,
                            group,
                        },
                        // History opens for a specific note through the
                        // note tab's group actions, never generically.
                        flavite_workspace::ViewKind::History(_) => LayoutAction::OpenEmpty {
                            expected_revision: revision,
                            group,
                        },
                    });
                }
            }
            Message::OpenIntent(intent) => self.open_intent(intent),
            Message::GraphAction {
                tab,
                incarnation,
                message,
                key,
            } => self.handle_graph_action(tab, incarnation, message, key),
            Message::GraphNodeCommand {
                tab,
                incarnation,
                key,
                command,
            } => {
                // D-02 (S04): the accessible list and the visual renderers
                // share one pairing rule — navigation keys on the mounted
                // geometry's identity epoch (the hit geometry is frozen for
                // the gesture hold while a newer semantic frame stays
                // pending as "Updating"); Insert and every mutating
                // authority keep the exact current-frame pairing.
                let navigation = matches!(
                    command,
                    crate::host::graph::GraphCommand::Open(_)
                        | crate::host::graph::GraphCommand::Select(_)
                        | crate::host::graph::GraphCommand::ToggleSelected(_)
                        | crate::host::graph::GraphCommand::NextListPage
                        | crate::host::graph::GraphCommand::PreviousListPage
                        | crate::host::graph::GraphCommand::NextOccurrences
                        | crate::host::graph::GraphCommand::PreviousOccurrences
                );
                let incarnation_ok = self
                    .workspace
                    .tab(&tab)
                    .is_some_and(|s| s.interaction().incarnation == incarnation);
                let gate_ok = self.graph.state(tab).is_some_and(|s| {
                    let key_current = s.geometry_key.is_some_and(|current| {
                        if navigation {
                            key.epoch == current.epoch && key.generation <= current.generation
                        } else {
                            key == current
                        }
                    });
                    if navigation {
                        key_current && !s.filter.expanded
                    } else {
                        key_current && !s.updating && !s.stale
                    }
                }) && (navigation
                    || self
                        .flavite
                        .as_ref()
                        .is_some_and(flavite_api::Flavite::graph_is_current));
                if incarnation_ok && gate_ok {
                    crate::host::graph::command(self, tab, command);
                } else {
                    self.graph.stale_discards_total += 1;
                }
            }
            Message::CreateFromNode(tab) => {
                if self.picker.open || self.palette_open || self.strip_menu.is_some() {
                    return Task::none();
                }
                return crate::host::graph::create_from_selected(self, tab);
            }
            Message::LocateFromNode(tab) => {
                if self.picker.open || self.palette_open || self.strip_menu.is_some() {
                    return Task::none();
                }
                return crate::host::graph::locate_from_selected(self, tab);
            }
            Message::GraphCommand { tab, command } => {
                if self.picker.open || self.palette_open || self.strip_menu.is_some() {
                    return Task::none();
                }
                crate::host::graph::command(self, tab, command);
            }
            Message::InspectGraphOccurrence {
                tab,
                incarnation,
                key,
                index,
            } => crate::host::occurrences::inspect(self, tab, incarnation, key, index),
            Message::GraphFilterInput {
                tab,
                incarnation,
                field,
                value,
            } => {
                crate::graph::filters::input(self, tab, incarnation, field, value);
            }
            Message::GraphFilterBounds { tab, field, bounds } => {
                if let Some(state) = self.graph.state_mut(tab) {
                    state.filter_bounds.insert(field, bounds);
                }
            }
            Message::GraphBounds(tab, rect) => {
                if let Some(state) = self.graph.state_mut(tab) {
                    state.bounds = Some(rect);
                }
            }
            Message::GraphNoticeBounds(tab, rect) => {
                if let Some(state) = self.graph.state_mut(tab) {
                    state.notice_bounds = Some(rect);
                }
            }
            Message::GroupMenu(group, menu) => {
                if self.has_composing_view() {
                    return Task::none();
                }
                self.dispatch_layout(|revision| LayoutAction::FocusGroup {
                    expected_revision: revision,
                    group,
                });
                self.menu_selected = crate::workspace::tab_strip::menu_entries(self, group, menu)
                    .iter()
                    .position(|entry| entry.action.is_some())
                    .unwrap_or(0);
                self.strip_menu = match self.strip_menu {
                    Some((open_group, open_menu)) if open_group == group && open_menu == menu => {
                        None
                    }
                    _ => Some((group, menu)),
                };
            }
            Message::TabPressed(tab) => {
                if self.has_composing_view() || self.picker.open || self.palette_open {
                    return Task::none();
                }
                self.strip_menu = None;
                self.gesture.press(tab);
                if let Some(pointer) = self.pointer {
                    self.gesture.moved(pointer);
                }
                let revision = self.workspace.revision();
                let outcome = flavite_workspace::reduce(
                    &self.workspace,
                    LayoutAction::ActivateTab {
                        expected_revision: revision,
                        tab,
                    },
                );
                self.commit(outcome);
                self.drag_revision = Some(self.workspace.revision());
            }
            Message::PaletteOpen => {
                self.context_mode.palette_target = crate::host::context_mode::EditorTarget::capture(
                    self,
                    self.workspace.focused_tab(),
                );
                self.palette_open = true;
                self.palette_selected = 0;
                return iced::widget::operation::focus(crate::workspace_shell::PALETTE_INPUT_ID);
            }
            Message::PaletteClose => {
                self.palette_open = false;
                self.context_mode.palette_target = None;
                return crate::host::context_mode::resume_focus(self);
            }
            Message::PaletteQuery(query) => {
                self.palette_query = query;
                self.palette_selected = 0;
            }
            Message::PaletteNext => {
                let last = self.palette_matches().len().saturating_sub(1);
                self.palette_selected = (self.palette_selected + 1).min(last);
            }
            Message::PalettePrevious => {
                self.palette_selected = self.palette_selected.saturating_sub(1);
            }
            Message::PaletteSubmit => {
                let selected = self.palette_selected;
                return self.run_palette_selection(selected);
            }
            Message::PalettePick(index) => return self.run_palette_selection(index),
            Message::PickerOpen => {
                self.picker = Picker {
                    open: true,
                    query: String::new(),
                    selected: 0,
                    replace_tab: None,
                };
                if self.catalog_host.entries.is_empty() {
                    self.request_catalog_refresh();
                }
                return iced::widget::operation::focus(crate::workspace_shell::PICKER_INPUT_ID);
            }
            Message::PickerClose => self.picker = Picker::default(),
            Message::PickerQuery(query) => {
                self.picker.query = query;
                self.picker.selected = 0;
            }
            Message::PickerNext => {
                let last = self.picker_matches().len().saturating_sub(1);
                self.picker.selected = (self.picker.selected + 1).min(last);
            }
            Message::PickerPrevious => {
                self.picker.selected = self.picker.selected.saturating_sub(1);
            }
            Message::PickerSubmit => {
                let selected = self.picker.selected;
                return self.run_picker_selection(selected);
            }
            Message::PickerPick(index) => return self.run_picker_selection(index),
            Message::ProfilePickerOpen => {
                self.profile_picker = Some(crate::app::ProfilePickerState::default());
                return iced::widget::operation::focus(
                    crate::workspace_shell::PROFILE_PICKER_INPUT_ID,
                );
            }
            Message::ProfilePickerClose => self.profile_picker = None,
            Message::ProfilePickerQuery(query) => {
                if let Some(state) = &mut self.profile_picker {
                    state.query = query;
                    state.selected = 0;
                }
            }
            Message::ProfilePickerNext => {
                let last = self.profile_picker_matches().len().saturating_sub(1);
                if let Some(state) = &mut self.profile_picker {
                    state.selected = (state.selected + 1).min(last);
                }
            }
            Message::ProfilePickerPrevious => {
                if let Some(state) = &mut self.profile_picker {
                    state.selected = state.selected.saturating_sub(1);
                }
            }
            Message::ProfilePickerSubmit => {
                let selected = self.profile_picker.as_ref().map_or(0, |s| s.selected);
                return self.run_profile_picker_selection(selected);
            }
            Message::ProfilePickerPick(index) => return self.run_profile_picker_selection(index),
            Message::RunHostCommand(id) => return host_commands::dispatch(self, id),
            Message::RunCoreCommand(id) => return self.run_core_command(id),
            Message::RefreshCatalog => self.request_catalog_refresh(),
            Message::TopMenu(menu) => {
                // The standard menu bar never interrupts composition (D-03).
                if !self.has_composition() {
                    let group = self
                        .focused_group()
                        .or_else(|| self.workspace.group_order().first().copied());
                    if let Some(group) = group {
                        self.strip_menu = Some((group, menu));
                        self.menu_selected = 0;
                    }
                }
            }
            // ---- W10: Notes view ----
            Message::NotesFilter { tab, value } => {
                if self.workspace.tab(&tab).is_some() {
                    crate::host::file_browser::filter_changed(self, Some(tab), &value);
                    self.notes_filters.insert(tab, value);
                } else {
                    self.notes_filters.remove(&tab);
                }
                let scoped = format!("tree{}:", tab.raw());
                self.sidebar_bounds
                    .retain(|key, _| !key.starts_with(&scoped));
            }
            // ---- W10: Search view ----
            Message::SearchQuery { tab, value } => self.search.edited(tab, value),
            Message::SearchSubmitNow { tab } => {
                self.search.submit_now(tab);
            }
            Message::SearchNextPage { tab } => self.search.next_page(tab, self.flavite.as_ref()),
            Message::SearchRefresh { tab } => self.search.refresh(tab),
            Message::SearchSetMode { tab, mode } => self.search.set_mode(tab, mode),
            // ---- RFC-0006 S07: vault source Find / replacement preview ----
            Message::ReplaceInspect { tab, item_id } => {
                self.replace.inspect(tab, item_id, self.flavite.as_ref())
            }
            Message::ReplaceCollapse { tab, path } => {
                let state = self.replace.tabs.entry(tab).or_default();
                state.geometry_changed();
                if !state.collapsed.insert(path.clone()) {
                    state.collapsed.remove(&path);
                }
            }
            Message::ReplaceEdit { tab, field, value } => {
                self.replace.edited(tab, field, value);
            }
            Message::ReplaceToggle { tab, flag } => self.replace.toggle(tab, flag),
            Message::ReplaceSetMode { tab, mode } => self.replace.set_mode(tab, mode),
            Message::ReplaceSubmitNow { tab } => {
                self.replace.submit_now(tab);
            }
            Message::ReplaceNextPage { tab } => self.replace.next_page(tab, self.flavite.as_ref()),
            Message::ReplaceRunPreview { tab } => {
                self.replace.run_preview(tab, self.flavite.as_ref())
            }
            Message::ReplaceSelect {
                tab,
                target,
                selection,
            } => {
                if self.replace.validate_preview(tab, &target) {
                    self.replace.select(tab, selection, self.flavite.as_ref());
                }
            }
            Message::ReplaceApply { tab, target } => {
                if self.replace.validate_preview(tab, &target) {
                    self.replace.apply(tab, self.flavite.as_ref());
                }
            }
            Message::ReplaceCancel { tab, job_id } => {
                if self.replace.validate_job(tab, &job_id) {
                    self.replace.cancel_job(tab, self.flavite.as_ref());
                }
            }
            Message::ReplaceResume { tab, job_id } => {
                if self.replace.validate_job(tab, &job_id) {
                    self.replace.resume_job(tab, self.flavite.as_ref());
                }
            }
            Message::ReplaceRevert { tab, job_id } => {
                if self.replace.validate_job(tab, &job_id) {
                    self.replace.revert_job(tab, self.flavite.as_ref());
                }
            }
            Message::ReplaceFocusTab { tab } => {
                self.status = format!("Replacement job on tab {}", tab.raw());
            }
            // ---- W10: History view ----
            Message::HistoryRefresh { tab } => {
                if let Some(locator) =
                    self.workspace
                        .tab(&tab)
                        .and_then(|session| match session.kind() {
                            flavite_workspace::ViewKind::History(locator) => Some(locator.clone()),
                            _ => None,
                        })
                {
                    crate::views::history::load(self, tab, &locator);
                }
            }
            Message::HistoryRestore { tab, hash } => {
                self.restore_history_snapshot(tab, &hash);
            }
            // ---- W10: navigation ----
            Message::NavigateBack(tab) => self.navigate_history(tab, false),
            Message::NavigateForward(tab) => self.navigate_history(tab, true),
            // ---- W10: dialogs ----
            Message::NewNoteDialog => {
                if !self.has_composition() {
                    self.dialog = Some(crate::host::dialogs::Dialog::NewNote {
                        path: String::new(),
                    });
                    return iced::widget::operation::focus(crate::host::dialogs::NEW_NOTE_INPUT_ID);
                }
            }
            Message::RenameDialog => {
                if !self.has_composition()
                    && let Some(tab) = self.focused_note_tab()
                    && let Some(from) = self.note_locator(tab)
                {
                    self.dialog = Some(crate::host::dialogs::Dialog::Rename {
                        from,
                        to: String::new(),
                        tier: None,
                    });
                    return iced::widget::operation::focus(crate::host::dialogs::RENAME_INPUT_ID);
                }
            }
            Message::AboutDialog => {
                self.dialog = Some(crate::host::dialogs::Dialog::About);
            }
            Message::OpenNoteDialog => {
                if self.has_composition() {
                    return iced::Task::none();
                }
                return crate::host::dialogs::pick_note_file();
            }
            Message::DialogInput(value) => match &mut self.dialog {
                Some(crate::host::dialogs::Dialog::NewNote { path }) => {
                    *path = value;
                }
                Some(crate::host::dialogs::Dialog::Rename { to, .. }) => {
                    *to = value;
                }
                _ => {}
            },
            Message::DialogSubmit => {
                self.submit_dialog();
            }
            Message::DialogCancel => {
                self.settings.capture = None;
                if matches!(
                    self.dialog,
                    Some(crate::host::dialogs::Dialog::Close { .. })
                ) {
                    // W12: cancelling the decision dialog during a quit
                    // cancels the whole quit schedule.
                    if self.shutdown.is_some() {
                        self.cancel_shutdown();
                    } else {
                        self.cancel_close();
                    }
                } else if matches!(
                    self.dialog,
                    Some(crate::host::dialogs::Dialog::ShutdownTimeout { .. })
                ) {
                    self.cancel_shutdown();
                } else {
                    self.dialog = None;
                }
            }
            Message::NotePicked(picked) => {
                self.open_picked_note(picked);
            }
            Message::ThemePackagePicked(picked) => {
                if let Some(path) = picked {
                    return crate::host::settings::handle(
                        self,
                        crate::host::settings::SettingsMessage::ThemeInstallFromPath(path),
                    );
                }
            }
            Message::ProfileImportPicked(path) => {
                if let Some(p) = path {
                    return crate::host::settings::handle(
                        self,
                        crate::host::settings::SettingsMessage::ProfilesImportPath(p),
                    );
                }
            }
            Message::ProfileExportPicked(result) => {
                if let Some((id, path)) = result {
                    return crate::host::settings::handle(
                        self,
                        crate::host::settings::SettingsMessage::ProfilesExportPath { id, path },
                    );
                }
            }
            // ---- W10: start screen ----
            Message::VaultDialog => {
                return crate::host::dialogs::pick_vault_folder();
            }
            Message::VaultPicked(picked) => {
                if let Some(root) = picked {
                    return self.update(Message::StartOpenVault(root));
                }
            }
            Message::VaultPathInput(value) => {
                self.start.path = value;
                self.start.error = None;
            }
            Message::StartOpenVault(root) => {
                if self.flavite.is_some() {
                    return iced::Task::none();
                }
                if !root.is_dir() {
                    self.start.error =
                        Some("That folder does not exist. Create it first, then open it.".into());
                    return iced::Task::none();
                }
                match Flavite::open_root(root, VaultConfig::default()) {
                    Ok(flavite) => {
                        self.start = crate::host::dialogs::StartState::default();
                        self.attach_vault(flavite);
                    }
                    Err(error) => {
                        self.start.error = Some(format!("Could not open that vault: {error}"));
                    }
                }
            }
            Message::ReviewRenameNotice(id) => {
                // Find the notice's from/to pair and open the rename dialog.
                let suggestion = self.notices.iter().find_map(|notice| {
                    if notice.id == id
                        && let flavite_api::Event::RenameSuggested { from, to, tier, .. } =
                            &notice.event
                    {
                        Some((from.clone(), to.clone(), tier.clone()))
                    } else {
                        None
                    }
                });
                if let Some((from, to, tier)) = suggestion
                    && let Ok(from_locator) = NoteLocator::from_relative(&from)
                {
                    self.dialog = Some(crate::host::dialogs::Dialog::Rename {
                        from: from_locator,
                        to: to.display().to_string(),
                        tier: Some(tier.as_str().to_owned()),
                    });
                    if let Some(index) = self.notices.iter().position(|notice| notice.id == id) {
                        self.notices.remove(index);
                        if let Some(flavite) = &self.flavite {
                            flavite.acknowledge_notice(id);
                        }
                    }
                }
            }
            Message::AcknowledgeNotice(id) => {
                if let Some(index) = self.notices.iter().position(|notice| notice.id == id) {
                    self.notices.remove(index);
                    if let Some(flavite) = &self.flavite {
                        flavite.acknowledge_notice(id);
                    }
                }
            }
            Message::EditorAction {
                tab,
                incarnation,
                action,
            } => self.handle_editor_action(tab, incarnation, action),
            Message::OpenContextView { view, group } => {
                let group = group
                    .or_else(|| self.focused_group())
                    .or_else(|| self.workspace.first_group());
                if let Some(group) = group {
                    let binding = match view {
                        flavite_workspace::ContextViewKind::Preview => {
                            flavite_workspace::ContextBinding::FollowExplorationOrDocument
                        }
                        flavite_workspace::ContextViewKind::Backlinks
                        | flavite_workspace::ContextViewKind::Outline
                        | flavite_workspace::ContextViewKind::Properties => {
                            flavite_workspace::ContextBinding::FollowDocument
                        }
                    };
                    self.dispatch_layout(|revision| LayoutAction::OpenContext {
                        expected_revision: revision,
                        view,
                        binding,
                        group,
                    });
                } else {
                    self.status = "Open a group before opening context tools".into();
                }
            }
            Message::SetContextBinding { tab, binding } => {
                self.dispatch_layout(|revision| LayoutAction::SetContextBinding {
                    expected_revision: revision,
                    tab,
                    binding,
                });
            }
            Message::RequeryContext { tab } => {
                self.contexts.detach(tab);
                self.reconcile_contexts();
            }
            Message::OpenNoteFromContext { locator } => {
                self.open_intent(crate::host::open_intents::OpenIntent::reuse(locator, None));
            }
            Message::EditSourceFromContext { locator } => {
                self.open_intent(crate::host::open_intents::OpenIntent::reuse(locator, None));
                let tab = self.workspace.focused_tab();
                if matches!(self.workspace.tab(&tab).map(|s| s.kind()), Some(flavite_workspace::ViewKind::Note(note)) if note.mode() == flavite_workspace::NoteMode::Read)
                {
                    return self.update(Message::ToggleNoteMode(tab));
                }
            }
            Message::InsertLink { locator } => self.request_link_insert(locator),
            Message::PickerInsert(index) => {
                let matches = self.picker_matches();
                self.picker = Picker::default();
                let Some(entry) = matches.get(index) else {
                    self.status = "The picked note is no longer available".into();
                    return Task::none();
                };
                match flavite_workspace::NoteLocator::from_relative(&entry.path) {
                    Ok(locator) => self.request_link_insert(locator),
                    Err(error) => {
                        self.status = format!("The picked note path cannot be linked: {error}")
                    }
                }
            }
            Message::ConfirmLinkInsert => match self.linking.confirmed() {
                Some((sequence, plan_id)) => {
                    let (serialized, display) = match self.linking.state() {
                        crate::host::linking::GestureState::Ready {
                            serialized_link,
                            target,
                            ..
                        } => (serialized_link.clone(), target.clone()),
                        _ => (String::new(), String::new()),
                    };
                    self.commit_link_insert(sequence, plan_id, serialized, display);
                }
                None => self.status = "No confirmed link plan is outstanding".into(),
            },
            Message::CancelLinkInsert => {
                self.linking.cancel();
                self.status = "Link insertion cancelled; the note is unchanged".into();
            }
        }
        // Geometry is re-solved on layout commits (see `commit`), window
        // size changes, and active resize previews — not on every message.
        // Semantics are refreshed once by `update` on every path.
        if self.window_geometry_dirty || !self.resize_preview.is_empty() {
            self.project_geometry();
            self.window_geometry_dirty = false;
        }
        if let Some(sequence) = self.linking.take_cancelled()
            && let Some(client) = self.linking.client
            && let Some(api) = &self.flavite
        {
            api.cancel_link_intent(client, sequence);
        }

        Task::none()
    }
}
