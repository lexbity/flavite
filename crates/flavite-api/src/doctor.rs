//! Doctor diagnostics module (§4.11).
//!
//! This module provides comprehensive vault health checks for the `flavite doctor` command.
//!
//! # Doctor Checks
//!
//! Checks inspect SQLite integrity, indexed note hashes, link and ID state,
//! runtime metadata, watcher connectivity, orphan temps, journals, path
//! collisions, history size, registry records, and orphan IPC sockets.
//!
//! Doctor never cleans files referenced by a live journal.

use crate::types::ApiVaultRef;
use flavite_fs::{OsFs, list_orphan_temps};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// A doctor check result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DoctorCheck {
    /// Check name.
    pub name: String,
    /// Check description.
    pub description: String,
    /// Check status.
    pub status: CheckStatus,
    /// Details if available.
    pub details: Option<String>,
    /// Fix suggestion if available.
    pub fix: Option<String>,
}

impl DoctorCheck {
    /// Create a new check with OK status.
    #[must_use]
    pub fn ok(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            status: CheckStatus::Ok,
            details: None,
            fix: None,
        }
    }

    /// Create a new check with Warning status.
    #[must_use]
    pub fn warn(
        name: impl Into<String>,
        description: impl Into<String>,
        details: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            status: CheckStatus::Warning,
            details: Some(details.into()),
            fix: None,
        }
    }

    /// Create a new check with Error status.
    #[must_use]
    pub fn error(
        name: impl Into<String>,
        description: impl Into<String>,
        details: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            status: CheckStatus::Error,
            details: Some(details.into()),
            fix: Some(fix.into()),
        }
    }

    /// Returns true if this check passed.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        matches!(self.status, CheckStatus::Ok)
    }

    /// Returns true if this check has issues.
    #[must_use]
    pub fn has_issues(&self) -> bool {
        !self.is_ok()
    }

    /// Attach diagnostic details to a check, including successful checks.
    #[must_use]
    pub fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = Some(details.into());
        self
    }

    /// Attach a fix suggestion to a check (e.g. warnings, whose
    /// constructor takes no fix text).
    #[must_use]
    pub fn with_fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

/// Check status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CheckStatus {
    /// Check passed.
    Ok,
    /// Check has warnings.
    Warning,
    /// Check failed.
    Error,
}

/// One durable replacement operation as reported by doctor (RFC-0006
/// S08/§6.8). Inspection-only: rec the key or note content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorOperation {
    /// Job id (32 lowercase hex).
    pub job_id: String,
    /// Whether the sealed manifest is readable and schema-valid.
    pub manifest_ok: bool,
    /// Whether a frozen selection record exists.
    pub selection_present: bool,
    /// Number of authenticated log records.
    pub record_count: u64,
    /// Whether the private high-water head is present.
    pub head_present: bool,
    /// True when the operation is quarantined (corrupt/unknown state).
    pub quarantine: bool,
}

/// Doctor report for a vault.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    /// Vault reference.
    pub vault: ApiVaultRef,
    /// Timestamp of the report.
    pub timestamp: String,
    /// All checks performed.
    pub checks: Vec<DoctorCheck>,
    /// Summary statistics.
    pub summary: DoctorSummary,
    /// Durable replacement operations under `.flavite/operations/replace`.
    pub operations: Vec<DoctorOperation>,
    /// Directory-sync durability tier of the host filesystem (spec D-5):
    /// `"full"` where `fsync_dir` persists name updates, or
    /// `"metadata-journaled-windows"` on Windows, where directory flush is
    /// best-effort and name durability rests on the NTFS metadata journal.
    /// Additive JSON field (serde default for older reports).
    #[serde(default = "default_durability_tier")]
    pub durability_tier: String,
}

/// The host platform's directory-sync durability tier (see
/// [`DoctorReport::durability_tier`]).
fn durability_tier() -> &'static str {
    if cfg!(windows) {
        "metadata-journaled-windows"
    } else {
        "full"
    }
}

fn default_durability_tier() -> String {
    durability_tier().to_string()
}

impl DoctorReport {
    /// Create a new doctor report.
    #[must_use]
    pub fn new(vault: ApiVaultRef) -> Self {
        let timestamp = chrono::Utc::now().to_rfc3339();
        Self {
            vault,
            timestamp,
            checks: Vec::new(),
            summary: DoctorSummary::default(),
            operations: Vec::new(),
            durability_tier: default_durability_tier(),
        }
    }

    /// Add a check to the report.
    pub fn add_check(&mut self, check: DoctorCheck) {
        self.checks.push(check.clone());
        match check.status {
            CheckStatus::Ok => self.summary.ok_count += 1,
            CheckStatus::Warning => self.summary.warning_count += 1,
            CheckStatus::Error => self.summary.error_count += 1,
        }
    }

    /// Returns true if all checks passed.
    #[must_use]
    pub fn is_healthy(&self) -> bool {
        self.summary.error_count == 0
    }

    /// Get the overall status.
    #[must_use]
    pub fn status(&self) -> CheckStatus {
        if self.summary.error_count > 0 {
            CheckStatus::Error
        } else if self.summary.warning_count > 0 {
            CheckStatus::Warning
        } else {
            CheckStatus::Ok
        }
    }

    /// Get the status as a string.
    #[must_use]
    pub fn status_as_str(&self) -> &'static str {
        match self.status() {
            CheckStatus::Ok => "OK",
            CheckStatus::Warning => "WARNING",
            CheckStatus::Error => "ERROR",
        }
    }
}

/// Doctor summary statistics.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct DoctorSummary {
    /// Number of OK checks.
    pub ok_count: u64,
    /// Number of warning checks.
    pub warning_count: u64,
    /// Number of error checks.
    pub error_count: u64,
    /// Total number of checks.
    pub total: u64,
}

impl DoctorSummary {
    /// Calculate the total.
    pub fn calculate_total(&mut self) {
        self.total = self.ok_count + self.warning_count + self.error_count;
    }
}

/// Doctor checker for checks supported by the current storage slices.
#[derive(Debug)]
pub struct DoctorChecker {
    vault: ApiVaultRef,
    db: PathBuf,
    /// Live graph service, when doctor runs inside a process that owns one
    /// (the facade/tests). The `graph-mirror-parity` check delegates to its
    /// mirror; without a live mirror the check honestly reports that the
    /// in-process service guard is the validating authority.
    graph: Option<std::sync::Arc<crate::graph_service::GraphService>>,
}

impl DoctorChecker {
    #[must_use]
    pub fn new(mut vault: ApiVaultRef) -> Self {
        // The vault file is authoritative. This also lets lightweight callers
        // such as the CLI recover the actual cache key without opening a
        // writing Session or acquiring the single-instance lock.
        if let Ok(Some(uuid)) = flavite_vault::identity::read_vault_toml(&vault.root) {
            vault.uuid = uuid;
        }
        let db = cache_db_path(&vault.root, vault.uuid);
        Self {
            vault,
            db,
            graph: None,
        }
    }

    /// Attach the live graph service so `graph-mirror-parity` can delegate
    /// to the mirror's §6.5.4 comparison instead of reporting a skip.
    #[must_use]
    pub fn with_graph(mut self, graph: std::sync::Arc<crate::graph_service::GraphService>) -> Self {
        self.graph = Some(graph);
        self
    }

    #[cfg(test)]
    fn with_db_path(vault: ApiVaultRef, db: PathBuf) -> Self {
        Self {
            vault,
            db,
            graph: None,
        }
    }

    /// Check Tantivy generation matches SQLite.
    fn check_tantivy_generation(&self) -> DoctorCheck {
        if !self.db.exists() {
            return DoctorCheck::warn(
                "tantivy_generation",
                "Tantivy generation matches SQLite",
                "search index has not been built yet",
            );
        }
        let result = (|| -> rusqlite::Result<(String, String)> {
            let conn = rusqlite::Connection::open_with_flags(
                &self.db,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            let get = |key: &str| {
                conn.query_row("SELECT value FROM meta WHERE key=?1", [key], |row| {
                    row.get::<_, String>(0)
                })
            };
            Ok((get("generation")?, get("tantivy_committed_generation")?))
        })();
        match result {
            Ok((generation, committed)) if generation == committed => DoctorCheck::ok(
                "tantivy_generation",
                format!("Tantivy generation {committed} matches SQLite generation {generation}"),
            ),
            Ok((generation, committed)) => DoctorCheck::warn(
                "tantivy_generation",
                "Tantivy search view is behind or ahead of SQLite",
                format!("SQLite generation={generation}, Tantivy committed_generation={committed}"),
            ),
            Err(error) => DoctorCheck::warn(
                "tantivy_generation",
                "Could not read Tantivy generation metadata",
                error.to_string(),
            ),
        }
    }

    /// Run checks against the opened vault and its read-only cache.
    pub fn run(&self) -> DoctorReport {
        let mut report = DoctorReport::new(self.vault.clone());
        let conn = Connection::open_with_flags(&self.db, OpenFlags::SQLITE_OPEN_READ_ONLY).ok();
        report.add_check(sqlite_check(conn.as_ref(), &self.db));
        report.add_check(self.check_tantivy_generation());
        if !self.db.exists() {
            report.add_check(DoctorCheck::ok(
                "broken_links",
                "Index cache is not present; link counts unavailable",
            ));
            report.add_check(DoctorCheck::ok(
                "ambiguous_links",
                "Index cache is not present; ambiguity counts unavailable",
            ));
            report.add_check(DoctorCheck::ok(
                "duplicate_ids",
                "Index cache is not present; stable ID counts unavailable",
            ));
            report.add_check(DoctorCheck::ok(
                "attachments",
                "Index cache is not present; attachment hydration and orphan counts unavailable",
            ));
            report.add_check(DoctorCheck::ok(
                "resolver-parity",
                "Index cache is not present; resolver parity is established by the first full index",
            ));
            report.add_check(DoctorCheck::ok(
                "change-log-health",
                "Index cache is not present; the change feed is created empty",
            ));
            report.add_check(DoctorCheck::ok(
                "graph-mirror-parity",
                "Index cache is not present; the graph mirror is built from the first full index",
            ));
            report.add_check(DoctorCheck::ok(
                "case-collisions",
                "Index cache is not present; no scan has recorded case-colliding paths",
            ));
        } else {
            report.add_check(unresolved_links_check(conn.as_ref()));
            report.add_check(db_count_check(
                conn.as_ref(),
                "ambiguous_links",
                "SELECT count(*) FROM links WHERE res_state = 'ambiguous'",
                "Ambiguous links",
            ));
            report.add_check(duplicate_ids_check(conn.as_ref()));
            report.add_check(attachment_check(conn.as_ref()));
            report.add_check(resolver_parity_check(conn.as_ref()));
            report.add_check(change_log_health_check(conn.as_ref()));
            report.add_check(self.graph_mirror_parity_check(conn.as_ref()));
            report.add_check(case_collisions_check(conn.as_ref()));
        }
        report.add_check(temp_check(&self.vault.root));
        report.add_check(journal_check(&self.vault.root));
        report.add_check(collision_check(&self.vault.root));
        report.add_check(history_check(&self.vault.root));
        report.add_check(observability_check(&self.vault.root));
        report.add_check(runtime_counters_check(conn.as_ref()));
        report.add_check(watcher_health_check(conn.as_ref()));
        report.add_check(sample_hash_check(conn.as_ref(), &self.vault.root));
        report.add_check(registry_check(&self.vault.root));
        report.add_check(orphan_socket_check(&self.vault.root));
        report.summary.calculate_total();
        report
    }

    /// Read-only graph-mirror parity check (RFC-0004 §6.5.4, D8, S6):
    /// delegates to the live [`GraphService`](crate::graph_service::GraphService)'s
    /// mirror, which compares itself against a fresh full consistent read —
    /// never writes, never forces the rebuild here (the service's scheduled
    /// guard does). A mismatch is a finding; the repair is automatic and
    /// already owned by the service.
    fn graph_mirror_parity_check(&self, conn: Option<&Connection>) -> DoctorCheck {
        let name = "graph-mirror-parity";
        let Some(service) = self.graph.as_ref() else {
            return DoctorCheck::ok(
                name,
                "No live graph mirror in this process; the service-thread drift guard is the validating authority",
            )
            .with_details(String::from(
                "start the vault's graph service (open the vault) to run the comparison on demand",
            ));
        };
        let Some(conn) = conn else {
            return DoctorCheck::error(
                name,
                "Graph mirror matches the full consistent read",
                "Index database unavailable".to_string(),
                "Open the vault once or rebuild its cache".to_string(),
            );
        };
        match service.check_mirror_parity(conn) {
            Ok(outcome) if outcome.matched() => {
                let stats = service.metrics();
                DoctorCheck::ok(
                    name,
                    format!(
                        "Graph mirror matches the full read at epoch {} generation {}",
                        outcome.version.epoch, outcome.version.generation
                    ),
                )
                .with_details(format!(
                    "deltas={} resets={} parity_checks={} mismatches={} last_delta_entities={} snapshots_built={} wakes={} sweeps={} watermark_skips={} connection_reopens={} debounced_rebuilds={}",
                    stats.mirror_deltas_total,
                    stats.mirror_resets_total,
                    stats.mirror_parity_checks_total,
                    stats.mirror_mismatches_total,
                    stats.mirror_last_delta_entities,
                    stats.mirror_snapshots_built_total,
                    stats.wakes_total,
                    stats.sweeps_total,
                    stats.watermark_skips_total,
                    stats.connection_reopens_total,
                    stats.debounced_rebuilds_total
                ))
            }
            Ok(outcome) => DoctorCheck::error(
                name,
                "Graph mirror diverged from the full consistent read",
                format!(
                    "epoch {} generation {}: {}",
                    outcome.version.epoch,
                    outcome.version.generation,
                    outcome.findings.join("; ")
                ),
                "the graph service forces a full-read rebuild on its next pump; no manual repair is required"
                    .to_string(),
            ),
            Err(error) => DoctorCheck::error(
                name,
                "Graph mirror parity comparison failed",
                error,
                "re-open the vault (the mirror rebuilds from a full consistent read)".to_string(),
            ),
        }
    }
}

/// Read-only resolver parity check (RFC-0004 §6.2.5, S3; never auto-repair):
/// recomputes the from-scratch `re_resolve_all` projection of every stored
/// link in memory — no writes — and diffs it against the stored rows.
/// A mismatch means the incremental resolver state diverged from the
/// full-walk truth (FR-2); the sanctioned repair is an explicit full
/// verify, which forces the backstop walk
/// (`vault.reconcile {mode: "verify"}`). The strategy counters come from
/// `IndexActor::resolver_diagnostics()`, drained to index meta by the
/// vault actor at reconcile boundaries (§6.7).
fn resolver_parity_check(conn: Option<&Connection>) -> DoctorCheck {
    let Some(conn) = conn else {
        return DoctorCheck::error(
            "resolver-parity",
            "Stored link state matches full re-resolution",
            "Index database unavailable".to_string(),
            "Open the vault once or rebuild its cache".to_string(),
        );
    };
    match flavite_index::re_resolve_preview(conn) {
        Ok(mismatches) if mismatches.is_empty() => DoctorCheck::ok(
            "resolver-parity",
            "Stored link state matches full re-resolution",
        )
        .with_details(resolver_counter_details(conn)),
        Ok(mismatches) => {
            let samples = mismatches
                .iter()
                .take(5)
                .map(|mismatch| {
                    format!(
                        "src={} ord={} target={:?} stored={:?} projected={:?}",
                        mismatch.src,
                        mismatch.ord,
                        mismatch.target_key,
                        mismatch.stored,
                        mismatch.projected
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            DoctorCheck::error(
                "resolver-parity",
                "Stored link state diverged from full re-resolution",
                format!(
                    "{} mismatching link row(s): {samples}{}",
                    mismatches.len(),
                    if mismatches.len() > 5 {
                        " (first five shown)"
                    } else {
                        ""
                    }
                ),
                "Run a full-verify reconcile (vault.reconcile {mode: \"verify\"}) to force the backstop re-resolve; the doctor never writes"
                    .to_string(),
            )
        }
        Err(error) => DoctorCheck::error(
            "resolver-parity",
            "Could not recompute resolver parity",
            error,
            "Rebuild the disposable index cache".to_string(),
        ),
    }
}

/// Change-feed health check (§6.2.5, S3): the `(log_floor, generation]`
/// window must be sane, no row may sit outside it, and pruning must honor
/// `MIN_LOG_RETENTION` — a shortfall only legally comes from a
/// budget-forced prune, which §4.3 demands be surfaced, never silent.
fn change_log_health_check(conn: Option<&Connection>) -> DoctorCheck {
    let Some(conn) = conn else {
        return DoctorCheck::error(
            "change-log-health",
            "Change feed window and retention are sane",
            "Index database unavailable".to_string(),
            "Open the vault once or rebuild its cache".to_string(),
        );
    };
    match flavite_index::changelog::change_log_health(conn) {
        Ok(health) => {
            let window = format!(
                "epoch={} generation={} floor={} retention={} generations; rows={} (below floor={}, ahead of generation={})",
                health.epoch,
                health.generation,
                health.log_floor,
                health.retention_generations,
                health.rows_total,
                health.rows_below_floor,
                health.rows_ahead_of_generation,
            );
            if health.is_corrupt() {
                DoctorCheck::error(
                    "change-log-health",
                    "Change feed window is corrupted",
                    window,
                    "Rebuild the disposable index cache (the change log is a cache, RFC-0004 §4.7)"
                        .to_string(),
                )
            } else if health.retention_violated() {
                DoctorCheck::warn(
                    "change-log-health",
                    "Change-feed retention is below MIN_LOG_RETENTION; a budget-forced prune must have been counted",
                    window,
                )
            } else {
                DoctorCheck::ok(
                    "change-log-health",
                    "Change feed window and retention are sane",
                )
                .with_details(format!("{window}; {}", feed_counter_details(conn)))
            }
        }
        Err(error) => DoctorCheck::error(
            "change-log-health",
            "Could not read change-feed metadata",
            error,
            "Rebuild the disposable index cache".to_string(),
        ),
    }
}

fn resolver_counter_details(conn: &Connection) -> String {
    let keys = [
        flavite_index::schema::MetaKey::ResolverGenerationsSinceFull,
        flavite_index::schema::MetaKey::ResolverResolveFullTotal,
        flavite_index::schema::MetaKey::ResolverResolveTargetedTotal,
        flavite_index::schema::MetaKey::ResolverAffectedLinksLast,
        flavite_index::schema::MetaKey::ResolverIdConflictGroupUpdatesTotal,
    ];
    persisted_counter_details(conn, &keys)
}

fn feed_counter_details(conn: &Connection) -> String {
    let keys = [
        flavite_index::schema::MetaKey::ResolverApplyGenerationsTotal,
        flavite_index::schema::MetaKey::ResolverChangesRowsTotal,
    ];
    persisted_counter_details(conn, &keys)
}

fn persisted_counter_details(conn: &Connection, keys: &[flavite_index::schema::MetaKey]) -> String {
    keys.iter()
        .map(|key| {
            let value = flavite_index::schema::get_meta_u64(conn, *key)
                .ok()
                .flatten()
                .map_or_else(|| "not drained".to_owned(), |value| value.to_string());
            format!("{}={value}", key.as_str())
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The vault-local diagnostics directory (`.flavite/logs/`) used by the
/// rotating log and crash report.
#[must_use]
pub fn vault_log_dir(vault_root: &Path) -> PathBuf {
    vault_root.join(".flavite").join("logs")
}

fn observability_check(root: &Path) -> DoctorCheck {
    let dir = vault_log_dir(root);
    let log = dir.join("flavite.log");
    let crash = dir.join("crash-report.txt");
    if log.exists() {
        DoctorCheck::ok("observability", "Vault rotating log is available").with_details(format!(
            "Log: {}; last crash report: {}",
            log.display(),
            if crash.exists() { "present" } else { "none" }
        ))
    } else {
        DoctorCheck::warn(
            "observability",
            "Vault rotating log has not been created",
            format!("Expected {}", log.display()),
        )
    }
}

fn attachment_check(conn: Option<&Connection>) -> DoctorCheck {
    let Some(conn) = conn else {
        return DoctorCheck::warn(
            "attachments",
            "Attachment health",
            "Index database is unavailable",
        );
    };
    let result = conn.query_row(
        "SELECT count(*), sum(CASE WHEN hydrated = 0 THEN 1 ELSE 0 END), sum(CASE WHEN att_id NOT IN (SELECT dst_att FROM links WHERE dst_att IS NOT NULL) THEN 1 ELSE 0 END) FROM attachments",
        [],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?.unwrap_or(0), row.get::<_, Option<i64>>(2)?.unwrap_or(0))),
    );
    match result {
        Ok((total, unhydrated, orphans)) if unhydrated == 0 && orphans == 0 => DoctorCheck::ok(
            "attachments",
            "No orphaned attachments or unhydrated placeholders",
        )
        .with_details(format!(
            "{total} indexed attachment(s); 0 orphaned; 0 unhydrated"
        )),
        Ok((total, unhydrated, orphans)) => DoctorCheck::warn(
            "attachments",
            "Attachment health needs attention",
            format!("{total} indexed; {orphans} orphaned; {unhydrated} unhydrated placeholder(s)"),
        ),
        Err(error) => DoctorCheck::warn(
            "attachments",
            "Attachment health unavailable",
            error.to_string(),
        ),
    }
}

/// Locate the disposable SQLite cache for a vault, inside the vault:
/// `<vault>/.flavite/cache/v<major>/index.sqlite3` (self-contained vault).
#[must_use]
pub fn cache_db_path(vault_root: &std::path::Path, uuid: uuid::Uuid) -> PathBuf {
    vault_root
        .join(".flavite")
        .join("cache")
        .join(uuid.to_string())
        .join(format!("v{}", flavite_index::SCHEMA_MAJOR))
        .join("index.sqlite3")
}

fn sqlite_check(conn: Option<&Connection>, path: &Path) -> DoctorCheck {
    if !path.exists() {
        return DoctorCheck::ok(
            "sqlite_quick_check",
            "Index cache has not been created; no database to check",
        );
    }
    let Some(conn) = conn else {
        return DoctorCheck::error("sqlite_quick_check", "SQLite integrity check", format!("Cannot open cache database read-only: {}", path.display()), "Open the vault once to create its index; if this database should exist, restore or rebuild the cache".to_string());
    };
    match conn.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0)) {
        Ok(result) if result == "ok" => {
            DoctorCheck::ok("sqlite_quick_check", "SQLite quick_check passed")
        }
        Ok(result) => DoctorCheck::error(
            "sqlite_quick_check",
            "SQLite quick_check failed",
            result,
            "Close Flavite and rebuild the disposable index cache".to_string(),
        ),
        Err(e) => DoctorCheck::error(
            "sqlite_quick_check",
            "SQLite quick_check failed",
            e.to_string(),
            "Close Flavite and rebuild the disposable index cache".to_string(),
        ),
    }
}
/// Case-colliding path pairs recorded by the last scan (spec D-6,
/// `case_collisions` meta key). Collided notes are excluded from the
/// index until the vault owner renames one side of each pair.
fn case_collisions_check(conn: Option<&Connection>) -> DoctorCheck {
    let name = "case-collisions";
    let label = "Case-colliding paths";
    let Some(conn) = conn else {
        return DoctorCheck::error(
            name,
            label,
            "Index database unavailable",
            "Open the vault once or rebuild its cache",
        );
    };
    let stored: Option<String> = match conn.query_row(
        "SELECT value FROM meta WHERE key = 'case_collisions'",
        [],
        |row| row.get::<_, String>(0),
    ) {
        Ok(value) => Some(value),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(error) => {
            return DoctorCheck::error(
                name,
                label,
                error.to_string(),
                "Rebuild the disposable index cache",
            );
        }
    };
    let Some(stored) = stored else {
        return DoctorCheck::ok(name, "No case-colliding paths recorded by a scan");
    };
    match serde_json::from_str::<Vec<[String; 2]>>(&stored) {
        Ok(pairs) if pairs.is_empty() => {
            DoctorCheck::ok(name, "No case-colliding paths recorded by the last scan")
        }
        Ok(pairs) => {
            let shown: Vec<String> = pairs
                .iter()
                .take(10)
                .map(|[a, b]| format!("{a} ↔ {b}"))
                .collect();
            let mut details = format!(
                "{} case-colliding pair(s) excluded from the index: {}",
                pairs.len(),
                shown.join("; ")
            );
            if pairs.len() > shown.len() {
                details.push_str(&format!("; +{} more", pairs.len() - shown.len()));
            }
            DoctorCheck::warn(name, label, details)
                .with_fix("Rename one file in each pair so no two paths differ only by case")
        }
        Err(error) => DoctorCheck::error(
            name,
            label,
            format!("stored case-collision record is unreadable: {error}"),
            "Rebuild the disposable index cache",
        ),
    }
}

fn db_count_check(conn: Option<&Connection>, name: &str, sql: &str, label: &str) -> DoctorCheck {
    let Some(conn) = conn else {
        return DoctorCheck::error(
            name,
            label,
            "Index database unavailable".to_string(),
            "Open the vault once or rebuild its cache".to_string(),
        );
    };
    match conn.query_row(sql, [], |r| r.get::<_, i64>(0)) {
        Ok(0) => DoctorCheck::ok(name, format!("No {} found", label.to_lowercase())),
        Ok(n) => DoctorCheck::warn(name, label, format!("{n} found")),
        Err(e) => DoctorCheck::error(
            name,
            label,
            e.to_string(),
            "Rebuild the disposable index cache".to_string(),
        ),
    }
}

fn unresolved_links_check(conn: Option<&Connection>) -> DoctorCheck {
    let Some(conn) = conn else {
        return DoctorCheck::error(
            "broken_links",
            "Unresolved links",
            "Index database unavailable",
            "Open the vault once or rebuild its cache",
        );
    };
    match conn.query_row(
        "SELECT count(*) FROM links WHERE res_state='unresolved'",
        [],
        |row| row.get::<_, i64>(0),
    ) {
        Ok(count) => DoctorCheck::ok("broken_links", "Unresolved links are informational")
            .with_details(format!("{count} unresolved link(s)")),
        Err(error) => DoctorCheck::error(
            "broken_links",
            "Unresolved links",
            error.to_string(),
            "Rebuild the disposable index cache",
        ),
    }
}

fn duplicate_ids_check(conn: Option<&Connection>) -> DoctorCheck {
    let Some(conn) = conn else {
        return DoctorCheck::error(
            "duplicate_ids",
            "Stable ID check",
            "Index database unavailable".to_string(),
            "Open the vault once or rebuild its cache".to_string(),
        );
    };
    let total_notes = conn.query_row("SELECT count(*) FROM notes", [], |r| r.get::<_, i64>(0));
    let ids_present = conn.query_row("SELECT count(stable_id) FROM notes", [], |r| {
        r.get::<_, i64>(0)
    });
    if let (Ok(total), Ok(0)) = (total_notes, ids_present)
        && total > 0
    {
        return DoctorCheck::warn(
            "duplicate_ids",
            "Stable IDs are not yet extracted",
            format!(
                "{total} indexed note(s) have no stable_id value; duplicate detection becomes meaningful when extraction lands"
            ),
        );
    }
    let result = conn.query_row("SELECT count(*) FROM (SELECT stable_id_key FROM notes WHERE stable_id_key IS NOT NULL GROUP BY stable_id_key HAVING count(*) > 1)", [], |r| r.get::<_, i64>(0));
    match result {
        Ok(0) => DoctorCheck::ok("duplicate_ids", "No duplicate stable IDs"),
        Ok(n) => DoctorCheck::error(
            "duplicate_ids",
            "Duplicate stable IDs",
            format!("{n} duplicated IDs"),
            "Remint IDs on the non-winning notes",
        ),
        Err(e) => DoctorCheck::error(
            "duplicate_ids",
            "Stable ID check",
            e.to_string(),
            "Rebuild the disposable index cache".to_string(),
        ),
    }
}

fn sample_hash_check(conn: Option<&Connection>, root: &Path) -> DoctorCheck {
    let Some(conn) = conn else {
        return DoctorCheck::ok(
            "sample_hash_verification",
            "Index unavailable; no sample to verify",
        );
    };
    let mut stmt = match conn.prepare("SELECT path, content_hash FROM notes ORDER BY path LIMIT 10")
    {
        Ok(stmt) => stmt,
        Err(e) => {
            return DoctorCheck::error(
                "sample_hash_verification",
                "Sample hash verification",
                e.to_string(),
                "Rebuild the disposable index cache".to_string(),
            );
        }
    };
    let rows = match stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
    }) {
        Ok(rows) => rows,
        Err(e) => {
            return DoctorCheck::error(
                "sample_hash_verification",
                "Sample hash verification",
                e.to_string(),
                "Rebuild the disposable index cache".to_string(),
            );
        }
    };
    let mut checked = 0;
    let mut bad = Vec::new();
    for row in rows.flatten() {
        let (relative, expected) = row;
        let path = root.join(&relative);
        let Ok(real) = fs::canonicalize(&path) else {
            bad.push(format!("{relative} is missing"));
            continue;
        };
        if !real.starts_with(root) {
            bad.push(format!("{relative} resolves outside the vault"));
            continue;
        }
        match fs::read(real) {
            Ok(bytes) => {
                checked += 1;
                if blake3::hash(&bytes).as_bytes() != expected.as_slice() {
                    bad.push(format!("{relative} hash differs"));
                }
            }
            Err(e) => bad.push(format!("{relative}: {e}")),
        }
    }
    if bad.is_empty() {
        DoctorCheck::ok(
            "sample_hash_verification",
            format!("Verified {checked} indexed note(s)"),
        )
    } else {
        DoctorCheck::warn(
            "sample_hash_verification",
            "Indexed note samples differ from disk",
            bad.join(", "),
        )
    }
}

fn registry_check(root: &Path) -> DoctorCheck {
    let dir = root.join(".flavite").join("identity").join("vaults");
    let Ok(entries) = fs::read_dir(&dir) else {
        return DoctorCheck::ok("registry_records", "No vault registry records found");
    };
    let mut stale = Vec::new();
    let mut invalid = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "toml") {
            continue;
        }
        match fs::read_to_string(&path)
            .ok()
            .and_then(|s| toml::from_str::<flavite_vault::RegistryEntry>(&s).ok())
        {
            Some(record) if !Path::new(&record.root_path).exists() => stale.push(record.root_path),
            Some(_) => (),
            None => invalid.push(path.display().to_string()),
        }
    }
    if stale.is_empty() && invalid.is_empty() {
        DoctorCheck::ok(
            "registry_records",
            "Vault registry records point to existing vaults",
        )
    } else {
        stale.extend(invalid.into_iter().map(|p| format!("invalid record {p}")));
        DoctorCheck::warn(
            "registry_records",
            "Registry records without a readable vault",
            stale.join(", "),
        )
    }
}

fn orphan_socket_check(root: &Path) -> DoctorCheck {
    let dir = root.join(".flavite").join("identity").join("vaults");
    let Ok(entries) = fs::read_dir(&dir) else {
        return DoctorCheck::ok("orphan_instance_sockets", "No instance sockets found");
    };
    let orphans: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if !path.is_dir() {
                return None;
            }
            let socket = path.join("instance.ipc");
            (socket.exists() && !path.join("instance.lock").exists())
                .then(|| socket.display().to_string())
        })
        .collect();
    if orphans.is_empty() {
        DoctorCheck::ok(
            "orphan_instance_sockets",
            "No orphan instance sockets found",
        )
    } else {
        DoctorCheck::warn(
            "orphan_instance_sockets",
            "Instance socket without a lock",
            orphans.join(", "),
        )
    }
}
fn temp_check(root: &Path) -> DoctorCheck {
    let fs = OsFs::new();
    let mut found = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        if let Ok(entries) = list_orphan_temps(&fs, &dir) {
            found.extend(entries);
        }
        if let Ok(entries) = flavite_fs::Fs::read_dir(&fs, &dir) {
            for entry in entries {
                if entry.is_dir && !entry.is_symlink {
                    if entry.name != ".obsidian" {
                        dirs.push(entry.path);
                    }
                } else if entry.name.to_string_lossy().contains(".flavite-tmp.") {
                    found.push(entry.path);
                }
            }
        }
    }
    if found.is_empty() {
        DoctorCheck::ok("orphan_temp_files", "No orphan temporary files found")
    } else {
        DoctorCheck::warn(
            "orphan_temp_files",
            "Orphan temporary files",
            found
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", "),
        )
    }
}
fn journal_check(root: &Path) -> DoctorCheck {
    let dir = root.join(".flavite/journal");
    let Ok(entries) = fs::read_dir(&dir) else {
        return DoctorCheck::ok("pending_journals", "No pending journals found");
    };
    let paths: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    if paths.is_empty() {
        DoctorCheck::ok("pending_journals", "No pending journals found")
    } else {
        DoctorCheck::warn(
            "pending_journals",
            "Pending rename journals",
            format!(
                "{} journal file(s): {}",
                paths.len(),
                paths
                    .iter()
                    .map(|p| p.file_name().unwrap_or_default().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )
    }
}
fn collision_check(root: &Path) -> DoctorCheck {
    let mut nfc: HashMap<String, Vec<String>> = HashMap::new();
    let mut folded: HashMap<String, Vec<String>> = HashMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path
                .file_name()
                .is_some_and(|n| n == ".flavite" || n == ".obsidian")
            {
                continue;
            }
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(path.clone());
            }
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            use unicode_normalization::UnicodeNormalization;
            let normalized: String = rel.nfc().collect();
            nfc.entry(normalized.clone()).or_default().push(rel.clone());
            folded
                .entry(flavite_syntax::text::fold_key(&normalized))
                .or_default()
                .push(rel);
        }
    }
    let nfc_groups: Vec<_> = nfc.into_values().filter(|v| v.len() > 1).collect();
    let case_groups: Vec<_> = folded
        .into_values()
        .filter(|v| v.len() > 1 && v.iter().collect::<std::collections::HashSet<_>>().len() > 1)
        .collect();
    let total = nfc_groups.len() + case_groups.len();
    if total == 0 {
        DoctorCheck::ok("nfc_collisions", "No NFC or case-folding path collisions")
    } else {
        let mut details = Vec::new();
        for g in nfc_groups {
            details.push(format!("NFC: {}", g.join(" <> ")));
        }
        for g in case_groups {
            details.push(format!("Case: {}", g.join(" <> ")));
        }
        DoctorCheck::warn(
            "nfc_collisions",
            "Path collisions detected",
            details.join("; "),
        )
    }
}
fn history_check(root: &Path) -> DoctorCheck {
    let path = root.join(".flavite").join("history");
    let bytes = tree_size(&path);
    let snapshots = tree_file_count(&path);
    const LIMIT: u64 = 1024 * 1024 * 1024;
    if bytes <= LIMIT {
        DoctorCheck::ok(
            "history_size",
            format!(
                "History store is {bytes} bytes across {snapshots} snapshot file(s) (1 GiB cap)"
            ),
        )
    } else {
        DoctorCheck::error(
            "history_size",
            "History store exceeds its cap",
            format!("{bytes} bytes; cap is {LIMIT}"),
            "Review history retention and remove old snapshots through the history manager"
                .to_string(),
        )
    }
}

fn tree_file_count(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| {
            let child = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                tree_file_count(&child)
            } else {
                1
            }
        })
        .sum()
}

fn runtime_counters_check(conn: Option<&Connection>) -> DoctorCheck {
    let Some(conn) = conn else {
        return DoctorCheck::warn(
            "runtime_counters",
            "Persisted runtime counters",
            "Index cache is unavailable",
        );
    };
    let counters = [
        flavite_index::schema::MetaKey::AutosaveFailuresTotal,
        flavite_index::schema::MetaKey::DriftFoundTotal,
        flavite_index::schema::MetaKey::RenameItemsSkippedTotal,
    ];
    let values = counters
        .iter()
        .map(|key| {
            let value = flavite_index::schema::get_meta(conn, *key)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("{} is missing from index metadata", key.as_str()))?;
            let parsed = value
                .parse::<u64>()
                .map_err(|error| format!("{} is invalid: {error}", key.as_str()))?;
            Ok(format!("{}={parsed}", key.as_str()))
        })
        .collect::<Result<Vec<_>, String>>();
    match values {
        Ok(values) => DoctorCheck::ok(
            "runtime_counters",
            "Persisted autosave, reconcile, and rename counters",
        )
        .with_details(values.join("; ")),
        Err(error) => DoctorCheck::warn(
            "runtime_counters",
            "Persisted runtime counters unavailable",
            error,
        ),
    }
}

fn watcher_health_check(conn: Option<&Connection>) -> DoctorCheck {
    let Some(conn) = conn else {
        return DoctorCheck::warn(
            "watcher_health",
            "Filesystem watcher health",
            "Index cache is unavailable",
        );
    };
    match flavite_index::schema::get_meta(conn, flavite_index::schema::MetaKey::WatcherConnected) {
        Ok(Some(value)) if value == "true" => {
            DoctorCheck::ok("watcher_health", "Filesystem watcher is connected")
        }
        Ok(Some(value)) if value == "disabled" => DoctorCheck::ok(
            "watcher_health",
            "Filesystem watcher is disabled by configuration",
        ),
        Ok(Some(value)) if value == "false" => DoctorCheck::warn(
            "watcher_health",
            "Filesystem watcher is disconnected",
            "A full verification is scheduled; inspect watcher availability",
        ),
        Ok(Some(value)) => DoctorCheck::warn(
            "watcher_health",
            "Filesystem watcher status is unknown",
            format!("Unexpected watcher_connected value: {value}"),
        ),
        Ok(None) => DoctorCheck::warn(
            "watcher_health",
            "Filesystem watcher status unavailable",
            "watcher_connected is missing from index metadata",
        ),
        Err(error) => DoctorCheck::warn(
            "watcher_health",
            "Filesystem watcher status unavailable",
            error.to_string(),
        ),
    }
}
fn tree_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| {
            let p = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                tree_size(&p)
            } else {
                e.metadata().map(|m| m.len()).unwrap_or(0)
            }
        })
        .sum()
}

/// Run doctor checks on a vault.
///
/// This is a convenience function that creates a checker and runs all checks.
pub fn run_doctor(vault: ApiVaultRef) -> DoctorReport {
    let checker = DoctorChecker::new(vault);
    checker.run()
}

/// Resolve the vault's persisted/registered identity and hold its root and
/// instance guards while running diagnostics, without opening the writable
/// index actor or reconciling the vault.
/// Enumerate durable replacement operations (RFC-0006 S08/§6.8):
/// inspection-only, never printing keys or content. Quarantined (corrupt/
/// unknown) operations are flagged, never guessed as empty.
fn scan_operations(root: &Path) -> Vec<DoctorOperation> {
    let base = root.join(".flavite").join("operations").join("replace");
    let Ok(entries) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut operations = Vec::new();
    for entry in entries.flatten() {
        if !entry.path().is_dir() {
            continue;
        }
        let Ok(job_id) = entry.file_name().into_string() else {
            continue;
        };
        if job_id.len() != 32 || !job_id.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let dir = entry.path();
        let manifest_ok = std::fs::read(dir.join("manifest.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|value| {
                value.get("schema").and_then(serde_json::Value::as_u64) == Some(1)
            });
        let selection_present = dir.join("selection.bin").is_file();
        let record_count = std::fs::read_dir(dir.join("records"))
            .ok()
            .map(|records| records.flatten().count() as u64)
            .unwrap_or(0);
        // The high-water head lives in the vault now (`.flavite/operations/`).
        let head_present = root
            .join(".flavite")
            .join("operations")
            .join(format!("{job_id}.head"))
            .is_file();
        let quarantine = !manifest_ok || (record_count > 0 && !head_present);
        operations.push(DoctorOperation {
            job_id,
            manifest_ok,
            selection_present,
            record_count,
            head_present,
            quarantine,
        });
    }
    operations.sort_by(|a, b| a.job_id.cmp(&b.job_id));
    operations
}

pub fn run_doctor_root(root: PathBuf) -> Result<DoctorReport, String> {
    let fs = OsFs::new();
    let root = std::fs::canonicalize(&root).map_err(|e| e.to_string())?;
    if !root.is_dir() {
        return Err(format!("{} is not a vault directory", root.display()));
    }
    let identity = flavite_vault::IdentityManager::open(&fs, root)
        .map_err(|e| format!("Cannot acquire vault identity/instance lock: {e}"))?;
    let vault_ref = ApiVaultRef::new(identity.identity().uuid, identity.identity().root.clone());
    let operations = scan_operations(&identity.identity().root);
    let mut report = DoctorChecker::new(vault_ref).run();
    report.operations = operations;
    drop(identity);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use uuid::Uuid;

    #[test]
    fn case_collisions_check_reads_meta_record() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)")
            .unwrap();
        // No record yet: clean.
        let check = case_collisions_check(Some(&conn));
        assert!(check.is_ok(), "missing meta must read clean: {check:?}");

        conn.execute(
            "INSERT INTO meta VALUES ('case_collisions', ?1)",
            rusqlite::params![r#"[["Notes/A.md","notes/a.md"],["B.md","b.md"]]"#],
        )
        .unwrap();
        let check = case_collisions_check(Some(&conn));
        assert_eq!(check.name, "case-collisions");
        assert_eq!(check.status, CheckStatus::Warning);
        let details = check.details.expect("warning carries details");
        assert!(details.contains("Notes/A.md"), "details: {details}");
        assert!(details.contains("2 case-colliding"), "details: {details}");
        assert!(check.fix.is_some(), "warning carries a fix suggestion");
    }

    #[test]
    fn doctor_check_creation() {
        let check = DoctorCheck::ok("test", "Test check");
        assert!(check.is_ok());
        assert!(!check.has_issues());

        let check = DoctorCheck::warn("test", "Test check", "warning");
        assert!(!check.is_ok());
        assert!(check.has_issues());

        let check = DoctorCheck::error("test", "Test check", "error", "fix");
        assert!(!check.is_ok());
        assert!(check.has_issues());
    }

    #[test]
    fn doctor_report_basic() {
        let vault_ref = ApiVaultRef::new(Uuid::new_v4(), PathBuf::from("/test"));
        let mut report = DoctorReport::new(vault_ref);

        report.add_check(DoctorCheck::ok("test1", "First check"));
        report.add_check(DoctorCheck::ok("test2", "Second check"));

        assert_eq!(report.checks.len(), 2);
        assert_eq!(report.summary.ok_count, 2);
        assert!(report.is_healthy());
        assert_eq!(report.status(), CheckStatus::Ok);
        // Durability tier (spec D-5): platform-derived and serialized.
        let expected_tier = if cfg!(windows) {
            "metadata-journaled-windows"
        } else {
            "full"
        };
        assert_eq!(report.durability_tier, expected_tier);
        let json = serde_json::to_value(&report).expect("report serializes");
        assert_eq!(json["durability_tier"], expected_tier);
    }

    #[test]
    fn doctor_report_with_errors() {
        let vault_ref = ApiVaultRef::new(Uuid::new_v4(), PathBuf::from("/test"));
        let mut report = DoctorReport::new(vault_ref);

        report.add_check(DoctorCheck::ok("test1", "First check"));
        report.add_check(DoctorCheck::error(
            "test2",
            "Second check",
            "Failed",
            "Fix it",
        ));

        assert_eq!(report.checks.len(), 2);
        assert_eq!(report.summary.error_count, 1);
        assert!(!report.is_healthy());
        assert_eq!(report.status(), CheckStatus::Error);
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, ApiVaultRef) {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".flavite/journal")).unwrap();
        let db = root.path().join("index.sqlite3");
        flavite_index::open_or_init(&db).unwrap();
        let vault = ApiVaultRef::new(Uuid::new_v4(), root.path().to_path_buf());
        (root, db, vault)
    }

    fn check(checker: &DoctorChecker, name: &str) -> DoctorCheck {
        checker
            .run()
            .checks
            .into_iter()
            .find(|c| c.name == name)
            .unwrap()
    }

    #[test]
    fn corruption_is_reported_by_quick_check() {
        let (root, db, vault) = fixture();
        std::fs::write(&db, b"not a sqlite database").unwrap();
        let c = DoctorChecker::with_db_path(vault, db);
        assert!(check(&c, "sqlite_quick_check").has_issues());
        drop(root);
    }

    #[test]
    fn unresolved_and_ambiguous_links_are_counted() {
        let (_root, db, vault) = fixture();
        let conn = Connection::open(&db).unwrap();
        conn.execute("INSERT INTO notes(path,path_native,path_key,stem_key,title,content_hash,size,mtime_ns,scan_ns,generation) VALUES('a.md',X'61','a','a','a',X'00',0,0,0,0)", []).unwrap();
        conn.execute("INSERT INTO links(src,ord,kind,dst_raw,target_key,span_start,span_end,res_state) VALUES(1,0,'link','lost','lost',0,0,'unresolved')", []).unwrap();
        conn.execute("INSERT INTO links(src,ord,kind,dst_raw,target_key,span_start,span_end,res_state) VALUES(1,1,'link','maybe','maybe',0,0,'ambiguous')", []).unwrap();
        drop(conn);
        let c = DoctorChecker::with_db_path(vault, db);
        assert!(check(&c, "broken_links").is_ok());
        assert!(check(&c, "ambiguous_links").has_issues());
    }

    /// RFC-0004 S6 (AC-10): `graph-mirror-parity` delegates to the live
    /// service mirror — OK on a healthy mirror, a finding once an
    /// out-of-band write drifts the database away from the feed-derived
    /// state. The check never repairs; the service guard does.
    #[test]
    fn graph_mirror_parity_check_delegates_and_flips_on_seeded_drift() {
        use crate::graph_service::GraphService;
        use std::sync::Arc;
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("index.sqlite3");
        drop(flavite_index::open_or_init(&db).unwrap());
        let mut actor = flavite_index::IndexActor::new(&db, 1).unwrap();
        actor
            .apply_saved_note(b"a.md", "a.md", b"# A links [[b]]", 1, 1)
            .unwrap();
        actor
            .apply_saved_note(b"b.md", "b.md", b"# B", 2, 2)
            .unwrap();
        let service = GraphService::start(db.clone());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if service
                .frame()
                .is_some_and(|frame| frame.publication().generation >= 2)
            {
                break;
            }
            service.reevaluate();
            assert!(
                std::time::Instant::now() < deadline,
                "graph service did not catch up: {:?}",
                service.status()
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let vault = ApiVaultRef::new(Uuid::new_v4(), root.path().to_path_buf());
        let checker =
            DoctorChecker::with_db_path(vault, db.clone()).with_graph(Arc::clone(&service));
        assert!(
            check(&checker, "graph-mirror-parity").is_ok(),
            "healthy mirror must pass the delegated comparison"
        );

        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE notes SET title='drifted' WHERE path_native=?1",
            [b"b.md".as_slice()],
        )
        .unwrap();
        drop(conn);
        let finding = check(&checker, "graph-mirror-parity");
        assert!(
            finding.has_issues(),
            "the seeded drift must flip the check: {finding:?}"
        );
        service.shutdown();
    }

    #[test]
    fn runtime_counters_and_watcher_health_read_persisted_meta() {
        let (_root, db, vault) = fixture();
        let conn = Connection::open(&db).unwrap();
        for (key, value) in [
            (flavite_index::schema::MetaKey::AutosaveFailuresTotal, "4"),
            (flavite_index::schema::MetaKey::DriftFoundTotal, "7"),
            (flavite_index::schema::MetaKey::RenameItemsSkippedTotal, "2"),
            (flavite_index::schema::MetaKey::WatcherConnected, "true"),
        ] {
            flavite_index::schema::set_meta(&conn, key, value).unwrap();
        }
        drop(conn);
        let checker = DoctorChecker::with_db_path(vault, db);
        let counters = check(&checker, "runtime_counters");
        assert!(counters.is_ok());
        let details = counters.details.unwrap();
        assert!(details.contains("autosave.failures_total=4"));
        assert!(details.contains(&format!(
            "{}=7",
            flavite_index::schema::MetaKey::DriftFoundTotal.as_str()
        )));
        assert!(details.contains("rename.items_skipped_total=2"));
        assert!(check(&checker, "watcher_health").is_ok());
    }

    #[test]
    fn changed_disk_note_is_reported_by_sample_hash_check() {
        let (root, db, vault) = fixture();
        std::fs::write(root.path().join("sample.md"), b"current bytes").unwrap();
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO notes(path,path_native,path_key,stem_key,title,content_hash,size,mtime_ns,scan_ns,generation) VALUES('sample.md',X'73616d706c65','sample.md','sample','sample',?1,13,0,0,0)",
            [blake3::hash(b"indexed bytes").as_bytes()],
        ).unwrap();
        drop(conn);
        let checker = DoctorChecker::with_db_path(vault, db);
        assert!(check(&checker, "sample_hash_verification").has_issues());
    }

    #[test]
    fn duplicate_ids_temps_journals_and_collisions_are_reported() {
        let (root, db, vault) = fixture();
        let conn = Connection::open(&db).unwrap();
        for (id, path) in [(1, "a.md"), (2, "b.md")] {
            conn.execute("INSERT INTO notes(note_id,path,path_native,path_key,stem_key,title,stable_id,stable_id_key,content_hash,size,mtime_ns,scan_ns,generation) VALUES(?1,?2,?2,?2,?2,?2,'same','same',X'00',0,0,0,0)", (id,path)).unwrap();
        }
        drop(conn);
        std::fs::write(root.path().join(".note.md.flavite-tmp.xyz"), b"tmp").unwrap();
        std::fs::write(
            root.path().join(".flavite/journal/txn.json"),
            b"{\"state\":\"applying\"}",
        )
        .unwrap();
        std::fs::write(root.path().join("Readme.md"), b"a").unwrap();
        std::fs::write(root.path().join("README.md"), b"b").unwrap();
        let c = DoctorChecker::with_db_path(vault, db);
        for name in [
            "duplicate_ids",
            "orphan_temp_files",
            "pending_journals",
            "nfc_collisions",
        ] {
            assert!(check(&c, name).has_issues(), "{name}");
        }
    }

    #[test]
    fn healthy_fixture_and_json_shape() {
        let (_root, db, vault) = fixture();
        let report = DoctorChecker::with_db_path(vault, db).run();
        assert!(report.is_healthy());
        let value = serde_json::to_value(report).unwrap();
        for c in value["checks"].as_array().unwrap() {
            for field in ["name", "status", "details", "fix"] {
                assert!(c.get(field).is_some(), "missing {field}");
            }
        }
    }

    /// Index a consistent two-note vault (B links to A) so the parity
    /// walk has real, correctly-resolved rows to verify.
    fn indexed_fixture() -> (tempfile::TempDir, PathBuf, ApiVaultRef) {
        let (root, db, vault) = fixture();
        {
            let mut actor = flavite_index::IndexActor::new(&db, 1).unwrap();
            actor
                .apply_saved_note(b"a.md", "a.md", b"# Alpha target", 1, 1)
                .unwrap();
            actor
                .apply_saved_note(b"b.md", "b.md", b"See [[a]]", 2, 2)
                .unwrap();
        }
        (root, db, vault)
    }

    #[test]
    fn resolver_parity_and_change_log_health_pass_on_healthy_index() {
        let (_root, db, vault) = indexed_fixture();
        let checker = DoctorChecker::with_db_path(vault, db);
        let parity = check(&checker, "resolver-parity");
        assert!(parity.is_ok(), "parity: {:?}", parity.details);
        let health = check(&checker, "change-log-health");
        assert!(health.is_ok(), "health: {:?}", health.details);
        // §6.7 counters surface through the meta rows; the vault actor
        // drains live values (proven by `verify_reconcile_forces_the_resolver_backstop`),
        // while `create_schema` seeds zeros the doctor must read cleanly.
        let details = parity.details.unwrap();
        assert!(details.contains("resolver.resolve_full_total=0"));
        assert!(details.contains("resolver.resolve_targeted_total=0"));
        assert!(details.contains("resolver.generations_since_full=0"));
        let health_details = health.details.unwrap();
        assert!(health_details.contains("resolver.apply_generations_total=0"));
        assert!(health_details.contains("resolver.changes_rows_total=0"));
    }

    #[test]
    fn seeded_link_drift_flips_resolver_parity() {
        let (_root, db, vault) = indexed_fixture();
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "UPDATE links SET res_state='ambiguous' WHERE res_state='resolved'",
                [],
            )
            .unwrap();
        }
        let checker = DoctorChecker::with_db_path(vault, db);
        let parity = check(&checker, "resolver-parity");
        assert!(parity.has_issues());
        let details = parity.details.unwrap();
        assert!(
            details.contains("1 mismatching link row"),
            "expected exactly one reported drift: {details}"
        );
        assert!(parity.fix.unwrap().contains("verify"));
    }

    #[test]
    fn seeded_log_floor_violations_flip_change_log_health() {
        // Window sanity: a floor ahead of the current generation is corruption.
        let (_root, db, vault) = indexed_fixture();
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute("UPDATE meta SET value='999999' WHERE key='log_floor'", [])
                .unwrap();
        }
        let checker = DoctorChecker::with_db_path(vault, db);
        let health = check(&checker, "change-log-health");
        assert!(health.has_issues());
        assert_eq!(health.status, CheckStatus::Error);

        // Retention contract: with a long log, a floor that keeps fewer
        // than MIN_LOG_RETENTION generations surfaces as a finding (§4.3).
        let (_root2, db2, vault2) = fixture();
        {
            let conn = Connection::open(&db2).unwrap();
            let top: u64 = flavite_index::MIN_LOG_RETENTION + 1000;
            for generation in 1..=top {
                conn.execute(
                    "INSERT INTO changes(generation,kind,entity_id) VALUES(?1,'note',?2)",
                    rusqlite::params![i64::try_from(generation).unwrap(), 1_i64],
                )
                .unwrap();
            }
            conn.execute(
                "UPDATE meta SET value=?1 WHERE key='generation'",
                [top.to_string()],
            )
            .unwrap();
            // Legal-looking prune depth (retention 10) without the budget
            // counters a forced advance must have counted.
            conn.execute("UPDATE meta SET value='4990' WHERE key='log_floor'", [])
                .unwrap();
            conn.execute("DELETE FROM changes WHERE generation < 4990", [])
                .unwrap();
        }
        let checker2 = DoctorChecker::with_db_path(vault2, db2);
        let retention = check(&checker2, "change-log-health");
        assert!(retention.has_issues());
        assert_eq!(retention.status, CheckStatus::Warning);
    }
}
