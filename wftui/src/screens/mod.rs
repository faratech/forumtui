//! Screen states and the Action outbox.
//!
//! Screens own their local state and return `Action`s from key handling; the
//! app executes them (spawning tasks, pushing screens). Screens never hold an
//! `App` reference — that keeps borrows trivial and screens testable.

mod ask;
pub(crate) mod browse;
mod library;
mod misc;
pub mod setup;
mod social;

/// Quick-node ids and the resolver that turns one into an `Action` (a category
/// opens its first forum, a link-forum opens its URL). The go-to palette and
/// the `g` which-key both navigate through these.
pub(crate) use browse::{QUICK_DIGITS, open_node_action};

use ratatui::Frame;
use ratatui::layout::Rect;

use std::sync::Arc;

use common::models::*;
use common::site::{LoginMode, SiteConfig};

use crate::chrome::{self, Hints};
use crate::glyph::Glyphs;
use crate::hit::HitMap;
use crate::theme::Theme;

// ---------- state structs ----------

/// Paint the selection gutter onto a window of pre-wrapped lines (#25).
///
/// The gutter glyph is baked into the laid-out lines faint; which post or
/// message is selected changes far too often to re-lay-out content for (the
/// old `width = 0` invalidate re-ran `bbcode::render_at` for every post on
/// every `n`), so the accent is applied here, to the visible rows of the
/// selected range only, after they are cloned for drawing. A row qualifies
/// by its shape — the `" " gutter " "` prefix the builders lay down — which
/// body rows do not have. `range` is the selected post's (or message's)
/// half-open line range in the full line list; `scroll` is the window's
/// first line.
pub(crate) fn paint_selection_gutter(
    window: &mut [ratatui::text::Line<'static>],
    scroll: usize,
    range: std::ops::Range<usize>,
    gutter: &str,
    accent: ratatui::style::Style,
) {
    for (i, row) in window.iter_mut().enumerate() {
        let line = scroll + i;
        if !range.contains(&line) {
            continue;
        }
        let is_gutter_row = row.spans.len() >= 3
            && row.spans[0].content.as_ref() == " "
            && row.spans[1].content.as_ref() == gutter
            && row.spans[2].content.as_ref() == " ";
        if is_gutter_row {
            row.spans[1].style = accent;
        }
    }
}

/// Where a reader is on a thread's page, by post: a reload can add and
/// remove rows and posts above it (#190).
pub struct ReadingPlace {
    /// The selected post, as `(id, index)`.
    selected: (u32, usize),
    /// The post at the top of the pane, as `(id, index, rows into it)`.
    /// `None` at the very top of the page, above the first post.
    top: Option<(u32, usize, usize)>,
}

impl ThreadViewState {
    /// Another page is on its way, so what is on screen is about to go.
    pub fn turning_page(&self) -> bool {
        self.loading && self.loading_page != self.page.max(1)
    }

    pub fn reading_place(&self) -> ReadingPlace {
        let id = |i: usize| self.posts.get(i).map_or(0, |p| p.post_id);
        let top = self
            .post_line_offsets
            .iter()
            .rposition(|&start| start <= self.scroll)
            .map(|i| (id(i), i, self.scroll - self.post_line_offsets[i]));
        ReadingPlace {
            selected: (id(self.sel_post), self.sel_post),
            top,
        }
    }

    /// Go back to `place` on the reloaded page. A post that is gone hands
    /// its place to the one that took it.
    pub fn return_to(&mut self, place: &ReadingPlace) {
        let last = self.posts.len().saturating_sub(1);
        let find = |id: u32| self.posts.iter().position(|p| p.post_id == id);
        self.sel_post = find(place.selected.0).unwrap_or(place.selected.1.min(last));
        let Some((id, index, rows)) = place.top else {
            return;
        };
        let (top, rows) = match find(id) {
            Some(top) => (top, rows),
            None => (index.min(last), 0),
        };
        let Some(&start) = self.post_line_offsets.get(top) else {
            return;
        };
        let end = self
            .post_line_offsets
            .get(top + 1)
            .copied()
            .unwrap_or(self.lines.len());
        self.scroll = (start + rows).min(end.saturating_sub(1));
    }
}

/// The widget state of a list last drawn with row `offset` at the top.
///
/// A fresh state every frame scrolled the selection to the nearest edge
/// again, so the click that selects a row moved the list under the pointer
/// and the second press of a double click hit another item (#189). Read
/// `ListState::offset` back after the render and keep it with the list.
///
/// `heights` are the rows' heights. The offset is pulled back when there is
/// room under the last row: the pane grew or the list got shorter.
pub(crate) fn list_state(
    offset: usize,
    sel: usize,
    heights: impl DoubleEndedIterator<Item = u16> + ExactSizeIterator,
    pane: u16,
) -> ratatui::widgets::ListState {
    let last = heights.len().saturating_sub(1);
    let mut room = pane;
    let mut lowest = heights.len();
    for height in heights.rev() {
        if height > room {
            break;
        }
        room -= height;
        lowest -= 1;
    }
    ratatui::widgets::ListState::default()
        .with_offset(offset.min(lowest).min(last))
        .with_selected(Some(sel.min(last)))
}

/// One PageUp/PageDown step in a pane that shows `rows` rows: all but one,
/// which stays on screen for context (#199). 1 until it has been drawn once.
pub(crate) fn page_step(rows: usize) -> usize {
    rows.saturating_sub(1).max(1)
}

/// Cached list rows (#23): the list renderers used to format every row on
/// every frame — `truncate`, chip, width measure, pad — though only a pane's
/// worth are on screen, and while anything loads those frames come eight a
/// second. The cache holds the built rows keyed by everything that shapes
/// them: the content width, a fingerprint of the data itself, and `extra`
/// for whatever else the renderer bakes in — the minute, because rows carry
/// relative ages ("now", "2m") that otherwise froze until the data changed
/// (`age_minute`), and on thread lists the column `Grammar`, which follows
/// the terminal's width rather than the pane's. The data fingerprint means
/// no mutation site can forget to invalidate — an in-place change moves the
/// fingerprint the way a replacement would. Theme, glyphs and site take no
/// part in the key on purpose: the theme and glyph set are fixed at start
/// and the site is stamped identical every frame. `rebuild_count` is what
/// the tests pin the behaviour with (`WrapCache::rewrapped`'s sibling).
pub struct RowCache<R: Clone> {
    width: usize,
    fingerprint: u64,
    extra: u64,
    rebuild_count: usize,
    rows: Vec<R>,
}

/// The clock's minute, for the `RowCache` key of rows that show relative
/// ages: the finest rung `fmt_age` moves on is a minute ("2m" -> "3m").
pub fn age_minute() -> u64 {
    (time::OffsetDateTime::now_utc().unix_timestamp().max(0) / 60) as u64
}

impl<R: Clone> Default for RowCache<R> {
    fn default() -> Self {
        // Width 0 never matches a real render (the renderers return before
        // building rows when the pane has none), so the first frame rebuilds.
        Self {
            width: 0,
            fingerprint: 0,
            extra: 0,
            rebuild_count: 0,
            rows: Vec::new(),
        }
    }
}

impl<R: Clone> RowCache<R> {
    /// The cached rows for `width` + `fingerprint` + `extra`, rebuilt by
    /// `build` when any of them moved. The fingerprint is a hash pass over
    /// the data — no allocation — which is an order of magnitude cheaper
    /// than the formatting it guards, and it cannot miss a change the way a
    /// hand-maintained version counter can.
    fn get(
        &mut self,
        width: usize,
        fingerprint: u64,
        extra: u64,
        build: impl FnOnce() -> Vec<R>,
    ) -> &[R] {
        if self.width != width || self.fingerprint != fingerprint || self.extra != extra {
            self.rows = build();
            self.width = width;
            self.fingerprint = fingerprint;
            self.extra = extra;
            self.rebuild_count += 1;
        }
        &self.rows
    }

    /// How many times `get` has rebuilt — test-only, the pin the invalidation
    /// contract hangs on.
    #[cfg(test)]
    fn rebuilds(&self) -> usize {
        self.rebuild_count
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginStage {
    Idle,
    /// A link is on screen and the flow is waiting for the code: the relay
    /// poll (`TuiLink`), the loopback listener (`Loopback`), or the user's
    /// paste (`Paste`). Never `Auto` — that is resolved before the link.
    Waiting {
        mode: LoginMode,
    },
    /// The paste field is open: the keyboard belongs to it until Enter or
    /// Esc. `mode` is the flow underneath, so Esc knows where to go back.
    Pasting {
        mode: LoginMode,
    },
}

impl LoginStage {
    /// The mode a live stage is running, if any.
    pub fn mode(&self) -> Option<LoginMode> {
        match self {
            LoginStage::Idle => None,
            LoginStage::Waiting { mode } | LoginStage::Pasting { mode } => Some(*mode),
        }
    }
}

pub struct LoginState {
    /// Which line of the sign-in panel carries the link, stamped while it is
    /// drawn so a click can open it (#701).
    pub url_line: Option<usize>,
    pub stage: LoginStage,
    pub url: String,
    pub busy: bool,
    pub error: Option<String>,
    /// Graphics policy, stamped by the app before every frame.
    pub images: crate::images::Policy,
    /// The logo rect the last frame reserved, in absolute screen coordinates.
    pub image_requests: Vec<crate::images::Request>,
    /// The site being signed in to (brand, login mode); stamped by
    /// `Screen::set_site`.
    pub site: Arc<SiteConfig>,
    /// Whether there is a logo picture at all (`Images::has_logo`), stamped
    /// by the app before every frame; without one the block mark stays on
    /// every tier.
    pub has_logo: bool,
    /// The paste field (`p`): the redirected URL, or the bare code, typed or
    /// pasted; `paste_cursor` in chars like the composer's file prompt.
    pub paste: String,
    pub paste_cursor: usize,
    /// `m` cycles this over the site's configured mode for the next flow.
    pub mode_override: Option<LoginMode>,
    /// Which panel line carries the paste field, stamped by the renderer so
    /// the caret lands on it.
    pub paste_line: Option<usize>,
}

impl Default for LoginState {
    fn default() -> Self {
        LoginState {
            url_line: None,
            stage: LoginStage::Idle,
            url: String::new(),
            busy: false,
            error: None,
            images: crate::images::Policy::default(),
            image_requests: Vec::new(),
            site: Arc::default(),
            has_logo: true,
            paste: String::new(),
            paste_cursor: 0,
            mode_override: None,
            paste_line: None,
        }
    }
}

impl LoginState {
    /// The mode the next flow will run: the override, else the site's.
    pub fn login_mode(&self) -> LoginMode {
        self.mode_override.unwrap_or(self.site.login)
    }
}

pub fn login_state() -> Screen {
    Screen::Login(LoginState::default())
}

pub fn search_state() -> Screen {
    Screen::Search(SearchState {
        input_mode: true,
        ..Default::default()
    })
}

#[derive(Default)]
pub struct ForumTreeState {
    /// Quick destinations and prefix rules come from here.
    pub site: Arc<SiteConfig>,
    pub nodes: Vec<Node>,
    pub sel: usize,
    /// First rendered row of the Forums panel, kept so the selection stays
    /// visible without the panel jumping around on every keypress.
    pub scroll: usize,
    /// Identity of the current node-tree request.
    pub load_id: u64,
    pub loading: bool,
    pub error: Option<String>,
}

#[derive(Default)]
pub struct ThreadListState {
    pub site: Arc<SiteConfig>,
    pub node_id: u32,
    /// Explicit server permission for this forum; absent/null retains the
    /// previous client behavior. Node 0 is never a real posting target.
    pub can_create_thread: Option<bool>,
    pub title: String,
    pub threads: Vec<Thread>,
    /// How many of the leading rows in `threads` are pinned/sticky threads
    /// (XF's separate `sticky` array, prepended here for display but never
    /// counted towards `pagination.total` or a page's row count — see
    /// `list_range`).
    pub sticky_count: usize,
    /// The FIRST page held in `threads`. More may follow it: a page is 20
    /// rows server-side and a tall terminal shows far more, so the app keeps
    /// fetching the next page until the pane is full (#699).
    pub page: u32,
    pub last_page: u32,
    /// Consecutive pages held, starting at `page`. 1 unless the viewport
    /// asked for more.
    pub pages_loaded: u32,
    /// Which load this list is waiting on (#705). Every fresh load mints a
    /// new one and a fill inherits it, so a reply from the forum the reader
    /// just clicked away from can never be adopted by the list that
    /// replaced it — matching on `node_id` alone let a stale page land in a
    /// list that had been reset under it.
    pub load_seq: u64,
    /// Pages a single navigation may pull in to fill the pane. Without a
    /// bound, a pane sized from the previous screen (or a forum whose pages
    /// come back short) walks page after page.
    pub fill_budget: u8,
    /// `pagination.per_page`, so the range footer stays right across a
    /// multi-page fill.
    pub per_page: u32,
    /// `pagination.total` when the server sends one — the `1–20 of 431` panel
    /// footer. 0 means "unknown", and the footer is then omitted.
    pub total: u64,
    pub sel: usize,
    /// The row at the top of the pane in the last frame (`list_state`).
    pub offset: usize,
    /// Body rows the last render could show, stamped by the renderer: what
    /// "enough to fill the pane" means for the fill loop.
    pub visible: usize,
    pub loading: bool,
    pub error: Option<String>,
    /// The next page did not come (#210). The tick asks for it whenever the
    /// reader is near the end, so without this it asked again at once, for
    /// as long as the list was open.
    pub more_failed: Option<MoreFailed>,
    /// The built rows, keyed by width + data fingerprint (#23).
    pub row_cache: RowCache<ratatui::text::Line<'static>>,
}

/// The next page of a list did not come.
#[derive(Debug, Clone, Copy)]
pub struct MoreFailed {
    /// The selection at that moment: moving it asks again.
    pub sel: usize,
    /// When to ask again without the reader doing anything.
    pub retry_at: std::time::Instant,
}

impl MoreFailed {
    const RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

    pub fn now(sel: usize) -> Self {
        MoreFailed {
            sel,
            retry_at: std::time::Instant::now() + Self::RETRY_AFTER,
        }
    }

    /// Whether the page may be asked for again with the selection on `sel`.
    pub fn may_retry(&self, sel: usize) -> bool {
        sel != self.sel || std::time::Instant::now() >= self.retry_at
    }
}

impl ThreadListState {
    pub fn can_create_thread(&self) -> bool {
        self.node_id != 0 && self.can_create_thread != Some(false)
    }

    /// Everything a fresh forum invalidates about the loaded window (#705).
    /// `load_forum` mints the generation; this is the part that must be
    /// forgotten the moment the reader picks a different forum.
    pub fn scroll_reset(&mut self) {
        self.pages_loaded = 1;
        self.per_page = 0;
        self.visible = 0;
        self.more_failed = None;
    }
}

#[derive(Default)]
pub struct ThreadViewState {
    /// Origin for `[POST]`/`[THREAD]` links, bot ids for the `AI` chip,
    /// prefix rules; stamped by `Screen::set_site`.
    pub site: Arc<SiteConfig>,
    /// Identity of the current thread load. The thread id alone cannot
    /// distinguish a reopened view from an older request still in flight.
    pub load_id: u64,
    /// An unsent reply to this thread is waiting (#716). Stamped each frame
    /// from the app's draft map, so `r` can say "resume draft" instead of
    /// "reply" — otherwise a draft is invisible from the one screen where you
    /// would look for it.
    pub has_draft: bool,
    /// Who is reading (0 = nobody signed in) and whether they are staff, a
    /// moderator or an admin — stamped each frame like `has_draft`. The API
    /// sends no per-post solution flag, so the `S` gate (#122) is the thread
    /// author or a moderator on a question thread that allows it.
    pub viewer_id: u32,
    pub viewer_moderates: bool,
    pub thread: Thread,
    /// Name of the forum the thread lives in, for the first line of the card
    /// stack. `Thread` carries only `node_id`, so the app resolves it from the
    /// loaded node tree; empty when unknown (the segment is then dropped).
    pub forum_title: String,
    pub posts: Vec<Post>,
    pub page: u32,
    pub last_page: u32,
    /// `pagination.total` — the thread's post count across all pages.
    pub total: u64,
    pub lines: Vec<ratatui::text::Line<'static>>,
    /// Inner width the current `lines` were wrapped for; a resize rebuilds.
    pub width: u16,
    /// First visual row on screen. `usize`, not `u16`: a single post can
    /// wrap past 65,536 rows on this site (`messageMaxLength` is 0), and a
    /// truncated offset makes the tail of it unreachable (issue #558).
    pub scroll: usize,
    /// Rows of it the pane showed in the last frame: the page step.
    pub view_rows: usize,
    pub links: Vec<String>,
    /// `(line, index into `links`)` for each `[n] url` row `rebuild_lines`
    /// wrote, and `(line, image ordinal within its post)` for each image
    /// caption and the rows reserved under it. Both are what makes a click
    /// on a link or a picture mean that link or that picture — `lines` is a
    /// flat span run, so nothing else in it remembers what a row was.
    pub link_lines: Vec<(usize, usize)>,
    pub image_lines: Vec<(usize, usize)>,
    /// `(line, index into the post's videos)` for each play row (#710), so a
    /// click on one plays that video rather than the post's first.
    pub video_lines: Vec<(usize, usize)>,
    /// Each post's videos as `(url, site)`, from the parse that laid it out
    /// (`selected_videos`). Empty until then and after new posts arrive.
    pub videos: Vec<Vec<(String, &'static str)>>,
    pub link_popup: bool,
    pub sel_local: usize,
    pub sel_post: usize,
    pub post_line_offsets: Vec<usize>,
    pub loading: bool,
    /// The page the load in flight is for (`turning_page`).
    pub loading_page: u32,
    pub error: Option<String>,
    /// The newest post date the reader has actually had on screen (#694),
    /// and the newest one already reported. A thread is marked read up to
    /// what was *seen*, not to "now" on open — XF's mark-read takes a date
    /// and refuses to move backwards, so a half-read thread stays half
    /// unread, exactly as it would on the site.
    pub seen_date: i64,
    pub reported_date: i64,
    /// A destructive key waiting on its second press (#708). Deleting a
    /// post from a keystroke is not something to do on the first `D`, and a
    /// modal dialog for it would be heavier than the action deserves — so
    /// the key bar asks, and the same key confirms.
    pub confirm_delete: Option<u32>,
    /// `[SPOILER]` bodies render hidden until this is flipped with `x`
    /// (issue #621): hidden is black-on-black by `style_from`, revealed is
    /// the text's own styling. Flipping forces `rebuild_lines` via
    /// `width = 0`, the same trick the image-policy change uses.
    pub reveal_spoilers: bool,
    /// Graphics policy, stamped by the app before every frame. A change to it
    /// invalidates `lines`: inline images reserve rows that the text tier
    /// does not.
    pub images: crate::images::Policy,
    /// Image boxes reserved by `rebuild_lines`, in `lines` coordinates.
    pub image_slots: Vec<crate::images::Slot>,
    /// Those of `image_slots` that were fully on screen in the last frame,
    /// translated to absolute screen coordinates for the app to paint.
    pub image_requests: Vec<crate::images::Request>,
}

/// Which half of the Home screen has the keyboard.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    #[default]
    Tree,
    List,
}

/// Home is one screen holding both halves, not a tree screen that pushes a
/// list screen: at >= 110 columns they are side by side and Enter loads into
/// the right-hand pane, and below that the same state renders whichever half
/// has focus. Keeping them in one `Screen` is what makes the wide layout a
/// render-time decision instead of a different navigation model.
#[derive(Default)]
pub struct HomeState {
    pub tree: ForumTreeState,
    pub list: ThreadListState,
    pub focus: Pane,
    /// Set by the renderer: true when both panes are on screen. Key handling
    /// reads it (Enter fills the pane instead of pushing a screen), and the
    /// draw always precedes the keys it is asked about in the event loop.
    pub dual: bool,
    /// Where the last frame drew each half, in absolute screen coordinates, so
    /// a mouse wheel can act on the pane the pointer is over instead of the
    /// one that happens to have the keyboard (issue #549). Zero-sized when
    /// that half was not on screen — a `Rect` of no area contains nothing.
    pub tree_rect: Rect,
    pub list_rect: Rect,
}

pub fn home_state(loading: bool) -> Screen {
    Screen::Home(HomeState {
        tree: ForumTreeState {
            loading,
            ..Default::default()
        },
        ..Default::default()
    })
}

#[derive(Debug, Clone)]
pub enum ComposeTarget {
    ThreadReply {
        thread_id: u32,
        thread_title: String,
    },
    /// Editing a post already posted (#708). The thread is carried so the
    /// view can be refreshed on the page the post is actually on.
    EditPost {
        post_id: u32,
        thread_id: u32,
        thread_title: String,
    },
    NewThread {
        node_id: u32,
    },
    ConversationReply {
        conversation_id: u32,
        conversation_title: String,
        participants: String,
    },
}

impl ComposeTarget {
    /// The draft slot this composer owns (#715).
    ///
    /// Identity only: an edit of post 5 and a fresh reply to the thread that
    /// holds it are different composers, so they must never share a draft.
    pub fn draft_key(&self) -> common::drafts::DraftKey {
        use common::drafts::DraftKey;
        match self {
            ComposeTarget::ThreadReply { thread_id, .. } => DraftKey::ThreadReply(*thread_id),
            ComposeTarget::EditPost { post_id, .. } => DraftKey::EditPost(*post_id),
            ComposeTarget::NewThread { node_id } => DraftKey::NewThread(*node_id),
            ComposeTarget::ConversationReply {
                conversation_id, ..
            } => DraftKey::ConversationReply(*conversation_id),
        }
    }
}

#[derive(Default)]
pub struct ComposeState {
    /// Origin for the preview's site links.
    pub site: Arc<SiteConfig>,
    pub target: Option<ComposeTarget>,
    pub title: String,
    pub body: String,
    /// The body's wrap, kept incrementally (issue #678): the renderer and
    /// the caret model both read it, so a keystroke re-wraps the logical
    /// line it touched instead of the whole draft.
    pub wrap: crate::editor::WrapCache,
    pub title_cursor: usize,
    pub body_cursor: usize,
    pub title_field: bool,
    /// The body's version, bumped by every path that may have edited it (any
    /// key the composer takes, a paste, an attachment reference going in at
    /// the caret). The wrap cache keys its unchanged-frame fast path on it:
    /// a draw is not an edit, and on a 70 000-line draft even locating "no
    /// edit" costs 1.5 ms of char compares (#26). Over-bumping only costs a
    /// walk; the composers bump coarsely on purpose.
    pub body_epoch: u64,
    pub busy: bool,
    pub error: Option<String>,
    /// The signed-in member, for the editor's `as <user>` segment. Empty
    /// omits that segment — nothing upstream populates this yet.
    pub author: String,
    /// The post number this reply will become (thread's post count + 1), for
    /// the editor's `post #n` segment. `None` omits it.
    pub reply_number: Option<u32>,
    /// Narrow-layout (< 110 cols) toggle: false shows the editor, true shows
    /// the rendered preview. `^O` flips it; unused once both panels fit.
    pub preview: bool,
    /// The key this draft's uploads share, minted by the first one (#709).
    /// The write carries it, and without it an uploaded file is attached to
    /// nothing.
    pub attachment_key: Option<String>,
    /// True when this composer opened onto a draft recovered from a previous
    /// Esc or crash (#715). Only then is the discard cap advertised — there
    /// is nothing to discard back to otherwise.
    pub resumed: bool,
    /// What the composer was seeded with before a draft was restored over it
    /// (#715), so `^X` puts that back rather than emptying the editor. For a
    /// reply this is "" or a quote block; for an edit it is the post's
    /// current text, which discarding must not throw away.
    pub seed_title: String,
    pub seed_body: String,
    /// A website draft may mention attachments whose temporary hash cannot be
    /// converted back into a TUI attachment key. Preserve that warning across
    /// local resume and another Esc.
    pub remote_attachments: bool,
    /// `^F` opens a one-line path prompt; `Some` while it is up. A terminal
    /// has no file picker, so the path is typed (or pasted) here.
    pub file_prompt: Option<String>,
    pub file_prompt_cursor: usize,
    /// Set while an upload is in flight, so a second `^F` cannot start one
    /// on top of it.
    pub uploading: bool,
    /// Attachments this draft may reference with `[ATTACH]id[/ATTACH]`.
    /// Nothing populates it yet — attachment *upload* is implemented in
    /// `common` but not wired into compose (CLAUDE.md "Known gaps") — so in
    /// practice today only `[IMG]` URLs resolve to a picture. The resolution
    /// path is here (and tested) so wiring upload up is the only work left.
    pub attachments: Vec<Attachment>,
    /// Graphics policy, stamped by the app before every frame.
    pub images: crate::images::Policy,
    /// Source pixel sizes the image store has learned, stamped with it: the
    /// preview's caption reads them for its `W×H` segment, which for a bare
    /// `[IMG]` URL is only knowable once the bytes have been fetched.
    pub image_sizes: crate::images::Sizes,
    /// The preview's derived lines, image slots and request memo. Rebuilt
    /// only when the draft, the pane width, the tier or a learned size
    /// changes — that is what keeps typing from re-parsing and re-requesting.
    pub preview_cache: misc::PreviewCache,
    /// Image rects the last preview render reserved, in absolute screen
    /// coordinates, for the app to paint.
    pub image_requests: Vec<crate::images::Request>,
    /// The body pane's inner size in cells, stamped by the renderer every
    /// frame. The key handler needs it to wrap the draft the same way the
    /// screen does (Up/Down move by *visual* row, PageUp/PageDown by a
    /// pane), and the draw always precedes the keys it is asked about.
    pub body_width: u16,
    pub body_height: u16,
    /// Where the last frame drew the Title field and the body, in absolute
    /// screen coordinates — what a click resolves its caret against
    /// (`click_field`). Zero-sized when that field is not on screen, so a
    /// stale rect can never answer for a point.
    pub title_rect: Rect,
    pub body_rect: Rect,
    /// First visual row of the body on screen. Follows the caret, so text
    /// typed past the bottom of the pane scrolls into view instead of being
    /// written blind (issue #519). `usize`: a multi-MB paste is a draft this
    /// client accepts, and a `u16` offset wrapped past 65,536 rows (#558).
    pub body_scroll: usize,
    /// The column a run of Up/Down is aiming at, in cells. Set by the first
    /// vertical move and cleared by every other key, so crossing a short
    /// line does not clip the caret's column permanently (issue #523).
    pub body_desired_col: Option<usize>,
}

#[derive(Default)]
pub struct ConversationsState {
    /// Identity of the current list request.
    pub load_id: u64,
    pub conversations: Vec<Conversation>,
    pub page: u32,
    pub last_page: u32,
    /// `pagination.total` when the server sends one — the Inbox panel's
    /// `1–5 of 18` bottom footer. 0 means "unknown", and the footer falls
    /// back to a bare count.
    pub total: u64,
    pub sel: usize,
    /// The row at the top of the pane in the last frame (`list_state`).
    pub offset: usize,
    pub loading: bool,
    pub error: Option<String>,
    /// The built rows (title + meta per conversation), keyed by width + data
    /// fingerprint (#23).
    pub row_cache: RowCache<(ratatui::text::Line<'static>, ratatui::text::Line<'static>)>,
}

#[derive(Default)]
pub struct ConversationViewState {
    /// Origin for the messages' site links.
    pub site: Arc<SiteConfig>,
    /// Identity of the current conversation load, independent of its id.
    pub load_id: u64,
    /// The reader opened it while it was being loaded ahead of time, so it
    /// counts as read once it is here (#202).
    pub opened: bool,
    pub conversation: Conversation,
    pub messages: Vec<ConversationMessage>,
    pub page: u32,
    pub last_page: u32,
    pub lines: Vec<ratatui::text::Line<'static>>,
    /// First visual row on screen — `usize` for the same reason as
    /// `ThreadViewState::scroll` (issue #558).
    pub scroll: usize,
    /// Rows of it the pane showed in the last frame: the page step.
    pub view_rows: usize,
    pub sel_msg: usize,
    pub msg_line_offsets: Vec<usize>,
    /// The page's links in `[n]` order, and the `o` list of them.
    pub links: Vec<String>,
    pub link_popup: bool,
    pub sel_link: usize,
    /// What `lines`/`msg_line_offsets` were last built for: the pane width,
    /// the spoiler flag and the minute, because the headers say how old each
    /// message is (#166). `None` forces a rebuild — every writer of
    /// `messages` clears it. Both the Inbox pane and the standalone screen
    /// used to re-wrap and re-parse every message on every frame (issue
    /// #522). The selected message is deliberately NOT part of the key
    /// (#25): the accent gutter is painted onto the visible rows at draw
    /// time, so stepping through a DM with `n` no longer re-parses every
    /// message.
    pub built: Option<(u16, bool, u64)>,
    pub loading: bool,
    pub error: Option<String>,
    /// `[SPOILER]` bodies in the messages render hidden until `x` flips
    /// this (#669 — the conversation-view sibling of the thread view's
    /// toggle). Part of the `built` memo key, so a flip forces a rebuild.
    pub reveal_spoilers: bool,
}

#[derive(Default)]
pub struct NewConversationState {
    pub recipients: String,
    pub title: String,
    pub body: String,
    /// Same contract as `ComposeState::wrap` (issue #678).
    pub wrap: crate::editor::WrapCache,
    /// The body's version — `ComposeState::body_epoch`'s twin (#26).
    pub body_epoch: u64,
    pub recipients_cursor: usize,
    pub title_cursor: usize,
    pub body_cursor: usize,
    pub field: usize,
    pub resolving: usize,
    pub resolved_ids: Vec<u32>,
    pub errors: Vec<String>,
    /// True from `submit()` until `Msg::ConvoCreated` lands — the whole
    /// lifecycle, resolution *and* the write behind the 30 s write gate
    /// (issue #597). It is the only re-entry guard for Enter and the only
    /// thing that blocks Esc while a write is in flight.
    pub busy: bool,
    /// The second stage of that lifecycle: recipients are resolved and
    /// `create_conversation` is spawned/awaiting its gate. Only changes what
    /// the screen says ("Sending…" rather than "Resolving recipients…").
    pub sending: bool,
    /// Same contract as `ComposeState`'s: the message pane's size stamped by
    /// the renderer, the caret-following scroll offset, and the sticky
    /// desired column for Up/Down.
    pub body_width: u16,
    pub body_height: u16,
    pub body_scroll: usize,
    pub body_desired_col: Option<usize>,
    /// The three fields' last-drawn rects, for click-to-caret.
    pub to_rect: Rect,
    pub title_rect: Rect,
    pub body_rect: Rect,
}

#[derive(Default)]
pub struct AlertsState {
    /// Identity of the current alerts request.
    pub load_id: u64,
    pub alerts: Vec<Alert>,
    pub sel: usize,
    /// The row at the top of the pane in the last frame (`list_state`).
    pub offset: usize,
    pub loading: bool,
    pub error: Option<String>,
    /// The built rows, keyed by width + data fingerprint (#23).
    pub row_cache: RowCache<ratatui::text::Line<'static>>,
}

/// Which tab of the Inbox has its data on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InboxTab {
    #[default]
    Conversations,
    Alerts,
}

impl InboxTab {
    pub fn other(self) -> InboxTab {
        match self {
            InboxTab::Conversations => InboxTab::Alerts,
            InboxTab::Alerts => InboxTab::Conversations,
        }
    }
}

/// Which half of the Inbox screen has the keyboard: the tabbed list, or the
/// conversation loaded into the right-hand pane. Kept distinct from `Pane`
/// (Home's tree/list) — Inbox's halves are "the tabbed list" and "the open
/// conversation", and reusing `Pane::Tree`/`Pane::List` for that would read
/// backwards at every call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InboxPane {
    #[default]
    List,
    View,
}

/// Inbox is one screen holding both the tabbed list (conversations or alerts)
/// and, once a conversation has been opened, its message view — the same
/// shape as `HomeState` holding a tree and a list. At >= 110 columns they sit
/// side by side and Enter fills `view`; below that Enter pushes a standalone
/// `ConversationView` screen as before (see `render_inbox`/`app::open_conversation`).
#[derive(Default)]
pub struct InboxState {
    pub tab: InboxTab,
    pub convos: ConversationsState,
    pub alerts: AlertsState,
    pub view: Option<ConversationViewState>,
    pub focus: InboxPane,
    /// Set by the renderer: true when both panes are on screen.
    pub dual: bool,
    /// The panes' last-drawn rects — see `HomeState::tree_rect` (issue #549).
    pub list_rect: Rect,
    pub view_rect: Rect,
    /// True after the server acknowledges marking this Inbox's alerts viewed.
    /// Pending work is separate so cancellation or failure can be retried.
    pub alerts_viewed: bool,
    pub alerts_view_pending: bool,
    pub alerts_view_id: u64,
}

#[derive(Default)]
pub struct SearchState {
    /// Which add-ons the site has decides which content types the `t`
    /// cycler offers.
    pub site: Arc<SiteConfig>,
    pub query: String,
    pub query_cursor: usize,
    pub author: String,
    pub author_cursor: usize,
    pub active_field: usize,
    pub content_type: u8,
    pub order: u8,
    pub input_mode: bool,
    /// Member-content mode: this screen is showing one member's threads or
    /// posts (profile `t`/`p`) as `(user_id, content)` — fetched with
    /// `search_member`, not a keyword search. `query` is only a display label
    /// there ("by: name (thread)"), so paging and the `t` toggle have to
    /// re-issue `search_member`; feeding the label back into `search_advanced`
    /// searched the site for that literal string (issue #548).
    pub member: Option<(u32, String)>,
    pub results: Vec<SearchHit>,
    /// The keyword search on its way, and the one `results` came from. Turning
    /// the page uses the latter: the fields may have been edited since (#204).
    pub asked: Option<common::models::SearchQuery>,
    pub shown: Option<common::models::SearchQuery>,
    /// One pre-rendered dim snippet per result, parallel to `results`.
    ///
    /// Derived from the hit's BBCode message, which is a full post: doing it
    /// in the renderer re-parsed every message on screen at the event loop's
    /// 20 fps (issue #522). Fill it with `set_results`, which is the only
    /// thing that should ever assign `results`.
    pub snippets: Vec<String>,
    pub page: u32,
    pub last_page: u32,
    /// `pagination.total` when the server sends one — drives the `N results`
    /// line and the `1–N of total` panel footer. 0 means "unknown", and both
    /// fall back to `results.len()`.
    pub total: u64,
    pub sel: usize,
    /// The row at the top of the pane in the last frame (`list_state`).
    pub offset: usize,
    pub loading: bool,
    pub error: Option<String>,
    /// Which in-flight load this screen is waiting on: the `App`-wide
    /// `search_generation` its fetch was stamped with. A reply to an older
    /// query — or to a member list this screen was pushed over — carries a
    /// number no live screen is waiting on and is dropped instead of
    /// overwriting the results (same pattern as `ThreadLoaded`).
    pub generation: u64,
    /// Where the query text and the author segment were drawn on the `/` row
    /// (absolute screen coordinates), so a click lands in the right field
    /// with the caret where the pointer is. `author_rect` is zero-sized on
    /// the narrow rungs of `render_query_row`'s ladder, where the author
    /// segment is not drawn at all.
    pub query_rect: Rect,
    pub author_rect: Rect,
}

impl SearchState {
    /// Adopt a page of results and derive everything the renderer would
    /// otherwise re-derive per frame.
    pub fn set_results(&mut self, results: Vec<SearchHit>) {
        self.snippets = results
            .iter()
            .map(|h| misc::search_snippet(&h.message, 100))
            .collect();
        self.results = results;
    }
}

/// Which pane of the Media Gallery has the keyboard (#697) — the same
/// two-pane shape Home uses for forums and threads.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub enum MediaPane {
    Categories,
    #[default]
    Items,
}

/// The Media Gallery's state (#680, #697): the category tree beside one
/// fetched page of that category's media.
#[derive(Default)]
pub struct MediaListState {
    pub items: Vec<MediaItem>,
    pub categories: Vec<MediaCategory>,
    /// 0 is "All media"; 1.. index `categories`.
    pub cat_sel: usize,
    /// The row at the top of the pane in the last frame (`list_state`).
    pub cat_offset: usize,
    pub focus: MediaPane,
    /// `None` is the whole gallery, `Some(id)` one category.
    pub category: Option<u32>,
    /// Panel title for the item pane — the category's name, or "All media".
    pub category_title: String,
    pub page: u32,
    pub last_page: u32,
    pub total: u64,
    pub sel: usize,
    /// First item row on screen, and how many fit — the renderer stamps
    /// both, and the app reads `visible` to keep a tall pane fed with
    /// enough items (the API's page size is fixed server-side).
    pub scroll: usize,
    pub visible: usize,
    pub dual: bool,
    /// Where each pane was drawn, so a click can focus the pane under the
    /// pointer before its row index is applied (the Home contract).
    pub cat_rect: ratatui::layout::Rect,
    pub items_rect: ratatui::layout::Rect,
    pub loading: bool,
    /// Identity of the current item-page request.
    pub load_id: u64,
    /// Identity of the independent category-tree request.
    pub categories_load_id: u64,
    pub error: Option<String>,
    pub images: crate::images::Policy,
    pub image_requests: Vec<crate::images::Request>,
}

/// The Resource Manager catalog screen's state (#680).
#[derive(Default)]
pub struct ResourceListState {
    pub items: Vec<Resource>,
    pub page: u32,
    pub last_page: u32,
    pub total: u64,
    pub sel: usize,
    /// The row at the top of the pane in the last frame (`list_state`).
    pub offset: usize,
    pub loading: bool,
    /// Identity of the current resource-page request.
    pub load_id: u64,
    pub error: Option<String>,
}

/// Where one Ask the AI answer stands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AskTurnState {
    #[default]
    Streaming,
    Done,
    /// Stopped by the reader (Esc), or left behind by a new chat.
    Cancelled,
    /// Refused or broken off; what text arrived is still shown above this.
    Failed(String),
}

/// One question and the answer to it.
#[derive(Debug, Clone, Default)]
pub struct AskTurn {
    pub question: String,
    /// Markdown, as the assistant writes it; appended to as it streams.
    pub answer: String,
    /// `(url, title)` from citation annotations — sources the model cited
    /// outside the text.
    pub citations: Vec<(String, String)>,
    /// `(id, label, done)` — what the assistant is doing ("Searching
    /// WindowsForum"), for the status row.
    pub steps: Vec<(String, String, bool)>,
    pub state: AskTurnState,
    /// chat.php lost this conversation and asked for the transcript
    /// (`history_required`); the resend is made once, never in a loop.
    pub resent_with_history: bool,
}

/// One `AskTurn` as it was laid out.
#[derive(Debug, Default)]
pub struct AskSection {
    /// Its first line, and the one its answer starts on.
    pub start: usize,
    pub answer: usize,
    /// The answer's links in `[n]` order: each answer counts from 1, because
    /// a digit key opens them (#207).
    pub links: Vec<String>,
}

/// Ask the AI — WindowsForum's assistant (`screens/ask.rs`).
#[derive(Default)]
pub struct AskAiState {
    /// For the `o` key: the site's own assistant page.
    pub site: Arc<SiteConfig>,
    /// The server's handle on this conversation (`common::ai::new_id`),
    /// which is what carries context from one question to the next.
    pub conversation_id: String,
    pub turns: Vec<AskTurn>,
    pub input: String,
    pub cursor: usize,
    /// The question field owns the keyboard (the default). Off, the keys
    /// read the transcript instead.
    pub input_mode: bool,
    /// An answer is streaming.
    pub busy: bool,
    /// The `App::ask_generation` of the turn this screen is waiting on;
    /// frames from any other (a stopped turn's stragglers) are dropped.
    pub turn_seq: u64,
    /// The member's allowance, for the panel's top-right cap.
    pub usage: Option<String>,
    pub scroll: usize,
    /// Keep the newest line in view while an answer streams, until the
    /// reader scrolls up to look at something.
    pub follow: bool,
    pub lines: Vec<ratatui::text::Line<'static>>,
    /// Where each question and its answer are in `lines`.
    pub sections: Vec<AskSection>,
    pub width: u16,
    /// Something changed since the lines were laid out.
    pub dirty: bool,
    pub view_height: u16,
    pub input_rect: Rect,
}

impl AskAiState {
    pub fn new() -> Self {
        AskAiState {
            conversation_id: common::ai::new_id("tui"),
            input_mode: true,
            follow: true,
            ..Default::default()
        }
    }
}

/// One row of the drafts list.
pub struct DraftRow {
    pub key: common::drafts::DraftKey,
    /// What it is a reply to, in words.
    pub label: String,
    /// The first line or so of the body, so the row says what was written.
    pub preview: String,
    pub saved_at: i64,
    /// This one is shared with the website (#716); an edit draft is not,
    /// because XF has no draft for an edit to sync to.
    pub shared: bool,
}

/// Every unsent draft, in one place (#716).
///
/// Without this a draft was only ever visible by reopening the exact composer
/// that made it — so a new-thread draft in a forum you were not looking at was
/// effectively invisible, and there was no way to answer "what am I part-way
/// through?" at all.
#[derive(Default)]
pub struct DraftsState {
    pub rows: Vec<DraftRow>,
    pub sel: usize,
    /// The row at the top of the pane in the last frame (`list_state`).
    pub offset: usize,
    /// The built rows (label + optional preview), keyed by width + data
    /// fingerprint (#23).
    pub row_cache: RowCache<(
        ratatui::text::Line<'static>,
        Option<ratatui::text::Line<'static>>,
    )>,
}

/// The resource page (#697): one resource rendered in the client, from the
/// same BBCode the site renders.
#[derive(Default)]
pub struct ResourceViewState {
    /// Origin for the description's site links.
    pub site: Arc<SiteConfig>,
    pub id: u32,
    /// Identity of the current resource request.
    pub load_id: u64,
    pub resource: Option<Resource>,
    /// The laid-out page; rebuilt when the pane's width changes.
    pub lines: Vec<ratatui::text::Line<'static>>,
    pub width: u16,
    /// The minute `lines` was laid out in: the header says how old the
    /// resource is (#166).
    pub built_minute: u64,
    pub scroll: usize,
    pub links: Vec<String>,
    /// `(line, index into `links`)` for each `[n] url` row, so a click on one
    /// opens that link (#701).
    pub link_lines: Vec<(usize, usize)>,
    pub loading: bool,
    pub error: Option<String>,
    pub images: crate::images::Policy,
    pub image_slots: Vec<crate::images::Slot>,
    pub image_requests: Vec<crate::images::Request>,
}

/// Everything the viewer needs to show one picture, built by whoever opens
/// it (a gallery row today; a post's attachment next).
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct ImageOpen {
    pub title: String,
    pub meta: String,
    pub description: String,
    /// The URL the image store fetches and paints.
    pub key: String,
    pub px: Option<(u32, u32)>,
    pub web_url: Option<String>,
}

/// The full-size image viewer (#697).
#[derive(Default)]
pub struct ImageViewState {
    pub title: String,
    pub meta: String,
    pub description: String,
    pub key: Option<String>,
    pub px: Option<(u32, u32)>,
    pub web_url: Option<String>,
    pub loading: bool,
    pub error: Option<String>,
    pub images: crate::images::Policy,
    pub image_requests: Vec<crate::images::Request>,
    /// One frame's layout, prepared for the image-store status lookup and
    /// consumed by the renderer without wrapping the description twice.
    pub(crate) prepared_caption: Option<(u16, Vec<ratatui::text::Line<'static>>)>,
}

impl ImageViewState {
    pub fn of(open: ImageOpen) -> Self {
        ImageViewState {
            title: open.title,
            meta: open.meta,
            description: open.description,
            key: Some(open.key),
            px: open.px,
            web_url: open.web_url,
            ..Default::default()
        }
    }
}

#[derive(Default)]
pub struct ProfileState {
    pub title: String,
    pub user: Option<User>,
    pub loading: bool,
    pub error: Option<String>,
    /// Which `open_profile` request this screen is waiting on. The resolved
    /// id is computed off-thread (a name-only lookup), so the request token
    /// minted at open time is the only identity the reply can be matched
    /// against — a stale reply for an older profile must not fill this one.
    pub generation: u64,
}

// ---------- screen enum + dispatch ----------

// The stack holds a handful of screens (five is a deep session), so the
// largest variant costing ~950 bytes is noise — a push moves less than a
// single wrapped line of a post. Boxing `ThreadView` to satisfy the lint
// would put a `Box` in the way of every `match` on this enum, and there are
// dozens, in exchange for nothing a reader would ever notice. Measured, not
// assumed: the per-frame work this crate actually cares about was profiled
// in #674-#677 and none of it touches the size of this enum.
// Measured, not waved through (#714): `size_of::<Screen>()` is 984 bytes.
// A screen is moved only on push/pop and the stack holds a handful, so
// boxing the largest variant would buy nothing measurable. The number is
// pinned by `app::tests::screen_enum_size_is_measured_not_assumed`, which
// fails if a variant makes this materially worse.
#[allow(clippy::large_enum_variant)]
pub enum Screen {
    Login(LoginState),
    /// First run of the generic edition: no site yet (`screens/setup.rs`).
    Setup(setup::SetupState),
    Home(HomeState),
    /// The standalone Forums screen. Home now owns the tree, so nothing
    /// constructs this today; it is kept whole (render, keys, hints) as the
    /// pushable "all forums" surface the go-to palette will want in phase 2d,
    /// and because narrow terminals may yet want a dedicated tree screen.
    #[allow(dead_code)]
    ForumTree(ForumTreeState),
    ThreadList(ThreadListState),
    ThreadView(ThreadViewState),
    Compose(ComposeState),
    /// DMs + alerts, tabbed and (>= 110 cols) split with the open
    /// conversation. `c`/`a` open this on the matching tab.
    Inbox(InboxState),
    ConversationView(ConversationViewState),
    NewConversation(NewConversationState),
    Search(SearchState),
    Profile(ProfileState),
    /// The Media Gallery (XFMG) catalog — `g m` / palette (#680).
    MediaGallery(MediaListState),
    /// The Resource Manager (XFRM) catalog — `g r` / palette (#680).
    Resources(ResourceListState),
    /// One resource, rendered here rather than handed to a browser (#697).
    ResourceView(ResourceViewState),
    /// One picture, as large as the pane allows (#697).
    ImageView(ImageViewState),
    Drafts(DraftsState),
    /// Ask the AI (`g k`), where the site has it.
    AskAi(AskAiState),
}

/// Where an upload's attachment key is anchored (#709). XF checks this
/// against the write that later carries the key: a reply's key must have
/// been minted for that thread, a new thread's for that forum, an edit's for
/// that post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachContext {
    Thread(u32),
    Node(u32),
    Post(u32),
}

/// What Esc means on the screen that is on top (see `Screen::esc_intent`).
pub enum EscIntent {
    /// The app's own Esc handling applies: pane focus, then pop/quit.
    App,
    /// The screen handles it in `on_key`.
    Screen,
    /// Esc is refused while a write is in flight; show this in the status
    /// line so the refusal is not silent.
    Blocked(&'static str),
}

/// Actions a screen asks the app to perform.
pub enum Action {
    None,
    /// Forget the draft this composer resumed (#715).
    DiscardDraft,
    /// Open the drafts list (#716).
    OpenDrafts,
    /// Forget an image load's remembered failure so the next frame
    /// re-requests it — `R` in the viewer's failure pane (#60).
    RetryImage(String),
    /// Reopen the composer a listed draft belongs to.
    ResumeDraft(common::drafts::DraftKey),
    /// Throw away a listed draft without opening it.
    DropDraft(common::drafts::DraftKey),
    PopScreen,
    OpenThreadList(u32, String),
    OpenLatestThreads,
    OpenThread(Thread),
    OpenProfile(u32, String),
    OpenMemberContent {
        user_id: u32,
        username: String,
        content: String,
    },
    OpenConversation(Conversation),
    LoadForum(u32, u32),
    LoadThread(u32, u32),
    LoadConversations(u32),
    LoadConversation(u32, u32),
    /// Re-fetch the alerts list. The background poller only refreshes the
    /// header badge, so this is the Inbox's only manual reload.
    LoadAlerts,
    LoadNodes,
    RunSearchQuery(SearchQuery),
    /// Browse the Media Gallery catalog, fetching page 1 (#680).
    OpenMediaGallery,
    /// Browse the Resource Manager catalog, fetching page 1 (#680).
    OpenResources,
    /// Fetch one page of the media / resource catalogs (#680), optionally
    /// scoped to a gallery category (#697).
    LoadMedia {
        category: Option<u32>,
        page: u32,
    },
    LoadResources(u32),
    /// Switch the Inbox list tab through the app-owned transition so Alerts
    /// viewed state and badge accounting stay in sync.
    SwitchInboxTab(InboxTab),
    /// The gallery's category tree (#697).
    LoadMediaCategories,
    /// Open one resource's page in the client, and (re)fetch it (#697).
    OpenResource(u32),
    LoadResource(u32),
    /// Show one picture full size in the client (#697).
    OpenImage(Box<ImageOpen>),
    /// Play a video inside the client (#711).
    PlayVideo {
        url: String,
        title: String,
    },
    /// One page of a member's threads/posts (issue #548). `content` is
    /// XenForo's `content` parameter for `/search/member`: "thread" or "post".
    LoadMemberContent {
        user_id: u32,
        content: String,
        page: u32,
    },
    MarkThreadRead(u32),
    MarkForumRead(u32),
    MarkAlertRead(u32),
    MarkConversationRead(u32),
    ReactPost(u32),
    VotePost(u32, String),
    StartReply(Thread),
    /// Reply with the selected post quoted (#707).
    StartReplyQuoting(Thread, Box<Post>),
    /// Edit, delete or mark-as-solution the selected post (#708). Each is
    /// offered only where the API said this reader may.
    StartEditPost(Thread, Box<Post>),
    SubmitEdit {
        post_id: u32,
        message: String,
    },
    /// Upload a file into the draft (#709). The context comes from what is
    /// being written, because XF requires the key's context to match.
    UploadAttachment {
        path: String,
        context: AttachContext,
    },
    DeletePost {
        post_id: u32,
        thread_id: u32,
    },
    MarkSolution {
        post_id: u32,
        thread_id: u32,
    },
    StartReplyConversation(Conversation),
    StartNewThread(u32),
    StartNewConversation(Option<String>),
    SubmitReply {
        thread_id: u32,
        message: String,
    },
    SubmitThread {
        node_id: u32,
        title: String,
        message: String,
    },
    SubmitConvoReply {
        id: u32,
        message: String,
    },
    ResolveRecipients(Vec<String>, String, String),
    LoginBegin,
    /// The Setup screen's submit: the forum the generic edition should
    /// connect to. The app validates, writes `config.json`, adopts the
    /// site and starts sign-in — or hands the errors back to the screen.
    SetupSite {
        origin: String,
        client_id: String,
        name: String,
    },
    /// The paste field's Enter: the redirected URL or the bare code.
    LoginPaste(String),
    /// `m` on the sign-in screen: next login mode (auto → tuilink →
    /// loopback → paste), restarting a flow that is already running.
    LoginCycleMode,
    OpenUrl(String),
    OscCopy(String),
    /// A screen-level refusal that still needs to say something — unlike
    /// `Action::None`, which is silent. E.g. `N`/`m` on the synthetic
    /// "Latest posts" list (node 0), which has no real forum to post into or
    /// mark read (issue #552).
    Notice(String),
    PasteClipboard,
    /// Open Ask the AI (`g k` / the palette).
    OpenAskAi,
    /// Ask the assistant this question, in the screen's conversation.
    AskAi(String),
    /// Stop the answer that is streaming.
    AskAiCancel,
    /// Start a new conversation, stopping any answer in flight.
    AskAiNewChat,
    Quit,
}

impl Screen {
    /// Draw this screen into `area`, registering what the pointer can hit as
    /// it goes. `hits` is the frame's map (`App::draw` clears it); a screen
    /// that registers nothing simply cannot be clicked, which is exactly what
    /// `WFTUI_MOUSE=0` turns every screen into.
    pub fn render(
        &mut self,
        f: &mut Frame,
        area: Rect,
        theme: &Theme,
        g: &Glyphs,
        hits: &mut HitMap,
    ) {
        match self {
            Screen::Login(s) => misc::render_login(s, f, area, theme, g, hits),
            Screen::Setup(s) => setup::render_setup(s, f, area, theme, g, hits),
            Screen::Home(s) => browse::render_home(s, f, area, theme, g, hits),
            Screen::ForumTree(s) => browse::render_forum_tree(s, f, area, theme, g, hits),
            Screen::ThreadList(s) => browse::render_thread_list(s, f, area, theme, g, hits),
            Screen::ThreadView(s) => browse::render_thread_view(s, f, area, theme, g, hits),
            Screen::Compose(s) => misc::render_compose(s, f, area, theme, g, hits),
            Screen::Inbox(s) => social::render_inbox(s, f, area, theme, g, hits),
            Screen::ConversationView(s) => {
                social::render_conversation_view(s, f, area, theme, g, hits)
            }
            Screen::NewConversation(s) => {
                social::render_new_conversation(s, f, area, theme, g, hits)
            }
            Screen::Search(s) => misc::render_search(s, f, area, theme, g, hits),
            Screen::Profile(s) => misc::render_profile(s, f, area, theme, g, hits),
            Screen::MediaGallery(s) => library::render_media_gallery(s, f, area, theme, g, hits),
            Screen::Resources(s) => library::render_resources(s, f, area, theme, g, hits),
            Screen::ResourceView(s) => library::render_resource_view(s, f, area, theme, g, hits),
            Screen::ImageView(s) => library::render_image_view(s, f, area, theme, g, hits),
            Screen::Drafts(s) => library::render_drafts(s, f, area, theme, g, hits),
            Screen::AskAi(s) => ask::render(s, f, area, theme, g, hits),
        }
    }

    /// Hand this screen the graphics tier before rendering it. Only the two
    /// screens that draw images care; a change invalidates the thread view's
    /// wrapped lines, because inline images reserve rows the text tier does
    /// not (`width = 0` is the renderer's "rebuild me" signal).
    /// Stamp the process's site onto whichever states read it (brand, quick
    /// nodes, origin for links, add-on flags). Called from `push_screen`
    /// and once per frame like `set_image_policy`, so a state built with
    /// `Default` (the built-in site) is corrected before it draws.
    pub fn set_site(&mut self, site: &Arc<SiteConfig>) {
        let same = |s: &Arc<SiteConfig>| Arc::ptr_eq(s, site);
        match self {
            Screen::Login(s) if !same(&s.site) => s.site = site.clone(),
            Screen::Home(h) => {
                if !same(&h.tree.site) {
                    h.tree.site = site.clone();
                }
                if !same(&h.list.site) {
                    h.list.site = site.clone();
                }
            }
            Screen::ForumTree(s) if !same(&s.site) => s.site = site.clone(),
            Screen::ThreadList(s) if !same(&s.site) => s.site = site.clone(),
            Screen::ThreadView(s) if !same(&s.site) => {
                s.site = site.clone();
                // Links carry the origin, so the laid-out lines are stale.
                s.width = 0;
            }
            Screen::Compose(s) if !same(&s.site) => s.site = site.clone(),
            Screen::Search(s) if !same(&s.site) => s.site = site.clone(),
            Screen::ConversationView(s) if !same(&s.site) => s.site = site.clone(),
            Screen::Inbox(s) => {
                if let Some(v) = &mut s.view
                    && !same(&v.site)
                {
                    v.site = site.clone();
                }
            }
            Screen::ResourceView(s) if !same(&s.site) => {
                s.site = site.clone();
                s.width = 0;
            }
            Screen::AskAi(s) if !same(&s.site) => s.site = site.clone(),
            _ => {}
        }
    }

    pub fn set_image_policy(
        &mut self,
        policy: crate::images::Policy,
        sizes: &crate::images::Sizes,
    ) {
        match self {
            Screen::ThreadView(s) => {
                if s.images != policy {
                    s.images = policy;
                    s.width = 0;
                }
            }
            Screen::Login(s) => s.images = policy,
            Screen::MediaGallery(s) => s.images = policy,
            Screen::ImageView(s) => s.images = policy,
            Screen::ResourceView(s) => {
                if s.images != policy {
                    s.images = policy;
                    // Same trick the thread view uses: a policy change
                    // invalidates the laid-out lines, because the icon
                    // reserves rows the text tier does not.
                    s.width = 0;
                }
            }
            Screen::Compose(s) => {
                s.images = policy;
                // The store only ever gains entries, so a length change is
                // exactly "it learned a size the caption did not have".
                if s.image_sizes.len() != sizes.len() {
                    s.image_sizes = sizes.clone();
                }
            }
            _ => {}
        }
    }

    /// The image rects the last `render` reserved, in absolute screen
    /// coordinates. Empty on every screen that draws no images, and on every
    /// tier that cannot paint one.
    pub fn image_requests(&self) -> &[crate::images::Request] {
        match self {
            Screen::ThreadView(s) => &s.image_requests,
            Screen::MediaGallery(s) => &s.image_requests,
            Screen::ResourceView(s) => &s.image_requests,
            Screen::ImageView(s) => &s.image_requests,
            Screen::Login(s) => &s.image_requests,
            Screen::Compose(s) => &s.image_requests,
            _ => &[],
        }
    }

    /// The key bar for this screen. Owned here rather than drawn inside each
    /// panel: one bar, one place, always in the same row (DESIGN.md zone 3).
    pub fn hints(&self) -> Hints {
        match self {
            Screen::Login(s) => misc::login_hints(s),
            Screen::Setup(s) => setup::setup_hints(s),
            Screen::Home(s) => browse::home_hints(s),
            Screen::ForumTree(s) => browse::forum_tree_hints(s),
            Screen::ThreadList(s) => browse::thread_list_hints(s),
            Screen::ThreadView(s) => browse::thread_view_hints(s),
            Screen::Compose(s) => misc::compose_hints(s),
            Screen::Inbox(s) => social::inbox_hints(s),
            Screen::ConversationView(s) => social::conversation_view_hints(s),
            Screen::NewConversation(s) => social::new_conversation_hints(s),
            Screen::Search(s) => misc::search_hints(s),
            Screen::Profile(_) => misc::profile_hints(),
            Screen::MediaGallery(s) => library::media_hints(s),
            Screen::Resources(s) => library::resources_hints(s),
            Screen::Drafts(s) => library::drafts_hints(s),
            Screen::ResourceView(s) => library::resource_view_hints(s),
            Screen::ImageView(s) => library::image_view_hints(s),
            Screen::AskAi(s) => ask::hints(s),
        }
    }

    /// This screen's segment of the header breadcrumb. Usually the title, but
    /// a few screens read better with a shorter or more concrete name.
    pub fn crumb(&self) -> String {
        match self {
            Screen::Login(_) => "Login".into(),
            Screen::Setup(_) => "Setup".into(),
            Screen::Home(_) => "Forums".into(),
            Screen::ForumTree(_) => "Forums".into(),
            Screen::ThreadList(s) => browse::thread_list_crumb(s),
            Screen::ThreadView(s) => browse::thread_view_crumb(s),
            Screen::Compose(s) => misc::compose_crumb(s),
            Screen::Inbox(_) => "Inbox".into(),
            Screen::ConversationView(s) => social::conversation_view_crumb(s),
            Screen::NewConversation(_) => "New conversation".into(),
            Screen::Search(s) => misc::search_crumb(s),
            Screen::Profile(s) => s.title.clone(),
            Screen::MediaGallery(_) => "Media Gallery".into(),
            Screen::Resources(_) => "Resources".into(),
            Screen::Drafts(_) => "Drafts".into(),
            Screen::ResourceView(s) => s
                .resource
                .as_ref()
                .map(|r| r.title.clone())
                .unwrap_or_else(|| "Resource".into()),
            Screen::ImageView(s) => s.title.clone(),
            Screen::AskAi(_) => "Ask the AI".into(),
        }
    }

    pub fn on_key(&mut self, key: ratatui::crossterm::event::KeyEvent) -> Action {
        match self {
            Screen::Login(s) => misc::login_key(s, key),
            Screen::Setup(s) => setup::setup_key(s, key),
            Screen::Home(s) => browse::home_key(s, key),
            Screen::ForumTree(s) => browse::forum_tree_key(s, key),
            Screen::ThreadList(s) => browse::thread_list_key(s, key),
            Screen::ThreadView(s) => browse::thread_view_key(s, key),
            Screen::Compose(s) => misc::compose_key(s, key),
            Screen::Inbox(s) => social::inbox_key(s, key),
            Screen::ConversationView(s) => social::conversation_view_key(s, key),
            Screen::NewConversation(s) => social::new_conversation_key(s, key),
            Screen::Search(s) => misc::search_key(s, key),
            Screen::Profile(s) => misc::profile_key(s, key),
            Screen::MediaGallery(s) => library::media_list_key(s, key),
            Screen::Resources(s) => library::resources_list_key(s, key),
            Screen::Drafts(s) => library::drafts_key(s, key),
            Screen::ResourceView(s) => library::resource_view_key(s, key),
            Screen::ImageView(s) => library::image_view_key(s, key),
            Screen::AskAi(s) => ask::key(s, key),
        }
    }

    /// Give the keyboard to the pane under `(col, row)`, if this screen has
    /// two of them and the point is inside one.
    ///
    /// The mouse wheel calls this before it scrolls: with the dual-pane Home
    /// and Inbox layouts the pointer is usually over the pane that does NOT
    /// have focus, and the wheel used to move the focused one instead
    /// (issue #549). The rects are whatever the last frame drew.
    pub fn focus_pane_at(&mut self, col: u16, row: u16) {
        let at = ratatui::layout::Position::new(col, row);
        match self {
            Screen::Home(h) => {
                if h.tree_rect.contains(at) {
                    h.focus = Pane::Tree;
                } else if h.list_rect.contains(at) {
                    h.focus = Pane::List;
                }
            }
            Screen::Inbox(ib) => {
                if ib.list_rect.contains(at) {
                    ib.focus = InboxPane::List;
                } else if ib.view_rect.contains(at) && ib.view.is_some() {
                    ib.focus = InboxPane::View;
                }
            }
            Screen::MediaGallery(m) => {
                if m.cat_rect.contains(at) {
                    m.focus = MediaPane::Categories;
                } else if m.items_rect.contains(at) {
                    m.focus = MediaPane::Items;
                }
            }
            _ => {}
        }
    }

    /// The row the focused pane's list has selected — read before a click
    /// moves it, so "clicked the row that was already selected" can mean
    /// "open it" (`App::click_hit`).
    pub fn selected_index(&self) -> Option<usize> {
        match self {
            Screen::Home(h) => Some(match h.focus {
                Pane::Tree => h.tree.sel,
                Pane::List => h.list.sel,
            }),
            Screen::ForumTree(t) => Some(t.sel),
            Screen::ThreadList(l) => Some(l.sel),
            Screen::Inbox(ib) => Some(match ib.tab {
                InboxTab::Conversations => ib.convos.sel,
                InboxTab::Alerts => ib.alerts.sel,
            }),
            Screen::Search(s) => Some(s.sel),
            Screen::MediaGallery(m) => Some(match m.focus {
                MediaPane::Categories => m.cat_sel,
                MediaPane::Items => m.sel,
            }),
            Screen::Resources(r) => Some(r.sel),
            Screen::Drafts(d) => Some(d.sel),
            _ => None,
        }
    }

    /// Put the selection on row `i` of the focused pane's list. Out-of-range
    /// indices are ignored rather than clamped: a click can only ever name a
    /// row the last frame actually drew, so an index past the end means the
    /// list changed underneath and the old selection is the better answer.
    pub fn select_index(&mut self, i: usize) {
        fn set(sel: &mut usize, len: usize, i: usize) {
            if i < len {
                *sel = i;
            }
        }
        match self {
            Screen::Home(h) => match h.focus {
                Pane::Tree => set(&mut h.tree.sel, h.tree.nodes.len(), i),
                Pane::List => set(&mut h.list.sel, h.list.threads.len(), i),
            },
            Screen::ForumTree(t) => set(&mut t.sel, t.nodes.len(), i),
            Screen::ThreadList(l) => set(&mut l.sel, l.threads.len(), i),
            Screen::Inbox(ib) => match ib.tab {
                InboxTab::Conversations => {
                    set(&mut ib.convos.sel, ib.convos.conversations.len(), i)
                }
                InboxTab::Alerts => set(&mut ib.alerts.sel, ib.alerts.alerts.len(), i),
            },
            Screen::Search(s) => set(&mut s.sel, s.results.len(), i),
            Screen::MediaGallery(m) => match m.focus {
                // The category list carries an extra leading "All media" row.
                MediaPane::Categories => set(&mut m.cat_sel, m.categories.len() + 1, i),
                MediaPane::Items => set(&mut m.sel, m.items.len(), i),
            },
            Screen::Resources(r) => set(&mut r.sel, r.items.len(), i),
            Screen::Drafts(d) => set(&mut d.sel, d.rows.len(), i),
            _ => {}
        }
    }

    /// Select the post/message card `i` — what a click on a post body means.
    ///
    /// The thread view's gutter colour is baked into `lines` by
    /// `rebuild_lines`, so this invalidates the cached width exactly the way
    /// `n`/`N` do (issue #542); the DM view's `built` memo keys on
    /// `sel_msg`, so assigning it is enough there. Neither scrolls: the
    /// reader is already looking at the card they clicked.
    pub fn select_post(&mut self, i: usize) {
        match self {
            Screen::ThreadView(v) => {
                if i < v.posts.len() {
                    v.sel_post = i;
                    // Painted selection (#25): no rebuild, the click's new
                    // gutter is drawn on the next frame.
                }
            }
            Screen::ConversationView(v) => {
                if i < v.messages.len() {
                    v.sel_msg = i;
                }
            }
            Screen::Inbox(ib) => {
                if let Some(v) = &mut ib.view
                    && i < v.messages.len()
                {
                    v.sel_msg = i;
                }
            }
            _ => {}
        }
    }

    /// Does this screen have a fetch in flight — i.e. does it animate a
    /// spinner that needs the event loop redrawing while it runs (#674)?
    /// Static busy text ("Sending…") does not count: nothing on screen
    /// changes until a message arrives.
    pub fn is_loading(&self) -> bool {
        match self {
            Screen::Home(h) => h.tree.loading || h.list.loading,
            Screen::ForumTree(t) => t.loading,
            Screen::ThreadList(l) => l.loading,
            Screen::ThreadView(v) => v.loading,
            Screen::Inbox(i) => {
                i.convos.loading || i.alerts.loading || i.view.as_ref().is_some_and(|v| v.loading)
            }
            Screen::ConversationView(v) => v.loading,
            Screen::Search(s) => s.loading,
            Screen::Profile(p) => p.loading,
            Screen::MediaGallery(m) => m.loading,
            Screen::Resources(r) => r.loading,
            Screen::Drafts(_) => false,
            Screen::ResourceView(r) => r.loading,
            Screen::ImageView(v) => v.loading,
            // The status row's spinner turns while an answer streams.
            Screen::AskAi(a) => a.busy,
            // The Login Waiting stage animates its "waiting for approval"
            // spinner too — but only while a flow is live.
            Screen::Login(l) => l.busy || matches!(l.stage, LoginStage::Waiting { .. }),
            Screen::Setup(_) => false,
            // The editor's "Uploading…" row has a spinner (#185).
            Screen::Compose(c) => c.uploading,
            Screen::NewConversation(_) => false,
        }
    }

    /// The site URL for whatever this screen currently has selected — what a
    /// right click (a long press on a phone terminal) opens, and the same
    /// thing `u` opens in the thread view. `None` when the payload carried
    /// no `view_url`, which is also when `u` would do nothing.
    pub fn web_url(&self) -> Option<String> {
        match self {
            Screen::Home(h) => match h.focus {
                Pane::Tree => h
                    .tree
                    .nodes
                    .get(h.tree.sel)
                    .and_then(|n| n.view_url.clone()),
                Pane::List => h
                    .list
                    .threads
                    .get(h.list.sel)
                    .and_then(|t| t.view_url.clone()),
            },
            Screen::ForumTree(t) => t.nodes.get(t.sel).and_then(|n| n.view_url.clone()),
            Screen::ThreadList(l) => l.threads.get(l.sel).and_then(|t| t.view_url.clone()),
            Screen::ThreadView(v) => v
                .posts
                .get(v.sel_post)
                .and_then(|p| p.view_url.clone())
                .or_else(|| v.thread.view_url.clone()),
            Screen::Inbox(ib) => match ib.focus {
                // With the view pane focused, "open on the site" means the
                // conversation on screen — the list may not even be drawn.
                InboxPane::View => ib
                    .view
                    .as_ref()
                    .and_then(|v| v.conversation.view_url.clone()),
                InboxPane::List => match ib.tab {
                    InboxTab::Conversations => ib
                        .convos
                        .conversations
                        .get(ib.convos.sel)
                        .and_then(|c| c.view_url.clone()),
                    InboxTab::Alerts => ib
                        .alerts
                        .alerts
                        .get(ib.alerts.sel)
                        .and_then(|a| a.alert_url.clone()),
                },
            },
            Screen::ConversationView(v) => v.conversation.view_url.clone(),
            Screen::Search(s) => s.results.get(s.sel).and_then(|h| h.view_url.clone()),
            Screen::MediaGallery(m) => match m.focus {
                MediaPane::Categories => m
                    .cat_sel
                    .checked_sub(1)
                    .and_then(|i| m.categories.get(i))
                    .and_then(|c| c.view_url.clone()),
                MediaPane::Items => m.items.get(m.sel).and_then(|m| m.view_url.clone()),
            },
            Screen::Resources(r) => r.items.get(r.sel).and_then(|r| r.view_url.clone()),
            Screen::Drafts(_) => None,
            Screen::ResourceView(r) => r.resource.as_ref().and_then(|r| r.view_url.clone()),
            Screen::ImageView(v) => v.web_url.clone(),
            Screen::AskAi(a) => Some(format!("{}/pages/ai/", a.site.origin)),
            Screen::Profile(p) => p.user.as_ref().and_then(|u| u.view_url.clone()),
            _ => None,
        }
    }

    /// Open the selected post's nth picture — the same thing a digit key
    /// does, for any ordinal: the click map names a post's 10th+ picture,
    /// which no digit reaches (#51).
    pub fn open_image(&mut self, ordinal: usize) -> Action {
        match self {
            Screen::ThreadView(s) => browse::open_post_image(s, ordinal),
            _ => Action::None,
        }
    }

    /// Give this screen's field `i` the keyboard and put the caret where the
    /// pointer is (`Hit::Field`). Screen-local field numbering, and the caret
    /// arithmetic lives beside the renderer that stamped the field's rect.
    /// The returned action — a click can be refused, like the key it mirrors
    /// (#32) — is executed by the caller, exactly as a key's would be.
    pub fn click_field(&mut self, field: usize, col: u16, row: u16) -> Action {
        match self {
            Screen::Compose(s) => {
                misc::compose_click_field(s, field, col, row);
                Action::None
            }
            Screen::NewConversation(s) => {
                social::new_conversation_click_field(s, field, col, row);
                Action::None
            }
            Screen::Search(s) => misc::search_click_field(s, field, col),
            Screen::AskAi(s) => {
                ask::click_field(s, col);
                Action::None
            }
            _ => Action::None,
        }
    }

    /// Who owns an Esc keypress.
    ///
    /// The app used to handle Esc for every screen before `on_key` ever saw
    /// it, which made three things impossible (issue #520): leaving Search's
    /// edit mode without closing the screen, a composer's own Esc arm, and —
    /// worst — it popped a *busy* composer whose post was already spawned
    /// and waiting on the write gate, so the post still landed, the screen
    /// that would have shown a failure was gone, and the error was dropped.
    pub fn esc_intent(&self) -> EscIntent {
        match self {
            // The sign-in screen is a gate, not a place: Esc must not pop it
            // onto a session-less Home stuck loading forever (issue #556).
            Screen::Login(_) => EscIntent::Blocked("Sign in first, or press q to quit."),
            // The fields own Esc: it quits, since nothing is behind this
            // screen yet (`setup_key`).
            Screen::Setup(_) => EscIntent::Screen,
            Screen::Compose(c) if c.busy || c.uploading => EscIntent::Blocked(if c.uploading {
                "Uploading\u{2026} Esc cannot cancel it \u{2014} wait for the result."
            } else {
                "Sending\u{2026} Esc cannot cancel it \u{2014} wait for the result."
            }),
            // Issue #597: `busy` now spans the create write too, so Esc is
            // blocked for the whole lifecycle — it used to pop the screen out
            // from under an in-flight `create_conversation`.
            Screen::NewConversation(n) if n.sending => EscIntent::Blocked(
                "Sending\u{2026} Esc cannot cancel it \u{2014} wait for the result.",
            ),
            Screen::NewConversation(n) if n.busy => EscIntent::Blocked(
                "Resolving recipients\u{2026} Esc cannot cancel it \u{2014} wait for the result.",
            ),
            _ if self.link_popup_open() => EscIntent::Screen,
            Screen::Compose(_) | Screen::NewConversation(_) => EscIntent::Screen,
            Screen::Search(s) if s.input_mode => EscIntent::Screen,
            // In the field Esc goes back to reading; while an answer is
            // streaming it stops it. Only an idle transcript leaves.
            Screen::AskAi(a) if a.input_mode || a.busy => EscIntent::Screen,
            _ => EscIntent::App,
        }
    }

    pub fn input_capture(&self) -> bool {
        match self {
            Screen::Login(s) => matches!(s.stage, LoginStage::Pasting { .. }),
            Screen::Setup(_) => true,
            _ => self.link_popup_open(),
        }
    }

    /// The links popup's flag, on the screens that have one. The Inbox's
    /// belongs to its conversation pane.
    fn link_popup(&self) -> Option<&bool> {
        match self {
            Screen::ThreadView(s) => Some(&s.link_popup),
            Screen::ConversationView(s) => Some(&s.link_popup),
            Screen::Inbox(ib) if ib.focus == InboxPane::View => {
                ib.view.as_ref().map(|v| &v.link_popup)
            }
            _ => None,
        }
    }

    fn link_popup_open(&self) -> bool {
        self.link_popup().is_some_and(|open| *open)
    }

    pub fn close_link_popup(&mut self) {
        match self {
            Screen::ThreadView(s) => s.link_popup = false,
            Screen::ConversationView(s) => s.link_popup = false,
            Screen::Inbox(ib) => {
                if let Some(v) = ib.view.as_mut() {
                    v.link_popup = false;
                }
            }
            _ => {}
        }
    }

    /// `g g` — the top of whatever this screen is showing. Kept out of the key
    /// handlers because the chord is resolved globally (`overlay::Prefix`), so
    /// no screen ever sees a bare `g`.
    pub fn goto_top(&mut self) {
        match self {
            Screen::Home(h) => match h.focus {
                Pane::Tree => h.tree.sel = 0,
                Pane::List => h.list.sel = 0,
            },
            Screen::ForumTree(t) => t.sel = 0,
            Screen::ThreadList(l) => l.sel = 0,
            Screen::ThreadView(v) => {
                v.scroll = 0;
                v.sel_post = 0;
            }
            Screen::Inbox(ib) => match ib.focus {
                // The view pane is a real pane with its own scroll: `g` must
                // move what is on screen, not the hidden list (issue class:
                // Home's arms route by `h.focus` for the same reason).
                InboxPane::View => {
                    if let Some(v) = &mut ib.view {
                        v.scroll = 0;
                        v.sel_msg = 0;
                    }
                }
                InboxPane::List => match ib.tab {
                    InboxTab::Conversations => ib.convos.sel = 0,
                    InboxTab::Alerts => ib.alerts.sel = 0,
                },
            },
            Screen::ConversationView(v) => {
                v.scroll = 0;
                v.sel_msg = 0;
            }
            Screen::Search(s) => s.sel = 0,
            Screen::MediaGallery(m) => match m.focus {
                MediaPane::Categories => m.cat_sel = 0,
                MediaPane::Items => {
                    m.sel = 0;
                    m.scroll = 0;
                }
            },
            Screen::Resources(r) => r.sel = 0,
            Screen::Drafts(d) => d.sel = 0,
            Screen::ResourceView(r) => r.scroll = 0,
            Screen::AskAi(a) => {
                a.scroll = 0;
                a.follow = false;
            }
            _ => {}
        }
    }

    /// `G` — the bottom. Scroll positions are clamped by the renderers (they
    /// are the only place that knows the panel height), so overshooting here
    /// is both safe and the only way to mean "the end".
    pub fn goto_bottom(&mut self) {
        match self {
            Screen::Home(h) => match h.focus {
                Pane::Tree => h.tree.sel = h.tree.nodes.len().saturating_sub(1),
                Pane::List => h.list.sel = h.list.threads.len().saturating_sub(1),
            },
            Screen::ForumTree(t) => t.sel = t.nodes.len().saturating_sub(1),
            Screen::ThreadList(l) => l.sel = l.threads.len().saturating_sub(1),
            Screen::ThreadView(v) => {
                v.scroll = v.lines.len();
                v.sel_post = v.posts.len().saturating_sub(1);
            }
            Screen::Inbox(ib) => match ib.focus {
                InboxPane::View => {
                    if let Some(v) = &mut ib.view {
                        v.scroll = v.lines.len();
                        v.sel_msg = v.messages.len().saturating_sub(1);
                    }
                }
                InboxPane::List => match ib.tab {
                    InboxTab::Conversations => {
                        ib.convos.sel = ib.convos.conversations.len().saturating_sub(1)
                    }
                    InboxTab::Alerts => ib.alerts.sel = ib.alerts.alerts.len().saturating_sub(1),
                },
            },
            Screen::ConversationView(v) => {
                v.scroll = v.lines.len();
                v.sel_msg = v.messages.len().saturating_sub(1);
            }
            Screen::Search(s) => s.sel = s.results.len().saturating_sub(1),
            Screen::MediaGallery(m) => match m.focus {
                MediaPane::Categories => m.cat_sel = m.categories.len(),
                MediaPane::Items => m.sel = m.items.len().saturating_sub(1),
            },
            Screen::Resources(r) => r.sel = r.items.len().saturating_sub(1),
            Screen::Drafts(d) => d.sel = d.rows.len().saturating_sub(1),
            Screen::ResourceView(r) => r.scroll = r.lines.len().saturating_sub(1),
            Screen::AskAi(a) => {
                a.scroll = a.lines.len();
                a.follow = true;
            }
            _ => {}
        }
    }

    /// The header of this screen's own group on the `?` keys card (the middle
    /// group, between MOVE and EVERYWHERE).
    pub fn keys_group(&self) -> &'static str {
        match self {
            Screen::Login(_) => "SIGNING IN",
            Screen::Setup(_) => "SETUP",
            Screen::Home(_) | Screen::ForumTree(_) | Screen::ThreadList(_) => "THIS LIST",
            Screen::ThreadView(_) => "THIS THREAD",
            Screen::Compose(_) | Screen::NewConversation(_) => "THIS DRAFT",
            Screen::Inbox(_) => "THIS INBOX",
            Screen::ConversationView(_) => "THIS CONVERSATION",
            Screen::Search(_) => "THIS SEARCH",
            Screen::Profile(_) => "THIS MEMBER",
            Screen::MediaGallery(_) => "THIS GALLERY",
            Screen::Resources(_) => "THESE RESOURCES",
            Screen::Drafts(_) => "THESE DRAFTS",
            Screen::ResourceView(_) => "THIS RESOURCE",
            Screen::ImageView(_) => "THIS IMAGE",
            Screen::AskAi(_) => "THIS CHAT",
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Screen::Login(_) => "Login",
            Screen::Setup(_) => "Setup",
            Screen::Home(_) => "Forums",
            Screen::ForumTree(_) => "Forums",
            Screen::ThreadList(s) => &s.title,
            Screen::ThreadView(s) => &s.thread.title,
            Screen::Compose(_) => "Compose",
            Screen::Inbox(_) => "Inbox",
            Screen::ConversationView(s) => &s.conversation.title,
            Screen::NewConversation(_) => "New Conversation",
            Screen::Search(_) => "Search",
            Screen::Profile(s) => &s.title,
            Screen::MediaGallery(_) => "Media Gallery",
            Screen::Resources(_) => "Resources",
            Screen::Drafts(_) => "Drafts",
            Screen::ResourceView(_) => "Resource",
            Screen::ImageView(_) => "Image",
            Screen::AskAi(_) => "Ask the AI",
        }
    }
}

// ---------- shared render helpers ----------

/// Map a BBCode style to a terminal style. Quote bodies dim, code goes cyan,
/// spoilers disappear until rendered deliberately elsewhere.
pub(crate) fn style_from(
    theme: &Theme,
    s: &common::bbcode::Style,
    reveal_spoilers: bool,
) -> ratatui::style::Style {
    use ratatui::style::{Color, Modifier, Style};
    let mut st = Style::new().fg(theme.text);
    if s.quote_depth > 0 {
        st = st.fg(theme.dim).add_modifier(Modifier::ITALIC);
    }
    if s.code {
        st = theme.code();
    }
    if s.spoiler && !reveal_spoilers {
        // Hidden until `x` reveals (#621): black on black hides the text on
        // every terminal, where Modifier::HIDDEN is widely unimplemented.
        st = Style::new().fg(Color::Black).bg(Color::Black);
    }
    // #702: the post's own colour. After `code`/`quote` (which set a colour
    // of their own) and before the spoiler check below, because a hidden
    // spoiler must stay black-on-black whatever colour it carries.
    if let Some(rgb) = s.color
        && !s.code
        && let Some(c) = crate::theme::quantize(theme.tier, rgb)
    {
        st = st.fg(c);
    }
    // `[FONT=monospace]` and friends: a terminal is already monospace, so
    // the only honest reading is "the author meant this as code". The code
    // foreground says that without the block background a real [CODE] gets.
    if s.mono && !s.code {
        st = st.fg(theme.code_fg);
    }
    if s.highlight {
        // XF's marker pen. Reversed rather than a fixed background: it has
        // to stay legible against whatever colour the text already carries,
        // and on every tier including mono.
        st = st.add_modifier(Modifier::REVERSED);
    }
    // A terminal cannot scale glyphs, so XF's 1-7 size scale reads as
    // emphasis: above normal is bold, below it is dim. Headings are sizes
    // the author meant structurally, so they carry both bold and the
    // accent colour the rest of the chrome uses for headings.
    if let Some(level) = s.heading {
        // XF's three levels are h2/h3/h4 — a real hierarchy, so they get
        // three weights here rather than one: the top one is underlined as
        // well as bold, the middle one keeps the accent colour, and the
        // third is bold alone.
        st = st.add_modifier(Modifier::BOLD);
        if level <= 2 && theme.tier != crate::theme::Tier::Mono && s.color.is_none() {
            st = st.fg(theme.accent);
        }
        if level == 1 {
            st = st.add_modifier(Modifier::UNDERLINED);
        }
    } else if let Some(size) = s.size {
        match size {
            1..=3 => st = st.add_modifier(Modifier::DIM),
            5..=7 => st = st.add_modifier(Modifier::BOLD),
            _ => {}
        }
    }
    if s.spoiler && !reveal_spoilers {
        // Re-applied after colour and size: a hidden spoiler is hidden
        // whatever it carries (#621).
        st = Style::new().fg(Color::Black).bg(Color::Black);
    }
    if s.bold {
        st = st.add_modifier(Modifier::BOLD);
    }
    if s.italic {
        st = st.add_modifier(Modifier::ITALIC);
    }
    if s.underline {
        st = st.add_modifier(Modifier::UNDERLINED);
    }
    if s.strikethrough {
        st = st.add_modifier(Modifier::CROSSED_OUT);
    }
    st
}

pub(crate) fn link_style(theme: &Theme) -> ratatui::style::Style {
    theme.link()
}

/// The one panel style, pre-bound to "this is the single visible panel".
/// Phase 2 introduces real two-pane layouts and will pass `focused` through.
pub(crate) fn solo_panel(
    theme: &Theme,
    g: &Glyphs,
    title: &str,
    right: Option<&str>,
    bottom: Option<&str>,
) -> ratatui::widgets::Block<'static> {
    chrome::panel(theme, g, title, true, right, bottom)
}

pub(crate) fn centered_box(area: Rect, width: u16, height: u16) -> Rect {
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect::new(x, y, width.min(area.width), height.min(area.height))
}

#[allow(dead_code)]
fn _keep_imports(u: &User, n: &Node, t: &Thread, p: &Post) {
    let _ = (u.user_id, n.node_id, t.thread_id, p.post_id);
}

#[cfg(test)]
mod row_cache_tests {
    use super::RowCache;

    /// Rows that show relative ages are keyed on the minute: the same data
    /// at the same width rebuilds when the clock moves on ("2m" -> "3m"),
    /// and not within the minute.
    #[test]
    fn row_cache_rebuilds_when_the_minute_moves() {
        let mut cache: RowCache<u8> = RowCache::default();
        cache.get(40, 7, 1000, || vec![1]);
        cache.get(40, 7, 1000, || vec![1]);
        assert_eq!(cache.rebuilds(), 1);
        cache.get(40, 7, 1001, || vec![2]);
        assert_eq!(cache.rebuilds(), 2);
        assert_eq!(cache.get(40, 7, 1001, || vec![3]), &[2]);
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;
    use crate::glyph::{ASCII, UNICODE};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    /// One of every screen, with just enough state to render.
    fn all_screens() -> Vec<Screen> {
        vec![
            login_state(),
            Screen::Home(HomeState {
                tree: ForumTreeState {
                    nodes: vec![Node {
                        node_id: 4,
                        title: "Windows News".into(),
                        node_type: "Forum".into(),
                        depth: 1,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                list: ThreadListState {
                    node_id: 4,
                    title: "Windows News".into(),
                    threads: vec![Thread {
                        thread_id: 1,
                        title: "A thread".into(),
                        prefix: Some("Windows 11".into()),
                        is_unread: true,
                        ..Default::default()
                    }],
                    page: 1,
                    last_page: 3,
                    total: 60,
                    ..Default::default()
                },
                focus: Pane::List,
                dual: false,
                ..Default::default()
            }),
            Screen::ForumTree(ForumTreeState {
                nodes: vec![Node {
                    node_id: 4,
                    title: "Windows News".into(),
                    node_type: "Forum".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            Screen::ThreadList(ThreadListState {
                node_id: 4,
                title: "Windows News".into(),
                threads: vec![Thread {
                    thread_id: 1,
                    title: "A thread".into(),
                    prefix: Some("Windows 11".into()),
                    ..Default::default()
                }],
                page: 1,
                last_page: 3,
                ..Default::default()
            }),
            Screen::ThreadView(ThreadViewState {
                thread: Thread {
                    thread_id: 1,
                    title: "A thread".into(),
                    ..Default::default()
                },
                posts: vec![Post {
                    post_id: 9,
                    username: "HItest".into(),
                    message: "hello".into(),
                    ..Default::default()
                }],
                page: 1,
                last_page: 1,
                ..Default::default()
            }),
            Screen::Compose(ComposeState {
                target: Some(ComposeTarget::ThreadReply {
                    thread_id: 1,
                    thread_title: "A thread".into(),
                }),
                body: "draft".into(),
                ..Default::default()
            }),
            Screen::Compose(ComposeState {
                target: Some(ComposeTarget::NewThread { node_id: 4 }),
                title_field: true,
                ..Default::default()
            }),
            Screen::Inbox(InboxState {
                convos: ConversationsState {
                    conversations: vec![Conversation {
                        conversation_id: 3,
                        title: "A DM".into(),
                        ..Default::default()
                    }],
                    page: 1,
                    last_page: 1,
                    total: 1,
                    ..Default::default()
                },
                alerts: AlertsState {
                    alerts: vec![Alert {
                        alert_id: 1,
                        username: "kemical".into(),
                        content_type: "post_quote".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                view: Some(ConversationViewState {
                    conversation: Conversation {
                        conversation_id: 3,
                        title: "A DM".into(),
                        ..Default::default()
                    },
                    page: 1,
                    last_page: 1,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            Screen::ConversationView(ConversationViewState {
                conversation: Conversation {
                    conversation_id: 3,
                    title: "A DM".into(),
                    ..Default::default()
                },
                page: 1,
                last_page: 1,
                ..Default::default()
            }),
            Screen::NewConversation(NewConversationState::default()),
            Screen::Search(SearchState {
                query: "edge update".into(),
                results: vec![SearchHit {
                    content_type: "thread".into(),
                    title: "A hit".into(),
                    ..Default::default()
                }],
                page: 1,
                last_page: 2,
                ..Default::default()
            }),
            Screen::MediaGallery(MediaListState {
                items: vec![MediaItem {
                    media_id: 33005,
                    title: "Registry Explained".into(),
                    username: "op".into(),
                    media_date: 1_700_000_000,
                    ..Default::default()
                }],
                page: 1,
                last_page: 4,
                total: 80,
                ..Default::default()
            }),
            Screen::Drafts(DraftsState {
                rows: vec![DraftRow {
                    key: common::drafts::DraftKey::ThreadReply(7),
                    label: "Windows 11 won't boot".into(),
                    preview: "I tried the usual things and".into(),
                    saved_at: 1_700_000_000,
                    shared: true,
                }],
                sel: 0,
                ..Default::default()
            }),
            // The empty state renders a different body, so it needs covering
            // at 20x5 too.
            Screen::Drafts(DraftsState::default()),
            Screen::Resources(ResourceListState {
                items: vec![Resource {
                    resource_id: 150883,
                    title: "Handy tool".into(),
                    tag_line: "does things".into(),
                    username: "author".into(),
                    resource_date: 1_700_000_000,
                    download_count: 42,
                    rating_avg: Some(4.5),
                    ..Default::default()
                }],
                page: 1,
                last_page: 1,
                total: 1,
                ..Default::default()
            }),
            Screen::ResourceView(ResourceViewState {
                id: 150883,
                resource: Some(Resource {
                    resource_id: 150883,
                    title: "Handy tool".into(),
                    tag_line: "does things".into(),
                    username: "author".into(),
                    version: "2.5.8".into(),
                    description: "A [B]useful[/B] tool.".into(),
                    download_count: 42,
                    rating_avg: Some(4.5),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            Screen::ImageView(ImageViewState {
                title: "Registry Explained".into(),
                meta: "op \u{b7} 3d \u{b7} 1536\u{d7}1024".into(),
                description: "A screenshot of the registry editor.".into(),
                key: Some("https://data.windowsforum.com/x.jpg".into()),
                px: Some((1536, 1024)),
                web_url: Some("https://windowsforum.com/media/x.1/".into()),
                ..Default::default()
            }),
            Screen::Profile(ProfileState {
                title: "HItest".into(),
                user: Some(User {
                    user_id: 7,
                    username: "HItest".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        ]
    }

    #[test]
    fn every_screen_supplies_hints_with_a_valid_primary() {
        for s in all_screens() {
            let h = s.hints();
            assert!(!h.keys.is_empty(), "{} has no hints", s.title());
            assert!(
                h.primary < h.keys.len(),
                "{}: primary {} is out of range",
                s.title(),
                h.primary
            );
        }
    }

    /// DESIGN.md: "below 90 columns screens supply a short hint set". The
    /// `\u{2026}` clip cuts *inside* the last word, so an 80-column key bar
    /// that still needs it is a screen missing its short set.
    #[test]
    fn every_screen_fits_its_key_bar_in_eighty_columns() {
        let theme = crate::theme::Theme::truecolor();
        for s in all_screens() {
            let h = s.hints();
            assert!(
                h.short.is_empty() || h.primary < h.short.len(),
                "{}: primary {} is out of range for the short set",
                s.title(),
                h.primary
            );
            let line = crate::chrome::key_bar(&theme, &h, 80);
            let text: String = line.spans.iter().map(|sp| sp.content.as_ref()).collect();
            assert!(
                !text.contains('\u{2026}'),
                "{} clips its key bar at 80 columns: {text}",
                s.title()
            );
            assert!(line.width() <= 80, "{}: {text}", s.title());
        }
    }

    #[test]
    fn every_screen_supplies_a_non_empty_crumb() {
        for s in all_screens() {
            assert!(
                !s.crumb().trim().is_empty(),
                "{} has an empty crumb",
                s.title()
            );
        }
    }

    /// `g g` / `G` reach every screen through the global chord, so every
    /// screen must survive them — including the ones with nothing to move.
    #[test]
    fn every_screen_survives_goto_top_and_bottom_and_names_its_keys_group() {
        for mut s in all_screens() {
            let group = s.keys_group();
            assert!(!group.is_empty(), "{} has no keys group", s.title());
            assert_eq!(
                group.to_uppercase(),
                group,
                "{}: the card's group headers are caps",
                s.title()
            );
            s.goto_bottom();
            s.goto_top();
            s.goto_bottom();
        }
        // The moves are real where there is something to move.
        let mut list = Screen::ThreadList(ThreadListState {
            threads: vec![Thread::default(), Thread::default(), Thread::default()],
            ..Default::default()
        });
        list.goto_bottom();
        assert!(matches!(&list, Screen::ThreadList(l) if l.sel == 2));
        list.goto_top();
        assert!(matches!(&list, Screen::ThreadList(l) if l.sel == 0));
    }

    /// The Inbox's `g g`/`G` and web_url must follow the focused pane, the
    /// way Home's do. With the view pane focused they used to move the
    /// hidden list selection instead — in the narrow layout the list is not
    /// even on screen, so `G` mutated invisible state while the visible
    /// conversation did not move.
    #[test]
    fn inbox_goto_and_web_url_follow_the_focused_pane() {
        let convo = |id: u32, url: &str| Conversation {
            conversation_id: id,
            view_url: Some(url.into()),
            ..Default::default()
        };
        let mut inbox = Screen::Inbox(InboxState {
            convos: ConversationsState {
                conversations: vec![convo(1, "https://wf/c.1/"), convo(2, "https://wf/c.2/")],
                ..Default::default()
            },
            view: Some(ConversationViewState {
                conversation: convo(3, "https://wf/c.3/"),
                messages: vec![
                    ConversationMessage::default(),
                    ConversationMessage::default(),
                ],
                lines: vec![
                    ratatui::text::Line::raw("one"),
                    ratatui::text::Line::raw("two"),
                ],
                ..Default::default()
            }),
            ..Default::default()
        });

        // List focus keeps the classic behaviour.
        inbox.goto_bottom();
        assert!(
            matches!(&inbox, Screen::Inbox(ib) if ib.focus == InboxPane::List && ib.convos.sel == 1),
            "list focus: G moves the list selection"
        );
        assert_eq!(
            inbox.web_url().as_deref(),
            Some("https://wf/c.2/"),
            "list focus: the URL is the selected conversation's"
        );

        // View focus: G/g g scroll the open conversation and leave the list
        // alone; the URL names the conversation on screen.
        {
            let Screen::Inbox(ib) = &mut inbox else {
                panic!("inbox")
            };
            ib.focus = InboxPane::View;
            ib.convos.sel = 0;
        }
        inbox.goto_bottom();
        {
            let Screen::Inbox(ib) = &inbox else {
                panic!("inbox")
            };
            assert_eq!(ib.convos.sel, 0, "the hidden list must not move");
            let Some(v) = &ib.view else { panic!("view") };
            assert_eq!(v.sel_msg, 1, "view focus: G selects the last message");
            assert_eq!(v.scroll, v.lines.len(), "view focus: G scrolls to the end");
        }
        assert_eq!(
            inbox.web_url().as_deref(),
            Some("https://wf/c.3/"),
            "view focus: the URL is the viewed conversation's"
        );
        inbox.goto_top();
        {
            let Screen::Inbox(ib) = &inbox else {
                panic!("inbox")
            };
            let Some(v) = &ib.view else { panic!("view") };
            assert_eq!(
                (v.sel_msg, v.scroll),
                (0, 0),
                "view focus: g g returns to the top"
            );
        }
    }

    #[test]
    fn media_gallery_navigation_and_web_url_follow_the_focused_pane() {
        let category = |id: u32, url: &str| MediaCategory {
            category_id: id,
            title: format!("Category {id}"),
            view_url: Some(url.into()),
            ..Default::default()
        };
        let item = |id: u32, url: &str| MediaItem {
            media_id: id,
            title: format!("Media {id}"),
            view_url: Some(url.into()),
            ..Default::default()
        };
        let mut gallery = Screen::MediaGallery(MediaListState {
            categories: vec![
                category(1, "https://wf/media-categories/1/"),
                category(2, "https://wf/media-categories/2/"),
            ],
            items: vec![item(9, "https://wf/media/9/")],
            focus: MediaPane::Categories,
            ..Default::default()
        });

        gallery.goto_bottom();
        assert!(matches!(
            &gallery,
            Screen::MediaGallery(m) if m.cat_sel == 2 && m.sel == 0
        ));
        assert_eq!(
            gallery.web_url().as_deref(),
            Some("https://wf/media-categories/2/")
        );

        gallery.goto_top();
        assert!(matches!(&gallery, Screen::MediaGallery(m) if m.cat_sel == 0));
        assert_eq!(gallery.web_url(), None, "All media has no category URL");

        if let Screen::MediaGallery(m) = &mut gallery {
            m.focus = MediaPane::Items;
        }
        gallery.goto_bottom();
        assert!(matches!(
            &gallery,
            Screen::MediaGallery(m) if m.sel == 0 && m.cat_sel == 0
        ));
        assert_eq!(gallery.web_url().as_deref(), Some("https://wf/media/9/"));
    }

    /// A key-bar label's literal key(s), or `None` for a label with no
    /// single key to press: a compound/movement pair (`j/k`, `n/N`, `[/]`,
    /// `1/2/3`, `1-9`, ...) or `Tab`, which is a within-screen focus/field
    /// switch that deliberately returns `Action::None` everywhere (its own
    /// screens pin that directly, e.g.
    /// `social::tab_key_switches_tabs_from_the_list_and_returns_from_the_view`).
    fn key_for_label(label: &str) -> Option<KeyEvent> {
        match label {
            "j/k" | "h/l" | "n/N" | "[/]" | "[ ]" | "1/2" | "1/2/3" | "Tab" => None,
            _ if label.starts_with("1-") => None,
            "Enter" => Some(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            "Esc" => Some(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            _ if label.len() == 2 && label.starts_with('^') => Some(KeyEvent::new(
                KeyCode::Char(label.chars().nth(1).unwrap().to_ascii_lowercase()),
                KeyModifiers::CONTROL,
            )),
            _ if label.chars().count() == 1 => Some(KeyEvent::new(
                label.chars().next().map(KeyCode::Char).unwrap(),
                KeyModifiers::NONE,
            )),
            _ => None,
        }
    }

    /// Issue #561: `q` was advertised on the Login key bar but `login_key`
    /// never handled it, so it silently did nothing. Rather than pin that
    /// one key, press every key each screen's own key bar advertises and
    /// check the dispatch actually does something — the same class of bug
    /// (a hint promising a key its screen's `on_key` never handles) can
    /// recur for any other cap.
    ///
    /// Each screen below is built with just enough state for its non-skipped
    /// keys to produce a real `Action`. A key is skipped, with a reason,
    /// only when it is: compound/movement (`key_for_label` returns `None`),
    /// routed by `App::handle_key`'s global nav before `Screen::on_key` ever
    /// sees it (`c`/`a`/`s`/`/`/`g`/`?`), or a deliberate screen-internal
    /// toggle with no `Action` of its own (documented inline at the arm that
    /// handles it, e.g. `w`/`o` in `thread_view_key`, `^O` in `compose_key`).
    #[test]
    fn every_advertised_key_dispatches_to_something() {
        // Global keys `App::handle_key` intercepts before a screen's
        // `on_key` ever runs (app.rs's `c`/`a`/`s`//`` block and the `g`/`?`
        // arms) — a screen's own dispatch has nothing to check for these.
        const GLOBAL_NAV: &[&str] = &["c", "a", "s", "/", "g", "?"];

        struct Case {
            name: &'static str,
            // A factory rather than one instance: pressing an earlier key
            // (e.g. Compose's `^S`) mutates state (`busy = true`) that would
            // make a later key's check spurious if the screen were shared,
            // so every key gets its own fresh instance.
            factory: fn() -> Screen,
            /// Extra labels to skip on top of `GLOBAL_NAV`, each with the
            /// reason inlined at its call site below.
            skip: &'static [&'static str],
        }

        fn login_waiting() -> Screen {
            let login = LoginState {
                stage: LoginStage::Waiting {
                    mode: LoginMode::TuiLink,
                },
                url: "https://windowsforum.com/tui-start/abc123".into(),
                ..Default::default()
            };
            Screen::Login(login)
        }

        let cases = vec![
            Case {
                name: "Login",
                factory: login_waiting,
                skip: &[],
            },
            Case {
                name: "Home",
                factory: || {
                    Screen::Home(HomeState {
                        tree: ForumTreeState {
                            nodes: vec![Node {
                                node_id: 4,
                                title: "Windows News".into(),
                                node_type: "Forum".into(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        list: ThreadListState {
                            node_id: 4,
                            title: "Windows News".into(),
                            threads: vec![Thread {
                                thread_id: 1,
                                title: "A thread".into(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        focus: Pane::List,
                        ..Default::default()
                    })
                },
                // `j/k` is a compound label; `Tab` switches panes in place.
                skip: &["j/k", "Tab"],
            },
            Case {
                name: "ForumTree",
                factory: || {
                    Screen::ForumTree(ForumTreeState {
                        nodes: vec![Node {
                            node_id: 4,
                            title: "Windows News".into(),
                            node_type: "Forum".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                },
                skip: &["j/k", "h/l", "1/2/3"],
            },
            Case {
                name: "ThreadList",
                factory: || {
                    Screen::ThreadList(ThreadListState {
                        node_id: 4,
                        title: "Windows News".into(),
                        threads: vec![Thread {
                            thread_id: 1,
                            title: "A thread".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                },
                skip: &["j/k", "[/]"],
            },
            Case {
                name: "ThreadView",
                factory: || {
                    Screen::ThreadView(ThreadViewState {
                        thread: Thread {
                            thread_id: 1,
                            title: "A thread".into(),
                            view_url: Some("https://windowsforum.com/threads/1/".into()),
                            ..Default::default()
                        },
                        posts: vec![Post {
                            post_id: 9,
                            username: "HItest".into(),
                            message: "hello".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                },
                skip: &[
                    "j/k", "n/N", "1-9",
                    // `x` only flips `reveal_spoilers` — screen state, no
                    // `Action` (pinned directly by the spoiler-reveal test).
                    "x",
                    // `o` (links) opens a local popup overlay — a screen
                    // state change, not an `Action` — so it too always
                    // returns `Action::None` by design.
                    "o",
                ],
            },
            Case {
                name: "ThreadView (links popup)",
                factory: || {
                    Screen::ThreadView(ThreadViewState {
                        thread: Thread {
                            thread_id: 1,
                            title: "A thread".into(),
                            view_url: Some("https://windowsforum.com/threads/1/".into()),
                            ..Default::default()
                        },
                        posts: vec![Post {
                            post_id: 9,
                            username: "HItest".into(),
                            message: "hello".into(),
                            ..Default::default()
                        }],
                        links: vec!["https://windowsforum.com/threads/1/".into()],
                        link_popup: true,
                        ..Default::default()
                    })
                },
                skip: &["j/k", "Esc"],
            },
            Case {
                name: "Compose",
                factory: || {
                    Screen::Compose(ComposeState {
                        target: Some(ComposeTarget::ThreadReply {
                            thread_id: 1,
                            thread_title: "A thread".into(),
                        }),
                        body: "draft".into(),
                        ..Default::default()
                    })
                },
                skip: &[
                    // `^F` opens the file prompt: screen state, no Action (#709).
                    "^F", "Tab",
                    // `^O` only flips the narrow-layout preview toggle —
                    // screen state, no `Action` (see its arm in
                    // `compose_key`).
                    "^O",
                    // No `^A` entry to skip here any more (issue #577):
                    // `compose_hints` used to advertise `^A attach` while
                    // `Ctrl+A` actually falls through to the readline
                    // `move_home` binding in both fields (attachment upload
                    // is implemented in `common` but not wired into compose
                    // — CLAUDE.md "Known gaps") — an advertised key doing
                    // something else with no notice. The cap was dropped
                    // from both hint sets instead of adding it to this skip
                    // list, so this loop no longer sees it at all; pinned
                    // directly by
                    // `misc::tests::compose_hints_never_advertise_attach_and_ctrl_a_still_moves_home`.
                ],
            },
            Case {
                name: "Inbox",
                factory: || {
                    Screen::Inbox(InboxState {
                        convos: ConversationsState {
                            conversations: vec![Conversation {
                                conversation_id: 3,
                                title: "A DM".into(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        alerts: AlertsState {
                            alerts: vec![Alert {
                                alert_id: 1,
                                username: "kemical".into(),
                                content_type: "post_quote".into(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        view: Some(ConversationViewState {
                            conversation: Conversation {
                                conversation_id: 3,
                                title: "A DM".into(),
                                ..Default::default()
                            },
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                },
                skip: &[
                    "Tab",
                    // The List pane's own `on_key` has no `Esc` arm at all
                    // (only `q`/`h`/`Left` pop); "back" for `Esc` is
                    // delivered entirely by `App::handle_key`'s
                    // `EscIntent::App` handling (it pops the screen before
                    // `Screen::on_key` is ever called for it), so there is
                    // nothing for this screen-level dispatch check to see.
                    "Esc",
                ],
            },
            Case {
                // The state `open_inbox` lands in on a narrow terminal or
                // the Alerts tab: no view pane, so `r reply` must not be
                // advertised at all (it used to be a silent no-op there).
                name: "Inbox (no view pane)",
                factory: || {
                    Screen::Inbox(InboxState {
                        convos: ConversationsState {
                            conversations: vec![Conversation {
                                conversation_id: 3,
                                title: "A DM".into(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        alerts: AlertsState {
                            alerts: vec![Alert {
                                alert_id: 1,
                                username: "kemical".into(),
                                content_type: "post_quote".into(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        view: None,
                        ..Default::default()
                    })
                },
                skip: &["Tab", "Esc"],
            },
            Case {
                // The Media Gallery catalog: with items present Enter/o open
                // the selected media page; R refreshes.
                name: "MediaGallery",
                factory: || {
                    Screen::MediaGallery(MediaListState {
                        items: vec![MediaItem {
                            media_id: 33005,
                            title: "Registry Explained".into(),
                            username: "op".into(),
                            view_url: Some("https://windowsforum.com/media/registry.33005/".into()),
                            ..Default::default()
                        }],
                        page: 1,
                        last_page: 2,
                        ..Default::default()
                    })
                },
                skip: &["Esc"],
            },
            Case {
                // The Resource Manager catalog: same shape, resources carry
                // tag lines and download counts.
                name: "Drafts",
                factory: || {
                    Screen::Drafts(DraftsState {
                        rows: vec![DraftRow {
                            key: common::drafts::DraftKey::ThreadReply(7),
                            label: "A thread".into(),
                            preview: "half a reply".into(),
                            saved_at: 1_700_000_000,
                            shared: true,
                        }],
                        sel: 0,
                        ..Default::default()
                    })
                },
                // Esc is the app's (pop the screen), like every other
                // pushable list here.
                skip: &["Esc"],
            },
            Case {
                name: "Resources",
                factory: || {
                    Screen::Resources(ResourceListState {
                        items: vec![Resource {
                            resource_id: 150883,
                            title: "Handy tool".into(),
                            tag_line: "does things".into(),
                            username: "author".into(),
                            view_url: Some(
                                "https://windowsforum.com/resources/handy.150883/".into(),
                            ),
                            ..Default::default()
                        }],
                        page: 1,
                        last_page: 1,
                        ..Default::default()
                    })
                },
                skip: &["Esc"],
            },
            Case {
                // `end_session` and every first run land here: Enter begins
                // sign-in, q quits — both worked, and this pins them so a
                // hint change cannot silently advertise a dead key (#658).
                name: "Login (Idle)",
                factory: || Screen::Login(LoginState::default()),
                skip: &[],
            },
            Case {
                // A stock site: the loopback listener is up and `p` opens
                // the paste field — screen state, no `Action`.
                name: "Login (Waiting, loopback)",
                factory: || {
                    Screen::Login(LoginState {
                        stage: LoginStage::Waiting {
                            mode: LoginMode::Loopback,
                        },
                        url: "http://127.0.0.1:1/oauth2/authorize?x=y".into(),
                        ..Default::default()
                    })
                },
                skip: &["p"],
            },
            Case {
                // The generic edition's first run: Enter on the last field
                // (and ^S anywhere) submits, Tab is a field switch, Esc
                // quits, ^Y pastes.
                name: "Setup",
                factory: || {
                    Screen::Setup(setup::SetupState {
                        origin: "https://forum.example.com".into(),
                        client_id: "abc".into(),
                        name: "Example".into(),
                        field: 2,
                        ..Default::default()
                    })
                },
                skip: &["Tab"],
            },
            Case {
                // The paste field owns the keyboard: Enter submits what was
                // pasted, Esc closes the field (screen state).
                name: "Login (Pasting)",
                factory: || {
                    Screen::Login(LoginState {
                        stage: LoginStage::Pasting {
                            mode: LoginMode::Paste,
                        },
                        url: "http://127.0.0.1:1/oauth2/authorize?x=y".into(),
                        paste: "http://127.0.0.1/callback?code=abc&state=st".into(),
                        paste_cursor: 0,
                        ..Default::default()
                    })
                },
                skip: &["Esc"],
            },
            Case {
                // #715: a composer that opened onto a recovered draft
                // advertises `^X` to discard it, and only then — so the cap
                // needs its own state here or nothing would ever press it.
                name: "Compose (resumed draft)",
                factory: || {
                    Screen::Compose(ComposeState {
                        target: Some(ComposeTarget::ThreadReply {
                            thread_id: 1,
                            thread_title: "A thread".into(),
                        }),
                        body: "recovered words".into(),
                        resumed: true,
                        ..Default::default()
                    })
                },
                skip: &["^F", "Tab", "^O", "^Y"],
            },
            Case {
                // The new-thread flow: `Tab` switches fields and `^O`/`^Y`
                // are screen-state toggles (no `Action`), like the
                // ThreadReply compose; `^S` with a non-empty draft submits.
                name: "Compose (new thread)",
                factory: || {
                    Screen::Compose(ComposeState {
                        target: Some(ComposeTarget::NewThread { node_id: 4 }),
                        title: "A title".into(),
                        body: "A body".into(),
                        title_field: true,
                        ..Default::default()
                    })
                },
                // `^F` opens the file prompt — screen state, no `Action` of
                // its own, like `^O`'s preview toggle (#709).
                skip: &["Tab", "^O", "^Y", "^F"],
            },
            Case {
                // The view pane focused (#605's state): `r` replies and `p`
                // opens the open message's author — the bar's keys must work
                // from this pane, not just the list's.
                name: "Inbox (view focused)",
                factory: || {
                    Screen::Inbox(InboxState {
                        focus: InboxPane::View,
                        view: Some(ConversationViewState {
                            conversation: Conversation {
                                conversation_id: 3,
                                title: "A DM".into(),
                                username: "kemical".into(),
                                ..Default::default()
                            },
                            messages: vec![ConversationMessage {
                                message_id: 1,
                                user_id: 7,
                                username: "kemical".into(),
                                ..Default::default()
                            }],
                            lines: vec![ratatui::text::Line::raw("hello")],
                            msg_line_offsets: vec![0],
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                },
                skip: &["Tab", "Esc", "x"],
            },
            Case {
                // The Alerts tab: Enter/m mark read, `n` starts a message,
                // `R` refreshes — and `r` is hidden (no view pane; see
                // "Inbox (no view pane)").
                name: "Inbox (Alerts tab)",
                factory: || {
                    Screen::Inbox(InboxState {
                        tab: InboxTab::Alerts,
                        alerts: AlertsState {
                            alerts: vec![Alert {
                                alert_id: 1,
                                username: "kemical".into(),
                                content_type: "post_quote".into(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        view: None,
                        ..Default::default()
                    })
                },
                skip: &["Tab", "Esc"],
            },
            Case {
                // Typing in the query field: only the editor's own keys are
                // advertised (the browse-mode caps type text there).
                name: "Search (input mode)",
                factory: || {
                    Screen::Search(SearchState {
                        query: "edge".into(),
                        input_mode: true,
                        ..Default::default()
                    })
                },
                // `Esc` leaves edit mode — screen state, no `Action`.
                skip: &["Esc"],
            },
            Case {
                // A member's content list (profile `t`/`p`): `t` flips
                // threads/posts through search_member; with no results,
                // "Enter open" is not advertised at all.
                name: "Search (member mode)",
                factory: || {
                    Screen::Search(SearchState {
                        query: "by: kemical (thread)".into(),
                        member: Some((42, "thread".into())),
                        content_type: 1,
                        ..Default::default()
                    })
                },
                // `Esc` pops; `i` clears the label and flips into query edit
                // — screen state, no `Action`.
                skip: &["Esc", "i"],
            },
            Case {
                name: "ConversationView",
                factory: || {
                    Screen::ConversationView(ConversationViewState {
                        conversation: Conversation {
                            conversation_id: 3,
                            title: "A DM".into(),
                            username: "HItest".into(),
                            ..Default::default()
                        },
                        messages: vec![ConversationMessage {
                            message_id: 1,
                            user_id: 7,
                            username: "kemical".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                },
                skip: &[
                    "j/k", "n/N", "[/]",
                    // `x` only flips `reveal_spoilers` — screen state, no
                    // `Action` (pinned by the social spoiler-reveal test).
                    "x",
                ],
            },
            Case {
                name: "NewConversation",
                factory: || {
                    Screen::NewConversation(NewConversationState {
                        field: 2,
                        recipients: "kemical".into(),
                        title: "hi".into(),
                        body: "hello".into(),
                        ..Default::default()
                    })
                },
                skip: &["Tab"],
            },
            // While a write is in flight (the write gate's wait plus the
            // request, up to minutes) the composers accept no key, so their
            // bars must not advertise any: `^S`, `^O`, `^F`, `^Y` and `Tab`
            // all stayed up and did nothing.
            Case {
                name: "Compose (sending)",
                factory: || {
                    Screen::Compose(ComposeState {
                        target: Some(ComposeTarget::ThreadReply {
                            thread_id: 1,
                            thread_title: "A thread".into(),
                        }),
                        body: "draft".into(),
                        busy: true,
                        ..Default::default()
                    })
                },
                skip: &[],
            },
            Case {
                name: "NewConversation (sending)",
                factory: || {
                    Screen::NewConversation(NewConversationState {
                        field: 2,
                        recipients: "kemical".into(),
                        title: "hi".into(),
                        body: "hello".into(),
                        busy: true,
                        sending: true,
                        ..Default::default()
                    })
                },
                skip: &[],
            },
            Case {
                name: "Search",
                factory: || {
                    Screen::Search(SearchState {
                        query: "edge update".into(),
                        results: vec![SearchHit {
                            content_type: "thread".into(),
                            content_id: 1,
                            title: "A hit".into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                },
                skip: &[
                    "[ ]",
                    // `i` only flips into query-edit mode — screen state,
                    // no `Action` (see its arm in `search_key`).
                    "i",
                ],
            },
            Case {
                // The resource page: j/k scroll (no Action), d downloads,
                // o opens the site, R refetches.
                name: "ResourceView",
                factory: || {
                    Screen::ResourceView(ResourceViewState {
                        id: 1,
                        resource: Some(Resource {
                            resource_id: 1,
                            title: "Handy tool".into(),
                            view_url: Some("https://windowsforum.com/resources/x.1/".into()),
                            current_download_url: Some(
                                "https://windowsforum.com/resources/x.1/download".into(),
                            ),
                            ..Default::default()
                        }),
                        lines: vec![ratatui::text::Line::raw("body")],
                        ..Default::default()
                    })
                },
                // `j/k` is a compound label, and scrolling is screen state
                // with no `Action` of its own.
                skip: &["j/k", "Esc"],
            },
            Case {
                name: "ImageView",
                factory: || {
                    Screen::ImageView(ImageViewState {
                        title: "A picture".into(),
                        key: Some("https://data.windowsforum.com/x.jpg".into()),
                        web_url: Some("https://windowsforum.com/media/x.1/".into()),
                        ..Default::default()
                    })
                },
                skip: &["Esc"],
            },
            Case {
                // Typing: Enter asks, ^N starts over.
                name: "AskAi (typing)",
                factory: || {
                    Screen::AskAi(AskAiState {
                        input: "why is my pc slow".into(),
                        cursor: 17,
                        input_mode: true,
                        ..Default::default()
                    })
                },
                // `Esc` only leaves the field for the transcript — screen
                // state, no `Action` (see `ask::input_key`).
                skip: &["Esc"],
            },
            Case {
                name: "AskAi (reading)",
                factory: || {
                    Screen::AskAi(AskAiState {
                        turns: vec![AskTurn {
                            question: "q".into(),
                            answer: "See [x](https://windowsforum.com/threads/1/)".into(),
                            state: AskTurnState::Done,
                            ..Default::default()
                        }],
                        view_height: 10,
                        sections: vec![AskSection {
                            links: vec!["https://windowsforum.com/threads/1/".into()],
                            ..Default::default()
                        }],
                        ..Default::default()
                    })
                },
                // `i` only moves the keyboard into the field; `Esc` on an
                // idle transcript is the app's pop (`esc_intent` is `App`).
                skip: &["i", "j/k", "Esc"],
            },
            Case {
                name: "Profile",
                factory: || {
                    Screen::Profile(ProfileState {
                        title: "HItest".into(),
                        user: Some(User {
                            user_id: 7,
                            username: "HItest".into(),
                            view_url: Some("https://windowsforum.com/members/hitest.7/".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                },
                skip: &[],
            },
        ];

        for Case {
            name,
            factory,
            skip,
        } in cases
        {
            let hints = factory().hints();
            for (label, _desc) in &hints.keys {
                if GLOBAL_NAV.contains(label) || skip.contains(label) {
                    continue;
                }
                let Some(key) = key_for_label(label) else {
                    continue;
                };
                // A fresh instance per key: pressing an earlier one may have
                // mutated state (e.g. Compose's `^S` sets `busy = true`,
                // which makes every later key return `Action::None`) that
                // would make this check spurious if screens were shared.
                let mut screen = factory();
                let action = screen.on_key(key);
                assert!(
                    !matches!(action, Action::None),
                    "{name}: advertised key {label:?} dispatched to nothing"
                );
            }
        }
    }

    /// Renders every screen headless. This catches panics from arithmetic on
    /// small areas and from layout constraints that no longer fit.
    #[test]
    fn every_screen_renders_at_wide_and_tiny_sizes_in_both_glyph_sets() {
        for (w, h) in [(120u16, 36u16), (80, 24), (40, 10), (20, 5)] {
            for theme in [Theme::truecolor(), Theme::ansi16(), Theme::mono()] {
                for g in [&UNICODE, &ASCII] {
                    let mut term = Terminal::new(TestBackend::new(w, h)).expect("test terminal");
                    for mut s in all_screens() {
                        term.draw(|f| {
                            let area = f.area();
                            s.render(f, area, &theme, g, &mut crate::hit::HitMap::default());
                        })
                        .expect("render");
                    }
                }
            }
        }
    }
}
