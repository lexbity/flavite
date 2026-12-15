use super::saved::PARITY_SAMPLE_LIMIT;
use super::*;

pub(super) fn diff_edge_list(
    what: &str,
    full: &[GraphEdgeRecord],
    mirrored: &[GraphEdgeRecord],
    findings: &mut Vec<String>,
) {
    if full == mirrored {
        return;
    }
    let set_full: BTreeSet<GraphEdgeRecord> = full.iter().copied().collect();
    let set_mirrored: BTreeSet<GraphEdgeRecord> = mirrored.iter().copied().collect();
    let missing: Vec<String> = set_full
        .difference(&set_mirrored)
        .take(PARITY_SAMPLE_LIMIT)
        .map(|edge| format!("{:?}->{:?}", edge.from, edge.to))
        .collect();
    let extra: Vec<String> = set_mirrored
        .difference(&set_full)
        .take(PARITY_SAMPLE_LIMIT)
        .map(|edge| format!("{:?}->{:?}", edge.from, edge.to))
        .collect();
    findings.push(format!(
        "{what}: full={} mirrored={} missing={missing:?} mirrored-extra={extra:?}",
        full.len(),
        mirrored.len()
    ));
}

/// Occurrences are compared exactly (canonical order makes element equality
/// byte-comparable); the per-source count is the human-readable locator.
pub(super) fn diff_occurrences(
    full: &[LinkOccurrence],
    mirrored: &[LinkOccurrence],
    findings: &mut Vec<String>,
) {
    if full == mirrored {
        return;
    }
    let mut sample = format!(
        "occurrences: full={} mirrored={} — first differing entry:",
        full.len(),
        mirrored.len()
    );
    for (index, (left, right)) in full.iter().zip(mirrored.iter()).enumerate() {
        if left != right {
            sample.push_str(&format!(
                " #{index} src={:?} full(to={:?},raw={:?}) mirrored(to={:?},raw={:?})",
                left.edge.from, left.edge.to, left.target_raw, right.edge.to, right.target_raw,
            ));
            break;
        }
    }
    if full.len() != mirrored.len() {
        sample.push_str(&format!(
            " lengths differ at src {:?}",
            full.get(mirrored.len())
                .or(mirrored.get(full.len()))
                .map(|occurrence| occurrence.edge.from)
        ));
    }
    findings.push(sample);
}

pub(super) fn diff_metadata(
    full: &BTreeMap<NodeId, NoteMetadata>,
    mirrored: &BTreeMap<NodeId, NoteMetadata>,
    findings: &mut Vec<String>,
) {
    if full == mirrored {
        return;
    }
    let mut sample = Vec::new();
    for (id, left) in full {
        match mirrored.get(id) {
            Some(right) if left != right => {
                sample.push(format!(
                    "{id:?}: full tags={:?} mirrored tags={:?}",
                    left.tags, right.tags
                ));
            }
            None => sample.push(format!("{id:?}: absent in mirror")),
            _ => {}
        }
        if sample.len() >= PARITY_SAMPLE_LIMIT {
            break;
        }
    }
    if sample.len() < PARITY_SAMPLE_LIMIT {
        for id in mirrored.keys() {
            if !full.contains_key(id) {
                sample.push(format!("{id:?}: absent in full"));
                if sample.len() >= PARITY_SAMPLE_LIMIT {
                    break;
                }
            }
        }
    }
    findings.push(format!(
        "metadata: full={} mirrored={} notes differ — {sample:?}",
        full.len(),
        mirrored.len()
    ));
}

// ---------------------------------------------------------------------------
// Unit tests (RFC-0005 S2)
// ---------------------------------------------------------------------------
