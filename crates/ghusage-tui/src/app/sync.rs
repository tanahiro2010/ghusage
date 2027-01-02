impl App {
    /// Rebuilds current reports after data or selection changes.
    pub fn refresh(&mut self) -> Option<Effect> {
            self.reload();
            if !self.background_sync {
                self.message = Some("reloaded from cache (offline)".into());
                return None;
            }
            if self.sync.running {
                self.message = Some("reloaded from cache; sync already running".into());
                return None;
            }
            self.message = Some("reloaded from cache; syncing in the background".into());
            self.start_sync()
        }

        /// Marks a sync as started and asks the event loop to run it.
    pub fn start_sync(&mut self) -> Option<Effect> {
            if !self.background_sync || self.sync.running {
                return None;
            }
            self.sync.running = true;
            self.sync.progress = Some("connecting".into());
            self.sync.last_error = None;
            Some(Effect::StartSync(self.period))
        }

    /// Applies a background synchronization message to UI state.
    pub fn on_sync(&mut self, msg: SyncMsg) {
            match msg {
                SyncMsg::Started { auth } => {
                    self.sync.running = true;
                    self.sync.auth = auth;
                    self.sync.progress = Some("starting".into());
                }
                SyncMsg::Progress(p) => {
                    self.sync.running = true;
                    self.sync.progress = Some(p);
                }
                SyncMsg::Unreachable => {
                    self.replace_not_fetched(NotFetchedReason::Unreachable);
                }
                SyncMsg::RateLimit(r) => self.sync.rate_limit = Some(r),
                SyncMsg::Finished {
                    complete,
                    failures,
                    summary,
                    not_fetched,
                } => {
                    self.not_fetched = not_fetched;
                    self.sync.running = false;
                    self.sync.progress = None;
                    self.sync.last_complete = Some(complete);
                    self.sync.last_summary = Some(summary);
                    self.sync.warnings = failures;
                    self.sync.last_error = None;
                    self.reload();
                }
                SyncMsg::Failed(e) => {
                    self.sync.running = false;
                    self.sync.progress = None;
                    self.sync.last_error = Some(e);
                    if self.not_fetched == Some(NotFetchedReason::SyncPending) {
                        self.not_fetched = Some(NotFetchedReason::SyncFailed);
                    }
                }
            }
        }

    /// Keeps `None`: a later failure does not undo what was fetched.
    const fn replace_not_fetched(&mut self, reason: NotFetchedReason) {
        if self.not_fetched.is_some() {
            self.not_fetched = Some(reason);
        }
    }

        /// The clock used for relative ranges.
    pub fn now(&self) -> Timestamp {
            (self.clock)()
        }
    }
