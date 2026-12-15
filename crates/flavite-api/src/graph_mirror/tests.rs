
use super::*;
use rusqlite::params;

/// Seed source notes each carrying `ghosts` distinct unresolved links
/// straight into the base tables, then advance generation once (the
/// seeded-state convention of the scale/service fixtures). Returns the
/// database connection positioned at generation 1.
fn seed_ghost_matrix(conn: &Connection, sources: i64, ghosts: i64) {
    let tx = conn.unchecked_transaction().unwrap();
    {
        let mut note = tx
            .prepare(
                "INSERT INTO notes(path, path_native, path_key, stem_key, title,
                                       id_conflict, content_hash, size, mtime_ns, scan_ns,
                                       parse_ok, generation)
                     VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6, 64, 1, 1, 1, 1)",
            )
            .unwrap();
        let mut link = tx
            .prepare(
                "INSERT INTO links(src, ord, kind, dst_raw, target_key, target_stem,
                                       span_start, span_end, res_state)
                     VALUES(?1, ?2, 'link', ?3, ?4, ?5, ?6, ?7, 'unresolved')",
            )
            .unwrap();
        for src in 1..=sources {
            let path = format!("src{src}.md");
            note.execute(params![
                path,
                path.as_bytes(),
                flavite_syntax::text::fold_key(&path),
                flavite_syntax::text::fold_key(&format!("src{src}")),
                format!("Source {src}"),
                blake3::hash(&src.to_le_bytes()).as_bytes().to_vec(),
            ])
            .unwrap();
        }
        for ghost in 0..sources * ghosts {
            // Spread deterministically: source k owns ghosts k, k+U, …
            let src = ghost % sources + 1;
            let ord = ghost / sources;
            let raw = format!("ghost{ghost}");
            let key = flavite_syntax::text::fold_key(&raw);
            link.execute(params![
                src,
                ord,
                raw,
                key,
                key,
                10 + ord * 100,
                20 + ord * 100,
            ])
            .unwrap();
        }
    }
    tx.execute("UPDATE meta SET value='1' WHERE key='generation'", [])
        .unwrap();
    tx.commit().unwrap();
}

/// RFC-0005 F2 exit test: ≥1_000 distinct unresolved targets spread
/// across sources, one delta splice through the real writer, and the
/// rebuilt canonical sections must be complete, strictly sorted by
/// [`NodeId`], unique, and byte-equal to a fresh full consistent read
/// at the same version — the FR-10 oracle, same `parity_findings`
/// comparison the drift guard and the equivalence proptest run. The
/// O(U²) scan this replaced would also pass this test; the permanent
/// regression teeth are the proptest (identity) plus the scale bench's
/// printed `unresolved_targets` count (the measurement).
#[test]
fn delta_rebuild_over_a_thousand_unresolved_targets_is_exact() {
    const SOURCES: i64 = 4;
    const GHOSTS_PER_SOURCE: i64 = 256; // 1_024 distinct targets
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("dedup.sqlite");
    let reader = open_reader(&db);
    seed_ghost_matrix(&reader, SOURCES, GHOSTS_PER_SOURCE);

    let mut mirror = GraphMirror::new(None);
    assert!(
        matches!(
            mirror.synchronize(&reader).unwrap(),
            Synchronize::Reset { .. }
        ),
        "a cold mirror must take the reset path"
    );
    mirror.force_reset(&reader).unwrap();
    let baseline = mirror.view().expect("view").unresolved_nodes.len();
    assert_eq!(
        baseline,
        usize::try_from(SOURCES * GHOSTS_PER_SOURCE).unwrap(),
        "the reset rebuild must hold every seeded ghost"
    );
    assert!(baseline >= 1_000, "the exit gate needs ≥1_000 targets");
    assert_eq!(mirror.stats().unresolved_targets, baseline as u64);

    // One delta splice through the real apply spine: a brand-new
    // source note with a brand-new ghost target.
    let mut actor = flavite_index::IndexActor::new(&db, 1).unwrap();
    actor
        .apply_saved_note(
            b"src9.md",
            "src9.md",
            b"# Nine\nFresh ghost [[ghost-new]].\n",
            10,
            11,
        )
        .unwrap();
    let outcome = mirror.synchronize(&reader).unwrap();
    assert!(
        matches!(outcome, Synchronize::Delta { .. }),
        "the applied change must arrive as a delta, not a reset"
    );

    let resolved_targets = mirror.stats().unresolved_targets;
    let view = mirror.view().expect("view");
    for pair in view.unresolved_nodes.windows(2) {
        assert!(
            pair[0].id < pair[1].id,
            "unresolved nodes must be strictly sorted by NodeId (unique + canonical)"
        );
    }
    assert_eq!(
        view.unresolved_nodes.len(),
        baseline + 1,
        "the new ghost lands and nothing else changed"
    );
    assert!(
        view.unresolved_keys
            .contains_key(&unresolved_id_for("ghost-new")),
        "the identity guard must cover the new target"
    );
    assert_eq!(
        resolved_targets,
        u64::try_from(baseline + 1).unwrap(),
        "the F2 telemetry counter must track the rebuild"
    );
    // Byte-equality oracle at the shared version (FR-10):
    let full = full_saved_graph(&reader, None).unwrap();
    assert_eq!(
        parity_findings(&full, view),
        Vec::<String>::new(),
        "the linear rebuild must equal the full truth byte-for-byte"
    );
}

/// A fresh schema at the path, WAL set, returned as the mirror's read
/// handle (the actor and the seed share the file through separate
/// connections, exactly like the service fixtures).
fn open_reader(db: &std::path::Path) -> Connection {
    let conn = flavite_index::open_or_init(db).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn
}

/// RFC-0005 S3 (F1): the handoff snapshot equals the owned view, the
/// cache hits while the cursor is unchanged (free `Arc` clone, counter
/// flat), a delta makes the next call miss exactly once, and
/// `force_reset` — even landing at the *same* version — never serves
/// the pre-repair snapshot again. The last case is the hole the
/// version-key check alone would leave open (drift repair with no new
/// commit): the poisoned bytes share the cursor the repair rebuilt to.
#[test]
fn view_arc_caches_by_cursor_and_reset_drops_the_slot() {
    const SOURCES: i64 = 2;
    const GHOSTS_PER_SOURCE: i64 = 8;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("handoff.sqlite");
    let reader = open_reader(&db);
    seed_ghost_matrix(&reader, SOURCES, GHOSTS_PER_SOURCE);

    let mut mirror = GraphMirror::new(None);
    assert!(
        mirror.view_arc().is_none(),
        "no cursor position yet: no snapshot may be handed out"
    );

    mirror.force_reset(&reader).unwrap();
    let first = mirror.view_arc().expect("snapshot after reset");
    // S3 assertion: the snapshot equals the owned view byte-wise.
    assert_eq!(&*first, mirror.view().expect("owned view"));
    assert_eq!(mirror.stats().snapshots_built_total, 1);

    // Cache hit: same cursor ⇒ the very same Arc, counter flat.
    let again = mirror.view_arc().expect("cached snapshot");
    assert!(
        Arc::ptr_eq(&first, &again),
        "cursor-keyed reuse must hand out the same Arc"
    );
    assert_eq!(mirror.stats().snapshots_built_total, 1);

    // A delta advances the cursor ⇒ the next call misses exactly once
    // and the new snapshot equals the fresh owned view.
    let mut actor = flavite_index::IndexActor::new(&db, 1).unwrap();
    actor
        .apply_saved_note(
            b"src9.md",
            "src9.md",
            b"# Nine\nAnother ghost [[handoff-new]].\n",
            10,
            11,
        )
        .unwrap();
    let outcome = mirror.synchronize(&reader).unwrap();
    assert!(matches!(outcome, Synchronize::Delta { .. }));
    assert_eq!(
        mirror.stats().snapshots_built_total,
        1,
        "synchronize itself builds no snapshot — the pump's view_arc does"
    );
    let second = mirror.view_arc().expect("rebuilt snapshot");
    assert!(
        !Arc::ptr_eq(&first, &second),
        "a moved cursor must rebuild once"
    );
    assert_eq!(mirror.stats().snapshots_built_total, 2);
    assert_eq!(&*second, mirror.view().expect("owned view"));
    // And it keeps hitting until the next move.
    let third = mirror.view_arc().expect("cached again");
    assert!(Arc::ptr_eq(&second, &third));
    assert_eq!(mirror.stats().snapshots_built_total, 2);

    // Same-version repair: poison the slot's CONTENTS while keeping
    // its key at the cursor (exactly the drifted-snapshot state a
    // failed splice can leave behind), then force_reset without any
    // new commit. The version key alone would now hit on the suspect
    // bytes; `force_reset` must have dropped the slot instead.
    let repair_version = mirror.cursor;
    let mut tampered = mirror.view().expect("view").clone();
    tampered
        .unresolved_nodes
        .push(unresolved_record(u64::MAX, "tampered-by-drift"));
    mirror.handoff = Some((repair_version, Arc::new(tampered)));
    mirror.force_reset(&reader).unwrap();
    assert_eq!(
        mirror.cursor, repair_version,
        "the repair must land at the same version to exercise the hole"
    );
    let repaired = mirror.view_arc().expect("post-repair snapshot");
    assert!(
        !repaired
            .unresolved_nodes
            .iter()
            .any(|node| node.title.contains("tampered")),
        "force_reset must never re-serve the poisoned snapshot"
    );
    assert_eq!(&*repaired, mirror.view().expect("owned view"));
    assert_eq!(
        mirror.stats().snapshots_built_total,
        3,
        "the cleared slot rebuilds exactly once after repair"
    );
}
