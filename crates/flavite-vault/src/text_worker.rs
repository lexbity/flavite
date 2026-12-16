//! Isolated regex-matching helper process pool (RFC-0006 §6.2/D-14, S03).
//!
//! Regex evaluation runs in the `flavite-text-search-worker` sibling —
//! located next to THIS executable, never PATH, never an environment
//! override — with a 5 s CPU-operation wall deadline and isolated-spawn
//! kill (Unix process group; Windows Job Object with a 128 MiB process
//! memory limit, assigned before resume — spec Slice 5/D-7). The parent
//! owns time enforcement; the helper self-limits its address space on
//! Unix and fails closed unless job-contained on Windows. A failed,
//! timed-out, or protocol-violating helper
//! instance can never be reused: every operation spawns a fresh process
//! under a bounded permit, so a poisoned instance structurally cannot
//! re-enter the pool. Literal source operations never touch the helper
//! and stay available when it is missing (typed `RegexUnavailable`).
//!
//! The request flow is strictly ordered: spawn → `Handshake` → verified
//! `HandshakeReply` → `Begin` → (`Template` for replace) → source chunks →
//! `EndOfSource` → streamed pages → terminal `Done`/`Failed`. A helper that
//! skips the handshake cannot receive work, and a foreign engine identity
//! is refused before any frame ships (D-14). A separate reader thread
//! drains replies for the whole operation, so a helper that fails early
//! can never deadlock a parent that is still streaming input.
//!
//! Revision checks and `EditOp` construction live in `text_edit.rs`/the
//! Session: the helper returns match/expansion data, never an
//! authoritative prepared buffer candidate.

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Child;
use std::process::{Command, Stdio};

/// Windows Job Object spawn (the crate's only `unsafe_code`, spec Slice 5).
#[cfg(windows)]
#[allow(unsafe_code)]
mod job;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use flavite_text_search::matcher::MatchMode;
use flavite_text_search::protocol::{
    self, FRAME_MAX_BYTES, FailureCode, FrameError, FromHelper, MAX_SCOPE_SPANS, RequestKind,
    SOURCE_MAX_BYTES, SPANS_PER_FRAME, ToHelper, WireMatch, encode, read_reply, write_frame,
};
use flavite_text_search::template::{ReplacementTemplate, TemplateGrammar};

/// Wall-clock deadline for one helper operation (§6.2). The parent kills
/// and reaps the helper after this; indivisible OS scheduling may add a
/// small overshoot, which is honest visible delay, not false completion.
pub const HELPER_DEADLINE: Duration = Duration::from_secs(5);

/// Concurrent helper operations (NFR-10): one slot reserved for
/// interactive note commands, one shared slot usable by bulk work.
pub const HELPER_SLOTS: usize = 2;

/// Bulk source operations may never occupy more than this many concurrent
/// helper slots (§6.2: one slot stays free for interactive admission).
pub const HELPER_BULK_SLOTS: usize = 1;

/// Source chunks streamed per frame (well inside the frame bound).
const CHUNK_BYTES: usize = 32 * 1024;

/// Why regex work could not run in the helper. Typed, redacted — never
/// pattern/source text (§6.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextWorkerError {
    /// The installed sibling helper is missing or unusable. Literal
    /// matching remains available (RegexUnavailable state, §6.8).
    Unavailable { reason: &'static str },
    /// All helper slots this request class may use are occupied; admission
    /// is refused (Busy), never queued unbounded.
    Busy,
    /// The operation exceeded [`HELPER_DEADLINE`] and the helper was
    /// killed; only that request is invalidated (§6.2).
    Deadline,
    /// The caller's cancellation token fired.
    Cancelled,
    /// The helper died or violated the protocol mid-operation.
    HelperDied,
    /// A typed helper refusal (mirrors the protocol failure codes).
    Failure(FailureCode),
    /// A framed-message error.
    Frame(FrameError),
}

/// Which reservation a helper admission uses (§6.2 D-14: one slot and one
/// preparation-worker slot are reserved for interactive note commands;
/// bulk work cannot occupy the interactive reservation, accepting lower
/// bulk parallelism for bounded interactive admission).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperPermitClass {
    /// Interactive note Find/Replace admission (both slots usable).
    Interactive,
    /// Bulk source operations (one slot ceiling).
    Bulk,
}

/// Bounded concurrency for helper operations. Acquisition is nonblocking;
/// failure means the class reservation is exhausted (Busy, not a wait).
#[derive(Debug, Default)]
pub struct HelperPermits {
    total: AtomicUsize,
    bulk: AtomicUsize,
}

impl HelperPermits {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Try to take one slot for `class`; `false` when the class
    /// reservation is full (Busy, never an unbounded wait).
    #[must_use]
    pub fn acquire(&self, class: HelperPermitClass) -> bool {
        // Order matters: claim the class counter first so two racing bulk
        // admissions cannot both pass the total check and then strand one
        // slot. Release runs if the second claim fails.
        match class {
            HelperPermitClass::Interactive => {}
            HelperPermitClass::Bulk => {
                if self.bulk.fetch_add(1, Ordering::AcqRel) >= HELPER_BULK_SLOTS {
                    self.bulk.fetch_sub(1, Ordering::AcqRel);
                    return false;
                }
            }
        }
        if self.total.fetch_add(1, Ordering::AcqRel) >= HELPER_SLOTS {
            self.total.fetch_sub(1, Ordering::AcqRel);
            if class == HelperPermitClass::Bulk {
                self.bulk.fetch_sub(1, Ordering::AcqRel);
            }
            return false;
        }
        true
    }

    /// Return one slot of `class`; released slots are immediately reusable.
    pub fn release(&self, class: HelperPermitClass) {
        self.total.fetch_sub(1, Ordering::AcqRel);
        if class == HelperPermitClass::Bulk {
            self.bulk.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// The process-wide permit set for helper admissions.
#[must_use]
pub fn helper_permits() -> &'static HelperPermits {
    static PERMITS: OnceLock<HelperPermits> = OnceLock::new();
    PERMITS.get_or_init(HelperPermits::new)
}

/// The installed sibling helper, when present: the exact file next to the
/// running executable (§6.2 — never PATH, never a user-supplied override,
/// never derived from note content or preferences).
#[must_use]
pub fn sibling_helper_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let sibling = exe.parent()?.join("flavite-text-search-worker");
    #[cfg(windows)]
    let sibling = sibling.with_extension("exe");
    sibling.is_file().then_some(sibling)
}

/// One helper admission: source, pattern/options, and the request kind.
/// Find requests stream spans with empty expansions; Replace requests also
/// carry the replacement template and its per-note output bound.
pub struct HelperRequest<'a> {
    /// Find (spans only) or Replace (spans + per-match expansions).
    pub kind: RequestKind,
    pub source: &'a str,
    pub pattern: &'a str,
    pub mode: MatchMode,
    pub case_sensitive: bool,
    pub whole_word: bool,
    /// Frozen scope spans in text-byte coordinates (FEUX-0006: multi-span scope).
    /// Sorted, non-overlapping, char-boundary endpoints. Empty vec = whole source.
    /// Validated by the caller against the same source before dispatch.
    pub scope_spans: Vec<(usize, usize)>,
    /// Match-count budget (NFR-8). Exceeding it is a typed refusal.
    pub max_matches: usize,
    /// Matches reported back at most; `usize::MAX` means "report every
    /// match". The exact total is still counted and proven terminally.
    pub report_matches: usize,
    /// Zero-based ordinal of the first match to ship. The helper still scans
    /// from the beginning and proves the complete total for this source.
    pub skip_matches: u64,
    /// Expanded-output bound for Replace requests (NFR-8: per-note ≤ 32
    /// MiB). Checked before any page ships.
    pub max_output: usize,
    /// Replacement template; ignored for Find requests.
    pub template_raw: &'a str,
}

impl<'a> HelperRequest<'a> {
    fn grammar(&self) -> TemplateGrammar {
        match self.mode {
            MatchMode::Literal => TemplateGrammar::Literal,
            MatchMode::Regex => TemplateGrammar::Dollar,
        }
    }

    /// Replace admissions validate their template locally before any
    /// spawn; Find admissions carry no template.
    fn validate_locally(&self) -> Result<(), TextWorkerError> {
        if self.kind == RequestKind::Replace {
            ReplacementTemplate::new(self.template_raw, self.grammar())
                .map_err(|_| TextWorkerError::Failure(FailureCode::Template))?;
        }
        Ok(())
    }
}

/// One completed helper match run: ascending matches with per-match
/// expansions plus the exact totals the helper proved.
#[derive(Debug, Clone)]
pub struct HelperRun {
    pub matches: Vec<WireMatch>,
    pub total_matches: u64,
    pub output_len: u64,
}

/// Run one match request in a freshly spawned helper under an interactive
/// permit (note Find/Replace).
///
/// The template is validated locally before any spawn and re-validated in
/// the helper; the parent re-derives the output length from the returned
/// spans and cross-checks the helper's terminal proof, so a buggy or
/// hostile helper cannot hand the session an unsound candidate.
///
/// # Errors
///
/// [`TextWorkerError`] — the helper missing/dead/late/over-queue, a typed
/// helper refusal, or a frame error. Zero partial results escape: pages
/// are returned only behind the terminal `Done` proof.
pub fn run_match(
    request: &HelperRequest<'_>,
    cancelled: &AtomicBool,
) -> Result<HelperRun, TextWorkerError> {
    request.validate_locally()?;
    admit(request, cancelled, HelperPermitClass::Interactive)
}

/// Bulk-class admission (vault source operations, S07+): capped to
/// [`HELPER_BULK_SLOTS`] so interactive note commands always keep a
/// reserved slot even while a pathological bulk regex runs.
pub fn run_match_bulk(
    request: &HelperRequest<'_>,
    cancelled: &AtomicBool,
) -> Result<HelperRun, TextWorkerError> {
    request.validate_locally()?;
    admit(request, cancelled, HelperPermitClass::Bulk)
}

fn admit(
    request: &HelperRequest<'_>,
    cancelled: &AtomicBool,
    class: HelperPermitClass,
) -> Result<HelperRun, TextWorkerError> {
    let Some(helper) = sibling_helper_path() else {
        return Err(TextWorkerError::Unavailable {
            reason: "helper-not-installed",
        });
    };
    if !helper_permits().acquire(class) {
        return Err(TextWorkerError::Busy);
    }
    // Released on every exit path, including a panic, so a dying worker
    // thread can never strand the process-global slot as permanent Busy.
    let _permit = PermitGuard(class);
    run_match_locked(&helper, request, cancelled)
}

/// RAII release of one helper slot.
struct PermitGuard(HelperPermitClass);

impl Drop for PermitGuard {
    fn drop(&mut self) {
        helper_permits().release(self.0);
    }
}

fn run_match_locked(
    helper: &Path,
    request: &HelperRequest<'_>,
    cancelled: &AtomicBool,
) -> Result<HelperRun, TextWorkerError> {
    if request.source.len() as u64 > SOURCE_MAX_BYTES {
        return Err(TextWorkerError::Failure(FailureCode::Source));
    }
    // Scope spans are validated against the source the helper will
    // receive; a frozen selection that no longer fits is refused here and
    // never silently widened (FEUX-0006: multi-span scope).
    if !request.scope_spans.is_empty() {
        if request.scope_spans.len() > MAX_SCOPE_SPANS {
            return Err(TextWorkerError::Failure(FailureCode::Limit));
        }
        let mut prev_end: usize = 0;
        for &(start, end) in &request.scope_spans {
            if start > end
                || end > request.source.len()
                || !request.source.is_char_boundary(start)
                || !request.source.is_char_boundary(end)
                || start < prev_end
            {
                return Err(TextWorkerError::Failure(FailureCode::Source));
            }
            prev_end = end;
        }
    }
    let request_id = next_request_id();
    let started = Instant::now();

    // Restricted inheritance: piped stdin/stdout, discarded stderr, and
    // platform isolation applied before the helper runs any code (Unix
    // process group; Windows Job Object assigned while suspended) so no
    // orphaned or unbounded descendant outlives a kill.
    let mut spawned = Command::new(helper)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn_isolated()
        .map_err(|_| TextWorkerError::Unavailable {
            reason: "helper-spawn-failed",
        })?;
    let result = drive_helper(&mut spawned, request_id, started, request, cancelled);
    // A frame error from a helper that has already exited (OOM-aborted,
    // crashed) is a death, not a protocol violation: the cut point of the
    // final frame is timing-dependent (Truncated vs Malformed), so
    // normalize by liveness. A live helper sending garbage keeps its
    // typed Frame error.
    let result = match result {
        // Grace poll: an aborting helper may still be tearing down when
        // its final frame cuts off, so give exit a brief window to become
        // observable before deciding death-vs-violation.
        Err(TextWorkerError::Frame(_)) if spawned.has_exited_within(Duration::from_millis(200)) => {
            Err(TextWorkerError::HelperDied)
        }
        other => other,
    };
    // Whatever happened, the helper instance never serves again: this is
    // what makes "no poisoned helper re-enters the pool" structural.
    // (On Windows this terminates the whole job; the job handle then drops
    // with `spawned`, and KILL_ON_JOB_CLOSE is the backstop.)
    spawned.kill();
    let _ = spawned.wait();
    result
}

fn next_request_id() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

/// Drive one full helper operation: handshake, admission, input streaming,
/// reply reading with the shared wall deadline. The reader thread runs for
/// the whole operation so helper replies never block parent writes.
fn drive_helper(
    child: &mut SpawnedHelper,
    request_id: u64,
    started: Instant,
    request: &HelperRequest<'_>,
    cancelled: &AtomicBool,
) -> Result<HelperRun, TextWorkerError> {
    let stdin = child.stdin.take().ok_or(TextWorkerError::HelperDied)?;
    let stdout = child.stdout.take().ok_or(TextWorkerError::HelperDied)?;
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("text-worker-read".into())
        .spawn(move || {
            let mut reader = stdout;
            loop {
                match read_reply(&mut reader) {
                    Ok(message) => {
                        if reply_tx.send(Ok(message)).is_err() {
                            break;
                        }
                    }
                    Err(FrameError::Truncated) => {
                        // Stream closed: the helper exited (death or the
                        // natural end after Done/Failed).
                        break;
                    }
                    Err(error) => {
                        let _ = reply_tx.send(Err(error));
                        break;
                    }
                }
            }
        })
        .map_err(|_| TextWorkerError::HelperDied)?;

    // Writes run on their own thread so a helper that stops reading its
    // stdin can never wedge the parent inside a blocking pipe write: the
    // shared wall deadline stays owned by this thread, which kills the
    // child on expiry and thereby unblocks the writer (§6.2: the parent
    // owns the wall clock, on both directions of the pipe).
    let (write_tx, write_rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::Builder::new()
        .name("text-worker-write".into())
        .spawn(move || {
            let mut stdin = stdin;
            for bytes in write_rx {
                if write_frame(&mut stdin, &bytes).is_err() {
                    // Pipe closed: the helper died or was killed.
                    break;
                }
            }
        })
        .map_err(|_| TextWorkerError::HelperDied)?;

    // 1. Handshake first: the helper refuses Begin without it, and the
    //    engine identity must match before any request is admitted.
    send_frame(
        &write_tx,
        &ToHelper::Handshake {
            protocol_version: protocol::PROTOCOL_VERSION,
            engine_version: flavite_text_search::engine_version(),
        },
    )?;
    match recv_frame(&reply_rx, started, cancelled)? {
        FromHelper::HandshakeReply(Ok((protocol_version, engine_version))) => {
            if protocol_version != protocol::PROTOCOL_VERSION
                || engine_version != flavite_text_search::engine_version()
            {
                // A foreign engine is refused, never fallen back from.
                return Err(TextWorkerError::Unavailable {
                    reason: "engine-mismatch",
                });
            }
        }
        FromHelper::HandshakeReply(Err(failure)) => {
            return Err(TextWorkerError::Unavailable {
                reason: failure.code(),
            });
        }
        other => {
            let _ = other;
            return Err(TextWorkerError::HelperDied);
        }
    }

    // 2. Begin with kind, report cap and output bound (scope_spans come next).
    let report_matches = u64::try_from(request.report_matches).unwrap_or(u64::MAX);
    send_frame(
        &write_tx,
        &ToHelper::Begin {
            request_id,
            kind: request.kind,
            mode: request.mode,
            case_sensitive: request.case_sensitive,
            whole_word: request.whole_word,
            max_matches: u64::try_from(request.max_matches).unwrap_or(u64::MAX),
            // The budget bound must not drop reported matches a page short of
            // what the parent asked for: cap at the budget inside the helper.
            report_matches: if request.report_matches == usize::MAX {
                0
            } else {
                report_matches
            },
            skip_matches: request.skip_matches,
            max_output: u64::try_from(request.max_output).unwrap_or(u64::MAX),
            source_total: request.source.len() as u64,
            pattern: request.pattern.as_bytes().to_vec(),
        },
    )?;

    // 2b. Send scope spans as paginated frames before Template.
    // Empty spans = whole source, no frames needed.
    if !request.scope_spans.is_empty() {
        for chunk in request.scope_spans.chunks(SPANS_PER_FRAME) {
            let spans_u64: Vec<(u64, u64)> = chunk
                .iter()
                .map(|&(start, end)| {
                    (
                        u64::try_from(start).unwrap_or(u64::MAX),
                        u64::try_from(end).unwrap_or(u64::MAX),
                    )
                })
                .collect();
            send_frame(
                &write_tx,
                &ToHelper::SpanFrame {
                    request_id,
                    spans: spans_u64,
                },
            )?;
        }
    }

    // 3. Template for replace requests (validated locally and in the
    //    helper against its own copy).
    if request.kind == RequestKind::Replace {
        send_frame(
            &write_tx,
            &ToHelper::Template {
                request_id,
                template: request.template_raw.as_bytes().to_vec(),
            },
        )?;
    }

    // 4. Stream the declared source, checking cancellation and the wall
    //    deadline between chunks (an early helper failure reply surfaces
    //    through the reader channel; the writes unblock on pipe death).
    for (offset, chunk) in request.source.as_bytes().chunks(CHUNK_BYTES).enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            let _ = send_frame(&write_tx, &ToHelper::Cancel { request_id });
            return Err(TextWorkerError::Cancelled);
        }
        if started.elapsed() >= HELPER_DEADLINE {
            return Err(TextWorkerError::Deadline);
        }
        send_frame(
            &write_tx,
            &ToHelper::SourceChunk {
                request_id,
                offset: (offset * CHUNK_BYTES) as u64,
                bytes: chunk.to_vec(),
            },
        )?;
    }
    send_frame(&write_tx, &ToHelper::EndOfSource { request_id })?;
    // Closing the channel ends the writer thread after the final frame,
    // which closes the helper's stdin.
    drop(write_tx);

    // 5. Accepted, pages and the terminal proof. Pages alone are not a
    //    result: every exit path except Done returns an error.
    match recv_frame(&reply_rx, started, cancelled)? {
        FromHelper::Accepted { request_id: id } if id == request_id => {}
        _ => return Err(TextWorkerError::HelperDied),
    }
    let mut matches = Vec::new();
    let mut pending_match: Option<(u64, WireMatch, usize)> = None;
    let mut expansion_bytes = 0usize;
    let totals;
    loop {
        match recv_frame(&reply_rx, started, cancelled)? {
            FromHelper::Page {
                request_id: id,
                matches: page,
            } if id == request_id && pending_match.is_none() => {
                if request.kind == RequestKind::Find
                    && page.iter().any(|matched| !matched.expansion.is_empty())
                {
                    return Err(TextWorkerError::HelperDied);
                }
                if request.kind == RequestKind::Replace {
                    for matched in &page {
                        expansion_bytes = expansion_bytes
                            .checked_add(matched.expansion.len())
                            .ok_or(TextWorkerError::HelperDied)?;
                        if expansion_bytes > request.max_output {
                            return Err(TextWorkerError::HelperDied);
                        }
                    }
                }
                matches.extend(page);
            }
            FromHelper::MatchStart {
                request_id: id,
                index,
                matched,
                expansion_len,
            } if id == request_id && request.kind == RequestKind::Replace => {
                if pending_match.is_some()
                    || index != u64::try_from(matches.len()).unwrap_or(u64::MAX)
                    || !matched.expansion.is_empty()
                {
                    return Err(TextWorkerError::HelperDied);
                }
                let len =
                    usize::try_from(expansion_len).map_err(|_| TextWorkerError::HelperDied)?;
                let next_expansion_total = expansion_bytes
                    .checked_add(len)
                    .ok_or(TextWorkerError::HelperDied)?;
                if next_expansion_total > request.max_output {
                    return Err(TextWorkerError::HelperDied);
                }
                expansion_bytes = next_expansion_total;
                if len == 0 {
                    matches.push(matched);
                } else {
                    let mut matched = matched;
                    matched.expansion.reserve(len);
                    pending_match = Some((index, matched, len));
                }
            }
            FromHelper::ExpansionChunk {
                request_id: id,
                index,
                offset,
                bytes,
            } if id == request_id && request.kind == RequestKind::Replace => {
                let Some((pending_index, matched, expected_len)) = pending_match.as_mut() else {
                    return Err(TextWorkerError::HelperDied);
                };
                if index != *pending_index
                    || offset != u64::try_from(matched.expansion.len()).unwrap_or(u64::MAX)
                    || bytes.is_empty()
                    || matched.expansion.len().saturating_add(bytes.len()) > *expected_len
                {
                    return Err(TextWorkerError::HelperDied);
                }
                matched.expansion.extend_from_slice(&bytes);
                if matched.expansion.len() == *expected_len {
                    let (_, complete, _) =
                        pending_match.take().ok_or(TextWorkerError::HelperDied)?;
                    matches.push(complete);
                }
            }
            FromHelper::Done {
                request_id: id,
                total_matches,
                output_len,
            } if id == request_id => {
                if pending_match.is_some() {
                    return Err(TextWorkerError::HelperDied);
                }
                totals = (total_matches, output_len);
                break;
            }
            FromHelper::Failed {
                request_id: id,
                failure,
            } if id == request_id => {
                return Err(TextWorkerError::Failure(failure));
            }
            _ => return Err(TextWorkerError::HelperDied),
        }
    }
    let (total_matches, output_len) = totals;
    // Count cross-check: pages shipped must equal the reported total when
    // unbounded, or exactly the report cap when the total exceeds it.
    let capped = request.report_matches != usize::MAX;
    let remaining = total_matches.saturating_sub(request.skip_matches);
    let expected = if capped {
        remaining.min(u64::try_from(request.report_matches).unwrap_or(u64::MAX))
    } else {
        remaining
    };
    if u64::try_from(matches.len()).unwrap_or(u64::MAX) != expected {
        return Err(TextWorkerError::HelperDied);
    }
    Ok(HelperRun {
        matches,
        total_matches,
        output_len,
    })
}

fn send_frame(
    writes: &std::sync::mpsc::Sender<Vec<u8>>,
    frame: &ToHelper,
) -> Result<(), TextWorkerError> {
    let bytes = encode(frame).map_err(TextWorkerError::Frame)?;
    if writes.send(bytes).is_err() {
        // The writer thread is gone: the pipe died or the helper was killed.
        return Err(TextWorkerError::HelperDied);
    }
    Ok(())
}

fn recv_frame(
    replies: &std::sync::mpsc::Receiver<Result<FromHelper, FrameError>>,
    started: Instant,
    cancelled: &AtomicBool,
) -> Result<FromHelper, TextWorkerError> {
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err(TextWorkerError::Cancelled);
        }
        let remaining = HELPER_DEADLINE.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(TextWorkerError::Deadline);
        }
        match replies.recv_timeout(remaining.min(Duration::from_millis(50))) {
            Ok(Ok(message)) => return Ok(message),
            Ok(Err(error)) => return Err(TextWorkerError::Frame(error)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(TextWorkerError::HelperDied);
            }
        }
    }
}

/// A spawned helper plus its isolation context, abstracting over the
/// platform process object (spec Slice 5/D-7). The stdin/stdout streams
/// are taken by `drive_helper`; the process handle lives here so the
/// job/process-group context outlives every use. Dropping a Windows
/// `SpawnedHelper` closes the job handle — with KILL_ON_JOB_CLOSE set,
/// that alone terminates a still-running helper.
struct SpawnedHelper {
    stdin: Option<Box<dyn std::io::Write + Send>>,
    stdout: Option<Box<dyn std::io::Read + Send>>,
    process: ProcessInner,
}

enum ProcessInner {
    #[cfg(unix)]
    Std(Child),
    #[cfg(windows)]
    Win(Box<job::WinChild>),
    /// Platforms with no isolation primitive: spawn always errors before
    /// this variant can be constructed, so it is unreachable in practice.
    #[cfg(not(any(unix, windows)))]
    Std(Child),
}

impl SpawnedHelper {
    /// Kill the helper (Unix: the child process; Windows: the whole job).
    fn kill(&mut self) {
        match &mut self.process {
            #[cfg(unix)]
            ProcessInner::Std(child) => {
                let _ = child.kill();
            }
            #[cfg(windows)]
            ProcessInner::Win(child) => child.kill(),
            #[cfg(not(any(unix, windows)))]
            ProcessInner::Std(child) => {
                let _ = child.kill();
            }
        }
    }

    /// Wait for the helper to exit, reaping it.
    fn wait(&mut self) -> std::io::Result<()> {
        match &mut self.process {
            #[cfg(unix)]
            ProcessInner::Std(child) => child.wait().map(|_| ()),
            #[cfg(windows)]
            ProcessInner::Win(child) => child.wait(),
            #[cfg(not(any(unix, windows)))]
            ProcessInner::Std(child) => child.wait().map(|_| ()),
        }
    }

    /// Whether the process exits within `grace` (non-reaping poll until
    /// then; a later `wait()` still returns the cached/natural status).
    fn has_exited_within(&mut self, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        loop {
            let exited = match &mut self.process {
                #[cfg(unix)]
                ProcessInner::Std(child) => child.try_wait().is_ok_and(|status| status.is_some()),
                #[cfg(windows)]
                ProcessInner::Win(child) => child.has_exited(),
                #[cfg(not(any(unix, windows)))]
                ProcessInner::Std(child) => child.try_wait().is_ok_and(|status| status.is_some()),
            };
            if exited || Instant::now() >= deadline {
                return exited;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// OS process id (Windows job test; Unix child id).
    #[cfg(any(windows, test))]
    #[allow(dead_code)]
    fn pid(&self) -> Option<u32> {
        match &self.process {
            #[cfg(unix)]
            ProcessInner::Std(child) => Some(child.id()),
            #[cfg(windows)]
            ProcessInner::Win(child) => Some(child.pid()),
            #[cfg(not(any(unix, windows)))]
            ProcessInner::Std(child) => Some(child.id()),
        }
    }
}

/// Spawn with platform isolation applied *before* the helper runs:
/// Unix `process_group(0)`; Windows a Job Object (128 MiB process-memory
/// limit + kill-on-close) assigned while the process is suspended
/// (spec D-7 — a bare std spawn is never an acceptable fallback).
///
/// The Windows implementation reads only the program and arguments from
/// the `Command`: stdio is fixed (piped stdin/stdout, NUL stderr) because
/// the protocol has exactly one caller shape. Env/cwd configuration on
/// Windows is therefore ignored by design — do not add such needs here
/// without extending `job::spawn_in_job`.
trait SpawnIsolated {
    fn spawn_isolated(&mut self) -> std::io::Result<SpawnedHelper>;
}

#[cfg(unix)]
impl SpawnIsolated for Command {
    fn spawn_isolated(&mut self) -> std::io::Result<SpawnedHelper> {
        use std::os::unix::process::CommandExt as _;
        let mut child = self.process_group(0).spawn()?;
        let stdin = child
            .stdin
            .take()
            .map(|stream| Box::new(stream) as Box<dyn std::io::Write + Send>)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "helper stdin was not piped",
                )
            })?;
        let stdout = child
            .stdout
            .take()
            .map(|stream| Box::new(stream) as Box<dyn std::io::Read + Send>)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "helper stdout was not piped",
                )
            })?;
        Ok(SpawnedHelper {
            stdin: Some(stdin),
            stdout: Some(stdout),
            process: ProcessInner::Std(child),
        })
    }
}

#[cfg(windows)]
impl SpawnIsolated for Command {
    fn spawn_isolated(&mut self) -> std::io::Result<SpawnedHelper> {
        let program = self.get_program().to_os_string();
        let args: Vec<std::ffi::OsString> = self.get_args().map(ToOwned::to_owned).collect();
        let (stdin, stdout, child) = job::spawn_in_job(&program, &args)?;
        Ok(SpawnedHelper {
            stdin: Some(Box::new(stdin)),
            stdout: Some(Box::new(stdout)),
            process: ProcessInner::Win(Box::new(child)),
        })
    }
}

#[cfg(not(any(unix, windows)))]
impl SpawnIsolated for Command {
    fn spawn_isolated(&mut self) -> std::io::Result<SpawnedHelper> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "regex process isolation is unavailable on this platform",
        ))
    }
}

// The frame bound comfortably admits two chunks of overhead.
const _: () = assert!(FRAME_MAX_BYTES >= CHUNK_BYTES * 2, "chunks must fit frames");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permits_reserve_one_slot_for_interactive_work() {
        let permits = HelperPermits::new();
        // One bulk admission succeeds; a second is refused even while a
        // slot remains free — bulk can never occupy the interactive
        // reservation (§6.2 D-14).
        assert!(permits.acquire(HelperPermitClass::Bulk));
        assert!(
            !permits.acquire(HelperPermitClass::Bulk),
            "bulk is capped at its own reservation"
        );
        // The interactive-exclusive slot still admits interactive work.
        assert!(permits.acquire(HelperPermitClass::Interactive));
        // Both HELPER_SLOTS are now taken (one bulk, one interactive).
        assert!(!permits.acquire(HelperPermitClass::Interactive));
        // Releasing the bulk slot lets interactive borrow it — the total
        // HELPER_SLOTS bound is what caps concurrency, never bulk hoarding.
        permits.release(HelperPermitClass::Bulk);
        assert!(permits.acquire(HelperPermitClass::Interactive));
        assert!(
            !permits.acquire(HelperPermitClass::Bulk),
            "all slots are interactive now; bulk waits"
        );
        permits.release(HelperPermitClass::Interactive);
        permits.release(HelperPermitClass::Interactive);
        assert!(permits.acquire(HelperPermitClass::Bulk));
        permits.release(HelperPermitClass::Bulk);
    }

    /// Parking child for the Windows job test below: with
    /// `FLAVITE_JOB_TEST_PARK` set, park (bounded) so the parent can
    /// observe/kill it; otherwise a no-op pass, like the recovery tests.
    #[cfg(windows)]
    #[test]
    fn job_child_parks_when_env_set() {
        if std::env::var_os("FLAVITE_JOB_TEST_PARK").is_none() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::process::exit(0);
    }

    /// Slice 5/D-7 mechanics: a helper spawned via `spawn_isolated` runs
    /// inside a job (pid resolvable while alive) and `kill()`+`wait()`
    /// terminates it — after the handles drop, the pid no longer resolves.
    #[cfg(windows)]
    #[test]
    fn windows_spawn_isolated_job_kill_reaps_pid() {
        // (pid_resolves lives in `job`, the crate's unsafe-allowed module.)
        use super::job::pid_resolves;

        let exe = std::env::current_exe().expect("current exe");
        let mut spawned = Command::new(exe)
            .arg("--exact")
            .arg("text_worker::tests::job_child_parks_when_env_set")
            .arg("--nocapture")
            .env("FLAVITE_JOB_TEST_PARK", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn_isolated()
            .expect("isolated spawn");
        let pid = spawned.pid().expect("windows pid");
        assert!(pid_resolves(pid), "spawned job child resolves by pid");

        spawned.kill();
        spawned.wait().expect("job child reaped");
        drop(spawned);
        let deadline = Instant::now() + Duration::from_secs(2);
        while pid_resolves(pid) {
            assert!(
                Instant::now() < deadline,
                "pid {pid} still resolves after kill+wait+drop"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}
