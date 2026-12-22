//! `Action` execution and the fetches it spawns.
//!
//! Split out of `app.rs` (#714). A continuation `impl App` block, so no
//! type, signature or call site changed.

use super::*;

impl App {
    pub(super) fn execute_action(&mut self, action: Action) {
        let submission = match &action {
            Action::SubmitReply { thread_id, .. } => {
                Some(common::drafts::DraftKey::ThreadReply(*thread_id))
            }
            Action::SubmitThread { node_id, .. } => {
                Some(common::drafts::DraftKey::NewThread(*node_id))
            }
            Action::SubmitEdit { post_id, .. } => {
                Some(common::drafts::DraftKey::EditPost(*post_id))
            }
            _ => None,
        };
        if let Some(key) = submission
            && let Some(Screen::Compose(c)) = self.screens.iter_mut().rev().find(|s| {
                matches!(s, Screen::Compose(c) if c.target.as_ref().is_some_and(|t| t.draft_key() == key) && c.uploading)
            })
        {
            c.busy = false;
            self.set_status("Still uploading — one moment.");
            return;
        }
        // Crash durability for the words in flight (#815): before a submit
        // leaves for the network, mirror its composer into the local drafts
        // store. `close_sent_composer` discards the mirror on success.
        match &action {
            Action::SubmitReply { thread_id, .. } => {
                self.stash_inflight_submission(common::drafts::DraftKey::ThreadReply(*thread_id));
            }
            Action::SubmitThread { node_id, .. } => {
                self.stash_inflight_submission(common::drafts::DraftKey::NewThread(*node_id));
            }
            Action::SubmitEdit { post_id, .. } => {
                self.stash_inflight_submission(common::drafts::DraftKey::EditPost(*post_id));
            }
            Action::SubmitConvoReply { id, .. } => {
                self.stash_inflight_submission(common::drafts::DraftKey::ConversationReply(*id));
            }
            _ => {}
        }
        match action {
            Action::None => {}
            Action::Notice(msg) => self.set_status(msg),
            Action::OpenAskAi => self.open_ask_ai(),
            Action::AskAi(question) => self.ask_ai(question),
            Action::AskAiCancel => {
                self.stop_ask_task();
                self.set_status("Stopped.");
            }
            Action::AskAiNewChat => self.new_ask_ai_chat(),
            Action::PopScreen => {
                self.pop_screen();
            }
            Action::Quit => self.should_quit = true,
            Action::OpenThreadList(mut node_id, mut title) => {
                let mut target_url = None;
                if let Some(tree) = self.tree()
                    && let Some(node) = tree.nodes.iter().find(|n| n.node_id == node_id)
                {
                    if node.node_type == "Category" {
                        if let Some(child) =
                            screens::browse::category_forum(&tree.nodes, node.node_id)
                        {
                            node_id = child.node_id;
                            title = child.title.clone();
                        } else {
                            self.set_status("This category has no forum to open.");
                            return;
                        }
                    } else if matches!(node.node_type.as_str(), "LinkForum" | "Page") {
                        target_url = node.view_url.clone();
                    }
                }
                if let Some(url) = target_url {
                    self.open_url(&url);
                } else {
                    self.open_list(node_id, title);
                }
            }
            Action::OpenLatestThreads => self.open_list(0, "Latest posts".to_string()),
            Action::OpenThread(thread) => self.open_thread(&thread),
            Action::OpenProfile(user_id, name) => self.open_profile(user_id, &name),
            Action::OpenMemberContent {
                user_id,
                username,
                content,
            } => {
                let display_title = format!("{username}'s {content}");
                let s = screens::SearchState {
                    query: format!("by: {username} ({content})"),
                    input_mode: false,
                    loading: true,
                    // The screen remembers it is a member's content list, so
                    // paging and `t` re-issue `search_member` instead of
                    // searching for that label (issue #548).
                    member: Some((user_id, content.clone())),
                    content_type: if content == "post" { 2 } else { 1 },
                    ..Default::default()
                };
                self.push_screen(Screen::Search(s));
                self.load_member_content(user_id, content, 1);
                self.set_hint(format!("Searching {display_title}…"));
            }
            Action::OpenConversation(conv) => self.open_conversation(conv),
            Action::LoadForum(node_id, page) => self.load_forum(node_id, page),
            Action::LoadThread(id, page) => self.load_thread(id, page),
            Action::LoadConversations(page) => self.load_conversations(page),
            // Paging inside a conversation the user already opened.
            Action::LoadConversation(id, page) => self.load_conversation(id, page, true),
            Action::LoadAlerts => self.load_alerts(),
            Action::SwitchInboxTab(tab) => self.open_inbox(tab),
            Action::LoadNodes => {
                if let Some(tree) = self.tree_mut() {
                    tree.loading = true;
                    tree.error = None;
                }
                self.load_nodes();
            }
            Action::RunSearchQuery(query) => self.run_search_query(query),
            Action::OpenMediaGallery => {
                self.push_screen(Screen::MediaGallery(screens::MediaListState {
                    page: 1,
                    loading: true,
                    category_title: "All media".into(),
                    ..Default::default()
                }));
                self.load_media(None, 1);
                self.load_media_categories();
            }
            Action::OpenResources => {
                self.push_screen(Screen::Resources(screens::ResourceListState {
                    page: 1,
                    loading: true,
                    ..Default::default()
                }));
                self.load_resources(1);
            }
            Action::LoadMedia { category, page } => self.load_media(category, page),
            Action::LoadResources(page) => self.load_resources(page),
            Action::LoadMediaCategories => self.load_media_categories(),
            Action::OpenResource(id) => {
                self.push_screen(Screen::ResourceView(screens::ResourceViewState {
                    id,
                    loading: true,
                    ..Default::default()
                }));
                self.load_resource(id);
            }
            Action::LoadResource(id) => self.load_resource(id),
            Action::PlayVideo { url, title } => {
                // #711 played this in a pane. Measured, that cost 7.2 Mbit/s
                // of terminal traffic on half-blocks and 26 Mbit/s on kitty
                // — for a 360p video the reader could have watched at about
                // 1 — with every byte of it flowing through the production
                // web server. The picture was not worth the pipe, so a video
                // opens where videos are cheap: the browser.
                let _ = title;
                self.open_url(&url);
            }
            Action::OpenImage(open) => {
                self.push_screen(Screen::ImageView(screens::ImageViewState::of(*open)));
            }
            Action::LoadMemberContent {
                user_id,
                content,
                page,
            } => self.load_member_content(user_id, content, page),
            Action::MarkThreadRead(id) => self.mark_thread_read(id, None),
            Action::MarkForumRead(node_id) => {
                let api = self.api.clone();
                let tx = self.tx.clone();
                let generation = self.session_generation;
                self.spawn_session_task(async move {
                    let result = api
                        .mark_forum_read(node_id)
                        .await
                        .map_err(|e| TaskError::of(&e));
                    tx.send(session_msg(generation, Msg::MarkedRead(result)))
                        .ok();
                });
            }
            Action::MarkAlertRead(id) => self.mark_alert_read(id),
            Action::MarkConversationRead(id) => self.mark_conversation_read(id),
            Action::ReactPost(post_id) => {
                // A like is an attributed server-side mutation like any other
                // write: it belongs to the session that started it and must
                // be aborted by `end_session` (issue #567's rule), not sent
                // under whatever token is live by the time it fires.
                let api = self.api.clone();
                let tx = self.tx.clone();
                let thread_id = self.top_thread_id();
                let generation = self.session_generation;
                self.spawn_write(async move {
                    let result = api
                        .react_post(post_id, 1)
                        .await
                        .map_err(|e| TaskError::of(&e));
                    tx.send(session_msg(
                        generation,
                        Msg::PostToggled {
                            thread_id,
                            verb: PostVerb::Like,
                            result,
                        },
                    ))
                    .ok();
                });
            }
            Action::VotePost(post_id, vote_type) => {
                let api = self.api.clone();
                let tx = self.tx.clone();
                let verb = PostVerb::of_vote(&vote_type);
                let thread_id = self.top_thread_id();
                let generation = self.session_generation;
                self.spawn_write(async move {
                    let result = api
                        .vote_post(post_id, &vote_type)
                        .await
                        .map_err(|e| TaskError::of(&e));
                    tx.send(session_msg(
                        generation,
                        Msg::PostToggled {
                            thread_id,
                            verb,
                            result,
                        },
                    ))
                    .ok();
                });
            }
            Action::OpenDrafts => self.open_drafts(),
            Action::RetryImage(key) => {
                self.images.retry_source(&key);
                self.set_status("Retrying…");
            }
            Action::ResumeDraft(key) => self.resume_draft(key),
            Action::DropDraft(key) => {
                self.discard_draft(key);
                self.set_status("Draft deleted.");
                // Rebuild in place rather than popping: deleting one draft
                // should leave you looking at the rest.
                self.refresh_draft_rows();
            }
            Action::DiscardDraft => {
                if let Some(Screen::Compose(c)) = self.screens.last()
                    && let Some(key) = c.target.as_ref().map(|t| t.draft_key())
                {
                    self.discard_draft(key);
                    self.set_status("Draft discarded.");
                }
            }
            Action::StartReply(thread) => self.reply_to_thread(&thread),
            Action::StartEditPost(thread, post) => {
                // Seeded with what is there now, caret at the start: an edit
                // usually fixes the top of a post, not appends to it.
                self.push_screen(Screen::Compose(screens::ComposeState {
                    target: Some(ComposeTarget::EditPost {
                        post_id: post.post_id,
                        thread_id: thread.thread_id,
                        thread_title: thread.title.clone(),
                    }),
                    author: self.me_name(),
                    body: post.message.clone(),
                    seed_body: post.message.clone(),
                    ..Default::default()
                }));
            }
            Action::UploadAttachment { path, context } => {
                let api = self.client.clone();
                let tx = self.tx.clone();
                let generation = self.session_generation;
                let Some(composer) = self.screens.iter().rev().find_map(|screen| match screen {
                    Screen::Compose(c) => c.target.as_ref().map(|target| target.draft_key()),
                    _ => None,
                }) else {
                    return;
                };
                // This composer's own key: another one further down the
                // stack must not donate its files (#179).
                let key = self.compose_attachment_key_for(composer);
                if let Some(Screen::Compose(c)) = self.screens.last_mut() {
                    c.uploading = true;
                    c.error = None;
                }
                self.spawn_write(async move {
                    let result = App::upload_from_path(&api, &path, context, key.as_deref()).await;
                    tx.send(session_msg(
                        generation,
                        Msg::AttachmentUploaded { composer, result },
                    ))
                    .ok();
                });
            }
            Action::SubmitEdit { post_id, message } => {
                let api = self.api.clone();
                let key =
                    self.compose_attachment_key_for(common::drafts::DraftKey::EditPost(post_id));
                let tx = self.tx.clone();
                let generation = self.session_generation;
                self.spawn_write(async move {
                    let result = api
                        .edit_post(post_id, &message, key.as_deref())
                        .await
                        .map_err(|e| TaskError::of(&e));
                    tx.send(session_msg(generation, Msg::PostEdited { post_id, result }))
                        .ok();
                });
            }
            Action::DeletePost { post_id, thread_id } => {
                let api = self.api.clone();
                let tx = self.tx.clone();
                let generation = self.session_generation;
                self.spawn_write(async move {
                    // Soft delete, always: it is what XF's own UI does and it
                    // leaves the post recoverable. A hard delete from a
                    // terminal keystroke is not a thing this client offers.
                    let result = api
                        .delete_post(post_id, false)
                        .await
                        .map_err(|e| TaskError::of(&e));
                    tx.send(session_msg(
                        generation,
                        Msg::PostDeleted { thread_id, result },
                    ))
                    .ok();
                });
            }
            Action::MarkSolution { post_id, thread_id } => {
                let api = self.api.clone();
                let tx = self.tx.clone();
                let generation = self.session_generation;
                self.spawn_write(async move {
                    let result = api
                        .mark_solution(post_id)
                        .await
                        .map_err(|e| TaskError::of(&e));
                    tx.send(session_msg(
                        generation,
                        Msg::SolutionMarked { thread_id, result },
                    ))
                    .ok();
                });
            }
            Action::StartReplyQuoting(thread, post) => {
                // The quote block is built to WindowsForum's ContentIntegrity
                // contract (#707): `post:`/`member:` naming the real source
                // and its author, and the body stripped of nested quotes the
                // way XF's own "reply with quote" strips them. Anything else
                // is recorded as an altered quote on save.
                let quote = common::bbcode::quote_block(
                    &post.username,
                    post.post_id,
                    post.user_id,
                    &post.message,
                );
                self.reply_to_thread_with(&thread, quote);
            }
            Action::StartReplyConversation(conv) => self.reply_to_conversation(&conv),
            Action::StartNewThread(node_id) => self.new_thread(node_id),
            Action::StartNewConversation(recipient) => {
                let mut state = screens::NewConversationState::default();
                if let Some(r) = recipient {
                    state.recipients = format!("{r}, ");
                    // Char count, not byte length — editor.rs cursors are
                    // char indices, and a non-ASCII username (e.g. "Zoë")
                    // has more bytes than chars (issue #535).
                    state.recipients_cursor = state.recipients.chars().count();
                    state.field = 1;
                }
                self.push_screen(Screen::NewConversation(state));
            }
            Action::SubmitReply { thread_id, message } => {
                let api = self.api.clone();
                let tx = self.tx.clone();
                let generation = self.session_generation;
                let composer = common::drafts::DraftKey::ThreadReply(thread_id);
                // Whatever this draft uploaded under: without the key the
                // files are attached to nothing (#709).
                let key = self.compose_attachment_key_for(composer);
                self.spawn_write(async move {
                    let result = api
                        .reply(thread_id, &message, key.as_deref())
                        .await
                        .map_err(|e| TaskError::of(&e));
                    tx.send(session_msg(generation, Msg::ReplySent { composer, result }))
                        .ok();
                });
            }
            Action::SubmitThread {
                node_id,
                title,
                message,
            } => {
                let api = self.api.clone();
                let tx = self.tx.clone();
                let composer = common::drafts::DraftKey::NewThread(node_id);
                let key = self.compose_attachment_key_for(composer);
                let generation = self.session_generation;
                self.spawn_write(async move {
                    let result = api
                        .create_thread(node_id, &title, &message, key.as_deref())
                        .await
                        .map_err(|e| TaskError::of(&e));
                    tx.send(session_msg(
                        generation,
                        Msg::ThreadCreated { composer, result },
                    ))
                    .ok();
                });
            }
            Action::SubmitConvoReply { id, message } => {
                let api = self.api.clone();
                let tx = self.tx.clone();
                let generation = self.session_generation;
                let composer = common::drafts::DraftKey::ConversationReply(id);
                self.spawn_write(async move {
                    let result = api
                        .reply_conversation(id, &message)
                        .await
                        .map_err(|e| TaskError::of(&e));
                    tx.send(session_msg(
                        generation,
                        Msg::ConvoReplySent { composer, result },
                    ))
                    .ok();
                });
            }
            Action::ResolveRecipients(names, _title, _body) => {
                // The NewConversation screen keeps title/body; we only resolve
                // names to ids and report back per name.
                for name in names {
                    let api = self.api.clone();
                    let tx = self.tx.clone();
                    let name_clone = name.clone();
                    let generation = self.session_generation;
                    self.spawn_session_task(async move {
                        let id = api
                            .find_user(&name_clone)
                            .await
                            .map(|u| u.map(|u| u.user_id))
                            .map_err(|e| TaskError::of(&e));
                        tx.send(session_msg(
                            generation,
                            Msg::RecipientResolved {
                                name: name_clone,
                                id,
                            },
                        ))
                        .ok();
                    });
                }
            }
            Action::LoginBegin => self.begin_login(),
            Action::SetupSite {
                origin,
                client_id,
                name,
            } => self.setup_site(&origin, &client_id, &name),
            Action::LoginPaste(text) => match &self.login_paste_tx {
                Some(tx) if tx.send(text).is_ok() => {
                    if let Some(Screen::Login(ls)) = self.screens.last_mut() {
                        ls.error = None;
                    }
                    self.set_hint("Checking the pasted address…");
                }
                _ => self.set_status("No sign-in in progress — press Enter to begin."),
            },
            Action::LoginCycleMode => {
                let (next, restart) = match self.screens.last_mut() {
                    Some(Screen::Login(ls)) => {
                        // Cycle from the mode the screen is actually in: an
                        // Auto flow that fell back to loopback (or paste)
                        // displays that mode with no override set, so
                        // anchoring on `login_mode()` — the site default —
                        // made `m` from a loopback screen select the relay
                        // a stock site does not have, a failing flow before
                        // the one the reader asked for.
                        let current = ls.stage.mode().unwrap_or_else(|| ls.login_mode());
                        let next = current.next();
                        ls.mode_override = Some(next);
                        (next, !matches!(ls.stage, screens::LoginStage::Idle))
                    }
                    _ => return,
                };
                self.set_hint(format!(
                    "Login mode: {} — {}",
                    next.as_str(),
                    match next {
                        common::site::LoginMode::Auto => "the site's relay if it has one, else a browser on this machine, else paste",
                        common::site::LoginMode::TuiLink => "the site's short-link relay (any device)",
                        common::site::LoginMode::Loopback => "a browser on this machine returns the code by itself",
                        common::site::LoginMode::Paste => "paste the address the browser lands on",
                    }
                ));
                if restart {
                    self.begin_login();
                }
            }
            Action::PasteClipboard => {
                let mut text = self.clipboard.clone();
                if text.is_empty()
                    && let Some(sys) = common::osc::read_from_system_clipboard()
                {
                    text = sys;
                }
                if text.is_empty() {
                    self.set_status(
                        "Nothing copied yet — drag, double-click, or use system clipboard.",
                    );
                    return;
                }
                self.handle_paste(text);
            }
            Action::OscCopy(value) => {
                self.copy_text(&value);
                self.set_status("Copied to your clipboard (OSC 52 + system clipboard).");
            }
            Action::OpenUrl(url) => self.open_url(&url),
        }
    }

    // ---- the go-to palette and the `g` chord ----

    /// Read a file and upload it as an attachment (#709).
    ///
    /// The read is capped: a terminal client is not the place to push a
    /// 500 MB file at the forum, and XF would refuse it anyway — better to
    /// say so before spending the upload.
    pub(super) async fn upload_from_path(
        api: &common::api::WfApiClient,
        path: &str,
        context: screens::AttachContext,
        key: Option<&str>,
    ) -> TaskResult<(String, common::models::Attachment)> {
        use screens::AttachContext;
        // Local failures (no file, too big) are `Other`: the session is
        // not implicated. API failures keep their `TaskError::of` shape so
        // a 401/NoToken reaches the session boundary (issue #88) instead
        // of dying here as a flattened display string.
        let local = |message: String| TaskError {
            message,
            code: None,
            max_page: None,
            kind: TaskErrorKind::Other,
        };
        let expanded = shellexpand_home(path);
        let meta = std::fs::metadata(&expanded).map_err(|e| local(format!("{expanded}: {e}")))?;
        if !meta.is_file() {
            return Err(local(format!("{expanded} is not a file.")));
        }
        if meta.len() > MAX_UPLOAD_BYTES {
            return Err(local(format!(
                "{expanded} is {} MB; the limit here is {} MB.",
                meta.len() / (1024 * 1024),
                MAX_UPLOAD_BYTES / (1024 * 1024)
            )));
        }
        let bytes = std::fs::read(&expanded).map_err(|e| local(format!("{expanded}: {e}")))?;
        let filename = std::path::Path::new(&expanded)
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_else(|| "upload".to_string());
        let mime = mime_for(&filename);
        let ctx: Vec<(&str, String)> = match context {
            AttachContext::Thread(id) => vec![("context[thread_id]", id.to_string())],
            AttachContext::Node(id) => vec![("context[node_id]", id.to_string())],
            AttachContext::Post(id) => vec![("context[post_id]", id.to_string())],
        };
        api.upload_attachment("post", &ctx, filename, bytes, mime, key)
            .await
            .map_err(|e| TaskError::of(&e))
    }

    /// The attachment key of the composer that writes to `key`, if it
    /// uploaded anything (#709). By target, so that a buried composer can
    /// never donate its files to another write.
    pub(super) fn compose_attachment_key_for(
        &self,
        key: common::drafts::DraftKey,
    ) -> Option<String> {
        self.screens.iter().rev().find_map(|s| match s {
            Screen::Compose(c)
                if c.target
                    .as_ref()
                    .is_some_and(|target| target.draft_key() == key) =>
            {
                c.attachment_key.clone()
            }
            _ => None,
        })
    }

    /// Mark what was actually read (#694).
    ///
    /// Called when a thread view leaves the stack: the thread is marked read
    /// up to the newest post that was on screen, never to "now" — XF's
    /// mark-read takes a date and refuses to move the marker backwards, so a
    /// half-read thread stays half unread exactly as it would on the site.
    /// Nothing is sent when nothing new was seen, so backing in and out of a
    /// thread does not spend a request each time.
    pub(super) fn report_read(&mut self, view: &screens::ThreadViewState) {
        let seen = view.seen_date;
        if seen <= 0 || seen <= view.reported_date {
            return;
        }
        let id = view.thread.thread_id;
        // The client's own lists must agree without a refetch, the way the
        // conversation list already flips its row (#694).
        let fully_read =
            view.page >= view.last_page.max(1) && view.posts.iter().all(|p| p.post_date <= seen);
        if fully_read {
            for screen in self.screens.iter_mut() {
                let list = match screen {
                    Screen::Home(h) => &mut h.list,
                    Screen::ThreadList(l) => l,
                    _ => continue,
                };
                for t in list.threads.iter_mut() {
                    if t.thread_id == id {
                        t.is_unread = false;
                    }
                }
            }
        }
        self.mark_thread_read(id, Some(seen));
    }

    /// Infinite scroll (#700): keep the list ahead of the reader.
    ///
    /// Distinct from the automatic viewport fill in `Msg::ForumLoaded`: this
    /// one only fires once the selection is within a screenful of the last
    /// loaded row, so it cannot run without the reader moving.
    ///
    /// The viewport fill (#699) tops a list up to what the pane can show;
    /// this is the same idea carried forward as they move — once the
    /// selection is within a screenful of the last loaded row, the next
    /// server page is fetched and appended. One page in flight at a time
    /// (`loading` is the interlock), so a fast scroll walks forward a page
    /// per reply instead of firing a burst at the gate.
    ///
    /// Called once per tick rather than from the key handlers, so the wheel,
    /// the keys, `G`, and a click all feed it through one path.
    pub(super) fn autoload_more(&mut self) {
        let Some(screen) = self.screens.last_mut() else {
            return;
        };
        let list = match screen {
            Screen::Home(h) => &mut h.list,
            Screen::ThreadList(l) => l,
            _ => return,
        };
        if list.loading || list.error.is_some() || list.visible == 0 {
            return;
        }
        if list.more_failed.is_some_and(|f| !f.may_retry(list.sel)) {
            return;
        }
        let rows = list.threads.len();
        let next = list.page.max(1) + list.pages_loaded.max(1);
        if next > list.last_page {
            return;
        }
        // A screenful of lead, so the rows are there before the reader
        // arrives rather than after.
        let lead = list.visible;
        if rows == 0 || list.sel + lead < rows {
            return;
        }
        let node_id = list.node_id;
        let seq = list.load_seq;
        list.loading = true;
        list.more_failed = None;
        // No budget spent here (#705): this fires because the reader has
        // scrolled to within a screenful of the end, which is intent. The
        // budget bounds the *automatic* fill, which runs without anyone
        // asking and is the one that ran away.
        self.load_forum_page(node_id, next, true, seq);
    }

    pub(super) fn next_load_id(&mut self) -> u64 {
        self.next_load_id = self.next_load_id.wrapping_add(1).max(1);
        self.next_load_id
    }

    pub fn load_conversations(&mut self, page: u32) {
        let load_id = self.next_load_id();
        if let Some(inbox) = self.inbox_mut() {
            inbox.convos.load_id = load_id;
            inbox.convos.loading = true;
        }
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api.conversations(page).await.map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::ConversationsLoaded {
                    page,
                    load_id,
                    result,
                },
            ))
            .ok();
        });
    }

    pub fn load_alerts(&mut self) {
        let load_id = self.next_load_id();
        if let Some(inbox) = self.inbox_mut() {
            inbox.alerts.load_id = load_id;
            inbox.alerts.loading = true;
        }
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api.alerts(1).await.map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::AlertsLoaded { load_id, result },
            ))
            .ok();
        });
    }

    pub fn mark_conversation_read(&mut self, id: u32) {
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api
                .mark_conversation_read(id)
                .await
                .map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::ConversationMarked(id, result),
            ))
            .ok();
        });
    }

    /// A fresh load into the topmost list showing `node_id`: mints a new
    /// generation, so every reply still in flight for this list is now stale
    /// and will be dropped (#705).
    pub fn load_forum(&mut self, node_id: u32, page: u32) {
        let seq = self.mint_list_seq();
        if let Some(list) = self.list_mut_for(node_id) {
            restart_list_load(list, seq);
        }
        self.load_forum_page(node_id, page, false, seq);
    }

    /// `load_forum` for Home's own list pane, whatever is stacked above it:
    /// the topmost list showing the same node may be a pushed one.
    pub(super) fn load_home_forum(&mut self, node_id: u32, page: u32) {
        let seq = self.mint_list_seq();
        if let Some(Screen::Home(h)) = self.screens.first_mut() {
            restart_list_load(&mut h.list, seq);
        }
        self.load_forum_page(node_id, page, false, seq);
    }

    fn mint_list_seq(&mut self) -> u64 {
        let seq = self.next_list_seq;
        self.next_list_seq += 1;
        seq
    }

    /// `append` marks a viewport-fill page (#699) — see `Msg::ForumLoaded`.
    /// `seq` is the generation the caller is filling for, never a new one.
    pub fn load_forum_page(&mut self, node_id: u32, page: u32, append: bool, seq: u64) {
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = if node_id == 0 {
                api.threads(page)
                    .await
                    .map(|r| ForumReply {
                        forum: Forum {
                            node_id: 0,
                            title: "Latest posts".to_string(),
                            ..Default::default()
                        },
                        threads: r.threads,
                        pagination: r.pagination,
                        sticky: Vec::new(),
                    })
                    .map_err(|e| TaskError::of(&e))
            } else {
                api.forum(node_id, page)
                    .await
                    .map_err(|e| TaskError::of(&e))
            };
            tx.send(session_msg(
                session_generation,
                Msg::ForumLoaded {
                    node_id,
                    page,
                    append,
                    seq,
                    result,
                },
            ))
            .ok();
        });
    }

    // ---- where forum/thread-list state lives ----
    //
    // Home owns both a tree and a list; the pre-redesign ForumTree/ThreadList
    // screens still exist for pushes from search, alerts and the narrow
    // layout. These three helpers are the single place that knows both shapes,
    // so a message handler never has to.

    /// The thread whose view is topmost, 0 without one: which page a like or
    /// a vote on one of its posts has to refresh.
    fn top_thread_id(&self) -> u32 {
        self.screens
            .iter()
            .rev()
            .find_map(|s| match s {
                Screen::ThreadView(v) => Some(v.thread.thread_id),
                _ => None,
            })
            .unwrap_or(0)
    }

    pub fn load_thread(&mut self, id: u32, page: u32) {
        let load_id = self.next_load_id();
        if let Some(view) = self.screens.iter_mut().rev().find_map(|s| match s {
            Screen::ThreadView(view) if view.thread.thread_id == id => Some(view),
            _ => None,
        }) {
            view.load_id = load_id;
            view.loading = true;
            view.loading_page = page.max(1);
        }
        self.fetch_thread(id, page, load_id);
    }

    /// A post of thread `id` changed: fetch the page it is open at again and
    /// leave the reader where they are.
    ///
    /// Not while another page is on its way: the refresh would take that
    /// load's place and pull the reader back (#191).
    pub(super) fn refresh_thread(&mut self, id: u32) {
        let page = self.screens.iter().rev().find_map(|s| match s {
            Screen::ThreadView(v) if id > 0 && v.thread.thread_id == id => {
                (!v.turning_page()).then_some(v.page.max(1))
            }
            _ => None,
        });
        if let Some(page) = page {
            self.keep_thread_position = Some((id, page));
            self.load_thread(id, page);
        }
    }

    /// The request half of `load_thread`, for a caller that has already
    /// stamped `load_id` on the exact view the reply is for — the
    /// overshot-page retry, whose view need not be the topmost one showing
    /// that thread.
    pub(super) fn fetch_thread(&mut self, id: u32, page: u32, load_id: u64) {
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api.thread(id, page).await.map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::ThreadLoaded {
                    id,
                    page,
                    load_id,
                    result,
                },
            ))
            .ok();
        });
    }

    pub fn mark_thread_read(&mut self, id: u32, date: Option<i64>) {
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api
                .mark_thread_read(id, date)
                .await
                .map_err(|e| TaskError::of(&e));
            tx.send(session_msg(session_generation, Msg::MarkedRead(result)))
                .ok();
        });
    }

    pub fn mark_alert_read(&mut self, id: u32) {
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api.mark_alert_read(id).await.map_err(|e| TaskError::of(&e));
            tx.send(session_msg(session_generation, Msg::AlertMarked(result)))
                .ok();
        });
    }

    pub fn load_nodes(&mut self) {
        let load_id = self.next_load_id();
        if let Some(tree) = self.tree_mut() {
            tree.load_id = load_id;
            tree.loading = true;
        }
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api.nodes().await.map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::NodesLoaded { load_id, result },
            ))
            .ok();
        });
    }

    /// `mark_read` must be `true` only for a load the user asked for (opening
    /// a conversation, paging inside it, the post-reply reload) — never for
    /// the dual-pane Inbox priming its view pane (issue #541).
    pub fn load_conversation(&mut self, id: u32, page: u32, mark_read: bool) {
        let load_id = self.next_load_id();
        if let Some(view) = self.screens.iter_mut().rev().find_map(|s| match s {
            Screen::ConversationView(view) if view.conversation.conversation_id == id => Some(view),
            Screen::Inbox(inbox) => inbox
                .view
                .as_mut()
                .filter(|view| view.conversation.conversation_id == id),
            _ => None,
        }) {
            view.load_id = load_id;
            view.loading = true;
        }
        self.fetch_conversation(id, page, mark_read, load_id);
    }

    /// The request half of `load_conversation`, as `fetch_thread`.
    pub(super) fn fetch_conversation(&mut self, id: u32, page: u32, mark_read: bool, load_id: u64) {
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api
                .conversation(id, page)
                .await
                .map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::ConversationLoaded {
                    id,
                    page,
                    load_id,
                    mark_read,
                    result,
                },
            ))
            .ok();
        });
    }

    /// One page of a member's threads or posts (issue #548). Member content
    /// comes from `/search/member`, which takes the user id and `content`
    /// directly — the Search screen's `query` there is a display label, not a
    /// search term, so it must never be sent as one.
    pub fn load_member_content(&mut self, user_id: u32, content: String, page: u32) {
        self.set_hint("Searching…");
        let generation = self.begin_search_load(None);
        let session_generation = self.session_generation;
        let api = self.api.clone();
        let tx = self.tx.clone();
        self.spawn_session_task(async move {
            let result = api
                .search_member(user_id, &content, page)
                .await
                .map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::SearchDone {
                    generation,
                    page,
                    result,
                },
            ))
            .ok();
        });
    }

    pub fn run_search_query(&mut self, query: SearchQuery) {
        let generation = self.begin_search_load(Some(query.clone()));
        let session_generation = self.session_generation;
        let api = self.api.clone();
        let tx = self.tx.clone();
        let page = query.page;
        self.set_hint("Searching…");
        self.spawn_session_task(async move {
            let result = api
                .search_advanced(&query)
                .await
                .map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::SearchDone {
                    generation,
                    page,
                    result,
                },
            ))
            .ok();
        });
    }

    /// Fetch one page of the XFMG media catalog, whole or by category
    /// (issues #680, #697).
    pub fn load_media(&mut self, category: Option<u32>, page: u32) {
        let load_id = self.next_load_id();
        if let Some(gallery) = self.screens.iter_mut().rev().find_map(|s| match s {
            Screen::MediaGallery(gallery) => Some(gallery),
            _ => None,
        }) {
            gallery.load_id = load_id;
            gallery.loading = true;
        }
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api
                .media_list(category, page)
                .await
                .map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::MediaLoaded {
                    page,
                    load_id,
                    result,
                },
            ))
            .ok();
        });
    }

    /// The gallery's category tree (#697).
    pub fn load_media_categories(&mut self) {
        let load_id = self.next_load_id();
        if let Some(gallery) = self.screens.iter_mut().rev().find_map(|s| match s {
            Screen::MediaGallery(gallery) => Some(gallery),
            _ => None,
        }) {
            gallery.categories_load_id = load_id;
        }
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api.media_categories().await.map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::MediaCategoriesLoaded { load_id, result },
            ))
            .ok();
        });
    }

    /// One resource, for the in-client page (#697).
    pub fn load_resource(&mut self, id: u32) {
        let load_id = self.next_load_id();
        if let Some(view) = self.screens.iter_mut().rev().find_map(|s| match s {
            Screen::ResourceView(view) if view.id == id => Some(view),
            _ => None,
        }) {
            view.load_id = load_id;
            view.loading = true;
        }
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api.resource(id).await.map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::ResourceViewLoaded {
                    id,
                    load_id,
                    result,
                },
            ))
            .ok();
        });
    }

    /// Fetch one page of the XFRM resource catalog (issue #680).
    pub fn load_resources(&mut self, page: u32) {
        let load_id = self.next_load_id();
        if let Some(resources) = self.screens.iter_mut().rev().find_map(|s| match s {
            Screen::Resources(resources) => Some(resources),
            _ => None,
        }) {
            resources.load_id = load_id;
            resources.loading = true;
        }
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api
                .resources_list(page)
                .await
                .map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::ResourceLoaded {
                    page,
                    load_id,
                    result,
                },
            ))
            .ok();
        });
    }

    /// Mint the next search-load identity and mark the topmost Search
    /// screen as the one waiting on it. Every search load originates from a
    /// Search screen (it is pushed before its first fetch), so the screen
    /// arm always matches in practice; if it somehow does not, the minted
    /// number is stamped on no screen and the reply can never be adopted.
    pub(super) fn begin_search_load(&mut self, query: Option<SearchQuery>) -> u64 {
        self.search_generation += 1;
        let generation = self.search_generation;
        if let Some(search) = self.screens.iter_mut().rev().find_map(|s| match s {
            Screen::Search(search) => Some(search),
            _ => None,
        }) {
            search.generation = generation;
            search.asked = query;
        }
        generation
    }

    /// Load one image off the UI thread: disk cache first, then the site
    /// through `api_gate`, then decode + encode on a blocking task. Only the
    /// finished payload crosses back, as `Msg::ImageLoaded`.
    #[cfg(feature = "images")]
    pub(super) fn spawn_image_load(&mut self, pending: crate::images::Pending) {
        let Some(picker) = self.images.picker() else {
            return;
        };
        let client = self.client.clone();
        let disk = self.images.disk();
        let tx = self.tx.clone();
        let slots = self.image_slots.clone();
        let session_generation = self.session_generation;
        let logo = self.images.logo();
        self.spawn_session_task(async move {
            // Decoration waits its turn behind at most a couple of siblings;
            // `image_gate` then spaces the ones that get through, in a lane of
            // its own so nothing here delays an interactive call (issue #543).
            let Ok(permit) = slots.acquire_owned().await else {
                return;
            };
            let key = pending.store_key();
            let result = crate::images::load(&client, &disk, picker, &pending, permit, logo).await;
            tx.send(session_msg(
                session_generation,
                Msg::ImageLoaded { key, result },
            ))
            .ok();
        });
    }

    #[cfg(not(feature = "images"))]
    pub(super) fn spawn_image_load(&mut self, _pending: crate::images::Pending) {}

    pub fn open_url(&mut self, url: &str) {
        if url.is_empty() {
            return;
        }
        let target = match resolve_open_url(url, self.client.base_url()) {
            Ok(target) => target,
            Err(scheme) => {
                self.set_status(format!("Refused to open \"{scheme}:\" link."));
                return;
            }
        };
        // Remote sessions: even if the opener targets the wrong machine, the
        // URL is now in the user's local clipboard.
        self.copy_text(&target);
        self.set_status(format!("Opening {target} (also copied to clipboard)"));
        let _ = (self.browser_opener)(&target);
    }
}

// ---- Ask the AI ----

impl App {
    /// `g k` / the palette's "Ask the AI". One screen at a time: asking to
    /// open it while it is on top is a no-op, not a second conversation.
    pub(super) fn open_ask_ai(&mut self) {
        if !self.site.features.ask_ai {
            self.set_status("Ask the AI is not available on this site.");
            return;
        }
        if matches!(self.screens.last(), Some(Screen::AskAi(_))) || self.navigation_is_blocked() {
            return;
        }
        self.push_screen(Screen::AskAi(screens::AskAiState::new()));
        self.load_ai_usage();
    }

    fn load_ai_usage(&mut self) {
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        self.spawn_session_task(async move {
            let result = api.ai_usage().await.map_err(|e| TaskError::of(&e));
            tx.send(session_msg(session_generation, Msg::AiUsageLoaded(result)))
                .ok();
        });
    }

    fn ask_ai_screen(&mut self, turn: Option<u64>) -> Option<&mut screens::AskAiState> {
        self.screens.iter_mut().rev().find_map(|s| match s {
            Screen::AskAi(a) if turn.is_none_or(|t| a.turn_seq == t) => Some(a),
            _ => None,
        })
    }

    /// Ask the question on the Ask screen on top of the stack.
    pub(super) fn ask_ai(&mut self, question: String) {
        self.ask_generation = self.ask_generation.wrapping_add(1);
        let turn = self.ask_generation;
        let Some(Screen::AskAi(a)) = self.screens.last_mut() else {
            return;
        };
        // chat.php can rebuild a conversation it lost from the transcript,
        // but only if it hears that one exists (`has_local_history`).
        let has_local_history = a
            .turns
            .iter()
            .any(|t| t.state == screens::AskTurnState::Done && !t.answer.trim().is_empty());
        a.turns.push(screens::AskTurn {
            question: question.clone(),
            ..Default::default()
        });
        a.busy = true;
        a.turn_seq = turn;
        a.follow = true;
        a.dirty = true;
        let request = common::ai::AskRequest {
            message: question,
            conversation_id: a.conversation_id.clone(),
            turn_id: common::ai::new_id("t"),
            has_local_history,
            ..Default::default()
        };
        self.spawn_ask(turn, request);
    }

    /// Run one turn: the answer's frames go to the screen as they arrive
    /// (`Msg::AskAiEvent`), then the request's own outcome (`AskAiDone`).
    fn spawn_ask(&mut self, turn: u64, request: common::ai::AskRequest) {
        if let Some(task) = self.ask_task.take() {
            task.abort();
        }
        let api = self.api.clone();
        let tx = self.tx.clone();
        let session_generation = self.session_generation;
        let handle = tokio::spawn(async move {
            let (events, mut incoming) = tokio::sync::mpsc::unbounded_channel();
            let forward = async {
                while let Some(event) = incoming.recv().await {
                    tx.send(session_msg(
                        session_generation,
                        Msg::AskAiEvent { turn, event },
                    ))
                    .ok();
                }
            };
            // `ask_ai` drops its sender when it returns, which ends
            // `forward` after the last frame — so Done never overtakes one.
            let (result, ()) = tokio::join!(api.ask_ai(&request, events), forward);
            let result = result.map_err(|e| TaskError::of(&e));
            tx.send(session_msg(
                session_generation,
                Msg::AskAiDone { turn, result },
            ))
            .ok();
        });
        // Session work like any other (`end_session` aborts it), and ours to
        // stop on Esc, a new chat or the screen leaving.
        self.session_handles.retain(|h| !h.is_finished());
        self.session_handles.push(handle.abort_handle());
        self.ask_task = Some(handle.abort_handle());
    }

    /// Stop the answer in flight. Its frames already queued are dropped by
    /// the generation bump, and the turn says it was stopped rather than
    /// sitting half-written as if more were coming.
    pub(super) fn stop_ask_task(&mut self) {
        if let Some(task) = self.ask_task.take() {
            task.abort();
        }
        self.ask_generation = self.ask_generation.wrapping_add(1);
        let generation = self.ask_generation;
        for screen in &mut self.screens {
            if let Screen::AskAi(a) = screen
                && a.busy
            {
                a.busy = false;
                // The generation bump only guards the event frames: a queued
                // AskAiDone still matched this screen's turn_seq, overwrote
                // Cancelled with Failed — or, from the history_required arm,
                // re-issued the question the reader just stopped (#55). The
                // screen now waits on a generation that will never finish,
                // which is what "stopped" means.
                a.turn_seq = generation;
                if let Some(t) = a.turns.last_mut()
                    && t.state == screens::AskTurnState::Streaming
                {
                    t.state = screens::AskTurnState::Cancelled;
                }
                a.dirty = true;
            }
        }
    }

    /// A fresh conversation: new server-side context, empty transcript. What
    /// was being typed stays.
    fn new_ask_ai_chat(&mut self) {
        self.stop_ask_task();
        if let Some(Screen::AskAi(a)) = self.screens.last_mut() {
            let fresh = screens::AskAiState {
                site: a.site.clone(),
                usage: a.usage.take(),
                input: std::mem::take(&mut a.input),
                cursor: a.cursor,
                ..screens::AskAiState::new()
            };
            *a = fresh;
            self.set_status("New chat.");
        }
    }

    pub(super) fn on_ask_event(&mut self, turn: u64, event: common::ai::AiEvent) {
        use common::ai::AiEvent;
        use screens::AskTurnState;
        let mut finished = false;
        let Some(a) = self.ask_ai_screen(Some(turn)).filter(|a| a.busy) else {
            return;
        };
        let Some(t) = a.turns.last_mut() else { return };
        match event {
            AiEvent::Delta(text) => t.answer.push_str(&text),
            AiEvent::Progress { id, label, done } => {
                if let Some(step) = t.steps.iter_mut().find(|s| s.0 == id) {
                    if !label.is_empty() {
                        step.1 = label;
                    }
                    step.2 |= done;
                } else if !done && !label.is_empty() {
                    t.steps.push((id, label, false));
                }
            }
            AiEvent::Citation { url, title } => {
                if !t.citations.iter().any(|(u, _)| *u == url) {
                    t.citations.push((url, title));
                }
            }
            AiEvent::Completed => {
                t.state = AskTurnState::Done;
                a.busy = false;
                finished = true;
            }
            AiEvent::Failed {
                message,
                retry_after,
                ..
            } => {
                t.state = AskTurnState::Failed(match retry_after {
                    Some(d) => format!("{message} Try again in {}s.", d.as_secs().max(1)),
                    None => message,
                });
                a.busy = false;
            }
        }
        a.dirty = true;
        if finished {
            // The allowance just changed.
            self.load_ai_usage();
        }
    }

    pub(super) fn on_ask_done(&mut self, turn: u64, result: TaskResult<()>) {
        use screens::AskTurnState;
        let Some(a) = self.ask_ai_screen(Some(turn)) else {
            return;
        };
        let Some(t) = a.turns.last_mut() else { return };
        match result {
            Ok(()) => {
                if a.busy {
                    // The parser always ends a stream with a verdict, so a
                    // busy screen here lost its reader; say so rather than
                    // spin forever.
                    a.busy = false;
                    if t.state == AskTurnState::Streaming {
                        t.state = AskTurnState::Failed("No answer came back.".into());
                    }
                }
            }
            Err(e) => {
                // chat.php lost the conversation and wants the transcript to
                // rebuild it (the web client resends the same way). Once —
                // and only on a live turn: a stopped screen must neither
                // re-issue its question nor wear a Failed it did not ask
                // for (#55).
                if a.busy
                    && e.code.as_deref() == Some("history_required")
                    && !t.resent_with_history
                    && t.answer.is_empty()
                {
                    t.resent_with_history = true;
                    let question = t.question.clone();
                    let earlier = a.turns.len() - 1;
                    let history: Vec<(common::ai::Role, String)> = a.turns[..earlier]
                        .iter()
                        .filter(|t| t.state == AskTurnState::Done && !t.answer.trim().is_empty())
                        .flat_map(|t| {
                            [
                                (common::ai::Role::User, t.question.clone()),
                                (common::ai::Role::Assistant, t.answer.clone()),
                            ]
                        })
                        .collect();
                    let conversation_id = a.conversation_id.clone();
                    self.ask_generation = self.ask_generation.wrapping_add(1);
                    let next = self.ask_generation;
                    if let Some(a) = self.ask_ai_screen(Some(turn)) {
                        a.turn_seq = next;
                    }
                    self.spawn_ask(
                        next,
                        common::ai::AskRequest {
                            message: question,
                            conversation_id,
                            turn_id: common::ai::new_id("t"),
                            history,
                            ..Default::default()
                        },
                    );
                    return;
                }
                // The failure belongs to a live turn only: a stopped
                // screen's turn_seq no longer matches, but belt-and-braces —
                // the Ok arm has the same guard.
                if a.busy {
                    a.busy = false;
                    t.state = AskTurnState::Failed(ask_error_text(&e));
                }
            }
        }
        a.dirty = true;
    }

    pub(super) fn on_ai_usage(&mut self, result: TaskResult<common::ai::AiUsage>) {
        match result {
            Ok(usage) => {
                let chip = usage.summary();
                for screen in &mut self.screens {
                    if let Screen::AskAi(a) = screen {
                        a.usage = chip.clone();
                    }
                }
            }
            // Decoration: the question still works without the chip.
            Err(e) => tracing::debug!("AI usage unavailable: {}", e.message),
        }
    }
}

/// What a refused turn says on its own row.
fn ask_error_text(e: &TaskError) -> String {
    match (e.kind, e.code.as_deref()) {
        (TaskErrorKind::Api(404), _) => {
            "Ask the AI is not available on this site right now.".into()
        }
        (_, Some("member_required")) => "Sign in again to ask the assistant.".into(),
        (_, Some("conversation_busy")) => {
            "The previous answer is still being finished \u{2014} try again in a moment.".into()
        }
        _ => e.message.clone(),
    }
}

/// Stamp a fresh load generation onto `list` (#705). A fresh load also
/// starts the window over: leaving `pages_loaded` where the previous forum
/// left it made the first fill ask for `page + pages_loaded` — page 4 of a
/// forum just opened.
fn restart_list_load(list: &mut screens::ThreadListState, seq: u64) {
    list.load_seq = seq;
    list.pages_loaded = 1;
    list.fill_budget = FILL_PAGE_BUDGET;
}
