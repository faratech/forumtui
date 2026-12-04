//! OAuth 2.0 login against windowsforum.com's authorization server
//! (authorization_code + refresh_token, PKCE S256 — mandatory for public
//! clients, and the reason no client secret is embedded here).
//!
//! Flow: bind a loopback listener → open the authorize URL in the user's
//! browser → capture the redirect → exchange the code. Over SSH the redirect
//! page fails to load in the browser, so `code_from_pasted` accepts the URL
//! the user copies from the address bar instead.

use std::time::Duration;

use base64ct::{Base64UrlUnpadded, Encoding};
use rand::TryRng;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::config;
use crate::error::{Error, Result};
use crate::token::TokenSet;

pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

/// RFC 7636: verifier is 43-128 chars of the unreserved set; we emit 86
/// (64 random bytes, base64url).
pub fn generate_pkce() -> Pkce {
    let mut bytes = [0u8; 64];
    fill_from_os(&mut bytes);
    let verifier = Base64UrlUnpadded::encode_string(&bytes);
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = Base64UrlUnpadded::encode_string(&digest);
    Pkce {
        verifier,
        challenge,
    }
}

pub fn generate_state() -> String {
    let mut bytes = [0u8; 16];
    fill_from_os(&mut bytes);
    Base64UrlUnpadded::encode_string(&bytes)
}

/// Fill `dst` straight from the OS entropy source.
///
/// rand 0.10 replaced the infallible `rngs::OsRng` with `rngs::SysRng`, which
/// only implements the fallible `TryRng`. Panicking on failure is exactly what
/// rand 0.8's `OsRng::fill_bytes` did, and it is the right behaviour here:
/// these bytes are the PKCE verifier and the OAuth state parameter, so a
/// degraded fallback would be a security bug, not a graceful degradation.
pub(crate) fn fill_from_os(dst: &mut [u8]) {
    rand::rngs::SysRng
        .try_fill_bytes(dst)
        .expect("the OS entropy source must be available to start a login");
}

/// Build the authorize URL the browser is pointed at. `base` is the site
/// origin — passed in like every other call here, never read from the
/// process environment, so the URL can never name a different site than
/// the client that will exchange the code.
pub fn authorize_url(
    base: &str,
    pkce: &Pkce,
    state: &str,
    redirect_uri: &str,
    client_id: &str,
    scopes: &[String],
) -> String {
    let scopes = scopes.join(" ");
    format!(
        "{base}{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&code_challenge={}&code_challenge_method=S256",
        config::OAUTH_AUTHORIZE_PATH,
        urlencode(client_id),
        urlencode(redirect_uri),
        urlencode(&scopes),
        urlencode(state),
        urlencode(&pkce.challenge),
    )
}

/// The redirect URI paste mode advertises: no port, no listener. XenForo
/// matches loopback-IP redirect URIs ignoring the port, so this is also
/// what an admin registers once for every mode.
pub const PASTE_REDIRECT_URI: &str = "http://127.0.0.1/callback";

/// Bind the loopback listener for the redirect: `config::LOOPBACK_PORT`
/// first (an exact `:9420` registration still works), else any free port
/// (RFC 8252 — XenForo ignores the port for loopback IPs). Returns the
/// listener and the exact `redirect_uri` the authorize request must carry.
pub async fn bind_loopback() -> Result<(TcpListener, String)> {
    let listener = match TcpListener::bind(("127.0.0.1", config::LOOPBACK_PORT)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| Error::Handshake(format!("cannot listen on 127.0.0.1: {e}")))?,
    };
    let port = listener
        .local_addr()
        .map_err(|e| Error::Handshake(format!("listener address: {e}")))?
        .port();
    Ok((listener, format!("http://127.0.0.1:{port}/callback")))
}

/// A relay call answered "no such route": the site has no TuiLink add-on.
/// XenForo returns its JSON envelope with HTTP 404 for an unknown API
/// route, which `register_link` surfaces as a structured OAuth/API error;
/// a transport failure or a 5xx is NOT this — the add-on may well be there.
pub fn is_route_missing(e: &Error) -> bool {
    matches!(
        e,
        Error::OAuth { status: 404, .. } | Error::Api { status: 404, .. }
    )
}

/// Wait for the browser redirect on an already-bound listener and return the
/// authorization code. Rejects state mismatches (cross-request confusion) and
/// provider-reported errors.
pub async fn wait_for_redirect(
    listener: TcpListener,
    expected_state: &str,
    timeout: Duration,
) -> Result<String> {
    /// How long one accepted connection may take to send its request head
    /// before it is dropped as a stalled peer (#36).
    const PER_READ_TIMEOUT: Duration = Duration::from_secs(10);
    wait_for_redirect_with(listener, expected_state, timeout, PER_READ_TIMEOUT).await
}

/// The body of `wait_for_redirect`, with the per-read bound as a parameter
/// so tests can run the stall scenario at real-time speed.
async fn wait_for_redirect_with(
    listener: TcpListener,
    expected_state: &str,
    timeout: Duration,
    per_read_timeout: Duration,
) -> Result<String> {
    let fut = async {
        // A favicon request or browser preconnect that resets mid-read (a
        // local port probe, a RST race) must not kill the whole handshake:
        // loop on per-connection failures and only give up after a run of
        // consecutive ones, which means the listener itself is broken.
        let mut consecutive_failures = 0u32;
        const MAX_CONSECUTIVE_FAILURES: u32 = 25;
        loop {
            let (mut stream, _) = match listener.accept().await {
                Ok(pair) => {
                    consecutive_failures = 0;
                    pair
                }
                Err(e) => {
                    consecutive_failures += 1;
                    if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                        return Err(Error::Handshake(format!("listener: {e}")));
                    }
                    continue;
                }
            };
            // A peer that connects and never sends (a local port probe, a
            // browser preconnect opened but never written) must not sit in
            // this one sequential read until the flow-level timeout kills
            // the whole login: bound the read and treat expiry as one more
            // dropped peer (#36).
            let raw = match tokio::time::timeout(per_read_timeout, read_request_head(&mut stream))
                .await
            {
                Ok(Ok(raw)) => {
                    consecutive_failures = 0;
                    raw
                }
                Ok(Err(e)) => {
                    consecutive_failures += 1;
                    if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                        return Err(e);
                    }
                    continue;
                }
                Err(_) => {
                    consecutive_failures += 1;
                    if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                        return Err(Error::Handshake(
                            "a connection stalled the redirect listener".into(),
                        ));
                    }
                    continue;
                }
            };
            // Browser favicon/noise requests get a quiet 404 and another wait.
            let path = raw.split_whitespace().nth(1).unwrap_or("");
            if !path.starts_with("/callback") {
                respond(
                    &mut stream,
                    404,
                    "<html><body>Not the callback.</body></html>",
                )
                .await;
                continue;
            }
            let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
            let params = parse_query(query);
            let state_ok = params.get("state").map(|s| s == expected_state) == Some(true);
            if let Some(err) = params.get("error") {
                // An error ends the login only when it carries this flow's
                // state, exactly like a code does (#110). XF's deny redirect
                // always sends it (`OAuth2Controller::actionDeny`); a bare
                // `?error=access_denied` from any local process or a stale
                // tab is noise, and must not kill the approval still in
                // flight in the real browser — the same rule as the
                // mismatched-state arm below (#775).
                if !state_ok {
                    respond(
                        &mut stream,
                        400,
                        "<html><body>State mismatch; return to the terminal and retry.</body></html>",
                    )
                    .await;
                    continue;
                }
                let desc = params.get("error_description").cloned().unwrap_or_default();
                respond(
                    &mut stream,
                    400,
                    "<html><body>Authorization failed; return to the terminal.</body></html>",
                )
                .await;
                return Err(Error::Handshake(format!(
                    "authorization denied: {err} {desc}"
                )));
            }
            let code = params.get("code").cloned().filter(|c| !c.is_empty());
            match (state_ok, code) {
                (true, Some(code)) => {
                    respond(
                        &mut stream,
                        200,
                        "<html><body><h2>Login complete.</h2>Return to the terminal.</body></html>",
                    )
                    .await;
                    return Ok(code);
                }
                (false, _) => {
                    // Audit #775: a single mismatched state probe (local
                    // noise, another tab) must not abort the whole login —
                    // keep listening; the real callback still succeeds.
                    respond(
                        &mut stream,
                        400,
                        "<html><body>State mismatch; return to the terminal and retry.</body></html>",
                    )
                    .await;
                    continue;
                }
                (true, None) => {
                    respond(
                        &mut stream,
                        400,
                        "<html><body>Missing code; return to the terminal and retry.</body></html>",
                    )
                    .await;
                    return Err(Error::Handshake("redirect carried no code".into()));
                }
            }
        }
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| Error::Handshake("timed out waiting for browser authorization".into()))?
}

/// Fallback for headless/SSH sessions: the user pastes the failed redirect
/// URL (or just `code=X&state=Y`, or the bare code) from their local
/// browser's address bar. A bare code carries no state to check — the
/// person typing it is the one who just approved the request, and the
/// PKCE verifier still binds the code to this process.
pub fn code_from_pasted(input: &str, expected_state: &str) -> Result<String> {
    let raw = input.trim();
    let query = if let Some(pos) = raw.find('?') {
        &raw[pos + 1..]
    } else {
        raw
    };
    if !query.is_empty()
        && !query.contains('=')
        && query
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Ok(query.to_string());
    }
    let params = parse_query(query);
    if let Some(err) = params.get("error") {
        return Err(Error::Handshake(format!(
            "authorization denied: {err} {}",
            params.get("error_description").cloned().unwrap_or_default()
        )));
    }
    let state_ok = params.get("state").map(|s| s == expected_state) == Some(true);
    if !state_ok {
        return Err(Error::Handshake("pasted state mismatch".into()));
    }
    params
        .get("code")
        .cloned()
        .filter(|c| !c.is_empty())
        .ok_or_else(|| Error::Handshake("pasted value carries no code".into()))
}

/// `base` is the site origin (`https://windowsforum.com`, or a mock server in
/// tests). Every network call in this module takes it explicitly instead of
/// reading `config::base_url()` per call, so a caller — notably a test — can
/// prove which host it is about to talk to (issue #565).
pub async fn exchange_code(
    client: &reqwest::Client,
    base: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
    client_id: &str,
) -> Result<TokenSet> {
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier),
    ];
    token_request(client, base, &form).await
}

pub async fn refresh(
    client: &reqwest::Client,
    base: &str,
    refresh_token: &str,
    client_id: &str,
) -> Result<TokenSet> {
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ];
    token_request(client, base, &form).await
}

/// Revoke one token at the OAuth server.
///
/// `hint` is RFC 7009's `token_type_hint`. It matters: the endpoint defaults
/// to `access_token`, so a logout that sent only the bearer left the 90-day
/// refresh token alive — anyone with a copy of `token.json` could keep using
/// the session (issue #527). Callers revoke the refresh token *and* the
/// access token, and must not swallow the result: with the public PKCE
/// client this call is expected to fail today (stock XF's revoke endpoint
/// requires the `client_secret` a public client by definition does not
/// hold), and that gap has to be visible rather than silent. Closing it for
/// real needs a relay in the `WindowsForum/TuiLink` add-on, which is
/// server-side work and out of this client's scope.
pub async fn revoke(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    hint: Option<&str>,
    client_id: &str,
) -> Result<()> {
    let mut form: Vec<(&str, &str)> = vec![("token", token), ("client_id", client_id)];
    if let Some(hint) = hint {
        form.push(("token_type_hint", hint));
    }
    let url = format!("{base}{}", config::OAUTH_REVOKE_PATH);
    client
        .post(url)
        .form(&form)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}

// ---- TuiLink relay: short URL + code polling (no copy-paste) ----

#[derive(Debug, Clone)]
pub struct LoginLink {
    pub id: String,
    pub url: String,
}

pub async fn register_link(
    client: &reqwest::Client,
    base: &str,
    state: &str,
    challenge: &str,
) -> Result<LoginLink> {
    let url = format!("{base}/api/wf-tuilink/register");
    let resp = client
        .post(url)
        .json(&serde_json::json!({"state": state, "challenge": challenge}))
        .send()
        .await?;
    let status = resp.status().as_u16();
    // A non-2xx body is read under the error cap (#46/#145), like every
    // other: a WAF or proxy page that streams without end must not hold the
    // sign-in for the whole request timeout.
    let body = if (200..300).contains(&status) {
        resp.bytes().await?.to_vec()
    } else {
        crate::http::read_error_body(resp).await
    };
    #[derive(Deserialize)]
    struct Reg {
        id: String,
        url: String,
    }
    #[derive(Deserialize)]
    struct ErrBody {
        #[serde(default)]
        errors: Vec<ErrItem>,
    }
    #[derive(Deserialize)]
    struct ErrItem {
        #[serde(default)]
        message: String,
    }
    if !(200..300).contains(&status) {
        if let Ok(e) = serde_json::from_slice::<ErrBody>(&body) {
            let msg = e
                .errors
                .into_iter()
                .next()
                .map(|i| i.message)
                .unwrap_or_else(|| "register failed".into());
            return Err(Error::OAuth {
                code: "register_failed".into(),
                message: msg,
                status,
            });
        }
        return Err(Error::OAuth {
            code: "http_error".into(),
            message: String::from_utf8_lossy(&body).to_string(),
            status,
        });
    }
    let reg: Reg = serde_json::from_slice(&body)?;
    if !link_is_valid(&reg.id, &reg.url, base) {
        return Err(Error::OAuth {
            code: "invalid_login_link".into(),
            message: "the site returned a login link that is not its own /tui-start/ page".into(),
            status,
        });
    }
    Ok(LoginLink {
        id: reg.id,
        url: reg.url,
    })
}

/// A relay login link is opened in the system browser with no keypress, so it
/// must be the site's own `/tui-start/<id>` page: same scheme, host and port as
/// `base`, and the id the server's poll route accepts. Anything else (a
/// `file:` path, a protocol handler, another host) is refused rather than
/// handed to the opener, which ShellExecutes on Windows.
pub fn link_is_valid(id: &str, url: &str, base: &str) -> bool {
    let id_ok = (6..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    let (Ok(link), Ok(site)) = (reqwest::Url::parse(url), reqwest::Url::parse(base)) else {
        return false;
    };
    let path = link.path();
    id_ok
        && matches!(link.scheme(), "https" | "http")
        && link.scheme() == site.scheme()
        && link.host_str().is_some()
        && link.host_str() == site.host_str()
        && link.port_or_known_default() == site.port_or_known_default()
        && link.username().is_empty()
        && link.password().is_none()
        && link.query().is_none()
        && link.fragment().is_none()
        && (path.strip_prefix(site.path().trim_end_matches('/'))
            == Some(&format!("/tui-start/{id}"))
            || path.strip_prefix(site.path().trim_end_matches('/'))
                == Some(&format!("/tui-start/{id}/")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollStatus {
    Waiting,
    Authorized(String),
    Expired,
    /// The person declined the authorization request.
    Denied,
}

pub async fn poll_link(client: &reqwest::Client, base: &str, id: &str) -> Result<PollStatus> {
    let url = format!("{base}/api/wf-tuilink/poll");
    let resp = client
        .post(url)
        .json(&serde_json::json!({"id": id}))
        .send()
        .await?;
    // Classified like every `WfApiClient` call (#112): a 429 keeps its
    // `Retry-After` (`Error::RateLimited`) so the poll loop can hold off
    // for as long as the server asked, and an XF envelope keeps its code.
    // `error_for_status` reduced both to a bare `Error::Http`, and the loop
    // went on polling every 2 s straight through the limit.
    if !resp.status().is_success() {
        return Err(crate::api::error_from_response(resp).await);
    }
    let body = resp.bytes().await?;
    #[derive(Deserialize)]
    struct Poll {
        status: String,
        #[serde(default)]
        code: String,
    }
    let poll: Poll = serde_json::from_slice(&body)?;
    match poll.status.as_str() {
        // An "authorized" verdict with an empty code (the field is
        // `#[serde(default)]`) must not reach `exchange_code` — the other
        // code paths (`wait_for_redirect`, `code_from_pasted`) filter empty
        // codes, and here the right move is to keep waiting: the next poll
        // may carry it.
        "authorized" if !poll.code.is_empty() => Ok(PollStatus::Authorized(poll.code)),
        "expired" => Ok(PollStatus::Expired),
        // The generalised relay reports a refused approval; the original
        // one never did (it stayed `waiting` until the link expired).
        "denied" => Ok(PollStatus::Denied),
        _ => Ok(PollStatus::Waiting),
    }
}

/// How long the relay poll loop waits before its next poll, after `outcome`
/// (#112). Two seconds while things are healthy; a 429's `Retry-After` when
/// the server named one (never less than the normal spacing); otherwise a
/// failure doubles the previous wait up to 30 s, so a relay that is down
/// or rate-limiting without saying for how long is not hammered.
pub fn next_poll_delay(previous: Duration, outcome: &Result<PollStatus>) -> Duration {
    const NORMAL: Duration = Duration::from_secs(2);
    const MAX_BACKOFF: Duration = Duration::from_secs(30);
    match outcome {
        Ok(_) => NORMAL,
        Err(Error::RateLimited {
            retry_after: Some(wait),
        }) => (*wait).max(NORMAL),
        Err(_) => previous.saturating_mul(2).clamp(NORMAL, MAX_BACKOFF),
    }
}

async fn token_request(
    client: &reqwest::Client,
    base: &str,
    form: &[(&str, &str)],
) -> Result<TokenSet> {
    let url = format!("{base}{}", config::OAUTH_TOKEN_PATH);
    let resp = client.post(url).form(form).send().await?;
    let status = resp.status().as_u16();
    if status == 429 {
        return Err(crate::api::error_from_response(resp).await);
    }
    // Under the error cap when it is an error (#46/#145): a refresh runs
    // under the token lock, so an endless error page held every caller.
    let body = if (200..300).contains(&status) {
        resp.bytes().await?.to_vec()
    } else {
        crate::http::read_error_body(resp).await
    };
    #[derive(Deserialize)]
    struct TokenResp {
        access_token: String,
        #[serde(default)]
        refresh_token: String,
        #[serde(default)]
        expires_in: i64,
        #[serde(default)]
        scope: String,
    }
    #[derive(Deserialize)]
    struct OAuthErr {
        error: String,
        #[serde(default)]
        error_description: String,
    }
    if !(200..300).contains(&status) {
        if let Ok(e) = serde_json::from_slice::<OAuthErr>(&body) {
            return Err(Error::OAuth {
                code: e.error,
                message: e.error_description,
                status,
            });
        }
        // XenForo's API answers a rejected refresh with its own envelope,
        // not RFC 6749's `{"error": "..."}` — `{"errors":[{"code":
        // "invalid_grant","message":"…"}]}` (see
        // XF\Api\Controller\OAuth2Controller and `api::error_from_response`'s
        // identical parse for every other XF endpoint). Without this, every
        // XF-shaped rejection — including a stale/rotated refresh token,
        // the exact case that ends a session — fell through to the
        // `http_error` fallback below with the whole raw JSON body as the
        // message, and `TaskError::ends_session()` treats `http_error` as
        // non-session-ending, so the client never reached the Login screen.
        if let Some(first) = serde_json::from_slice::<crate::models::ApiErrorBody>(&body)
            .ok()
            .and_then(|b| b.errors.into_iter().next())
            .filter(|i| !i.code.is_empty())
        {
            return Err(Error::OAuth {
                code: first.code,
                message: first.message,
                status,
            });
        }
        return Err(Error::OAuth {
            code: "http_error".into(),
            message: String::from_utf8_lossy(&body).to_string(),
            status,
        });
    }
    let parsed: TokenResp = serde_json::from_slice(&body)?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    // `expires_in` is untrusted input (#642, the #554 class): a hostile or
    // corrupt value must neither overflow `now + expires_in` (panic in
    // debug, wrap in release) nor make a nonsense-negative expiry. 90 days
    // is already the client's ceiling for any access token.
    const MAX_EXPIRES_IN_SECS: i64 = 90 * 24 * 3600;
    // Floor 61, not 0: `access_expired` counts a token expired 60 s early,
    // so anything ≤ 60 — including a body that omits `expires_in`, whose
    // default is 0 — would be born permanently expired and spin
    // `dispatch_token`'s refresh loop forever (#47). A server granting
    // sub-minute access tokens is broken; treating the grant as a minute
    // long is the honest recovery.
    const MIN_EXPIRES_IN_SECS: i64 = 61;
    let expires_in = parsed
        .expires_in
        .clamp(MIN_EXPIRES_IN_SECS, MAX_EXPIRES_IN_SECS);
    Ok(TokenSet {
        origin: String::new(),
        client_id: String::new(),
        access_token: parsed.access_token,
        refresh_token: parsed.refresh_token,
        expires_at: now.saturating_add(expires_in),
        scope: parsed.scope,
    })
}

async fn read_request_head(stream: &mut tokio::net::TcpStream) -> Result<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16 * 1024 {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).to_string())
}

async fn respond(stream: &mut tokio::net::TcpStream, status: u16, html: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Not Found",
    };
    let body = format!("<html><head><title>wftui</title></head><body>{html}</body></html>");
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn parse_query(query: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.entry(percent_decode(k))
            .or_insert_with(|| percent_decode(v));
    }
    map
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Build the (program, argv) pair used to open `url` in the user's default
/// browser. The URL always travels as a single argv element — never through
/// a shell — so `&`, `%`, `|`, `^`, `<`, `>` inside it reach the child intact
/// instead of being parsed. On Windows this is `rundll32.exe
/// url.dll,FileProtocolHandler <url>` (no `cmd /C start`, which handed the
/// whole string to cmd.exe for parsing and let it split/execute on `&`).
///
/// Deliberately not `#[cfg(target_os = ...)]`-gated so it compiles (and is
/// unit-testable) on every host, not just the one it will run on.
fn browser_command(url: &str) -> (&'static str, Vec<String>) {
    if cfg!(target_os = "windows") {
        (
            "rundll32.exe",
            vec!["url.dll,FileProtocolHandler".to_string(), url.to_string()],
        )
    } else if cfg!(target_os = "macos") {
        ("open", vec![url.to_string()])
    } else {
        ("xdg-open", vec![url.to_string()])
    }
}

/// Open the authorize URL in the user's browser. Fire-and-forget: we do not
/// wait for the browser process.
pub fn open_browser(url: &str) -> Result<()> {
    let (program, args) = browser_command(url);
    let mut cmd = std::process::Command::new(program);
    cmd.args(&args);
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // CRITICAL: xdg-open chains into browser-probe scripts that READ
        // stdin. Inheriting the terminal's stdin makes them eat the user's
        // keystrokes and split escape sequences (mouse events arrive
        // headless). Detach stdin fully.
        .stdin(std::process::Stdio::null());
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| Error::Handshake(format!("cannot open browser ({e}); paste the URL manually")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_login_link_must_be_the_sites_own_tui_start_page() {
        let base = "https://windowsforum.com";
        assert!(link_is_valid(
            "abc123",
            "https://windowsforum.com/tui-start/abc123",
            base
        ));
        assert!(link_is_valid(
            "k7Qx2p-_",
            "https://windowsforum.com/tui-start/k7Qx2p-_/",
            base
        ));
        assert!(link_is_valid(
            "abc123",
            "https://example.com/forum/tui-start/abc123",
            "https://example.com/forum"
        ));
        for url in [
            "file:///C:/Windows/System32/calc.exe",
            "search-ms:query=x",
            r"\\host\share\x.exe",
            "https://evil.example/tui-start/abc123",
            "http://windowsforum.com/tui-start/abc123",
            "https://windowsforum.com:8443/tui-start/abc123",
            "https://user@windowsforum.com/tui-start/abc123",
            "https://windowsforum.com/tui-start/abc123?next=https://evil.example",
            "https://windowsforum.com/tui-start/other1",
            "https://windowsforum.com/login/",
        ] {
            assert!(!link_is_valid("abc123", url, base), "{url} must be refused");
        }
        assert!(
            !link_is_valid("abc", "https://windowsforum.com/tui-start/abc", base),
            "id too short"
        );
        assert!(
            !link_is_valid("abc12$", "https://windowsforum.com/tui-start/abc12$", base),
            "id charset"
        );
    }

    #[test]
    fn pkce_pair_matches_and_verifier_is_legal() {
        let pkce = generate_pkce();
        assert!((43..=128).contains(&pkce.verifier.len()));
        assert!(
            pkce.verifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        );
        let expected = Base64UrlUnpadded::encode_string(&Sha256::digest(pkce.verifier.as_bytes()));
        assert_eq!(pkce.challenge, expected);
    }

    #[test]
    fn browser_command_passes_special_chars_through_argv_intact() {
        // A URL containing `&` and `%` must reach the child process as one
        // untouched argv element on every platform — never handed to a shell
        // (cmd.exe, /bin/sh, ...) that could parse `&`/`|`/`^` inside it.
        let url = "https://example.com/?a=1&calc.exe%20oops";
        let (program, args) = browser_command(url);
        assert!(!program.is_empty());
        assert_eq!(args.len(), if cfg!(target_os = "windows") { 2 } else { 1 });
        assert_eq!(
            args.last().map(String::as_str),
            Some(url),
            "URL must survive as a single argv element, unmodified"
        );
        // Windows path specifically: rundll32 via url.dll, never cmd.exe/start.
        if cfg!(target_os = "windows") {
            assert_eq!(program, "rundll32.exe");
            assert_eq!(args[0], "url.dll,FileProtocolHandler");
        }
    }

    #[test]
    fn authorize_url_carries_pkce_and_scopes() {
        let pkce = Pkce {
            verifier: "v".repeat(64),
            challenge: "chal".into(),
        };
        let scopes = crate::site::SiteConfig::windowsforum().effective_scopes();
        let url = authorize_url(
            "https://forum.example",
            &pkce,
            "state123",
            "http://127.0.0.1:9420/callback",
            "cid",
            &scopes,
        );
        assert!(
            url.starts_with("https://forum.example/oauth2/authorize?"),
            "{url}"
        );
        assert!(url.contains("response_type=code"));
        assert!(url.contains("client_id=cid"));
        assert!(url.contains("code_challenge=chal"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("scope="));
        assert!(url.contains("node%3Aread")); // colon encoded
    }

    #[test]
    fn pasted_url_yields_code_and_rejects_bad_state() {
        let url = "http://localhost:9420/callback?code=abc123&state=st1";
        assert_eq!(code_from_pasted(url, "st1").unwrap(), "abc123");
        assert!(code_from_pasted(url, "other").is_err());
        // Bare query fragment works too.
        assert_eq!(
            code_from_pasted("code=xyz&state=st1", "st1").unwrap(),
            "xyz"
        );
        // Denial surfaces as an error, not a code.
        let denied = "http://127.0.0.1:9420/callback?error=access_denied&state=st1";
        assert!(code_from_pasted(denied, "st1").is_err());
    }

    /// Paste mode on a phone: the person copies just the code. There is no
    /// state to check, so it is taken as-is; anything with `=` in it is a
    /// query and goes through the state check as before.
    #[test]
    fn pasted_bare_code_is_accepted() {
        assert_eq!(
            code_from_pasted("  abc-DEF_123.x  ", "st1").unwrap(),
            "abc-DEF_123.x"
        );
        assert!(code_from_pasted("", "st1").is_err());
        assert!(code_from_pasted("has space", "st1").is_err());
        assert!(
            code_from_pasted("code=abc&state=wrong", "st1").is_err(),
            "a query still checks state"
        );
    }

    #[tokio::test]
    async fn bind_loopback_falls_back_to_an_ephemeral_port() {
        let (a, uri_a) = bind_loopback().await.unwrap();
        let port_a = a.local_addr().unwrap().port();
        assert_eq!(uri_a, format!("http://127.0.0.1:{port_a}/callback"));
        // With the first port held, a second bind must still succeed elsewhere.
        let (b, uri_b) = bind_loopback().await.unwrap();
        let port_b = b.local_addr().unwrap().port();
        assert_ne!(port_a, port_b);
        assert_eq!(uri_b, format!("http://127.0.0.1:{port_b}/callback"));
        assert!(is_route_missing(&Error::OAuth {
            code: "x".into(),
            message: "".into(),
            status: 404
        }));
        assert!(!is_route_missing(&Error::OAuth {
            code: "x".into(),
            message: "".into(),
            status: 500
        }));
        assert!(!is_route_missing(&Error::NoToken));
    }

    #[test]
    fn percent_decode_handles_hex_and_passthrough() {
        assert_eq!(percent_decode("node%3Aread"), "node:read");
        assert_eq!(percent_decode("a%2Fb"), "a/b");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("bad%zz"), "bad%zz");
    }

    #[tokio::test]
    async fn loopback_listener_captures_code() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiter = tokio::spawn(wait_for_redirect(listener, "st9", Duration::from_secs(10)));
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        use tokio::io::AsyncWriteExt;
        stream
            .write_all(b"GET /callback?code=thecode&state=st9 HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let code = waiter.await.unwrap().unwrap();
        assert_eq!(code, "thecode");
    }

    /// A peer that connects and never sends (a port probe, an idle browser
    /// preconnect) must not sit in the listener's one sequential read until
    /// the flow-level timeout kills the whole login: the read is bounded,
    /// the stalled peer is dropped, and the real redirect still completes
    /// (#36). Real time, with the per-read bound shortened to keep the
    /// test quick.
    #[tokio::test]
    async fn a_silent_connection_cannot_stall_the_redirect_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiter = tokio::spawn(wait_for_redirect_with(
            listener,
            "st9",
            Duration::from_secs(30),
            Duration::from_millis(150),
        ));

        // The staller: connects, never writes. Give the listener time to
        // accept it and park in its bounded read before the real redirect
        // arrives — taking the head of the queue is the scenario.
        let _stall = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        use tokio::io::AsyncWriteExt;
        stream
            .write_all(b"GET /callback?code=thecode&state=st9 HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        // Far longer than the shortened per-read bound: only the stalled
        // read's deadline should ever matter.
        let code = tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("the flow must finish despite the silent peer")
            .unwrap()
            .unwrap();
        assert_eq!(code, "thecode");
    }

    #[tokio::test]
    async fn loopback_listener_tolerates_state_mismatch() {
        // Audit #775: one mismatched probe (local noise, another tab) must
        // not abort the login — the listener stays up and the REAL callback
        // on the next connection still completes the handshake.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiter = tokio::spawn(wait_for_redirect(listener, "good", Duration::from_secs(10)));
        let mut noise = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        use tokio::io::AsyncWriteExt;
        noise
            .write_all(b"GET /callback?code=x&state=evil HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut buf = vec![0u8; 512];
        let _ = noise.read(&mut buf).await; // drain the 400 response
        drop(noise);
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stream
            .write_all(b"GET /callback?code=real&state=good HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let code = waiter.await.unwrap().unwrap();
        assert_eq!(code, "real");
    }

    /// #110: an error redirect is held to the same state check as a code.
    /// A stray `?error=access_denied` (no state, or another flow's) used to
    /// end the whole login while the real approval was still in flight;
    /// only the error carrying THIS flow's state ends it.
    #[tokio::test]
    async fn loopback_error_without_this_flows_state_is_ignored() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiter = tokio::spawn(wait_for_redirect(listener, "good", Duration::from_secs(10)));
        use tokio::io::AsyncWriteExt;
        for noise_request in [
            &b"GET /callback?error=access_denied HTTP/1.1\r\n\r\n"[..],
            &b"GET /callback?error=access_denied&state=evil HTTP/1.1\r\n\r\n"[..],
        ] {
            let mut noise = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            noise.write_all(noise_request).await.unwrap();
            let mut buf = vec![0u8; 512];
            let _ = noise.read(&mut buf).await;
        }
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stream
            .write_all(b"GET /callback?code=real&state=good HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(waiter.await.unwrap().unwrap(), "real");

        // The real denial — this flow's state — still ends it.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let waiter = tokio::spawn(wait_for_redirect(listener, "good", Duration::from_secs(10)));
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stream
            .write_all(b"GET /callback?error=access_denied&state=good HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        match waiter.await.unwrap() {
            Err(Error::Handshake(msg)) => assert!(msg.contains("access_denied"), "{msg}"),
            other => panic!("this flow's denial must end it, got {other:?}"),
        }
    }

    // These token-endpoint tests take the mock server's origin as an
    // argument (issue #565), so they neither read nor write the
    // process-global `WFTUI_BASE_URL` and need no `ENV_LOCK`.

    /// A stale/rotated refresh token is rejected by XenForo's own API
    /// envelope (`{"errors":[{"code":"invalid_grant",...}]}`), not RFC
    /// 6749's `{"error": "..."}`. Before this fix that shape fell through to
    /// the `http_error` fallback with the whole JSON body as the message —
    /// and `TaskError::ends_session()` treats `code == "http_error"` as
    /// never session-ending, so a genuinely dead refresh token never sent
    /// the user back to the Login screen (the bug this test pins).
    #[tokio::test]
    async fn token_request_parses_the_xf_api_error_envelope() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(config::OAUTH_TOKEN_PATH))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "errors": [{
                    "code": "invalid_grant",
                    "message": "The provided authorization code or refresh token is invalid, expired, revoked, does not match the redirection URI used in the authorization request, or was issued to another client."
                }]
            })))
            .mount(&server)
            .await;

        let client = crate::http::build().unwrap();
        let err = refresh(&client, &server.uri(), "stale-refresh-token", "cid")
            .await
            .unwrap_err();
        match err {
            Error::OAuth {
                code,
                message,
                status,
            } => {
                assert_eq!(code, "invalid_grant");
                assert!(message.contains("invalid"), "{message}");
                assert_eq!(status, 400);
            }
            other => panic!("expected Error::OAuth, got {other:?}"),
        }
    }

    /// The RFC 6749 shape (a real OAuth server, or a future non-XF one) must
    /// keep working — the XF-envelope parse is tried only after this one
    /// fails to match.
    #[tokio::test]
    async fn token_request_still_parses_the_rfc_error_shape() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(config::OAUTH_TOKEN_PATH))
            .respond_with(
                wiremock::ResponseTemplate::new(400).set_body_json(serde_json::json!({
                    "error": "invalid_grant",
                    "error_description": "Token expired"
                })),
            )
            .mount(&server)
            .await;

        let client = crate::http::build().unwrap();
        let err = refresh(&client, &server.uri(), "stale-refresh-token", "cid")
            .await
            .unwrap_err();
        match err {
            Error::OAuth {
                code,
                message,
                status,
            } => {
                assert_eq!(code, "invalid_grant");
                assert_eq!(message, "Token expired");
                assert_eq!(status, 400);
            }
            other => panic!("expected Error::OAuth, got {other:?}"),
        }
    }

    /// A non-JSON rejection (Cloudflare 5xx/WAF HTML page) must still fall
    /// back to the synthetic `"http_error"` code — that is the signal
    /// `TaskError::ends_session()` uses to keep a merely-transient failure
    /// from being mistaken for a dead grant.
    /// `expires_in` is untrusted input (#642): a hostile i64::MAX must be
    /// clamped to the client's 90-day ceiling instead of overflowing
    /// `now + expires_in`, and the result must be a sane future instant.
    #[tokio::test]
    async fn token_request_clamps_a_hostile_expires_in() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(config::OAUTH_TOKEN_PATH))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "at",
                    "refresh_token": "rt",
                    "expires_in": 9_223_372_036_854_775_807i64,
                    "scope": "node:read"
                })),
            )
            .mount(&server)
            .await;

        let client = crate::http::build().unwrap();
        let tokens = refresh(&client, &server.uri(), "rt", "cid").await.unwrap();
        let now = OffsetDateTime::now_utc().unix_timestamp();
        assert!(
            tokens.expires_at > now,
            "a clamped expiry is still in the future"
        );
        assert!(
            tokens.expires_at <= now + 90 * 24 * 3600 + 5,
            "the clamp caps the expiry at 90 days: {}",
            tokens.expires_at
        );
    }

    /// The floor side of the clamp (#47): `expires_in` at or below the 60 s
    /// expiry skew — including a body that omits it, whose default is 0 —
    /// used to mint a token that was born expired, spinning
    /// `dispatch_token`'s refresh loop forever.
    #[tokio::test]
    async fn token_request_never_issues_a_token_born_expired() {
        for body in [
            serde_json::json!({ "access_token": "at", "refresh_token": "rt" }),
            serde_json::json!({ "access_token": "at", "refresh_token": "rt", "expires_in": 0 }),
            serde_json::json!({ "access_token": "at", "refresh_token": "rt", "expires_in": 30 }),
            serde_json::json!({ "access_token": "at", "refresh_token": "rt", "expires_in": -5 }),
        ] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path(config::OAUTH_TOKEN_PATH))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body.clone()))
                .mount(&server)
                .await;
            let client = crate::http::build().unwrap();
            let tokens = refresh(&client, &server.uri(), "rt", "cid").await.unwrap();
            assert!(
                !tokens.access_expired(OffsetDateTime::now_utc()),
                "expires_in {body} must not mint an already-expired token"
            );
        }
    }

    /// An "authorized" poll verdict with no code (the field defaults to
    /// empty) must keep the flow waiting, not hand an empty code to
    /// `exchange_code` (#645) — the other code paths filter empties too.
    #[tokio::test]
    async fn poll_link_keeps_waiting_when_authorized_carries_no_code() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/api/wf-tuilink/poll"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "status": "authorized" })),
            )
            .mount(&server)
            .await;

        let client = crate::http::build().unwrap();
        let status = poll_link(&client, &server.uri(), "abc123").await.unwrap();
        assert_eq!(status, PollStatus::Waiting);
    }

    /// #112: a refused poll keeps what the server said — a 429's
    /// Retry-After and an XF envelope's code — instead of collapsing into a
    /// bare `Error::Http`, and the loop's next wait follows it.
    #[tokio::test]
    async fn poll_link_keeps_retry_after_and_the_xf_envelope() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/api/wf-tuilink/poll"))
            .and(wiremock::matchers::body_string_contains("limited"))
            .respond_with(wiremock::ResponseTemplate::new(429).insert_header("Retry-After", "20"))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/api/wf-tuilink/poll"))
            .and(wiremock::matchers::body_string_contains("broken"))
            .respond_with(
                wiremock::ResponseTemplate::new(503).set_body_json(serde_json::json!({
                    "errors": [{"code": "wf_tuilink_busy", "message": "busy", "params": []}]
                })),
            )
            .mount(&server)
            .await;
        let client = crate::http::build().unwrap();
        let limited = poll_link(&client, &server.uri(), "limited").await;
        assert!(
            matches!(limited, Err(Error::RateLimited { retry_after: Some(d) }) if d == Duration::from_secs(20)),
            "{limited:?}"
        );
        assert_eq!(
            next_poll_delay(Duration::from_secs(2), &limited),
            Duration::from_secs(20)
        );
        let broken = poll_link(&client, &server.uri(), "broken").await;
        assert!(
            matches!(&broken, Err(Error::Api { code, status: 503, .. }) if code == "wf_tuilink_busy"),
            "{broken:?}"
        );
    }

    #[test]
    fn next_poll_delay_backs_off_and_recovers() {
        let two = Duration::from_secs(2);
        let err = || Err(Error::Throttled);
        assert_eq!(next_poll_delay(two, &Ok(PollStatus::Waiting)), two);
        assert_eq!(next_poll_delay(two, &err()), Duration::from_secs(4));
        assert_eq!(
            next_poll_delay(Duration::from_secs(16), &err()),
            Duration::from_secs(30),
            "capped"
        );
        assert_eq!(
            next_poll_delay(Duration::from_secs(30), &err()),
            Duration::from_secs(30)
        );
        let soon = Err(Error::RateLimited {
            retry_after: Some(Duration::from_secs(1)),
        });
        assert_eq!(
            next_poll_delay(two, &soon),
            two,
            "never faster than the normal spacing"
        );
        assert_eq!(
            next_poll_delay(Duration::from_secs(30), &Ok(PollStatus::Waiting)),
            two,
            "recovers at once"
        );
    }

    /// A server that answers `status` with a chunked body that never ends.
    async fn endless_error_server(status: u16) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut head = Vec::new();
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let reply = format!(
                        "HTTP/1.1 {status} Error\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\n\r\n"
                    );
                    if sock.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                    let chunk = vec![b'x'; 16 * 1024];
                    loop {
                        let frame = format!("{:x}\r\n", chunk.len());
                        if sock.write_all(frame.as_bytes()).await.is_err()
                            || sock.write_all(&chunk).await.is_err()
                            || sock.write_all(b"\r\n").await.is_err()
                        {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                });
            }
        });
        format!("http://{addr}")
    }

    /// The OAuth endpoints' error bodies are read under the 64 KiB error
    /// cap like every other non-2xx body (#46/#145). `token_request` and
    /// `register_link` read them with `resp.bytes()`, so a WAF or proxy page
    /// that streamed without end held the refresh (under the token lock) or
    /// the sign-in for the whole request timeout, buffering all of it.
    #[tokio::test]
    async fn oauth_error_bodies_are_read_under_the_cap() {
        const QUICK: Duration = Duration::from_secs(10);
        let client = crate::http::build().unwrap();

        let base = endless_error_server(502).await;
        match tokio::time::timeout(QUICK, refresh(&client, &base, "r", "cid")).await {
            Ok(Err(Error::OAuth {
                code,
                status,
                message,
            })) => {
                assert_eq!((code.as_str(), status), ("http_error", 502));
                assert!(message.len() <= crate::http::MAX_ERROR_BODY);
            }
            Ok(other) => panic!("expected an http_error, got {other:?}"),
            Err(_) => panic!("the token endpoint's error body was read to the end"),
        }

        let base = endless_error_server(503).await;
        match tokio::time::timeout(QUICK, register_link(&client, &base, "s", "c")).await {
            Ok(Err(Error::OAuth { status, .. })) => assert_eq!(status, 503),
            Ok(other) => panic!("expected an OAuth error, got {other:?}"),
            Err(_) => panic!("the register endpoint's error body was read to the end"),
        }
    }

    #[tokio::test]
    async fn token_request_falls_back_to_http_error_for_non_json_bodies() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(config::OAUTH_TOKEN_PATH))
            .respond_with(
                wiremock::ResponseTemplate::new(502)
                    .set_body_string("<html>bad gateway</html>")
                    .insert_header("content-type", "text/html"),
            )
            .mount(&server)
            .await;

        let client = crate::http::build().unwrap();
        let err = refresh(&client, &server.uri(), "whatever", "cid")
            .await
            .unwrap_err();
        match err {
            Error::OAuth { code, status, .. } => {
                assert_eq!(code, "http_error");
                assert_eq!(status, 502);
            }
            other => panic!("expected Error::OAuth, got {other:?}"),
        }
    }
}
