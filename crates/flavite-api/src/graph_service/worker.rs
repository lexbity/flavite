use super::layout_state::{LayoutState, set_status};
use super::*;

/// The service thread body: bridge + publisher + layout worker.
///
/// A panic here becomes a typed [`GraphServiceStatus::Failed`] and the
/// thread stops; the last good frame remains readable (§4.2).
pub(super) fn run_service(
    db_path: &Path,
    shared: &Arc<Shared>,
    hint_rx: &Receiver<Directive>,
    stop_rx: &Receiver<()>,
    stop: &AtomicBool,
    session: Option<&Arc<Session>>,
) {
    let mut restarts = std::collections::VecDeque::new();
    while !stop.load(Ordering::Acquire) {
        if !run_service_attempt(db_path, shared, hint_rx, stop_rx, stop, session) {
            break;
        }
        let now = std::time::Instant::now();
        restarts.retain(|at| now.duration_since(*at) < Duration::from_secs(60));
        if restarts.len() >= 3 {
            set_status(
                shared,
                GraphServiceStatus::Failed {
                    error: "Graph worker repeatedly failed; choose Retry service".into(),
                },
            );
            loop {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                if shared.retry_layout.swap(false, Ordering::AcqRel) {
                    restarts.clear();
                    break;
                }
                crossbeam::select! {
                    recv(hint_rx) -> _ => {}
                    recv(stop_rx) -> _ => return,
                    default(GRAPH_SWEEP_INTERVAL) => {}
                }
            }
        }
        restarts.push_back(std::time::Instant::now());
        shared
            .counters
            .worker_restarts
            .fetch_add(1, Ordering::Relaxed);
    }
}

/// The long-lived graph read connection (RFC-0005 §4.5/FR-6): opened once
/// per service attempt, kept across pumps, and revalidated on every pump
/// (skipped wakes touch no database at all — FR-3) against the index meta
/// `vault_uuid` **and** the file's identity on disk. A DB recreate swaps
/// the inode — a handle on the old fd keeps reading the ghost database
/// silently and would match its own stale uuid forever — so revalidation
/// compares both. Any mismatch or read error drops and reopens; the fresh
/// handle then rides the existing epoch/reset path (`Synchronize::Reset` /
/// `Synchronize::Delta{reset}`) into a correct view.
pub(super) struct MaybeConnection {
    conn: Option<Connection>,
    vault_uuid: Option<String>,
    file_identity: u64,
    /// A successful open after the first one is a reopen (FR-6 telemetry).
    ever_connected: bool,
}

impl MaybeConnection {
    pub(super) fn new() -> Self {
        Self {
            conn: None,
            vault_uuid: None,
            file_identity: 0,
            ever_connected: false,
        }
    }

    /// Open the read-only handle and capture the vault identity (content
    /// uuid + on-disk file identity). On failure no handle is retained.
    fn open(&mut self, db_path: &Path, counters: &Counters) -> Result<(), String> {
        if !db_path.exists() {
            return Err("Index not available yet".to_owned());
        }
        let connection = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|_| "Graph index unavailable")?;
        connection
            .busy_timeout(Duration::from_millis(50))
            .map_err(|_| "Graph index unavailable")?;
        let uuid = read_vault_uuid(&connection)?;
        let identity = db_file_identity(db_path)?;
        if self.ever_connected {
            counters.connection_reopens.fetch_add(1, Ordering::Relaxed);
            tracing::info!(
                target: "flavite_api::graph_service",
                "graph read connection reopened (vault identity changed)"
            );
        }
        self.ever_connected = true;
        self.conn = Some(connection);
        self.vault_uuid = uuid;
        self.file_identity = identity;
        Ok(())
    }

    /// Revalidate and borrow the long-lived connection. Reads the live
    /// `vault_uuid` and the on-disk file identity on every pump; a mismatch
    /// (or any read error — e.g. the file was swapped mid-read) drops the
    /// handle and reopens once.
    fn ensure(&mut self, db_path: &Path, counters: &Counters) -> Result<&mut Connection, String> {
        if self.conn.is_none() {
            self.open(db_path, counters)?;
            return self
                .conn
                .as_mut()
                .ok_or_else(|| "Graph index unavailable".to_owned());
        }
        let stale = match (
            db_file_identity(db_path),
            read_vault_uuid(self.conn.as_ref().expect("conn present")),
        ) {
            (Ok(identity), Ok(uuid)) => identity != self.file_identity || uuid != self.vault_uuid,
            (Err(error), _) | (_, Err(error)) => {
                tracing::warn!(
                    target: "flavite_api::graph_service",
                    %error,
                    "graph index revalidation failed; reopening"
                );
                true
            }
        };
        if stale {
            self.conn = None;
            self.open(db_path, counters)?;
        }
        Ok(self.conn.as_mut().expect("opened connection"))
    }
}

pub(super) fn read_vault_uuid(conn: &Connection) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT value FROM meta WHERE key=?1",
        ["vault_uuid"],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| format!("cannot read graph index identity: {error}"))
}

/// The database file's identity on disk (inode on unix; a constant 0 —
/// i.e. uuid-only revalidation — elsewhere). Errors when the file is gone:
/// a vanished database is exactly the stale-handle case FR-6 names.
pub(super) fn db_file_identity(db_path: &Path) -> Result<u64, String> {
    let metadata =
        std::fs::metadata(db_path).map_err(|error| format!("cannot stat graph index: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(metadata.ino())
    }
    #[cfg(not(unix))]
    {
        drop(metadata);
        Ok(0)
    }
}

/// Trailing-edge debounce policy for buffer wakes (RFC-0005 §4.4, S6).
///
/// Policy: the first stamp-change wake schedules a rebuild at
/// `last_change + window`; further wakes inside the window move the
/// deadline (trailing edge — never a leading-edge fire); the deadline fire
/// rebuilds once over the accumulated stamp. Index-delta pumps are never
/// debounced: any pump reads the current buffer stamp itself, so an index
/// wake, a sweep, or a host kick subsumes the pending window (`cancel`).
/// Continuous keystrokes can starve the fire by construction (each wake
/// moves the deadline past the next keystroke) — the 5 s sweep bounds the
/// staleness, which is exactly the §4.4 accepted tradeoff.
///
/// A pure state machine over an injected `now` so the timing policy is
/// unit-tested on a simulated timeline (no wall-clock sleeps), while the
/// service loop drives it with `Instant::now()` at wake frequency.
#[derive(Debug)]
pub(super) struct BufferDebounce {
    window: Duration,
    deadline: Option<std::time::Instant>,
}

impl BufferDebounce {
    pub(super) const fn new(window: Duration) -> Self {
        Self {
            window,
            deadline: None,
        }
    }

    /// A stamp-relevant wake arrived at `now`: schedule (move) the rebuild.
    pub(super) fn note(&mut self, now: std::time::Instant) {
        self.deadline = Some(now + self.window);
    }

    /// Whether a rebuild is scheduled but not yet consumed.
    pub(super) const fn pending(&self) -> bool {
        self.deadline.is_some()
    }

    /// Whether the scheduled rebuild's deadline has arrived.
    pub(super) fn due_at(&self, now: std::time::Instant) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }

    /// Any pump consumes the pending window: the rebuild it performs reads
    /// the fresh stamp, so the scheduled fire would rebuild identical state.
    pub(super) fn cancel(&mut self) {
        self.deadline = None;
    }

    /// The next interesting instant for the select timeout: the sooner of
    /// the sweep deadline and the pending debounce deadline.
    pub(super) fn timeout_at(
        &self,
        now: std::time::Instant,
        sweep_at: std::time::Instant,
    ) -> Duration {
        let sweep = sweep_at.saturating_duration_since(now);
        match self.deadline {
            Some(deadline) => deadline.saturating_duration_since(now).min(sweep),
            None => sweep,
        }
    }
}

pub(super) fn run_service_attempt(
    db_path: &Path,
    shared: &Arc<Shared>,
    hint_rx: &Receiver<Directive>,
    stop_rx: &Receiver<()>,
    stop: &AtomicBool,
    session: Option<&Arc<Session>>,
) -> bool {
    let guarded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut publisher = GraphPublisher::new();
        let mut layout = LayoutState::default();
        let mut last_signature = None;
        let mut connection = MaybeConnection::new();
        // RFC-0005 S5/S6 wake sources (§5.2): the generation watch, the
        // buffer stamp watch, the control channel, and stop. Absent a
        // source (watch-less index, session-less service) the arm waits on
        // a never-filled stub, so the select shape is identical in every
        // wiring. The buffer arm is real since S6: every stamp-relevant
        // buffer transition fires it through the manager's choke points.
        let (_index_stub_tx, index_stub_rx) = bounded::<IndexVersion>(1);
        let mut index_rx = shared
            .index_watch
            .as_ref()
            .map(|watch| watch.receiver().clone())
            .unwrap_or_else(|| index_stub_rx.clone());
        let (_buffer_stub_tx, buffer_stub_rx) = bounded::<()>(1);
        let mut buffer_rx = session
            .map(|session| session.graph_buffer_watch())
            .map(|watch| watch.receiver())
            .unwrap_or_else(|| buffer_stub_rx.clone());
        let mut debounce = BufferDebounce::new(GRAPH_BUFFER_DEBOUNCE);
        // Sweep cadence (RFC-0005 §4.1/§5.2): recovery/external-writer
        // leg, never the mechanism. The first deadline is immediate so a
        // cold service bootstraps without waiting for an event (the old
        // t=0 poll).
        let mut next_sweep_at = std::time::Instant::now();
        // FR-3 stamp leg: the session-side stamp version observed at the
        // start of the last pump (no session ⇒ trivially unchanged).
        let mut observed_stamp_version = session.map_or(0, |session| session.graph_stamp_version());
        while !stop.load(Ordering::Acquire) {
            let timeout = debounce.timeout_at(std::time::Instant::now(), next_sweep_at);
            let mut index_wake = false;
            let mut buffer_wake = false;
            let mut directive: Option<Directive> = None;
            let mut stopped = false;
            crossbeam::select! {
                recv(index_rx) -> message => {
                    match message {
                        Ok(_version) => { index_wake = true; }
                        // Every sender is gone (the host dropped the index):
                        // the arm would fire every pass — retire it onto the
                        // stub. The sweep is the recovery spine (§4.1 leg 2).
                        Err(_) => { index_rx = index_stub_rx.clone(); }
                    }
                }
                // RFC-0005 §5.2 (S6): buffer stamp wake — fires the
                // trailing-edge debounce below, never pumps directly.
                recv(buffer_rx) -> message => {
                    match message {
                        Ok(()) => { buffer_wake = true; }
                        // The watch is gone (a spy took it / session
                        // dropped): retire the arm like the index one —
                        // the sweep bounds the staleness (§4.4).
                        Err(_) => { buffer_rx = buffer_stub_rx.clone(); }
                    }
                }
                recv(hint_rx) -> message => {
                    match message {
                        Ok(message) => { directive = Some(message); }
                        // The GraphService handle is gone — the old
                        // `Disconnected => break` contract.
                        Err(_) => { stopped = true; }
                    }
                }
                recv(stop_rx) -> _ => { stopped = true; }
                default(timeout) => {}
            }
            // Drain anything that arrived while selecting: latest-wins
            // coalescing leaves at most one meaningful wake per pass.
            while index_rx.try_recv().is_ok() {
                index_wake = true;
            }
            while buffer_rx.try_recv().is_ok() {
                buffer_wake = true;
            }
            while let Ok(message) = hint_rx.try_recv() {
                directive = Some(message);
            }
            match directive {
                #[cfg(test)]
                Some(Directive::Panic) => panic!("injected graph worker failure"),
                // A `Relayout` directive is a wake only. The layout
                // reinstall effect rides on the `retry_layout` flag, which
                // `GraphService::relayout` sets before it sends — so plain
                // host kicks (scope changes, tests) never reseed the layout.
                _ => {}
            }
            if stopped || stop.load(Ordering::Acquire) {
                break;
            }
            let now = std::time::Instant::now();
            let sweep_due = now >= next_sweep_at;
            if sweep_due {
                next_sweep_at = now + GRAPH_SWEEP_INTERVAL;
                shared.counters.sweeps.fetch_add(1, Ordering::Relaxed);
            }
            let relayout_requested = shared.retry_layout.swap(false, Ordering::AcqRel);
            if relayout_requested {
                layout.relayout(shared);
                last_signature = None;
            }
            // Trailing-edge debounce (§4.4, S6): a pure buffer wake never
            // pumps — it schedules (moves) the rebuild to `now + window`
            // and the loop waits on the sooner of the debounce and sweep
            // deadlines. Co-arrival with an index wake or any other forced
            // reason falls through: the pump below reads the fresh stamp
            // and consumes the window ("index wakes pump immediately and
            // clear a pending debounce" — the rebuild covers it).
            let debounce_due = debounce.due_at(now);
            let other_forced =
                sweep_due || directive.is_some() || relayout_requested || debounce_due;
            if buffer_wake && !index_wake && !other_forced {
                debounce.note(now);
                continue;
            }
            // FR-3: skip a pure index wake when the latest advertised
            // watermark equals the mirror-cursor shadow (no lock), the
            // mirror is healthy, no rebuild is already scheduled over a
            // newer stamp, and no buffer transition moved the stamp since
            // the last pump — no DB open, no DB read, no mirror lock.
            // Every other wake reason forces the pump, and the sweep always
            // verifies against the database (FR-5), never the channel.
            if index_wake && !other_forced {
                let skip = shared.mirror_ready.load(Ordering::Acquire)
                    && shared
                        .index_watch
                        .as_ref()
                        .is_some_and(|watch| shared.cursor_matches(watch.watermark()))
                    && !debounce.pending()
                    && session.is_none_or(|session| {
                        session.graph_stamp_version() == observed_stamp_version
                    });
                if skip {
                    shared
                        .counters
                        .watermark_skips
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            if index_wake {
                shared.counters.wakes.fetch_add(1, Ordering::Relaxed);
            } else if !other_forced {
                // Nothing actionable this pass (a drained wake vanished):
                // loop around without touching anything.
                continue;
            }
            if debounce_due {
                // The trailing-edge fire consumes the keystroke window: one
                // rebuild over the accumulated stamp (§5.2 counter, AC-3).
                shared
                    .counters
                    .debounced_rebuilds
                    .fetch_add(1, Ordering::Relaxed);
            }
            // Any pump subsumes the pending window — this deadline fire,
            // an index wake, a sweep, or a host kick all rebuild with the
            // stamp read just below.
            debounce.cancel();
            // The stamp leg pairs with this capture: whatever the pump
            // builds reflects the buffers as of this read (a transition
            // mid-pump only makes the NEXT skip conservative, never wrong).
            let stamp_at_pump_start = session.map_or(0, |session| session.graph_stamp_version());
            let scopes = shared.scopes.lock_recovering().clone();
            let read = (|| -> Result<Option<(Arc<GraphProjection>, bool)>, String> {
                if !db_path.exists() {
                    return Err("Index not available yet".to_owned());
                }
                let conn = connection.ensure(db_path, &shared.counters)?;
                let previous = shared.frame.load_full();
                // RFC-0004 S6: advance the mirror by the change feed, run
                // the §6.5.4 drift guard when due. RFC-0005 F1 (FR-8): the
                // complete saved state leaves the mutex as an
                // `Arc<SavedGraph>` snapshot handoff — the critical
                // section below is exactly synchronize → poison → parity →
                // view_arc, and `build`'s overlay assembly runs after the
                // guard is dropped. A concurrent doctor `check_mirror_parity`
                // therefore waits at most one synchronize/parity cycle,
                // never an overlay pass (NFR-7). `force_reset` says the
                // publisher must rebuild the model (§6.5.2).
                let (snapshot, force_reset) = {
                    let mut mirror = shared.mirror.lock_recovering();
                    let mut force_reset = false;
                    match mirror.synchronize(conn)? {
                        Synchronize::UpToDate => {}
                        Synchronize::Delta { reset, .. } => {
                            force_reset = reset;
                        }
                        Synchronize::Reset { reason } => {
                            tracing::info!(
                                target: "flavite_api::graph_service",
                                ?reason,
                                "graph mirror rebuilding from a full consistent read"
                            );
                            mirror.force_reset(conn)?;
                            force_reset = true;
                        }
                    }
                    // Poisoned delta machinery — a failed splice or a
                    // contract-violating row: never publish suspect output;
                    // rebuild from the full truth and reset the model in
                    // this same pump (§4.7).
                    if mirror.is_poisoned() {
                        mirror.force_reset(conn)?;
                        force_reset = true;
                    } else if mirror.parity_due(std::time::Instant::now()) {
                        // Parity guard (D8, §6.5.4): counter-driven, inside
                        // this loop — no dedicated thread. A mismatch
                        // rebuilds the view before the projection is built,
                        // so the drifted state never reaches a published
                        // frame.
                        let parity = mirror.parity_check(conn)?;
                        if !parity.matched() {
                            tracing::warn!(
                                target: "flavite_api::graph_service",
                                epoch = parity.version.epoch,
                                generation = parity.version.generation,
                                findings = ?parity.findings,
                                "graph mirror drifted from the full consistent read; rebuilding"
                            );
                            mirror.force_reset(conn)?;
                            force_reset = true;
                        }
                    }
                    // Counters publish last within the section: the set
                    // handed to `GraphServiceMetrics` includes this pump's
                    // snapshot build, so a settled service satisfies the
                    // handoff invariant (snapshots == deltas + resets) at
                    // any later read (§4.6/§5.2 accounting).
                    let snapshot = mirror.view_arc().ok_or("graph mirror holds no view")?;
                    shared.counters.publish_mirror(mirror.stats());
                    // FR-3 shadow: published last in the section, by the
                    // mutex holder — the wake loop's next skip decision
                    // reads exactly this cursor without touching the mutex.
                    shared.publish_mirror_cursor(&mirror);
                    (snapshot, force_reset)
                };
                crate::graph_projection::build(
                    conn,
                    &snapshot,
                    session,
                    &scopes,
                    previous.as_ref().map(|frame| frame.projection.as_ref()),
                )
                .map(|projection| projection.map(|projection| (Arc::new(projection), force_reset)))
            })();
            observed_stamp_version = stamp_at_pump_start;
            match read {
                Ok(None) => {
                    if let Some(frame) = shared.frame.load_full()
                        && layout.drive(frame.publication(), shared)
                        && let Some(positions) = &layout.positions
                        && !Arc::ptr_eq(positions, &frame.positions)
                    {
                        shared.frame.store(Some(Arc::new(GraphFrame {
                            publication: frame.publication.clone(),
                            projection: frame.projection.clone(),
                            positions: positions.clone(),
                        })));
                    }
                    set_status(shared, GraphServiceStatus::Live);
                }
                Ok(Some((projection, force_reset))) => {
                    if force_reset {
                        // A rebuild of the saved view at an already
                        // published version (floor overrun, parity repair)
                        // must re-publish: drop the dedup so the corrected
                        // frame replaces the drifted one (§6.5.4).
                        last_signature = None;
                    }
                    let signature = (
                        projection.effective.epoch,
                        projection.effective.generation,
                        projection.digest,
                        scopes,
                    );
                    if last_signature.as_ref() == Some(&signature) {
                        continue;
                    }
                    let reset = force_reset
                        || !publisher.initialized()
                        || publisher.epoch() != projection.effective.epoch;
                    let publication =
                        publisher.apply_current(&projection.effective, reset, projection.digest);
                    shared
                        .counters
                        .resets
                        .store(publisher.resets_total, Ordering::Relaxed);
                    shared
                        .counters
                        .stale_dropped
                        .store(publisher.stale_dropped_total, Ordering::Relaxed);
                    if layout.drive(publication.as_ref(), shared)
                        && let Some(buffer) = layout.positions.clone()
                    {
                        shared.frame.store(Some(Arc::new(GraphFrame {
                            publication,
                            positions: buffer,
                            projection,
                        })));
                        shared.counters.batches.fetch_add(1, Ordering::Relaxed);
                        set_status(shared, GraphServiceStatus::Live);
                        last_signature = Some(signature);
                    }
                }
                Err(error) => {
                    shared
                        .counters
                        .bridge_errors
                        .fetch_add(1, Ordering::Relaxed);
                    // A failed pump may have left the mirror poisoned with
                    // the cursor unmoved: keep the FR-3 skip conservative
                    // until a successful pump re-publishes the shadow.
                    shared.mirror_ready.store(false, Ordering::Release);
                    set_status(
                        shared,
                        if shared.frame.load().is_none() {
                            GraphServiceStatus::Indexing { reason: error }
                        } else {
                            GraphServiceStatus::Failed { error }
                        },
                    );
                }
            }
        }
        layout.shutdown();
    }));
    if guarded.is_err() {
        set_status(
            shared,
            GraphServiceStatus::Failed {
                error: "graph feed worker panicked; retry layout from the graph view".into(),
            },
        );
        shared
            .counters
            .bridge_errors
            .fetch_add(1, Ordering::Relaxed);
    }
    guarded.is_err()
}
