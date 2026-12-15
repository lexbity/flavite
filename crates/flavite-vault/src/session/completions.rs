use super::*;

impl Session {
    /// Install finished S07 scans into their destinations on a Session turn,
    /// completing every correlated caller once.
    pub(super) fn pump_replace_completions(&self) {
        while let Ok(message) = self.replace_results.try_recv() {
            let (request_id, result) = match message {
                ReplaceOutcomeMessage::Find {
                    request_id,
                    finder_id,
                    outcome,
                } => {
                    let result = match outcome {
                        Ok(found) => {
                            let found = *found;
                            // One entry construction: the first page is cut
                            // from the entry that gets inserted, instead of
                            // cloning all matched notes twice.
                            let entry = SourceFinderEntry {
                                id: finder_id,
                                expires_at_unix_ms: crate::replace::preview::unix_ms_now()
                                    .saturating_add(30 * 60 * 1000),
                                scope: found.scope,
                                truncated_scope: found.truncated_scope,
                                notes: found.notes,
                                exclusions: found.exclusions,
                                total_notes: found.total_notes,
                                total_matches: found.total_matches,
                            };
                            let page = match self.find_page(&entry, 0, 0, 50) {
                                Ok(page) => page,
                                Err(message) => {
                                    self.pending_replace.lock_recovering().remove(&request_id);
                                    return self.record_completion(
                                        request_id,
                                        SessionResult::Error { message },
                                    );
                                }
                            };
                            let mut finders = self.finders.lock_recovering();
                            if finders.len() >= MAX_LIVE_FINDERS {
                                SessionResult::Busy
                            } else {
                                let inner = CommandResult::SourceFindStarted {
                                    finder_id,
                                    scope: entry.scope,
                                    truncated_scope: entry.truncated_scope,
                                    total_notes: entry.total_notes,
                                    total_matches: entry.total_matches,
                                    exclusions: entry.exclusions.clone(),
                                    page,
                                };
                                finders.insert(finder_id, entry);
                                SessionResult::Success(inner)
                            }
                        }
                        Err(error) => SessionResult::Error {
                            message: error.message(),
                        },
                    };
                    (request_id, result)
                }
                ReplaceOutcomeMessage::Preview {
                    request_id,
                    preview_id,
                    outcome,
                } => {
                    let result = match outcome {
                        Ok(manifest) => {
                            let manifest = *manifest;
                            let mut previews = self.previews.lock_recovering();
                            if previews.len() >= MAX_LIVE_PREVIEWS {
                                SessionResult::Busy
                            } else {
                                let entry = PreviewEntry {
                                    expires_at_unix_ms: manifest.expires_at_unix_ms,
                                    manifest: Arc::new(manifest),
                                    selected_ids: Vec::new(),
                                    selection_revision: 0,
                                };
                                let inner = CommandResult::ReplacePreviewSealed {
                                    preview_id,
                                    manifest: entry.manifest.clone(),
                                };
                                previews.insert(preview_id, entry);
                                SessionResult::Success(inner)
                            }
                        }
                        Err(error) => {
                            // Best-effort cleanup of any partially written
                            // payloads (no manifest was sealed on failure).
                            let store = crate::replace::ReplaceStore::new(&self.identity.root);
                            let io = crate::replace::ActorOpStoreIo::new(self.actor.clone());
                            let _ = store.remove_job(&io, &hex::encode(preview_id.to_be_bytes()));
                            SessionResult::Error {
                                message: error.message(),
                            }
                        }
                    };
                    (request_id, result)
                }
                ReplaceOutcomeMessage::ApplyDone {
                    request_id,
                    job_id,
                    phase,
                    totals,
                } => {
                    {
                        let mut jobs = self.replace_jobs_map.lock_recovering();
                        if let Some(entry) = jobs.get_mut(&job_id) {
                            let mut state = entry.state.lock_recovering();
                            state.phase = phase;
                            state.totals = totals.clone();
                        }
                    }
                    *self.active_apply.lock_recovering() = None;
                    (
                        request_id,
                        SessionResult::Success(CommandResult::ReplaceJobFinished {
                            job_id,
                            phase,
                            totals,
                        }),
                    )
                }
                ReplaceOutcomeMessage::ApplyFailed {
                    request_id,
                    job_id,
                    message,
                } => {
                    {
                        let mut jobs = self.replace_jobs_map.lock_recovering();
                        if let Some(entry) = jobs.get_mut(&job_id) {
                            entry.state.lock_recovering().phase =
                                crate::replace::JobPhase::NeedsRecovery;
                        }
                    }
                    *self.active_apply.lock_recovering() = None;
                    (request_id, SessionResult::Error { message })
                }
            };
            self.record_completion(request_id, result);
            self.pending_replace.lock_recovering().remove(&request_id);
        }
    }

    /// Install finished preparations and read-only finds into their
    /// destinations on a Session turn, completing every correlated caller
    /// once.
    pub(super) fn pump_text_completions(&self) {
        while let Ok(message) = self.text_results.try_recv() {
            let (request_id, result) = match message {
                TextOutcomeMessage::Cancelled { request_id } => {
                    // The job was cancelled before it ran; no completion is
                    // recorded (E-11).
                    self.text_cancels.lock_recovering().remove(&request_id);
                    continue;
                }
                TextOutcomeMessage::Prepare {
                    request_id,
                    buffer_id,
                    revision,
                    outcome,
                } => {
                    let result = match outcome {
                        Ok((ops, match_count, digest)) => {
                            let plan_id = self.next_text_plan_id();
                            let entry = TextPlanEntry {
                                ops,
                                match_count,
                                options_digest: digest,
                                buffer_id,
                                revision,
                                created: std::time::Instant::now(),
                                consumed: None,
                            };
                            let admitted = {
                                let mut plans = self.text_plans.lock_recovering();
                                if !self.text_plans_full_locked(&plans) {
                                    plans.insert(plan_id, entry);
                                    true
                                } else {
                                    false
                                }
                            };
                            if admitted {
                                SessionResult::Success(CommandResult::ReplacePrepared {
                                    plan_id,
                                    match_count,
                                    expires_in_ms: u64::try_from(TEXT_PLAN_TTL.as_millis())
                                        .unwrap_or(u64::MAX),
                                })
                            } else {
                                SessionResult::Busy
                            }
                        }
                        // Typed, redacted refusal: never `{:?}` — a regex
                        // parse error's Debug text can quote pattern
                        // fragments (NFR-17/§6.7).
                        Err(error) => SessionResult::Error {
                            message: error.message(),
                        },
                    };
                    (request_id, result)
                }
                TextOutcomeMessage::Find {
                    request_id,
                    buffer_id,
                    revision,
                    outcome,
                } => {
                    let result = match outcome {
                        Ok(found) => {
                            let spans = found
                                .spans
                                .into_iter()
                                .map(|(start, end)| {
                                    (
                                        u64::try_from(start).unwrap_or(u64::MAX),
                                        u64::try_from(end).unwrap_or(u64::MAX),
                                    )
                                })
                                .collect();
                            SessionResult::Success(CommandResult::Found {
                                buffer_id,
                                revision,
                                spans,
                                offset: found.offset,
                                total_matches: found.total_matches,
                                next_offset: found.next_offset,
                                truncated: found.truncated,
                            })
                        }
                        Err(error) => SessionResult::Error {
                            message: error.message(),
                        },
                    };
                    (request_id, result)
                }
                TextOutcomeMessage::ReplacePlan {
                    request_id,
                    buffer_id,
                    revision,
                    outcome,
                } => {
                    let result = match outcome {
                        Ok(plan) => {
                            let ops = plan
                                .ops
                                .into_iter()
                                .map(|op| {
                                    (
                                        u64::try_from(op.range.start.0).unwrap_or(u64::MAX),
                                        u64::try_from(op.range.end.0).unwrap_or(u64::MAX),
                                        op.replacement,
                                    )
                                })
                                .collect();
                            SessionResult::Success(CommandResult::ReplacePlan {
                                buffer_id,
                                revision,
                                match_count: plan.match_count,
                                output_len: plan.output_len,
                                ops,
                            })
                        }
                        Err(error) => SessionResult::Error {
                            message: error.message(),
                        },
                    };
                    (request_id, result)
                }
                TextOutcomeMessage::SelectMatches {
                    request_id,
                    buffer_id,
                    revision,
                    outcome,
                } => {
                    let result = match outcome {
                        Ok(collected) => {
                            let spans = collected
                                .spans
                                .into_iter()
                                .map(|(start, end)| {
                                    (
                                        u64::try_from(start).unwrap_or(u64::MAX),
                                        u64::try_from(end).unwrap_or(u64::MAX),
                                    )
                                })
                                .collect();
                            SessionResult::Success(CommandResult::MatchesCollected {
                                buffer_id,
                                revision,
                                spans,
                                total_matches: collected.total_matches,
                                zero_width_count: collected.zero_width_count,
                            })
                        }
                        Err(error) => SessionResult::Error {
                            message: error.message(),
                        },
                    };
                    (request_id, result)
                }
                TextOutcomeMessage::KeepMatching {
                    request_id,
                    buffer_id,
                    revision,
                    outcome,
                } => {
                    let result = match outcome {
                        Ok(collected) => {
                            SessionResult::Success(CommandResult::KeepMatchingCollected {
                                buffer_id,
                                revision,
                                selection_indices: collected.selection_indices,
                                match_count: collected.match_count,
                            })
                        }
                        Err(error) => SessionResult::Error {
                            message: error.message(),
                        },
                    };
                    (request_id, result)
                }
            };
            // A cancel that raced the outcome drops the result: the
            // activation never reaches a caller (E-11).
            if let Some(flag) = self.text_cancels.lock_recovering().remove(&request_id)
                && flag.load(Ordering::Acquire)
            {
                continue;
            }
            self.pending_text.lock_recovering().remove(&request_id);
            self.record_completion(request_id, result);
        }
    }

    /// Plan-cap check against an already-held lock (the pump must not
    /// re-take the mutex it holds).
    pub(super) fn text_plans_full_locked(
        &self,
        plans: &std::collections::HashMap<u128, TextPlanEntry>,
    ) -> bool {
        plans
            .values()
            .filter(|entry| entry.consumed.is_none())
            .count()
            >= MAX_UNCONSUMED_TEXT_PLANS
    }

    pub(super) fn pump_open_completions(&self) {
        let mut ready = Vec::new();
        while let Ok(read) = self.open_results.try_recv() {
            ready.push(read);
        }
        if ready.is_empty() {
            return;
        }
        for read in ready {
            let Some(flight) = self.open_flights.lock_recovering().remove(&read.path) else {
                continue;
            };
            let result = self.install_open_read(read);
            // The former code held the completions lock across the open-flights
            // removal and the install; every lock now lives inside its owner
            // (S6: completions is only ever touched by `record_completion`).
            for request_id in flight.request_ids {
                self.record_completion(request_id, result.clone());
            }
        }
    }
}
