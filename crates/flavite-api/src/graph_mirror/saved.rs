use super::diff::{diff_edge_list, diff_metadata, diff_occurrences};
use super::*;

/// The graph bridge's note row shape — `read_current`'s exact columns.
pub(super) const NOTE_POINT_READ: &str =
    "SELECT note_id, path, path_native, title, stable_id, id_conflict FROM notes WHERE note_id=?1";
pub(super) const ATTACHMENT_POINT_READ: &str =
    "SELECT att_id, path, path_native FROM attachments WHERE att_id=?1";
pub(super) const LINKS_BY_SRC: &str = "SELECT l.src, l.kind, l.dst_note, l.dst_att, l.dst_raw, l.span_start, l.span_end, n.content_hash FROM links l JOIN notes n ON n.note_id = l.src WHERE l.src = ?1 ORDER BY l.ord";
pub(super) const TAGS_BY_NOTE: &str = "SELECT tag FROM tags WHERE note_id=?1";
pub(super) const PROPERTIES_BY_NOTE: &str =
    "SELECT key, vtype, v_text, v_num FROM properties WHERE note_id=?1 ORDER BY key, ord";

pub(super) struct NoteRow {
    id: i64,
    path: String,
    path_native: Vec<u8>,
    title: String,
    stable_id: Option<String>,
    id_conflict: bool,
}

impl NoteRow {
    pub(super) fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            path: row.get(1)?,
            path_native: row.get(2)?,
            title: row.get(3)?,
            stable_id: row.get(4)?,
            id_conflict: row.get::<_, i64>(5)? != 0,
        })
    }

    /// The exact `read_current` note record construction.
    pub(super) fn record(&self) -> GraphNodeRecord {
        GraphNodeRecord::note(
            node_row_id(self.id),
            self.path.clone(),
            self.path_native.clone(),
            self.title.clone(),
            self.stable_id.clone(),
            self.id_conflict,
        )
    }
}

pub(super) struct AttachmentRow {
    id: i64,
    path: String,
    path_native: Vec<u8>,
}

impl AttachmentRow {
    pub(super) fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            path: row.get(1)?,
            path_native: row.get(2)?,
        })
    }

    /// The exact `read_current` attachment record construction.
    pub(super) fn record(&self) -> GraphNodeRecord {
        GraphNodeRecord::attachment(
            node_row_id(self.id),
            self.path.clone(),
            self.path_native.clone(),
        )
    }
}

pub(super) struct LinkRow {
    pub(super) kind: String,
    pub(super) dst_note: Option<i64>,
    pub(super) dst_att: Option<i64>,
    pub(super) dst_raw: String,
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) content_hash: Vec<u8>,
}

pub(super) fn read_links(
    link_stmt: &mut rusqlite::Statement<'_>,
    id: i64,
) -> Result<Vec<LinkRow>, String> {
    link_stmt
        .query_map([id], |row| {
            Ok(LinkRow {
                kind: row.get(1)?,
                dst_note: row.get(2)?,
                dst_att: row.get(3)?,
                dst_raw: row.get(4)?,
                start: row.get::<_, i64>(5)? as usize,
                end: row.get::<_, i64>(6)? as usize,
                content_hash: row.get(7)?,
            })
        })
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<LinkRow>, _>>()
        .map_err(|error| error.to_string())
}

/// Tags + properties for exactly one note, shaped identically to the
/// `saved_metadata` scan.
pub(super) fn read_note_metadata(
    tag_stmt: &mut rusqlite::Statement<'_>,
    property_stmt: &mut rusqlite::Statement<'_>,
    id: i64,
) -> Result<NoteMetadata, String> {
    let tags = tag_stmt
        .query_map([id], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?
        .collect::<Result<BTreeSet<String>, _>>()
        .map_err(|error| error.to_string())?;
    let mut properties: BTreeMap<String, Vec<flavite_graph::PropertyValue>> = BTreeMap::new();
    {
        let rows = property_stmt
            .query_map([id], |row| {
                let kind: String = row.get(1)?;
                let text: Option<String> = row.get(2)?;
                let number: Option<f64> = row.get(3)?;
                Ok((
                    row.get::<_, String>(0)?,
                    property_value(&kind, text, number),
                ))
            })
            .map_err(|error| error.to_string())?;
        for row in rows {
            let (key, value) = row.map_err(|error| error.to_string())?;
            properties.entry(key).or_default().push(value);
        }
    }
    Ok(NoteMetadata { tags, properties })
}

pub(super) fn property_value(
    kind: &str,
    text: Option<String>,
    number: Option<f64>,
) -> flavite_graph::PropertyValue {
    use flavite_graph::PropertyValue;
    match kind {
        "num" => PropertyValue::Number(number.map(|n| n.to_string()).unwrap_or_default()),
        "bool" => PropertyValue::Bool(number == Some(1.0) || text.as_deref() == Some("true")),
        "date" => PropertyValue::Date(text.unwrap_or_default()),
        "datetime" => PropertyValue::DateTime(text.unwrap_or_default()),
        "null" => PropertyValue::Null,
        _ => PropertyValue::Text(text.unwrap_or_default()),
    }
}

/// RFC-0005 §7 identity helper — one sentinel policy for every row id
///
/// Note and attachment ids are ROWID-allocated positive integers
/// (`note_id`/`att_id` are `INTEGER PRIMARY KEY`); a negative id cannot
/// exist in a database this writer created. The 0 sentinel is therefore
/// unreachable and exists only to keep the conversion total: a corrupt
/// negative row id collapses to node 0 rather than panicking the pump,
/// and the parity guard still surfaces the drift against the full truth.
/// One policy, written once — the former scattered
/// `u64::try_from(..).unwrap_or(0)` expressions were this same rule
/// repeated per call site.
#[inline]
pub(crate) fn node_row_id(id: i64) -> u64 {
    u64::try_from(id).unwrap_or(0)
}

/// The [`NodeId`] of a note row (first call shape; sentinel policy in
/// [`node_row_id`]).
#[inline]
pub(crate) fn node_id_of(id: i64) -> NodeId {
    NodeId::note(node_row_id(id))
}

/// The [`NodeId`] of an attachment row (second call shape over the same
/// policy, RFC-0005 §7).
#[inline]
pub(crate) fn attachment_id_of(id: i64) -> NodeId {
    NodeId::attachment(node_row_id(id))
}

/// The row-id side of a [`NodeId`] (the mirror's per-source keying and
/// [`crate::graph_projection::OccurrenceSet`]'s dirty-source skip set share
/// one conversion policy).
#[inline]
pub(crate) fn node_id_entity(id: NodeId) -> i64 {
    i64::try_from(id.id).unwrap_or(-1)
}

/// Derive the per-source unresolved inputs from the canonical unresolved
/// occurrence section.
pub(super) fn unresolved_by_source(
    section: &[LinkOccurrence],
) -> BTreeMap<i64, Vec<UnresolvedOcc>> {
    let mut map: BTreeMap<i64, Vec<UnresolvedOcc>> = BTreeMap::new();
    for occurrence in section {
        map.entry(node_id_entity(occurrence.edge.from))
            .or_default()
            .push(UnresolvedOcc {
                raw: occurrence.target_raw.clone(),
                start: occurrence.start,
                end: occurrence.end,
                kind: occurrence.edge.kind,
            });
    }
    map
}

/// Derive the per-source provenance hash from the canonical occurrence
/// vector (every section shares the source row's `content_hash`).
pub(super) fn source_hashes(occurrences: &[LinkOccurrence]) -> BTreeMap<i64, Vec<u8>> {
    let mut map: BTreeMap<i64, Vec<u8>> = BTreeMap::new();
    for occurrence in occurrences {
        if let OccurrenceSource::Saved { content_hash } = &occurrence.source {
            map.entry(node_id_entity(occurrence.edge.from))
                .or_insert_with(|| content_hash.clone());
        }
    }
    map
}

/// The bridge's native-path decoding, verbatim from the pre-S6 `build`
/// step: session-backed keys only, exact vault-relative components, and
/// the same typed refusals. Applied per-entity on the delta path and to
/// the complete batch on the full path, so both producers' records are
/// decoded identically.
pub(super) fn decode_records(
    session: Option<&Session>,
    records: &mut [GraphNodeRecord],
) -> Result<(), String> {
    let Some(session) = session else {
        return Ok(());
    };
    if records.is_empty() {
        // Never pay a vault-actor round-trip for nothing.
        return Ok(());
    }
    let decoded =
        session.decode_graph_paths(records.iter().map(|n| n.path_native.clone()).collect())?;
    if decoded.len() != records.len() {
        return Err("graph native path catalog is incomplete".into());
    }
    for (record, native) in records.iter_mut().zip(decoded) {
        if native.is_absolute()
            || native
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err("graph native path is outside the vault".into());
        }
        record.native_path = native;
    }
    Ok(())
}

/// The unresolved identity derivation, shared by the mirror and the
/// projection overlay so both produce the same ids and records.
pub(super) fn unresolved_id_for(raw: &str) -> u64 {
    let key = flavite_syntax::text::fold_key(raw);
    let hash = blake3::hash(key.as_bytes());
    u64::from_le_bytes(hash.as_bytes()[..8].try_into().expect("hash prefix"))
}

pub(super) fn unresolved_record(id: u64, raw: &str) -> GraphNodeRecord {
    let mut record = GraphNodeRecord::note(
        id,
        "",
        Vec::new(),
        format!("[[{raw}]] (unresolved)"),
        None,
        false,
    );
    record.id = NodeId::unresolved(id);
    record
}

/// The unresolved identity guard the projection overlay uses for buffer
/// targets (`graph_projection::build`, moved here so the mirror splices,
/// the full pipeline, and the overlay share one derivation): the same
/// `blake3`-prefix ids and the same collision refusal, pre-S6 verbatim.
pub(crate) fn unresolved_node(
    batch: &mut GraphBatch,
    ids: &mut BTreeMap<u64, String>,
    raw: &str,
) -> Result<NodeId, String> {
    let key = flavite_syntax::text::fold_key(raw);
    let id = unresolved_id_for(raw);
    if let Some(previous) = ids.get(&id) {
        if previous != &key {
            return Err("Unresolved target identity collision; edit the source".into());
        }
        return Ok(NodeId::unresolved(id));
    }
    ids.insert(id, key);
    batch.nodes.push(unresolved_record(id, raw));
    Ok(NodeId::unresolved(id))
}

// ---------------------------------------------------------------------------
// Full pipeline — the AC-3 oracle and the §6.5.2 reset path
// ---------------------------------------------------------------------------

/// The complete saved view at the current index version: `read_current`
/// (reused verbatim), the same native-path decoding the pre-S6 bridge
/// applied, the same occurrence scans, and the same metadata read. This is
/// the equivalence oracle and the rebuild path in one function — which is
/// the parity guarantee made structural, not just tested.
///
/// # Errors
/// Returns the failure text when the transaction or any scan fails.
pub fn full_saved_graph(
    conn: &Connection,
    session: Option<&Session>,
) -> Result<SavedGraph, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    let version = ChangeLogReader::current_cursor(&tx)?;
    let mut saved = crate::graph_service::read_current(&tx, version.epoch, version.generation)
        .map_err(|_| "cannot read graph base")?;
    decode_records(session, &mut saved.nodes)?;
    let mut effective = saved.clone();
    let mut occurrences = saved_occurrences(&tx, &saved)?;
    let mut unresolved_ids = BTreeMap::new();
    add_saved_unresolved(&tx, &mut effective, &mut occurrences, &mut unresolved_ids)?;
    let metadata = saved_metadata(&tx)?;
    tx.commit().map_err(|error| error.to_string())?;
    let mut unresolved_nodes: Vec<GraphNodeRecord> = effective
        .nodes
        .iter()
        .filter(|node| node.id.kind == NodeKind::Unresolved)
        .cloned()
        .collect();
    unresolved_nodes.sort_by_key(|record| record.id);
    let mut unresolved_edges: Vec<GraphEdgeRecord> = effective
        .edges
        .iter()
        .filter(|edge| edge.to.kind == NodeKind::Unresolved)
        .copied()
        .collect();
    unresolved_edges.sort();
    unresolved_edges.dedup();
    Ok(SavedGraph {
        version,
        saved: Arc::new(saved),
        unresolved_nodes,
        unresolved_edges,
        occurrences: Arc::from(occurrences),
        metadata: Arc::new(metadata),
        unresolved_keys: unresolved_ids,
    })
}

/// Saved resolved occurrences — the pre-S6 `graph_projection` scan with one
/// deliberate improvement: the per-row source lookup uses an id → path
/// index instead of the original linear `batch.nodes.iter().find(...)`
/// (O(occurrences) not O(occurrences × vault); node ids are unique and
/// every source is a note, so the located value is identical). Reused
/// verbatim otherwise so the reset path and the parity oracle stay exact.
pub(super) fn saved_occurrences(
    conn: &Connection,
    batch: &GraphBatch,
) -> Result<Vec<LinkOccurrence>, String> {
    let source_paths: BTreeMap<i64, PathBuf> = batch
        .nodes
        .iter()
        .filter(|node| node.id.kind == NodeKind::Note)
        .map(|node| (node_id_entity(node.id), node.native_path.clone()))
        .collect();
    let mut stmt = conn.prepare("SELECT l.src,l.kind,l.dst_note,l.dst_att,l.span_start,l.span_end,l.dst_raw,n.content_hash FROM links l JOIN notes n ON n.note_id=l.src WHERE l.dst_note IS NOT NULL OR l.dst_att IS NOT NULL ORDER BY l.src,l.ord").map_err(|_| "cannot read occurrences")?;
    stmt.query_map([], |r| {
        let from = NodeId::note(r.get::<_, i64>(0)? as u64);
        let note: Option<i64> = r.get(2)?;
        let att: Option<i64> = r.get(3)?;
        Ok(LinkOccurrence {
            edge: GraphEdgeRecord {
                from,
                to: note.map_or_else(
                    || NodeId::attachment(att.expect("resolved occurrence") as u64),
                    |id| NodeId::note(id as u64),
                ),
                kind: if r.get::<_, String>(1)? == "link" {
                    EdgeKind::Link
                } else {
                    EdgeKind::Embed
                },
            },
            source_path: source_paths
                .get(&node_id_entity(from))
                .cloned()
                .unwrap_or_default(),
            source: OccurrenceSource::Saved {
                content_hash: r.get(7)?,
            },
            start: r.get::<_, i64>(4)? as usize,
            end: r.get::<_, i64>(5)? as usize,
            target_raw: r.get(6)?,
        })
    })
    .map_err(|_| "cannot read occurrences")?
    .collect::<Result<_, _>>()
    .map_err(|_| "invalid occurrence record".into())
}

/// Saved unresolved targets — the pre-S6 `graph_projection` scan, moved
/// with the same source-path index improvement as [`saved_occurrences`]
/// (identical located values: every source is a note with a unique id);
/// identity derivation is [`unresolved_node`], shared with the mirror and
/// the overlay.
pub(super) fn add_saved_unresolved(
    conn: &Connection,
    batch: &mut GraphBatch,
    occurrences: &mut Vec<LinkOccurrence>,
    ids: &mut BTreeMap<u64, String>,
) -> Result<(), String> {
    let source_paths: BTreeMap<i64, PathBuf> = batch
        .nodes
        .iter()
        .filter(|node| node.id.kind == NodeKind::Note)
        .map(|node| (node_id_entity(node.id), node.native_path.clone()))
        .collect();
    let mut stmt = conn.prepare("SELECT l.src,l.kind,l.dst_raw,l.span_start,l.span_end,n.content_hash FROM links l JOIN notes n ON n.note_id=l.src WHERE l.dst_note IS NULL AND l.dst_att IS NULL ORDER BY l.src,l.ord").map_err(|_| "Cannot read unresolved targets")?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, Vec<u8>>(5)?,
            ))
        })
        .map_err(|_| "Cannot read unresolved targets")?;
    for row in rows {
        let (source, kind, raw, start, end, hash) = row.map_err(|_| "Invalid unresolved target")?;
        let from = NodeId::note(source as u64);
        let source_path = source_paths
            .get(&source)
            .ok_or("Missing unresolved source")?
            .clone();
        let to = unresolved_node(batch, ids, &raw)?;
        let edge = GraphEdgeRecord {
            from,
            to,
            kind: if kind == "embed" {
                EdgeKind::Embed
            } else {
                EdgeKind::Link
            },
        };
        batch.edges.push(edge);
        occurrences.push(LinkOccurrence {
            edge,
            source_path,
            source: OccurrenceSource::Saved { content_hash: hash },
            start: start as usize,
            end: end as usize,
            target_raw: raw,
        });
    }
    Ok(())
}

/// Saved note metadata — the pre-S6 `graph_projection` scan, moved verbatim.
pub(super) fn saved_metadata(conn: &Connection) -> Result<BTreeMap<NodeId, NoteMetadata>, String> {
    let mut metadata: BTreeMap<NodeId, NoteMetadata> = BTreeMap::new();
    let mut stmt = conn
        .prepare("SELECT note_id,tag FROM tags")
        .map_err(|_| "cannot read tags")?;
    for row in stmt
        .query_map([], |r| {
            Ok((
                NodeId::note(r.get::<_, i64>(0)? as u64),
                r.get::<_, String>(1)?,
            ))
        })
        .map_err(|_| "cannot read tags")?
    {
        let (id, tag) = row.map_err(|_| "invalid tag record")?;
        metadata.entry(id).or_default().tags.insert(tag);
    }
    let mut stmt = conn
        .prepare("SELECT note_id,key,vtype,v_text,v_num FROM properties ORDER BY note_id,key,ord")
        .map_err(|_| "cannot read properties")?;
    for row in stmt
        .query_map([], |r| {
            let kind: String = r.get(2)?;
            let text: Option<String> = r.get(3)?;
            let number: Option<f64> = r.get(4)?;
            Ok((
                NodeId::note(r.get::<_, i64>(0)? as u64),
                r.get::<_, String>(1)?,
                property_value(&kind, text, number),
            ))
        })
        .map_err(|_| "cannot read properties")?
    {
        let (id, key, value) = row.map_err(|_| "invalid property record")?;
        metadata
            .entry(id)
            .or_default()
            .properties
            .entry(key)
            .or_default()
            .push(value);
    }
    Ok(metadata)
}

// ---------------------------------------------------------------------------
// Canonical comparison (D8, §6.5.4)
// ---------------------------------------------------------------------------

pub(super) const PARITY_SAMPLE_LIMIT: usize = 4;

/// Compare two canonical views: nodes by id, edges as sets, occurrence
/// counts per source, metadata per note (plus exact record equality, which
/// the canonical order makes byte-comparable). Findings are bounded — this
/// is a drift detector, not a data pipe. Public because the equivalence
/// gate asserts through it, so test and guard share one comparison.
pub fn parity_findings(full: &SavedGraph, mirrored: &SavedGraph) -> Vec<String> {
    let mut findings = Vec::new();
    if full.version != mirrored.version {
        findings.push(format!(
            "version: full=({}, {}) mirrored=({}, {})",
            full.version.epoch,
            full.version.generation,
            mirrored.version.epoch,
            mirrored.version.generation
        ));
    }
    diff_node_list(
        "node",
        &full.saved.nodes,
        &mirrored.saved.nodes,
        &mut findings,
    );
    diff_node_list(
        "unresolved node",
        &full.unresolved_nodes,
        &mirrored.unresolved_nodes,
        &mut findings,
    );
    diff_edge_list(
        "edge",
        &full.saved.edges,
        &mirrored.saved.edges,
        &mut findings,
    );
    diff_edge_list(
        "unresolved edge",
        &full.unresolved_edges,
        &mirrored.unresolved_edges,
        &mut findings,
    );
    diff_occurrences(&full.occurrences, &mirrored.occurrences, &mut findings);
    diff_metadata(&full.metadata, &mirrored.metadata, &mut findings);
    findings
}

pub(super) fn describe_node(record: &GraphNodeRecord) -> String {
    format!(
        "id={:?} path={:?} title={:?} stable_id={:?} conflict={}",
        record.id, record.path, record.title, record.stable_id, record.id_conflict
    )
}

pub(super) fn diff_node_list(
    what: &str,
    full: &[GraphNodeRecord],
    mirrored: &[GraphNodeRecord],
    findings: &mut Vec<String>,
) {
    if full == mirrored {
        return;
    }
    let mut sample = format!(
        "{what}: full={} mirrored={} record(s) differ",
        full.len(),
        mirrored.len()
    );
    let mut shown = 0usize;
    for (index, (left, right)) in full.iter().zip(mirrored.iter()).enumerate() {
        if left != right {
            sample.push_str(&format!(
                " [#{index} full={} mirrored={}]",
                describe_node(left),
                describe_node(right)
            ));
            shown += 1;
            if shown >= PARITY_SAMPLE_LIMIT {
                break;
            }
        }
    }
    for extra in full.iter().skip(mirrored.len()).take(1) {
        sample.push_str(&format!(" full-only={}", describe_node(extra)));
    }
    for extra in mirrored.iter().skip(full.len()).take(1) {
        sample.push_str(&format!(" mirrored-only={}", describe_node(extra)));
    }
    findings.push(sample);
}
