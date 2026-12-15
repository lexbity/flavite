use super::*;

impl Session {
    /// Admit a cold open. An already-open note returns its existing
    /// identity immediately; otherwise the request joins (or creates) a
    /// coalesced open flight and the read runs on a bounded worker, never
    /// under this driving turn (RFC-0003 §8.3).
    pub(super) fn open_note(&self, path: PathBuf, policy: OpenPolicy) -> SessionResult {
        if let Some(buffer_id) = self
            .buffer_manager
            .lock_recovering()
            .get_buffer(&path)
            .map(|buffer| (buffer.buffer_id(), buffer.revision()))
        {
            return SessionResult::Success(CommandResult::NoteOpened {
                buffer_id: buffer_id.0,
                revision: buffer_id.1,
            });
        }
        self.open_note_inner(path, policy)
    }

    /// Shared open-flight admission for [`Self::open_note`] and
    /// [`Self::create_note`]: reserve or join a flight keyed by path and
    /// dispatch the read/create job to a bounded worker.
    pub(super) fn open_note_inner(&self, path: PathBuf, policy: OpenPolicy) -> SessionResult {
        {
            let flights = self.open_flights.lock_recovering();
            if flights.len() >= MAX_PENDING_OPEN_NOTES {
                return SessionResult::Busy;
            }
        }
        let request_id = self.next_request_id();
        let mut flights = self.open_flights.lock_recovering();
        match flights.entry(path.clone()) {
            std::collections::hash_map::Entry::Occupied(mut flight) => {
                flight.get_mut().request_ids.push(request_id);
                SessionResult::Pending { request_id }
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(OpenFlight {
                    request_ids: vec![request_id],
                });
                let job = OpenJob {
                    note_key: native_note_key(&path, &self.identity.root),
                    path: path.clone(),
                    policy,
                };
                let admitted = self
                    .open_jobs
                    .as_ref()
                    .is_some_and(|jobs| jobs.send(job).is_ok());
                if admitted {
                    SessionResult::Pending { request_id }
                } else {
                    flights.remove(&path);
                    SessionResult::Error {
                        message: "vault open workers are unavailable".into(),
                    }
                }
            }
        }
    }

    /// Install one completed read: a single Session turn turns the exact
    /// immutable snapshot into a buffer and publishes every correlated
    /// caller's terminal result once (RFC-0003 §8.3).
    pub(super) fn install_open_read(&self, read: OpenRead) -> SessionResult {
        let Some(open_jobs) = &self.open_jobs else {
            return SessionResult::Error {
                message: "vault is shutting down".into(),
            };
        };
        let content = match read.outcome {
            Ok(content) => content,
            Err(message) => return SessionResult::Error { message },
        };
        let absent = content.is_none();
        if absent
            && matches!(
                read.policy,
                OpenPolicy::ExistingOnly | OpenPolicy::CreateNew
            )
        {
            let message = if read.policy == OpenPolicy::CreateNew {
                // The worker created the file moments ago; losing it again is
                // an honest error, never a silently empty note.
                format!("created note vanished before open: {}", read.path.display())
            } else {
                SessionError::NoteNotFound(read.path.clone()).to_string()
            };
            return SessionResult::Error { message };
        }
        let content = content.unwrap_or_default();
        // §6.10: decode once under the central codec contract. Every outcome
        // is either a strictly decoded snapshot with its authoritative
        // descriptor, or a typed encoding-choice request — installing the
        // manager's empty fallback would present a blank editor as a clean,
        // saved note (and an autosave could later write that emptiness over
        // the real bytes).
        let native_key = hex::encode(native_note_key(&read.path, &self.identity.root));
        let limits = flavite_encoding::DecodeLimits::default();
        // An explicitly created note is new UTF-8 content by construction;
        // a stale hint for a previously deleted path must not block it.
        let mut explicit = (absent || read.policy == OpenPolicy::CreateNew)
            .then_some(flavite_syntax::SourceFormat::utf8());
        let raw_hash: [u8; 32] = *blake3::hash(&content).as_bytes();
        let hints = self.encoding_hints.view();
        // §6.10: an unresolved pre-save format-binding intent whose output
        // hash matches the observed bytes completes here — the source effect
        // reached disk durably but its metadata binding did not. This is
        // EncodingMetadataPending resolution, never NotReplaced.
        let pending_intent = hints
            .record
            .intents
            .get(&native_key)
            .filter(|intent| intent.output_raw_hash == raw_hash);
        if explicit.is_none()
            && let Some(intent) = pending_intent
        {
            let intent_format = intent.format();
            self.bind_save_hint(&read.path, intent_format, raw_hash, &content);
            explicit = Some(intent_format);
        }
        let (snapshot, _format, stamp) = match crate::encoding::resolve_source(
            native_key, &content, &hints, explicit, &limits,
        ) {
            Resolution::Resolved(resolved) => (resolved.snapshot, resolved.format, resolved.stamp),
            Resolution::NeedsChoice { reason, .. } => {
                return self.encoding_choice_required(&read.path, &reason);
            }
        };
        let (buffer_id, revision) = {
            let mut buffer_manager_guard = self.buffer_manager.lock_recovering();
            let (buffer, _transition) =
                buffer_manager_guard.open_note_snapshot(read.path.clone(), snapshot);
            // The format stamp's hint generation is provenance metadata on
            // the model (§6.10): it rides along with every serialized guard.
            buffer
                .model_mut()
                .set_format_stamp_generation(stamp.hint_generation);
            // RFC-0011 D-11: first open also publishes the root (hint
            // `None` — the source is the disk file, not a session edit).
            self.publish_shared_text(buffer, None);
            (buffer.buffer_id(), buffer.revision())
        };

        if let Some(recovery) = read.recovery {
            // The recorded draft differs from the disk bytes: offer it. An
            // unencodable recorded draft (strict-ASCII violation) can never
            // prove equality, so it is offered rather than dropped silently.
            let offer = match recovery.to_source_bytes() {
                Ok(recovered) => {
                    blake3::hash(&recovered).as_bytes() != blake3::hash(&content).as_bytes()
                }
                Err(_) => true,
            };
            if offer {
                self.notice.send(crate::channels::Notice::RecoveryOffer {
                    note: flavite_buffer::manager::NoteRef::new(read.path.clone()),
                });
            }
        }
        if absent {
            self.absent_on_open
                .lock_recovering()
                .insert(read.path.clone());
        }
        // The flight slot is already consumed by the pump; keep the jobs
        // sender referenced so the field stays alive for later flights.
        let _ = open_jobs;
        if read.policy == OpenPolicy::CreateNew {
            SessionResult::Success(CommandResult::NoteCreated {
                buffer_id,
                revision,
                path: read.path,
            })
        } else {
            SessionResult::Success(CommandResult::NoteOpened {
                buffer_id,
                revision,
            })
        }
    }

    /// Typed outcome for a source that needs an explicit encoding decision
    /// before it can be attached, indexed or saved (§6.10). The notice and
    /// the returned result share one stable code; the data payload carries
    /// the sanitized reason kind — never note content or raw bytes.
    pub(super) fn encoding_choice_required(
        &self,
        path: &Path,
        reason: &ChoiceReason,
    ) -> SessionResult {
        self.notice.send(crate::channels::Notice::ActionRequired {
            code: CHOICE_REQUIRED_CODE,
            note: Some(flavite_buffer::manager::NoteRef::new(path.to_path_buf())),
        });
        SessionResult::ActionRequired {
            code: CHOICE_REQUIRED_CODE,
            data: Some(crate::encoding::choice_payload_json(reason)),
        }
    }

    /// The published device-local encoding-hints view (§6.10). Workers and
    /// facades acquire this immutable snapshot instead of querying a label.
    #[must_use]
    pub fn encoding_hints(&self) -> Arc<crate::encoding::HintsView> {
        self.encoding_hints.view()
    }

    /// Confirm one source's interpretation: stores the hint bound to the
    /// observed raw hash and publishes the new generation atomically. The
    /// caller must have verified the descriptor decodes the current bytes.
    ///
    /// # Errors
    ///
    /// [`crate::encoding::HintsWriteError`] when the device-local store
    /// cannot durably protect the confirmation.
    pub fn confirm_encoding_hint(
        &self,
        path: &Path,
        format: flavite_syntax::SourceFormat,
        observed_raw_hash: [u8; 32],
        preserve_leading_signature: bool,
        nul_content_confirmed: bool,
    ) -> Result<u64, crate::encoding::HintsWriteError> {
        let native_key = hex::encode(native_note_key(path, &self.identity.root));
        self.encoding_hints.update(|record| {
            record.entries.insert(
                native_key,
                crate::encoding::HintEntry {
                    encoding: format.encoding(),
                    bom: format.bom(),
                    bound_raw_hash: observed_raw_hash,
                    preserve_leading_signature,
                    nul_content_confirmed,
                },
            );
        })
    }

    /// Core-issued 128-bit plan id: vault-nonce prefix plus a monotonic
    /// counter (§6.1: unguessable, core-issued).
    pub(super) fn next_text_plan_id(&self) -> u128 {
        let counter = self.text_plan_counter.fetch_add(1, Ordering::Relaxed);
        (u128::from(self.text_plan_nonce) << 64) | u128::from(counter)
    }

    /// Reclaim expired plans and over-cap retained receipts (§6.9). Called
    /// on every admission/apply so years of operation need no restart.
    pub(super) fn sweep_text_plans(&self) {
        let now = std::time::Instant::now();
        let mut plans = self.text_plans.lock_recovering();
        plans.retain(|_, entry| match &entry.consumed {
            Some((at, _)) => now.duration_since(*at) < TEXT_PLAN_RESULT_TTL,
            None => now.duration_since(entry.created) < TEXT_PLAN_TTL,
        });
        let mut consumed_ids: Vec<(std::time::Instant, u128)> = plans
            .iter()
            .filter_map(|(id, entry)| entry.consumed.as_ref().map(|(at, _)| (*at, *id)))
            .collect();
        if consumed_ids.len() > MAX_RETAINED_TEXT_RESULTS {
            consumed_ids.sort();
            let excess = consumed_ids.len() - MAX_RETAINED_TEXT_RESULTS;
            for (_, id) in consumed_ids.into_iter().take(excess) {
                plans.remove(&id);
            }
        }
    }
}
