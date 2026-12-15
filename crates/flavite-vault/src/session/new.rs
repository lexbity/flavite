use super::*;

impl Session {
    /// Create a new Session without a buffer-transition broadcast.
    pub fn new(
        identity: VaultIdentity,
        actor: VaultActorHandle,
        buffer_manager: BufferManager,
        pulse: PulseChannel,
        notice: NoticeChannel,
        config: VaultConfig,
    ) -> Self {
        Self::new_inner(identity, actor, buffer_manager, pulse, notice, config, None)
    }

    /// Create a new Session with an explicit OS data directory (S8/M3).
    ///
    /// Library code never reads the data-directory override; binaries and
    /// tests pass the resolved directory here. `None` selects the resolved
    /// platform default. The recovery checkpoint store roots under this
    /// directory.
    pub fn new_with_data_dir(
        identity: VaultIdentity,
        actor: VaultActorHandle,
        buffer_manager: BufferManager,
        pulse: PulseChannel,
        notice: NoticeChannel,
        config: VaultConfig,
        data_dir: Option<PathBuf>,
    ) -> Self {
        Self::new_inner(
            identity,
            actor,
            buffer_manager,
            pulse,
            notice,
            config,
            data_dir,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new_inner(
        identity: VaultIdentity,
        actor: VaultActorHandle,
        mut buffer_manager: BufferManager,
        pulse: PulseChannel,
        notice: NoticeChannel,
        config: VaultConfig,
        data_dir: Option<PathBuf>,
    ) -> Self {
        let actor_events = actor.events();
        let actor_buffer_patches = actor.buffer_patch_requests();
        // RFC-0005 S5: capture the stamp-version handle before the manager
        // moves into its mutex — the graph service reads it lock-free.
        let graph_stamp_version = buffer_manager.graph_stamp_handle();
        // RFC-0005 S6: the buffer-transition broadcast. Session constructs
        // the pair (§5.1); the manager's audited choke points carry the
        // sending end, and the graph service takes the watch (its wake
        // select's buffer arm). A taken-by-spy watch (tests) leaves the
        // service on its inert stub — lossy, recovered by the sweep, never
        // incorrect.
        let (buffer_signal, buffer_watch) = BufferSignal::new();
        buffer_manager.set_graph_stamp_notifier(buffer_signal.notifier());
        let manager = Arc::new(Mutex::new(buffer_manager));
        let recovery_writer = {
            let dir = crate::identity::vault_private_backing_dir(
                &identity.root,
                identity.uuid,
                "recovery",
            );
            Some(Arc::new(Mutex::new(RecoveryWriter::new(
                RecoveryConfig::new(
                    identity.uuid.to_string(),
                    dir,
                    manager.lock_recovering().recovery_interval(),
                ),
            ))))
        };
        let recovery_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let recovery_worker = recovery_writer.as_ref().map(|writer| {
            let manager = manager.clone();
            let writer = writer.clone();
            let stop = recovery_stop.clone();
            let root = identity.root.clone();
            let actor = actor.clone();
            std::thread::Builder::new()
                .name("vault-recovery".into())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        // Decide admission from tiny stamps before copying
                        // text or hashing a document. Never wait for the
                        // recovery writer's disk work while holding the
                        // buffer manager needed by interactive edits.
                        let candidates = {
                            let manager = manager.lock_recovering();
                            manager
                                .dirty_buffers()
                                .into_iter()
                                .map(|(_, buffer)| (buffer.buffer_id(), buffer.revision()))
                                .collect::<Vec<_>>()
                        };
                        let due = {
                            let writer = writer.lock_recovering();
                            candidates
                                .into_iter()
                                .filter(|(id, revision)| {
                                    writer.should_write_revision(*id, *revision)
                                })
                                .map(|(id, _)| id)
                                .collect::<Vec<_>>()
                        };
                        let buffer_manager = manager.lock_recovering();
                        let dirty = due
                            .into_iter()
                            .filter_map(|id| {
                                let buffer = buffer_manager.get_buffer_by_id(id)?;
                                if !buffer.is_dirty() {
                                    return None;
                                }
                                Some((buffer_manager.path_for_id(id)?, buffer))
                            })
                            .map(|(path, buffer)| {
                                (
                                    native_note_key(path, &root),
                                    // O(1) Arc clone of the merge base under
                                    // the lock; the Vec copy for pinning
                                    // happens below, off the lock.
                                    buffer.base_bytes_shared(),
                                    // O(1) staged capture under the lock;
                                    // full serialization happens below, off
                                    // the lock (RFC-0011 S3/T14).
                                    StagedRecovery::from_buffer(buffer),
                                )
                            })
                            .collect::<Vec<_>>();
                        drop(buffer_manager);
                        for (key, base, staged) in dirty {
                            let snapshot = flavite_buffer::recovery::RecoveryFile::from_staged(
                                staged, 0, false,
                            );
                            let due = writer.lock_recovering().should_write_snapshot(&snapshot);
                            if due
                                && actor
                                    .pin_merge_base(key.clone(), base.as_ref().to_vec())
                                    .is_ok()
                            {
                                writer.lock_recovering().write_snapshot(&key, snapshot);
                            }
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                })
                .expect("recovery worker thread creation failed")
        });
        // RFC-0011 S7: the autosave worker. The host pump captures O(1)
        // staged snapshots under the turn; this thread materializes and
        // encodes them (full serialization) off the turn so the UI pump
        // never serializes a document.
        let (autosave_jobs, autosave_results, autosave_worker) = {
            let (jobs, receiver) =
                crossbeam::channel::bounded::<crate::autosave::StagedAutosave>(64);
            let (sender, results) =
                crossbeam::channel::bounded::<crate::autosave::AutosaveWork>(64);
            let worker = std::thread::Builder::new()
                .name("vault-autosave".into())
                .spawn(move || {
                    while let Ok(staged) = receiver.recv() {
                        // Contain a worker panic: a panicked serialization
                        // must never silently drop an admitted autosave —
                        // it surfaces as a recorded failure on the next
                        // pump (the draft stays dirty and recoverable).
                        let path = staged.path.clone();
                        let work = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            crate::autosave::run_autosave_work(staged)
                        }))
                        .unwrap_or(crate::autosave::AutosaveWork::Panicked { path });
                        if sender.send(work).is_err() {
                            break;
                        }
                    }
                })
                .expect("autosave worker thread creation failed");
            (Some(jobs), results, Some(worker))
        };
        let (open_job_sender, open_job_receiver) = crossbeam::channel::unbounded::<OpenJob>();
        let (open_result_sender, open_result_receiver) =
            crossbeam::channel::unbounded::<OpenRead>();
        // RFC-0006 §6.10: vault-local encoding hints. The store lives under
        // `.flavite/userstate/` (OS-temp backing for virtual test vaults),
        // bound to this vault; a store or record failure is a typed pending
        // state surfaced through the returned issue string, never a silent
        // reset of confirmed choices.
        let encoding_hints = {
            let store = Some(crate::user_state::UserStateStore::at_root(
                Box::new(flavite_fs::OsFs::new()),
                crate::identity::vault_private_backing_dir(
                    &identity.root,
                    identity.uuid,
                    "userstate",
                ),
            ));
            let (state, issue) = EncodingHintsState::open(store, identity.uuid.to_string());
            if let Some(issue) = issue {
                tracing::warn!(vault = %identity.uuid, %issue, "encoding hints unavailable");
            }
            state
        };
        for worker_index in 0..OPEN_READ_WORKERS {
            let jobs = open_job_receiver.clone();
            let results = open_result_sender.clone();
            let actor = actor.clone();
            let recovery_writer = recovery_writer.clone();
            std::thread::Builder::new()
                .name(format!("vault-open-{worker_index}"))
                .spawn(move || {
                    // Workers exit when the Session drops the job sender.
                    while let Ok(job) = jobs.recv() {
                        let outcome = match job.policy {
                            // Explicit creation (W10): refuse collisions, ask
                            // the actor to create the empty file, then re-read
                            // so installation sees the on-disk snapshot.
                            OpenPolicy::CreateNew => match actor.read_file(job.path.clone()) {
                                Ok(Some(_)) => {
                                    Err(format!("note already exists: {}", job.path.display()))
                                }
                                Ok(None) => actor
                                    .create_empty_note(job.path.clone())
                                    .and_then(|()| {
                                        actor
                                            .read_file(job.path.clone())
                                            .map_err(|error| error.to_string())
                                    })
                                    .and_then(|content| {
                                        content.ok_or_else(|| {
                                            "created note disappeared before open".to_owned()
                                        })
                                    })
                                    .map(Some),
                                Err(error) => Err(error.to_string()),
                            },
                            OpenPolicy::CreateIfMissing | OpenPolicy::ExistingOnly => actor
                                .read_file(job.path.clone())
                                .map_err(|error| error.to_string()),
                        };
                        let recovery = recovery_writer.as_ref().and_then(|writer| {
                            writer.lock_recovering().read_for_note_key(&job.note_key)
                        });
                        // Sending only fails when the Session is gone; the
                        // read result is then unobservable by construction.
                        let _ = results.send(OpenRead {
                            path: job.path,
                            policy: job.policy,
                            outcome,
                            recovery,
                        });
                    }
                })
                .expect("open worker thread creation failed");
        }
        let link_plans = std::sync::Arc::new(Mutex::new(crate::link::LinkPlanStore::default()));
        let (link_job_sender, link_job_receiver) = crossbeam::channel::unbounded::<LinkJob>();
        let (link_result_sender, link_result_receiver) =
            crossbeam::channel::unbounded::<LinkOutcomeMessage>();
        {
            for worker_index in 0..2 {
                let root = identity.root.clone();
                let manager = manager.clone();
                let actor = actor.clone();
                let link_plans = link_plans.clone();
                let jobs = link_job_receiver.clone();
                let results = link_result_sender.clone();
                std::thread::Builder::new()
                    .name(format!("vault-link-{worker_index}"))
                    .spawn(move || {
                        // Workers exit when the Session drops the job sender.
                        while let Ok(job) = jobs.recv() {
                            let context = crate::link::PrepareContext {
                                manager: &manager,
                                actor: &actor,
                                root: &root,
                            };
                            let outcome = match crate::link::prepare_work(&context, &job.request) {
                                Ok((plan, mut prepared)) => {
                                    let plan_id = {
                                        let mut store = link_plans.lock_recovering();
                                        let plan_id = store.allocate_plan_id();
                                        prepared.plan_id = plan_id;
                                        if store.complete_prepare(plan_id, plan) {
                                            Some(plan_id)
                                        } else {
                                            None
                                        }
                                    };
                                    match plan_id {
                                        Some(plan_id) => {
                                            SessionResult::Success(CommandResult::LinkPrepared {
                                                prepared: prepared.with_plan_id(plan_id),
                                            })
                                        }
                                        None => SessionResult::LinkRejected {
                                            reason: crate::link::LinkInsertionError::IntentExpired,
                                        },
                                    }
                                }
                                Err(reason) => {
                                    link_plans
                                        .lock_recovering()
                                        .fail_prepare(job.request.intent);
                                    SessionResult::LinkRejected { reason }
                                }
                            };
                            // Sending only fails when the Session is gone;
                            // the result is then unobservable by construction.
                            let _ = results.send(LinkOutcomeMessage {
                                request_id: job.request_id,
                                result: outcome,
                            });
                        }
                    })
                    .expect("link worker thread creation failed");
            }
        }
        let (text_job_sender, text_job_receiver) = crossbeam::channel::unbounded::<TextJob>();
        let (text_result_sender, text_result_receiver) =
            crossbeam::channel::unbounded::<TextOutcomeMessage>();
        {
            for worker_index in 0..TEXT_PREPARE_WORKERS {
                let jobs = text_job_receiver.clone();
                let results = text_result_sender.clone();
                std::thread::Builder::new()
                    .name(format!("vault-text-{worker_index}"))
                    .spawn(move || {
                        // Workers exit when the Session drops the job sender.
                        while let Ok(job) = jobs.recv() {
                            if job.cancelled.load(Ordering::Acquire) {
                                // The request was cancelled before the job
                                // started; the dispatch drops this marker
                                // and records nothing (E-11).
                                let _ = results.send(TextOutcomeMessage::Cancelled {
                                    request_id: job.request_id,
                                });
                                continue;
                            }
                            let message = match job.work {
                                TextWork::Prepare(request) => TextOutcomeMessage::Prepare {
                                    request_id: job.request_id,
                                    buffer_id: request.buffer_id,
                                    revision: request.revision,
                                    outcome: crate::text_edit::prepare_ops(&job.text, &request),
                                },
                                TextWork::Find(request) => TextOutcomeMessage::Find {
                                    request_id: job.request_id,
                                    buffer_id: request.buffer_id,
                                    revision: request.revision,
                                    outcome: crate::text_edit::prepare_find(&job.text, &request),
                                },
                                TextWork::ReplacePlan(request) => TextOutcomeMessage::ReplacePlan {
                                    request_id: job.request_id,
                                    buffer_id: request.buffer_id,
                                    revision: request.revision,
                                    outcome: crate::text_edit::prepare_replace_plan(
                                        &job.text, &request,
                                    ),
                                },
                                TextWork::SelectMatches(request) => {
                                    TextOutcomeMessage::SelectMatches {
                                        request_id: job.request_id,
                                        buffer_id: request.buffer_id,
                                        revision: request.revision,
                                        outcome: crate::text_select::collect_matches(
                                            &job.text,
                                            &request,
                                            &job.cancelled,
                                        ),
                                    }
                                }
                                TextWork::KeepMatching(request) => {
                                    TextOutcomeMessage::KeepMatching {
                                        request_id: job.request_id,
                                        buffer_id: request.buffer_id,
                                        revision: request.revision,
                                        outcome: crate::text_select::collect_keep_matches(
                                            &job.text,
                                            &request,
                                            &job.cancelled,
                                        ),
                                    }
                                }
                            };
                            // Sending only fails when the Session is gone;
                            // the result is then unobservable by construction.
                            let _ = results.send(message);
                        }
                    })
                    .expect("text prepare worker thread creation failed");
            }
        }
        let text_plan_nonce = u64::from_le_bytes(
            blake3::hash(identity.uuid.as_bytes()).as_bytes()[..8]
                .try_into()
                .expect("fixed-size slice"),
        );
        let (replace_job_sender, replace_job_receiver) =
            crossbeam::channel::unbounded::<ReplaceJob>();
        let (replace_result_sender, replace_result_receiver) =
            crossbeam::channel::unbounded::<ReplaceOutcomeMessage>();
        {
            let ctx = crate::replace::preview::PreviewCtx {
                actor: actor.clone(),
                manager: manager.clone(),
                root: identity.root.clone(),
                vault_uuid: identity.uuid,
            };
            for worker_index in 0..REPLACE_PREPARE_WORKERS {
                let jobs = replace_job_receiver.clone();
                let results = replace_result_sender.clone();
                let ctx = ctx.clone();
                std::thread::Builder::new()
                    .name(format!("vault-replace-{worker_index}"))
                    .spawn(move || {
                        // Workers exit when the Session drops the job sender.
                        while let Ok(job) = jobs.recv() {
                            // Bound the working set: a cancelled scan exits
                            // at its next checkpoint.
                            let cancelled = std::sync::atomic::AtomicBool::new(false);
                            let message = match job.work {
                                ReplaceWork::Find { finder_id, request } => {
                                    let outcome = crate::replace::preview::run_find(
                                        &ctx,
                                        &request,
                                        &hex::encode(finder_id.to_be_bytes()),
                                        &crate::replace::ActorOpStoreIo::new(ctx.actor.clone()),
                                        &cancelled,
                                    );
                                    if outcome.is_err() {
                                        crate::replace::preview::cleanup_find(
                                            &ctx.root,
                                            &hex::encode(finder_id.to_be_bytes()),
                                            &crate::replace::ActorOpStoreIo::new(ctx.actor.clone()),
                                        );
                                    }
                                    ReplaceOutcomeMessage::Find {
                                        request_id: job.request_id,
                                        finder_id,
                                        outcome: outcome.map(Box::new),
                                    }
                                }
                                ReplaceWork::Preview {
                                    preview_id,
                                    request,
                                } => {
                                    let outcome = crate::replace::preview::run_preview(
                                        &ctx,
                                        &request,
                                        &hex::encode(preview_id.to_be_bytes()),
                                        &crate::replace::ReplaceStore::new(&ctx.root),
                                        &crate::replace::ActorOpStoreIo::new(ctx.actor.clone()),
                                        &cancelled,
                                    );
                                    ReplaceOutcomeMessage::Preview {
                                        request_id: job.request_id,
                                        preview_id,
                                        outcome: outcome.map(Box::new),
                                    }
                                }
                                ReplaceWork::Apply {
                                    job_id,
                                    ctx,
                                    key,
                                    store,
                                    state,
                                    cancel,
                                }
                                | ReplaceWork::Revert {
                                    job_id,
                                    ctx,
                                    key,
                                    store,
                                    state,
                                    cancel,
                                } => {
                                    let job_hex = hex::encode(job_id.to_be_bytes());
                                    let io = crate::replace::ActorOpStoreIo::new(ctx.actor.clone());
                                    let run = || -> Result<
                                        (crate::replace::JobPhase, crate::replace::JobTotals),
                                        String,
                                    > {
                                        let mut log = crate::replace::JobLog::open(
                                            Box::new(io.clone()),
                                            &store,
                                            &job_hex,
                                            key,
                                        )
                                        .map_err(|error| error.to_string())?;
                                        // Release the state mutex for the
                                        // whole run: Cancel/Status/Resume must
                                        // stay observable while items process
                                        // (D-10, NFR-12). The durable outcome
                                        // is published back afterwards.
                                        let (mode, mut items) = {
                                            let mut guard = state.lock_recovering();
                                            guard.recompute();
                                            (guard.mode, std::mem::take(&mut guard.items))
                                        };
                                        let (phase, totals) = match mode {
                                            JobMode::Revert => crate::replace::run_revert(
                                                &ctx,
                                                &job_hex,
                                                &mut items,
                                                &cancel,
                                                &mut log,
                                                &store,
                                                &io,
                                            ),
                                            JobMode::Apply => crate::replace::run_apply(
                                                &ctx,
                                                &job_hex,
                                                &mut items,
                                                &cancel,
                                                &mut log,
                                                &store,
                                                &io,
                                            ),
                                        };
                                        let mut guard = state.lock_recovering();
                                        guard.items = items;
                                        guard.phase = phase;
                                        guard.totals = totals.clone();
                                        Ok((phase, totals))
                                    };
                                    // A panicking worker must not brick the
                                    // job: without this the worker thread
                                    // dies mid-recv and `active_apply` stays
                                    // set until restart (§6.7 bounded
                                    // shutdown). Report the run as failed.
                                    let outcome = match std::panic::catch_unwind(
                                        std::panic::AssertUnwindSafe(run),
                                    ) {
                                        Ok(outcome) => outcome,
                                        Err(panic) => {
                                            Err(format!("replace worker panicked: {panic:?}"))
                                        }
                                    };
                                    match outcome {
                                        Ok((phase, totals)) => ReplaceOutcomeMessage::ApplyDone {
                                            request_id: job.request_id,
                                            job_id,
                                            phase,
                                            totals,
                                        },
                                        Err(message) => {
                                            let mut guard = state.lock_recovering();
                                            guard.phase = crate::replace::JobPhase::NeedsRecovery;
                                            guard.recompute();
                                            ReplaceOutcomeMessage::ApplyFailed {
                                                request_id: job.request_id,
                                                job_id,
                                                message,
                                            }
                                        }
                                    }
                                }
                            };
                            // Sending only fails when the Session is gone.
                            let _ = results.send(message);
                        }
                    })
                    .expect("replace worker thread creation failed");
            }
        }
        let recovered = Self {
            text_jobs: Some(text_job_sender),
            text_queue: Some(text_job_receiver),
            text_results: text_result_receiver,
            text_plan_nonce,
            text_plan_counter: AtomicU64::new(0),
            text_plans: Mutex::new(HashMap::new()),
            data_dir,
            replace_jobs: Some(replace_job_sender),
            replace_queue: Some(replace_job_receiver),
            replace_results: replace_result_receiver,
            finders: Mutex::new(HashMap::new()),
            finder_nonce: text_plan_nonce,
            finder_counter: AtomicU64::new(0),
            previews: Mutex::new(HashMap::new()),
            preview_nonce: text_plan_nonce,
            preview_counter: AtomicU64::new(0),
            pending_replace: Mutex::new(HashSet::new()),
            pending_text: Mutex::new(HashSet::new()),
            text_cancels: Mutex::new(HashMap::new()),
            leases: Arc::new(crate::source_leases::SourceLeaseRegistry::new()),
            replace_jobs_map: Mutex::new(HashMap::new()),
            active_apply: Mutex::new(None),
            driving_turn: Mutex::new(()),
            structure_worker: crate::properties::StructureWorker::new(),
            identity,
            actor,
            actor_events,
            actor_buffer_patches,
            open_jobs: Some(open_job_sender),
            open_results: open_result_receiver,
            open_flights: Mutex::new(HashMap::new()),
            session_events: Mutex::new(VecDeque::new()),
            last_edit: Mutex::new(HashMap::new()),
            autosave_attempted: Mutex::new(HashMap::new()),
            autosave_idle_interval: config.autosave_idle_interval,
            rename_strategy: config.rename_strategy,
            buffer_manager: manager,
            graph_stamp_version,
            buffer_watch,
            shared_snapshots: Mutex::new(HashMap::new()),
            autosave_failures_total: AtomicU64::new(0),
            autosave_requests: Mutex::new(HashSet::new()),
            autosave_jobs,
            autosave_results,
            autosave_worker,
            absent_on_open: Arc::new(Mutex::new(HashSet::new())),
            recovery_writer,
            recovery_worker,
            recovery_stop,
            request_counter: AtomicU64::new(0),
            panics_total: AtomicU64::new(0),
            poison_recoveries_total: AtomicU64::new(0),
            save_flights: Mutex::new(HashMap::new()),
            reconcile_flights: Mutex::new(HashMap::new()),
            rename_flights: Mutex::new(HashMap::new()),
            journal_memos: Mutex::new(HashMap::new()),
            completions: Mutex::new(VecDeque::new()),
            completions_cv: Condvar::new(),
            pulse,
            notice,
            recovery_notices: Mutex::new(VecDeque::new()),
            encoding_hints,
            link_plans,
            link_jobs: Some(link_job_sender),
            link_results: link_result_receiver,
            buffer_signal: Some(buffer_signal),
            buffer_stamp_version: AtomicU64::new(0),
            app_history_budget: AtomicU64::new(flavite_buffer::budget::APP_WIDE_MAX_HISTORY_BYTES),
            editor_operations: Mutex::new(crate::editor_receipts::ReceiptLedger::new()),
            editor_views: Mutex::new(HashMap::new()),
            editor_movements: Mutex::new(HashMap::new()),
        };
        // Recover durable replacement jobs from the private store
        // (RFC-0006 D-11). Runs once at Session construction; never
        // auto-continues untouched items.
        recovered.recover_replace_jobs();
        recovered
    }
}
