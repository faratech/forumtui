//! Session lifecycle: bootstrap, recovery, pollers, teardown, logout.
//!
//! Split out of `app.rs` (#714). A continuation `impl App` block, so no
//! type, signature or call site changed.

use super::*;

impl App {
    pub(super) fn clear_account_navigation(&mut self) {
        for screen in &mut self.screens {
            match screen {
                Screen::Home(home) => {
                    home.tree = screens::ForumTreeState::default();
                    home.list = screens::ThreadListState::default();
                    home.focus = screens::Pane::Tree;
                }
                Screen::ForumTree(tree) => *tree = screens::ForumTreeState::default(),
                _ => {}
            }
        }
        self.palette = None;
    }

    /// Cancelling a request epoch also releases the screen that awaited it.
    /// Drafts and loaded content survive a same-account credential rotation.
    pub(super) fn cancel_recovered_work(&mut self) {
        self.stop_pollers();
        self.abort_writes();
        self.stop_ask_task();
        self.begin_session();
        fn cancel(loading: &mut bool, error: &mut Option<String>) {
            if *loading {
                *loading = false;
                *error = Some("Session rechecked; retry the request.".into());
            }
        }
        for screen in &mut self.screens {
            match screen {
                Screen::Home(h) => {
                    cancel(&mut h.tree.loading, &mut h.tree.error);
                    cancel(&mut h.list.loading, &mut h.list.error);
                }
                Screen::ForumTree(s) => cancel(&mut s.loading, &mut s.error),
                Screen::ThreadList(s) => cancel(&mut s.loading, &mut s.error),
                Screen::ThreadView(s) => cancel(&mut s.loading, &mut s.error),
                Screen::ConversationView(s) => cancel(&mut s.loading, &mut s.error),
                Screen::Search(s) => cancel(&mut s.loading, &mut s.error),
                Screen::MediaGallery(s) => cancel(&mut s.loading, &mut s.error),
                Screen::Resources(s) => cancel(&mut s.loading, &mut s.error),
                Screen::ResourceView(s) => cancel(&mut s.loading, &mut s.error),
                Screen::Profile(s) => cancel(&mut s.loading, &mut s.error),
                Screen::Inbox(s) => {
                    cancel(&mut s.convos.loading, &mut s.convos.error);
                    cancel(&mut s.alerts.loading, &mut s.alerts.error);
                    if s.alerts_view_pending {
                        s.alerts_viewed = false;
                        s.alerts_view_id = 0;
                    }
                    s.alerts_view_pending = false;
                    if let Some(view) = &mut s.view {
                        cancel(&mut view.loading, &mut view.error);
                    }
                }
                Screen::Compose(s) => {
                    if s.busy || s.uploading {
                        s.error = Some("Session rechecked; review before retrying.".into());
                    }
                    s.busy = false;
                    s.uploading = false;
                }
                Screen::NewConversation(s) => {
                    if s.busy {
                        s.errors = vec!["Session rechecked; review before retrying.".into()];
                    }
                    s.busy = false;
                    s.sending = false;
                }
                _ => {}
            }
        }
    }

    /// Spawn work tied to the current authenticated session and retain an
    /// abort handle for the session boundary. Message-producing callers must
    /// also wrap their result with `session_msg`; aborting alone cannot remove
    /// a result that has already reached the channel.
    pub(super) fn spawn_session_task<F>(&mut self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.session_handles.retain(|h| !h.is_finished());
        self.session_handles.push(tokio::spawn(fut).abort_handle());
    }

    pub(super) fn abort_session_tasks(&mut self) {
        for handle in self.session_handles.drain(..) {
            handle.abort();
        }
    }

    pub(super) fn begin_session(&mut self) {
        self.abort_session_tasks();
        self.session_generation = self.session_generation.wrapping_add(1);
        self.images.reset_session();
    }

    /// All ordinary exits save locally before the runtime and terminal go away.
    /// Remote bookkeeping is bounded; draft durability never depends on it.
    pub(super) async fn shutdown(&mut self) {
        self.stop_pollers();
        self.abort_session_tasks();
        self.abort_writes();
        if let Some(task) = self.login_task.take() {
            task.abort();
        }
        if let Some(task) = self.update_task.take() {
            task.abort();
        }
        let read: Vec<_> = self
            .screens
            .iter()
            .filter_map(|screen| match screen {
                Screen::ThreadView(view)
                    if view.seen_date > view.reported_date && view.seen_date > 0 =>
                {
                    Some((view.thread.thread_id, view.seen_date))
                }
                _ => None,
            })
            .collect();
        while self.screens.len() > 1 {
            self.pop_screen_with_relay(false);
        }
        if self.me.is_some() {
            let api = self.api.clone();
            let _ = tokio::time::timeout(Duration::from_secs(2), async move {
                for (id, seen) in read {
                    let _ = api.mark_thread_read(id, Some(seen)).await;
                }
            })
            .await;
        }
        // A copy right before leaving still has to reach the clipboard.
        if let Some(work) = self.clipboard_work.last.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), work).await;
        }
        // Last, because anything above may have started one: the server
        // rotates the grant on a refresh, so leaving before the new one is
        // saved signs the reader out (#167).
        let _ = tokio::time::timeout(Duration::from_secs(5), self.client.settle_refresh()).await;
    }

    /// The Setup screen's submit (generic edition, first run): validate the
    /// answers, write `config.json`, and become that site in-process —
    /// client, stores, theme — then start sign-in. Every refusal goes back
    /// onto the screen as a row under the fields, never a silent no-op.
    pub(super) fn setup_site(&mut self, origin: &str, client_id: &str, name: &str) {
        let path = self.config_path.clone();
        let outcome = common::site::site_from_setup(origin, client_id, name).and_then(|site| {
            common::site::save_site(&path, &site)?;
            let client = WfApiClient::for_site(&site)?;
            Ok((site, client))
        });
        match outcome {
            Ok((site, client)) => self.adopt_site(site, client),
            Err(e) => {
                let message = match &e {
                    common::error::Error::Config(m) => m.clone(),
                    other => other.to_string(),
                };
                if let Some(Screen::Setup(s)) = self.screens.last_mut() {
                    s.errors = vec![message.clone()];
                }
                self.set_status(message);
            }
        }
    }

    /// Swap the process onto `site`: what `run` did at start, redone for a
    /// site that did not exist then. The Setup screen is popped and sign-in
    /// begins — a site just created has no session to restore.
    pub(super) fn adopt_site(&mut self, site: common::site::SiteConfig, client: WfApiClient) {
        let site = Arc::new(site);
        let client = Arc::new(client);
        self.site = site.clone();
        self.api = client.clone();
        self.client = client;
        self.draft_store = common::drafts::Store::for_site(&site.name);
        self.theme = Theme::detect_with(site.brand.chrome_bg);
        self.images.set_logo(None);
        while self.screens.len() > 1 {
            self.pop_screen();
        }
        if matches!(self.screens.last(), Some(Screen::Setup(_))) {
            self.screens.pop();
        }
        self.set_hint(format!(
            "Saved {} to {}",
            site.brand.name,
            self.config_path.display()
        ));
        self.push_screen(screens::home_state(true));
        self.push_screen(screens::login_state());
        self.begin_login();
    }

    pub(super) async fn bootstrap(&mut self) {
        self.screens.push(screens::home_state(true));
        if self.client.has_tokens().await {
            self.restore_session();
        } else {
            // No session: start the browser login immediately — zero keys.
            self.screens.push(screens::login_state());
            self.begin_login();
        }
    }

    /// Spawn the `api.me()` check that restores (or invalidates) a stored
    /// session. Split out of `bootstrap` so a transient failure's "press r
    /// to retry" (issue #551) can re-run exactly this step without pushing a
    /// second Home screen.
    pub(super) fn restore_session(&mut self) {
        if self.me.is_some() && self.client.requests_paused() {
            self.recheck_stored_session("session verification required".into());
            return;
        }
        self.set_hint("Restoring session…");
        let api = self.api.clone();
        let tx = self.tx.clone();
        let generation = self.bootstrap_generation;
        self.spawn_session_task(async move {
            let result = api.me().await.map_err(|e| TaskError::of(&e));
            tx.send(Msg::Bootstrap { generation, result }).ok();
        });
    }

    /// A live session lost its token (`Error::NoToken`). Before ending it,
    /// re-read `token.json` once: XF rotates the refresh token on every
    /// refresh, so a second instance sharing the config dir invalidates this
    /// one's in-memory grant while leaving a perfectly good token set on
    /// disk. Either outcome reports back through `Msg::Bootstrap` under this
    /// recheck's `generation` — success as `Ok`, "nothing to adopt" as an
    /// `Err(NoToken)` that ends the session exactly as a bare `SessionLost`
    /// used to (issue #557). Reporting through `Bootstrap` rather than
    /// `SessionLost` is deliberate (issue #587): a poller's own
    /// `Msg::SessionLost(NoToken | OAuth)` arriving in this same window
    /// describes the very grant this recheck is already replacing, and must
    /// be swallowed as stale rather than ending the session out from under
    /// the recovery — see the boundary in `handle_msg` and
    /// `session_recovery_pending`. Distinguishing the two message shapes is
    /// what lets that swallow apply to a poller's report without also
    /// swallowing this recheck's own verdict.
    pub(super) fn recheck_stored_session(&mut self, reason: String) {
        self.client.pause_requests();
        self.stop_pollers();
        self.session_recovery_tried = true;
        self.session_recovery_pending = true;
        self.session_recovery_started_at = Some(std::time::Instant::now());
        self.set_hint("Session token changed elsewhere — re-checking…");
        let client = self.client.clone();
        let tx = self.tx.clone();
        let generation = self.bootstrap_generation;
        self.spawn_session_task(async move {
            // Issue #591: make the recheck's report infallible instead of
            // racing a short timer. If this task exits — normally, on a
            // panic, or dropped by a runtime shutdown — without having sent
            // its own `Msg::Bootstrap`, this guard's `Drop` sends a fallback
            // `Err(NoToken)` under the same generation so the recovery
            // window is never left open by a task that silently died.
            struct ReportGuard {
                tx: mpsc::UnboundedSender<Msg>,
                generation: u64,
                reported: bool,
            }
            impl Drop for ReportGuard {
                fn drop(&mut self) {
                    if !self.reported {
                        self.tx
                            .send(Msg::Bootstrap {
                                generation: self.generation,
                                result: Err(TaskError {
                                    message: "session re-check ended unexpectedly".into(),
                                    code: None,
                                    max_page: None,
                                    kind: TaskErrorKind::NoToken,
                                }),
                            })
                            .ok();
                    }
                }
            }
            let mut guard = ReportGuard {
                tx: tx.clone(),
                generation,
                reported: false,
            };
            let result = match client.stored_session_candidate().await {
                Ok(Some(candidate)) => candidate
                    .verify_recovery()
                    .await
                    .map_err(|e| TaskError::of(&e)),
                Ok(None) => Err(TaskError {
                    message: reason,
                    code: None,
                    max_page: None,
                    kind: TaskErrorKind::NoToken,
                }),
                Err(e) => Err(TaskError::of(&e)),
            };
            guard.reported = true;
            tx.send(match result {
                Ok(verified) => Msg::RecoveryVerified {
                    generation,
                    verified: Box::new(verified),
                },
                Err(e) => Msg::Bootstrap {
                    generation,
                    result: Err(e),
                },
            })
            .ok();
        });
    }

    /// Arm the "no session, transient failure" retry state: `bootstrap_retry_needed`
    /// (so a plain `r` re-runs `restore_session()`), the Forums panel's own
    /// retry hint (so it stops spinning on "Loading forums…" for a load that
    /// will never come), and a length-capped status line (issue #561: an
    /// uncapped raw HTTP body pushed "press r to retry." off the end of a
    /// 120-column terminal). Shared by the startup restore's `Msg::Bootstrap
    /// { Err }` arm and, since issue #594, `Msg::LoginComplete { Err }` for a
    /// transient failure right after a successful token exchange — both
    /// leave `self.me` unset and a stored token that already works.
    pub(super) fn arm_bootstrap_retry(&mut self, e: &TaskError) {
        self.bootstrap_retry_needed = true;
        // The Forums panel must not spin on "Loading forums…" forever for a
        // failure that will never resolve on its own (no `NodesLoaded` is
        // coming — bootstrap never got that far) — show the same retry hint
        // there `render_forum_panel` already knows how to draw for
        // `NodesLoaded`'s own Err arm, instead of leaving the priming
        // spinner up with no session and no way to tell the user anything
        // went wrong (issue #561).
        if let Some(tree) = self.tree_mut() {
            tree.loading = false;
            tree.error = Some(cap_message(&e.message, RAW_MESSAGE_CAP));
        }
        // `chrome::status_line` clips an overlong `left` string from the
        // *right* to keep the write-gate widget on screen — so an uncapped
        // raw HTTP body here is exactly what pushed " — press r to retry."
        // off the end of a 120-column terminal (issue #561, the reported
        // bug). `TaskError::of` already caps the synthetic `"http_error"`
        // fallback at construction (`RAW_MESSAGE_CAP` = 80), but this
        // wrapper's own fixed text already spends ~50 cells before the
        // message even starts, so re-cap tighter here: this line's tail is
        // load-bearing and must survive regardless of how the `TaskError`
        // was built.
        const BOOTSTRAP_STATUS_MSG_CAP: usize = 30;
        self.set_hint(format!(
            "Can't reach {} ({}) — press r to retry.",
            self.site.host(),
            cap_message(&e.message, BOOTSTRAP_STATUS_MSG_CAP)
        ));
    }

    /// Force-clears a `session_recovery_pending` window that has run past
    /// `SESSION_RECOVERY_TIMEOUT_SECS` without the recheck task reporting
    /// back — called once per event-loop tick. Without this, a recheck task
    /// that dies silently (panics, is dropped, its channel send fails) would
    /// leave the window open forever, and with it every poller's
    /// `SessionLost` inside the window swallowed as "stale" forever: a
    /// genuinely signed-out session would then never reach the Login screen
    /// (issue #587).
    /// Returns true when the backstop fired this tick — the caller owes the
    /// screen one redraw (#674).
    pub(super) fn expire_session_recovery_timeout(&mut self) -> bool {
        if self.session_recovery_pending
            && let Some(started) = self.session_recovery_started_at
            && started.elapsed() >= Duration::from_secs(SESSION_RECOVERY_TIMEOUT_SECS)
        {
            self.session_recovery_pending = false;
            self.session_recovery_started_at = None;
            self.bootstrap_generation = self.bootstrap_generation.wrapping_add(1);
            self.client.pause_requests();
            self.cancel_recovered_work();
            // A deadline cannot turn an unverified grant into a session.
            // Keep local work, invalidate the late verdict, and offer retry.
            if self.me.is_some() {
                self.bootstrap_retry_needed = true;
                self.set_hint("Session verification timed out; requests paused. Press r to retry or Ctrl+L to sign out.");
            } else {
                self.end_session("Session check timed out; log in again.");
            }
            return true;
        }
        false
    }

    /// The single place a session ends. Every session-ending failure routes
    /// here from the message pump's boundary (and `logout` calls it too), so
    /// a client that has lost its grant can never keep rendering a signed-in
    /// header over panels that all say "not logged in" (issue #557).
    pub(super) fn end_session(&mut self, reason: &str) {
        self.stop_pollers();
        self.abort_session_tasks();
        // A write (reply/thread/DM) still waiting on the politeness gates
        // belongs to the session that started it: it must never be sent
        // once that session is over — least of all with the *next*
        // account's token (issue #567).
        self.abort_writes();
        // Anything already in flight belongs to the session being ended.
        self.bootstrap_generation = self.bootstrap_generation.wrapping_add(1);
        self.session_generation = self.session_generation.wrapping_add(1);
        self.images.reset_session();
        self.me = None;
        self.alerts_unread = 0;
        self.convos_unread = 0;
        // Every overlay/chord layer that owns the keyboard ahead of the
        // screen stack must be torn down too — otherwise it stays armed over
        // the freshly-pushed Login screen and can still act (issue #560):
        // the palette's `Enter` still runs `run_palette_target` with no
        // session, and an armed `g` chord still resolves on whatever key
        // follows.
        self.palette = None;
        self.show_help = false;
        self.prefix = Prefix::default();
        self.selection = None;
        self.keep_thread_position = None;
        self.bootstrap_retry_needed = false;
        self.session_recovery_tried = false;
        self.session_recovery_pending = false;
        self.session_recovery_started_at = None;
        // A `Screen::Login` already on top survives instead of being
        // dropped and replaced with a fresh Idle one (issue #570): a late
        // session-ending message can arrive while the sign-in screen is
        // already up mid-flow (a link showing, or a poll in flight), and
        // that flow's own link/stage must not be reset out from under the
        // user. Login can only ever be the top of the stack (the gate
        // invariant — nothing pushes over a session-less Login), so keeping
        // whichever one is already there is enough; only push a new one
        // when none survived.
        // Expiry is recoverable state for the same user. Unwind active
        // screens through local-only cleanup so an open composer is stashed
        // without spawning new work after cancellation. Explicit logout
        // clears the resulting local drafts immediately after this teardown.
        while self.screens.len() > 1 && !matches!(self.screens.last(), Some(Screen::Login(_))) {
            self.pop_screen_with_relay(false);
        }
        if !matches!(self.screens.last(), Some(Screen::Login(_))) {
            self.screens.push(screens::login_state());
        }
        // Issue #600: like the #590 identity-change teardown, the next
        // sign-in (same account or a different one) must not inherit this
        // session's Home list — its threads/unread marks (from nodes the
        // next account may not even be allowed to see), or a `loading` flag
        // stuck true forever if a load was in flight when the session ended
        // (its `ForumLoaded` arrives with nowhere to clear it — see the
        // boundary's `mark_retryable` fallthrough below). Resetting to
        // default also puts `prime_home_list`'s gate back to "empty, not
        // loading, node 0", so the next sign-in reloads Latest.
        self.clear_account_navigation();
        self.set_hint(reason);
    }

    pub(super) fn start_pollers(&mut self) {
        // Defensive: a stray second call (there should never be one with the
        // callers below, but this keeps the invariant "at most one poller
        // pair running" regardless) stops the previous pair first rather
        // than doubling the poll rate.
        self.stop_pollers();
        // The website's composer drafts (#716). Not a poller — one fetch each
        // time a session goes live, which is also what picks up a reply
        // started in the browser since the last run.
        self.sync_drafts();
        // Alerts poller: unread count for the status bar.
        let api = self.api.clone();
        let tx = self.tx.clone();
        let generation = self.session_generation;
        self.poller_handles.push(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(common::config::ALERT_POLL_SECS)).await;
                match api.alerts(1).await {
                    Ok(page) => {
                        let unread = page.alerts.iter().filter(|a| !a.viewed()).count() as u32;
                        tx.send(session_msg(
                            generation,
                            Msg::Notice(format!("alerts:{unread}")),
                        ))
                        .ok();
                    }
                    // A poller is the first thing to notice a session that
                    // has quietly ended (the user is reading, nothing else
                    // is calling the API). Report that instead of dropping
                    // it, and stop — `end_session` aborts us anyway, but a
                    // send failure must not leave this loop spinning
                    // (issue #557).
                    Err(e) => {
                        let err = TaskError::of(&e);
                        if err.ends_session() {
                            tx.send(session_msg(generation, Msg::SessionLost(err))).ok();
                            return;
                        }
                    }
                }
            }
        }));
        // Conversations unread poller.
        let api = self.api.clone();
        let tx = self.tx.clone();
        let generation = self.session_generation;
        self.poller_handles.push(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(common::config::CONVERSATION_POLL_SECS))
                    .await;
                match api.conversations(1).await {
                    Ok(page) => {
                        let unread =
                            common::models::count_unread_conversations(&page.conversations);
                        tx.send(session_msg(
                            generation,
                            Msg::Notice(format!("convos:{unread}")),
                        ))
                        .ok();
                    }
                    // See the alerts poller above (issue #557).
                    Err(e) => {
                        let err = TaskError::of(&e);
                        if err.ends_session() {
                            tx.send(session_msg(generation, Msg::SessionLost(err))).ok();
                            return;
                        }
                    }
                }
            }
        }));
    }

    /// A single immediate alerts+conversations unread-count fetch, without
    /// waiting for the pollers' own first sleep (45s/90s — issue #590). Used
    /// right after `start_pollers()` when the identity behind a live session
    /// just changed, so the header shows the NEW account's real badge counts
    /// promptly instead of sitting on the zeroed placeholder for up to 90s.
    /// Best-effort: a failure here is silently dropped exactly like a single
    /// missed poller tick — the next real poll (or a session-ending error,
    /// reported the usual way) still happens on schedule.
    pub(super) fn poll_unread_now(&mut self) {
        let api = self.api.clone();
        let tx = self.tx.clone();
        let generation = self.session_generation;
        self.spawn_session_task(async move {
            if let Ok(page) = api.alerts(1).await {
                let unread = page.alerts.iter().filter(|a| !a.viewed()).count() as u32;
                tx.send(session_msg(
                    generation,
                    Msg::Notice(format!("alerts:{unread}")),
                ))
                .ok();
            }
        });
        let api = self.api.clone();
        let tx = self.tx.clone();
        let generation = self.session_generation;
        self.spawn_session_task(async move {
            if let Ok(page) = api.conversations(1).await {
                let unread = common::models::count_unread_conversations(&page.conversations);
                tx.send(session_msg(
                    generation,
                    Msg::Notice(format!("convos:{unread}")),
                ))
                .ok();
            }
        });
    }

    /// Spawn a write (reply, new thread, DM) tied to the current session.
    ///
    /// The handle is kept so `end_session` can abort the task: a write sits
    /// in `api_gate`/`write_gate` long before it touches the token, so
    /// without this a `^S` abandoned by `Ctrl+L` still posted the draft the
    /// user believed discarded — under whatever token the client held by
    /// the time the gate opened (issue #567). Finished handles are pruned
    /// on the way in so the list cannot grow across a long session.
    pub(super) fn spawn_write<F>(&mut self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.write_handles.retain(|h| !h.is_finished());
        self.write_handles.push(tokio::spawn(fut).abort_handle());
    }

    /// Abort every in-flight write and forget its handle (issue #567).
    pub(super) fn abort_writes(&mut self) {
        for h in self.write_handles.drain(..) {
            h.abort();
        }
    }

    /// Abort every poller spawned by `start_pollers` and forget its handles.
    /// Called on logout so a signed-out session stops hitting `/alerts` and
    /// `/conversations` — and so the next login's `start_pollers` starts a
    /// fresh pair instead of adding to whatever was already running
    /// (issue #524).
    pub(super) fn stop_pollers(&mut self) {
        for h in self.poller_handles.drain(..) {
            h.abort();
        }
    }

    /// Start a login flow, superseding any flow already running.
    ///
    /// Enter is advertised as "restart login" on the whole Login screen, so it
    /// has to work while the client is polling too: a denied approval, a
    /// failed Turnstile/2FA or a lost link otherwise stranded the user for the
    /// link's full 10-minute TTL (issue #547). The previous task is aborted
    /// and the generation bumped, so neither its poll loop nor a message that
    /// outraced the abort can touch the new flow.
    pub(super) fn begin_login(&mut self) {
        if self.logout_pending {
            self.set_hint("Signing out locally — login will be available in a moment.");
            return;
        }
        if let Some(task) = self.login_task.take() {
            task.abort();
        }
        self.login_generation = self.login_generation.wrapping_add(1);
        let generation = self.login_generation;
        let mut mode = self.site.login;
        if let Some(Screen::Login(ls)) = self.screens.last_mut() {
            ls.busy = true;
            ls.error = None;
            ls.stage = crate::screens::LoginStage::Idle;
            ls.url.clear();
            ls.paste.clear();
            ls.paste_cursor = 0;
            mode = ls.login_mode();
        }
        let tx = self.tx.clone();
        let client = self.client.clone();
        let browser_opener = self.browser_opener;
        let site = self.site.clone();
        let (paste_tx, paste_rx) = mpsc::unbounded_channel();
        self.login_paste_tx = Some(paste_tx);
        let handle = tokio::spawn(async move {
            if let Err(message) = run_login_flow(
                &tx,
                client,
                generation,
                browser_opener,
                site,
                mode,
                paste_rx,
            )
            .await
            {
                tx.send(Msg::LoginFailed {
                    generation,
                    message,
                })
                .ok();
            }
        });
        self.login_task = Some(handle.abort_handle());
    }

    // ---- paste handling (bracketed paste and clipboard) ----

    pub fn logout(&mut self) {
        if self.logout_pending {
            return;
        }
        self.logout_pending = true;
        let client = self.client.clone();
        let tx = self.tx.clone();
        let ua = self.site.user_agent();
        let generation = self.session_generation.wrapping_add(1);
        tokio::spawn(async move {
            // Take the token set out of memory and erase the store *all at
            // once*, before either revoke round-trip — `take_tokens` holds
            // the token lock across the snapshot and the forget, so a
            // poller's refresh rotating the grant cannot interleave between
            // them, and the revoke calls below use the snapshot, never the
            // live session (issue #574's window, plus the narrower one the
            // old `token_set()` + `forget_tokens()` pair still had). Each
            // revoke call can take up to CONNECT 10s + REQUEST 30s (a slow
            // site, a CF challenge, a stalled connection — exactly the
            // conditions under which people sign out and back in), and a
            // sign-in completed inside it lands its fresh tokens via
            // `set_tokens()` afterward, which this snapshot never touches.
            let (tokens, forgotten) = match client.take_tokens().await {
                Ok(tokens) => (tokens, Ok(())),
                Err(e) => (None, Err(e)),
            };
            let snapshot_result = forgotten.as_ref().map(|_| ()).map_err(ToString::to_string);
            tx.send(Msg::LogoutSnapshot {
                generation,
                result: snapshot_result,
            })
            .ok();
            // Revoke the refresh token first and the access token second,
            // each with its `token_type_hint` — the endpoint defaults to
            // `access_token`, so the old single call left the 90-day refresh
            // token valid for anyone holding a copy of `token.json`
            // (issue #527). A failure here is reported, never swallowed:
            // against stock XenForo this call cannot currently succeed for a
            // public PKCE client (its revoke endpoint requires the
            // `client_secret` this client deliberately does not have), and a
            // silent "Logged out." would hide that the tokens are still
            // live. The server-side fix is a relay in the TuiLink add-on and
            // is out of this client's scope.
            let mut failed: Vec<&str> = Vec::new();
            if let Some(tokens) = tokens {
                match common::http::build_with_ua(&ua) {
                    Ok(http) => {
                        for (token, hint) in [
                            (&tokens.refresh_token, "refresh_token"),
                            (&tokens.access_token, "access_token"),
                        ] {
                            if token.is_empty() {
                                continue;
                            }
                            let base = client.base_url();
                            if let Err(e) = common::oauth::revoke(
                                &http,
                                base,
                                token,
                                Some(hint),
                                client.client_id(),
                            )
                            .await
                            {
                                tracing::warn!("logout: {hint} was not revoked server-side: {e}");
                                failed.push(hint);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("logout: no HTTP client to revoke with: {e}");
                        failed.push("refresh_token");
                    }
                }
            }
            let result = match forgotten {
                Err(e) => Err(e.to_string()),
                Ok(()) if !failed.is_empty() => Err(format!(
                    "the server kept {} valid \u{2014} sign out in a browser to end the session",
                    failed.join(" and ").replace('_', " ")
                )),
                Ok(()) => Ok(()),
            };
            tx.send(Msg::LoggedOut { generation, result }).ok();
        });
        // Same teardown as any other session end — including the generation
        // bump that drops a `Msg::Bootstrap` still in flight from a restore
        // the user just signed out of (issue #557).
        self.end_session("Logged out.");
        // Unsent drafts are this account's private writing: signing out must
        // not leave them on disk for whoever signs in next (#715). A session
        // that merely *expires* keeps them — that user is coming back. The
        // teardown above first routes an open composer through `pop_screen`,
        // so clear only after it has had the chance to stash the text.
        self.clear_all_drafts();
    }

    // ---- message handling ----
}
