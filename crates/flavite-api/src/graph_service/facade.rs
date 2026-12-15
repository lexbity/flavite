use super::*;
use crate::flavite::Flavite;

impl Flavite {
    /// The newest base graph frame, if the service has published one.
    /// A non-blocking atomic load: the UI never waits on the feed or layout
    /// worker (§12.1).
    #[must_use]
    pub fn graph_frame(&self) -> Option<Arc<GraphFrame>> {
        self.graph.frame()
    }

    /// Whether the published graph covers every current open buffer instance.
    /// A new edit immediately makes the old relationships visibly updating.
    pub fn graph_is_current(&self) -> bool {
        self.graph
            .frame()
            .is_some_and(|frame| frame.projection.buffer_stamp == self.session.graph_buffer_stamp())
    }

    pub fn graph_request_scope(
        &self,
        token: GraphViewToken,
        scope: flavite_graph::GraphScope,
    ) -> Result<(), &'static str> {
        self.graph.request_scope(ScopeRequest { token, scope })
    }

    pub fn graph_release_scope(&self, tab: u128) {
        self.graph.release_scope(tab);
    }

    /// Honest service phase for the graph view's loading/error states.
    #[must_use]
    pub fn graph_status(&self) -> GraphServiceStatus {
        self.graph.status()
    }

    /// Bounded graph service counters for diagnostics (§13.4).
    #[must_use]
    pub fn graph_metrics(&self) -> GraphServiceMetrics {
        self.graph.metrics()
    }

    /// Explicitly re-install the layout worker from the current base
    /// (worker-panic recovery and the graph view's Retry control).
    pub fn graph_relayout(&self) {
        self.graph.relayout();
    }

    /// Force the graph service to re-evaluate now (scope changes, test and
    /// doctor kicks). Never skip-able — scope changes alter output at an
    /// unchanged index version.
    pub fn graph_reevaluate(&self) {
        self.graph.reevaluate();
    }

    /// Read the vault's graph-pins document (W07/TD-11).
    ///
    /// # Errors
    /// Typed user-state failures; a read-only vault can still read.
    pub fn read_graph_pins(&self) -> Result<Option<StoredUserState>, FlaviteError> {
        self.vault_user_state
            .read_graph_pins()
            .map_err(FlaviteError::UserState)
    }

    /// Write the vault's graph-pins document under a generation receipt.
    ///
    /// Read-only vaults reject writes with a typed error: device-local
    /// layout/preferences still save (§11.2), but graph pins modify vault
    /// user state.
    ///
    /// # Errors
    /// Typed user-state failures, including the read-only refusal and
    /// generation mismatch.
    pub fn write_graph_pins(
        &self,
        expected_generation: u64,
        payload: &[u8],
    ) -> Result<u64, FlaviteError> {
        self.vault_user_state
            .write_graph_pins(expected_generation, payload, !self.read_only)
            .map_err(FlaviteError::UserState)
    }

    /// Test-only seam: point the theme store at an explicit root so
    /// integration fixtures stay hermetic (the production store resolves
    /// the OS data directory, which tests must never touch). Never part
    /// of the production path.
    #[doc(hidden)]
    pub fn set_theme_store_for_test(&mut self, store: crate::themes::ThemeStore) {
        self.themes = Some(store);
    }

    /// Test-only seam: point the graph feed at an explicit cache database
    /// so integration fixtures with an injected index actor are exercised
    /// end-to-end. Never part of the production path.
    #[doc(hidden)]
    pub fn set_graph_db_path_for_test(&mut self, path: PathBuf) {
        self.graph = crate::graph_service::GraphService::start_with_index_watch(
            path,
            Some(Arc::clone(&self.session)),
            self.generation_watch.clone(),
        );
        self.queries.set_graph(Arc::clone(&self.graph));
    }

    /// Test-only seam: recreate the graph service with an explicit
    /// generation watch (RFC-0005 S5) — fixtures that own a
    /// [`flavite_index::GenerationSignal`] hand its watch here so index
    /// commits reach the service through the same event spine as
    /// production. Never part of the production path.
    #[doc(hidden)]
    pub fn set_graph_service_for_test(
        &mut self,
        path: PathBuf,
        index_watch: Option<Arc<flavite_index::GenerationWatch>>,
    ) {
        self.generation_watch = index_watch;
        self.set_graph_db_path_for_test(path);
    }
}
