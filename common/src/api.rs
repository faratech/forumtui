//! The API seam. `WfApi` is the trait every screen consumes; `WfApiClient` is
//! the real implementation over reqwest with Bearer auth, silent token
//! refresh, and the politeness gates. Tests substitute their own `WfApi`.
//!
//! (Single file by necessity: a trait impl cannot be split across modules.)

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use time::OffsetDateTime;
use tokio::sync::Mutex;

use crate::config;
use crate::error::{Error, Result};
use crate::models::*;
use crate::oauth;
use crate::ratelimit::Gate;
use crate::token::{self, TokenSet};

/// A replacement whose identity has been checked, but is not active yet.
pub struct VerifiedSession {
    client: WfApiClient,
    user: User,
}

impl VerifiedSession {
    /// The event loop calls this after cancelling the previous request epoch.
    /// A newer sibling grant makes the verification stale; never overwrite it.
    pub fn commit(mut self) -> Result<(WfApiClient, User)> {
        let expected = self.client.recovery_source.take().ok_or(Error::NoToken)?;
        // Never contended: `verify_recovery` awaited every call this client
        // made, and nobody else has it.
        let mut live = self
            .client
            .tokens
            .clone()
            .try_lock_owned()
            .map_err(|_| Error::Handshake("the replacement session is still in use".into()))?;
        let mut tokens = live.clone().ok_or(Error::NoToken)?;
        tokens.origin = self.client.base.clone();
        tokens.client_id = self.client.client_id.clone();
        if !self.client.store.replace_if_matches(&expected, &tokens)? {
            return Err(Error::Handshake(
                "token file changed during verification; retry the session check".into(),
            ));
        }
        *self.client.on_disk.lock().expect("on-disk grant") = Some(tokens.clone());
        *live = Some(tokens);
        *self.client.recovery_tokens.lock().expect("recovery cache") = None;
        Ok((self.client, self.user))
    }
}

pub struct WfApiClient {
    http: reqwest::Client,
    /// `fetch_bytes`'s clients for every URL outside our own API: no bearer,
    /// and no non-public destination (#130). `own_image_http` is the
    /// `OwnMedia` lane, the forum's exact origin on a media path, and the
    /// only one that keeps a non-public address for the forum's own name
    /// (#146). `content` decides which lane a URL takes.
    image_http: reqwest::Client,
    own_image_http: reqwest::Client,
    content: Arc<crate::http::ContentPolicy>,
    /// Shared with the task that refreshes it (`Refresh`), which holds the
    /// lock until the new grant is live and saved.
    tokens: Arc<Mutex<Option<TokenSet>>>,
    store: token::Store,
    /// The grant this client last read from or wrote to `store`. Not always
    /// the live one: a save can fail (#168). It is what tells our own older
    /// grant on disk from one another instance wrote.
    on_disk: Arc<std::sync::Mutex<Option<TokenSet>>>,
    requests_paused: AtomicBool,
    /// Recovery refreshes stay private until `/me` verifies their identity.
    recovery_source: Option<TokenSet>,
    /// A rotated candidate must survive a failed `/me` or a late verdict.
    /// This cache is never consulted by ordinary request dispatch.
    recovery_tokens: Arc<std::sync::Mutex<Option<RecoveryTokens>>>,
    /// Site origin, captured at construction rather than read from the
    /// process environment per call (issue #565): a client can then be
    /// pointed somewhere harmless for a whole test regardless of what any
    /// other thread is doing to `WFTUI_BASE_URL`.
    base: String,
    /// The OAuth client this session was issued to; sent with every refresh
    /// and revoke. Public (PKCE) — no secret anywhere.
    client_id: String,
    pub api_gate: Arc<Gate>,
    pub search_gate: Arc<Gate>,
    pub write_gate: Arc<Gate>,
    /// Decoration only (`fetch_bytes`): a separate lane so a screenful of
    /// thumbnails can never sit in front of the request the user is waiting
    /// on (issue #543).
    pub image_gate: Arc<Gate>,
    /// Hosts outside the forum that answered an image fetch with a 429, and
    /// when each may be asked again (#170). `image_gate` is one lane for
    /// every image, so only the forum's own 429 holds that.
    image_cooldowns: Arc<std::sync::Mutex<HashMap<String, tokio::time::Instant>>>,
    /// How long one content fetch (its redirect walk included) may take
    /// from its first send: `REQUEST_TIMEOUT`, shortened only by tests.
    content_timeout: Duration,
    /// Ask the AI turns (`ask_ai`): chat.php's own 3 s spacing, kept apart
    /// from `api_gate` so a question never delays the next navigation.
    pub ai_gate: Arc<Gate>,
}

#[derive(Clone)]
struct RecoveryTokens {
    source: TokenSet,
    current: TokenSet,
}

/// One token refresh, with everything it needs to finish by itself.
///
/// XF rotates the refresh token on every refresh and revokes the old one in
/// the same request, so from the moment the server answers, that answer is
/// the only copy of the session. It must not belong to a call that can be
/// cancelled: `valid_token` runs this in its own task and only awaits it
/// (#167). The token lock travels with it, so every other caller waits for
/// the outcome, and `settle_refresh` can too.
struct Refresh {
    guard: tokio::sync::OwnedMutexGuard<Option<TokenSet>>,
    existing: TokenSet,
    http: reqwest::Client,
    base: String,
    client_id: String,
    store: token::Store,
    on_disk: Arc<std::sync::Mutex<Option<TokenSet>>>,
    recovery_source: Option<TokenSet>,
    recovery_tokens: Arc<std::sync::Mutex<Option<RecoveryTokens>>>,
    api_gate: Arc<Gate>,
}

impl Refresh {
    async fn run(mut self) -> Result<String> {
        let refresh_token = self.existing.refresh_token.clone();
        let err =
            match oauth::refresh(&self.http, &self.base, &refresh_token, &self.client_id).await {
                Ok(mut refreshed) => {
                    // RFC 6749 permits a refresh response to omit
                    // `refresh_token` when the grant is not rotated. Keeping the
                    // deserializer tolerant is useful for XF and compatible OAuth
                    // servers, but persisting that empty default would turn the
                    // next access-token expiry into a needless sign-out.
                    if refreshed.refresh_token.is_empty() {
                        refreshed.refresh_token = refresh_token;
                    }
                    // Scope is also optional on a refresh response; retaining it
                    // avoids silently losing the permissions associated with the
                    // still-live grant.
                    if refreshed.scope.is_empty() {
                        refreshed.scope = self.existing.scope.clone();
                    }
                    return Ok(self.keep(refreshed));
                }
                Err(e) => e,
            };
        penalize_for(&err, &[&self.api_gate]);
        if !matches!(&err, Error::OAuth { code, .. } if code == "invalid_grant") {
            return Err(err);
        }
        // Rejected. Check the store for a different token set before ending
        // the session outright, but never adopt it here (see `valid_token`);
        // that identity re-check belongs to the app-level recheck. Our own
        // older grant, left by a failed save, is not a sibling's.
        let own = self.on_disk.lock().expect("on-disk grant").clone();
        let sibling = self.store.load().ok().flatten().filter(|t| {
            t.refresh_token != refresh_token
                && !t.refresh_token.is_empty()
                && own.as_ref() != Some(t)
        });
        if sibling.is_some() {
            *self.guard = None;
            return Err(Error::NoToken);
        }
        // Nothing newer to recover from: the session really is over.
        self.forget_rejected(own.as_ref());
        Err(err)
    }

    /// Install a freshly refreshed token set as the live session and hand
    /// back its access token.
    ///
    /// The live session is updated first: XF's refresh grant rotates the
    /// refresh token (revokes the old one server-side in the same request),
    /// so once `oauth::refresh` has succeeded the old token set is already
    /// dead. If persisting the new one to disk then fails (ENOSPC, a
    /// permission change, a read-only remount), that must cost only
    /// durability across a restart, not the live session: demoting it to a
    /// warning avoids stranding the revoked refresh token in the guard/the
    /// store, which would otherwise force a full browser re-login on the
    /// very next call (see issue #513). The next refresh saves again, because
    /// the comparison is with what is on disk, not with `existing` (#168).
    fn keep(&mut self, mut refreshed: TokenSet) -> String {
        refreshed.origin = self.base.clone();
        refreshed.client_id = self.client_id.clone();
        let access = refreshed.access_token.clone();
        *self.guard = Some(refreshed.clone());
        if let Some(source) = &self.recovery_source {
            let mut cache = self.recovery_tokens.lock().expect("recovery cache");
            if let Some(cached) = cache.as_mut()
                && &cached.source == source
                && cached.current == self.existing
            {
                cached.current = refreshed;
            }
            return access;
        }
        let mut on_disk = self.on_disk.lock().expect("on-disk grant");
        let expected = on_disk.as_ref().unwrap_or(&self.existing);
        match self.store.replace_if_matches(expected, &refreshed) {
            Ok(true) => *on_disk = Some(refreshed),
            Ok(false) => {
                tracing::info!("the token file holds another instance's session; left as it is")
            }
            Err(e) => tracing::warn!("token refresh persisted in memory but not to disk: {e}"),
        }
        access
    }

    /// Drop a refresh token the server has rejected for good: clear the live
    /// session, and erase the store only if it still holds that very token
    /// or our own older one (never a set some other code path has since
    /// written).
    fn forget_rejected(&mut self, own: Option<&TokenSet>) {
        if self.recovery_source.is_none() {
            let rejected = own.unwrap_or(&self.existing);
            let _ = self.store.erase_if_refresh_token(&rejected.refresh_token);
        }
        *self.guard = None;
    }
}

impl WfApiClient {
    /// The production client: the user's own token store and the configured
    /// site origin.
    pub fn new() -> Result<Self> {
        Self::with_store(
            token::Store::new(),
            config::base_url(),
            config::oauth_client_id()?,
        )
    }

    /// The client for a configured site: its own token store
    /// (`config::token_path_for`), origin, client id and user agent.
    pub fn for_site(site: &crate::site::SiteConfig) -> Result<Self> {
        Self::with_store_and_ua(
            token::Store::with_path(config::token_path_for(&site.name)),
            site.origin.clone(),
            site.oauth_client_id.clone(),
            &site.user_agent(),
        )
    }

    /// A client bound to an explicit token store and origin.
    ///
    /// Both are resolved here, once, instead of from `WFTUI_CONFIG_DIR` /
    /// `WFTUI_BASE_URL` on every call. That is what lets a test build a
    /// client that provably cannot read the machine owner's
    /// `~/.config/wftui/token.json` or send a request to the live site —
    /// issue #565, where `test_app()` built a real `WfApiClient::new()`, one
    /// test really `GET /api/me`'d windowsforum.com with the operator's own
    /// bearer, and the fixture store overwrote the real `token.json`.
    pub fn with_store(
        store: token::Store,
        base_url: impl Into<String>,
        client_id: impl Into<String>,
    ) -> Result<Self> {
        Self::with_store_and_ua(store, base_url, client_id, &config::user_agent())
    }

    fn with_store_and_ua(
        store: token::Store,
        base_url: impl Into<String>,
        client_id: impl Into<String>,
        user_agent: &str,
    ) -> Result<Self> {
        let base_url = config::validate_base_url(&base_url.into())?;
        let client_id = client_id.into();
        // A store that fails to *parse* (hand-edited, truncated, or written
        // by a build whose `TokenSet` shape has since changed) is not a
        // reason to refuse to start: quarantine it and begin as if there
        // were no session, rather than bricking every existing install on a
        // schema change (issue #546). Any other error (I/O, permissions)
        // still propagates.
        let tokens = match store.load() {
            Ok(t) => t,
            Err(Error::TokenStore(msg)) => {
                tracing::warn!("{msg} — starting a fresh session");
                store.quarantine_corrupt();
                None
            }
            Err(e) => return Err(e),
        };
        // A grant for another site or client is never sent here: the store
        // goes aside as `token.json.foreign` and this process starts signed
        // out. A legacy store (no origin recorded) is the built-in site's.
        let tokens = match tokens {
            Some(t) if !t.belongs_to(&base_url, &client_id) => {
                tracing::warn!(
                    "{} holds a session for {} (client {}), not {base_url} — set aside",
                    store.path().display(),
                    t.origin,
                    t.client_id
                );
                store.quarantine_as("foreign", &base_url, &client_id);
                None
            }
            other => other,
        };
        let content = Arc::new(crate::http::ContentPolicy::for_site(&base_url));
        Ok(WfApiClient {
            http: crate::http::build_with_ua(user_agent)?,
            image_http: crate::http::build_public_with_ua(
                user_agent,
                content.clone(),
                crate::http::ContentLane::Strict,
            )?,
            own_image_http: crate::http::build_public_with_ua(
                user_agent,
                content.clone(),
                crate::http::ContentLane::OwnMedia,
            )?,
            content,
            on_disk: Arc::new(std::sync::Mutex::new(tokens.clone())),
            tokens: Arc::new(Mutex::new(tokens)),
            store,
            requests_paused: AtomicBool::new(false),
            recovery_source: None,
            recovery_tokens: Arc::new(std::sync::Mutex::new(None)),
            base: base_url,
            client_id,
            api_gate: Arc::new(Gate::new(config::GLOBAL_MIN_INTERVAL_MS)),
            search_gate: Arc::new(Gate::new(config::SEARCH_MIN_INTERVAL_MS)),
            write_gate: Arc::new(Gate::new(config::WRITE_COOLDOWN_MS)),
            image_gate: Arc::new(Gate::new(config::IMAGE_MIN_INTERVAL_MS)),
            image_cooldowns: Arc::default(),
            content_timeout: config::REQUEST_TIMEOUT,
            ai_gate: Arc::new(Gate::new(config::AI_MIN_INTERVAL_MS)),
        })
    }

    /// The origin this client talks to (`https://windowsforum.com` in
    /// production). Callers that need the OAuth endpoints — the login flow
    /// and logout's revoke — take it from here so they can never disagree
    /// with the client about which site the session belongs to.
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// The file this client's session is persisted in.
    pub fn store_path(&self) -> &std::path::Path {
        self.store.path()
    }

    fn api_base(&self) -> String {
        format!("{}/api", self.base)
    }

    /// The OAuth client id this session belongs to.
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Adopt a freshly obtained token set (login/refresh) and persist it,
    /// stamped with this client's origin and client id.
    pub async fn set_tokens(&self, mut tokens: TokenSet) -> Result<()> {
        tokens.origin = self.base.clone();
        tokens.client_id = self.client_id.clone();
        let mut guard = self.tokens.lock().await;
        self.store.save(&tokens)?;
        *self.on_disk.lock().expect("on-disk grant") = Some(tokens.clone());
        *guard = Some(tokens);
        *self.recovery_tokens.lock().expect("recovery cache") = None;
        self.requests_paused.store(false, Ordering::Release);
        Ok(())
    }

    pub async fn has_tokens(&self) -> bool {
        self.tokens.lock().await.is_some()
    }

    /// A copy of the stored token set. Logout needs the refresh token (not
    /// just the bearer `valid_token` hands out) so it can revoke both.
    pub async fn token_set(&self) -> Option<TokenSet> {
        self.tokens.lock().await.clone()
    }

    /// Prepare a private replacement from a sibling's changed token store.
    /// The current grant stays untouched. The caller verifies `/me` and
    /// commits the snapshot only after cancelling the previous request epoch.
    pub async fn stored_session_candidate(&self) -> Result<Option<Self>> {
        // Load under the token lock, so a refresh completing between an
        // earlier load and this lock cannot leave `stored` holding the
        // grant that refresh just rotated out — the comparison would then
        // differ, the dead grant would clobber the fresh one, and the next
        // request would bounce through recovery again (#48).
        let guard = self.tokens.lock().await;
        let stored = match self.store.load() {
            Ok(Some(t)) => t,
            Ok(None) => return Ok(None),
            Err(e) => return Err(e),
        };
        // The construction-time contract — a grant for another origin or
        // client is never sent from here — applies to adoption too: set it
        // aside rather than install it (#35).
        if !stored.belongs_to(&self.base, &self.client_id) {
            tracing::warn!(
                "{} holds a session for {} (client {}), not {} — set aside",
                self.store.path().display(),
                stored.origin,
                stored.client_id,
                self.base
            );
            self.store
                .quarantine_as("foreign", &self.base, &self.client_id);
            return Ok(None);
        }
        if guard.as_ref().is_some_and(|cur| {
            cur.refresh_token == stored.refresh_token && cur.access_token == stored.access_token
        }) {
            return Ok(None);
        }
        let current = {
            let mut cache = self.recovery_tokens.lock().expect("recovery cache");
            match cache.as_ref() {
                Some(cached) if cached.source == stored => cached.current.clone(),
                _ => {
                    *cache = Some(RecoveryTokens {
                        source: stored.clone(),
                        current: stored.clone(),
                    });
                    stored.clone()
                }
            }
        };
        Ok(Some(Self {
            http: self.http.clone(),
            image_http: self.image_http.clone(),
            own_image_http: self.own_image_http.clone(),
            content: self.content.clone(),
            tokens: Arc::new(Mutex::new(Some(current))),
            store: self.store.clone(),
            on_disk: Arc::new(std::sync::Mutex::new(Some(stored.clone()))),
            requests_paused: AtomicBool::new(false),
            recovery_source: Some(stored),
            recovery_tokens: self.recovery_tokens.clone(),
            base: self.base.clone(),
            client_id: self.client_id.clone(),
            api_gate: self.api_gate.clone(),
            search_gate: self.search_gate.clone(),
            write_gate: self.write_gate.clone(),
            image_gate: self.image_gate.clone(),
            image_cooldowns: self.image_cooldowns.clone(),
            content_timeout: self.content_timeout,
            ai_gate: self.ai_gate.clone(),
        }))
    }

    pub fn pause_requests(&self) {
        self.requests_paused.store(true, Ordering::Release);
    }

    pub fn requests_paused(&self) -> bool {
        self.requests_paused.load(Ordering::Acquire)
    }

    /// Only this constructor can create a verified replacement. Neither it nor
    /// a candidate refresh modifies the active client's credentials or store.
    pub async fn verify_recovery(self) -> Result<VerifiedSession> {
        if self.recovery_source.is_none() {
            return Err(Error::Config("not a recovery candidate".into()));
        }
        let user = self.me().await?;
        Ok(VerifiedSession { client: self, user })
    }

    pub async fn forget_tokens(&self) -> Result<()> {
        let mut guard = self.tokens.lock().await;
        let tokens = guard.take();
        if let Some(tokens) = tokens
            && let Err(e) = self.erase_own_grant(&tokens)
        {
            *guard = Some(tokens);
            return Err(e);
        }
        *self.recovery_tokens.lock().expect("recovery cache") = None;
        Ok(())
    }

    /// Erase the store if it holds this session's grant: the live one, or
    /// the older one a failed save left there (#168).
    fn erase_own_grant(&self, live: &TokenSet) -> Result<bool> {
        let known = self.on_disk.lock().expect("on-disk grant").clone();
        self.store.erase_if_matches(known.as_ref().unwrap_or(live))
    }

    /// Wait for a token refresh in flight to finish and be saved. Called on
    /// the way out: ending the runtime under it would lose the session
    /// (#167). The refresh holds the token lock for its whole duration.
    pub async fn settle_refresh(&self) {
        drop(self.tokens.lock().await);
    }

    /// Snapshot the token set and end the local session in one atomic step:
    /// the in-memory grant is taken and the store erased while the token
    /// mutex is still held. Logout needs both — the snapshot so it can revoke
    /// (it needs the refresh token, not just the bearer), and the forget so
    /// nothing live survives locally — and `token_set()` + `forget_tokens()`
    /// left an `await` gap between them: a poller-driven `valid_token()`
    /// rotating the grant inside that gap made logout revoke the already-dead
    /// old refresh token while erasing the brand-new 90-day grant, leaving a
    /// live, unrevoked, locally-unstored session behind. Holding the lock
    /// across both also makes this wait for an in-flight refresh to finish,
    /// so the snapshot it hands back is whatever grant is newest when logout
    /// wins the lock — revoke that, and nothing live remains anywhere.
    pub async fn take_tokens(&self) -> Result<Option<TokenSet>> {
        let mut guard = self.tokens.lock().await;
        let tokens = guard.take();
        if let Some(snapshot) = tokens.as_ref()
            && let Err(e) = self.erase_own_grant(snapshot)
        {
            *guard = tokens;
            return Err(e);
        }
        *self.recovery_tokens.lock().expect("recovery cache") = None;
        Ok(tokens)
    }

    /// Current token, refreshed silently if expired. Refreshes under the lock
    /// so concurrent calls collapse into one network round-trip.
    ///
    /// A refresh rejected with `invalid_grant` is not automatically the end
    /// of the session: XF rotates the refresh token on every refresh, so a
    /// sibling instance sharing the config dir (a tmux session on the
    /// server plus a local one) invalidates this process's in-memory grant
    /// while leaving a perfectly good token set on disk — but that set may
    /// belong to a *different account* (issue #573: the store's `TokenSet`
    /// carries no user id, so this client cannot tell), and this call has no
    /// way to refresh `App::me`, the header, or any "as <user>" assumption
    /// before its caller's next write goes out. So a different token set on
    /// disk is no longer adopted here: the in-memory session is cleared and
    /// `Error::NoToken` is returned, routing through the app-level boundary
    /// (`recheck_stored_session` -> `stored_session_candidate` -> `/me` ->
    /// `Msg::Bootstrap`) that already exists for exactly this recovery and
    /// always refreshes `App::me` before anything else runs (issue
    /// #568/#557). The store itself is left untouched in that case — it may
    /// hold a sibling's (or a different account's) perfectly good session,
    /// and only the app-level recheck may adopt it. Only when there is
    /// nothing newer on disk (the store still holds the very token that was
    /// just rejected, or nothing at all) does the session end outright, with
    /// the original error returned and the dead token erased.
    ///
    /// The refresh itself runs in a task of its own (`Refresh`), so a caller
    /// cancelled while it is in flight cannot take the new grant with it.
    pub async fn valid_token(&self) -> Result<String> {
        let (guard, existing) = loop {
            if self.requests_paused() {
                return Err(Error::Throttled);
            }
            let mut guard = self.tokens.clone().lock_owned().await;
            let existing = guard.as_ref().ok_or(Error::NoToken)?.clone();
            if !existing.access_expired(OffsetDateTime::now_utc()) {
                return Ok(existing.access_token);
            }
            if existing.refresh_token.is_empty() {
                *guard = None;
                // A malformed/legacy token set with no refresh grant must not
                // erase a newer sibling session that replaced the store.
                if self.recovery_source.is_none() {
                    let _ = self.store.erase_if_matches(&existing);
                }
                return Err(Error::NoToken);
            }
            // Refresh is origin traffic too. Callers acquire their own
            // dispatch slots only AFTER this refresh and its token lock have
            // completed.
            if Gate::try_acquire_all(&[&self.api_gate]) {
                break (guard, existing);
            }
            // Wait for the lane WITHOUT the token lock: a 429 holds it for
            // up to an hour, and sign-out (`take_tokens`), a sign-in waiting
            // on its snapshot and every other caller would queue behind this
            // one for all of it — the long-cooldown hold `dispatch_token`
            // already refuses. Everything is re-checked after the wait:
            // another caller may have refreshed, or the session may be gone.
            drop(guard);
            Gate::wait_until_ready(&[&self.api_gate]).await;
        };
        let refresh = Refresh {
            guard,
            existing,
            http: self.http.clone(),
            base: self.base.clone(),
            client_id: self.client_id.clone(),
            store: self.store.clone(),
            on_disk: self.on_disk.clone(),
            recovery_source: self.recovery_source.clone(),
            recovery_tokens: self.recovery_tokens.clone(),
            api_gate: self.api_gate.clone(),
        };
        tokio::spawn(refresh.run())
            .await
            .unwrap_or_else(|e| Err(Error::Io(std::io::Error::other(e))))
    }

    /// A 429's `Retry-After` (or, absent one, a conservative fallback) must
    /// actually extend the gate it came from — otherwise the very next call
    /// is spaced only by the normal politeness slot and can hit the same
    /// ceiling again (issue #514). `gates` is every gate the failing call
    /// consumed, so a rate limit on a write path extends both the global and
    /// write cool-downs.
    fn note_rate_limit(&self, err: &Error, gates: &[&Gate]) {
        penalize_for(err, gates);
    }

    /// Refresh before reserving network capacity. A long gate wait may outlive
    /// the prepared token, so check it again without waiting behind a refresh.
    async fn dispatch_token(&self, gates: &[&Gate]) -> Result<String> {
        loop {
            self.valid_token().await?;
            Gate::wait_until_ready(gates).await;
            // Acquire the fair async lock before committing capacity. Holding
            // it only for this synchronous check avoids both a try_lock retry
            // loop and blocking logout/refresh across a long gate cooldown.
            let guard = self.tokens.lock().await;
            if self.requests_paused() {
                return Err(Error::Throttled);
            }
            let current = guard.as_ref().ok_or(Error::NoToken)?;
            if !current.access_expired(OffsetDateTime::now_utc()) && Gate::try_acquire_all(gates) {
                return Ok(current.access_token.clone());
            }
        }
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<T> {
        self.get_holding(path, query, &[&self.api_gate]).await
    }

    /// A GET is always spaced by `api_gate`. `holds` is what a 429 on it
    /// holds, which is not the same question: it is every lane whose traffic
    /// the server just refused, and no other.
    async fn get_holding<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        holds: &[&Gate],
    ) -> Result<T> {
        let token = self.dispatch_token(&[&self.api_gate]).await?;
        let url = format!("{}{path}", self.api_base());
        let resp = self
            .http
            .get(url)
            .query(query)
            .bearer_auth(&token)
            .send()
            .await?;
        decode(resp)
            .await
            .inspect_err(|e| self.note_rate_limit(e, holds))
    }

    /// The result page of a search. Creating the search is the expensive,
    /// flood-checked call, and it took the `search_gate` slot; this reads a
    /// stored result, so it is spaced like any other GET (#172). A 429 on it
    /// still holds both lanes.
    async fn get_search<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T> {
        self.get_holding(path, query, &[&self.api_gate, &self.search_gate])
            .await
    }

    /// Flood-checked write (posts/threads/conversations): consumes the write
    /// gate and re-arms its cool-down on success.
    ///
    /// `Ok(None)` is a write that went through although its reply could not
    /// be read (`decode_write`): the caller knows what it sent, and must not
    /// invite the user to send it again (#171).
    async fn post_form<T: DeserializeOwned>(
        &self,
        path: &str,
        form: &[(&str, String)],
        success_penalty: Option<Duration>,
    ) -> Result<Option<T>> {
        let token = self
            .dispatch_token(&[&self.api_gate, &self.write_gate])
            .await?;
        let url = format!("{}{path}", self.api_base());
        let resp = self
            .http
            .post(url)
            .form(form)
            .bearer_auth(&token)
            .send()
            .await?;
        let out = decode_write(resp).await;
        if out.is_ok() {
            self.write_gate.penalize(
                success_penalty.unwrap_or(Duration::from_millis(config::WRITE_COOLDOWN_MS)),
            );
        } else if let Err(e) = &out {
            self.note_rate_limit(e, &[&self.api_gate, &self.write_gate]);
        }
        out
    }

    /// Unit-style POST (mark-read and friends): bookkeeping, not a
    /// flood-checked write — global gate only.
    async fn post_unit(&self, path: &str, form: &[(&str, String)]) -> Result<()> {
        let token = self.dispatch_token(&[&self.api_gate]).await?;
        let url = format!("{}{path}", self.api_base());
        let resp = self
            .http
            .post(url)
            .form(form)
            .bearer_auth(&token)
            .send()
            .await?;
        check_status(resp)
            .await
            .inspect_err(|e| self.note_rate_limit(e, &[&self.api_gate]))
    }

    /// Unit response with the write gate, for mutations that do not return a
    /// model. The gate must be re-armed only after a successful server write;
    /// waiting before calling `post_unit` without this helper merely consumes
    /// the old slot and leaves the next edit immediately eligible (#718).
    async fn post_unit_write(&self, path: &str, form: &[(&str, String)]) -> Result<()> {
        let token = self
            .dispatch_token(&[&self.api_gate, &self.write_gate])
            .await?;
        let url = format!("{}{path}", self.api_base());
        let resp = self
            .http
            .post(url)
            .form(form)
            .bearer_auth(&token)
            .send()
            .await?;
        let result = check_status(resp).await;
        match &result {
            Ok(()) => self
                .write_gate
                .penalize(Duration::from_millis(config::WRITE_COOLDOWN_MS)),
            Err(e) => self.note_rate_limit(e, &[&self.api_gate, &self.write_gate]),
        }
        result
    }

    /// DELETE mutation with the same flood-control contract as a POST write.
    /// XF accepts form parameters on soft-delete, and using one helper keeps
    /// the success penalty and Retry-After handling identical for every
    /// content mutation.
    async fn delete_unit_write(&self, path: &str, form: &[(&str, String)]) -> Result<()> {
        let token = self
            .dispatch_token(&[&self.api_gate, &self.write_gate])
            .await?;
        let url = format!("{}{}", self.api_base(), path);
        let resp = self
            .http
            .delete(url)
            .form(form)
            .bearer_auth(&token)
            .send()
            .await?;
        let result = check_status(resp).await;
        match &result {
            Ok(()) => self
                .write_gate
                .penalize(Duration::from_millis(config::WRITE_COOLDOWN_MS)),
            Err(e) => self.note_rate_limit(e, &[&self.api_gate, &self.write_gate]),
        }
        result
    }

    /// A POST to one of XF's *toggle* endpoints (react, vote). Same gating as
    /// `post_unit`, but the reply body is what says which way the toggle went,
    /// so it is decoded instead of discarded (issue #538).
    async fn post_toggle(&self, path: &str, form: &[(&str, String)]) -> Result<Toggle> {
        #[derive(serde::Deserialize)]
        struct ToggleReply {
            #[serde(default)]
            action: String,
        }
        let token = self.dispatch_token(&[&self.api_gate]).await?;
        let url = format!("{}{path}", self.api_base());
        let resp = self
            .http
            .post(url)
            .form(form)
            .bearer_auth(&token)
            .send()
            .await?;
        let reply: ToggleReply = decode(resp)
            .await
            .inspect_err(|e| self.note_rate_limit(e, &[&self.api_gate]))?;
        Ok(Toggle::from_action(&reply.action))
    }

    async fn post_unit_path(&self, path: &str) -> Result<()> {
        self.post_unit(path, &[]).await
    }

    // ---- attachments (inherent; not part of the trait) ----

    /// Upload one file and return it **with the key it was uploaded under**
    /// (#709).
    ///
    /// The key is the whole point: an upload is only attached to anything
    /// once a write carries the same key, and further files can be uploaded
    /// under it. Returning only the `Attachment` — as this did until now —
    /// left the caller holding a file nothing could reference.
    ///
    /// Pass `existing_key` to add a file to a key already minted, so one
    /// post's attachments share one key.
    pub async fn upload_attachment(
        &self,
        content_type: &str,
        context: &[(&str, String)],
        filename: String,
        bytes: Vec<u8>,
        mime: &str,
        existing_key: Option<&str>,
    ) -> Result<(String, Attachment)> {
        // One key per post: mint it on the first file, reuse it after.
        let key = match existing_key {
            Some(k) => k.to_string(),
            None => {
                let token = self.dispatch_token(&[&self.api_gate]).await?;
                let mut form: Vec<(&str, String)> = vec![("type", content_type.to_string())];
                for (k, v) in context {
                    form.push((k, v.clone()));
                }
                let key_url = format!("{}/attachments/new-key", self.api_base());
                let key_resp = self
                    .http
                    .post(key_url)
                    .form(&form)
                    .bearer_auth(&token)
                    .timeout(config::UPLOAD_TIMEOUT)
                    .send()
                    .await?;
                #[derive(serde::Deserialize)]
                struct NewKey {
                    #[serde(alias = "attachment_key")]
                    key: String,
                }
                let new_key: NewKey = decode(key_resp).await.inspect_err(|e| {
                    self.note_rate_limit(e, &[&self.api_gate, &self.write_gate])
                })?;
                new_key.key
            }
        };

        let token = self
            .dispatch_token(&[&self.api_gate, &self.write_gate])
            .await?;
        let upload_url = format!("{}/attachments/", self.api_base());
        let file_part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename)
            .mime_str(mime)?;
        let form = reqwest::multipart::Form::new()
            .text("key", key.clone())
            .part("attachment", file_part);
        let resp = self
            .http
            .post(upload_url)
            .multipart(form)
            .bearer_auth(&token)
            .timeout(config::UPLOAD_TIMEOUT)
            .send()
            .await?;
        // The envelope is `{"attachment": {...}}` — decoding it as a bare
        // `Attachment` yielded a silently BLANK one, because every field on
        // that model is `#[serde(default)]` (#709). A tolerant model turns a
        // wrong shape into empty data rather than an error, so the shape has
        // to be right.
        #[derive(serde::Deserialize)]
        struct Uploaded {
            // Required, not defaulted (issue #90): a success body without
            // the envelope must fail the decode, not manufacture a blank
            // attachment the composer would insert as `[ATTACH]0[/ATTACH]`.
            attachment: Attachment,
        }
        let out: Result<Uploaded> = decode(resp).await;
        let out = out.map(|u| (key, u.attachment));
        if out.is_ok() {
            // Anchor the following post's cool-down here, like `post_form`
            // does: the attachment is a flood-checked write, so the reply it
            // belongs to must not find the write gate slot wide open after a
            // slow upload ate the last one (#644).
            self.write_gate
                .penalize(Duration::from_millis(config::WRITE_COOLDOWN_MS));
        } else if let Err(e) = &out {
            self.note_rate_limit(e, &[&self.api_gate, &self.write_gate]);
        }
        out
    }

    /// Fetch attachment bytes (the TUI writes them to a temp file and opens).
    ///
    /// The body is capped the way `fetch_bytes` caps thumbnails (#526's
    /// streaming discipline): refused at `Content-Length` and again at the
    /// running total — the old `resp.bytes().await` buffered a hostile or
    /// simply enormous attachment whole before anything looked at it. A 429
    /// classifies through the same path as every other call, so
    /// `Retry-After` reaches the gates instead of dying as a plain
    /// `Error::Http` (#643).
    pub async fn attachment_data(&self, attachment_id: u32, max_bytes: usize) -> Result<Vec<u8>> {
        let token = self.dispatch_token(&[&self.api_gate]).await?;
        let url = format!("{}/attachments/{attachment_id}/data", self.api_base());
        let mut resp = self.http.get(&url).bearer_auth(&token).send().await?;
        if !resp.status().is_success() {
            let err = error_from_response(resp).await;
            self.note_rate_limit(&err, &[&self.api_gate]);
            return Err(err);
        }
        if let Some(len) = resp.content_length()
            && len as usize > max_bytes
        {
            return Err(Error::FetchRejected(format!(
                "Content-Length {len} exceeds cap {max_bytes} for {url}"
            )));
        }
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            buf.extend_from_slice(&chunk);
            if buf.len() > max_bytes {
                return Err(Error::FetchRejected(format!(
                    "response body exceeds cap {max_bytes} for {url}"
                )));
            }
        }
        Ok(buf)
    }

    /// Fetch raw bytes from an absolute URL — the images tier
    /// (`wftui/src/images.rs`) uses this for `thumbnail_url`/`direct_url`/
    /// `avatar_urls` values off `Attachment`/`User`. Inherent, not on
    /// `WfApi`: same reasoning as `attachment_data` above — this is a raw-HTTP
    /// concern, not a forum-data operation the trait's mock implementations
    /// need to fake.
    ///
    /// Goes through `image_gate`, NOT `api_gate`: same 250 ms spacing, but a
    /// lane of its own, because `Gate` hands out slots first-come-first-served
    /// and one cold thread open reserves a slot per visible avatar/thumbnail —
    /// on the shared gate that put ~2.5 s of decoration in front of the user's
    /// next navigation (issue #543). The request carries the client UA because
    /// it's the same
    /// pooled `reqwest::Client` every other method uses — `http::build()`
    /// bakes `config::user_agent()` in at construction (hard rule 6), so
    /// there is nothing extra to set per-request.
    ///
    /// Refuses anything whose `Content-Type` doesn't start with `image/`, and
    /// caps the body at `max_bytes`: first cheaply, via `Content-Length` if
    /// the server sent one; then for real, by streaming the body in chunks
    /// and aborting the instant the running total exceeds the cap — a
    /// chunked response with no (or a lying) `Content-Length` is never
    /// buffered past `max_bytes` in memory, unlike `resp.bytes().await`
    /// which reads the whole thing first regardless of what it decides to
    /// do with it afterwards (issue #526).
    pub async fn fetch_bytes(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>> {
        // Media served by the API itself (`/api/media/{id}/data`, the
        // gallery's full-size bytes) needs the bearer token; anything else is
        // a plain data-host or third-party URL and must NOT see it. The test
        // `fetch_bytes_sends_the_token_only_to_our_own_api` pins both halves
        // — an image URL is attacker-influenced (a post can carry any
        // `[IMG]`), so a looser rule would hand the grant to whoever asked.
        //
        // For the same reason everything else goes through the content
        // clients, which refuse non-public destinations (#130): the request
        // itself is the attack, before any body is read — an `[IMG]` of
        // `http://169.254.169.254/…` or `http://192.168.1.1/reboot` used to
        // be sent the moment the post scrolled into view. The forum's own
        // name keeps a non-public address only on its exact origin and
        // media paths (#146); a proxied target is looked up here first,
        // since the proxy, not our resolver, resolves it (#147).
        let response = if self.image_uses_bearer(url) {
            self.http
                .get(url)
                .bearer_auth(self.dispatch_token(&[&self.image_gate]).await?)
                .send()
                .await
                .map_err(fetch_send_error)?
        } else {
            self.content_response(url).await?
        };
        if !response.status().is_success() {
            // Who refused: after redirects, not necessarily who was asked.
            let refused_by = response.url().clone();
            let err = check_status(response)
                .await
                .expect_err("non-success response must be an error");
            if self.content.is_own_origin(&refused_by) {
                self.note_rate_limit(&err, &[&self.image_gate]);
            } else {
                self.note_host_rate_limit(&err, &refused_by);
            }
            return Err(err);
        }
        let mut resp = response;

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !content_type.starts_with("image/") {
            return Err(Error::FetchRejected(format!(
                "refusing non-image content-type {content_type:?} from {url}"
            )));
        }

        if let Some(len) = resp.content_length()
            && len as usize > max_bytes
        {
            return Err(Error::FetchRejected(format!(
                "Content-Length {len} exceeds cap {max_bytes} for {url}"
            )));
        }

        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            buf.extend_from_slice(&chunk);
            if buf.len() > max_bytes {
                return Err(Error::FetchRejected(format!(
                    "response body exceeds cap {max_bytes} for {url}"
                )));
            }
        }
        Ok(buf)
    }

    /// Remember how long a host outside the forum asked to be left alone.
    fn note_host_rate_limit(&self, err: &Error, url: &reqwest::Url) {
        let (Error::RateLimited { retry_after }, Some(host)) = (err, url.host_str()) else {
            return;
        };
        let wait =
            retry_after.unwrap_or(Duration::from_secs(config::DEFAULT_RATE_LIMIT_RETRY_SECS));
        let now = tokio::time::Instant::now();
        let mut cooling = self.image_cooldowns.lock().expect("image cool-downs");
        // Content names these hosts, so the map must not outlive their use.
        cooling.retain(|_, until| *until > now);
        cooling.insert(host.to_string(), now + wait);
    }

    /// Refuse a fetch from a host that is still cooling down. Refused, not
    /// parked: a load that waits here keeps one of the few load slots, and
    /// three of them stopped every other image (#170).
    fn check_host_cooldown(&self, url: &reqwest::Url) -> Result<()> {
        let cooling = self.image_cooldowns.lock().expect("image cool-downs");
        let left = url
            .host_str()
            .and_then(|host| cooling.get(host))
            .map(|until| until.saturating_duration_since(tokio::time::Instant::now()));
        match left {
            Some(left) if !left.is_zero() => Err(Error::RateLimited {
                retry_after: Some(left),
            }),
            _ => Ok(()),
        }
    }

    /// The response for a content URL (not our own API): judged by the
    /// content policy before anything is sent (#130, #146, #147).
    ///
    /// A client behind a proxy does not follow redirects (the proxy resolves
    /// hop targets, so a hop's address can only be judged by a lookup the
    /// synchronous redirect policy cannot make). This walks them instead:
    /// each `Location` is resolved against the current URL, passes the same
    /// per-hop gate as the stock policy (`hop_check` for the lane that
    /// followed it, then the https/loopback scheme rule, at most
    /// `MAX_REDIRECT_HOPS`), and is then judged as a URL of its own —
    /// `check_url`, its lane, and the preflight lookup — before it is sent.
    /// The whole walk shares one `REQUEST_TIMEOUT`, counted from its first
    /// send, and the image gate is waited on once, before it, as when
    /// reqwest followed the hops itself.
    async fn content_response(&self, url: &str) -> Result<reqwest::Response> {
        use crate::http::ContentLane;
        let refused = |refusal: crate::http::NonPublicDestination| Error::FetchRejected(refusal.0);
        let mut current = reqwest::Url::parse(url)
            .map_err(|e| Error::FetchRejected(format!("unparseable image URL {url:?}: {e}")))?;
        // Taken at the first send, after the gate: the timeout bounds the
        // requests, never the wait for the lane (a 429 penalty can hold it
        // past the whole timeout).
        let mut deadline: Option<tokio::time::Instant> = None;
        let mut hops = 0usize;
        let mut gated = false;
        loop {
            self.content.check_url(&current).map_err(refused)?;
            self.check_host_cooldown(&current)?;
            let lane = self.content.lane(&current);
            if lane == ContentLane::Strict {
                self.content.preflight(&current).await.map_err(refused)?;
            }
            if !gated {
                self.image_gate.wait().await;
                gated = true;
            }
            let client = match lane {
                ContentLane::Strict => &self.image_http,
                ContentLane::OwnMedia => &self.own_image_http,
            };
            let deadline =
                *deadline.get_or_insert_with(|| tokio::time::Instant::now() + self.content_timeout);
            let response = tokio::time::timeout_at(deadline, client.get(current.clone()).send())
                .await
                .map_err(|_| {
                    Error::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("timed out fetching {url}"),
                    ))
                })?
                .map_err(fetch_send_error)?;
            // Only a proxied client leaves redirects to this walk.
            if !(self.content.proxied() && response.status().is_redirection()) {
                return Ok(response);
            }
            let Some(next) = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|location| current.join(location).ok())
            else {
                return Ok(response);
            };
            hops += 1;
            if hops > crate::http::MAX_REDIRECT_HOPS {
                return Err(Error::FetchRejected(format!(
                    "too many redirects from {url}"
                )));
            }
            self.content.hop_check(&next, lane).map_err(refused)?;
            if !crate::http::redirect_scheme_allowed(&next) {
                return Err(Error::FetchRejected(
                    crate::http::REDIRECT_SCHEME_REFUSAL.to_string(),
                ));
            }
            current = next;
        }
    }

    /// The exact image authentication boundary, also used by the image
    /// cache: protected API bytes must not be reused across forum accounts.
    /// URL parsing normalizes host/scheme case, default ports and dot paths.
    pub fn image_uses_bearer(&self, url: &str) -> bool {
        let Ok(api) = reqwest::Url::parse(&format!("{}/", self.api_base())) else {
            return false;
        };
        let Ok(target) = reqwest::Url::parse(url) else {
            return false;
        };
        target.username().is_empty()
            && target.password().is_none()
            && target.scheme() == api.scheme()
            && target.host_str() == api.host_str()
            && target.port_or_known_default() == api.port_or_known_default()
            && target.path().starts_with(api.path())
    }
}

/// Extend `gates` by a 429's `Retry-After`, or by the fallback without one.
fn penalize_for(err: &Error, gates: &[&Gate]) {
    if let Error::RateLimited { retry_after } = err {
        let dur = retry_after.unwrap_or(Duration::from_secs(config::DEFAULT_RATE_LIMIT_RETRY_SECS));
        for gate in gates {
            gate.penalize(dur);
        }
    }
}

/// A send failure from an image fetch: a content-policy refusal raised
/// inside the client (resolver or redirect policy) surfaces as
/// `FetchRejected`, anything else as the transport error it is.
fn fetch_send_error(e: reqwest::Error) -> Error {
    match crate::http::non_public_refusal(&e) {
        Some(refusal) => Error::FetchRejected(refusal.0.clone()),
        None => Error::Http(e),
    }
}

pub(crate) async fn check_status(resp: reqwest::Response) -> Result<()> {
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        return Ok(());
    }
    Err(error_from_response(resp).await)
}

pub(crate) async fn decode<T: DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(error_from_response(resp).await);
    }
    let bytes = resp.bytes().await?;
    serde_json::from_slice(&bytes).map_err(Error::from)
}

/// Decode the reply to a write. The write happened the moment the server
/// answered 2xx with JSON, so from there a body that is cut off or has an
/// unexpected shape is `Ok(None)`, not an error: reporting a failure is how
/// a reply gets posted twice (#171). A 2xx that is not JSON never reached
/// the API (a login wall, a maintenance page), and one that names `errors`
/// was refused.
async fn decode_write<T: DeserializeOwned>(resp: reqwest::Response) -> Result<Option<T>> {
    let status = resp.status().as_u16();
    let is_json = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("json"));
    if !(200..300).contains(&status) || !is_json {
        return decode(resp).await.map(Some);
    }
    let bytes = match resp.bytes().await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!("the write went through, but its reply was cut off: {e}");
            return Ok(None);
        }
    };
    if let Some(refused) = api_error(&bytes, status) {
        return Err(refused);
    }
    Ok(serde_json::from_slice(&bytes)
        .inspect_err(|e| tracing::warn!("the write went through, but its reply is unreadable: {e}"))
        .ok())
}

/// The first entry of XF's `{"errors": [...]}` envelope, if `body` is one.
fn api_error(body: &[u8], status: u16) -> Option<Error> {
    let first = serde_json::from_slice::<ApiErrorBody>(body)
        .ok()?
        .errors
        .into_iter()
        .next()?;
    let max_page = first
        .params
        .get("max")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32);
    Some(Error::Api {
        code: first.code,
        message: first.message,
        status,
        max_page,
    })
}

pub(crate) async fn error_from_response(resp: reqwest::Response) -> Error {
    let status = resp.status().as_u16();
    if status == 429 {
        // A hostile or broken origin can send an arbitrarily large
        // `Retry-After` (up to 20 digits); clamp it to a sane ceiling so it
        // can never overflow `Instant + Duration` downstream in
        // `Gate::penalize` (issue #554) — only a real origin misbehaving
        // this badly would ever hit the clamp at all.
        const MAX_RETRY_AFTER_SECS: u64 = 3600;
        let retry_after = resp
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|secs| Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS)));
        let _ = crate::http::read_error_body(resp).await; // drain politely; shape not needed
        return Error::RateLimited { retry_after };
    }
    let bytes = crate::http::read_error_body(resp).await;
    if let Some(e) = api_error(&bytes, status) {
        return e;
    }
    Error::Api {
        code: "http_error".into(),
        message: String::from_utf8_lossy(&bytes).to_string(),
        status,
        max_page: None,
    }
}

/// XF's plain `/nodes` endpoint never emits `depth` (only
/// `/nodes/flattened` does, in an incompatible envelope — see issue #509).
/// Derive it locally by walking each node's `parent_node_id` chain, bounded
/// and cycle-guarded so a malformed tree can never spin or panic.
fn derive_node_depths(mut nodes: Vec<Node>) -> Vec<Node> {
    use std::collections::HashMap;

    let parent_of: HashMap<u32, u32> = nodes
        .iter()
        .map(|n| (n.node_id, n.parent_node_id))
        .collect();

    for node in &mut nodes {
        let mut depth = 0u32;
        let mut current = node.node_id;
        let mut seen = std::collections::HashSet::new();
        seen.insert(current);
        while let Some(&parent) = parent_of.get(&current) {
            if parent == 0 || !seen.insert(parent) {
                break;
            }
            depth += 1;
            current = parent;
            if depth >= 64 {
                break;
            }
        }
        node.depth = depth;
    }
    nodes
}

/// XF's reaction and content-vote endpoints are **toggles**: posting the
/// `reaction_id`/`type` that is already set removes it, and the reply says
/// which of the two happened (`{"success":true,"action":"insert"|"delete"}` —
/// `ReactionPlugin::actionReact` / `ContentVotePlugin::actionVote`). The
/// client has to read that or it announces "liked" for an unlike (issue #538).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toggle {
    /// The reaction/vote was added.
    Inserted,
    /// It was already there and has now been removed.
    Removed,
}

impl Toggle {
    /// Map the reply's `action`. Anything that is not an explicit `delete`
    /// (including a body that omits the key) counts as an insert, which is the
    /// behaviour this client had before it read the body at all.
    pub fn from_action(action: &str) -> Toggle {
        if action.trim().eq_ignore_ascii_case("delete") {
            Toggle::Removed
        } else {
            Toggle::Inserted
        }
    }
}

#[async_trait]
pub trait WfApi: Send + Sync {
    async fn nodes(&self) -> Result<Vec<Node>>;
    async fn forum(&self, node_id: u32, page: u32) -> Result<ForumReply>;
    async fn threads(&self, page: u32) -> Result<ThreadsReply>;
    async fn thread(&self, id: u32, page: u32) -> Result<ThreadReply>;
    async fn thread_posts(&self, id: u32, page: u32) -> Result<PostsReply>;
    /// `attachment_key` ties files already uploaded under that key to this
    /// post (#709). XF requires the key's context to match: `thread_id` for
    /// a reply, `node_id` for a new thread, `post_id` for an edit.
    async fn reply(
        &self,
        thread_id: u32,
        message: &str,
        attachment_key: Option<&str>,
    ) -> Result<Post>;
    async fn create_thread(
        &self,
        node_id: u32,
        title: &str,
        message: &str,
        attachment_key: Option<&str>,
    ) -> Result<Thread>;
    /// Mark a thread read up to `date` (a post's timestamp), or to now when
    /// `None`. XF refuses to move the marker backwards, so a partial read
    /// marks partially and re-reading is idempotent (#694).
    async fn mark_thread_read(&self, id: u32, date: Option<i64>) -> Result<()>;
    /// Mark every alert *viewed* — what XF's own web UI does when the alerts
    /// list is shown: it clears the counter and leaves unactioned alerts
    /// highlighted (#694).
    async fn mark_alerts_viewed(&self) -> Result<()>;
    /// Ask the AI (WindowsForum's `/pages/ai/` assistant), through the
    /// TuiLink relay `/api/wf-tui-ai`. The member's allowance today.
    async fn ai_usage(&self) -> Result<crate::ai::AiUsage>;
    /// One turn. The answer streams into `events` as it arrives; the call
    /// returns when the stream ends (the last event sent is `Completed` or
    /// `Failed`) or the receiver is dropped, which is how a turn is
    /// cancelled. A refusal before the stream starts — a 429, the relay's
    /// validation, `history_required` — is the `Err`, like any other call.
    async fn ask_ai(
        &self,
        request: &crate::ai::AskRequest,
        events: tokio::sync::mpsc::UnboundedSender<crate::ai::AiEvent>,
    ) -> Result<()>;
    /// Composer drafts shared with the website, through the TuiLink relay
    /// (#716). Stock XF exposes no draft endpoint at all, so this is the only
    /// way the two stores meet.
    ///
    /// All three take the **api gate, not the write gate**: a draft is not a
    /// flood-checked write (XF's own editor autosaves every 5 s), and the
    /// composer saves once on close rather than on a timer, so the 30 s
    /// cool-down would be both wrong and painful.
    async fn list_drafts(&self) -> Result<Vec<RemoteDraft>>;
    /// `xf_key` is XenForo's key, from `DraftKey::xf_key`. An empty message
    /// deletes, which is what the relay and XF's own `DraftPlugin` both do.
    async fn save_draft(
        &self,
        xf_key: &str,
        message: &str,
        title: &str,
        attachment_key: Option<&str>,
    ) -> Result<()>;
    async fn delete_draft(&self, xf_key: &str) -> Result<()>;
    /// Edit a post's message (#708). `POST /posts/{id}`.
    async fn edit_post(&self, id: u32, message: &str, attachment_key: Option<&str>) -> Result<()>;
    /// Delete a post — soft by default, which is what XF's own UI does and
    /// what leaves the content recoverable (#708).
    async fn delete_post(&self, id: u32, hard: bool) -> Result<()>;
    /// Toggle a post as its thread's solution (#708). XF unmarks whatever
    /// was marked before, so this is a toggle, not a set.
    async fn mark_solution(&self, id: u32) -> Result<()>;
    async fn mark_forum_read(&self, node_id: u32) -> Result<()>;
    async fn conversations(&self, page: u32) -> Result<ConversationsReply>;
    async fn conversation(&self, id: u32, page: u32) -> Result<ConversationReply>;
    async fn reply_conversation(&self, id: u32, message: &str) -> Result<()>;
    async fn create_conversation(
        &self,
        recipient_ids: &[u32],
        title: &str,
        message: &str,
    ) -> Result<Conversation>;
    async fn mark_conversation_read(&self, id: u32) -> Result<()>;
    async fn delete_conversation(&self, id: u32) -> Result<()>;
    async fn alerts(&self, page: u32) -> Result<AlertsReply>;
    async fn mark_alert_read(&self, id: u32) -> Result<()>;
    async fn search(&self, keywords: &str, page: u32) -> Result<SearchResultsReply>;
    /// XFMG's media list (`GET /api/media/`, issue #680). `category` scopes
    /// it to one gallery category, the way the site's category page does
    /// (`GET /api/media-categories/{id}/content`, issue #697).
    async fn media_list(&self, category: Option<u32>, page: u32) -> Result<MediaListReply>;
    /// The gallery's category tree (`GET /api/media-categories/`, #697).
    async fn media_categories(&self) -> Result<MediaCategoriesReply>;
    /// One media item with its description and dimensions (#697).
    async fn media_item(&self, id: u32) -> Result<MediaItemReply>;
    /// XFRM's resource list (`GET /api/resources/`, issue #680).
    async fn resources_list(&self, page: u32) -> Result<ResourceListReply>;
    /// One resource, with the BBCode body the in-client page renders (#697).
    async fn resource(&self, id: u32) -> Result<ResourceReply>;
    async fn search_advanced(&self, query: &SearchQuery) -> Result<SearchResultsReply>;
    async fn search_member(
        &self,
        user_id: u32,
        content: &str,
        page: u32,
    ) -> Result<SearchResultsReply>;
    async fn react_post(&self, post_id: u32, reaction_id: u32) -> Result<Toggle>;
    async fn vote_post(&self, post_id: u32, vote: &str) -> Result<Toggle>;
    async fn me(&self) -> Result<User>;
    async fn user(&self, id: u32) -> Result<User>;
    async fn find_user(&self, username: &str) -> Result<Option<User>>;
}

#[async_trait]
impl WfApi for WfApiClient {
    async fn nodes(&self) -> Result<Vec<Node>> {
        let reply: NodesReply = self.get("/nodes", &[]).await?;
        Ok(derive_node_depths(reply.nodes))
    }

    async fn forum(&self, node_id: u32, page: u32) -> Result<ForumReply> {
        self.get(
            &format!("/forums/{node_id}"),
            &[("with_threads", "1".into()), ("page", page.to_string())],
        )
        .await
    }

    async fn threads(&self, page: u32) -> Result<ThreadsReply> {
        self.get("/threads", &[("page", page.to_string())]).await
    }

    async fn thread(&self, id: u32, page: u32) -> Result<ThreadReply> {
        self.get(
            &format!("/threads/{id}"),
            &[("with_posts", "1".into()), ("page", page.to_string())],
        )
        .await
    }

    async fn thread_posts(&self, id: u32, page: u32) -> Result<PostsReply> {
        self.get(
            &format!("/threads/{id}/posts"),
            &[("page", page.to_string())],
        )
        .await
    }

    async fn reply(
        &self,
        thread_id: u32,
        message: &str,
        attachment_key: Option<&str>,
    ) -> Result<Post> {
        #[derive(serde::Deserialize)]
        struct PostCreated {
            post: Post,
        }
        let mut form = vec![
            ("thread_id", thread_id.to_string()),
            ("message", message.to_string()),
        ];
        if let Some(key) = attachment_key {
            form.push(("attachment_key", key.to_string()));
        }
        let created: Option<PostCreated> = self.post_form("/posts", &form, None).await?;
        Ok(created.map(|c| c.post).unwrap_or_default())
    }

    async fn create_thread(
        &self,
        node_id: u32,
        title: &str,
        message: &str,
        attachment_key: Option<&str>,
    ) -> Result<Thread> {
        #[derive(serde::Deserialize)]
        struct ThreadCreated {
            thread: Thread,
        }
        let mut form = vec![
            ("node_id", node_id.to_string()),
            ("title", title.to_string()),
            ("message", message.to_string()),
        ];
        if let Some(key) = attachment_key {
            form.push(("attachment_key", key.to_string()));
        }
        let created: Option<ThreadCreated> = self
            .post_form(
                "/threads",
                &form,
                Some(Duration::from_millis(config::NEW_THREAD_COOLDOWN_MS)),
            )
            .await?;
        Ok(created.map(|c| c.thread).unwrap_or_else(|| Thread {
            node_id,
            title: title.to_string(),
            ..Default::default()
        }))
    }

    async fn mark_thread_read(&self, id: u32, date: Option<i64>) -> Result<()> {
        let form: Vec<(&str, String)> = match date {
            Some(d) if d > 0 => vec![("date", d.to_string())],
            _ => Vec::new(),
        };
        self.post_unit(&format!("/threads/{id}/mark-read"), &form)
            .await
    }

    async fn mark_alerts_viewed(&self) -> Result<()> {
        self.post_unit("/alerts/mark-all", &[("viewed", "1".to_string())])
            .await
    }

    async fn ai_usage(&self) -> Result<crate::ai::AiUsage> {
        // The relay refuses for the assistant, not for the forum (#169).
        let reply: crate::ai::UsageReply = self
            .get_holding("/wf-tui-ai", &[], &[&self.ai_gate])
            .await?;
        Ok(reply.usage)
    }

    async fn ask_ai(
        &self,
        request: &crate::ai::AskRequest,
        events: tokio::sync::mpsc::UnboundedSender<crate::ai::AiEvent>,
    ) -> Result<()> {
        let gates: [&Gate; 2] = [&self.api_gate, &self.ai_gate];
        let token = self.dispatch_token(&gates).await?;
        let url = format!("{}/wf-tui-ai", self.api_base());
        let mut req = self
            .http
            .post(url)
            .form(&request.form())
            .bearer_auth(&token)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .timeout(config::AI_TURN_TIMEOUT);
        if !request.turn_id.is_empty() {
            req = req.header("X-WF-Turn-Id", &request.turn_id);
        }
        let mut resp = req.send().await?;
        if !resp.status().is_success() {
            let err = error_from_response(resp).await;
            // Only the AI lane, as for a refusal inside the stream (#113):
            // the forum API was not what refused, and holding its lane
            // stopped browsing and replies too (#169).
            self.note_rate_limit(&err, &[&self.ai_gate]);
            return Err(err);
        }
        let mut parser = crate::ai::SseParser::new();
        // chat.php refuses inside a 200 stream too (an `error` frame with
        // `retry_after`): that wait must hold the AI lane exactly like the
        // pre-stream 429's Retry-After does (#113), or the next question is
        // sent after the ordinary 3 s spacing and refused again. Only the AI
        // lane: the forum API was not what refused.
        let hold_ai_lane = |event: &crate::ai::AiEvent| {
            if let crate::ai::AiEvent::Failed {
                retry_after: Some(wait),
                ..
            } = event
            {
                self.ai_gate.penalize(*wait);
            }
        };
        while let Some(chunk) = resp.chunk().await? {
            for event in parser.push(&chunk) {
                hold_ai_lane(&event);
                if events.send(event).is_err() {
                    return Ok(());
                }
            }
            if parser.is_done() {
                return Ok(());
            }
        }
        for event in parser.finish() {
            hold_ai_lane(&event);
            let _ = events.send(event);
        }
        Ok(())
    }

    async fn list_drafts(&self) -> Result<Vec<RemoteDraft>> {
        let reply: DraftsReply = self.get("/wf-tui-drafts", &[]).await?;
        Ok(reply.drafts)
    }

    async fn save_draft(
        &self,
        xf_key: &str,
        message: &str,
        title: &str,
        attachment_key: Option<&str>,
    ) -> Result<()> {
        let mut form = vec![
            ("key", xf_key.to_string()),
            ("message", message.to_string()),
            ("title", title.to_string()),
        ];
        if let Some(key) = attachment_key {
            form.push(("attachment_key", key.to_string()));
        }
        self.post_unit("/wf-tui-drafts", &form).await
    }

    async fn delete_draft(&self, xf_key: &str) -> Result<()> {
        let token = self.dispatch_token(&[&self.api_gate]).await?;
        // The key rides in the QUERY STRING, not a form body (#62): PHP
        // never populates $_POST for a DELETE, so XF's `filter('key')` read
        // an empty string and the addon answered 400 — the already-posted
        // draft silently survived on the site and the web editor offered it
        // back. `filter()` reads GET params on every method, which is how
        // stock XF's own DELETE routes take theirs.
        let resp = self
            .http
            .delete(format!("{}/wf-tui-drafts", self.api_base()))
            .query(&[("key", xf_key)])
            .bearer_auth(&token)
            .send()
            .await?;
        check_status(resp)
            .await
            .inspect_err(|e| self.note_rate_limit(e, &[&self.api_gate]))
    }

    async fn edit_post(&self, id: u32, message: &str, attachment_key: Option<&str>) -> Result<()> {
        // An edit is a write like any other: it goes through the write gate,
        // which is what keeps this client inside the zone's flood budget.
        let mut form = vec![("message", message.to_string())];
        if let Some(key) = attachment_key {
            form.push(("attachment_key", key.to_string()));
        }
        self.post_unit_write(&format!("/posts/{id}"), &form).await
    }

    async fn delete_post(&self, id: u32, hard: bool) -> Result<()> {
        let form: Vec<(&str, String)> = if hard {
            vec![("hard_delete", "1".to_string())]
        } else {
            Vec::new()
        };
        self.delete_unit_write(&format!("/posts/{id}"), &form).await
    }

    async fn mark_solution(&self, id: u32) -> Result<()> {
        self.post_unit_write(&format!("/posts/{id}/mark-solution"), &[])
            .await
    }

    async fn mark_forum_read(&self, node_id: u32) -> Result<()> {
        self.post_unit_path(&format!("/forums/{node_id}/mark-read"))
            .await
    }

    async fn conversations(&self, page: u32) -> Result<ConversationsReply> {
        self.get("/conversations", &[("page", page.to_string())])
            .await
    }

    async fn conversation(&self, id: u32, page: u32) -> Result<ConversationReply> {
        self.get(
            &format!("/conversations/{id}"),
            &[("with_messages", "1".into()), ("page", page.to_string())],
        )
        .await
    }

    async fn reply_conversation(&self, id: u32, message: &str) -> Result<()> {
        let _: Option<serde_json::Value> = self
            .post_form(
                "/conversation-messages",
                &[
                    ("conversation_id", id.to_string()),
                    ("message", message.to_string()),
                ],
                None,
            )
            .await?;
        Ok(())
    }

    async fn create_conversation(
        &self,
        recipient_ids: &[u32],
        title: &str,
        message: &str,
    ) -> Result<Conversation> {
        // recipient_ids is int[] — XF form-decodes "recipient_ids[]=1&recipient_ids[]=2".
        let mut form: Vec<(&str, String)> = vec![
            ("title", title.to_string()),
            ("message", message.to_string()),
        ];
        for id in recipient_ids {
            form.push(("recipient_ids[]", id.to_string()));
        }
        #[derive(serde::Deserialize)]
        struct ConversationCreated {
            conversation: Conversation,
        }
        let created: Option<ConversationCreated> =
            self.post_form("/conversations", &form, None).await?;
        Ok(created.map(|c| c.conversation).unwrap_or_default())
    }

    async fn mark_conversation_read(&self, id: u32) -> Result<()> {
        self.post_unit_path(&format!("/conversations/{id}/mark-read"))
            .await
    }

    async fn delete_conversation(&self, id: u32) -> Result<()> {
        self.delete_unit_write(&format!("/conversations/{id}"), &[])
            .await
    }

    async fn alerts(&self, page: u32) -> Result<AlertsReply> {
        self.get("/alerts", &[("page", page.to_string())]).await
    }

    async fn mark_alert_read(&self, id: u32) -> Result<()> {
        self.post_unit(&format!("/alerts/{id}/mark"), &[("read", "1".into())])
            .await
    }

    async fn search(&self, keywords: &str, page: u32) -> Result<SearchResultsReply> {
        self.search_advanced(&SearchQuery {
            keywords: keywords.to_string(),
            page,
            ..Default::default()
        })
        .await
    }

    async fn search_advanced(&self, query: &SearchQuery) -> Result<SearchResultsReply> {
        #[derive(serde::Deserialize)]
        struct SearchInfo {
            #[serde(default)]
            search_id: u32,
        }
        #[derive(serde::Deserialize)]
        struct SearchCreated {
            #[serde(default)]
            search: Option<SearchInfo>,
        }
        let token = self
            .dispatch_token(&[&self.api_gate, &self.search_gate])
            .await?;
        let url = format!("{}/search", self.api_base());
        let mut form: Vec<(&str, String)> = Vec::new();
        if !query.keywords.trim().is_empty() {
            form.push(("keywords", query.keywords.trim().to_string()));
        }
        if let Some(user) = &query.user
            && !user.trim().is_empty()
        {
            form.push(("c[users]", user.trim().to_string()));
        }
        if let Some(ct) = &query.content_type
            && !ct.trim().is_empty()
            && ct != "all"
        {
            form.push(("search_type", ct.trim().to_string()));
        }
        if let Some(order) = &query.order
            && !order.trim().is_empty()
        {
            form.push(("order", order.trim().to_string()));
        }
        let form_slices: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let resp = self
            .http
            .post(url)
            .form(&form_slices)
            .bearer_auth(&token)
            .send()
            .await?;
        let created: SearchCreated = decode(resp)
            .await
            .inspect_err(|e| self.note_rate_limit(e, &[&self.api_gate, &self.search_gate]))?;
        let Some(search) = created.search else {
            return Ok(SearchResultsReply::default());
        };
        let search_id = search.search_id;
        self.get_search(
            &format!("/search/{search_id}"),
            &[("page", query.page.to_string())],
        )
        .await
    }

    /// XFMG media list (issue #680): `GET /media/?page=N` — the addon's
    /// REST list controller returns `{media: [...], pagination}`. With a
    /// category the same envelope comes from that category's content route
    /// (#697), so one screen shape covers both.
    async fn media_list(&self, category: Option<u32>, page: u32) -> Result<MediaListReply> {
        let path = match category {
            Some(id) => format!("/media-categories/{id}/content"),
            None => "/media".to_string(),
        };
        self.get(&path, &[("page", page.to_string())]).await
    }

    async fn media_categories(&self) -> Result<MediaCategoriesReply> {
        self.get("/media-categories", &[]).await
    }

    async fn media_item(&self, id: u32) -> Result<MediaItemReply> {
        self.get(&format!("/media/{id}"), &[]).await
    }

    async fn resource(&self, id: u32) -> Result<ResourceReply> {
        self.get(&format!("/resources/{id}"), &[]).await
    }

    /// XFRM resource list (issue #680): `GET /resources/?page=N` —
    /// `{resources: [...], pagination}`.
    async fn resources_list(&self, page: u32) -> Result<ResourceListReply> {
        self.get("/resources", &[("page", page.to_string())]).await
    }

    async fn search_member(
        &self,
        user_id: u32,
        content: &str,
        page: u32,
    ) -> Result<SearchResultsReply> {
        #[derive(serde::Deserialize)]
        struct SearchInfo {
            #[serde(default)]
            search_id: u32,
        }
        #[derive(serde::Deserialize)]
        struct SearchCreated {
            #[serde(default)]
            search: Option<SearchInfo>,
        }
        let token = self
            .dispatch_token(&[&self.api_gate, &self.search_gate])
            .await?;
        let url = format!("{}/search/member", self.api_base());
        let mut form: Vec<(&str, String)> = vec![("user_id", user_id.to_string())];
        if !content.is_empty() && content != "all" {
            form.push(("content", content.to_string()));
        }
        let form_slices: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let resp = self
            .http
            .post(url)
            .form(&form_slices)
            .bearer_auth(&token)
            .send()
            .await?;
        let created: SearchCreated = decode(resp)
            .await
            .inspect_err(|e| self.note_rate_limit(e, &[&self.api_gate, &self.search_gate]))?;
        let Some(search) = created.search else {
            return Ok(SearchResultsReply::default());
        };
        let search_id = search.search_id;
        self.get_search(
            &format!("/search/{search_id}"),
            &[("page", page.to_string())],
        )
        .await
    }

    async fn react_post(&self, post_id: u32, reaction_id: u32) -> Result<Toggle> {
        self.post_toggle(
            &format!("/posts/{post_id}/react"),
            &[("reaction_id", reaction_id.to_string())],
        )
        .await
    }

    async fn vote_post(&self, post_id: u32, vote: &str) -> Result<Toggle> {
        self.post_toggle(
            &format!("/posts/{post_id}/vote"),
            &[("type", vote.to_string())],
        )
        .await
    }

    async fn me(&self) -> Result<User> {
        let reply: MeReply = self.get("/me", &[]).await?;
        Ok(reply.me)
    }

    async fn user(&self, id: u32) -> Result<User> {
        let reply: UserReply = self.get(&format!("/users/{id}"), &[]).await?;
        Ok(reply.user)
    }

    async fn find_user(&self, username: &str) -> Result<Option<User>> {
        let reply: UsersFindNameReply = self
            .get("/users/find-name", &[("username", username.to_string())])
            .await?;
        Ok(reply.exact.filter(|u| u.user_id > 0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn private_rotated_grant_survives_failed_or_discarded_verification() {
        for fail_first in [true, false] {
            let server = MockServer::start().await;
            let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-recovery-retry-private");
            let refresh_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let calls = refresh_calls.clone();
            Mock::given(method("POST")).and(path("/api/oauth2/token"))
                .respond_with(move |_: &wiremock::Request| {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        ResponseTemplate::new(200).set_body_json(serde_json::json!({
                            "access_token":"rotated-private", "refresh_token":"one-use-r2", "expires_in":7200
                        }))
                    } else {
                        ResponseTemplate::new(400).set_body_json(serde_json::json!({"error":"invalid_grant"}))
                    }
                }).mount(&server).await;
            let me_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let calls = me_calls.clone();
            Mock::given(method("GET"))
                .and(path("/api/me"))
                .respond_with(move |_: &wiremock::Request| {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 && fail_first {
                        ResponseTemplate::new(503)
                    } else {
                        ResponseTemplate::new(200)
                            .set_body_json(serde_json::json!({"me":{"user_id":99}}))
                    }
                })
                .mount(&server)
                .await;
            let client = logged_in_client("old-access").await;
            let mut source = client.token_set().await.unwrap();
            source.access_token = "sibling-expired".into();
            source.refresh_token = "one-use-r1".into();
            source.expires_at = 1;
            client.store.save(&source).unwrap();
            client.pause_requests();
            let first = client
                .stored_session_candidate()
                .await
                .unwrap()
                .unwrap()
                .verify_recovery()
                .await;
            assert_eq!(first.is_err(), fail_first);
            drop(first); // Also model a verified verdict arriving after its generation timed out.
            assert_eq!(client.store.load().unwrap().unwrap(), source);
            let verified = client
                .stored_session_candidate()
                .await
                .unwrap()
                .unwrap()
                .verify_recovery()
                .await
                .unwrap();
            let (active, user) = verified.commit().unwrap();
            assert_eq!(user.user_id, 99);
            assert_eq!(active.valid_token().await.unwrap(), "rotated-private");
            assert_eq!(
                refresh_calls.load(Ordering::SeqCst),
                1,
                "one-use source is never spent twice"
            );
            assert_eq!(me_calls.load(Ordering::SeqCst), 2);
        }
    }

    #[tokio::test]
    async fn recovery_refresh_and_identity_stay_private_until_verified_commit() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-recovery-private");
        Mock::given(method("POST")).and(path("/api/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token":"verified-access", "refresh_token":"verified-refresh", "expires_in":7200
            }))).mount(&server).await;
        Mock::given(method("GET"))
            .and(path("/api/me"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"me":{"user_id":99,"username":"new member"}}),
                ),
            )
            .mount(&server)
            .await;
        let client = logged_in_client("old-access").await;
        let mut sibling = client.token_set().await.unwrap();
        sibling.access_token = "sibling-expired".into();
        sibling.refresh_token = "sibling-refresh".into();
        sibling.expires_at = OffsetDateTime::now_utc().unix_timestamp() - 10;
        client.store.save(&sibling).unwrap();
        client.pause_requests();
        let candidate = client.stored_session_candidate().await.unwrap().unwrap();
        assert!(Arc::ptr_eq(&candidate.api_gate, &client.api_gate));
        let verified = candidate.verify_recovery().await.unwrap();
        assert_eq!(client.token_set().await.unwrap().access_token, "old-access");
        assert_eq!(
            client.store.load().unwrap().unwrap(),
            sibling,
            "candidate refresh stays private"
        );
        assert!(matches!(client.valid_token().await, Err(Error::Throttled)));
        let (active, user) = verified.commit().unwrap();
        assert_eq!(user.user_id, 99);
        assert_eq!(active.valid_token().await.unwrap(), "verified-access");
        assert_eq!(
            active.store.load().unwrap().unwrap().refresh_token,
            "verified-refresh"
        );
        assert!(
            client.requests_paused(),
            "old tasks never inherit the verified grant"
        );
    }

    #[tokio::test]
    async fn verified_recovery_does_not_overwrite_a_newer_sibling_login() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-recovery-stale");
        Mock::given(method("GET"))
            .and(path("/api/me"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"me":{"user_id":99}})),
            )
            .mount(&server)
            .await;
        let client = logged_in_client("old-access").await;
        let mut sibling = client.token_set().await.unwrap();
        sibling.access_token = "candidate".into();
        sibling.refresh_token = "candidate-refresh".into();
        client.store.save(&sibling).unwrap();
        let verified = client
            .stored_session_candidate()
            .await
            .unwrap()
            .unwrap()
            .verify_recovery()
            .await
            .unwrap();
        sibling.access_token = "newest".into();
        client.store.save(&sibling).unwrap();
        assert!(verified.commit().is_err());
        assert_eq!(client.store.load().unwrap().unwrap(), sibling);
        assert_eq!(client.token_set().await.unwrap().access_token, "old-access");
    }

    #[tokio::test]
    async fn access_only_logout_and_expiry_clear_only_the_matching_store() {
        let _env = EnvGuard::hold("http://127.0.0.1:1", "/tmp/wftui-access-only");
        let client = logged_in_client("access-only").await;
        let mut grant = client.token_set().await.unwrap();
        grant.refresh_token.clear();
        client.set_tokens(grant.clone()).await.unwrap();
        assert!(client.take_tokens().await.unwrap().is_some());
        assert!(client.store.load().unwrap().is_none());
        let restarted =
            WfApiClient::with_store(client.store.clone(), client.base_url(), client.client_id())
                .unwrap();
        assert!(!restarted.has_tokens().await);
        grant.expires_at = 1;
        client.set_tokens(grant.clone()).await.unwrap();
        assert!(matches!(client.valid_token().await, Err(Error::NoToken)));
        assert!(client.store.load().unwrap().is_none());
        client.set_tokens(grant.clone()).await.unwrap();
        let mut newer = grant;
        newer.access_token = "newer-access-only".into();
        client.store.save(&newer).unwrap();
        assert!(matches!(client.valid_token().await, Err(Error::NoToken)));
        assert_eq!(client.store.load().unwrap().unwrap(), newer);
    }
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Env overrides (base URL, client id, config dir) are process-global:
    /// hold one lock for the whole test and give each test its own config dir.
    use config::ENV_LOCK;

    struct EnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        dir: std::path::PathBuf,
        /// The process's prior env, restored on drop — set back or removed,
        /// never left pointing at the deleted fixture dir (logging.rs's
        /// documented "restored, never removed" policy; #660).
        prior: [(String, Option<String>); 3],
    }

    impl EnvGuard {
        fn hold(base: &str, dir: &str) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            // Pid-suffix the fixture dir, like the app crate's tests do:
            // two test binaries running `cargo test --workspace` must not
            // share — or delete each other's — fixtures (#660).
            let dir = format!("{dir}-{}", std::process::id());
            let prior = [
                (
                    "WFTUI_BASE_URL".to_string(),
                    std::env::var("WFTUI_BASE_URL").ok(),
                ),
                (
                    "WFTUI_OAUTH_CLIENT_ID".to_string(),
                    std::env::var("WFTUI_OAUTH_CLIENT_ID").ok(),
                ),
                (
                    "WFTUI_CONFIG_DIR".to_string(),
                    std::env::var("WFTUI_CONFIG_DIR").ok(),
                ),
            ];
            unsafe { std::env::set_var("WFTUI_BASE_URL", base) };
            unsafe { std::env::set_var("WFTUI_OAUTH_CLIENT_ID", "test-client") };
            unsafe { std::env::set_var("WFTUI_CONFIG_DIR", &dir) };
            // The whole point of the guard: from here on, every path this
            // process resolves must be inside the fixture dir. Asserting it
            // *before* any client is built (and so before any `save()`) is
            // what turns a lost race on the process-global variable into a
            // loud test failure instead of a silent write to the machine
            // owner's real `~/.config/wftui/token.json` — issue #565, where
            // exactly that happened and destroyed the operator's session.
            let path = config::token_path();
            assert!(
                path.starts_with(&dir),
                "token store escaped the fixture dir: {path:?} is not under {dir}"
            );
            assert!(
                !path.starts_with(config::default_config_root()),
                "a test resolved the real config dir: {path:?}"
            );
            let _ = std::fs::remove_dir_all(&dir);
            EnvGuard {
                _lock: lock,
                dir: std::path::PathBuf::from(&dir),
                prior,
            }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // Restore (set back or remove) — the variable is never just
            // dropped on the floor pointing at a deleted fixture dir (#660).
            for (name, value) in &self.prior {
                match value {
                    Some(v) => unsafe { std::env::set_var(name, v) },
                    None => unsafe { std::env::remove_var(name) },
                }
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Caller must already hold `EnvGuard` (the env is process-global).
    async fn logged_in_client(token: &str) -> WfApiClient {
        let c = WfApiClient::new().unwrap();
        // Re-checked here because the very next line SAVES a token set: if
        // the store were the real one, this fixture would overwrite the
        // machine owner's session (issue #565).
        assert!(
            !c.store_path().starts_with(config::default_config_root()),
            "refusing to write a fixture token set into the real config dir: {:?}",
            c.store_path()
        );
        c.set_tokens(TokenSet {
            origin: String::new(),
            client_id: String::new(),
            access_token: token.into(),
            refresh_token: "refresh-1".into(),
            expires_at: OffsetDateTime::now_utc().unix_timestamp() + 3600,
            scope: "test".into(),
        })
        .await
        .unwrap();
        c
    }

    /// Issue #712: the politeness gates run on real time in tests too. A
    /// second write on one client therefore sleeps the full 30 s
    /// `WRITE_COOLDOWN_MS` — 30.6 s of the `common` suite's 36.8 s was one
    /// test doing exactly that, and the suite burned 36.8 s of wall clock
    /// for 1.9 s of CPU.
    ///
    /// A test that is about *what* goes on the wire, rather than about the
    /// spacing between requests, opens the gates first. The gate behaviour
    /// itself stays covered, and deliberately still waits, in
    /// `upload_attachment_re_anchors_the_write_gate_on_success` and the
    /// `ratelimit` module's own tests; the guard against a new multi-write
    /// test re-introducing the wait is
    /// `write_gate_is_opened_in_every_test_that_writes_twice`.
    ///
    /// Call it before *each* write, not once up front: a successful write
    /// `penalize`s the gate back to the full cool-down, which a fresh
    /// zero-`min` gate is the simplest way to clear.
    fn open_gates(c: &mut WfApiClient) {
        c.write_gate = Arc::new(Gate::new(0));
        c.image_gate = Arc::new(Gate::new(0));
        c.ai_gate = Arc::new(Gate::new(0));
    }

    /// GUARD (issue #565). The suite must never read or write the machine
    /// owner's real config dir, and must never send a request to the live
    /// site. It once did both: `WfApiClient::new()` resolved
    /// `~/.config/wftui/token.json`, a `wftui` test really `GET /api/me`'d
    /// windowsforum.com with the operator's bearer, and this crate's own
    /// fixture (`tok-1`/`refresh-1`/`test`) was found written into the real
    /// store. This test pins the two properties that make that impossible:
    /// the fixture env resolves every path inside the scratch dir, and a
    /// *poisoned* config dir (one that cannot hold a store at all) yields no
    /// session and fails a save loudly instead of falling back to anything
    /// real.
    #[tokio::test]
    async fn guard_no_test_can_reach_the_real_config_dir_or_the_live_site() {
        let real = config::default_config_root();
        let dir = "/tmp/wftui-t-guard";
        {
            let env = EnvGuard::hold("http://127.0.0.1:1", dir);
            // `hold` pid-suffixes the fixture dir (#660); compare against
            // the dir it actually created.
            let dir = env.dir.to_string_lossy().to_string();
            for path in [
                config::token_path(),
                config::log_path(),
                config::update_root(),
                config::token_path_for("other-site"),
                config::drafts_path_for("other-site"),
                crate::site::config_path(),
            ] {
                assert!(path.starts_with(&dir), "escaped the scratch dir: {path:?}");
                assert!(
                    !path.starts_with(&real),
                    "resolved the real config dir: {path:?}"
                );
            }
            let c = WfApiClient::new().unwrap();
            assert!(c.store_path().starts_with(&dir), "{:?}", c.store_path());
            assert_eq!(c.base_url(), "http://127.0.0.1:1");
            assert!(
                !c.base_url().contains("windowsforum.com"),
                "a test client must never be pointed at the live site"
            );
            assert!(
                !c.has_tokens().await,
                "a scratch config dir holds no session"
            );
        }

        // Poisoned: the config dir is a plain FILE, so a store under it can
        // neither be read nor created. Nothing may quietly fall back to a
        // usable (i.e. real) location. (`hold` pid-suffixes the fixture
        // dir, so the poison is planted at the path it actually created.)
        let poison_base = "/tmp/wftui-t-guard-poison";
        let _ = std::fs::remove_dir_all(poison_base);
        let _ = std::fs::remove_file(poison_base);
        {
            let env = EnvGuard::hold("http://127.0.0.1:1", poison_base);
            let _ = std::fs::remove_dir_all(&env.dir);
            std::fs::write(&env.dir, b"poison").unwrap();
            let store = token::Store::new();
            assert!(store.path().starts_with(&env.dir), "{:?}", store.path());
            assert!(
                !matches!(store.load(), Ok(Some(_))),
                "a poisoned config dir must never yield a session"
            );
            assert!(
                store
                    .save(&TokenSet {
                        origin: String::new(),
                        client_id: String::new(),
                        access_token: "guard".into(),
                        refresh_token: "guard".into(),
                        expires_at: 0,
                        scope: "guard".into(),
                    })
                    .is_err(),
                "a stray save must fail loudly, not land in the real store"
            );
        }
        let _ = std::fs::remove_file(poison_base);
    }

    /// Issue #712: the `common` suite once took 36.8 s of wall clock for
    /// 1.9 s of CPU, because one test did two `upload_attachment` calls on
    /// one client and slept the real 30 s `WRITE_COOLDOWN_MS` between them.
    ///
    /// The gates are deliberately real everywhere else, so nothing stops the
    /// next multi-write test from doing it again — and a 30 s test reads as
    /// "the suite is just slow", not as a mistake. This scan is the guard: a
    /// test that calls a write-gated method more than once must also call
    /// `open_gates`, or be named here as one that waits on purpose.
    ///
    /// It checks that `open_gates` is *mentioned*, not that it is called
    /// often enough — a successful write re-`penalize`s the gate, so a test
    /// with three writes needs three calls. That part is self-evident to
    /// whoever writes it, because the test is slow until they get it right.
    #[test]
    fn write_gate_is_opened_in_every_test_that_writes_twice() {
        // The methods that `wait()` on `write_gate`, directly or through
        // `post_form`/`delete_unit_write`.
        const WRITE_CALLS: [&str; 9] = [
            ".reply(",
            ".create_thread(",
            ".reply_conversation(",
            ".create_conversation(",
            ".edit_post(",
            ".upload_attachment(",
            ".delete_post(",
            ".mark_solution(",
            ".delete_conversation(",
        ];
        // Tests whose subject *is* the spacing, so they must keep waiting.
        const WAITS_ON_PURPOSE: [&str; 1] =
            ["upload_attachment_re_anchors_the_write_gate_on_success"];

        let src = include_str!("api.rs");
        // Split on the test-function boundary; the first chunk is everything
        // before the first test and is not one.
        let mut offenders = Vec::new();
        for chunk in src.split("    async fn ").skip(1) {
            let name = chunk
                .split(['(', '<'])
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if WAITS_ON_PURPOSE.contains(&name.as_str()) {
                continue;
            }
            let writes: usize = WRITE_CALLS.iter().map(|m| chunk.matches(m).count()).sum();
            if writes >= 2 && !chunk.contains("open_gates") {
                offenders.push(format!("{name} ({writes} write calls)"));
            }
        }
        assert!(
            offenders.is_empty(),
            "these tests write more than once without opening the write gate, so \
             each extra write sleeps the real {} ms cool-down (#712): {:?}",
            config::WRITE_COOLDOWN_MS,
            offenders
        );
    }

    /// Issue #557: two instances sharing one config dir rotate each other's
    /// refresh token out from under themselves. `stored_session_candidate` must
    /// pick up what the sibling wrote — and must report `false` (nothing to
    /// recover) when the file is missing or already the token set in memory,
    /// so the caller can end the session instead of looping.
    /// #709: a second file goes up under the key the first one minted, so
    /// one post's attachments share one key — and the key request is not
    /// repeated.
    #[tokio::test]
    async fn a_second_upload_reuses_the_first_keys() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-upload-reuse");
        Mock::given(method("POST"))
            .and(path("/api/attachments/new-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "key-1"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/attachments/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "attachment": {"attachment_id": 55, "filename": "shot.png"}
            })))
            .mount(&server)
            .await;

        // Two writes on one client: without this the second `upload_attachment`
        // sleeps the full 30 s write cool-down for a test that is about key
        // reuse, not spacing (#712).
        let mut c = logged_in_client("tok-1").await;
        open_gates(&mut c);
        let (key, _) = c
            .upload_attachment("post", &[], "a.png".into(), vec![1], "image/png", None)
            .await
            .unwrap();
        // A *successful* upload re-anchors the cool-down by `penalize`-ing the
        // gate (#644), so opening it once up front is not enough — the second
        // call would still sleep the full 30 s.
        open_gates(&mut c);
        let (key2, _) = c
            .upload_attachment(
                "post",
                &[],
                "b.png".into(),
                vec![2],
                "image/png",
                Some(&key),
            )
            .await
            .unwrap();
        assert_eq!(key2, key, "the second file joins the first one's key");
        // `expect(1)` on the key mock is the other half: it must not be
        // minted twice.
    }

    /// #697: the gallery's full-size bytes come from the API itself
    /// (`/api/media/{id}/data`) and need the bearer token — but an image URL
    /// is attacker-influenced (any post can carry an `[IMG]` pointing
    /// anywhere), so the token must never leave our own API. Both halves are
    /// the contract.
    #[tokio::test]
    async fn fetch_bytes_sends_the_token_only_to_our_own_api() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-fetchauth");
        let png: Vec<u8> = vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, b'I', b'H', b'D', b'R',
        ];
        // Our own API path: the request must carry the grant.
        Mock::given(method("GET"))
            .and(path("/api/media/7/data"))
            .and(wiremock::matchers::header("authorization", "Bearer tok-1"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(png.clone(), "image/png"))
            .mount(&server)
            .await;
        // Anywhere else on the same host: it must NOT.
        Mock::given(method("GET"))
            .and(path("/data/attachments/9.jpg"))
            .respond_with(move |req: &wiremock::Request| {
                if req.headers.get("authorization").is_some() {
                    // A leaked grant is a failure, not a fallback.
                    ResponseTemplate::new(500)
                } else {
                    ResponseTemplate::new(200).set_body_raw(
                        vec![0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a],
                        "image/png",
                    )
                }
            })
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let api_url = format!("{}/api/media/7/data", server.uri());
        assert!(
            c.fetch_bytes(&api_url, 1024).await.is_ok(),
            "the API's own media needs the token"
        );
        let other = format!("{}/data/attachments/9.jpg", server.uri());
        assert!(
            c.fetch_bytes(&other, 1024).await.is_ok(),
            "a non-API image URL must be fetched WITHOUT the token"
        );
    }

    #[test]
    fn image_authentication_matches_canonical_origin_and_api_path() {
        let _env = EnvGuard::hold("http://127.0.0.1:1", "/tmp/wftui-image-auth-scope");
        let mut client = WfApiClient::with_store(
            token::Store::with_path(std::env::temp_dir().join("wftui-image-auth-scope/token.json")),
            "https://forum.example",
            "fixture-client",
        )
        .unwrap();
        client.base = "HTTPS://FORUM.EXAMPLE:443".into();
        for url in [
            "https://forum.example/api/media/7/data",
            "HTTPS://FORUM.EXAMPLE:443/api/media/7/data",
        ] {
            assert!(client.image_uses_bearer(url), "equivalent origin: {url}");
        }
        for url in [
            "https://forum.example:444/api/media/7/data",
            "http://forum.example/api/media/7/data",
            "https://forum.example.evil/api/media/7/data",
            "https://forum.example@evil.example/api/media/7/data",
            "https://user@forum.example/api/media/7/data",
            "https://forum.example/api-elsewhere/media/7/data",
            "https://forum.example/api/../public/7.png",
            "https://forum.example/api/%2e%2e/public/7.png",
        ] {
            assert!(
                !client.image_uses_bearer(url),
                "outside API authentication scope: {url}"
            );
        }
        // Configuration currently accepts origins only. Keep this helper's
        // path boundary correct without broadening that configuration policy.
        client.base = "https://forum.example/community".into();
        assert!(client.image_uses_bearer("https://forum.example/community/api/media/7/data"));
        assert!(!client.image_uses_bearer("https://forum.example/api/media/7/data"));
        assert!(!client.image_uses_bearer("https://forum.example/community/api/../public/7.png"));
        client.base = "HTTP://FORUM.EXAMPLE:80".into();
        assert!(client.image_uses_bearer("http://forum.example/api/media/7/data"));
    }

    #[tokio::test]
    async fn fetch_bytes_authenticates_equivalent_origin_spelling() {
        let server = MockServer::start().await;
        let origin = server.uri().replacen("http://", "HTTP://", 1);
        let _env = EnvGuard::hold(&origin, "/tmp/wftui-image-auth-case");
        Mock::given(method("GET"))
            .and(path("/api/media/7/data"))
            .and(wiremock::matchers::header(
                "authorization",
                "Bearer tok-case",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(vec![0x89u8, b'P', b'N', b'G'], "image/png"),
            )
            .mount(&server)
            .await;
        let client = logged_in_client("tok-case").await;
        assert!(
            client
                .fetch_bytes(&format!("{}/api/media/7/data", server.uri()), 1024)
                .await
                .is_ok()
        );
    }

    /// #680/#696/#697: both catalog envelopes, against **captured live
    /// responses** rather than hand-written JSON.
    ///
    /// This is the lesson of #696: the first version of these tests invented
    /// their own fixture, so `rating_average` — a field that does not exist
    /// on the wire — passed happily while the real rating never rendered. A
    /// captured body also carries the shapes nobody would think to invent,
    /// like `review_count: null`, which fails a plain `u64` outright
    /// (`#[serde(default)]` covers a missing field, not an explicit null).
    /// **Whole captured bodies**, not field-filtered ones (#698). The first
    /// attempt at this captured the response but selected only the fields
    /// the model claimed to want, which dropped `tags` — and `tags` is
    /// exactly the field whose shape (`[]`, not a map) failed the entire
    /// Resources list in production. A fixture is only as good as the part
    /// of the body it kept.
    const MEDIA_PAGE_JSON: &str = include_str!("testdata/media_page.json");
    const RESOURCES_PAGE_JSON: &str = include_str!("testdata/resources_page.json");
    const RESOURCE_JSON: &str = include_str!("testdata/resource.json");
    /// Captured verbatim from the live TuiLink relay (#716), not written by
    /// hand — the same rule as every other fixture here.
    const DRAFTS_JSON: &str = include_str!("testdata/drafts.json");

    /// #716: the relay's envelope, against a body captured from production.
    #[tokio::test]
    async fn list_drafts_maps_the_relay_envelope() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-drafts");
        Mock::given(method("GET"))
            .and(path("/api/wf-tui-drafts"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(DRAFTS_JSON, "application/json"))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let drafts = c.list_drafts().await.expect("drafts");
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0].key, "thread-51465");
        assert_eq!(drafts[0].message, "written in the browser");
        assert_eq!(drafts[0].last_update, 1_788_767_239);
        assert!(!drafts[0].has_attachments);
        // The key XF matches on must map back to the composer it belongs to.
        assert_eq!(
            crate::drafts::DraftKey::from_xf_key(&drafts[0].key),
            Some(crate::drafts::DraftKey::ThreadReply(51465))
        );
    }

    /// #62: the delete carries `key` in the QUERY STRING — PHP never
    /// populates $_POST for a DELETE, so the form body the old code sent
    /// read as an empty key and the relay answered 400, leaving the
    /// already-posted draft on the site.
    #[tokio::test]
    async fn delete_draft_carries_the_key_in_the_query_string() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-draftdel");
        Mock::given(method("DELETE"))
            .and(path("/api/wf-tui-drafts"))
            .and(wiremock::matchers::query_param("key", "thread-51465"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "success": true })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        c.delete_draft("thread-51465").await.expect("the delete");
    }

    /// The write half goes out as a form under XF's own key, and — the part
    /// that is easy to get wrong — through the **api** gate, not the write
    /// gate: a draft is not a flood-checked write, and the 30 s cool-down on
    /// every composer close would be unusable.
    #[tokio::test]
    async fn save_draft_posts_the_form_without_burning_the_write_gate() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-draftsave");
        Mock::given(method("POST"))
            .and(path("/api/wf-tui-drafts"))
            .and(wiremock::matchers::body_string_contains("key=thread-7"))
            .and(wiremock::matchers::body_string_contains("message=hello"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true, "action": "save"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let before = c.write_gate.pending_wait();
        c.save_draft("thread-7", "hello", "", None)
            .await
            .expect("save");
        assert!(
            c.write_gate.pending_wait() <= before,
            "a draft must not consume the 30s write cool-down a real post needs"
        );
    }

    /// Ask the AI: one whole turn captured from the live relay, streamed back
    /// in small pieces the way a real connection delivers it.
    const AI_STREAM: &str = include_str!("testdata/ask_ai_stream.sse");
    const AI_USAGE_JSON: &str = include_str!("testdata/ask_ai_usage.json");

    fn ai_request() -> crate::ai::AskRequest {
        crate::ai::AskRequest {
            message: "What is KB5044284?".into(),
            conversation_id: "tuiC0nv".into(),
            turn_id: "tuiTurn1".into(),
            ..Default::default()
        }
    }

    async fn collect(
        mut rx: tokio::sync::mpsc::UnboundedReceiver<crate::ai::AiEvent>,
    ) -> Vec<crate::ai::AiEvent> {
        let mut out = Vec::new();
        while let Some(e) = rx.recv().await {
            out.push(e);
        }
        out
    }

    #[tokio::test]
    async fn ask_ai_streams_the_captured_turn_through_the_relay() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-askai");
        Mock::given(method("POST"))
            .and(path("/api/wf-tui-ai"))
            .and(header("X-WF-Turn-Id", "tuiTurn1"))
            .and(header("authorization", "Bearer tok-1"))
            .and(wiremock::matchers::body_string_contains(
                "conversation_id=tuiC0nv",
            ))
            .and(wiremock::matchers::body_string_contains(
                "message=What+is+KB5044284%3F",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(AI_STREAM, "text/event-stream; charset=utf-8"),
            )
            .expect(1)
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        c.ask_ai(&ai_request(), tx).await.expect("turn");
        let events = collect(rx).await;
        assert_eq!(events.last(), Some(&crate::ai::AiEvent::Completed));
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                crate::ai::AiEvent::Delta(d) => Some(d.as_str()),
                _ => None,
            })
            .collect();
        assert!(text.starts_with("KB5044284 is the"), "{text}");
        assert!(
            c.ai_gate.pending_wait() > Duration::ZERO,
            "a turn spends the AI lane"
        );
        assert!(
            c.write_gate.pending_wait() == Duration::ZERO,
            "a question is not a forum write and must not arm the 30 s cool-down"
        );
    }

    /// chat.php's own flood refusal comes back as a 429 with Retry-After; it
    /// has to hold the AI lane shut for that long, or the next Enter asks
    /// again immediately and is refused again.
    #[tokio::test]
    async fn ask_ai_rate_limit_holds_the_ai_lane_for_retry_after() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-askai429");
        Mock::given(method("POST"))
            .and(path("/api/wf-tui-ai"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "9")
                    .set_body_json(serde_json::json!({
                        "errors": [{"code": "rate_limited", "message": "Wait 9s before messaging again.", "params": []}]
                    })),
            )
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let err = c.ask_ai(&ai_request(), tx).await.expect_err("429");
        assert!(
            matches!(err, Error::RateLimited { retry_after: Some(d) } if d == Duration::from_secs(9)),
            "{err:?}"
        );
        assert!(c.ai_gate.pending_wait() >= Duration::from_secs(8));
        // #169: the relay refused, not the forum. Browsing goes on.
        assert!(
            c.api_gate.pending_wait() < Duration::from_secs(5),
            "{:?}",
            c.api_gate.pending_wait()
        );
    }

    /// #113: a refusal inside the stream (chat.php's `error` frame with
    /// `retry_after`, under a 200) holds the AI lane for that long too — the
    /// old path only displayed the wait. The API lane is untouched.
    #[tokio::test]
    async fn an_in_stream_rate_limit_holds_the_ai_lane() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-askai-stream-429");
        Mock::given(method("POST"))
            .and(path("/api/wf-tui-ai"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "data: {\"type\":\"error\",\"code\":\"rate_limited\",\"detail\":\"Slow down\",\"status_code\":429,\"retry_after\":60}\n\n",
                "text/event-stream",
            ))
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        c.ask_ai(&ai_request(), tx).await.unwrap();
        assert!(
            matches!(rx.recv().await, Some(crate::ai::AiEvent::Failed { retry_after: Some(d), .. }) if d == Duration::from_secs(60))
        );
        assert!(
            c.ai_gate.pending_wait() >= Duration::from_secs(55),
            "{:?}",
            c.ai_gate.pending_wait()
        );
        assert!(
            c.api_gate.pending_wait() < Duration::from_secs(5),
            "navigation is not held: {:?}",
            c.api_gate.pending_wait()
        );
    }

    /// The relay reports chat.php's refusals in XF's envelope with
    /// chat.php's own code, which the app acts on (`history_required` means
    /// resend with the transcript).
    #[tokio::test]
    async fn ask_ai_surfaces_chat_codes_from_the_relay_envelope() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-askai409");
        Mock::given(method("POST"))
            .and(path("/api/wf-tui-ai"))
            .respond_with(ResponseTemplate::new(409).set_body_json(serde_json::json!({
                "errors": [{"code": "history_required", "message": "Local history is required to restore this conversation.", "params": []}]
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let err = c.ask_ai(&ai_request(), tx).await.expect_err("409");
        assert!(
            matches!(&err, Error::Api { code, status: 409, .. } if code == "history_required"),
            "{err:?}"
        );
    }

    /// Dropping the receiver is how the app cancels a turn: the call must
    /// stop reading and return, not drain the rest of a long answer.
    #[tokio::test]
    async fn ask_ai_stops_when_the_receiver_is_gone() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-askaicancel");
        Mock::given(method("POST"))
            .and(path("/api/wf-tui-ai"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(AI_STREAM, "text/event-stream"))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        c.ask_ai(&ai_request(), tx)
            .await
            .expect("a cancelled turn is not an error");
    }

    #[tokio::test]
    async fn ai_usage_maps_the_captured_relay_body() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-aiusage");
        Mock::given(method("GET"))
            .and(path("/api/wf-tui-ai"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(AI_USAGE_JSON, "application/json"),
            )
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let usage = c.ai_usage().await.expect("usage");
        assert!(usage.unlimited);
        assert_eq!(usage.tier.as_deref(), Some("unlimited"));
    }

    #[tokio::test]
    async fn media_list_maps_the_gallery_envelope() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-medialist");
        Mock::given(method("GET"))
            .and(path("/api/media"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(MEDIA_PAGE_JSON, "application/json"),
            )
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let reply = c.media_list(None, 1).await.unwrap();
        assert_eq!(reply.media.len(), 1);
        let m = &reply.media[0];
        assert_eq!(m.media_id, 35691);
        assert!(m.is_image(), "media_type: {:?}", m.media_type);
        assert_eq!(m.px(), Some((1536, 1024)));
        assert!(
            m.thumbnail_url
                .as_deref()
                .is_some_and(|u| u.contains("/xfmg/thumbnail/"))
        );
        assert!(m.media_url.as_deref().is_some_and(|u| u.ends_with("/data")));
        assert_eq!(m.username, "WindowsForum AI");
        assert_eq!(m.category_id, 11);
        assert_eq!(reply.pagination.last_page, 2092);
    }

    /// A category scopes the same envelope to that category's content route.
    #[tokio::test]
    async fn media_list_with_a_category_uses_the_category_content_route() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-mediacat");
        Mock::given(method("GET"))
            .and(path("/api/media-categories/11/content"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(MEDIA_PAGE_JSON, "application/json"),
            )
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let reply = c.media_list(Some(11), 1).await.unwrap();
        assert_eq!(
            reply.media.len(),
            1,
            "the category route must be the one called"
        );
    }

    #[tokio::test]
    async fn resources_list_maps_the_resource_envelope_and_rating() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-reslist");
        Mock::given(method("GET"))
            .and(path("/api/resources"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(RESOURCES_PAGE_JSON, "application/json"),
            )
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let reply = c.resources_list(1).await.unwrap();
        assert_eq!(reply.resources.len(), 1);
        let r = &reply.resources[0];
        assert_eq!(r.resource_id, 1);
        assert_eq!(
            r.tag_line,
            "Windows diagnostic collector for support and troubleshooting"
        );
        assert_eq!(r.download_count, 5678);
        assert_eq!(r.version, "2.5.8");
        // The whole point of #696: this is `rating_avg` on the wire.
        assert_eq!(r.rating_avg, Some(5.0));
        assert_eq!(r.rating_count, 2);
        // And the whole point of the null hardening: XF sends this as null.
        assert_eq!(r.review_count, 0);
        // #698: `tags` is an ARRAY here. Demanding a map failed the whole
        // reply — "invalid type: sequence, expected a map" — and took the
        // Resources screen with it.
        assert!(r.tags.is_empty(), "an untagged resource: {:?}", r.tags);
    }

    /// Tags decode from either spelling, and never fail the reply.
    #[test]
    fn tags_decode_from_an_array_a_keyed_map_or_nothing() {
        #[derive(serde::Deserialize)]
        struct Holder {
            #[serde(default, deserialize_with = "crate::models::deserialize_tags_for_test")]
            tags: Vec<String>,
        }
        for (body, want) in [
            (r#"{"tags": ["bg3", "windows"]}"#, vec!["bg3", "windows"]),
            (r#"{"tags": []}"#, vec![]),
            (r#"{"tags": null}"#, vec![]),
            (r#"{}"#, vec![]),
            (r#"{"tags": {"12": {"tag": "bg3"}}}"#, vec!["bg3"]),
            (r#"{"tags": [17, "ok"]}"#, vec!["ok"]),
        ] {
            let got: Holder = serde_json::from_str(body).expect(body);
            let mut got = got.tags;
            got.sort();
            let mut want: Vec<String> = want.into_iter().map(String::from).collect();
            want.sort();
            assert_eq!(got, want, "{body}");
        }
    }

    /// The single-resource call is what the in-client page renders: the
    /// BBCode body, the nested category, the icon.
    #[tokio::test]
    async fn resource_maps_the_page_the_client_renders() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-resource");
        Mock::given(method("GET"))
            .and(path("/api/resources/1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(RESOURCE_JSON, "application/json"),
            )
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let r = c.resource(1).await.unwrap().resource;
        assert_eq!(r.resource_id, 1);
        assert_eq!(r.version, "2.5.8");
        assert!(r.description.contains("[B]"), "the BBCode body, unparsed");
        assert_eq!(
            r.category.as_ref().map(|c| c.title.as_str()),
            Some("Diagnostic Tools")
        );
        assert!(r.icon_url.is_some());
        assert_eq!(r.rating_avg, Some(5.0));
    }

    /// `take_tokens` must hand back the live grant *and* leave nothing
    /// behind in one step — logout revokes from the snapshot, so if anything
    /// (memory or disk) survived, a grant the user believes revoked would
    /// still be live. Holding the token lock across snapshot + erase is what
    /// makes the two indivisible; the behaviour pin is that after the call
    /// neither place holds a session and `valid_token` reports `NoToken`.
    #[tokio::test]
    async fn take_tokens_snapshots_the_grant_and_ends_the_local_session_at_once() {
        let _env = EnvGuard::hold("http://127.0.0.1:1", "/tmp/wftui-test-take");
        let client = logged_in_client("access-1").await;

        let snapshot = client
            .take_tokens()
            .await
            .unwrap()
            .expect("logout revokes from the snapshot, so it must get one");
        assert_eq!(snapshot.access_token, "access-1");
        assert_eq!(snapshot.refresh_token, "refresh-1");

        assert!(!client.has_tokens().await, "memory must be empty");
        assert!(client.token_set().await.is_none());
        assert!(
            token::Store::new().load().unwrap().is_none(),
            "the store must be erased"
        );
        assert!(matches!(client.valid_token().await, Err(Error::NoToken)));

        // Idempotent: a second take is empty and still erases cleanly.
        assert!(client.take_tokens().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn stored_session_candidate_takes_a_siblings_rotated_token_only_once() {
        let _env = EnvGuard::hold("http://127.0.0.1:1", "/tmp/wftui-test-adopt");
        let client = logged_in_client("access-1").await;

        // Same token set on disk as in memory: nothing to adopt.
        assert!(client.stored_session_candidate().await.unwrap().is_none());

        // A sibling instance refreshes and rewrites the store.
        let store = token::Store::new();
        store
            .save(&TokenSet {
                origin: client.base_url().into(),
                client_id: client.client_id().into(),
                access_token: "access-2".into(),
                refresh_token: "refresh-2".into(),
                expires_at: OffsetDateTime::now_utc().unix_timestamp() + 3600,
                scope: "test".into(),
            })
            .unwrap();
        let candidate = client
            .stored_session_candidate()
            .await
            .unwrap()
            .expect("candidate");
        assert_eq!(candidate.valid_token().await.unwrap(), "access-2");
        assert_eq!(
            client.valid_token().await.unwrap(),
            "access-1",
            "candidate is not active"
        );
        // Preparing again never publishes the replacement.
        assert!(client.stored_session_candidate().await.unwrap().is_some());

        // No store at all is not something to recover from either.
        client.forget_tokens().await.unwrap();
        store.erase().unwrap();
        assert!(client.stored_session_candidate().await.unwrap().is_none());
    }

    /// A grant minted for another origin (or client id) must never be
    /// installed by the recovery path — the construction-time quarantine
    /// contract applies to adoption too (#35). The store is also read under
    /// the token lock, so a refresh racing the adoption cannot clobber the
    /// grant it just rotated in with the one it rotated out (#48).
    #[tokio::test]
    async fn stored_session_candidate_sets_a_foreign_grant_aside() {
        let _env = EnvGuard::hold("http://127.0.0.1:1", "/tmp/wftui-test-adopt-foreign");
        let client = logged_in_client("access-1").await;

        // A sibling running against another origin wrote its grant here.
        token::Store::new()
            .save(&TokenSet {
                origin: "https://staging.example".into(),
                client_id: "other-client".into(),
                access_token: "staging-bearer".into(),
                refresh_token: "staging-refresh".into(),
                expires_at: OffsetDateTime::now_utc().unix_timestamp() + 3600,
                scope: "test".into(),
            })
            .unwrap();
        assert!(
            client.stored_session_candidate().await.unwrap().is_none(),
            "a grant minted for another origin must not be installed"
        );
        // The live session is untouched, and the store was set aside for
        // inspection rather than deleted or sent anywhere.
        assert_eq!(client.valid_token().await.unwrap(), "access-1");
        let path = client.store_path().to_path_buf();
        assert!(!path.exists(), "the foreign grant left the live store");
        assert!(
            std::path::Path::new(&format!("{}.foreign", path.display())).exists(),
            "the foreign grant is kept aside, not destroyed"
        );
    }

    /// #46: the error path is the one place a hostile origin can fatten a
    /// response at will (`fetch_bytes`' caps only guard the success branch),
    /// so the body is read under a hard cap instead of `resp.bytes()`-ing
    /// the lot into memory and into the error message.
    #[tokio::test]
    async fn an_error_body_is_read_under_a_cap() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-errcap");
        let big = "a".repeat(1024 * 1024); // 1 MiB, far over the 64 KiB cap
        Mock::given(method("GET"))
            .and(path("/api/me"))
            .respond_with(ResponseTemplate::new(403).set_body_string(big.clone()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/nodes"))
            .respond_with(ResponseTemplate::new(429).set_body_string(big))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        match c.me().await {
            Err(Error::Api {
                code,
                message,
                status: 403,
                ..
            }) => {
                assert_eq!(code, "http_error");
                assert!(
                    message.len() < 80_000,
                    "the body must be capped, not buffered whole: {}",
                    message.len()
                );
            }
            other => panic!("expected a capped http_error, got {other:?}"),
        }
        // The 429 drain is capped the same way, and still lands as
        // RateLimited with its Retry-After handling intact.
        match c.nodes().await {
            Err(Error::RateLimited { .. }) => {}
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[test]
    fn derive_node_depths_walks_the_parent_chain() {
        // Category 0 / Forum 1 / sub-Forum 2, XF's real "/nodes" shape (no
        // `depth` key at all — see issue #509).
        let nodes = vec![
            Node {
                node_id: 10,
                parent_node_id: 0,
                title: "Category".into(),
                ..Default::default()
            },
            Node {
                node_id: 11,
                parent_node_id: 10,
                title: "Forum".into(),
                ..Default::default()
            },
            Node {
                node_id: 12,
                parent_node_id: 11,
                title: "Sub-forum".into(),
                ..Default::default()
            },
        ];
        let derived = derive_node_depths(nodes);
        assert_eq!(derived[0].depth, 0);
        assert_eq!(derived[1].depth, 1);
        assert_eq!(derived[2].depth, 2);
    }

    #[test]
    fn derive_node_depths_is_cycle_safe() {
        // A malformed/circular parent chain must not spin or panic.
        let nodes = vec![
            Node {
                node_id: 1,
                parent_node_id: 2,
                ..Default::default()
            },
            Node {
                node_id: 2,
                parent_node_id: 1,
                ..Default::default()
            },
        ];
        let derived = derive_node_depths(nodes);
        assert!(derived[0].depth < 64);
        assert!(derived[1].depth < 64);
    }

    #[tokio::test]
    async fn thread_read_maps_posts_and_pagination() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-threadread");
        Mock::given(method("GET"))
            .and(path("/api/threads/440365"))
            .and(header("Authorization", "Bearer tok-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "thread": {"thread_id": 440365, "title": "Hello", "view_url": "/windows-news.4/hello.440365/"},
                "posts": [{"post_id": 1, "username": "op", "message": "[B]hi[/B]"}],
                "pagination": {"current_page": 1, "last_page": 3, "per_page": 20, "shown": 20, "total": 55}
            })))
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let reply = c.thread(440365, 1).await.unwrap();
        assert_eq!(reply.thread.title, "Hello");
        assert_eq!(reply.posts[0].message, "[B]hi[/B]");
        assert_eq!(reply.pagination.last_page, 3);
        assert_eq!(
            reply.thread.view_url.as_deref(),
            Some("/windows-news.4/hello.440365/")
        );
    }

    #[tokio::test]
    async fn invalid_page_error_carries_max() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-invalidpage");
        Mock::given(method("GET"))
            .and(path("/api/threads/1"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errors": [{"code": "invalid_page", "message": "Invalid page.", "params": {"max": 4}}]
            })))
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let err = c.thread(1, 99).await.unwrap_err();
        match err {
            Error::Api { code, max_page, .. } => {
                assert_eq!(code, "invalid_page");
                assert_eq!(max_page, Some(4));
            }
            other => panic!("wrong error: {other}"),
        }
    }

    #[tokio::test]
    async fn rate_limit_surfaces_retry_after() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-429");
        Mock::given(method("GET"))
            .and(path("/api/nodes"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "7"))
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        match c.nodes().await.unwrap_err() {
            Error::RateLimited {
                retry_after: Some(d),
            } => assert_eq!(d.as_secs(), 7),
            other => panic!("wrong error: {other}"),
        }
    }

    /// Issue #554: a hostile or broken origin's `Retry-After` can be a
    /// 19-20 digit number that overflows `Instant + Duration` once it
    /// reaches `Gate::penalize`. `error_from_response` must clamp it to a
    /// sane ceiling (an hour) before it ever gets that far — this pins the
    /// clamp itself, independent of `Gate::penalize`'s own `checked_add`
    /// defense in depth.
    #[tokio::test]
    async fn rate_limit_retry_after_is_clamped_to_an_hour() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-429-huge");
        Mock::given(method("GET"))
            .and(path("/api/nodes"))
            .respond_with(
                ResponseTemplate::new(429).insert_header("Retry-After", "18446744073709551615"),
            )
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        match c.nodes().await.unwrap_err() {
            Error::RateLimited {
                retry_after: Some(d),
            } => {
                assert_eq!(
                    d,
                    Duration::from_secs(3600),
                    "must clamp, not pass the raw value through"
                )
            }
            other => panic!("wrong error: {other}"),
        }
    }

    /// A 429's `Retry-After` must actually extend the gate it came from, not
    /// just decorate the returned error: the very next caller must see the
    /// server's requested backoff, not just the normal ~250ms politeness
    /// slot (issue #514).
    #[tokio::test]
    async fn rate_limit_extends_the_gate_the_call_used() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-429-gate");
        Mock::given(method("GET"))
            .and(path("/api/nodes"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "30"))
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        assert!(
            c.api_gate.pending_wait() < Duration::from_secs(1),
            "no penalty yet"
        );
        c.nodes().await.unwrap_err();
        let waited = c.api_gate.pending_wait();
        assert!(
            waited >= Duration::from_secs(28),
            "429's Retry-After: 30 must extend api_gate, got {waited:?}"
        );
    }

    /// `fetch_bytes` uses the image lane, but it must still parse the shared
    /// error envelope so an image 429 extends that lane instead of surfacing
    /// as a generic reqwest status error.
    #[tokio::test]
    async fn fetch_bytes_429_extends_the_image_gate_and_keeps_retry_after() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-fetch-429");
        Mock::given(method("GET"))
            .and(path("/thumb-429.png"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "12"))
            .mount(&server)
            .await;

        let mut c = logged_in_client("tok-1").await;
        c.image_gate = Arc::new(Gate::new(0));
        let url = format!("{}/thumb-429.png", server.uri());
        match c.fetch_bytes(&url, 1024).await.unwrap_err() {
            Error::RateLimited {
                retry_after: Some(d),
            } => assert_eq!(d.as_secs(), 12),
            other => panic!("wrong error: {other}"),
        }
        assert!(
            c.image_gate.pending_wait() >= Duration::from_secs(11),
            "image 429 must penalize the image gate, got {:?}",
            c.image_gate.pending_wait()
        );
    }

    /// An edit is a flood-checked write just like a reply. Waiting on the
    /// write gate without re-arming it left two consecutive edits eligible at
    /// once.
    #[tokio::test]
    async fn successful_edit_reanchors_the_write_gate() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-edit-gate");
        Mock::given(method("POST"))
            .and(path("/api/posts/7"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let mut c = logged_in_client("tok-1").await;
        c.api_gate = Arc::new(Gate::new(0));
        c.write_gate = Arc::new(Gate::new(0));
        c.edit_post(7, "updated", None).await.unwrap();
        assert!(
            c.write_gate.pending_wait() >= Duration::from_secs(29),
            "a successful edit must re-arm the write gate, got {:?}",
            c.write_gate.pending_wait()
        );
    }

    /// Deletes and solution toggles are user-visible content mutations, not
    /// bookkeeping. They must consume and re-arm the same write lane as an
    /// edit/reply and must honor Retry-After on a 429.
    #[tokio::test]
    async fn delete_and_solution_mutations_reanchor_the_write_gate() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-delete-solution-gate");
        Mock::given(method("DELETE"))
            .and(path("/api/posts/7"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/posts/7/mark-solution"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = logged_in_client("tok-1").await;
        c.api_gate = Arc::new(Gate::new(0));
        c.write_gate = Arc::new(Gate::new(0));
        c.delete_post(7, false).await.unwrap();
        assert!(
            c.write_gate.pending_wait() >= Duration::from_secs(29),
            "a successful delete must re-arm the write gate"
        );

        open_gates(&mut c);
        c.mark_solution(7).await.unwrap();
        assert!(
            c.write_gate.pending_wait() >= Duration::from_secs(29),
            "a successful solution toggle must re-arm the write gate"
        );
    }

    #[tokio::test]
    async fn delete_429_extends_both_mutation_gates() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-delete-429");
        Mock::given(method("DELETE"))
            .and(path("/api/posts/8"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "12"))
            .expect(1)
            .mount(&server)
            .await;

        let mut c = logged_in_client("tok-1").await;
        c.api_gate = Arc::new(Gate::new(0));
        c.write_gate = Arc::new(Gate::new(0));
        assert!(matches!(
            c.delete_post(8, false).await,
            Err(Error::RateLimited { .. })
        ));
        assert!(c.api_gate.pending_wait() >= Duration::from_secs(11));
        assert!(c.write_gate.pending_wait() >= Duration::from_secs(11));
    }

    #[tokio::test]
    async fn search_runs_two_legs_and_returns_results() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-search");
        Mock::given(method("POST"))
            .and(path("/api/search"))
            .and(wiremock::matchers::body_string_contains("keywords=rust"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"success": true, "search": {"search_id": 77}}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/search/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"title": "Rust hits", "view_url": "/x.1/y.2/"}],
                "pagination": {"current_page": 1, "last_page": 1, "total": 1}
            })))
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let out = c.search("rust", 1).await.unwrap();
        assert_eq!(out.results.len(), 1);
        assert_eq!(out.results[0].title, "Rust hits");
    }

    #[tokio::test]
    async fn search_zero_hits_returns_empty_results() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-searchzero");
        Mock::given(method("POST"))
            .and(path("/api/search"))
            .and(wiremock::matchers::body_string_contains("keywords=nomatch"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"message": "No results found."})),
            )
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let out = c.search("nomatch", 1).await.unwrap();
        assert!(out.results.is_empty());
        assert_eq!(out.pagination.total, 0);
    }

    #[tokio::test]
    async fn conversation_create_encodes_recipient_array() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-convcreate");
        Mock::given(method("POST"))
            .and(path("/api/conversations"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "conversation": {"conversation_id": 9, "title": "Hi"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let conv = c.create_conversation(&[5, 6], "Hi", "body").await.unwrap();
        assert_eq!(conv.conversation_id, 9);
    }

    /// Issue #527: logout used to POST the bearer alone, with no
    /// `token_type_hint`. RFC 7009 lets the server default that to
    /// `access_token`, so the 90-day refresh token survived a "Logged out."
    /// and anyone holding a copy of `token.json` kept the session. Both
    /// tokens are now sent, each with its own hint.
    #[tokio::test]
    async fn revoke_sends_a_token_type_hint_for_both_tokens() {
        use wiremock::matchers::body_string_contains;
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-revoke");
        Mock::given(method("POST"))
            .and(path("/api/oauth2/revoke"))
            .and(body_string_contains("token=refresh-1"))
            .and(body_string_contains("token_type_hint=refresh_token"))
            .and(body_string_contains("client_id=test-client"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/oauth2/revoke"))
            .and(body_string_contains("token=tok-1"))
            .and(body_string_contains("token_type_hint=access_token"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let http = crate::http::build().unwrap();
        crate::oauth::revoke(
            &http,
            &server.uri(),
            "refresh-1",
            Some("refresh_token"),
            "test-client",
        )
        .await
        .expect("refresh-token revoke");
        crate::oauth::revoke(
            &http,
            &server.uri(),
            "tok-1",
            Some("access_token"),
            "test-client",
        )
        .await
        .expect("access-token revoke");
    }

    /// Logout needs the refresh token, which `valid_token` never hands out.
    #[tokio::test]
    async fn token_set_exposes_both_tokens_for_logout() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-tokenset");
        let c = logged_in_client("tok-1").await;
        let set = c.token_set().await.expect("a stored token set");
        assert_eq!(set.access_token, "tok-1");
        assert!(
            !set.refresh_token.is_empty(),
            "the refresh token must be reachable"
        );
        c.forget_tokens().await.unwrap();
        assert!(c.token_set().await.is_none());
    }

    #[tokio::test]
    async fn expired_access_token_triggers_refresh() {
        let server = MockServer::start().await;
        let dir = "/tmp/wftui-t-refresh";
        let env = EnvGuard::hold(&server.uri(), dir);
        let dir = env.dir.to_string_lossy().to_string();
        Mock::given(method("POST"))
            .and(path("/api/oauth2/token"))
            .and(wiremock::matchers::body_string_contains(
                "grant_type=refresh_token",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok-2", "refresh_token": "refresh-2",
                "expires_in": 7200, "token_type": "bearer", "scope": "test"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/me"))
            .and(header("Authorization", "Bearer tok-2"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"me": {"user_id": 1, "username": "me"}})),
            )
            .mount(&server)
            .await;

        let c = WfApiClient::new().unwrap();
        c.set_tokens(TokenSet {
            origin: String::new(),
            client_id: String::new(),
            access_token: "expired".into(),
            refresh_token: "refresh-1".into(),
            expires_at: OffsetDateTime::now_utc().unix_timestamp() - 10,
            scope: "test".into(),
        })
        .await
        .unwrap();
        let me = c.me().await.unwrap();
        assert_eq!(me.username, "me");
        // New token set persisted for the next run.
        let stored = token::Store::with_path(std::path::PathBuf::from(dir).join("token.json"))
            .load()
            .unwrap()
            .unwrap();
        assert_eq!(stored.access_token, "tok-2");
        assert_eq!(stored.refresh_token, "refresh-2");
        assert_eq!(
            stored.origin,
            server.uri(),
            "a refreshed grant is stamped with its site"
        );
        assert_eq!(stored.client_id, "test-client");
    }

    /// The refresh grant is presented under the client id the session was
    /// issued to — the configured site's, not a process-global constant.
    #[tokio::test]
    async fn refresh_sends_the_sites_client_id() {
        let server = MockServer::start().await;
        let dir = "/tmp/wftui-t-refresh-cid";
        let env = EnvGuard::hold(&server.uri(), dir);
        let dir = env.dir.to_string_lossy().to_string();
        Mock::given(method("POST"))
            .and(path("/api/oauth2/token"))
            .and(wiremock::matchers::body_string_contains(
                "client_id=site-client-9",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok-2", "refresh_token": "refresh-2",
                "expires_in": 7200, "token_type": "bearer", "scope": "test"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/me"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"me": {"user_id": 1, "username": "me"}})),
            )
            .mount(&server)
            .await;
        let store = token::Store::with_path(std::path::PathBuf::from(&dir).join("token.json"));
        let c = WfApiClient::with_store(store, server.uri(), "site-client-9").unwrap();
        assert_eq!(c.client_id(), "site-client-9");
        c.set_tokens(TokenSet {
            origin: String::new(),
            client_id: String::new(),
            access_token: "expired".into(),
            refresh_token: "refresh-1".into(),
            expires_at: OffsetDateTime::now_utc().unix_timestamp() - 10,
            scope: "test".into(),
        })
        .await
        .unwrap();
        c.me().await.unwrap();
    }

    /// A store holding another site's (or another client's) grant is never
    /// used: it is set aside as `token.json.foreign` and the client starts
    /// signed out. A legacy store with no origin recorded is the built-in
    /// site's and is accepted, then back-filled by the next save.
    #[tokio::test]
    async fn token_from_another_origin_is_quarantined_not_used() {
        let dir = std::env::temp_dir().join(format!("wftui-t-foreign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("token.json");
        let store = token::Store::with_path(path.clone());
        store
            .save(&TokenSet {
                access_token: "a".into(),
                refresh_token: "r".into(),
                expires_at: OffsetDateTime::now_utc().unix_timestamp() + 3600,
                scope: "s".into(),
                origin: "https://other.example".into(),
                client_id: "other-client".into(),
            })
            .unwrap();
        let c = WfApiClient::with_store(
            token::Store::with_path(path.clone()),
            "http://127.0.0.1:1",
            "mine",
        )
        .unwrap();
        assert!(
            !c.has_tokens().await,
            "a foreign grant must not become this client's session"
        );
        assert!(!path.exists(), "the foreign store is moved aside");
        assert!(dir.join("token.json.foreign").exists());

        // Same origin, different client id: also foreign.
        store
            .save(&TokenSet {
                access_token: "a".into(),
                refresh_token: "r".into(),
                expires_at: OffsetDateTime::now_utc().unix_timestamp() + 3600,
                scope: "s".into(),
                origin: "http://127.0.0.1:1".into(),
                client_id: "other-client".into(),
            })
            .unwrap();
        let c = WfApiClient::with_store(
            token::Store::with_path(path.clone()),
            "http://127.0.0.1:1",
            "mine",
        )
        .unwrap();
        assert!(!c.has_tokens().await);

        // Legacy: no origin recorded — accepted, and stamped on the next save.
        std::fs::write(
            &path,
            r#"{"access_token":"a","refresh_token":"r","expires_at":9999999999,"scope":"s"}"#,
        )
        .unwrap();
        let c = WfApiClient::with_store(
            token::Store::with_path(path.clone()),
            "http://127.0.0.1:1",
            "mine",
        )
        .unwrap();
        assert!(
            !c.has_tokens().await,
            "a legacy grant cannot belong to an arbitrary forum"
        );
        std::fs::write(
            &path,
            r#"{"access_token":"a","refresh_token":"r","expires_at":9999999999,"scope":"s"}"#,
        )
        .unwrap();
        let c = WfApiClient::with_store(
            token::Store::with_path(path.clone()),
            config::BASE_URL,
            config::DEFAULT_OAUTH_CLIENT_ID,
        )
        .unwrap();
        assert!(
            c.has_tokens().await,
            "the built-in site retains legacy compatibility"
        );
        c.set_tokens(TokenSet {
            origin: String::new(),
            client_id: String::new(),
            access_token: "b".into(),
            refresh_token: "r2".into(),
            expires_at: 9_999_999_999,
            scope: "s".into(),
        })
        .await
        .unwrap();
        let stored = token::Store::with_path(path.clone())
            .load()
            .unwrap()
            .unwrap();
        assert_eq!(
            (stored.origin.as_str(), stored.client_id.as_str()),
            (config::BASE_URL, config::DEFAULT_OAUTH_CLIENT_ID)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A refresh-token response is allowed to omit `refresh_token` when the
    /// grant is not rotated. The client must retain the old grant rather than
    /// persisting an empty string and forcing a browser login at the next
    /// access-token expiry.
    #[tokio::test]
    async fn refresh_without_a_new_refresh_token_preserves_the_existing_grant() {
        let server = MockServer::start().await;
        let dir = "/tmp/wftui-t-refresh-no-rotation";
        let env = EnvGuard::hold(&server.uri(), dir);
        let dir = env.dir.to_string_lossy().to_string();
        Mock::given(method("POST"))
            .and(path("/api/oauth2/token"))
            .and(wiremock::matchers::body_string_contains(
                "grant_type=refresh_token",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok-2",
                "expires_in": 7200
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/me"))
            .and(header("Authorization", "Bearer tok-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "me": {"user_id": 1, "username": "me"}
            })))
            .expect(1)
            .mount(&server)
            .await;

        let c = WfApiClient::new().unwrap();
        c.set_tokens(TokenSet {
            origin: String::new(),
            client_id: String::new(),
            access_token: "expired".into(),
            refresh_token: "refresh-1".into(),
            expires_at: OffsetDateTime::now_utc().unix_timestamp() - 10,
            scope: "node:read".into(),
        })
        .await
        .unwrap();
        c.me().await.unwrap();

        let stored = token::Store::with_path(std::path::PathBuf::from(dir).join("token.json"))
            .load()
            .unwrap()
            .unwrap();
        assert_eq!(stored.access_token, "tok-2");
        assert_eq!(stored.refresh_token, "refresh-1");
        assert_eq!(stored.scope, "node:read");
    }

    /// A `store.save()` failure after a successful (rotating) refresh must
    /// not strand the now-revoked refresh token in the live session: the
    /// in-memory guard has to hold the new token set even when persisting it
    /// to disk fails, so the very next call reuses the new access token
    /// instead of retrying the refresh endpoint with a token the server has
    /// already revoked (issue #513).
    #[tokio::test]
    async fn refresh_survives_a_store_save_failure_without_losing_the_new_token() {
        let server = MockServer::start().await;
        let dir = "/tmp/wftui-t-refresh-savefail";
        // A prior run's blocker file survives `EnvGuard`'s `remove_dir_all`
        // (that call no-ops on a plain file), so clear it explicitly first.
        let _ = std::fs::remove_file(dir);
        let env = EnvGuard::hold(&server.uri(), dir);
        let dir = env.dir.to_string_lossy().to_string();
        // Exactly one refresh call: if the stranded-old-token bug returns,
        // the second `valid_token()` below retries refresh with the
        // already-consumed `refresh-1` and this expectation fails.
        Mock::given(method("POST"))
            .and(path("/api/oauth2/token"))
            .and(wiremock::matchers::body_string_contains(
                "grant_type=refresh_token",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "tok-2", "refresh_token": "refresh-2",
                "expires_in": 7200, "token_type": "bearer", "scope": "test"
            })))
            .expect(1)
            .mount(&server)
            .await;

        let c = WfApiClient::new().unwrap();
        c.set_tokens(TokenSet {
            origin: String::new(),
            client_id: String::new(),
            access_token: "expired".into(),
            refresh_token: "refresh-1".into(),
            expires_at: OffsetDateTime::now_utc().unix_timestamp() - 10,
            scope: "test".into(),
        })
        .await
        .unwrap();

        // Sabotage the store *after* the initial save succeeded: replace the
        // config dir with a plain file, so the next `save()`'s
        // `create_dir_all` fails deterministically (no reliance on
        // permission bits, which root ignores).
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, b"blocker").unwrap();

        let token = c.valid_token().await.expect("refresh must still succeed");
        assert_eq!(token, "tok-2", "the live session must see the new token");

        // The new token is not expired, so this must NOT hit the refresh
        // endpoint again — if the guard had kept the old (now-revoked)
        // refresh_token, this would retry with it and the mock's `expect(1)`
        // would fail on drop.
        let token2 = c
            .valid_token()
            .await
            .expect("must reuse the in-memory token");
        assert_eq!(token2, "tok-2");

        let _ = std::fs::remove_file(dir);
    }

    /// Issue #568/#573: two clients sharing one `token.json` (a tmux session
    /// on the server plus a local one) invalidate each other's in-memory
    /// grant, because XF rotates the refresh token on every refresh. The
    /// instance that lost the race asks the token endpoint with its
    /// now-revoked refresh token and is told `invalid_grant`. Round 6 had
    /// `valid_token` adopt whatever *different* refresh token it found on
    /// disk right here and hand back its access token — but `TokenSet`
    /// carries no user id, so that set could belong to a different account
    /// entirely, and nothing would tell the app: the header, `as <user>`,
    /// and every "you" assumption would keep showing the old identity while
    /// the call (and any write after it) went out as whoever's token was on
    /// disk. `valid_token` must instead clear the in-memory session and
    /// return `Error::NoToken` — routing through the app-level boundary
    /// (`recheck_stored_session` -> `stored_session_candidate` -> `/me` ->
    /// `Msg::Bootstrap`) that re-verifies identity before anything else runs.
    /// The store itself is left untouched: it may hold a sibling's — or a
    /// different account's — perfectly good session, and only the app-level
    /// recheck may adopt it.
    #[tokio::test]
    async fn a_refresh_rejected_with_a_different_token_set_on_disk_ends_the_session_without_adopting_it()
     {
        let server = MockServer::start().await;
        let dir = "/tmp/wftui-t-sibling-rotation";
        let env = EnvGuard::hold(&server.uri(), dir);
        let dir = env.dir.to_string_lossy().to_string();
        // This process's refresh token is the one that gets rejected.
        Mock::given(method("POST"))
            .and(path("/api/oauth2/token"))
            .and(wiremock::matchers::body_string_contains(
                "refresh_token=refresh-1",
            ))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errors": [{"code": "invalid_grant", "message": "Invalid refresh token"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        // If the old adoption behavior regressed, this call would go out
        // under the foreign identity — assert it never fires.
        Mock::given(method("GET"))
            .and(path("/api/nodes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "nodes": [{"node_id": 4, "title": "Windows News", "node_type_id": "Forum"}]
            })))
            .expect(0)
            .mount(&server)
            .await;

        let c = WfApiClient::new().unwrap();
        c.set_tokens(TokenSet {
            origin: String::new(),
            client_id: String::new(),
            access_token: "expired".into(),
            refresh_token: "refresh-1".into(),
            expires_at: OffsetDateTime::now_utc().unix_timestamp() - 10,
            scope: "test".into(),
        })
        .await
        .unwrap();
        // A different token set sits on disk — a sibling's rotation, or (the
        // threat model this closes) a different account's session left on a
        // shared machine. Either way `valid_token` must not adopt it.
        let store = token::Store::with_path(std::path::PathBuf::from(dir).join("token.json"));
        store
            .save(&TokenSet {
                origin: c.base_url().into(),
                client_id: c.client_id().into(),
                access_token: "access-2".into(),
                refresh_token: "refresh-2".into(),
                expires_at: OffsetDateTime::now_utc().unix_timestamp() + 3600,
                scope: "test".into(),
            })
            .unwrap();

        let err = c.valid_token().await.expect_err("must not adopt silently");
        assert!(
            matches!(err, Error::NoToken),
            "expected NoToken, got {err:?}"
        );
        // No call went out under the foreign identity, and no write can
        // follow: the in-memory session is gone.
        assert!(
            !c.has_tokens().await,
            "the live session must be cleared, not swapped"
        );
        // The store is untouched — the foreign set is still there for the
        // app-level recheck (which verifies identity via `/me`) to adopt.
        assert_eq!(
            store
                .load()
                .unwrap()
                .expect("the store must survive")
                .refresh_token,
            "refresh-2"
        );
    }

    /// Companion to the above at the call-site level: even a write-shaped
    /// call (`nodes()` stands in for any authenticated request) must come
    /// back `NoToken` rather than quietly succeeding as whoever's token set
    /// is on disk — the mock's `expect(0)` on `/api/nodes` is the assertion
    /// that no request ever leaves under the unverified identity.
    #[tokio::test]
    async fn a_call_after_invalid_grant_with_a_foreign_token_on_disk_never_goes_out() {
        let server = MockServer::start().await;
        let dir = "/tmp/wftui-t-sibling-rotation-call-site";
        let env = EnvGuard::hold(&server.uri(), dir);
        let dir = env.dir.to_string_lossy().to_string();
        Mock::given(method("POST"))
            .and(path("/api/oauth2/token"))
            .and(wiremock::matchers::body_string_contains(
                "refresh_token=refresh-1",
            ))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errors": [{"code": "invalid_grant", "message": "Invalid refresh token"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/nodes"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "nodes": [{"node_id": 4, "title": "Windows News", "node_type_id": "Forum"}]
            })))
            .expect(0)
            .mount(&server)
            .await;

        let c = WfApiClient::new().unwrap();
        c.set_tokens(TokenSet {
            origin: String::new(),
            client_id: String::new(),
            access_token: "expired".into(),
            refresh_token: "refresh-1".into(),
            expires_at: OffsetDateTime::now_utc().unix_timestamp() - 10,
            scope: "test".into(),
        })
        .await
        .unwrap();
        let store = token::Store::with_path(std::path::PathBuf::from(dir).join("token.json"));
        store
            .save(&TokenSet {
                origin: c.base_url().into(),
                client_id: c.client_id().into(),
                access_token: "access-2".into(),
                refresh_token: "refresh-2".into(),
                expires_at: OffsetDateTime::now_utc().unix_timestamp() + 3600,
                scope: "test".into(),
            })
            .unwrap();

        let result = c.nodes().await;
        assert!(
            matches!(result, Err(Error::NoToken)),
            "expected NoToken, got {result:?}"
        );
    }

    /// The other half of #568: when the store holds the *same* refresh token
    /// the server just rejected, there is no sibling to recover from and the
    /// session really is over — the error propagates and the store is wiped
    /// so the next start goes straight to sign-in.
    #[tokio::test]
    async fn a_refresh_rejected_with_nothing_newer_on_disk_still_ends_the_session() {
        let server = MockServer::start().await;
        let dir = "/tmp/wftui-t-sibling-none";
        let env = EnvGuard::hold(&server.uri(), dir);
        let dir = env.dir.to_string_lossy().to_string();
        Mock::given(method("POST"))
            .and(path("/api/oauth2/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errors": [{"code": "invalid_grant", "message": "Invalid refresh token"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let c = WfApiClient::new().unwrap();
        c.set_tokens(TokenSet {
            origin: String::new(),
            client_id: String::new(),
            access_token: "expired".into(),
            refresh_token: "refresh-1".into(),
            expires_at: OffsetDateTime::now_utc().unix_timestamp() - 10,
            scope: "test".into(),
        })
        .await
        .unwrap();

        match c.nodes().await.unwrap_err() {
            Error::OAuth { code, .. } => assert_eq!(code, "invalid_grant"),
            other => panic!("expected the OAuth rejection, got {other:?}"),
        }
        assert!(!c.has_tokens().await, "the dead session must be cleared");
        let store = token::Store::with_path(std::path::PathBuf::from(dir).join("token.json"));
        assert!(
            matches!(store.load(), Ok(None)),
            "the store held the rejected token, so it must be erased"
        );
    }

    #[tokio::test]
    async fn find_user_decodes_exact_match_or_none() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-finduser");
        Mock::given(method("GET"))
            .and(path("/api/users/find-name"))
            .and(wiremock::matchers::query_param("username", "alice"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "exact": {"user_id": 42, "username": "alice", "message_count": 10},
                "recommendations": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/users/find-name"))
            .and(wiremock::matchers::query_param("username", "unknown"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "exact": null,
                "recommendations": [{"user_id": 99, "username": "unknown_other"}]
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let found = c.find_user("alice").await.unwrap();
        assert_eq!(found.map(|u| u.user_id), Some(42));

        let not_found = c.find_user("unknown").await.unwrap();
        assert!(not_found.is_none());
    }

    #[tokio::test]
    async fn reply_conversation_succeeds_and_posts_message() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-replyconv");
        Mock::given(method("POST"))
            .and(path("/api/conversation-messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "message": {
                    "message_id": 100,
                    "conversation_id": 5,
                    "message_date": 1700000000,
                    "user_id": 1,
                    "username": "tester",
                    "message": "hello conversation"
                }
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let res = c.reply_conversation(5, "hello conversation").await;
        assert!(res.is_ok());
    }

    #[tokio::test]
    async fn search_advanced_sends_filters() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-searchadv");
        Mock::given(method("POST"))
            .and(path("/api/search"))
            .and(wiremock::matchers::body_string_contains("keywords=windows"))
            .and(wiremock::matchers::body_string_contains(
                "c%5Busers%5D=Alice",
            ))
            .and(wiremock::matchers::body_string_contains(
                "search_type=thread",
            ))
            .and(wiremock::matchers::body_string_contains("order=date"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"success": true, "search": {"search_id": 88}}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/search/88"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"type": "thread", "id": 12, "result": {"title": "Windows Tip", "username": "Alice"}}],
                "pagination": {"current_page": 1, "last_page": 1, "total": 1}
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let res = c
            .search_advanced(&SearchQuery {
                keywords: "windows".into(),
                user: Some("Alice".into()),
                content_type: Some("thread".into()),
                order: Some("date".into()),
                page: 1,
            })
            .await
            .unwrap();
        assert_eq!(res.results.len(), 1);
        assert_eq!(res.results[0].title, "Windows Tip");
        assert_eq!(res.results[0].username, "Alice");
    }

    #[tokio::test]
    async fn search_member_queries_member_endpoint() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-searchmem");
        Mock::given(method("POST"))
            .and(path("/api/search/member"))
            .and(wiremock::matchers::body_string_contains("user_id=42"))
            .and(wiremock::matchers::body_string_contains("content=thread"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"success": true, "search": {"search_id": 99}}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/search/99"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [{"type": "thread", "id": 15, "result": {"title": "Member Thread"}}],
                "pagination": {"current_page": 1, "last_page": 1, "total": 1}
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let res = c.search_member(42, "thread", 1).await.unwrap();
        assert_eq!(res.results.len(), 1);
        assert_eq!(res.results[0].title, "Member Thread");
    }

    #[tokio::test]
    async fn post_with_two_attachments_and_author_avatar_deserializes() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-postattach");
        Mock::given(method("GET"))
            .and(path("/api/threads/500"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "thread": {"thread_id": 500, "title": "Screens"},
                "posts": [{
                    "post_id": 1,
                    "thread_id": 500,
                    "user_id": 10,
                    "username": "op",
                    "message": "[IMG]1[/IMG] [IMG]2[/IMG]",
                    "attach_count": 2,
                    "User": {
                        "user_id": 10,
                        "username": "op",
                        "avatar_urls": {
                            "s": "https://windowsforum.com/data/avatars/s/0/10.jpg",
                            "m": "https://windowsforum.com/data/avatars/m/0/10.jpg",
                            "l": "https://windowsforum.com/data/avatars/l/0/10.jpg",
                            "h": "https://windowsforum.com/data/avatars/h/0/10.jpg",
                            "o": "https://windowsforum.com/data/avatars/o/0/10.jpg"
                        }
                    },
                    "Attachments": [
                        {
                            "attachment_id": 101,
                            "content_type": "post",
                            "content_id": 1,
                            "attach_date": 1700000000,
                            "view_count": 3,
                            "filename": "screenshot.png",
                            "file_size": 204800,
                            "width": 1920,
                            "height": 1080,
                            "is_video": false,
                            "is_audio": false,
                            "thumbnail_url": "https://windowsforum.com/attachments/screenshot-png.101/thumb",
                            "direct_url": "https://windowsforum.com/attachments/screenshot-png.101/"
                        },
                        {
                            "attachment_id": 102,
                            "content_type": "post",
                            "content_id": 1,
                            "attach_date": 1700000001,
                            "view_count": 0,
                            "filename": "log.txt",
                            "file_size": 512,
                            "width": null,
                            "height": null,
                            "is_video": false,
                            "is_audio": false,
                            "direct_url": "https://windowsforum.com/attachments/log-txt.102/"
                        }
                    ]
                }],
                "pagination": {"current_page": 1, "last_page": 1, "total": 1}
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let reply = c.thread(500, 1).await.unwrap();
        let post = &reply.posts[0];

        assert_eq!(post.attachments.len(), 2);
        let img = &post.attachments[0];
        assert_eq!(img.attachment_id, 101);
        assert_eq!(img.filename, "screenshot.png");
        assert_eq!(img.extension(), "png");
        assert!(img.is_image());
        assert_eq!(img.width, Some(1920));
        assert_eq!(img.height, Some(1080));
        assert_eq!(img.file_size, 204800);
        assert!(img.thumbnail_url.as_deref().unwrap().ends_with("/thumb"));
        assert!(img.direct_url.is_some());
        assert!(img.view_url.is_none());

        let file = &post.attachments[1];
        assert_eq!(file.extension(), "txt");
        assert!(!file.is_image());
        assert!(file.thumbnail_url.is_none(), "non-image has no thumbnail");
        assert!(file.width.is_none());

        let author = post.user.as_ref().expect("post carries its author");
        assert_eq!(author.username, "op");
        let avatars = author.avatar_urls.as_ref().expect("avatar_urls present");
        assert!(avatars.s.as_deref().unwrap().contains("/s/"));
        assert!(avatars.m.as_deref().unwrap().contains("/m/"));
        assert!(avatars.l.as_deref().unwrap().contains("/l/"));
        assert!(avatars.h.as_deref().unwrap().contains("/h/"));
        assert!(avatars.o.as_deref().unwrap().contains("/o/"));
    }

    #[tokio::test]
    async fn post_with_no_attachments_defaults_to_empty_vec() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-postnoattach");
        Mock::given(method("GET"))
            .and(path("/api/threads/501"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "thread": {"thread_id": 501, "title": "No pics"},
                // Real XF omits the "Attachments" key entirely when
                // attach_count is 0 (setupApiResultData only calls
                // includeRelation when $this->attach_count is truthy).
                "posts": [{"post_id": 2, "thread_id": 501, "username": "op", "message": "text only"}],
                "pagination": {"current_page": 1, "last_page": 1, "total": 1}
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let reply = c.thread(501, 1).await.unwrap();
        assert!(reply.posts[0].attachments.is_empty());
        assert!(reply.posts[0].user.is_none());
    }

    #[tokio::test]
    async fn user_avatar_urls_parse_all_five_sizes() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-useravatar");
        Mock::given(method("GET"))
            .and(path("/api/users/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "user": {
                    "user_id": 77,
                    "username": "Aria",
                    "avatar_urls": {
                        "s": "https://windowsforum.com/data/avatars/s/0/77.jpg",
                        "m": "https://windowsforum.com/data/avatars/m/0/77.jpg",
                        "l": "https://windowsforum.com/data/avatars/l/0/77.jpg",
                        "h": "https://windowsforum.com/data/avatars/h/0/77.jpg",
                        "o": "https://windowsforum.com/data/avatars/o/0/77.jpg"
                    }
                }
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let user = c.user(77).await.unwrap();
        let avatars = user.avatar_urls.unwrap();
        assert_eq!(
            avatars.s.as_deref(),
            Some("https://windowsforum.com/data/avatars/s/0/77.jpg")
        );
        assert_eq!(
            avatars.o.as_deref(),
            Some("https://windowsforum.com/data/avatars/o/0/77.jpg")
        );
    }

    #[tokio::test]
    async fn fetch_bytes_refuses_non_image_content_type() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-fetchbadtype");
        Mock::given(method("GET"))
            .and(path("/not-an-image"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "text/html; charset=utf-8")
                    .set_body_bytes(b"<html>nope</html>".to_vec()),
            )
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let url = format!("{}/not-an-image", server.uri());
        match c.fetch_bytes(&url, 1_000_000).await.unwrap_err() {
            Error::FetchRejected(msg) => assert!(msg.contains("text/html"), "{msg}"),
            other => panic!("wrong error: {other}"),
        }
    }

    #[tokio::test]
    async fn fetch_bytes_enforces_size_cap() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-fetchtoobig");
        Mock::given(method("GET"))
            .and(path("/big.png"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "image/png")
                    .set_body_bytes(vec![0u8; 2048]),
            )
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let url = format!("{}/big.png", server.uri());
        match c.fetch_bytes(&url, 1024).await.unwrap_err() {
            Error::FetchRejected(msg) => assert!(msg.contains("1024"), "{msg}"),
            other => panic!("wrong error: {other}"),
        }
    }

    #[tokio::test]
    async fn fetch_bytes_returns_image_body_under_cap() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-fetchok");
        Mock::given(method("GET"))
            .and(path("/thumb.png"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "image/png")
                    .set_body_bytes(vec![7u8; 256]),
            )
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let url = format!("{}/thumb.png", server.uri());
        let bytes = c.fetch_bytes(&url, 1024).await.unwrap();
        assert_eq!(bytes.len(), 256);
        assert!(bytes.iter().all(|&b| b == 7));
    }

    /// Issue #526: a chunked body with no `Content-Length` at all must still
    /// be capped without ever buffering the whole thing — the old
    /// `resp.bytes().await` read everything before checking `bytes.len()`.
    /// `Transfer-Encoding: chunked` here is real framing (verified against a
    /// live wiremock server), not a header lied about: reqwest reports
    /// `content_length() == None` for it, exactly the "Content-Length
    /// absent" case the finding describes.
    #[tokio::test]
    async fn fetch_bytes_caps_a_chunked_body_with_no_content_length() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-fetchchunked");
        Mock::given(method("GET"))
            .and(path("/chunked.png"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "image/png")
                    .insert_header("Transfer-Encoding", "chunked")
                    .set_body_bytes(vec![9u8; 4096]),
            )
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let url = format!("{}/chunked.png", server.uri());
        match c.fetch_bytes(&url, 1024).await.unwrap_err() {
            Error::FetchRejected(msg) => assert!(msg.contains("1024"), "{msg}"),
            other => panic!("wrong error: {other}"),
        }
    }

    /// #130: an `[IMG]` is fetched as soon as its post is on screen, so the
    /// URL a post names must not be able to aim this machine at its own
    /// loopback, its LAN or a metadata endpoint. The forum here is
    /// `forum.example`, so the wiremock server on 127.0.0.1 is a *third
    /// party* — and must never see a request, in any spelling.
    #[tokio::test]
    async fn fetch_bytes_refuses_non_public_destinations_named_by_content() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold("https://forum.example", "/tmp/wftui-t-fetch-ssrf");
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(vec![0x89u8, b'P', b'N', b'G'], "image/png"),
            )
            .expect(0)
            .mount(&server)
            .await;
        let port = server.address().port();
        let c = logged_in_client("tok-1").await;
        for url in [
            format!("http://127.0.0.1:{port}/probe.png"),
            format!("http://localhost:{port}/probe.png"),
            format!("http://LOCALHOST.:{port}/probe.png"),
            format!("http://[::1]:{port}/probe.png"),
            format!("http://[::ffff:127.0.0.1]:{port}/probe.png"),
            format!("http://2130706433:{port}/probe.png"),
            format!("http://0x7f.1:{port}/probe.png"),
            "http://169.254.169.254/latest/meta-data/".to_string(),
            "https://192.168.1.1/reboot.png".to_string(),
            "http://10.0.0.1/x.png".to_string(),
            "http://[fd00::1]/x.png".to_string(),
            "http://0.0.0.0/x.png".to_string(),
            "ftp://example.com/x.png".to_string(),
        ] {
            match c.fetch_bytes(&url, 1024).await {
                Err(Error::FetchRejected(msg)) => assert!(msg.contains("refusing"), "{url}: {msg}"),
                other => panic!("{url} must be refused before it is sent, got {other:?}"),
            }
        }
        // `expect(0)` is verified when the server drops: nothing arrived.
    }

    /// #130, the redirect half: a public URL (here the forum's own host,
    /// which is exempt) cannot 302 the fetch onto a non-public address. The
    /// old policy followed any https hop.
    #[tokio::test]
    async fn fetch_bytes_refuses_a_redirect_onto_a_non_public_address() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-fetch-ssrf-hop");
        Mock::given(method("GET"))
            .and(path("/data/hop.png"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", "https://169.254.169.254/latest/meta-data/"),
            )
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let url = format!("{}/data/hop.png", server.uri());
        match c.fetch_bytes(&url, 1024).await {
            Err(Error::FetchRejected(msg)) => assert!(msg.contains("169.254.169.254"), "{msg}"),
            other => panic!("the hop must be refused, got {other:?}"),
        }
    }

    impl WfApiClient {
        /// Swap the content policy and rebuild both content clients on it,
        /// routed through `proxy` if one is given. A test never sets the
        /// process-wide proxy variables, because every other test's
        /// clients would read them too.
        fn with_content_policy(
            mut self,
            policy: crate::http::ContentPolicy,
            proxy: Option<&str>,
        ) -> Self {
            use crate::http::ContentLane;
            let policy = Arc::new(policy);
            let build = |lane| {
                let mut b = crate::http::content_client_builder(
                    &config::user_agent(),
                    policy.clone(),
                    lane,
                );
                if let Some(p) = proxy {
                    b = b.proxy(reqwest::Proxy::all(p).unwrap());
                }
                b.build().unwrap()
            };
            self.image_http = build(ContentLane::Strict);
            self.own_image_http = build(ContentLane::OwnMedia);
            self.content = policy;
            self
        }
    }

    fn png() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_raw(vec![0x89u8, b'P', b'N', b'G'], "image/png")
    }

    /// #146: a forum whose own name resolves to loopback, which is what a
    /// client on the forum's own server sees. Its media still load. Its
    /// other paths, the same name on another port, and a redirect from a
    /// media path to another path are refused before anything reaches the
    /// loopback listener. The old exemption matched the name alone, so all
    /// three were sent to 127.0.0.1.
    #[tokio::test]
    async fn fetch_bytes_keeps_a_loopback_forum_name_to_its_media_paths() {
        let forum = MockServer::start().await;
        let other = MockServer::start().await;
        let _env = EnvGuard::hold(&forum.uri(), "/tmp/wftui-t-fetch-own-media");
        Mock::given(method("GET"))
            .and(path("/data/a.png"))
            .respond_with(png())
            .expect(1)
            .mount(&forum)
            .await;
        Mock::given(method("GET"))
            .and(path("/data/hop.png"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", "/admin.php"))
            .expect(1)
            .mount(&forum)
            .await;
        Mock::given(method("GET"))
            .and(path("/admin.php"))
            .respond_with(png())
            .expect(0)
            .mount(&forum)
            .await;
        Mock::given(method("GET"))
            .respond_with(png())
            .expect(0)
            .mount(&other)
            .await;
        let (port, other_port) = (forum.address().port(), other.address().port());
        let policy = crate::http::ContentPolicy::with_proxy_env(
            &format!("http://forum.example:{port}"),
            |_| None,
        )
        .with_fixed_dns("forum.example", &["127.0.0.1"]);
        let c = logged_in_client("tok-1")
            .await
            .with_content_policy(policy, None);

        let bytes = c
            .fetch_bytes(&format!("http://forum.example:{port}/data/a.png"), 1024)
            .await
            .unwrap();
        assert_eq!(&bytes[..4], b"\x89PNG");
        for (u, why) in [
            (
                format!("http://forum.example:{port}/admin.php"),
                "non-public",
            ),
            (
                format!("http://forum.example:{other_port}/data/a.png"),
                "non-public",
            ),
            (
                format!("http://forum.example:{port}/data/hop.png"),
                "own media",
            ),
        ] {
            match c.fetch_bytes(&u, 1024).await {
                Err(Error::FetchRejected(msg)) => assert!(msg.contains(why), "{u}: {msg}"),
                other => panic!("{u} must be refused, got {other:?}"),
            }
        }
        // `expect(..)` is verified when the servers drop.
    }

    /// #147: behind a proxy named by a hostname that resolves to a private
    /// address, the forum's media and public images load through it. The
    /// old resolver judged the proxy's name instead of the target's and
    /// refused every one. Targets are still judged: a name that resolves
    /// to a private address here is refused before it is sent, and so is
    /// the proxy itself named as a target. A name only the proxy can
    /// resolve is left to the proxy.
    #[tokio::test]
    async fn fetch_bytes_works_through_a_named_private_proxy_and_still_judges_targets() {
        let proxy = MockServer::start().await;
        let _env = EnvGuard::hold(&proxy.uri(), "/tmp/wftui-t-fetch-proxy");
        for ok in ["/data/a.png", "/b.png", "/d.png"] {
            Mock::given(method("GET"))
                .and(path(ok))
                .respond_with(png())
                .expect(1)
                .mount(&proxy)
                .await;
        }
        Mock::given(method("GET"))
            .respond_with(png())
            .expect(0)
            .mount(&proxy)
            .await;
        let proxy_url = format!("http://proxy.corp.example:{}", proxy.address().port());
        let policy = crate::http::ContentPolicy::with_proxy_env("http://forum.example", |name| {
            matches!(name, "HTTPS_PROXY" | "HTTP_PROXY").then(|| proxy_url.clone())
        })
        .with_fixed_dns("proxy.corp.example", &["127.0.0.1"])
        .with_fixed_dns("cdn.example", &["8.8.8.8"])
        .with_fixed_dns("intranet.example", &["10.0.0.5"])
        .with_fixed_dns("proxy-only.example", &[]);
        let c = logged_in_client("tok-1")
            .await
            .with_content_policy(policy, Some(&proxy_url));

        for u in [
            "http://forum.example/data/a.png",
            "http://cdn.example/b.png",
            "http://proxy-only.example/d.png",
        ] {
            let bytes = c
                .fetch_bytes(u, 1024)
                .await
                .unwrap_or_else(|e| panic!("{u} through the proxy: {e:?}"));
            assert_eq!(&bytes[..4], b"\x89PNG", "{u}");
        }
        for u in [
            "http://intranet.example/c.png".to_string(),
            format!("{proxy_url}/e.png"),
        ] {
            match c.fetch_bytes(&u, 1024).await {
                Err(Error::FetchRejected(msg)) => assert!(msg.contains("refusing"), "{u}: {msg}"),
                other => panic!("{u} must be refused, got {other:?}"),
            }
        }
    }

    /// A refresh that has to wait out a rate-limit penalty must not hold the
    /// token lock while it waits. It did: `valid_token` took the lock, saw
    /// the access token expired and slept on `api_gate` (a 429 holds that
    /// lane for up to an hour), so sign-out's `take_tokens` — and the
    /// sign-in that waits for its snapshot — queued behind a background
    /// poller for the whole penalty.
    #[tokio::test(start_paused = true)]
    async fn logout_is_not_blocked_by_a_refresh_waiting_out_a_penalty() {
        let _env = EnvGuard::hold("http://127.0.0.1:9", "/tmp/wftui-t-refresh-lock");
        let c = Arc::new(WfApiClient::new().unwrap());
        c.set_tokens(TokenSet {
            origin: String::new(),
            client_id: String::new(),
            access_token: "expired".into(),
            refresh_token: "refresh-1".into(),
            expires_at: OffsetDateTime::now_utc().unix_timestamp() - 10,
            scope: "test".into(),
        })
        .await
        .unwrap();
        c.api_gate.penalize(Duration::from_secs(600));
        let poller = {
            let c = c.clone();
            tokio::spawn(async move { c.valid_token().await })
        };
        // Let the poller reach its gate wait.
        for _ in 0..4 {
            tokio::task::yield_now().await;
        }
        let taken = tokio::time::timeout(Duration::from_secs(1), c.take_tokens())
            .await
            .expect("sign-out must not wait out a poller's gate penalty")
            .unwrap();
        assert!(taken.is_some(), "the grant was still there to take");
        // When the lane frees, the poller finds the session gone and says so
        // instead of refreshing a grant that was signed out.
        assert!(matches!(poller.await.unwrap(), Err(Error::NoToken)));
    }

    /// The content walk's timeout bounds the requests, not the wait for the
    /// image lane: it starts at the first send. Started before the gate wait,
    /// a lane held by a 429 penalty longer than the timeout made every
    /// queued image time out at once, without a request, and stay a
    /// placeholder until a manual retry.
    #[tokio::test]
    async fn the_content_timeout_starts_at_the_send_not_before_the_gate() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-content-deadline");
        Mock::given(method("GET"))
            .and(path("/data/a.png"))
            .respond_with(png())
            .expect(1)
            .mount(&server)
            .await;
        let mut c = logged_in_client("tok-1").await;
        c.content_timeout = Duration::from_millis(500);
        c.image_gate.penalize(Duration::from_millis(900));
        let bytes = c
            .fetch_bytes(&format!("{}/data/a.png", server.uri()), 1024)
            .await
            .expect("a gate wait longer than the timeout is not a timeout");
        assert_eq!(&bytes[..4], b"\x89PNG");
    }

    /// Behind a proxy, the proxy resolves every target, so the private-name
    /// check is the local preflight lookup — and it ran on the first URL
    /// only. A public image that answered `302` to an https name resolving
    /// to a private address was followed straight through the proxy (a blind
    /// request into the user's network). Every hop is preflighted now; the
    /// refusal comes before anything is sent for the hop.
    #[tokio::test]
    async fn proxied_redirect_to_a_private_name_is_refused() {
        let proxy = MockServer::start().await;
        let _env = EnvGuard::hold(&proxy.uri(), "/tmp/wftui-t-proxy-hop");
        Mock::given(method("GET"))
            .and(path("/x.png"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", "https://intranet.example/secret.png"),
            )
            .expect(1)
            .mount(&proxy)
            .await;
        let proxy_url = format!("http://proxy.corp.example:{}", proxy.address().port());
        let policy = crate::http::ContentPolicy::with_proxy_env("http://forum.example", |name| {
            matches!(name, "HTTPS_PROXY" | "HTTP_PROXY").then(|| proxy_url.clone())
        })
        .with_fixed_dns("proxy.corp.example", &["127.0.0.1"])
        .with_fixed_dns("cdn.example", &["8.8.8.8"])
        .with_fixed_dns("intranet.example", &["10.0.0.5"]);
        let c = logged_in_client("tok-1")
            .await
            .with_content_policy(policy, Some(&proxy_url));
        match c.fetch_bytes("http://cdn.example/x.png", 1024).await {
            Err(Error::FetchRejected(msg)) => {
                assert!(msg.contains("non-public"), "{msg}")
            }
            other => panic!("the hop to a private name must be refused, got {other:?}"),
        }
        let tunnelled = proxy
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .any(|r| r.method.as_str() == "CONNECT");
        assert!(!tunnelled, "nothing may be sent toward the private hop");
    }

    /// The manual redirect walk a proxied fetch uses resolves a relative
    /// `Location` and stops past four hops, as the stock policy did.
    #[tokio::test]
    async fn proxied_redirects_resolve_relative_locations_and_stop_after_four_hops() {
        let proxy = MockServer::start().await;
        let _env = EnvGuard::hold(&proxy.uri(), "/tmp/wftui-t-proxy-chain");
        // A forum reached as `localhost`: its whole origin is own media, and
        // plain http to a loopback name passes the hop scheme gate, so the
        // walk is observable through a plain-http mock proxy.
        let base = "http://localhost:9";
        Mock::given(method("GET"))
            .and(path("/a.png"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/b.png"))
            .mount(&proxy)
            .await;
        Mock::given(method("GET"))
            .and(path("/b.png"))
            .respond_with(png())
            .mount(&proxy)
            .await;
        for i in 1..=5 {
            Mock::given(method("GET"))
                .and(path(format!("/h{i}.png")))
                .respond_with(
                    ResponseTemplate::new(302)
                        .insert_header("location", format!("/h{}.png", i + 1)),
                )
                .mount(&proxy)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/h6.png"))
            .respond_with(png())
            .mount(&proxy)
            .await;
        let proxy_url = format!("http://proxy.corp.example:{}", proxy.address().port());
        let policy = crate::http::ContentPolicy::with_proxy_env(base, |name| {
            matches!(name, "HTTPS_PROXY" | "HTTP_PROXY").then(|| proxy_url.clone())
        })
        .with_fixed_dns("proxy.corp.example", &["127.0.0.1"]);
        let c = logged_in_client("tok-1")
            .await
            .with_content_policy(policy, Some(&proxy_url));

        let bytes = c
            .fetch_bytes(&format!("{base}/a.png"), 1024)
            .await
            .expect("a relative redirect on the forum's own media is followed");
        assert_eq!(&bytes[..4], b"\x89PNG");

        // Five hops (h1 -> ... -> h6) is one too many.
        assert!(
            c.fetch_bytes(&format!("{base}/h1.png"), 1024)
                .await
                .is_err(),
            "past four hops the walk stops"
        );
    }

    #[tokio::test]
    async fn react_post_sends_reaction_id() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-react");
        Mock::given(method("POST"))
            .and(path("/api/posts/101/react"))
            .and(wiremock::matchers::body_string_contains("reaction_id=1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "action": "insert"
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        assert_eq!(c.react_post(101, 1).await.unwrap(), Toggle::Inserted);
    }

    /// Issue #543: `Gate` is FIFO with no priority, so while thumbnails shared
    /// `api_gate` a screenful of them reserved a 250 ms slot each and the next
    /// thing the user asked for started only after all of them. Ten queued
    /// image fetches must now cost the interactive call at most its own slot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn queued_image_fetches_do_not_delay_the_next_interactive_request() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-imggate");
        Mock::given(method("GET"))
            .and(path("/thumb.png"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Type", "image/png")
                    .set_body_bytes(vec![7u8; 64]),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/threads/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "thread": {"thread_id": 1, "title": "T"},
                "posts": [],
                "pagination": {"current_page": 1, "last_page": 1, "total": 0}
            })))
            .mount(&server)
            .await;

        let c = Arc::new(logged_in_client("tok-1").await);
        let url = format!("{}/thumb.png", server.uri());
        // Exactly what `App::draw` does on the first frame of a cold thread.
        let mut loads = Vec::new();
        for _ in 0..10 {
            let c = c.clone();
            let url = url.clone();
            loads.push(tokio::spawn(async move {
                let _ = c.fetch_bytes(&url, 1024).await;
            }));
        }
        // Let all ten reserve their slots before the user navigates.
        tokio::time::sleep(Duration::from_millis(50)).await;

        let started = std::time::Instant::now();
        let thread = c.thread(1, 1).await.expect("thread");
        let waited = started.elapsed();
        assert_eq!(thread.thread.thread_id, 1);
        // One interactive slot (250 ms) plus the mock round trip. On the
        // shared gate this was ten slots ≈ 2.5 s.
        assert!(
            waited < Duration::from_millis(900),
            "the interactive request queued behind decoration: {waited:?}"
        );
        for l in loads {
            let _ = l.await;
        }
    }

    /// #643: a 429 from the attachment-data endpoint must classify as
    /// `RateLimited` (Retry-After reaching the gate), not die as a plain
    /// `Error::Http` from `error_for_status`.
    #[tokio::test]
    async fn attachment_data_429_extends_the_gate_and_keeps_retry_after() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-att-429");
        Mock::given(method("GET"))
            .and(path("/api/attachments/9/data"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "12"))
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        match c
            .attachment_data(9, config::MAX_ATTACHMENT_BYTES)
            .await
            .unwrap_err()
        {
            Error::RateLimited {
                retry_after: Some(d),
            } => assert_eq!(d.as_secs(), 12),
            other => panic!("wrong error: {other:?}"),
        }
        assert!(
            c.api_gate.pending_wait() >= Duration::from_secs(10),
            "Retry-After must reach the gate"
        );
    }

    /// #643: the download is capped at `Content-Length` and again on the
    /// streamed body, like `fetch_bytes` (#526) — never buffered whole.
    #[tokio::test]
    async fn attachment_data_enforces_the_byte_cap() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-att-cap");
        Mock::given(method("GET"))
            .and(path("/api/attachments/9/data"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![3u8; 4096]))
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        match c.attachment_data(9, 1024).await.unwrap_err() {
            Error::FetchRejected(msg) => assert!(msg.contains("1024"), "{msg}"),
            other => panic!("wrong error: {other:?}"),
        }
    }

    /// #644: an upload is a flood-checked write — on success the write gate
    /// is re-anchored (like `post_form`), so the reply this attachment
    /// belongs to cannot fire with the slot wide open after a slow upload.
    #[tokio::test]
    async fn upload_attachment_re_anchors_the_write_gate_on_success() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-upload-gate");
        Mock::given(method("POST"))
            .and(path("/api/attachments/new-key"))
            // The REAL shape: `AttachmentsController::actionPostNewKey`
            // returns `['key' => ...]`. This fixture said `attachment_key`
            // and the decoder believed it, so the upload path would have
            // failed against production while the test passed (#709, and the
            // same lesson as #696).
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "key-1"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/attachments/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "attachment": {"attachment_id": 55, "filename": "shot.png"}
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let before = c.write_gate.pending_wait();
        let (key, attachment) = c
            .upload_attachment(
                "post",
                &[],
                "shot.png".into(),
                vec![1, 2, 3],
                "image/png",
                None,
            )
            .await
            .unwrap();
        // The key is what ties the upload to the post that follows it.
        assert_eq!(key, "key-1");
        assert_eq!(attachment.attachment_id, 55);
        let after = c.write_gate.pending_wait();
        assert!(
            after >= before + Duration::from_secs(29),
            "success must anchor a 30s write cool-down, went {before:?} -> {after:?}"
        );
    }

    /// Issue #90: a 200 without the `{"attachment": ...}` envelope must
    /// fail loudly, not decode to a blank attachment (id 0) that the
    /// composer inserts as `[ATTACH]0[/ATTACH]`.
    #[tokio::test]
    async fn upload_without_the_attachment_envelope_is_an_error() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-upload-envelope");
        Mock::given(method("POST"))
            .and(path("/api/attachments/new-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": "key-1"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/attachments/"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        let result = c
            .upload_attachment(
                "post",
                &[],
                "shot.png".into(),
                vec![1, 2, 3],
                "image/png",
                None,
            )
            .await;
        assert!(
            result.is_err(),
            "a shapeless success must not yield an attachment: {result:?}"
        );
    }

    #[tokio::test]
    async fn react_and_vote_report_the_servers_delete_action_as_a_removal() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-react-del");
        // Sending the reaction/type that is already set is XF's *undo*; the
        // body is the only thing that says so (issue #538).
        Mock::given(method("POST"))
            .and(path("/api/posts/101/react"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "action": "delete"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/posts/101/vote"))
            .and(wiremock::matchers::body_string_contains("type=up"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true,
                "action": "delete"
            })))
            .mount(&server)
            .await;
        // A body with no `action` at all still reads as an insert.
        Mock::given(method("POST"))
            .and(path("/api/posts/102/vote"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "success": true
            })))
            .mount(&server)
            .await;

        let c = logged_in_client("tok-1").await;
        assert_eq!(c.react_post(101, 1).await.unwrap(), Toggle::Removed);
        assert_eq!(c.vote_post(101, "up").await.unwrap(), Toggle::Removed);
        assert_eq!(c.vote_post(102, "up").await.unwrap(), Toggle::Inserted);
    }
    #[tokio::test]
    async fn concurrent_reads_remain_spaced_after_slow_refresh() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-spaced-refresh");
        Mock::given(method("POST")).and(path("/api/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(800))
                .set_body_json(serde_json::json!({"access_token":"fresh","refresh_token":"next","expires_in":3600})))
            .expect(1).mount(&server).await;
        let arrivals = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = arrivals.clone();
        Mock::given(method("GET"))
            .and(path("/api/resources"))
            .respond_with(move |_: &wiremock::Request| {
                observed.lock().unwrap().push(std::time::Instant::now());
                ResponseTemplate::new(200).set_body_raw(
                    include_str!("testdata/resources_page.json"),
                    "application/json",
                )
            })
            .expect(4)
            .mount(&server)
            .await;
        let client = logged_in_client("expired").await;
        client.tokens.lock().await.as_mut().unwrap().expires_at = 0;
        let results = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                client.resources_list(1),
                client.resources_list(1),
                client.resources_list(1),
                client.resources_list(1)
            )
        })
        .await
        .expect("concurrent dispatches must make progress");
        results.0.unwrap();
        results.1.unwrap();
        results.2.unwrap();
        results.3.unwrap();
        let arrivals = arrivals.lock().unwrap();
        assert_eq!(arrivals.len(), 4);
        assert!(
            arrivals
                .windows(2)
                .all(|pair| pair[1] - pair[0] >= Duration::from_millis(220)),
            "requests bunched after refresh"
        );
    }

    #[tokio::test]
    async fn refresh_rate_limit_preserves_retry_after_and_delays_waiting_refreshes() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-refresh-retry");
        Mock::given(method("POST"))
            .and(path("/api/oauth2/token"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "5")
                    .set_body_json(serde_json::json!({"error":"temporarily_unavailable"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = logged_in_client("expired").await;
        client.tokens.lock().await.as_mut().unwrap().expires_at = 0;
        assert!(
            matches!(client.valid_token().await, Err(Error::RateLimited { retry_after: Some(delay) }) if delay == Duration::from_secs(5))
        );
        assert!(client.api_gate.pending_wait() >= Duration::from_secs(4));
        assert!(
            tokio::time::timeout(Duration::from_millis(350), client.valid_token())
                .await
                .is_err()
        );
        assert!(
            client.has_tokens().await,
            "a rate limit must keep the session"
        );
    }

    #[tokio::test]
    async fn expiry_during_a_write_cooldown_refreshes_without_consuming_an_extra_slot() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-expiring-write-token");
        Mock::given(method("POST")).and(path("/api/oauth2/token"))
            .respond_with(ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"access_token":"fresh","refresh_token":"next","expires_in":3600})))
            .expect(1).mount(&server).await;
        let client = logged_in_client("old").await;
        client.write_gate.penalize(Duration::from_millis(150));
        let expire_while_waiting = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            client.tokens.lock().await.as_mut().unwrap().expires_at = 0;
        };
        let gates = [&*client.api_gate, &*client.write_gate];
        let (result, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(2), client.dispatch_token(&gates)),
            expire_while_waiting,
        );
        assert_eq!(
            result
                .expect("an unsent request must not add another 30-second cooldown")
                .unwrap(),
            "fresh"
        );
        assert!(client.write_gate.pending_wait() >= Duration::from_secs(29));
    }

    /// A token-endpoint reply carrying `access`/`refresh`.
    fn rotated(access: &str, refresh: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": access, "refresh_token": refresh,
            "expires_in": 7200, "token_type": "bearer", "scope": "test"
        }))
    }

    /// A token endpoint that behaves like XenForo's: `refresh-N` is good for
    /// one refresh, which hands out `tok-N+1`/`refresh-N+1` after `delay`.
    /// A spent or unknown refresh token is an `invalid_grant`.
    async fn mount_rotating_token_endpoint(server: &MockServer, delay: Duration) {
        let live = std::sync::atomic::AtomicU32::new(1);
        Mock::given(method("POST"))
            .and(path("/api/oauth2/token"))
            .respond_with(move |req: &wiremock::Request| {
                let body = String::from_utf8_lossy(&req.body).into_owned();
                let n = live.load(Ordering::SeqCst);
                if body.contains(&format!("refresh_token=refresh-{n}&"))
                    || body.ends_with(&format!("refresh_token=refresh-{n}"))
                {
                    live.store(n + 1, Ordering::SeqCst);
                    rotated(&format!("tok-{}", n + 1), &format!("refresh-{}", n + 1))
                        .set_delay(delay)
                } else {
                    ResponseTemplate::new(400)
                        .set_body_json(serde_json::json!({"error": "invalid_grant"}))
                }
            })
            .mount(server)
            .await;
    }

    /// A signed-in client whose access token has expired. The caller holds
    /// `EnvGuard`.
    async fn expired_client() -> WfApiClient {
        let c = logged_in_client("tok-1").await;
        let mut t = c.token_set().await.unwrap();
        t.expires_at = 1;
        c.set_tokens(t).await.unwrap();
        c.api_gate.wait().await;
        c
    }

    /// Age the live access token without touching the store.
    async fn expire_in_memory(c: &WfApiClient) {
        c.tokens.lock().await.as_mut().unwrap().expires_at = 1;
    }

    /// #167: XenForo rotates the refresh token on every refresh, so the
    /// reply to a refresh is the only copy of the session. The refresh used
    /// to run inside the call that needed it: closing that call's screen (or
    /// quitting) in the wrong moment dropped the reply, and the next call
    /// was told `invalid_grant` and signed the user out.
    #[tokio::test]
    async fn a_cancelled_call_does_not_lose_the_refresh_it_started() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-refresh-abort");
        mount_rotating_token_endpoint(&server, Duration::from_millis(300)).await;
        let c = Arc::new(expired_client().await);
        let caller = tokio::spawn({
            let c = c.clone();
            async move { c.valid_token().await }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while server.received_requests().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the refresh was sent");
        caller.abort();

        assert_eq!(c.valid_token().await.expect("still signed in"), "tok-2");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert_eq!(c.store.load().unwrap().unwrap().refresh_token, "refresh-2");
    }

    /// #168: a save that failed once must not stop every later one. The
    /// store then holds an older grant than the previous one in memory.
    #[tokio::test]
    async fn a_failed_token_save_does_not_stop_the_next_one() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-refresh-savegap");
        mount_rotating_token_endpoint(&server, Duration::ZERO).await;
        let c = expired_client().await;
        // A directory in the lock file's place makes this one save fail.
        let lock = c.store_path().with_file_name("token.json.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        assert_eq!(c.valid_token().await.unwrap(), "tok-2");
        std::fs::remove_dir(&lock).unwrap();
        assert_eq!(
            c.store.load().unwrap().unwrap().refresh_token,
            "refresh-1",
            "the fixture's save really failed"
        );

        expire_in_memory(&c).await;
        assert_eq!(c.valid_token().await.unwrap(), "tok-3");
        assert_eq!(c.store.load().unwrap().unwrap().refresh_token, "refresh-3");
    }

    /// #168, the sign-out half: after a failed save the store holds a grant
    /// this client wrote, so sign-out still removes it.
    #[tokio::test]
    async fn sign_out_after_a_failed_token_save_clears_the_store() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-signout-savegap");
        mount_rotating_token_endpoint(&server, Duration::ZERO).await;
        let c = expired_client().await;
        let lock = c.store_path().with_file_name("token.json.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        assert_eq!(c.valid_token().await.unwrap(), "tok-2");
        std::fs::remove_dir(&lock).unwrap();

        let taken = c.take_tokens().await.unwrap().unwrap();
        assert_eq!(
            taken.refresh_token, "refresh-2",
            "the live grant is revoked"
        );
        assert!(
            c.store.load().unwrap().is_none(),
            "no old grant left behind"
        );
    }

    /// #168: an unparseable store holds no other instance's session. It is
    /// set aside and the refreshed grant is written.
    #[tokio::test]
    async fn a_refresh_replaces_an_unparseable_store() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-refresh-corrupt");
        mount_rotating_token_endpoint(&server, Duration::ZERO).await;
        let c = expired_client().await;
        std::fs::write(c.store_path(), b"{ not json").unwrap();
        assert_eq!(c.valid_token().await.unwrap(), "tok-2");
        assert_eq!(c.store.load().unwrap().unwrap().refresh_token, "refresh-2");
        assert!(c.store_path().with_file_name("token.json.corrupt").exists());
    }

    /// The other side of #168: a grant another instance wrote is not ours to
    /// replace.
    #[tokio::test]
    async fn a_refresh_leaves_a_siblings_newer_grant_on_disk() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-refresh-sibling");
        mount_rotating_token_endpoint(&server, Duration::ZERO).await;
        let c = expired_client().await;
        let mut sibling = c.token_set().await.unwrap();
        sibling.refresh_token = "sibling".into();
        c.store.save(&sibling).unwrap();
        assert_eq!(c.valid_token().await.unwrap(), "tok-2");
        assert_eq!(c.store.load().unwrap().unwrap().refresh_token, "sibling");
    }

    /// #169: the allowance request goes through the same relay. Its 429
    /// holds the AI lane and nothing else.
    #[tokio::test]
    async fn an_ai_usage_rate_limit_leaves_the_forum_lane_free() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-aiusage429");
        Mock::given(method("GET"))
            .and(path("/api/wf-tui-ai"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "60"))
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        let err = c.ai_usage().await.expect_err("429");
        assert!(matches!(err, Error::RateLimited { .. }), "{err:?}");
        assert!(c.ai_gate.pending_wait() >= Duration::from_secs(58));
        assert!(c.api_gate.pending_wait() < Duration::from_secs(5));
    }

    /// #170: a host outside the forum that answers 429 is left alone for as
    /// long as it asked. Every other image, the forum's own above all, still
    /// loads: they share one lane, and the 429 used to hold all of it.
    #[tokio::test]
    async fn an_outside_hosts_429_holds_only_that_host() {
        let proxy = MockServer::start().await;
        let _env = EnvGuard::hold(&proxy.uri(), "/tmp/wftui-t-fetch-host429");
        Mock::given(method("GET"))
            .and(path("/busy.png"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "600"))
            .expect(1)
            .mount(&proxy)
            .await;
        for ok in ["/data/a.png", "/b.png"] {
            Mock::given(method("GET"))
                .and(path(ok))
                .respond_with(png())
                .expect(1)
                .mount(&proxy)
                .await;
        }
        let proxy_url = format!("http://proxy.corp.example:{}", proxy.address().port());
        let policy = crate::http::ContentPolicy::with_proxy_env("http://forum.example", |name| {
            matches!(name, "HTTPS_PROXY" | "HTTP_PROXY").then(|| proxy_url.clone())
        })
        .with_fixed_dns("proxy.corp.example", &["127.0.0.1"])
        .with_fixed_dns("busy.example", &["8.8.8.8"])
        .with_fixed_dns("cdn.example", &["8.8.4.4"]);
        let c = logged_in_client("tok-1")
            .await
            .with_content_policy(policy, Some(&proxy_url));

        let first = c.fetch_bytes("http://busy.example/busy.png", 1024).await;
        assert!(matches!(first, Err(Error::RateLimited { .. })), "{first:?}");
        assert!(
            c.image_gate.pending_wait() < Duration::from_secs(5),
            "the shared lane is not held: {:?}",
            c.image_gate.pending_wait()
        );
        // Refused here, without a second request (`expect(1)` above).
        match c.fetch_bytes("http://busy.example/other.png", 1024).await {
            Err(Error::RateLimited {
                retry_after: Some(d),
            }) => assert!(d > Duration::from_secs(590), "{d:?}"),
            other => panic!("the host is cooling down, got {other:?}"),
        }
        for u in [
            "http://forum.example/data/a.png",
            "http://cdn.example/b.png",
        ] {
            c.fetch_bytes(u, 1024)
                .await
                .unwrap_or_else(|e| panic!("{u} still loads: {e:?}"));
        }
    }

    /// #171: once the server has answered a write with a 2xx, the write
    /// happened, whatever became of the body. Reporting it as failed made
    /// the reader send it again.
    #[tokio::test]
    async fn a_write_whose_reply_body_was_cut_off_still_counts_as_sent() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-cutoff");
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                &br#"{"success":true,"post":{"post_id":9,"#[..],
                "application/json",
            ))
            .mount(&server)
            .await;
        let mut c = logged_in_client("tok-1").await;
        open_gates(&mut c);
        c.reply(7, "text", None).await.expect("the reply was sent");
        assert!(
            c.write_gate.pending_wait() > Duration::from_secs(20),
            "the cool-down follows every write that went through"
        );
        open_gates(&mut c);
        let thread = c.create_thread(12, "t", "m", None).await.expect("sent");
        assert_eq!((thread.thread_id, thread.node_id), (0, 12));
        open_gates(&mut c);
        c.reply_conversation(3, "text").await.expect("sent");
        open_gates(&mut c);
        let conv = c.create_conversation(&[5], "t", "m").await.expect("sent");
        assert_eq!(conv.conversation_id, 0);
    }

    /// The limits of #171: a page that is not the API's (a login wall, a
    /// maintenance page) and a reply that names errors are failures.
    #[tokio::test]
    async fn a_2xx_that_is_not_a_write_reply_is_still_a_failure() {
        for (body, mime) in [
            ("<html>maintenance</html>", "text/html"),
            (
                r#"{"errors":[{"code":"nope","message":"No.","params":[]}]}"#,
                "application/json",
            ),
        ] {
            let server = MockServer::start().await;
            let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-not-a-write");
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(body, mime))
                .mount(&server)
                .await;
            let mut c = logged_in_client("tok-1").await;
            open_gates(&mut c);
            assert!(c.reply(7, "text", None).await.is_err(), "{mime}");
            open_gates(&mut c);
            assert!(c.reply_conversation(3, "text").await.is_err(), "{mime}");
        }
    }

    /// #172: only creating a search is the expensive call. Reading its
    /// stored result waited for the 3 s search lane the first leg had just
    /// used, so every search took 3 s longer than the server needed.
    #[tokio::test]
    async fn reading_a_searchs_result_does_not_wait_for_the_search_lane() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-search-fast");
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"search": {"search_id": 77}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/search/77"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        for member in [false, true] {
            let c = logged_in_client("tok-1").await;
            let start = std::time::Instant::now();
            if member {
                c.search_member(5, "all", 1).await.unwrap();
            } else {
                c.search("rust", 1).await.unwrap();
            }
            let took = start.elapsed();
            assert!(took < Duration::from_millis(2000), "{took:?}");
            assert!(
                c.search_gate.pending_wait() > Duration::from_millis(500),
                "creating the search still spaces the next one"
            );
        }
    }

    /// A 429 on the result page still holds the search lane: it is search
    /// traffic to the server either way.
    #[tokio::test]
    async fn a_429_on_a_searchs_result_page_holds_both_lanes() {
        let server = MockServer::start().await;
        let _env = EnvGuard::hold(&server.uri(), "/tmp/wftui-t-search-429");
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"search": {"search_id": 77}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "30"))
            .mount(&server)
            .await;
        let c = logged_in_client("tok-1").await;
        c.search("rust", 1).await.unwrap_err();
        assert!(c.search_gate.pending_wait() > Duration::from_secs(28));
        assert!(c.api_gate.pending_wait() > Duration::from_secs(28));
    }

    /// #173: a store that cannot be locked is an I/O problem to report, not
    /// a corrupt file. It used to start the client signed out, silently.
    #[tokio::test]
    async fn a_store_that_cannot_be_locked_is_reported_not_treated_as_corrupt() {
        let _env = EnvGuard::hold("http://127.0.0.1:9", "/tmp/wftui-t-lockdir");
        let c = logged_in_client("tok-1").await;
        let store = c.store_path().to_path_buf();
        let lock = store.with_file_name("token.json.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        match WfApiClient::new().err() {
            Some(Error::Io(e)) => assert!(e.to_string().contains("token.json.lock"), "{e}"),
            other => panic!("expected an I/O error, got {other:?}"),
        }
        assert!(store.exists(), "the session itself is untouched");
    }
}
