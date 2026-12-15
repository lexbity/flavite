use super::*;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EditOpArgs {
    range: (usize, usize),
    replacement: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ApplyEditsArgs {
    operation: crate::editor_commands::OperationArg,
    buffer_id: u64,
    revision: u64,
    ops: Vec<EditOpArgs>,
    /// Undo-unit policy (RFC-0006 D-06/TD-8). Default `Isolated`: general
    /// clients get one boundary undo unit and cannot silently merge with
    /// neighboring typing. The editor's captured typing path requests
    /// `typing` explicitly through its own typed action.
    undo_policy: Option<UndoPolicyArg>,
    editor: Option<flavite_buffer::history::EditorEdit>,
}

/// Wire form of the undo policy (§6.1: explicit snake_case discriminants).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum UndoPolicyArg {
    Isolated,
    Typing,
    Context { origin: String },
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BufferRevisionArgs {
    buffer_id: u64,
    revision: u64,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReconcileArgs {
    scope: String,
    mode: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RenameArgs {
    from: PathBuf,
    to: PathBuf,
    strategy: Option<RenameStrategyArg>,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RenameStrategyArg {
    Rewrite,
    Alias,
    #[serde(rename = "none")]
    NoRewrite,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResolveArgs {
    path: PathBuf,
    resolution: String,
    new_path: Option<PathBuf>,
}

pub(crate) fn decode<T: serde::de::DeserializeOwned>(invocation: &Invocation) -> Result<T, String> {
    serde_json::from_value(invocation.args.clone()).map_err(|error| error.to_string())
}

/// Arguments for the note-open commands: a bare vault-relative path, or an
/// object form (`{"path": …}`) so hosts can attach navigation metadata
/// (target, anchor, by_id, create_if_unresolved) alongside the path.
/// `policy` distinguishes opening existing notes from creating missing
/// ones; the default keeps the established create-if-missing behavior.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum OpenArgs {
    Path(PathBuf),
    Object {
        path: PathBuf,
        #[serde(default)]
        policy: OpenPolicyArg,
    },
}

/// Wire form of [`flavite_vault::session::OpenPolicy`].
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum OpenPolicyArg {
    #[default]
    CreateIfMissing,
    ExistingOnly,
}

impl From<OpenPolicyArg> for flavite_vault::session::OpenPolicy {
    fn from(policy: OpenPolicyArg) -> Self {
        match policy {
            OpenPolicyArg::CreateIfMissing => Self::CreateIfMissing,
            OpenPolicyArg::ExistingOnly => Self::ExistingOnly,
        }
    }
}

pub(super) fn handle_property(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: crate::PropertyEditArgs = decode(invocation)?;
    Ok(session.execute(SessionCommand::EditStructure {
        buffer_id: args.buffer_id.into(),
        revision: Revision::new(args.revision),
        edit: flavite_vault::properties::StructureEdit::Property {
            key: args.key,
            value: args.value,
        },
    }))
}
pub(super) fn handle_task(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: crate::TaskEditArgs = decode(invocation)?;
    Ok(session.execute(SessionCommand::EditStructure {
        buffer_id: args.buffer_id.into(),
        revision: Revision::new(args.revision),
        edit: flavite_vault::properties::StructureEdit::Task {
            start: args.start,
            checked: args.checked,
        },
    }))
}
/// Facade-routed commands (`search.*`): registered for capability
/// classification; execution happens on the facade turn through the
/// QueryService, never through the Session command pump.
pub(super) fn handle_facade_routed(
    _session: &Session,
    _invocation: &Invocation,
) -> Result<SessionResult, String> {
    Err("search commands are routed on the facade turn".into())
}

pub(super) fn handle_open(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let (path, policy) = match decode::<OpenArgs>(invocation)? {
        OpenArgs::Path(path) => (path, OpenPolicyArg::default()),
        OpenArgs::Object { path, policy } => (path, policy),
    };
    Ok(session.execute(SessionCommand::OpenNote {
        path,
        policy: policy.into(),
    }))
}
pub(super) fn handle_close(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    crate::documents::handle_close(session, invocation)
}
pub(super) fn handle_save(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let path = decode(invocation)?;
    Ok(session.execute(SessionCommand::SaveNote { path }))
}
pub(super) fn handle_create(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let path = decode(invocation)?;
    Ok(session.execute(SessionCommand::CreateNote { path }))
}
pub(super) fn handle_link_prepare(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: crate::links::LinkPrepareArgs = decode(invocation)?;
    let policy = match args.stable_link_policy.as_str() {
        "disabled" => flavite_vault::link::StableLinkPolicy::Disabled,
        "prefer_stable" => flavite_vault::link::StableLinkPolicy::PreferStable,
        other => {
            return Err(format!(
                "stable_link_policy must be `disabled` or `prefer_stable`, got {other:?}"
            ));
        }
    };
    let request = flavite_vault::link::LinkPrepareRequest {
        intent: flavite_vault::link::LinkIntent {
            client: flavite_vault::link::ClientToken(args.intent.client),
            sequence: args.intent.sequence,
        },
        buffer_id: args.source.buffer_id,
        revision: args.source.revision,
        caret: args.source.caret,
        target_path: args.target_path,
        expected_target: Some(args.expected_target),
        stable_link_policy: policy,
        removal: None,
        completion: args.completion,
    };
    Ok(session.execute(SessionCommand::LinkPrepare {
        request,
        request_id: invocation.request_id,
    }))
}

pub(super) fn handle_link_prepare_remove(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: crate::links::LinkRemovalArgs = decode(invocation)?;
    if args.expected_source.len() > 8192 {
        return Err("occurrence exceeds 8 KiB".into());
    }
    Ok(session.execute(SessionCommand::LinkPrepare {
        request_id: invocation.request_id,
        request: flavite_vault::link::LinkPrepareRequest {
            intent: flavite_vault::link::LinkIntent {
                client: flavite_vault::link::ClientToken(args.intent.client),
                sequence: args.intent.sequence,
            },
            buffer_id: args.source.buffer_id,
            revision: args.source.revision,
            caret: args.start,
            target_path: args.target_path,
            expected_target: None,
            stable_link_policy: flavite_vault::link::StableLinkPolicy::Disabled,
            completion: None,
            removal: Some(flavite_vault::link::RemovalRequest {
                start: args.start,
                end: args.end,
                expected_source: args.expected_source,
                epoch: args.epoch,
                target_entity_id: args.target_entity_id,
                target_is_attachment: args.target_is_attachment,
                target_is_unresolved: args.target_is_unresolved,
            }),
        },
    }))
}
pub(super) fn handle_link_remove(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: crate::links::LinkInsertArgs = decode(invocation)?;
    Ok(session.execute(SessionCommand::LinkRemove {
        intent: flavite_vault::link::LinkIntent {
            client: flavite_vault::link::ClientToken(args.intent.client),
            sequence: args.intent.sequence,
        },
        plan_id: args.plan_id,
    }))
}

pub(super) fn handle_link_insert(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    // The raw edit shape is rejected explicitly: no ambiguous union with
    // the old link.insert payload (RFC §9.1).
    if invocation.args.get("ops").is_some() {
        return Err(Flavite::raw_link_insert_rejection().to_owned());
    }
    let args: crate::links::LinkInsertArgs = decode(invocation)?;
    Ok(session.execute(SessionCommand::LinkInsert {
        intent: flavite_vault::link::LinkIntent {
            client: flavite_vault::link::ClientToken(args.intent.client),
            sequence: args.intent.sequence,
        },
        plan_id: args.plan_id,
    }))
}

pub(crate) fn decode_undo_policy(
    value: Option<UndoPolicyArg>,
) -> Result<flavite_buffer::undo::UndoPolicy, String> {
    let policy = match value.unwrap_or(UndoPolicyArg::Isolated) {
        UndoPolicyArg::Isolated => flavite_buffer::undo::UndoPolicy::Isolated,
        UndoPolicyArg::Typing => flavite_buffer::undo::UndoPolicy::Typing,
        UndoPolicyArg::Context { origin } => {
            if origin.len() != 32
                || !origin
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err("context undo origin must be 32 lowercase hex characters".into());
            }
            flavite_buffer::undo::UndoPolicy::Context {
                origin: u128::from_str_radix(&origin, 16)
                    .map_err(|_| "invalid context undo origin")?,
            }
        }
    };
    Ok(policy)
}

pub(super) fn handle_edits(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: ApplyEditsArgs = decode(invocation)?;
    use flavite_buffer::undo::EditOp;
    use flavite_syntax::text::{Span, TextByte};
    let ops = args
        .ops
        .into_iter()
        .map(|op| {
            EditOp::new(
                Span::new(TextByte(op.range.0), TextByte(op.range.1)),
                op.replacement,
            )
        })
        .collect();
    // Absent field = Isolated (D-06 default).
    let undo_policy = decode_undo_policy(args.undo_policy)?;
    Ok(session.execute(SessionCommand::ApplyEdits {
        buffer_id: BufferId::from(args.buffer_id),
        revision: Revision::new(args.revision),
        ops,
        undo_policy,
        editor: args.editor,
        operation: args.operation.decode(args.buffer_id)?,
        unit: None,
    }))
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HistoryOperationArgs {
    buffer_id: u64,
    revision: u64,
    operation: crate::editor_commands::OperationArg,
}

pub(super) fn handle_undo(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: HistoryOperationArgs = decode(invocation)?;
    Ok(session.execute(SessionCommand::Undo {
        buffer_id: BufferId::from(args.buffer_id),
        revision: Revision::new(args.revision),
        operation: args.operation.decode(args.buffer_id)?,
    }))
}
pub(super) fn handle_seal_undo_group(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: BufferRevisionArgs = decode(invocation)?;
    Ok(session.seal_undo_group(BufferId::from(args.buffer_id), Revision::new(args.revision)))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EditingHistoryArgs {
    buffer_id: u64,
    revision: u64,
    cursor: Option<flavite_buffer::history::HistoryCursor>,
    limit: Option<usize>,
}

pub(super) fn handle_editing_history(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: EditingHistoryArgs = decode(invocation)?;
    let limit = args.limit.unwrap_or(flavite_buffer::history::PAGE_LIMIT);
    if !(1..=flavite_buffer::history::PAGE_LIMIT).contains(&limit) {
        return Err("History page limit must be 1..=100".into());
    }
    Ok(session.execute(SessionCommand::EditingHistory {
        buffer_id: args.buffer_id.into(),
        revision: Revision::new(args.revision),
        cursor: args.cursor,
        limit,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RestoreEditingStateArgs {
    operation: crate::editor_commands::OperationArg,
    buffer_id: u64,
    revision: u64,
    target: flavite_buffer::history::HistoryTarget,
}

pub(super) fn handle_restore_editing_state(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: RestoreEditingStateArgs = decode(invocation)?;
    Ok(session.execute(SessionCommand::RestoreEditingState {
        buffer_id: args.buffer_id.into(),
        revision: Revision::new(args.revision),
        target: args.target,
        operation: args.operation.decode(args.buffer_id)?,
    }))
}
pub(super) fn handle_redo(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: HistoryOperationArgs = decode(invocation)?;
    Ok(session.execute(SessionCommand::Redo {
        buffer_id: BufferId::from(args.buffer_id),
        revision: Revision::new(args.revision),
        operation: args.operation.decode(args.buffer_id)?,
    }))
}
pub(super) fn handle_reconcile(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: ReconcileArgs = decode(invocation)?;
    let scope = match args.scope.as_str() {
        "full" => ReconcileScope::Full,
        _ => return Err("scope must be `full`".into()),
    };
    let mode = match args.mode.as_str() {
        "fast" => ReconcileMode::FastMetadata,
        "verify" => ReconcileMode::VerifyContent,
        _ => return Err("mode must be `fast` or `verify`".into()),
    };
    Ok(session.execute(SessionCommand::Reconcile { scope, mode }))
}
pub(super) fn handle_rename(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: RenameArgs = decode(invocation)?;
    let strategy = args.strategy.map(|strategy| match strategy {
        RenameStrategyArg::Rewrite => flavite_vault::types::RenameStrategy::Rewrite,
        RenameStrategyArg::Alias => flavite_vault::types::RenameStrategy::Alias,
        RenameStrategyArg::NoRewrite => flavite_vault::types::RenameStrategy::None,
    });
    Ok(session.execute(SessionCommand::RenameNote {
        from: args.from,
        to: args.to,
        strategy,
    }))
}
pub(super) fn handle_resolve(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: ResolveArgs = decode(invocation)?;
    let resolution = match args.resolution.as_str() {
        "keep_mine" => crate::session::ConflictResolution::KeepMine,
        "reload" => crate::session::ConflictResolution::Reload,
        "save_as" => crate::session::ConflictResolution::SaveAs {
            new_path: args.new_path.ok_or("save_as requires new_path")?,
        },
        "merge" => crate::session::ConflictResolution::Merge,
        _ => return Err("resolution must be keep_mine, reload, save_as, or merge".into()),
    };
    Ok(session.execute(SessionCommand::ResolveConflict {
        path: args.path,
        resolution,
    }))
}
/// Wire form of the local-history list request (W10).
#[derive(Debug, Deserialize)]
pub(super) struct HistoryArgs {
    path: PathBuf,
    #[serde(default = "default_history_limit")]
    limit: usize,
}

pub(super) fn default_history_limit() -> usize {
    100
}

pub(super) fn handle_history(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: HistoryArgs = decode(invocation)?;
    let entries = session.note_history(&args.path, args.limit)?;
    Ok(SessionResult::Success(
        crate::session::CommandResult::NoteHistory {
            path: args.path,
            entries,
        },
    ))
}

/// Wire form of the local-history restore request (W10).
#[derive(Debug, Deserialize)]
pub(super) struct RestoreHistoryArgs {
    path: PathBuf,
    buffer_id: u64,
    revision: u64,
    hash: String,
}

pub(super) fn handle_restore_history(
    session: &Session,
    invocation: &Invocation,
) -> Result<SessionResult, String> {
    let args: RestoreHistoryArgs = decode(invocation)?;
    Ok(session.execute(SessionCommand::RestoreHistory {
        path: args.path,
        buffer_id: BufferId::from(args.buffer_id),
        revision: Revision::new(args.revision),
        hash: args.hash,
    }))
}
