//! Bounded asynchronous note/backlink query service (RFC-0003 §10, W04).
//!
//! The workspace submits context queries with request tokens; bounded
//! workers execute saved-content reads and structural index queries off the
//! UI thread and publish typed results into slots. Slots are bounded, late
//! or superseded sequences never overwrite newer ones, and no SQLite,
//! index, or vault types cross this boundary.

use crate::queries::NoteCatalogEntry;
use flavite_vault::session::Session;
use flavite_vault::sync::MutexExt;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Live query slots the service admits (RFC §20: saturating 64 slots yields
/// typed `Busy`, never unbounded queueing).
pub const MAX_QUERY_SLOTS: usize = 64;

/// Upper bound on backlink rows per query (NFR-02 scale).
pub const MAX_BACKLINK_ROWS: usize = 200;

/// Independent request streams must never supersede another kind of action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QueryPurpose {
    Context,
    NoteRead,
    Occurrence,
    AttachmentOpen,
    Anchor,
    /// Saved-content search pages (W10).
    Search,
    /// Ticketed note-catalog acquisition (RFC-0004 W-D/D9).
    Catalog,
    Directory,
    ReplacementDiff(u64),
    /// Exact link-resolution verdicts for one immutable editor revision.
    LinkVerdicts,
}

/// Caller-correlated identity of one context query (§7.1). The service
/// stamps the session nonce; the host owns tab, incarnation, and binding
/// sequence so a rebind or replaced view can never be repainted by an
/// older query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RequestToken {
    /// Session-allocated nonce namespace.
    pub session_nonce: u128,
    pub purpose: QueryPurpose,
    /// Requesting context tool tab (raw opaque ID).
    pub context_tab: u128,
    /// Requesting view incarnation.
    pub incarnation: u64,
    /// Binding publication the query was issued for.
    pub binding_sequence: u64,
    /// Monotonic per-service request sequence.
    pub request_sequence: u64,
}

/// What to query. Vault-relative path components keep native identity
/// without leaking locator types across the facade boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryPayload {
    ReplacementDiff {
        preview_id: u128,
        item_id: u64,
    },
    Directory {
        path: PathBuf,
        cursor: Option<crate::DirectoryCursor>,
        limit: usize,
    },
    Anchor {
        buffer_id: u64,
        revision: u64,
        anchor: String,
    },
    AttachmentOpen {
        path: PathBuf,
    },
    /// Canonical rendered tree of the current source with bounded embeds.
    Read {
        path: Vec<String>,
        expected_buffer: Option<(u64, u64)>,
    },
    /// Inspect one exact current connection occurrence before a removal decision.
    Occurrence {
        epoch: u64,
        occurrence: crate::LinkOccurrence,
    },
    /// Saved source text of one note.
    Preview {
        /// Vault-relative path components.
        path: Vec<String>,
    },
    /// Inbound links of one note.
    Backlinks {
        /// Vault-relative path components.
        path: Vec<String>,
    },
    /// Saved-content full-text search (W10). Bounded to one page; a newer
    /// request sequence supersedes the result of an older one, which is the
    /// cancellation path for debounced keystrokes.
    Search {
        /// Raw query text, parsed by the canonical query parser.
        text: String,
        /// Page size (bounded by the service).
        limit: u64,
    },
    /// Start (or refresh) a materialized search session (RFC-0006 S06).
    /// Executed on a query worker; the result carries the sealed first page
    /// and continuation token.
    SearchStart {
        options: crate::search_sessions::SearchQueryOptions,
    },
    /// Fetch one session page by continuation token (idempotent replay).
    SearchPage {
        token: crate::search_sessions::PageToken,
    },
    /// Explicitly close one search session and drop its spool.
    SearchClose {
        session: crate::search_sessions::SearchSessionId,
    },
    /// Bounded note-catalog acquisition (RFC-0004 W-D): the whole
    /// `MAX_NOTE_CATALOG_LIMIT` read runs on a query worker, never on a
    /// host turn. A newer request sequence supersedes an older pending
    /// result, so refresh triggers coalesce to the newest ticket.
    Catalog {
        /// Catalog bound (the service clamps to `1..=MAX_NOTE_CATALOG_LIMIT`).
        limit: u64,
    },
    /// Resolve links from one exact shared-buffer revision on a query worker.
    LinkVerdicts {
        buffer_id: u64,
        revision: u64,
        source_path: PathBuf,
    },
}

/// Index provenance of a served snapshot. Cache IDs never migrate by
/// numeric equality across epochs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Provenance {
    /// Structural epoch.
    pub epoch: u64,
    /// Structural generation.
    pub generation: u64,
}

/// One inbound link row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacklinkRow {
    /// Vault-relative path of the linking note.
    pub source_path: String,
    /// Indexed title of the linking note.
    pub source_title: String,
    /// The line of the source containing a link occurrence, when the source
    /// could be read.
    pub excerpt: Option<String>,
    /// This source is a current unsaved replacement of its saved outgoing links.
    pub unsaved: bool,
    /// Number of current directed occurrences from this source.
    pub occurrences: usize,
}

/// One saved-search result row (W10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResultRow {
    /// Indexed note ID, valid within the served epoch.
    pub note_id: i64,
    /// Vault-relative portable path.
    pub path: String,
    /// Indexed title.
    pub title: String,
    /// Bounded saved-content excerpt around the first matched term.
    pub excerpt: String,
}

/// Typed outcome of one query slot.
#[derive(Debug, Clone, PartialEq)]
pub enum ContextQueryResult {
    ReplacementDiff(Result<crate::ReplacementDiff, String>),
    Directory(Result<crate::DirectoryPage, String>),
    Anchor {
        buffer_id: u64,
        revision: u64,
        byte: Option<usize>,
    },
    AttachmentOpen(Result<PathBuf, String>),
    Document(Arc<crate::ReadSnapshot>),
    /// A scanner-validated occurrence with normalized positions and exact bytes.
    Occurrence(OccurrenceDetail),
    /// Current open-buffer preview, clearly distinguished from saved text.
    BufferPreview {
        path: Vec<String>,
        text: String,
        buffer_id: u64,
        revision: u64,
        unsaved: bool,
    },
    /// A newer source/catalog projection is pending; stale results are not current.
    Updating,

    /// Saved source text (dirty buffer content is never shown here).
    Preview {
        /// Vault-relative path components.
        path: Vec<String>,
        /// Saved text.
        text: String,
        /// Index provenance.
        provenance: Provenance,
    },
    /// Inbound links with provenance.
    Backlinks {
        /// Vault-relative path components.
        path: Vec<String>,
        /// Linking notes; empty means genuinely no backlinks.
        links: Vec<BacklinkRow>,
        /// Index provenance.
        provenance: Provenance,
    },
    /// One saved-search page with bounded excerpts (W10). Results reflect
    /// saved content only; dirty buffer text is absent by design (D-08).
    Search {
        /// Matching notes, canonical path order.
        items: Vec<SearchResultRow>,
        /// Index provenance of the served page.
        provenance: Provenance,
        /// Whether a further page exists.
        has_more: bool,
        /// The parsed page size this result was served for.
        limit: u64,
    },
    /// One materialized search-session page (RFC-0006 S06): sealed rows,
    /// frozen snapshot provenance, exact total and continuation token.
    SearchStarted {
        page: Arc<crate::search_sessions::SearchPageMaterialized>,
        /// First page size actually served (echoes the requested bound).
        page_size: u64,
    },
    SearchPaged {
        page: Arc<crate::search_sessions::SearchPageMaterialized>,
        /// The ordinal this page begins at (host appends once by ordinal).
        ordinal: u64,
    },
    SearchClosed,
    /// A search-session operation failed with its typed session error
    /// (RFC-0006 S06): hosts render the typed kind instead of guessing from
    /// presentation text. Generic context failures stay on `Failed`.
    SearchFailed {
        error: crate::search_sessions::SearchSessionError,
    },

    /// A complete bounded note catalog with provenance (RFC-0004 W-D).
    /// `Arc`-shared so hosts swap snapshots wholesale; stale snapshots
    /// are dropped by provenance, never merged (D9/§4.7 UI trust).
    Catalog {
        candidates: Arc<[crate::CompletionCandidate]>,
        /// Entries in canonical path order.
        entries: Arc<[NoteCatalogEntry]>,
        /// Index provenance of the served snapshot.
        provenance: Provenance,
        /// Total indexed notes (may exceed `entries.len()`).
        total: u64,
        /// True when the 50k bound truncated the catalog.
        truncated: bool,
    },
    /// Canonical resolver verdicts for one editor source revision.
    LinkVerdicts {
        buffer_id: u64,
        revision: u64,
        provenance: Provenance,
        verdicts: Arc<[LinkVerdict]>,
    },
    /// The requested note does not exist in the saved vault.
    Missing,
    /// The query failed; the message is retryable presentation text.
    Failed {
        /// Bounded, redacted failure text.
        message: String,
    },
}

/// Resolver result used only for link decoration; insertion still validates
/// its own target identity and source guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkVerdictState {
    Resolved,
    Ambiguous,
    Unresolved,
    NotApplicable,
}

/// One canonical link verdict, keyed by the scanner's exact raw target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkVerdict {
    pub target_raw: String,
    pub target_key: String,
    pub state: LinkVerdictState,
}

/// Read-only chooser data, never a write capability. Commit still requires a
/// revisioned semantic plan, write authority, and current target validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OccurrenceDetail {
    pub occurrence: crate::LinkOccurrence,
    pub epoch: u64,
    pub start: usize,
    pub end: usize,
    pub exact_source: String,
    pub excerpt: String,
}

/// A completed query slot.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryOutcome {
    /// The token this outcome answers.
    pub token: RequestToken,
    /// The payload that was executed.
    pub payload: QueryPayload,
    /// The typed result.
    pub result: ContextQueryResult,
}

/// Why a submission was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuerySubmitError {
    /// Every slot is occupied; retry later (NFR-08: no silent loss).
    Busy,
}

struct Job {
    token: RequestToken,
    payload: QueryPayload,
}

/// Routes capture handshakes through the vault actor's generation-order
/// gate (D-07).
struct SessionCaptureProvider(Arc<Session>);

impl crate::search_sessions::SearchCaptureProvider for SessionCaptureProvider {
    fn begin(&self) -> Result<flavite_vault::search_capture::SearchCaptureHandshake, String> {
        self.0.begin_search_capture()
    }
}

/// The grants the in-process query service presents to the search-session
/// registry (§6.7: trusted in-process callers adapt through the host
/// handle). `submit()` carries no capability context — the service runs
/// inside the facade's host trust boundary whose built-in grants include
/// `ReadNotes`, so the host grant is presented explicitly rather than
/// threading a new parameter through every payload (that would ripple into
/// every host payload constructor for no enforcement gain).
const HOST_READ_GRANTS: &[crate::Capability] = &[crate::Capability::ReadNotes];

/// Requesting-view identity: independent streams never supersede each
/// other, so supersession is scoped to one `(tab, incarnation, purpose)`.
type ViewKey = (u128, u64, QueryPurpose);

fn view_key(token: &RequestToken) -> ViewKey {
    (token.context_tab, token.incarnation, token.purpose)
}

fn view_sequence(token: &RequestToken) -> (u64, u64) {
    (token.binding_sequence, token.request_sequence)
}

/// Completed slots plus the newest sequence already served per view.
/// Supersession must outlive [`QueryService::drain`]: a result that was
/// still executing when a newer one was served can never overwrite it, so
/// the high-water mark of served results is kept, not just the ready map.
#[derive(Default)]
struct QuerySlots {
    ready: BTreeMap<RequestToken, (QueryPayload, ContextQueryResult)>,
    served: BTreeMap<ViewKey, (u64, u64)>,
}

/// Bounded async query service owned by the facade.
pub struct QueryService {
    // Manual `Debug` below: worker handles and locks are not meaningful in
    // diagnostics and must not leak identities.
    jobs: crossbeam::channel::Sender<Job>,
    search_sessions: Arc<crate::search_sessions::SearchSessionService>,
    graph: Arc<arc_swap::ArcSwap<crate::GraphService>>,
    slots: Arc<Mutex<QuerySlots>>,
    in_flight: Arc<AtomicUsize>,
    read_resources: Arc<crate::reading::ReadResources>,
    session_nonce: u128,
    request_sequence: AtomicU64,
    _workers: Vec<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for QueryService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueryService")
            .field("in_flight", &self.in_flight())
            .field("session_nonce", &{
                // Nonce is identity, not secret content; keep it for tests.
                self.session_nonce
            })
            .finish_non_exhaustive()
    }
}

impl QueryService {
    pub(crate) fn new(
        session: Arc<Session>,
        session_nonce: u128,
        graph: Arc<crate::GraphService>,
    ) -> Self {
        let graph = Arc::new(arc_swap::ArcSwap::from(graph));
        let (jobs, receiver) = crossbeam::channel::bounded::<Job>(MAX_QUERY_SLOTS);
        let slots: Arc<Mutex<QuerySlots>> = Arc::new(Mutex::new(QuerySlots::default()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let read_resources = Arc::new(crate::reading::ReadResources::default());
        // One bounded search-session registry per Session (RFC-0006 S06);
        // capture goes through the vault actor's ordered handshake.
        let search_sessions = Arc::new(crate::search_sessions::SearchSessionService::new(
            crate::doctor::cache_db_path(session.root(), session.vault_uuid()),
            crate::doctor::cache_db_path(session.root(), session.vault_uuid())
                .parent()
                .map_or_else(
                    || std::env::temp_dir().join("flavite-search-sessions"),
                    |dir| dir.join("search-sessions"),
                ),
            Arc::new(SessionCaptureProvider(Arc::clone(&session))),
            Arc::new(crate::search_sessions::SystemClock),
        ));
        let mut workers = Vec::new();
        for worker_index in 0..2 {
            let read_resources = read_resources.clone();
            let receiver = receiver.clone();
            let session = Arc::clone(&session);
            let graph = Arc::clone(&graph);
            let slots = Arc::clone(&slots);
            let in_flight = Arc::clone(&in_flight);
            let search_sessions = Arc::clone(&search_sessions);
            workers.push(
                std::thread::Builder::new()
                    .name(format!("flavite-query-{worker_index}"))
                    .spawn(move || {
                        while let Ok(job) = receiver.recv() {
                            let result =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    execute(
                                        &session,
                                        &graph.load_full(),
                                        &job.payload,
                                        &read_resources,
                                        &search_sessions,
                                    )
                                }))
                                .unwrap_or(
                                    ContextQueryResult::Failed {
                                        message: "Context worker failed; retry the query".into(),
                                    },
                                );
                            publish(&slots, &in_flight, job, result);
                        }
                    })
                    .expect("query worker thread creation failed"),
            );
        }
        Self {
            jobs,
            search_sessions,
            graph,
            slots,
            in_flight,
            session_nonce,
            request_sequence: AtomicU64::new(0),
            read_resources,
            _workers: workers,
        }
    }

    /// The bounded materialized search-session registry (RFC-0006 S06).
    #[must_use]
    pub fn search_sessions(&self) -> &Arc<crate::search_sessions::SearchSessionService> {
        &self.search_sessions
    }

    /// Rebind the search snapshot database path (test hosts with injected
    /// index databases; production derives the vault cache path).
    pub fn set_search_db_path(&self, path: std::path::PathBuf) {
        self.search_sessions.set_db_path(path);
    }

    /// Conservative outstanding reading/attachment reservation, including
    /// worker results retained by hosts. No per-note labels are collected.
    #[must_use]
    pub fn read_memory_reserved_bytes(&self) -> usize {
        self.read_resources.reserved()
    }

    pub(crate) fn set_graph(&self, graph: Arc<crate::GraphService>) {
        self.graph.store(graph);
    }

    /// Submit a query for a context tool. The token is derived from the
    /// caller's tab/incarnation/binding identity plus a service-allocated
    /// session nonce and request sequence.
    ///
    /// # Errors
    /// Returns [`QuerySubmitError::Busy`] when every slot is occupied.
    pub fn submit(
        &self,
        context_tab: u128,
        incarnation: u64,
        binding_sequence: u64,
        payload: QueryPayload,
    ) -> Result<RequestToken, QuerySubmitError> {
        if self
            .in_flight
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_QUERY_SLOTS).then_some(count + 1)
            })
            .is_err()
        {
            return Err(QuerySubmitError::Busy);
        }
        let token = RequestToken {
            session_nonce: self.session_nonce,
            purpose: match &payload {
                QueryPayload::Anchor { .. } => QueryPurpose::Anchor,
                QueryPayload::AttachmentOpen { .. } => QueryPurpose::AttachmentOpen,
                QueryPayload::Read {
                    expected_buffer: Some(_),
                    ..
                } => QueryPurpose::NoteRead,
                QueryPayload::Occurrence { .. } => QueryPurpose::Occurrence,
                QueryPayload::Search { .. }
                | QueryPayload::SearchStart { .. }
                | QueryPayload::SearchPage { .. }
                | QueryPayload::SearchClose { .. } => QueryPurpose::Search,
                QueryPayload::Catalog { .. } => QueryPurpose::Catalog,
                QueryPayload::Directory { .. } => QueryPurpose::Directory,
                QueryPayload::ReplacementDiff { item_id, .. } => {
                    QueryPurpose::ReplacementDiff(*item_id)
                }
                QueryPayload::LinkVerdicts { .. } => QueryPurpose::LinkVerdicts,
                _ => QueryPurpose::Context,
            },
            context_tab,
            incarnation,
            binding_sequence,
            request_sequence: self.request_sequence.fetch_add(1, Ordering::AcqRel),
        };
        if self.jobs.try_send(Job { token, payload }).is_err() {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            return Err(QuerySubmitError::Busy);
        }
        Ok(token)
    }

    /// Drain every completed slot. Supersession outlives the drain: the
    /// served high-water mark is recorded here, so a late sequence `n` can
    /// never overwrite or coexist with a served `n+1` for the same view.
    pub fn drain(&self) -> Vec<QueryOutcome> {
        drain_slots(&self.slots, &self.in_flight)
    }

    /// Number of queries currently admitted but not yet served.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }
}

/// Take every completed slot, recording the newest served sequence per view.
fn drain_slots(slots: &Mutex<QuerySlots>, in_flight: &AtomicUsize) -> Vec<QueryOutcome> {
    let mut slots = slots.lock_recovering();
    let drained = std::mem::take(&mut slots.ready);
    in_flight.fetch_sub(drained.len(), Ordering::AcqRel);
    drained
        .into_iter()
        .map(|(token, (payload, result))| {
            let served = slots.served.entry(view_key(&token)).or_insert((0, 0));
            *served = (*served).max(view_sequence(&token));
            QueryOutcome {
                token,
                payload,
                result,
            }
        })
        .collect()
}

/// Publish a result, dropping older sequences for the same requesting view.
fn publish(
    slots: &Mutex<QuerySlots>,
    in_flight: &AtomicUsize,
    job: Job,
    result: ContextQueryResult,
) {
    let mut slots = slots.lock_recovering();
    let view = view_key(&job.token);
    let sequence = view_sequence(&job.token);
    // The newer result may already have been drained: the high-water mark,
    // not the ready map, is the authority on what the view has served.
    let served = slots
        .served
        .get(&view)
        .is_some_and(|served| *served >= sequence);
    // An undrained newer result supersedes this one in both directions:
    // out-of-order worker completion must not pair them in the ready map.
    let newer_ready = slots
        .ready
        .keys()
        .any(|token| view_key(token) == view && view_sequence(token) > sequence);
    if served || newer_ready {
        in_flight.fetch_sub(1, Ordering::AcqRel);
        return;
    }
    // Superseded results for the same view identity are discarded before
    // the newer one lands, so an older entry never outlives it in `ready`.
    let superseded: Vec<RequestToken> = slots
        .ready
        .keys()
        .filter(|token| view_key(token) == view && view_sequence(token) < sequence)
        .copied()
        .collect();
    for token in superseded {
        if slots.ready.remove(&token).is_some() {
            in_flight.fetch_sub(1, Ordering::AcqRel);
        }
    }
    slots.ready.insert(job.token, (job.payload, result));
}

/// Execute one query against the Session read surface.
fn execute(
    session: &Arc<Session>,
    graph: &Arc<crate::GraphService>,
    payload: &QueryPayload,
    read_resources: &Arc<crate::reading::ReadResources>,
    search_sessions: &Arc<crate::search_sessions::SearchSessionService>,
) -> ContextQueryResult {
    match payload {
        QueryPayload::ReplacementDiff {
            preview_id,
            item_id,
        } => {
            ContextQueryResult::ReplacementDiff(session.inspect_replacement(*preview_id, *item_id))
        }
        QueryPayload::Directory {
            path,
            cursor,
            limit,
        } => ContextQueryResult::Directory(crate::browser::list(
            session,
            path,
            cursor.as_ref(),
            *limit,
        )),
        QueryPayload::Anchor {
            buffer_id,
            revision,
            anchor,
        } => match session.shared_buffer_snapshot(
            (*buffer_id).into(),
            Some(flavite_buffer::Revision::new(*revision)),
        ) {
            Ok(snapshot) if anchor.len() <= 8192 => {
                // Query workers materialize on their own thread (RFC-0011
                // D-11); the snapshot itself is an O(1) root.
                let text = snapshot.text.materialize();
                match flavite_syntax::read::resolve_anchor(&text, anchor) {
                    Ok(byte) => ContextQueryResult::Anchor {
                        buffer_id: *buffer_id,
                        revision: *revision,
                        byte,
                    },
                    Err(message) => ContextQueryResult::Failed { message },
                }
            }
            _ => ContextQueryResult::Failed {
                message: "Anchor source changed; open link again".into(),
            },
        },
        QueryPayload::AttachmentOpen { path } => {
            ContextQueryResult::AttachmentOpen(session.validate_attachment_open(path))
        }
        QueryPayload::Occurrence { epoch, occurrence } => {
            inspect_occurrence(session, graph, *epoch, occurrence)
        }
        QueryPayload::Read {
            path,
            expected_buffer,
        } => {
            let relative: PathBuf = path.iter().collect();
            let before = session
                .resolver_catalog()
                .ok()
                .map(|catalog| (catalog.epoch, catalog.generation));
            if before.is_none() {
                return ContextQueryResult::Updating;
            }
            let result = crate::reading::load(session, &relative, *expected_buffer, read_resources);
            let after = session
                .resolver_catalog()
                .ok()
                .map(|catalog| (catalog.epoch, catalog.generation));
            match result {
                Ok(document) => ContextQueryResult::Document(document),
                Err(_) if before != after => ContextQueryResult::Updating,
                Err(message) => ContextQueryResult::Failed { message },
            }
        }
        QueryPayload::Preview { path } => execute_preview(session, path),
        QueryPayload::Backlinks { path } => execute_backlinks(session, graph, path),
        QueryPayload::Search { text, limit } => execute_search(search_sessions, text, *limit),
        QueryPayload::SearchStart { options } => {
            match search_sessions.start(options.clone(), HOST_READ_GRANTS) {
                Ok(page) => {
                    let page_size = u64::try_from(page.rows.len()).unwrap_or(0);
                    ContextQueryResult::SearchStarted {
                        page: Arc::new(page),
                        page_size,
                    }
                }
                Err(error) => ContextQueryResult::Failed {
                    message: error.to_string(),
                },
            }
        }
        QueryPayload::SearchPage { token } => {
            let ordinal = token.next_ordinal;
            match search_sessions.page(token, HOST_READ_GRANTS) {
                Ok(page) => ContextQueryResult::SearchPaged {
                    page: Arc::new(page),
                    ordinal,
                },
                Err(error) => ContextQueryResult::SearchFailed { error },
            }
        }
        QueryPayload::SearchClose { session } => {
            let _ = search_sessions.close(HOST_READ_GRANTS, *session);
            ContextQueryResult::SearchClosed
        }
        QueryPayload::Catalog { limit } => crate::catalog_service::execute_catalog(session, *limit),
        QueryPayload::LinkVerdicts {
            buffer_id,
            revision,
            source_path,
        } => execute_link_verdicts(session, *buffer_id, *revision, source_path),
    }
}

fn execute_link_verdicts(
    session: &Arc<Session>,
    buffer_id: u64,
    revision: u64,
    source_path: &std::path::Path,
) -> ContextQueryResult {
    let source = match session.shared_buffer_snapshot(
        buffer_id.into(),
        Some(flavite_buffer::Revision::new(revision)),
    ) {
        Ok(source) => source,
        Err(_) => return ContextQueryResult::Updating,
    };
    let Ok(parsed) = flavite_syntax::pulldown_glue::parse_normalized(&source.text.materialize())
    else {
        return ContextQueryResult::Failed {
            message: "Current note links are unavailable".into(),
        };
    };
    let catalog = match session.resolver_catalog() {
        Ok(catalog) => catalog,
        Err(_) => return ContextQueryResult::Updating,
    };
    let verdicts = parsed
        .links
        .into_iter()
        .map(|link| {
            let state = if link.is_embed {
                LinkVerdictState::NotApplicable
            } else {
                let resolution = catalog.resolve_at_path(
                    &flavite_syntax::text::fold_key(&link.target_raw),
                    &link.target_raw,
                    false,
                    Some(source_path),
                );
                if resolution.is_ambiguous {
                    LinkVerdictState::Ambiguous
                } else if resolution.is_unresolved {
                    LinkVerdictState::Unresolved
                } else {
                    LinkVerdictState::Resolved
                }
            };
            LinkVerdict {
                target_key: flavite_syntax::text::fold_key(&link.target_raw),
                target_raw: link.target_raw,
                state,
            }
        })
        .collect::<Vec<_>>();
    ContextQueryResult::LinkVerdicts {
        buffer_id,
        revision,
        provenance: Provenance {
            epoch: catalog.epoch,
            generation: catalog.generation,
        },
        verdicts: Arc::from(verdicts.into_boxed_slice()),
    }
}

/// Run one ticketed catalog acquisition (RFC-0004 W-D, D9). Blocking on the
/// query worker is by design — the bounded read leaves the host turn; Busy
/// and backpressure semantics are identical to Search. The provenance is
/// stamped with the snapshot so hosts can drop stale pages by version
/// (§4.7 UI trust boundary); no caller-chosen path is involved (§22 rule).
fn inspect_occurrence(
    session: &Arc<Session>,
    graph: &Arc<crate::GraphService>,
    epoch: u64,
    occurrence: &crate::LinkOccurrence,
) -> ContextQueryResult {
    let failure = || ContextQueryResult::Failed {
        message: "Connection changed; refresh the occurrence chooser".into(),
    };
    let Some(frame) = graph.frame() else {
        return failure();
    };
    if frame.projection().saved.epoch != epoch
        || frame.projection().buffer_stamp != session.graph_buffer_stamp()
        || !frame.projection().occurrences.contains(occurrence)
    {
        return failure();
    }
    let content = match &occurrence.source {
        crate::OccurrenceSource::Buffer {
            buffer_id,
            revision,
        } => session
            .shared_buffer_snapshot(
                (*buffer_id).into(),
                Some(flavite_buffer::Revision::new(*revision)),
            )
            .ok()
            .map(|s| {
                (
                    s.text.materialize().to_string(),
                    occurrence.start,
                    occurrence.end,
                )
            }),
        crate::OccurrenceSource::Saved { content_hash } => session
            .read_saved_note(&session.root().join(&occurrence.source_path))
            .ok()
            .flatten()
            .filter(|bytes| blake3::hash(bytes).as_bytes().as_slice() == content_hash)
            .and_then(|bytes| {
                let snapshot = flavite_syntax::text::TextSnapshot::new(&bytes).ok()?;
                let start = snapshot
                    .source_to_text(flavite_syntax::text::SourceByte(occurrence.start))?
                    .0;
                let end = snapshot
                    .source_to_text(flavite_syntax::text::SourceByte(occurrence.end))?
                    .0;
                Some((snapshot.text().to_owned(), start, end))
            }),
    };
    let Some((text, start, end)) = content else {
        return failure();
    };
    let Ok(parsed) = flavite_syntax::pulldown_glue::parse_normalized(&text) else {
        return failure();
    };
    if !parsed.links.iter().any(|link| {
        link.span.start.0 == start
            && link.span.end.0 == end
            && link.target_raw == occurrence.target_raw
    }) {
        return failure();
    }
    let Some(exact_source) = text.get(start..end) else {
        return failure();
    };
    if exact_source.len() > 8192 {
        return ContextQueryResult::Failed {
            message: "Connection syntax exceeds the 8 KiB edit limit; edit source".into(),
        };
    }
    ContextQueryResult::Occurrence(OccurrenceDetail {
        occurrence: occurrence.clone(),
        epoch,
        start,
        end,
        exact_source: exact_source.into(),
        excerpt: exact_excerpt(&text, start, end).unwrap_or_default(),
    })
}

fn root_path(session: &Arc<Session>, components: &[String]) -> PathBuf {
    let mut path = session.root().clone();
    for component in components {
        path.push(component);
    }
    path
}

fn provenance(session: &Arc<Session>) -> Result<(u64, u64), String> {
    let page = session.note_catalog(1, None)?;
    Ok((page.epoch, page.generation))
}

fn execute_preview(session: &Arc<Session>, path: &[String]) -> ContextQueryResult {
    let relative: PathBuf = path.iter().collect();
    if let Some((id, revision, ..)) = session
        .graph_buffer_stamp()
        .into_iter()
        .find(|(_, _, open, ..)| open.strip_prefix(session.root()).unwrap_or(open) == relative)
        && let Ok(snapshot) = session.shared_buffer_snapshot(id, Some(revision))
    {
        return ContextQueryResult::BufferPreview {
            path: path.to_vec(),
            text: snapshot.text.materialize().to_string(),
            buffer_id: id.as_u64(),
            revision: revision.as_u64(),
            unsaved: snapshot.state != flavite_buffer::state::BufferState::Clean,
        };
    }
    let full = root_path(session, path);
    let bytes = match session.read_saved_note(&full) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return ContextQueryResult::Missing,
        Err(message) => return ContextQueryResult::Failed { message },
    };
    let (epoch, generation) = match provenance(session) {
        Ok(values) => values,
        Err(message) => return ContextQueryResult::Failed { message },
    };
    ContextQueryResult::Preview {
        path: path.to_vec(),
        text: String::from_utf8_lossy(&bytes).into_owned(),
        provenance: Provenance { epoch, generation },
    }
}

/// Legacy saved-content search adapter (W10): one explicit snapshot start
/// plus a bounded first page, reporting `has_more`/total, with the session
/// closed after the slice (§6.1 legacy behavior: continuation is a resubmit
/// for this payload). Runs on the query worker pool, never under the
/// driving turn. Plain full-text mode is the legacy default: whitespace
/// means AND and punctuation is text (D-07) — the mode parser in
/// [`crate::search_sessions`] owns that grammar.
fn execute_search(
    search_sessions: &Arc<crate::search_sessions::SearchSessionService>,
    text: &str,
    limit: u64,
) -> ContextQueryResult {
    let page_size = limit.clamp(
        crate::search_sessions::MIN_PAGE_SIZE,
        crate::search_sessions::MAX_PAGE_SIZE,
    );
    let options = crate::search_sessions::SearchQueryOptions {
        mode: crate::search_sessions::SearchMode::FullText,
        text: text.to_owned(),
        page_size,
    };
    let page = match search_sessions.start(options, HOST_READ_GRANTS) {
        Ok(page) => page,
        Err(error) => {
            return ContextQueryResult::SearchFailed { error };
        }
    };
    let provenance = Provenance {
        epoch: page.epoch,
        generation: page.generation,
    };
    let total = page.total;
    let items = page
        .rows
        .iter()
        .map(|row| SearchResultRow {
            note_id: row.note_id,
            path: row.path.clone(),
            title: row.title.clone(),
            excerpt: row.excerpt.clone(),
        })
        .collect();
    let served = u64::try_from(page.rows.len()).unwrap_or(0);
    let session = page.session;
    // The legacy payload has no continuation token: close the session so
    // the bounded registry admits the next submission (§6.1 adapter).
    let _ = search_sessions.close(HOST_READ_GRANTS, session);
    ContextQueryResult::Search {
        items,
        provenance,
        has_more: served < total,
        limit: page_size,
    }
}

fn execute_backlinks(
    session: &Arc<Session>,
    graph: &Arc<crate::GraphService>,
    path: &[String],
) -> ContextQueryResult {
    let Some(frame) = graph.frame() else {
        return ContextQueryResult::Updating;
    };
    let projection = frame.projection();
    if projection.buffer_stamp != session.graph_buffer_stamp() {
        return ContextQueryResult::Updating;
    }
    if projection
        .overlays
        .values()
        .any(|overlay| matches!(overlay, crate::OverlayState::Failed { .. }))
    {
        return ContextQueryResult::Failed {
            message: "Current backlinks unavailable: fix the source parse error".into(),
        };
    }
    let relative: PathBuf = path.iter().collect();
    let Some(target) = projection
        .effective
        .nodes
        .iter()
        .find(|n| n.native_path == relative)
    else {
        return ContextQueryResult::Missing;
    };
    let mut by_source: BTreeMap<flavite_graph::NodeId, Vec<&crate::LinkOccurrence>> =
        BTreeMap::new();
    for occurrence in projection
        .occurrences
        .iter()
        .filter(|o| o.edge.to == target.id)
    {
        by_source
            .entry(occurrence.edge.from)
            .or_default()
            .push(occurrence);
    }
    let mut links = Vec::new();
    for (source, occurrences) in by_source.into_iter().take(MAX_BACKLINK_ROWS) {
        let Some(record) = projection.effective.nodes.iter().find(|r| r.id == source) else {
            continue;
        };
        let occurrence = occurrences[0];
        let unsaved = matches!(occurrence.source, crate::OccurrenceSource::Buffer { .. });
        let excerpt = match &occurrence.source {
            crate::OccurrenceSource::Buffer {
                buffer_id,
                revision,
            } => session
                .shared_buffer_snapshot(
                    (*buffer_id).into(),
                    Some(flavite_buffer::Revision::new(*revision)),
                )
                .ok()
                .and_then(|s| {
                    exact_excerpt(&s.text.materialize(), occurrence.start, occurrence.end)
                }),
            crate::OccurrenceSource::Saved { content_hash } => session
                .read_saved_note(&session.root().join(&occurrence.source_path))
                .ok()
                .flatten()
                .filter(|bytes| blake3::hash(bytes).as_bytes().as_slice() == content_hash)
                .and_then(|bytes| {
                    let snapshot = flavite_syntax::text::TextSnapshot::new(&bytes).ok()?;
                    let start = snapshot
                        .source_to_text(flavite_syntax::text::SourceByte(occurrence.start))?
                        .0;
                    let end = snapshot
                        .source_to_text(flavite_syntax::text::SourceByte(occurrence.end))?
                        .0;
                    exact_excerpt(snapshot.text(), start, end)
                }),
        };
        links.push(BacklinkRow {
            source_path: record.path.clone(),
            source_title: record.title.clone(),
            excerpt,
            unsaved,
            occurrences: occurrences.len(),
        });
    }
    ContextQueryResult::Backlinks {
        path: path.to_vec(),
        links,
        provenance: Provenance {
            epoch: projection.saved.epoch,
            generation: projection.saved.generation,
        },
    }
}

fn exact_excerpt(text: &str, start: usize, end: usize) -> Option<String> {
    text.get(start..end)?;
    let line_start = text[..start].rfind('\n').map_or(0, |index| index + 1);
    let line_end = text[end..]
        .find('\n')
        .map_or(text.len(), |index| end + index);
    Some(text[line_start..line_end].trim_end().to_owned())
}

/// The first line of `text` containing a link occurrence whose target
/// mentions `stem`, found through the pulldown bridge's parsed link spans
/// (the same converter the segment cache uses — never a second, weaker
/// parser). Excerpts are presentation-only; identity is the path.
#[cfg(test)]
fn link_excerpt(text: &str, stem: &str) -> Option<String> {
    let parsed = flavite_syntax::pulldown_glue::parse_normalized(text).ok()?;
    let link = parsed.links.iter().find(|link| {
        link.target_raw.contains(stem)
            || link
                .alias
                .as_deref()
                .is_some_and(|alias| alias.contains(stem))
    })?;
    let line_start = text[..link.span.start.0]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let line_end = text[link.span.end.0..]
        .find('\n')
        .map_or(text.len(), |index| link.span.end.0 + index);
    Some(text[line_start..line_end].trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(sequence: u64) -> RequestToken {
        RequestToken {
            session_nonce: 7,
            purpose: QueryPurpose::Catalog,
            context_tab: crate::queries::CATALOG_CONTEXT_TAB,
            incarnation: 1,
            binding_sequence: sequence,
            request_sequence: sequence,
        }
    }

    fn job(sequence: u64) -> Job {
        Job {
            token: token(sequence),
            payload: QueryPayload::Catalog { limit: 1 },
        }
    }

    fn served_sequences() -> Vec<u64> {
        let slots = Mutex::new(QuerySlots::default());
        let in_flight = AtomicUsize::new(0);
        // The newer result is served first…
        in_flight.fetch_add(1, Ordering::AcqRel);
        publish(&slots, &in_flight, job(2), ContextQueryResult::Updating);
        let served = drain_slots(&slots, &in_flight);
        // …then the older one finishes late.
        in_flight.fetch_add(1, Ordering::AcqRel);
        publish(&slots, &in_flight, job(1), ContextQueryResult::Updating);
        let late = drain_slots(&slots, &in_flight);
        assert_eq!(in_flight.load(Ordering::Acquire), 0);
        served
            .into_iter()
            .chain(late)
            .map(|outcome| outcome.token.request_sequence)
            .collect()
    }

    #[test]
    fn a_late_result_older_than_a_served_one_never_lands() {
        // Regression: supersession used to be checked only against the ready
        // map, so a result still executing when a newer one was drained could
        // be published afterwards and regress the view (catalog_tickets.rs
        // quarantined "a stale page must never land after the newest").
        assert_eq!(served_sequences(), [2]);
    }

    #[test]
    fn an_older_result_in_ready_is_superseded_before_the_drain() {
        // Workers complete out of order: the older result may be published
        // either before or after the newer one, but never outlives it.
        for order in [[1, 2], [2, 1]] {
            let slots = Mutex::new(QuerySlots::default());
            let in_flight = AtomicUsize::new(0);
            for sequence in order {
                in_flight.fetch_add(1, Ordering::AcqRel);
                publish(
                    &slots,
                    &in_flight,
                    job(sequence),
                    ContextQueryResult::Updating,
                );
            }
            let served = drain_slots(&slots, &in_flight);
            assert_eq!(served.len(), 1, "order {order:?}");
            assert_eq!(served[0].token.request_sequence, 2, "order {order:?}");
            assert_eq!(in_flight.load(Ordering::Acquire), 0, "order {order:?}");
        }
    }

    #[test]
    fn supersession_is_scoped_to_the_requesting_view() {
        let slots = Mutex::new(QuerySlots::default());
        let in_flight = AtomicUsize::new(0);
        in_flight.fetch_add(1, Ordering::AcqRel);
        publish(&slots, &in_flight, job(2), ContextQueryResult::Updating);
        let _ = drain_slots(&slots, &in_flight);
        // Another purpose on the same tab is an independent stream.
        let mut other = job(1);
        other.token.purpose = QueryPurpose::LinkVerdicts;
        in_flight.fetch_add(1, Ordering::AcqRel);
        publish(&slots, &in_flight, other, ContextQueryResult::Updating);
        assert_eq!(drain_slots(&slots, &in_flight).len(), 1);
    }

    #[test]
    fn link_excerpt_finds_the_first_mentioning_link_line() {
        let text =
            "intro\nsee [[Other]] first\nthen [[Alpha target]] and [[Alpha target|alias]]\ntail";
        assert_eq!(
            link_excerpt(text, "Alpha target"),
            Some("then [[Alpha target]] and [[Alpha target|alias]]".to_owned())
        );
        assert_eq!(link_excerpt(text, "Missing"), None);
    }
}
