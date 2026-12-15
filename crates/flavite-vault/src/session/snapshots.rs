use super::*;

impl Session {
    /// Get an immutable snapshot of an open buffer.
    pub fn buffer_snapshot(
        &self,
        buffer_id: BufferId,
        revision: Option<Revision>,
    ) -> Result<BufferSnapshot, BufferSnapshotError> {
        let snapshot = self.shared_buffer_snapshot(buffer_id, revision)?;
        Ok(BufferSnapshot {
            buffer_id: snapshot.buffer_id,
            revision: snapshot.revision,
            text: snapshot.text.materialize().to_string(),
            base_hash: snapshot.base_hash,
            state: snapshot.state,
            path: snapshot.path,
        })
    }

    /// Worker-only decode through the exact vault filesystem identity codec.
    pub fn decode_graph_paths(&self, keys: Vec<Vec<u8>>) -> Result<Vec<PathBuf>, String> {
        self.actor.decode_graph_paths(keys)
    }

    /// RFC-0005 S5 (FR-3): the lock-free buffer-stamp version. Bumped at
    /// every transition that can change [`Self::graph_buffer_stamp`] output
    /// (revision, state, path, base hash, the open set). A consumer compares
    /// it against the value observed at its last rebuild: `==` proves no
    /// buffer transition happened in between, so a wake may skip the stamp
    /// read entirely; `!=` is conservative (one extra rebuild). Read without
    /// the manager lock and without an actor hop.
    #[must_use]
    pub fn graph_stamp_version(&self) -> u64 {
        self.graph_stamp_version
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// RFC-0005 S6: the buffer-transition watch handed to consumers of the
    /// wake channel — the graph service clones its receiver into the wake
    /// select (the trailing-edge debounce policy lives there, §4.4). One
    /// logical receiver may actively consume wakes at a time (a channel
    /// dispatches each wake to exactly one receiver); restart attempts hand
    /// the receiver along without overlap, and the graph service is the
    /// only consumer in production. Tests may take a spy watch (§S6 seam)
    /// — a stolen wake only delays a rebuild to the next wake or the
    /// self-verifying sweep; correctness never rides the channel.
    #[must_use]
    pub fn graph_buffer_watch(&self) -> BufferWatch {
        self.buffer_watch.clone()
    }

    /// Lightweight current buffer stamp for rejecting obsolete graph publications.
    /// No text copies, database access, or filesystem work.
    pub fn graph_buffer_stamp(&self) -> Vec<GraphBufferStamp> {
        let manager = self.buffer_manager.lock_recovering();
        let mut stamp: Vec<_> = manager
            .open_paths()
            .into_iter()
            .filter_map(|(path, id)| {
                manager.get_buffer_by_id(id).map(|buffer| {
                    (
                        id,
                        buffer.revision(),
                        path,
                        buffer.state(),
                        buffer.base_hash().map(|hash| hash.as_bytes()),
                    )
                })
            })
            .collect();
        stamp.sort_by_key(|(id, ..)| id.as_u64());
        stamp
    }

    /// Worker-only immutable graph inputs, shared with editor snapshots.
    pub fn graph_buffer_snapshots(&self) -> Vec<SharedBufferSnapshot> {
        self.graph_buffer_stamp()
            .into_iter()
            .filter_map(|(id, revision, ..)| self.shared_buffer_snapshot(id, Some(revision)).ok())
            .collect()
    }

    /// Get a cached immutable snapshot shared by all views of this revision.
    ///
    /// Readers never take `driving_turn` (RFC-0011 D-11/FR-13): the
    /// buffer-manager lock already serializes every mutation and its
    /// O(1) root publication, so this read sees a consistent point; all
    /// materialization happens after the locks are released, on the
    /// caller's thread.
    pub fn shared_buffer_snapshot(
        &self,
        buffer_id: BufferId,
        revision: Option<Revision>,
    ) -> Result<SharedBufferSnapshot, BufferSnapshotError> {
        self.shared_buffer_snapshot_inner(buffer_id, revision)
    }
    pub(crate) fn shared_buffer_snapshot_inner(
        &self,
        buffer_id: BufferId,
        revision: Option<Revision>,
    ) -> Result<SharedBufferSnapshot, BufferSnapshotError> {
        let manager = self.buffer_manager.lock_recovering();
        let buffer = manager
            .get_buffer_by_id(buffer_id)
            .ok_or(BufferSnapshotError::NotFound(buffer_id.as_u64()))?;
        if let Some(expected) = revision
            && buffer.revision() != expected
        {
            return Err(BufferSnapshotError::Stale {
                expected: expected.as_u64(),
                actual: buffer.revision().as_u64(),
            });
        }
        let path = manager
            .path_for_id(buffer_id)
            .cloned()
            .ok_or(BufferSnapshotError::NotFound(buffer_id.as_u64()))?;
        let current_revision = buffer.revision();
        let (text, last_edit) = {
            let mut cache = self.shared_snapshots.lock_recovering();
            match cache.get(&buffer_id) {
                Some((cached_revision, text, hint)) if *cached_revision == current_revision => {
                    (text.clone(), *hint)
                }
                _ => {
                    // O(1) root publication: never materialize the document
                    // under the manager/cache locks (RFC-0011 D-11).
                    let text = buffer.model().document_text();
                    let hint = last_edit_hint(buffer.model().last_transition_ops());
                    cache.insert(buffer_id, (current_revision, text.clone(), hint));
                    (text, hint)
                }
            }
        };
        Ok(SharedBufferSnapshot {
            buffer_id,
            revision: current_revision,
            text,
            base_hash: buffer.base_hash().map(|hash| hash.as_bytes()),
            state: buffer.state(),
            path,
            source_format: buffer.model().source_format(),
            last_edit,
        })
    }

    /// Internal access for Session-owned integrations and in-crate tests.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn buffer_manager(&self) -> Arc<Mutex<BufferManager>> {
        self.buffer_manager.clone()
    }

    /// Write recovery files for dirty buffers whose configured interval is
    /// due. This explicit maintenance hook is used by tests and recovery
    /// tooling; normal host operation uses the dedicated background worker.
    /// Errors remain best-effort while the dirty buffer remains present.
    pub fn recovery_tick(&self) -> Vec<PathBuf> {
        let Some(writer) = &self.recovery_writer else {
            return Vec::new();
        };
        let manager = self.buffer_manager.lock_recovering();
        let dirty = manager
            .dirty_buffers()
            .into_iter()
            .map(|(path, buffer)| {
                (
                    native_note_key(path, &self.identity.root),
                    // O(1) Arc clone under the lock; the Vec copy for
                    // pinning happens below, off the lock (RFC-0011 S7).
                    buffer.base_bytes_shared(),
                    // O(1) staged capture under the lock; serialization
                    // happens below, off the lock (RFC-0011 S3/T14).
                    StagedRecovery::from_buffer(buffer),
                )
            })
            .collect::<Vec<_>>();
        drop(manager);
        let mut written = Vec::new();
        for (key, base, staged) in dirty {
            let snapshot = flavite_buffer::recovery::RecoveryFile::from_staged(staged, 0, false);
            let due = writer.lock_recovering().should_write_snapshot(&snapshot);
            if due
                && self
                    .actor
                    .pin_merge_base(key.clone(), base.as_ref().to_vec())
                    .is_ok()
                && let Some(path) = writer.lock_recovering().write_snapshot(&key, snapshot)
            {
                written.push(path);
            }
        }
        written
    }

    /// Force a durable checkpoint for every dirty buffer before a host exits.
    /// Returns failures rather than claiming that the timer interval alone
    /// protects edits made shortly before shutdown.
    pub fn flush_recovery(&self) -> Result<Vec<PathBuf>, String> {
        let snapshots = {
            let manager = self.buffer_manager.lock_recovering();
            manager
                .dirty_buffers()
                .into_iter()
                .map(|(path, buffer)| {
                    (
                        native_note_key(path, &self.identity.root),
                        // O(1) Arc clone under the lock; the Vec copy for
                        // pinning happens below, off the lock (RFC-0011 S7).
                        buffer.base_bytes_shared(),
                        // O(1) staged capture under the lock; serialization
                        // happens below, off the lock (RFC-0011 S3/T14).
                        StagedRecovery::from_buffer(buffer),
                    )
                })
                .collect::<Vec<_>>()
        };
        if snapshots.is_empty() {
            return Ok(Vec::new());
        }
        let Some(writer) = &self.recovery_writer else {
            return Err("local recovery storage is unavailable".into());
        };
        let mut written = Vec::with_capacity(snapshots.len());
        for (key, base, staged) in snapshots {
            let snapshot = flavite_buffer::recovery::RecoveryFile::from_staged(staged, 0, false);
            self.actor
                .pin_merge_base(key.clone(), base.as_ref().to_vec())
                .map_err(|error| format!("could not persist recovery merge base: {error}"))?;
            writer
                .lock_recovering()
                .write_snapshot_now(&key, snapshot)
                .ok_or_else(|| {
                    "could not durably write a dirty-buffer recovery snapshot".to_owned()
                })
                .map(|path| written.push(path))?;
        }
        Ok(written)
    }

    /// Get the vault identity.
    #[must_use]
    pub fn identity(&self) -> &VaultIdentity {
        &self.identity
    }

    /// Get the UUID.
    #[must_use]
    pub fn uuid(&self) -> Uuid {
        self.identity.uuid
    }

    /// Read one real vault directory; traversal and internal storage are refused.
    pub fn list_directory(&self, relative: &Path) -> Result<Vec<flavite_fs::DirEntry>, String> {
        if relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
            || relative
                .components()
                .next()
                .is_some_and(|c| c.as_os_str() == ".flavite")
        {
            return Err("Choose a folder inside the vault".into());
        }
        let directory = self.identity.root.join(relative);
        let entries = self.actor.list_directory(directory.clone())?;
        let mut contained = Vec::with_capacity(entries.len());
        for mut entry in entries {
            if entry.path.parent() != Some(directory.as_path())
                || entry.name != entry.path.file_name().unwrap_or_default()
            {
                return Err("Directory contains an invalid entry identity".into());
            }
            entry.path = entry
                .path
                .strip_prefix(&self.identity.root)
                .map_err(|_| "Directory escaped the vault")?
                .to_path_buf();
            if relative.as_os_str().is_empty() && entry.name == ".flavite" {
                continue;
            }
            contained.push(entry);
        }
        Ok(contained)
    }

    /// Get the vault root.
    #[must_use]
    pub fn root(&self) -> &PathBuf {
        &self.identity.root
    }

    /// Get the pulse channel.
    #[must_use]
    pub fn pulse_channel(&self) -> &PulseChannel {
        &self.pulse
    }

    /// Get the notice channel.
    #[must_use]
    pub fn notice_channel(&self) -> &NoticeChannel {
        &self.notice
    }

    /// Check if a buffer is open for a path.
    #[must_use]
    pub fn is_open(&self, path: &Path) -> bool {
        self.buffer_manager
            .lock_recovering()
            .has_buffer(&path.to_path_buf())
    }

    /// Get the buffer ID for an open path.
    #[must_use]
    pub fn get_buffer_id(&self, path: &Path) -> Option<BufferId> {
        self.buffer_manager
            .lock_recovering()
            .get_buffer(&path.to_path_buf())
            .map(|buffer| buffer.buffer_id())
    }

    /// Return the number of autosave attempts that failed.
    #[must_use]
    pub fn autosave_failures_total(&self) -> u64 {
        self.autosave_failures_total
            .load(Ordering::Relaxed)
            .max(self.actor.autosave_failures_total())
    }

    /// Cumulative rename items skipped by the journal executor.
    #[must_use]
    pub fn rename_items_skipped_total(&self) -> u64 {
        self.actor.rename_items_skipped_total()
    }
}
