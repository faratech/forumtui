//! Browsing screens: Home (Forums + thread list), the standalone forum tree
//! and thread list, and the thread view.
//!
//! The column arithmetic in this file is the DESIGN.md "Row grammar" and is
//! pinned by unit tests against the reference artboards. Changing a width here
//! changes what the reference renders promise, so change the tests with it.

use std::borrow::Cow;
use std::hash::{Hash, Hasher};

use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{List, ListItem, ListState, Paragraph};

use common::bbcode::{self, Chunk};
use common::models::{ContentState, Node, Post, Thread};
use common::site::SiteConfig;

use super::{
    Action, ForumTreeState, HomeState, Pane, ThreadListState, ThreadViewState, link_style,
    style_from,
};
use crate::chrome::{self, Hints};
use crate::glyph::Glyphs;
use crate::hit::{Hit, HitMap, HitPane};
use crate::images::{self, Slot};
use crate::theme::{Theme, fmt_age};

/// The Home-screen keys for a site's quick destinations (`site.quick`), in
/// order. `&'static str` because a click on the row presses exactly that key
/// (`Hit::Key`) and a key bar cap is a static label; a site may declare at
/// most `site::MAX_QUICK` of them, which is this array's length.
pub(crate) const QUICK_DIGITS: [&str; common::site::MAX_QUICK] =
    ["1", "2", "3", "4", "5", "6", "7", "8", "9"];

/// The quick destination a digit key names, if the site has that many.
pub(crate) fn quick_for_digit(site: &SiteConfig, c: char) -> Option<&common::site::QuickNode> {
    let i = c.to_digit(10)? as usize;
    (1..=site.quick.len())
        .contains(&i)
        .then(|| &site.quick[i - 1])
}

/// Both panes fit side by side from here up (DESIGN.md). Below it Home renders
/// whichever half has focus, and Enter pushes a screen as it always did.
const DUAL_PANE_MIN_COLS: u16 = 110;
/// Width of the Forums pane in the two-pane layout.
const TREE_PANE_COLS: u16 = 37;

// ================= row grammar =================

/// The two thread-row layouts of DESIGN.md. `Wide` is the ≥ 90-column form
/// with a column-header row; `Narrow` drops the header and squeezes the author
/// and reply columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Grammar {
    Wide,
    Narrow,
}

impl Grammar {
    /// The unread mark, the type glyph and the spaces around them: `" ● ? "`.
    const LEAD: usize = 5;
    /// The `Active` column is 6 in both forms — `fmt_age` is capped to match.
    const AGE: usize = 6;

    /// DESIGN.md keys this off the *terminal* width, not the panel's: the
    /// two-pane Home at 120 columns uses the wide grammar in an 81-cell panel
    /// (see the Main artboard), which a panel-width rule would get wrong.
    pub(crate) fn for_width(width: u16) -> Grammar {
        if width >= 90 {
            Grammar::Wide
        } else {
            Grammar::Narrow
        }
    }

    const fn author(self) -> usize {
        match self {
            Grammar::Wide => 12,
            Grammar::Narrow => 9,
        }
    }

    const fn replies(self) -> usize {
        match self {
            Grammar::Wide => 7,
            Grammar::Narrow => 4,
        }
    }

    /// Gap between the three right-hand columns. The gap *before* the author
    /// is always 2, which is what separates the ragged title from the block.
    const fn gap(self) -> usize {
        match self {
            Grammar::Wide => 2,
            Grammar::Narrow => 1,
        }
    }

    /// Everything a row spends outside the title field.
    pub(crate) const fn fixed(self) -> usize {
        Self::LEAD + 2 + self.author() + self.gap() + self.replies() + self.gap() + Self::AGE + 1
    }

    /// Cells left for the title (including its inline prefix chip).
    pub(crate) fn title_width(self, inner: usize) -> usize {
        inner.saturating_sub(self.fixed())
    }
}

/// Right-align `s` in `w` cells, clipping from the left if it cannot fit.
///
/// Measured in terminal cells, not chars: a CJK/emoji author name or column
/// value is 2 cells per character, so skipping by char count under-clips it
/// and the column overflows (issue #511).
fn rj(s: &str, w: usize) -> String {
    let n = cell_width(s);
    if n >= w {
        // Keep the trailing `w` cells. Cut on grapheme clusters, not chars:
        // per-char widths do not add up to the string width the buffer bills
        // for an emoji presentation sequence (issue #595).
        return chrome::take_cells_end(s, w);
    }
    format!("{}{s}", " ".repeat(w - n))
}

/// Left-align `s` in `w` cells, clipping with `…`.
fn lj(s: &str, w: usize) -> String {
    let t = truncate(s, w);
    let n = cell_width(&t);
    format!("{t}{}", " ".repeat(w.saturating_sub(n)))
}

/// The dim column-header row above a wide thread list.
pub(crate) fn thread_list_header(theme: &Theme, gram: Grammar, inner: usize) -> Line<'static> {
    let tw = gram.title_width(inner);
    let text = format!(
        "{}{}  {}{}{}{}{} ",
        " ".repeat(Grammar::LEAD),
        lj("Thread", tw),
        lj("Started by", gram.author()),
        " ".repeat(gram.gap()),
        rj("Replies", gram.replies()),
        " ".repeat(gram.gap()),
        rj("Active", Grammar::AGE),
    );
    Line::from(Span::styled(text, theme.dim()))
}

/// What the list panel's row cache keys on (#23): a hash pass over every
/// thread — no allocation, an order of magnitude cheaper than the formatting
/// it guards. `Thread`'s `Hash` covers exactly the fields the rows render;
/// if `thread_row` starts reading a new field, that field must join the hash
/// (see the `impl Hash for Thread` note in `common/src/models.rs`).
fn threads_fingerprint(threads: &[Thread]) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    for t in threads {
        t.hash(&mut h);
    }
    h.finish()
}

/// One thread row, exactly `inner` cells wide so the selection band covers the
/// whole panel.
pub(crate) fn thread_row(
    t: &Thread,
    theme: &Theme,
    g: &Glyphs,
    site: &SiteConfig,
    gram: Grammar,
    inner: usize,
) -> Line<'static> {
    let (type_glyph, type_style) = type_mark(t, theme, g);
    let state = t.state();
    // #704: a moderator sees deleted and awaiting-approval threads in the
    // same list as visible ones, so the row has to say which is which — the
    // struck-through title is the part the eye catches before any label.
    let title_style = match state {
        ContentState::Deleted => theme.dim().add_modifier(Modifier::CROSSED_OUT),
        ContentState::Moderated => theme.base().add_modifier(Modifier::ITALIC),
        ContentState::Visible if t.is_unread => theme.base().add_modifier(Modifier::BOLD),
        ContentState::Visible => theme.base(),
    };

    let tw = gram.title_width(inner);
    if tw < 4 {
        // No room for the metadata block: the title is the only thing worth
        // showing, and a row must never be wider than its panel.
        return Line::from(clip_to(
            vec![Span::styled(format!(" {}", t.title.clone()), title_style)],
            inner,
        ));
    }

    let mut spans = vec![
        Span::raw(" "),
        if t.is_unread {
            Span::styled(g.unread.to_string(), Style::new().fg(theme.accent))
        } else {
            Span::raw(" ")
        },
        Span::raw(" "),
        Span::styled(type_glyph.to_string(), type_style),
        Span::raw(" "),
    ];

    // Title field: the prefix chip is *inside* it, so a long prefix costs
    // title cells rather than shifting the right-hand columns.
    let mut used = 0usize;
    // The state chip comes first, ahead of the prefix: what a moderator
    // needs to know about a deleted thread is that it is deleted.
    if let Some(label) = state.label() {
        let chip = Span::styled(
            format!(" {label} "),
            Style::new()
                .fg(theme.error)
                .add_modifier(Modifier::REVERSED),
        );
        let w = chip.width();
        if w + 4 < tw {
            spans.push(chip);
            spans.push(Span::raw(" "));
            used += w + 1;
        }
    }
    if let Some(prefix) = &t.prefix
        && !prefix.trim().is_empty()
    {
        let chip = chrome::chip(theme, &chrome::short_prefix(prefix, &site.prefix_strip));
        let cw = chip.width();
        if used + cw + 4 <= tw {
            spans.push(chip);
            spans.push(Span::raw(" "));
            used += cw + 1;
        }
    }
    let title = truncate(&t.title, tw.saturating_sub(used));
    let tlen = cell_width(&title);
    spans.push(Span::styled(title, title_style));
    // Saturating on purpose: a future measure mismatch must clip the row, not
    // panic inside `draw` (subtract-with-overflow in debug, a `repeat` capacity
    // overflow in release — issue #595).
    spans.push(Span::raw(" ".repeat(tw.saturating_sub(used + tlen))));

    spans.push(Span::raw("  "));
    spans.push(chrome::username_span(
        theme,
        &lj(&t.username, gram.author()),
        t.author_banned(),
        theme.dim(),
    ));
    spans.push(Span::raw(" ".repeat(gram.gap())));
    spans.push(Span::styled(
        rj(&t.reply_count.to_string(), gram.replies()),
        theme.base(),
    ));
    spans.push(Span::raw(" ".repeat(gram.gap())));
    spans.push(Span::styled(
        rj(&fmt_age(t.last_post_date.max(t.post_date)), Grammar::AGE),
        theme.dim(),
    ));
    spans.push(Span::raw(" "));
    Line::from(spans)
}

/// The single-cell type column: `»` sticky, `✓` solved, `?` open question,
/// `▪` article, `▌` suggestion, `▲` poll, `⊘` closed, blank for a plain
/// open discussion.
fn type_mark(t: &Thread, theme: &Theme, g: &Glyphs) -> (&'static str, Style) {
    if t.sticky {
        (g.sticky, Style::new().fg(theme.accent))
    } else if t.has_solution() {
        (g.solved, Style::new().fg(theme.ok))
    } else if t.is_question() {
        (g.question, Style::new().fg(theme.warn))
    } else if t.is_article() {
        (g.article, Style::new().fg(theme.chrome_bg))
    } else if t.is_suggestion() {
        (g.heading, Style::new().fg(theme.accent))
    } else if t.is_poll() {
        (g.vote, Style::new().fg(theme.accent))
    } else if !t.discussion_open {
        (g.locked, theme.dim())
    } else {
        (" ", theme.dim())
    }
}

// ================= Forums panel =================

/// A rendered Forums-panel row, and which `nodes` entry (if any) it stands for.
struct TreeRow {
    line: Line<'static>,
    node: Option<usize>,
    /// The QUICK rows stand for a key, not for a node.
    key: Option<&'static str>,
}

/// The QUICK block: `L` (Latest, every site) then the site's own quick
/// destinations under their digits — the keys that skip the tree entirely.
/// The key is `&'static str` because a click on the row presses exactly it
/// (`Hit::Key`), through `handle_key`, rather than duplicating what it does.
fn quick_rows(site: &SiteConfig) -> Vec<(&'static str, String)> {
    let mut rows = vec![("L", "Latest posts".to_string())];
    // Ask the AI sits with the other places to go, where the site has it.
    if site.features.ask_ai {
        rows.push(("A", "Ask the AI".to_string()));
    }
    rows.extend(
        site.quick
            .iter()
            .zip(QUICK_DIGITS)
            .map(|(q, d)| (d, q.label.clone())),
    );
    rows
}

fn forum_rows(
    s: &ForumTreeState,
    current: u32,
    theme: &Theme,
    g: &Glyphs,
    width: usize,
) -> Vec<TreeRow> {
    let quick = quick_rows(&s.site);
    let mut rows: Vec<TreeRow> = Vec::with_capacity(s.nodes.len() + quick.len() + 2);
    let plain = |line: Line<'static>| TreeRow {
        line,
        node: None,
        key: None,
    };

    rows.push(plain(Line::from(Span::styled(
        " QUICK".to_string(),
        theme.dim().add_modifier(Modifier::BOLD),
    ))));
    for (key, label) in quick {
        rows.push(TreeRow {
            line: Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    key.to_string(),
                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {label}"), theme.base()),
            ]),
            node: None,
            key: Some(key),
        });
    }
    rows.push(plain(Line::from(Span::raw(""))));

    for (i, n) in s.nodes.iter().enumerate() {
        let is_current = n.node_id == current && n.node_type != "Category";
        let line = if n.node_type == "Category" {
            // Categories are the section rules of this panel: CAPS, bold-dim,
            // flush with the panel's own left margin.
            let indent = 2 * n.depth.min(6) as usize;
            Line::from(vec![
                Span::raw(format!(" {}", " ".repeat(indent))),
                Span::styled(
                    truncate(&n.title.to_uppercase(), width.saturating_sub(indent + 1)),
                    theme.dim().add_modifier(Modifier::BOLD),
                ),
            ])
        } else {
            // Forums sit two cells in from their category; the `›` marker
            // occupies the cell that indent would otherwise waste.
            let indent = 2 * n.depth.clamp(1, 6) as usize;
            let mut spans = vec![Span::raw(format!(" {}", " ".repeat(indent - 2)))];
            if is_current {
                spans.push(Span::styled(
                    g.crumb.to_string(),
                    Style::new().fg(theme.accent),
                ));
            } else {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::raw(" "));
            let style = if is_current {
                theme.base().add_modifier(Modifier::BOLD)
            } else {
                theme.base()
            };
            let external = matches!(n.node_type.as_str(), "LinkForum" | "Page");
            let room = width
                .saturating_sub(indent + 1)
                .saturating_sub(if external { 2 } else { 0 });
            spans.push(Span::styled(truncate(&n.title, room), style));
            if external {
                spans.push(Span::styled(format!(" {}", g.external), theme.dim()));
            }
            Line::from(spans)
        };
        rows.push(TreeRow {
            line,
            node: Some(i),
            key: None,
        });
    }
    rows
}

/// Scroll the Forums panel so `sel_row` stays visible, reserving the last row
/// for the `▾ N more` indicator whenever anything is left below.
fn tree_window(total: usize, height: usize, sel_row: usize, scroll: &mut usize) -> (usize, usize) {
    if height == 0 || total <= height {
        *scroll = 0;
        return (0, total);
    }
    // One row is spent on the indicator unless we are parked at the bottom.
    let vis = height - 1;
    if *scroll > sel_row {
        *scroll = sel_row;
    }
    if sel_row >= *scroll + vis {
        *scroll = sel_row + 1 - vis;
    }
    if *scroll + height >= total {
        *scroll = total - height;
        return (*scroll, total);
    }
    (*scroll, *scroll + vis)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_forum_panel(
    s: &mut ForumTreeState,
    current: u32,
    f: &mut ratatui::Frame,
    area: Rect,
    theme: &Theme,
    g: &Glyphs,
    focused: bool,
    hits: &mut HitMap,
) {
    // The pane itself first, under everything it contains: a click anywhere
    // inside gives it the keyboard even where no row answers.
    hits.push(area, Hit::Pane(HitPane::Tree));
    let block = chrome::panel(theme, g, "Forums", focused, None, None);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if s.loading && s.nodes.is_empty() {
        f.render_widget(
            Paragraph::new(format!(
                "{} Loading forums…",
                chrome::spinner(g, chrome::spinner_tick())
            ))
            .style(theme.dim()),
            inner,
        );
        return;
    }
    if let Some(err) = &s.error {
        f.render_widget(
            Paragraph::new(format!("Error: {err}\n\nPress r to retry."))
                .style(Style::new().fg(theme.error)),
            inner,
        );
        return;
    }

    let rows = forum_rows(s, current, theme, g, inner.width as usize);
    let sel_row = rows.iter().position(|r| r.node == Some(s.sel)).unwrap_or(0);
    let height = inner.height as usize;
    let (start, end) = tree_window(rows.len(), height, sel_row, &mut s.scroll);

    let mut items: Vec<ListItem> = rows[start..end]
        .iter()
        .map(|r| ListItem::new(r.line.clone()))
        .collect();
    if end < rows.len() {
        items.push(ListItem::new(Line::from(Span::styled(
            format!("   {} {} more", g.more, rows.len() - end),
            theme.dim(),
        ))));
    }

    // Only a focused pane shows the band; unfocused, the `›` marker alone says
    // where the list pane came from.
    let sel_in_window = (start..end).contains(&sel_row);
    let mut state = ListState::default();
    if focused && sel_in_window {
        state.select(Some(sel_row - start));
    }
    f.render_stateful_widget(
        List::new(items).highlight_style(theme.selected()),
        inner,
        &mut state,
    );

    // One hit per drawn row. The window was sliced before the widget saw it,
    // so row `start + i` is simply the i-th line of the panel; a QUICK row
    // presses its key, a node row selects that node, and the header/blank
    // rows deliberately register nothing but the pane underneath.
    for (i, row) in rows[start..end].iter().enumerate() {
        let y = inner.y + i as u16;
        if y >= inner.bottom() {
            break;
        }
        let rect = Rect::new(inner.x, y, inner.width, 1);
        match (row.node, row.key) {
            (Some(node), _) => hits.push(rect, Hit::Row(node)),
            (None, Some(key)) => hits.push(rect, Hit::Key(key)),
            _ => {}
        }
    }
}

/// One picture a post shows, in the order the reader meets it (#693).
///
/// XenForo renders `[ATTACH]id[/ATTACH]` where the message puts it and lists
/// only the *unreferenced* attachments underneath; this client used to put
/// every attachment underneath and print `[attachment 3]` in the flow.
pub(crate) struct PostImage {
    /// The URL the image store fetches and paints. `None` when the API sent
    /// an image attachment with no usable URL at all: it still earns its
    /// caption row and its number, there is simply nothing to draw.
    pub key: Option<String>,
    /// API-user bytes for a same-site attachment that needs browser auth.
    /// Public image/CDN URLs continue to use `open_url` in the viewer.
    pub full_key: Option<String>,
    /// Caption text: an attachment's filename, or a URL's last path segment.
    pub label: String,
    pub px: Option<(u32, u32)>,
    /// Where `o` and the browser go for this picture.
    pub open_url: Option<String>,
}

/// A post's pictures in display order, plus where the inline ones sit in the
/// chunk stream.
pub(crate) struct PostImages {
    pub all: Vec<PostImage>,
    /// Chunk index of each image the message references, in message order —
    /// `all[i]` for `i < inline_at.len()`. The rest of `all` is attachments
    /// the message never mentioned, which still render underneath.
    pub inline_at: Vec<usize>,
}

impl PostImages {
    pub fn inline_count(&self) -> usize {
        self.inline_at.len()
    }
}

/// Public thumbnails keep their cacheable URL; a full attachment fallback
/// uses the authenticated API route when its browser link needs a cookie.
pub(crate) fn attachment_image_key(
    att: &common::models::Attachment,
    origin: &str,
) -> Option<String> {
    let fallback = images::attachment_url(att)?;
    if att
        .thumbnail_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty())
    {
        Some(fallback.to_string())
    } else {
        att.data_url(origin).or_else(|| Some(fallback.to_string()))
    }
}

/// Resolve a post's pictures: every image reference its message makes that
/// this client can actually show, then the image attachments it carries that
/// the message never referenced.
pub(crate) fn post_images(post: &Post, chunks: &[Chunk], origin: &str) -> PostImages {
    let mut all: Vec<PostImage> = Vec::new();
    let mut inline_at: Vec<usize> = Vec::new();
    let mut used: Vec<u32> = Vec::new();
    for (i, chunk) in chunks.iter().enumerate() {
        let Some(r) = chunk.image_ref() else { continue };
        match r {
            common::bbcode::ImageRef::Url(url) => {
                all.push(PostImage {
                    label: super::misc::url_label(&url),
                    key: Some(url.clone()),
                    full_key: None,
                    px: None,
                    open_url: Some(url),
                });
                inline_at.push(i);
            }
            common::bbcode::ImageRef::Attachment(id) => {
                // An `[ATTACH]` naming an id the post does not carry (or a
                // non-image one) is not something this client can show: it
                // stays whatever the text made of it.
                let Some(att) = post
                    .attachments
                    .iter()
                    .find(|a| a.attachment_id == id && a.is_image())
                else {
                    continue;
                };
                used.push(id);
                all.push(PostImage {
                    key: attachment_image_key(att, origin),
                    full_key: att.data_url(origin),
                    label: att.filename.clone(),
                    px: attachment_px(att),
                    open_url: att.open_url().map(str::to_string),
                });
                inline_at.push(i);
            }
        }
    }
    for att in post
        .attachments
        .iter()
        .filter(|a| a.is_image() && !used.contains(&a.attachment_id))
    {
        all.push(PostImage {
            key: attachment_image_key(att, origin),
            full_key: att.data_url(origin),
            label: att.filename.clone(),
            px: attachment_px(att),
            open_url: att.open_url().map(str::to_string),
        });
    }
    PostImages { all, inline_at }
}

fn attachment_px(att: &common::models::Attachment) -> Option<(u32, u32)> {
    match (att.width, att.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
        _ => None,
    }
}

/// Every video a post links, in the order it mentions them (#710).
///
/// `[MEDIA=youtube]` is already a `Chunk::Link` by the time it gets here, so
/// this recognises the URLs rather than re-parsing the tag — which also picks
/// up a plain YouTube link somebody pasted without the tag.
pub(crate) fn post_videos(post: Option<&Post>) -> Vec<(String, &'static str)> {
    post.map(|post| chunk_videos(&common::bbcode::render(&post.message)))
        .unwrap_or_default()
        .into_iter()
        .map(|(_, url, site)| (url, site))
        .collect()
}

/// The same for a parsed post, each with the index of the chunk it is at.
fn chunk_videos(chunks: &[Chunk]) -> Vec<(usize, String, &'static str)> {
    let mut out: Vec<(usize, String, &'static str)> = Vec::new();
    for (at, chunk) in chunks.iter().enumerate() {
        if let Chunk::Link(_, url, _) = chunk
            && let Some(site) = common::bbcode::video_site(url)
            && !out.iter().any(|(_, seen, _)| seen == url)
        {
            out.push((at, url.clone(), site));
        }
    }
    out
}

/// Put the words an author linked to a video in the text, in front of the
/// link: the play row takes the link's place and says only which site it is
/// on (#196). An address, and the parser's own `[video: …]`, say no more
/// than the row does.
fn keep_video_labels(chunks: Vec<Chunk>) -> Vec<Chunk> {
    let mut out = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        match chunk {
            Chunk::Link(label, url, style)
                if common::bbcode::video_site(&url).is_some()
                    && !label.trim().is_empty()
                    && !label.starts_with("[video: ")
                    && common::bbcode::video_site(&label).is_none() =>
            {
                out.push(Chunk::Text(label, style.clone()));
                out.push(Chunk::Link(String::new(), url, style));
            }
            chunk => out.push(chunk),
        }
    }
    out
}

/// What Enter (or a digit) on a post's picture opens in the viewer (#693).
/// `None` when the API gave nothing to paint — the caller then falls back to
/// the browser, which is all that picture ever had.
pub(crate) fn image_open_for_post(post: &Post, img: &PostImage) -> Option<Box<super::ImageOpen>> {
    let key = img
        .full_key
        .clone()
        .or_else(|| img.open_url.clone())
        .or_else(|| img.key.clone())?;
    let mut meta = post.username.clone();
    if post.post_date > 0 {
        if !meta.is_empty() {
            meta.push_str(" \u{b7} ");
        }
        meta.push_str(&crate::theme::fmt_age(post.post_date));
    }
    if let Some((w, h)) = img.px {
        meta.push_str(&format!(" \u{b7} {w}\u{d7}{h}"));
    }
    Some(Box::new(super::ImageOpen {
        title: img.label.clone(),
        meta,
        description: String::new(),
        key,
        px: img.px,
        web_url: img.open_url.clone(),
    }))
}

// ================= thread list panel =================

/// `1–20 of 431`. The API's pagination has no `per_page`, so the last page's
/// range is derived backwards from the total instead of guessed.
fn list_range(s: &ThreadListState) -> Option<String> {
    if s.total == 0 || s.threads.len() <= s.sticky_count {
        return None;
    }
    // Sticky threads are prepended into `threads` for display but are never
    // part of `pagination.total` or a page's row count — exclude them.
    let len = (s.threads.len() - s.sticky_count) as u64;
    // The server's own page size when it sent one (#699): inferring it from
    // `len` is wrong as soon as the viewport fill puts more than one page on
    // screen, and wrong again on a short last page. Without it, keep the
    // original reasoning — count backwards from the total on the last page,
    // forwards everywhere else.
    let (start, end) = if s.per_page > 0 {
        let start = (s.page.max(1) as u64 - 1) * s.per_page as u64 + 1;
        (start, (start + len - 1).min(s.total.max(start)))
    } else if s.page >= s.last_page.max(1) && s.total >= len {
        (s.total - len + 1, s.total)
    } else {
        let start = (s.page.max(1) as u64 - 1) * len + 1;
        (start, start + len - 1)
    };
    Some(format!("{start}\u{2013}{end} of {}", s.total))
}

/// `page 2 of 18`, or `pages 2-3 of 18` once the viewport fill has pulled in
/// more than one page (#699) — the cap must not claim a single page when the
/// pane is showing two.
pub(crate) fn page_cap(page: u32, pages_loaded: u32, last_page: u32) -> String {
    let first = page.max(1);
    let last = first + pages_loaded.max(1) - 1;
    if last > first {
        format!("pages {first}-{last} of {}", last_page.max(1))
    } else {
        format!("page {first} of {}", last_page.max(1))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_thread_panel(
    s: &mut ThreadListState,
    f: &mut ratatui::Frame,
    area: Rect,
    theme: &Theme,
    g: &Glyphs,
    focused: bool,
    gram: Grammar,
    hits: &mut HitMap,
) {
    hits.push(area, Hit::Pane(HitPane::List));
    let title = if s.title.is_empty() {
        "Threads".to_string()
    } else {
        s.title.clone()
    };
    let right = page_cap(s.page, s.pages_loaded, s.last_page);
    let mut bottom = list_range(s);
    if s.more_failed.is_some() {
        let range = bottom.map(|b| format!("{b} \u{b7} ")).unwrap_or_default();
        bottom = Some(format!("{range}next page failed, r retries"));
    }
    let block = chrome::panel(theme, g, &title, focused, Some(&right), bottom.as_deref());
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if s.loading && s.threads.is_empty() {
        f.render_widget(
            Paragraph::new(format!(
                "{} Loading threads…",
                chrome::spinner(g, chrome::spinner_tick())
            ))
            .style(theme.dim()),
            inner,
        );
        return;
    }
    if let Some(err) = &s.error {
        f.render_widget(
            Paragraph::new(format!("Error: {err}\n\nPress r to retry."))
                .style(Style::new().fg(theme.error)),
            inner,
        );
        return;
    }
    if s.threads.is_empty() {
        f.render_widget(
            Paragraph::new("No threads here yet.").style(theme.dim()),
            inner,
        );
        return;
    }

    let iw = inner.width as usize;
    let (head, list_area) = if gram == Grammar::Wide && inner.height > 1 {
        let [h, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
        (Some(h), rest)
    } else {
        (None, inner)
    };
    if let Some(h) = head {
        f.render_widget(Paragraph::new(thread_list_header(theme, gram, iw)), h);
    }

    // Rows are built once per (width, data, layout, minute) and reused (#23): the pane shows
    // a few dozen, the list can hold hundreds, and while anything loads the
    // frames come eight a second. What is left per frame is the clone into
    // `ListItem`s — ratatui owns its widgets, so the borrow-free clone is the
    // cheapest shape it accepts.
    let items: Vec<ListItem> = {
        // The layout also depends on `gram` (from the terminal width, not
        // `iw`) and the rows' relative ages on the clock.
        let extra = (super::age_minute() << 1) | (gram == Grammar::Wide) as u64;
        let rows = s
            .row_cache
            .get(iw, threads_fingerprint(&s.threads), extra, || {
                s.threads
                    .iter()
                    .map(|t| thread_row(t, theme, g, &s.site, gram, iw))
                    .collect()
            });
        rows.iter().map(|l| ListItem::new(l.clone())).collect()
    };
    let rows = std::iter::repeat_n(1, s.threads.len());
    let mut state = super::list_state(s.offset, s.sel, rows, list_area.height);
    // What "enough rows to fill the pane" means for the fill loop (#699).
    s.visible = list_area.height as usize;
    let list = List::new(items);
    let list = if focused {
        list.highlight_style(theme.selected())
    } else {
        list
    };
    f.render_stateful_widget(list, list_area, &mut state);
    // `offset` is read back AFTER the render: that is when the widget has
    // scrolled it to keep the selection visible, and a hit map built off a
    // stale offset points at the wrong threads.
    s.offset = state.offset();
    hits.rows(list_area, s.offset, s.threads.len(), Hit::Row);
}

// ================= Home =================

/// `N`/`m` are hidden when the List pane is focused and showing the
/// synthetic "Latest posts" list (node 0) — there is no real forum there to
/// post into or mark read (issue #552). In the Tree pane (or on a real
/// forum) both keys still work exactly as before.
pub fn home_hints(s: &HomeState) -> Hints {
    if s.focus == Pane::List && s.list.node_id == 0 {
        return Hints::with_short(
            &[
                ("Enter", "open"),
                ("j/k", "move"),
                ("Tab", "pane"),
                ("/", "search"),
                ("g", "go to\u{2026}"),
                ("?", "help"),
                ("q", "quit"),
            ],
            &[
                ("Enter", "open"),
                ("j/k", ""),
                ("/", ""),
                ("g", ""),
                ("?", "more"),
            ],
            0,
        );
    }
    let hints = Hints::with_short(
        &[
            ("Enter", "open"),
            ("j/k", "move"),
            ("Tab", "pane"),
            ("N", "new thread"),
            ("m", "mark read"),
            ("/", "search"),
            ("g", "go to\u{2026}"),
            ("?", "help"),
            ("q", "quit"),
        ],
        // Narrow.dc.html row 22, verbatim: the caps all survive, the words
        // that can be guessed from the cap do not.
        &[
            ("Enter", "open"),
            ("j/k", ""),
            ("N", "new"),
            ("m", "read"),
            ("/", ""),
            ("g", ""),
            ("?", "more"),
        ],
        0,
    );
    creation_hints(
        hints,
        match s.focus {
            Pane::Tree => forum_tree_creation_target(&s.tree)
                .is_some_and(|node| node.thread_creation_permission() != Some(false)),
            Pane::List => s.list.can_create_thread(),
        },
    )
}

pub fn home_key(s: &mut HomeState, key: KeyEvent) -> Action {
    if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
        s.focus = match s.focus {
            Pane::Tree => Pane::List,
            Pane::List => Pane::Tree,
        };
        return Action::None;
    }
    // The list pane's own error says "Press r to retry". In the two-pane
    // layout the keyboard is often still in the Forums pane, where `r`
    // reloads the tree: with only the list in error, `r` retries the list.
    if s.dual
        && s.focus == Pane::Tree
        && key.code == KeyCode::Char('r')
        && key.modifiers.is_empty()
        && (s.list.error.is_some() || s.list.more_failed.is_some())
        && s.tree.error.is_none()
    {
        return thread_list_key(&mut s.list, key);
    }
    match s.focus {
        Pane::Tree => {
            // The Home key bar advertises `m mark read`, and in the Forums
            // pane that means the forum under the cursor.
            if key.code == KeyCode::Char('m') {
                return match s.tree.nodes.get(s.tree.sel) {
                    Some(n) if n.node_type == "Forum" => Action::MarkForumRead(n.node_id),
                    _ => Action::Notice("Pick a forum first.".into()),
                };
            }
            let act = forum_tree_key(&mut s.tree, key);
            // A load lands in the right-hand pane, so the keyboard follows it.
            if s.dual && matches!(act, Action::OpenThreadList(..) | Action::OpenLatestThreads) {
                s.focus = Pane::List;
            }
            act
        }
        Pane::List => match key.code {
            // `q` quits from Home; only the standalone list screen pops.
            KeyCode::Char('q') => Action::Quit,
            KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => {
                s.focus = Pane::Tree;
                Action::None
            }
            KeyCode::Char(c @ '1'..='9') => match quick_for_digit(&s.tree.site, c) {
                Some(q) => open_node_action(&s.tree.nodes, q.node_id, &q.label),
                None => Action::None,
            },
            KeyCode::Char('L') => Action::OpenLatestThreads,
            KeyCode::Char('A') if s.tree.site.features.ask_ai => Action::OpenAskAi,
            _ => thread_list_key(&mut s.list, key),
        },
    }
}

pub fn render_home(
    s: &mut HomeState,
    f: &mut ratatui::Frame,
    area: Rect,
    theme: &Theme,
    g: &Glyphs,
    hits: &mut HitMap,
) {
    let dual = area.width >= DUAL_PANE_MIN_COLS;
    s.dual = dual;
    if !dual {
        // One panel, showing whichever half has the keyboard. The other half
        // is off screen, so it gets no rect for the wheel to find (#549).
        s.tree_rect = Rect::default();
        s.list_rect = Rect::default();
        match s.focus {
            Pane::Tree => {
                s.tree_rect = area;
                render_forum_panel(&mut s.tree, s.list.node_id, f, area, theme, g, true, hits)
            }
            Pane::List => {
                s.list_rect = area;
                render_thread_panel(
                    &mut s.list,
                    f,
                    area,
                    theme,
                    g,
                    true,
                    Grammar::for_width(area.width),
                    hits,
                )
            }
        }
        return;
    }
    let [left, right] =
        Layout::horizontal([Constraint::Length(TREE_PANE_COLS), Constraint::Min(0)]).areas(area);
    // What the wheel routes by (issue #549).
    s.tree_rect = left;
    s.list_rect = right;
    render_forum_panel(
        &mut s.tree,
        s.list.node_id,
        f,
        left,
        theme,
        g,
        s.focus == Pane::Tree,
        hits,
    );
    render_thread_panel(
        &mut s.list,
        f,
        right,
        theme,
        g,
        s.focus == Pane::List,
        Grammar::for_width(area.width),
        hits,
    );
}

// ================= forum tree (standalone) =================

pub fn forum_tree_key(s: &mut ForumTreeState, key: KeyEvent) -> Action {
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            if s.sel > 0 {
                s.sel -= 1;
            }
            Action::None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if s.sel + 1 < s.nodes.len() {
                s.sel += 1;
            }
            Action::None
        }
        KeyCode::Left | KeyCode::Char('h') => {
            // Path up to parent node in tree hierarchy
            if let Some(node) = s.nodes.get(s.sel)
                && node.parent_node_id > 0
                && let Some(parent_idx) = s
                    .nodes
                    .iter()
                    .position(|n| n.node_id == node.parent_node_id)
            {
                s.sel = parent_idx;
            }
            Action::None
        }
        KeyCode::Right => {
            // Path into category: jump to first child node
            if let Some(node) = s.nodes.get(s.sel)
                && node.node_type == "Category"
                && let Some((child_idx, _)) = category_descendants(&s.nodes, s.sel).next()
            {
                s.sel = child_idx;
            }
            Action::None
        }
        KeyCode::Enter | KeyCode::Char('l') => match s.nodes.get(s.sel) {
            Some(node) => match node.node_type.as_str() {
                "Category" => {
                    // Categories do not have threads (/forums/{category_id} 404s).
                    // Path down into the first child forum of this category.
                    if let Some((child_idx, _)) = category_descendants(&s.nodes, s.sel)
                        .find(|(_, child)| child.node_type == "Forum")
                    {
                        s.sel = child_idx;
                    } else if let Some((child_idx, _)) =
                        category_descendants(&s.nodes, s.sel).next()
                    {
                        s.sel = child_idx;
                    } else {
                        return Action::Notice("Nothing to open in this category.".into());
                    }
                    Action::None
                }
                "LinkForum" | "Page" => {
                    if let Some(url) = &node.view_url {
                        Action::OpenUrl(url.clone())
                    } else {
                        Action::None
                    }
                }
                _ => Action::OpenThreadList(node.node_id, node.title.clone()),
            },
            None => Action::None,
        },
        KeyCode::Char(c @ '1'..='9') => match quick_for_digit(&s.site, c) {
            Some(q) => open_node_action(&s.nodes, q.node_id, &q.label),
            None => Action::None,
        },
        KeyCode::Char('L') => Action::OpenLatestThreads,
        KeyCode::Char('A') if s.site.features.ask_ai => Action::OpenAskAi,
        KeyCode::Char('r') => {
            if s.loading {
                return Action::Notice("Already loading — one moment.".into());
            }
            s.loading = true;
            Action::LoadNodes
        }
        KeyCode::Char('N') => match forum_tree_creation_target(s) {
            Some(node) if node.thread_creation_permission() != Some(false) => {
                Action::StartNewThread(node.node_id)
            }
            Some(_) => Action::Notice("You cannot create a thread in this forum.".into()),
            None => Action::Notice("Pick a forum first.".into()),
        },
        KeyCode::Char('q') => Action::Quit,
        _ => Action::None,
    }
}

pub(crate) fn open_node_action(nodes: &[Node], id: u32, fallback_title: &str) -> Action {
    if let Some(node) = nodes.iter().find(|n| n.node_id == id) {
        if node.node_type == "Category" {
            if let Some(child) = category_forum(nodes, node.node_id) {
                return Action::OpenThreadList(child.node_id, child.title.clone());
            }
            return Action::Notice("This category has no forum to open.".into());
        } else if matches!(node.node_type.as_str(), "LinkForum" | "Page")
            && let Some(url) = &node.view_url
        {
            return Action::OpenUrl(url.clone());
        }
        Action::OpenThreadList(node.node_id, node.title.clone())
    } else {
        Action::OpenThreadList(id, fallback_title.to_string())
    }
}

/// The digit cap for a site's quick destinations: none without any, the
/// built-in site's own wording, or a span sized to the list. Both halves are
/// `'static` (a `Hint` is), so they come from a table rather than a format.
pub(crate) fn quick_hint(site: &SiteConfig) -> Option<(&'static str, &'static str)> {
    const SPANS: [&str; 9] = [
        "1", "1/2", "1/2/3", "1-4", "1-5", "1-6", "1-7", "1-8", "1-9",
    ];
    if site.is_builtin() && site.quick.len() == 3 {
        return Some(("1/2/3", "news/security/tutorials"));
    }
    match site.quick.len() {
        0 => None,
        1 => Some(("1", "quick forum")),
        n => Some((SPANS[(n - 1).min(8)], "quick forums")),
    }
}

/// `/nodes` is ordered by lft, but does not carry depth. Follow parent IDs
/// within this contiguous subtree and stop at the first peer/root, even if
/// a caller has not derived depths or a parent outside the subtree is absent.
fn category_descendants(nodes: &[Node], index: usize) -> impl Iterator<Item = (usize, &Node)> {
    let id = nodes.get(index).map_or(0, |node| node.node_id);
    let mut members = std::collections::HashSet::from([id]);
    let mut rest = nodes.iter().enumerate().skip(index.saturating_add(1));
    let mut ended = id == 0;
    std::iter::from_fn(move || {
        if ended {
            return None;
        }
        let (index, node) = rest.next()?;
        if !members.contains(&node.parent_node_id) {
            ended = true;
            return None;
        }
        members.insert(node.node_id);
        Some((index, node))
    })
}

pub(crate) fn category_forum(nodes: &[Node], id: u32) -> Option<&Node> {
    let index = nodes.iter().position(|node| node.node_id == id)?;
    category_forum_at(nodes, index)
}

fn category_forum_at(nodes: &[Node], index: usize) -> Option<&Node> {
    let id = nodes.get(index)?.node_id;
    if id == 0 {
        return None;
    }
    // Most categories begin with a forum; keep the per-frame hint lookup
    // allocation-free for that common shape.
    if let Some(child) = nodes.get(index + 1)
        && child.parent_node_id == id
        && child.node_type == "Forum"
        && child.node_id != 0
    {
        return Some(child);
    }
    category_descendants(nodes, index)
        .find_map(|(_, child)| (child.node_type == "Forum" && child.node_id != 0).then_some(child))
}

fn forum_tree_creation_target(s: &ForumTreeState) -> Option<&Node> {
    let node = s.nodes.get(s.sel)?;
    match node.node_type.as_str() {
        "Forum" if node.node_id != 0 => Some(node),
        "Category" => category_forum_at(&s.nodes, s.sel),
        _ => None,
    }
}

fn creation_hints(mut hints: Hints, allowed: bool) -> Hints {
    if !allowed {
        hints.keys.retain(|(key, _)| *key != "N");
        hints.short.retain(|(key, _)| *key != "N");
    }
    hints
}

pub fn forum_tree_hints(s: &ForumTreeState) -> Hints {
    let mut keys: Vec<(&'static str, &'static str)> =
        vec![("Enter", "open"), ("j/k", "move"), ("h/l", "tree in/out")];
    keys.extend(quick_hint(&s.site));
    keys.extend([
        ("N", "new thread"),
        ("r", "refresh"),
        ("c", "DMs"),
        ("a", "alerts"),
        ("s", "search"),
        ("q", "quit"),
    ]);
    let hints = Hints::with_short(
        &keys,
        &[
            ("Enter", "open"),
            ("j/k", ""),
            ("h/l", ""),
            ("N", "new"),
            ("s", "search"),
            ("q", "quit"),
        ],
        0,
    );
    creation_hints(
        hints,
        forum_tree_creation_target(s)
            .is_some_and(|node| node.thread_creation_permission() != Some(false)),
    )
}

pub fn render_forum_tree(
    s: &mut ForumTreeState,
    f: &mut ratatui::Frame,
    area: Rect,
    theme: &Theme,
    g: &Glyphs,
    hits: &mut HitMap,
) {
    render_forum_panel(s, 0, f, area, theme, g, true, hits);
}

// ================= thread list (standalone) =================

pub fn thread_list_key(s: &mut ThreadListState, key: KeyEvent) -> Action {
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('h') | KeyCode::Left => Action::PopScreen,
        KeyCode::Up | KeyCode::Char('k') => {
            if s.sel > 0 {
                s.sel -= 1;
            }
            Action::None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if s.sel + 1 < s.threads.len() {
                s.sel += 1;
            }
            Action::None
        }
        KeyCode::Home => {
            s.sel = 0;
            Action::None
        }
        KeyCode::End => {
            s.sel = s.threads.len().saturating_sub(1);
            Action::None
        }
        KeyCode::Char('[') | KeyCode::PageUp => {
            if s.loading {
                return Action::Notice("Already loading — one moment.".into());
            }
            // The window, not one server page (#699): with pages 3-5 on
            // screen, `[` goes back to the page before 3, so paging never
            // re-shows rows the reader just passed.
            if s.page > 1 {
                s.loading = true;
                let back = s.pages_loaded.max(1);
                Action::LoadForum(s.node_id, s.page.saturating_sub(back).max(1))
            } else {
                Action::None
            }
        }
        KeyCode::Char(']') | KeyCode::PageDown => {
            if s.loading {
                return Action::Notice("Already loading — one moment.".into());
            }
            // Likewise forward: the next page is the one after the LAST page
            // the fill pulled in, not `page + 1` — that one is already on
            // screen.
            let next = s.page.max(1) + s.pages_loaded.max(1);
            if next <= s.last_page {
                s.loading = true;
                Action::LoadForum(s.node_id, next)
            } else {
                Action::None
            }
        }
        KeyCode::Enter | KeyCode::Char('l') => match s.threads.get(s.sel) {
            Some(t) => Action::OpenThread(t.clone()),
            None => Action::None,
        },
        // node 0 is the synthetic "Latest posts" list: there is no real
        // forum to mark read or post a new thread into (issue #552).
        KeyCode::Char('m') if s.node_id == 0 => Action::Notice("Pick a forum first.".into()),
        KeyCode::Char('m') => Action::MarkForumRead(s.node_id),
        KeyCode::Char('N') if s.node_id == 0 => Action::Notice("Pick a forum first.".into()),
        KeyCode::Char('N') if !s.can_create_thread() => {
            Action::Notice("You cannot create a thread in this forum.".into())
        }
        KeyCode::Char('N') => Action::StartNewThread(s.node_id),
        KeyCode::Char('r') => {
            if s.loading {
                return Action::Notice("Already loading — one moment.".into());
            }
            // Only the next page is missing: without the mark the next tick
            // asks for it, and the rows already here stay.
            if s.more_failed.take().is_some() {
                return Action::None;
            }
            s.loading = true;
            Action::LoadForum(s.node_id, s.page)
        }
        _ => Action::None,
    }
}

/// `node_id` is the list's forum: 0 is the synthetic "Latest posts" list,
/// which has no real forum to post into or mark read, so `N`/`m` are hidden
/// there rather than advertised and then refused (issue #552).
pub fn thread_list_hints(s: &ThreadListState) -> Hints {
    if s.node_id == 0 {
        return Hints::with_short(
            &[
                ("Enter", "read"),
                ("j/k", "move"),
                ("[/]", "page"),
                ("/", "search"),
                ("r", "refresh"),
                ("?", "help"),
                ("Esc", "back"),
            ],
            &[
                ("Enter", "read"),
                ("j/k", ""),
                ("[/]", "page"),
                ("/", ""),
                ("Esc", "back"),
            ],
            0,
        );
    }
    let hints = Hints::with_short(
        &[
            ("Enter", "read"),
            ("j/k", "move"),
            ("[/]", "page"),
            ("N", "new thread"),
            ("m", "mark read"),
            ("/", "search"),
            ("r", "refresh"),
            ("?", "help"),
            ("Esc", "back"),
        ],
        &[
            ("Enter", "read"),
            ("j/k", ""),
            ("[/]", "page"),
            ("N", "new"),
            ("m", "read"),
            ("/", ""),
            ("Esc", "back"),
        ],
        0,
    );
    creation_hints(hints, s.can_create_thread())
}

pub fn thread_list_crumb(s: &ThreadListState) -> String {
    s.title.clone()
}

pub fn render_thread_list(
    s: &mut ThreadListState,
    f: &mut ratatui::Frame,
    area: Rect,
    theme: &Theme,
    g: &Glyphs,
    hits: &mut HitMap,
) {
    render_thread_panel(
        s,
        f,
        area,
        theme,
        g,
        true,
        Grammar::for_width(area.width),
        hits,
    );
}

// ================= thread view =================

/// `30 Aug 2026`.
fn fmt_date(ts: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let Ok(t) = time::OffsetDateTime::from_unix_timestamp(ts) else {
        return String::new();
    };
    format!(
        "{} {} {}",
        t.day(),
        MONTHS[t.month() as usize - 1],
        t.year()
    )
}

/// `30 Aug 2026, 19:42`.
fn fmt_stamp(ts: i64) -> String {
    let Ok(t) = time::OffsetDateTime::from_unix_timestamp(ts) else {
        return String::new();
    };
    format!("{}, {:02}:{:02}", fmt_date(ts), t.hour(), t.minute())
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Split a string into alternating whitespace / non-whitespace runs, so a
/// greedy wrapper can keep styles attached to the text they came with.
fn tokens(s: &str) -> Vec<&str> {
    use unicode_segmentation::UnicodeSegmentation;
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut prev: Option<bool> = None;
    for (i, cluster) in s.grapheme_indices(true) {
        let ws = cluster.chars().all(char::is_whitespace);
        match prev {
            Some(p) if p == ws => {}
            Some(_) => {
                out.push(&s[start..i]);
                start = i;
            }
            None => start = i,
        }
        prev = Some(ws);
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// Greedy word wrap over styled spans.
///
/// Display width in terminal cells. `Span::width` is ratatui's own
/// unicode-width measure — the one the buffer bills a run of cells at — which
/// is why the rest of the chrome measures with it too.
fn cell_width(s: &str) -> usize {
    Span::raw(s).width()
}

/// The thread view pre-wraps instead of using `Paragraph::wrap` because every
/// body line carries a gutter glyph and every header line is right-aligned —
/// widget-level wrapping would strip the gutter from continuation lines and
/// fold the right-aligned block onto the next row.
///
/// `width` is terminal *cells*, so every measurement here goes through
/// `cell_width` — a CJK ideograph or an emoji pasted into a post is two cells
/// wide, and billing it one would build lines up to twice the panel width.
/// The body is drawn with `Paragraph::new(..).scroll(..)` and no `Wrap`, so
/// anything over-long is silently clipped at the panel edge rather than
/// folded.
/// `wrap_spans`, then aligned (#702). `[CENTER]`/`[RIGHT]` belong to the
/// line, and only here is the line's width known — the parser can carry the
/// intent but not the padding.
///
/// The alignment of a row is the alignment its content asked for: the first
/// span that carries a non-default one wins, so a centred paragraph with a
/// bold word inside it stays centred.
pub(crate) fn wrap_spans_aligned(
    spans: &[Span<'static>],
    width: usize,
    align: common::bbcode::Align,
) -> Vec<Vec<Span<'static>>> {
    use common::bbcode::Align;
    let rows = wrap_spans(spans, width);
    if matches!(align, Align::Left | Align::Justify) {
        // Justify is left here on purpose: stretching inter-word gaps in a
        // terminal reads as damage, not as typesetting.
        return rows;
    }
    rows.into_iter()
        .map(|row| {
            let used: usize = row.iter().map(|s| cell_width(s.content.as_ref())).sum();
            let pad = width.saturating_sub(used);
            let lead = match align {
                Align::Center => pad / 2,
                Align::Right => pad,
                _ => 0,
            };
            if lead == 0 {
                return row;
            }
            let mut out = Vec::with_capacity(row.len() + 1);
            out.push(Span::raw(" ".repeat(lead)));
            out.extend(row);
            out
        })
        .collect()
}

pub(crate) fn wrap_spans(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    use unicode_segmentation::UnicodeSegmentation;
    // A style boundary is not a Unicode boundary. Segment the complete text
    // so a selector/combining mark/ZWJ cannot be detached from its base. A
    // terminal cell has one style; the cluster's first scalar owns it.
    let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
    let mut ends = Vec::new();
    let mut end = 0;
    for span in spans {
        end += span.content.len();
        if !span.content.is_empty() {
            ends.push((end, span.style));
        }
    }
    let mut span_index = 0;
    let mut logical = Vec::<Span<'static>>::new();
    let mut out = Vec::new();
    for (at, grapheme) in text.grapheme_indices(true) {
        while ends[span_index].0 <= at {
            span_index += 1;
        }
        if matches!(grapheme, "\n" | "\r\n" | "\r") {
            out.extend(wrap_logical_spans(&logical, width));
            logical.clear();
            continue;
        }
        let style = ends[span_index].1;
        if let Some(last) = logical.last_mut()
            && last.style == style
        {
            last.content.to_mut().push_str(grapheme);
        } else {
            logical.push(Span::styled(grapheme.to_string(), style));
        }
    }
    out.extend(wrap_logical_spans(&logical, width));
    out
}

fn wrap_logical_spans(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    use unicode_segmentation::UnicodeSegmentation;
    let width = width.max(1);
    let mut out: Vec<Vec<Span<'static>>> = Vec::new();
    let mut line: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    // True only right after this function itself forced a wrap (a row
    // filled up and the rest overflowed onto the next one) — the row that
    // follows must not open with the whitespace run that overflowed past
    // it. `used == 0` used to stand in for this and was wrong: it is also
    // true at the very start of the call, on every logical line, so a
    // line's OWN leading whitespace — a `[CODE]` block's indentation, e.g. —
    // was silently dropped the moment the line got wrapped at all (issue
    // #566). Cleared the instant real content lands on the new row, so a
    // later, genuine inter-word space on that same row is never mistaken
    // for wrap runoff.
    let mut just_wrapped = false;
    for sp in spans {
        let style = sp.style;
        for tok in tokens(sp.content.as_ref()) {
            let is_space = tok.chars().all(char::is_whitespace);
            let mut rest = tok;
            // Consume widths with the run: measuring the remaining suffix
            // again at every hard break made one long token quadratic.
            let mut cluster_cells: usize = tok.graphemes(true).map(cell_width).sum();
            let mut len = cell_width(tok);
            let mut non_additive = len != cluster_cells;
            loop {
                if rest.is_empty() {
                    break;
                }
                if is_space {
                    if just_wrapped {
                        break; // swallow the run that wrap runoff already dropped
                    }
                    if used + len > width {
                        // Only flush a row when something was actually
                        // placed on it: at `used == 0` (the very start of
                        // this logical line, or right after a previous
                        // token already flushed) there is no content-bearing
                        // `line` to push, so pushing here opened a spurious
                        // blank row — a `[CODE]` line indented deeper than
                        // the wrap width rendered as a blank row before its
                        // content, and a whitespace-only line wider than the
                        // width rendered as two blank rows (issue #579). The
                        // oversized run is still dropped as wrap runoff
                        // either way.
                        if used > 0 {
                            out.push(std::mem::take(&mut line));
                            used = 0;
                        }
                        just_wrapped = true;
                    } else {
                        line.push(Span::styled(rest.to_string(), style));
                        used += len;
                        just_wrapped = false;
                    }
                    break;
                }
                if used + len <= width {
                    line.push(Span::styled(rest.to_string(), style));
                    used += len;
                    just_wrapped = false;
                    break;
                }
                if len <= width && used > 0 {
                    out.push(std::mem::take(&mut line));
                    used = 0;
                    just_wrapped = true;
                    continue;
                }
                // Longer than a whole line (a bare URL, say): hard-split it.
                let room = width - used;
                if room == 0 {
                    out.push(std::mem::take(&mut line));
                    used = 0;
                    just_wrapped = true;
                    continue;
                }
                // Measure and cut whole graphemes: a variation selector can
                // make a one-cell scalar into a two-cell cluster, and a ZWJ
                // family must never be split into separate people.
                let mut head = String::new();
                let mut head_w = 0usize;
                for grapheme in rest.graphemes(true) {
                    let cw = cell_width(grapheme);
                    if head_w + cw > room {
                        break;
                    }
                    head.push_str(grapheme);
                    head_w += cw;
                }
                if head.is_empty() {
                    // `room` is narrower than the next grapheme. Flush and
                    // retry on a full-width line; if the line was already
                    // empty the grapheme is wider than the whole panel, so
                    // take it anyway — the loop must make progress.
                    if used > 0 {
                        out.push(std::mem::take(&mut line));
                        used = 0;
                        just_wrapped = true;
                        continue;
                    }
                    match rest.graphemes(true).next() {
                        Some(grapheme) => {
                            head.push_str(grapheme);
                            head_w = cell_width(grapheme);
                        }
                        None => break,
                    }
                }
                let bytes = head.len();
                line.push(Span::styled(head, style));
                out.push(std::mem::take(&mut line));
                used = 0;
                just_wrapped = true;
                rest = &rest[bytes..];
                cluster_cells = cluster_cells.saturating_sub(head_w);
                if non_additive {
                    // Unicode-width also joins some *distinct* graphemes,
                    // e.g. Arabic Lam+Alef and Lisu tone pairs. Preserve its
                    // whole-span metric on these rare runs; ordinary text
                    // only subtracts consumed widths and remains linear.
                    len = cell_width(rest);
                    non_additive = len != cluster_cells;
                } else {
                    len = len.saturating_sub(head_w);
                }
            }
        }
    }
    if !line.is_empty() || out.is_empty() {
        out.push(line);
    }
    out
}

/// Render BBCode into logical (unwrapped) lines, collecting link targets.
fn bbcode_lines(
    src: &str,
    origin: &str,
    links: &mut Vec<String>,
    theme: &Theme,
    reveal_spoilers: bool,
) -> Vec<Vec<Span<'static>>> {
    chunk_lines(
        &bbcode::render_at(src, origin),
        links,
        theme,
        reveal_spoilers,
    )
}

/// `bbcode_lines` over an already-parsed chunk stream. Split out so a screen
/// that treats some chunks specially — the compose preview lifts image
/// references out into a caption plus reserved image rows — can render the
/// runs between them without a second copy of this loop.
pub(crate) fn chunk_lines(
    chunks: &[Chunk],
    links: &mut Vec<String>,
    theme: &Theme,
    reveal_spoilers: bool,
) -> Vec<Vec<Span<'static>>> {
    chunk_lines_aligned(chunks, links, theme, reveal_spoilers, RuleWidth::default())
        .into_iter()
        .map(|(line, _)| line)
        .collect()
}

/// `chunk_lines`, keeping each logical line's alignment (#702). Alignment is
/// a property of the line, not of a span, so it has to survive the trip from
/// the parser to the wrapper — which is the only place the width is known.
/// How wide a `[HR]` should be drawn, and out of what (#703). A rule spans
/// the pane, so only the caller knows it; `Default` is the narrow stub used
/// where there is no width to speak of.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RuleWidth {
    pub cells: usize,
    pub ascii: bool,
}

impl Default for RuleWidth {
    fn default() -> Self {
        RuleWidth {
            cells: 3,
            ascii: false,
        }
    }
}

impl RuleWidth {
    pub fn of(cells: usize, g: &Glyphs) -> Self {
        RuleWidth {
            cells,
            ascii: g.ascii,
        }
    }

    fn span(&self, theme: &Theme) -> Span<'static> {
        let ch = if self.ascii { "-" } else { "\u{2500}" };
        Span::styled(ch.repeat(self.cells.max(1)), theme.faint())
    }
}

/// `text` as the reader may see it: on the mono tier a hidden spoiler is
/// covered with blocks, spaces kept so that it wraps the same. Black on
/// black hides nothing there, where no colour is sent at all (#193).
fn covered<'a>(
    text: &'a str,
    style: &common::bbcode::Style,
    theme: &Theme,
    reveal_spoilers: bool,
    ascii: bool,
) -> Cow<'a, str> {
    if !style.spoiler || reveal_spoilers || theme.tier != crate::theme::Tier::Mono {
        return Cow::Borrowed(text);
    }
    let block = if ascii { "#" } else { "\u{2588}" };
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_whitespace() {
            out.push(c);
        } else {
            out.push_str(&block.repeat(cell_width(c.encode_utf8(&mut [0; 4]))));
        }
    }
    Cow::Owned(out)
}

pub(crate) fn chunk_lines_aligned(
    chunks: &[Chunk],
    links: &mut Vec<String>,
    theme: &Theme,
    reveal_spoilers: bool,
    rule: RuleWidth,
) -> Vec<(Vec<Span<'static>>, common::bbcode::Align)> {
    let mut aligns: Vec<common::bbcode::Align> = Vec::new();
    let mut out: Vec<Vec<Span<'static>>> = Vec::new();
    let mut current: Vec<Span<'static>> = Vec::new();
    // Borrow, not clone: the old `iter().cloned()` deep-copied every
    // Chunk (labels, urls, whole text bodies) per render before copying
    // the pieces it needs into spans anyway (#677).
    // The alignment in force as the lines are emitted: the chunk being read
    // when a line was flushed is the chunk that line belongs to.
    let mut cur_align = common::bbcode::Align::Left;
    let flush_align = |aligns: &mut Vec<common::bbcode::Align>, a: common::bbcode::Align| {
        aligns.push(a);
    };
    let span = |text: &str, s: &common::bbcode::Style| {
        Span::styled(
            covered(text, s, theme, reveal_spoilers, rule.ascii).into_owned(),
            style_from(theme, s, reveal_spoilers),
        )
    };
    for chunk in chunks {
        let chunk_align = match chunk {
            Chunk::Text(_, st) | Chunk::Link(_, _, st) | Chunk::Attach(_, st) | Chunk::Rule(st) => {
                st.align
            }
            Chunk::Image { style, .. } => style.align,
        };
        if !matches!(chunk_align, common::bbcode::Align::Left) {
            cur_align = chunk_align;
        }
        match chunk {
            Chunk::Text(t, s) => {
                if t.is_empty() {
                    continue;
                }
                // Expand tabs / drop other C0 controls at the boundary
                // (issue #559): ratatui's grapheme filter drops a raw tab
                // outright when drawing a span, so a `[CODE]` block's
                // tab-separated columns would otherwise fuse together.
                let t = crate::editor::normalize_control_chars(t);
                for (i, seg) in t.split('\n').enumerate() {
                    if i > 0 {
                        out.push(std::mem::take(&mut current));
                        flush_align(&mut aligns, cur_align);
                        // A new line starts with whatever the enclosing tag
                        // says, not with the line before it.
                        cur_align = chunk_align;
                    }
                    if !seg.is_empty() {
                        current.push(span(seg, s));
                    }
                }
            }
            Chunk::Link(label, url, s) => {
                links.push(url.clone());
                // Plain styled text only — never embed OSC sequences in spans
                // (CLAUDE.md hard rule 1). Select with the mouse, or press o.
                for (i, seg) in label.split('\n').enumerate() {
                    if i > 0 {
                        out.push(std::mem::take(&mut current));
                        flush_align(&mut aligns, cur_align);
                        cur_align = chunk_align;
                    }
                    if !seg.is_empty() {
                        current.push(span(seg, s));
                    }
                }
                // A link inside a hidden spoiler dims its marker too: the
                // [n] invites an `o` that would read the invisible label.
                let marker_style = if s.spoiler && !reveal_spoilers {
                    theme.dim()
                } else {
                    link_style(theme)
                };
                current.push(Span::styled(format!(" [{}]", links.len()), marker_style));
            }
            // The thread view has the real picture beside its own caption
            // (built from the API's attachment record), so here an image
            // reference stays what it has always been: the `[image]`
            // placeholder plus a numbered link for `o` / `1`-`9`.
            Chunk::Image {
                url,
                link,
                style: s,
            } => {
                // #620: an image inside [URL=…] is anchored to that href —
                // XF renders <a href=full><img src=thumb></a> — so the
                // registered link opens the anchor, the picture still paints.
                links.push(link.clone().unwrap_or_else(|| url.clone()));
                current.push(span("[image]", s));
                // The marker dims inside a hidden spoiler like the link
                // marker does: an invisible picture must not invite o/1-9.
                let marker_style = if s.spoiler && !reveal_spoilers {
                    theme.dim()
                } else {
                    link_style(theme)
                };
                current.push(Span::styled(format!(" [{}]", links.len()), marker_style));
            }
            Chunk::Attach(id, s) => {
                current.push(span(&format!("[attachment {id}]"), s));
            }
            // #703: a rule owns its line and spans the pane. XF renders
            // `<hr />`; a fixed run of dashes mid-line is not that.
            Chunk::Rule(_) => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                    flush_align(&mut aligns, cur_align);
                }
                out.push(vec![rule.span(theme)]);
                flush_align(&mut aligns, common::bbcode::Align::Left);
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
        flush_align(&mut aligns, cur_align);
    }
    // One alignment per line, whatever happened above.
    aligns.resize(out.len(), common::bbcode::Align::Left);
    out.into_iter().zip(aligns).collect()
}

/// Back-compat wrapper kept for the golden tests and any caller that just
/// wants flat lines.
pub(crate) fn push_bbcode(
    lines: &mut Vec<Line<'static>>,
    links: &mut Vec<String>,
    src: &str,
    origin: &str,
    theme: &Theme,
    reveal_spoilers: bool,
) {
    for l in bbcode_lines(src, origin, links, theme, reveal_spoilers) {
        lines.push(Line::from(l));
    }
}

impl ThreadViewState {
    /// The post number of `posts[i]` within the whole thread. `pagination` has
    /// no `per_page`, so the last page is counted backwards from the total and
    /// earlier pages use this page's own length.
    pub fn post_number(&self, i: usize) -> u64 {
        let len = self.posts.len() as u64;
        let page = self.page.max(1) as u64;
        if self.page >= self.last_page.max(1) && self.total >= len {
            self.total - len + 1 + i as u64
        } else {
            (page - 1) * len + 1 + i as u64
        }
    }

    /// Total posts in the thread, best effort.
    pub fn post_total(&self) -> u64 {
        if self.total > 0 {
            self.total
        } else if self.thread.reply_count > 0 {
            self.thread.reply_count + 1
        } else {
            self.posts.len() as u64
        }
    }

    /// The selected post's videos, in the order it mentions them. The layout
    /// has parsed the post already; this is asked for on every frame (#200).
    pub(crate) fn selected_videos(&self) -> Cow<'_, [(String, &'static str)]> {
        match self.videos.get(self.sel_post) {
            Some(videos) => Cow::Borrowed(videos),
            None => Cow::Owned(post_videos(self.posts.get(self.sel_post))),
        }
    }

    pub fn rebuild_lines(&mut self, theme: &Theme, g: &Glyphs) {
        let width = if self.width == 0 { 80 } else { self.width } as usize;
        self.width = width as u16;
        let policy = self.images;
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut links: Vec<String> = Vec::new();
        let mut offsets: Vec<usize> = Vec::new();
        let mut slots: Vec<Slot> = Vec::new();
        // Which rows a click can mean something more specific than "this
        // post" on: the `[n] url` rows, and every row an image occupies.
        let mut link_lines: Vec<(usize, usize)> = Vec::new();
        let mut image_lines: Vec<(usize, usize)> = Vec::new();
        let mut video_lines: Vec<(usize, usize)> = Vec::new();
        let mut videos = Vec::with_capacity(self.posts.len());

        lines.push(thread_summary_line(self, theme, g, width));
        lines.push(Line::from(Span::raw("")));

        let solution_id = self.thread.solution_post_id();
        for (i, post) in self.posts.iter().enumerate() {
            offsets.push(lines.len());
            let number = self.post_number(i);
            let header_line = lines.len();
            lines.push(post_header_line(
                post,
                number,
                theme,
                width,
                &self.site.bot_user_ids,
            ));
            // Only when the payload actually carries author details; a blank
            // dim row under every header just loosens the card for nothing.
            let meta = post_meta_line(post, theme, width);
            let has_meta = meta.is_some();
            if let Some(meta) = meta {
                lines.push(meta);
            }
            // The avatar is 2 rows x 5 cells (DESIGN.md) over the header row
            // and the meta row beneath it — the initials chip's own slot plus
            // one column, so nothing reflows and the chip stays underneath as
            // the fallback. Without a meta row the second row would be body
            // text, so that post keeps the chip.
            if policy.inline()
                && has_meta
                && let Some(url) = images::avatar_url(post.user.as_ref())
            {
                slots.push(Slot {
                    line: header_line,
                    x: 1,
                    cols: images::AVATAR_COLS,
                    rows: images::AVATAR_ROWS,
                    key: url.to_string(),
                });
            }

            // The accent for the selected post is painted at draw time
            // (#25): baking it here is what forced a full re-parse of every
            // post on every `n`/`N`/click.
            let gutter_style = theme.faint();
            let gutter = |extra: Vec<Span<'static>>| -> Line<'static> {
                let mut spans = vec![
                    Span::raw(" "),
                    Span::styled(g.gutter.to_string(), gutter_style),
                    Span::raw(" "),
                ];
                spans.extend(extra);
                Line::from(spans)
            };
            let body_w = width.saturating_sub(3).max(8);

            if solution_id == Some(post.post_id) {
                lines.push(gutter(vec![Span::styled(
                    format!("{} marked solution", g.solved),
                    Style::new().fg(theme.ok).add_modifier(Modifier::BOLD),
                )]));
            }

            // #704: a post a moderator can see but an ordinary reader cannot
            // says so on its own row, above the body. The API only sends
            // what the caller may see, so this is labelling, never gating.
            if let Some(label) = post.state().label() {
                let what = match post.state() {
                    ContentState::Deleted => "deleted \u{b7} visible to moderators",
                    ContentState::Moderated => "awaiting approval \u{b7} not yet public",
                    ContentState::Visible => label,
                };
                lines.push(gutter(vec![Span::styled(
                    truncate(what, body_w),
                    Style::new().fg(theme.error).add_modifier(Modifier::BOLD),
                )]));
            }

            let post_link_base = links.len();
            // The body, with every picture drawn where the message puts it
            // (#693). XenForo renders `[ATTACH]` inline and lists only the
            // attachments the message never mentioned; this used to print
            // `[attachment 3]` in the flow and pile every picture at the
            // bottom, so a post that alternates text and screenshots read as
            // a wall of text followed by unlabelled images.
            let chunks =
                keep_video_labels(common::bbcode::render_at(&post.message, &self.site.origin));
            let imgs = post_images(post, &chunks, &self.site.origin);
            let post_videos = chunk_videos(&chunks);
            let image_count = imgs.all.len();
            let mut ord = 0usize;
            let mut run_start = 0usize;
            // Reserving the caption and rows here — not at paint time — is
            // what keeps the text after a picture from ending up underneath
            // it, and what makes scrolling, `n`/`N` and the click map agree
            // about where the picture is.
            let push_image = |lines: &mut Vec<Line<'static>>,
                              slots: &mut Vec<Slot>,
                              image_lines: &mut Vec<(usize, usize)>,
                              img: &PostImage,
                              n: usize| {
                let dims = match img.px {
                    Some((w, h)) => format!(" \u{00B7} {w}\u{00D7}{h}"),
                    None => String::new(),
                };
                let caption = format!(
                    "{} {}{dims} \u{00B7} {n} of {image_count}",
                    g.image, img.label
                );
                // The caption row is a click target on every tier: on the
                // text tier it is the only thing the picture has.
                image_lines.push((lines.len(), n));
                lines.push(gutter(vec![Span::styled(
                    truncate(&caption, body_w),
                    theme.dim(),
                )]));
                let Some(key) = img.key.clone() else {
                    return;
                };
                if !policy.inline() {
                    return;
                }
                let (cols, rows) =
                    images::fit(width as u16, img.px.unwrap_or((16, 9)), policy.font);
                let cols = cols.min(body_w as u16).max(1);
                slots.push(Slot {
                    line: lines.len(),
                    x: 3,
                    cols,
                    rows,
                    key,
                });
                for _ in 0..rows {
                    image_lines.push((lines.len(), n));
                    lines.push(gutter(Vec::new()));
                }
            };

            // #710: videos become their own playable row, the way images
            // became their own block in #693 — a link with a `[n]` marker is
            // something to read, and a video is something to press.
            // One ordered list of block positions, so a post that alternates
            // pictures and videos renders them in the order it wrote them.
            let mut blocks: Vec<(usize, Option<usize>)> = imgs
                .inline_at
                .iter()
                .map(|&at| (at, None))
                .chain(
                    post_videos
                        .iter()
                        .enumerate()
                        .map(|(n, (at, ..))| (*at, Some(n))),
                )
                .collect();
            blocks.sort_by_key(|(at, _)| *at);

            for &(at, video) in &blocks {
                // #49: media inside a hidden spoiler is not lifted out of
                // the text. The lift renders a readable caption — and, on
                // graphics tiers, the picture itself — while the text path
                // deliberately dims the `[image]` placeholder "so an
                // invisible picture must not invite o/1-9" (#621). Leaving
                // the chunk to the text path hides it black-on-black until
                // `x`, which rebuilds and lifts it then; the picture keeps
                // its place in post_images() order either way, so the `ord`
                // numbering and the digit keys stay in step.
                let hidden_media = match &chunks[at] {
                    Chunk::Image { style: s, .. } | Chunk::Link(_, _, s) | Chunk::Attach(_, s) => {
                        s.spoiler && !self.reveal_spoilers
                    }
                    _ => false,
                };
                for (logical, align) in chunk_lines_aligned(
                    &chunks[run_start..at],
                    &mut links,
                    theme,
                    self.reveal_spoilers,
                    RuleWidth::of(body_w, g),
                ) {
                    for wrapped in wrap_spans_aligned(&logical, body_w, align) {
                        lines.push(gutter(wrapped));
                    }
                }
                if hidden_media {
                    // The hidden chunk renders with the rest of the text:
                    // run_start stops AT the chunk, so the next segment or
                    // the tail pass picks it up without re-drawing anything
                    // before it (#65 — leaving run_start behind re-rendered
                    // the whole prefix, doubling text and [n] links).
                    if video.is_none() {
                        ord += 1;
                    }
                    run_start = at;
                    continue;
                }
                run_start = at + 1;
                let Some(video_n) = video else {
                    ord += 1;
                    push_image(
                        &mut lines,
                        &mut slots,
                        &mut image_lines,
                        &imgs.all[ord - 1],
                        ord,
                    );
                    continue;
                };
                // The play row. Styled like the link it is, with the play
                // glyph leading, and registered so a click plays THIS video
                // rather than the post's first.
                let site = post_videos[video_n].2;
                video_lines.push((lines.len(), video_n));
                lines.push(gutter(vec![
                    Span::styled(format!("{} ", g.play), link_style(theme)),
                    Span::styled(
                        truncate(
                            &format!("{site} video \u{2014} open"),
                            body_w.saturating_sub(2),
                        ),
                        link_style(theme).add_modifier(Modifier::BOLD),
                    ),
                ]));
            }
            for (logical, align) in chunk_lines_aligned(
                &chunks[run_start..],
                &mut links,
                theme,
                self.reveal_spoilers,
                RuleWidth::of(body_w, g),
            ) {
                for wrapped in wrap_spans_aligned(&logical, body_w, align) {
                    lines.push(gutter(wrapped));
                }
            }

            // Then the attachments the message never referenced: the
            // pictures underneath, as the site shows them, plus every
            // non-image attachment (captioned, but carrying no index — no
            // digit opens one and nothing can decode it).
            for img in imgs.all.iter().skip(imgs.inline_count()) {
                ord += 1;
                push_image(&mut lines, &mut slots, &mut image_lines, img, ord);
            }
            for att in post.attachments.iter().filter(|a| !a.is_image()) {
                let dims = match (att.width, att.height) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => format!(" \u{00B7} {w}\u{00D7}{h}"),
                    _ => String::new(),
                };
                lines.push(gutter(vec![Span::styled(
                    truncate(&format!("{} {}{dims}", g.image, att.filename), body_w),
                    theme.dim(),
                )]));
            }
            // Tier 5 (`ThreadText.dc.html`): say what the digits do, and why
            // there is no picture.
            if image_count > 0 && !policy.inline() {
                let last = image_count.min(9);
                let which = if last == 1 {
                    "1 opens it".to_string()
                } else {
                    format!("1\u{2013}{last} open them")
                };
                lines.push(gutter(vec![Span::styled(
                    truncate(
                        &format!(
                            "{which} in your browser \u{00B7} inline images need kitty, sixel or iTerm2"
                        ),
                        body_w,
                    ),
                    theme.dim(),
                )]));
            }

            lines.push(gutter(vec![Span::styled(
                format!(
                    "{} {}   {} {}",
                    g.like, post.reaction_score, g.vote, post.vote_score
                ),
                theme.dim(),
            )]));

            for (n, url) in links.iter().enumerate().skip(post_link_base) {
                link_lines.push((lines.len(), n));
                lines.push(gutter(vec![
                    Span::styled(format!("[{}] ", n + 1), Style::new().fg(theme.accent)),
                    Span::styled(truncate(url, body_w.saturating_sub(6)), link_style(theme)),
                ]));
            }

            lines.push(Line::from(Span::raw("")));
            videos.push(
                post_videos
                    .into_iter()
                    .map(|(_, url, site)| (url, site))
                    .collect(),
            );
        }

        self.lines = lines;
        self.videos = videos;
        self.links = links;
        self.post_line_offsets = offsets;
        self.image_slots = slots;
        self.link_lines = link_lines;
        self.image_lines = image_lines;
        self.video_lines = video_lines;
    }
}

/// The card stack's first line: prefix chip · forum · started by · date ·
/// views · replies, with `★ watching` pushed to the right edge.
fn thread_summary_line(
    s: &ThreadViewState,
    theme: &Theme,
    g: &Glyphs,
    width: usize,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = vec![Span::raw(" ")];
    if let Some(prefix) = &s.thread.prefix
        && !prefix.trim().is_empty()
    {
        spans.push(chrome::chip(
            theme,
            &chrome::short_prefix(prefix, &s.site.prefix_strip),
        ));
        spans.push(Span::raw(" "));
    }
    let mut meta = String::new();
    if !s.forum_title.is_empty() {
        meta.push_str(&s.forum_title);
        meta.push_str(" \u{00B7} ");
    }
    meta.push_str("started by ");
    spans.push(Span::styled(meta, theme.dim()));
    spans.push(Span::styled(
        s.thread.username.clone(),
        theme.base().add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(
        format!(
            " \u{00B7} {} \u{00B7} {} views \u{00B7} {} replies",
            fmt_date(s.thread.post_date),
            thousands(s.thread.view_count),
            thousands(s.thread.reply_count)
        ),
        theme.dim(),
    ));

    let right: Vec<Span<'static>> = if s.thread.is_watching {
        vec![
            Span::styled(g.watching.to_string(), Style::new().fg(theme.warn)),
            Span::styled(" watching ".to_string(), theme.dim()),
        ]
    } else {
        Vec::new()
    };
    justify(spans, right, width)
}

/// A post's header: the 4-cell avatar slot, the author, their chips, and the
/// timestamp + `#n` on the right.
/// `bots` are the site's bot accounts: their posts wear an `AI` chip so a
/// member never mistakes generated text for a human answer.
fn post_header_line(
    post: &Post,
    number: u64,
    theme: &Theme,
    width: usize,
    bots: &[u32],
) -> Line<'static> {
    let mut spans = vec![
        Span::raw(" "),
        // Phase 3 paints an avatar image over exactly these four cells; the
        // initials chip is the same size so nothing reflows when it does.
        chrome::initials_chip(theme, &post.username),
        Span::raw("  "),
        chrome::username_span(
            theme,
            &post.username,
            post.author_banned(),
            theme.base().add_modifier(Modifier::BOLD),
        ),
    ];
    if bots.contains(&post.user_id) {
        spans.push(Span::raw(" "));
        spans.push(chrome::chip_active(theme, "AI"));
    }
    if post.user.as_ref().is_some_and(|u| u.is_staff) {
        spans.push(Span::raw(" "));
        spans.push(chrome::chip(theme, "STAFF"));
    }
    // #706: a struck-through name reads as "banned" on its own, but only
    // once you know the convention — the chip is what teaches it.
    if post.author_banned() {
        spans.push(Span::raw(" "));
        spans.push(chrome::chip(theme, "BANNED"));
    }
    let right = vec![
        Span::styled(fmt_stamp(post.post_date), theme.dim()),
        Span::styled(format!("   #{number} "), theme.dim()),
    ];
    justify(spans, right, width)
}

/// The dim line under a post header: the author's title, post count, join date.
fn post_meta_line(post: &Post, theme: &Theme, width: usize) -> Option<Line<'static>> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(u) = &post.user {
        if !u.custom_title.trim().is_empty() {
            parts.push(u.custom_title.clone());
        }
        if u.message_count > 0 {
            parts.push(format!("{} posts", thousands(u.message_count)));
        }
        if u.register_date > 0 {
            parts.push(format!("joined {}", fmt_date(u.register_date)));
        }
    }
    if parts.is_empty() && post.attach_count > 0 {
        parts.push(format!("{} attachments", post.attach_count));
    }
    if parts.is_empty() {
        return None;
    }
    let text = truncate(&parts.join(" \u{00B7} "), width.saturating_sub(8));
    Some(Line::from(vec![
        // Aligned under the username, not the avatar slot.
        Span::raw("       "),
        Span::styled(text, theme.dim()),
    ]))
}

/// Left spans, then padding, then right spans — clipped to `width` with the
/// left side losing cells first (the right side is short and load-bearing).
fn justify(left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let lw: usize = left.iter().map(Span::width).sum();
    let rw: usize = right.iter().map(Span::width).sum();
    if rw == 0 {
        return Line::from(clip_to(left, width));
    }
    if lw + rw < width {
        let mut spans = left;
        spans.push(Span::raw(" ".repeat(width - lw - rw)));
        spans.extend(right);
        return Line::from(spans);
    }
    if rw + 2 <= width {
        let mut spans = clip_to(left, width - rw - 1);
        let used: usize = spans.iter().map(Span::width).sum();
        spans.push(Span::raw(" ".repeat((width - rw).saturating_sub(used))));
        spans.extend(right);
        return Line::from(spans);
    }
    Line::from(clip_to(left, width))
}

fn clip_to(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    let mut out = Vec::with_capacity(spans.len());
    let mut used = 0usize;
    for s in spans {
        let w = s.width();
        if used + w <= max {
            used += w;
            out.push(s);
            continue;
        }
        let room = max - used;
        if room > 0 {
            let text = chrome::take_cells(&s.content, room);
            out.push(Span::styled(text, s.style));
        }
        break;
    }
    out
}

pub fn thread_view_key(s: &mut ThreadViewState, key: KeyEvent) -> Action {
    // Any key that is not the second `D` disarms the delete confirmation
    // (#708): an armed destructive key must not survive the reader moving on.
    if !matches!(key.code, KeyCode::Char('D')) {
        s.confirm_delete = None;
    }
    if s.link_popup {
        return link_popup_key(&s.links, &mut s.link_popup, &mut s.sel_local, key);
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('h') | KeyCode::Left => Action::PopScreen,
        KeyCode::Up | KeyCode::Char('k') => {
            s.scroll = s.scroll.saturating_sub(1);
            Action::None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            s.scroll = s.scroll.saturating_add(1);
            Action::None
        }
        KeyCode::PageUp => {
            s.scroll = s.scroll.saturating_sub(super::page_step(s.view_rows));
            Action::None
        }
        KeyCode::PageDown => {
            s.scroll = s.scroll.saturating_add(super::page_step(s.view_rows));
            Action::None
        }
        KeyCode::Char('[') => {
            if s.loading {
                return Action::Notice("Already loading — one moment.".into());
            }
            if s.page > 1 {
                s.loading = true;
                Action::LoadThread(s.thread.thread_id, s.page - 1)
            } else {
                Action::None
            }
        }
        KeyCode::Char(']') => {
            if s.loading {
                return Action::Notice("Already loading — one moment.".into());
            }
            if s.page < s.last_page {
                s.loading = true;
                Action::LoadThread(s.thread.thread_id, s.page + 1)
            } else {
                Action::None
            }
        }
        KeyCode::Char('r') if s.thread.can_reply() => Action::StartReply(s.thread.clone()),
        KeyCode::Char('r') => Action::Notice("You cannot reply to this thread.".into()),
        // #708: edit, delete and mark-solution, each offered only where the
        // API said this reader may — the server enforces regardless, so
        // these gates are about not advertising a key that will 403.
        KeyCode::Char('e') => match s.posts.get(s.sel_post) {
            Some(post) if post.can_edit => {
                Action::StartEditPost(s.thread.clone(), Box::new(post.clone()))
            }
            Some(_) => Action::Notice("You cannot edit that post.".into()),
            None => Action::None,
        },
        // #122: `S` was offered nowhere and gated by nothing, and the API
        // call is a TOGGLE — a stray press un-marked a real solution, and a
        // reader with no right to it fired a doomed write.
        KeyCode::Char('S') => match s.posts.get(s.sel_post) {
            Some(post) if can_mark_solution(s, post) => Action::MarkSolution {
                post_id: post.post_id,
                thread_id: s.thread.thread_id,
            },
            Some(_) if !s.thread.allows_question_actions() => {
                Action::Notice("Only a question thread has a solution to mark.".into())
            }
            Some(_) => Action::Notice("You cannot mark the solution here.".into()),
            None => Action::None,
        },
        // Two presses: the first arms, the second deletes. Any other key
        // disarms it (below), so a stray `D` cannot delete a post.
        KeyCode::Char('D') => match s.posts.get(s.sel_post) {
            Some(post) if post.can_soft_delete => {
                let id = post.post_id;
                if s.confirm_delete == Some(id) {
                    s.confirm_delete = None;
                    Action::DeletePost {
                        post_id: id,
                        thread_id: s.thread.thread_id,
                    }
                } else {
                    s.confirm_delete = Some(id);
                    Action::Notice("Press D again to delete this post.".into())
                }
            }
            Some(_) => Action::Notice("You cannot delete that post.".into()),
            None => Action::None,
        },
        // `Q` quotes the selected post into a reply (#707) — `q` is taken by
        // "back", and quoting is the reply path, not a separate screen.
        // #710/#711: open the selected post's first video. `W`, not `V` —
        // `v`/`V` are the vote pair, and shadowing a vote is exactly the key
        // collision the dispatch test exists to catch.
        KeyCode::Char('W') => match s.selected_videos().first() {
            Some((url, site)) => Action::PlayVideo {
                url: url.clone(),
                title: format!("{site} video"),
            },
            None => Action::Notice("No video in this post.".into()),
        },
        KeyCode::Char('Q') if !s.thread.can_reply() => {
            Action::Notice("You cannot reply to this thread.".into())
        }
        KeyCode::Char('Q') => match s.posts.get(s.sel_post) {
            Some(post) => Action::StartReplyQuoting(s.thread.clone(), Box::new(post.clone())),
            None => Action::Notice("No post selected to quote.".into()),
        },
        // `r` is taken by "reply", so retrying a failed load (or, while
        // there is no error, a manual refresh of the current page) is
        // `R`/F5 — same convention as the conversations list's refresh
        // (issue #604: the panel used to advertise "[/] to change page" on
        // the very first load's failure, when `last_page` is still 0 and
        // both keys are inert, with no way to retry short of Esc).
        // Issue #621: `x` reveals (or re-hides) [SPOILER] bodies. Flipping
        // the flag alone changes nothing on screen — `lines` is cached — so
        // `width = 0` forces `rebuild_lines`, the same trick the image
        // policy change uses.
        KeyCode::Char('x') => {
            s.reveal_spoilers = !s.reveal_spoilers;
            s.width = 0;
            Action::None
        }
        KeyCode::Char('R') | KeyCode::F(5) => {
            if s.loading {
                return Action::Notice("Already loading — one moment.".into());
            }
            s.loading = true;
            Action::LoadThread(s.thread.thread_id, s.page)
        }
        KeyCode::Enter if s.error.is_some() => {
            if s.loading {
                return Action::Notice("Already loading — one moment.".into());
            }
            s.loading = true;
            Action::LoadThread(s.thread.thread_id, s.page)
        }
        KeyCode::Char('p') => {
            if let Some(post) = s.posts.get(s.sel_post) {
                Action::OpenProfile(post.user_id, post.username.clone())
            } else {
                Action::OpenProfile(s.thread.user_id, s.thread.username.clone())
            }
        }
        KeyCode::Char('P') => Action::OpenProfile(s.thread.user_id, s.thread.username.clone()),
        KeyCode::Char('l') => match s.posts.get(s.sel_post).or_else(|| s.posts.first()) {
            Some(post) if post.can_react() => Action::ReactPost(post.post_id),
            Some(_) => Action::Notice("You cannot react to this post.".into()),
            None => Action::None,
        },
        KeyCode::Char('v') => match s.posts.get(s.sel_post) {
            Some(post) if post.can_vote("up") => Action::VotePost(post.post_id, "up".into()),
            Some(_) => Action::Notice("You cannot upvote this post.".into()),
            None => Action::None,
        },
        KeyCode::Char('V') => match s.posts.get(s.sel_post) {
            Some(post) if post.can_vote("down") => Action::VotePost(post.post_id, "down".into()),
            Some(_) => Action::Notice("You cannot downvote this post.".into()),
            None => Action::None,
        },
        KeyCode::Char('n') => {
            if s.sel_post + 1 < s.posts.len() {
                s.sel_post += 1;
                // The gutter follows the selection at paint time (#25), so
                // there is nothing to invalidate here — the lines are the
                // same lines the old selection drew.
                if let Some(&line) = s.post_line_offsets.get(s.sel_post) {
                    s.scroll = line;
                }
            }
            Action::None
        }
        KeyCode::Char('N') => {
            if s.sel_post > 0 {
                s.sel_post -= 1;
                if let Some(&line) = s.post_line_offsets.get(s.sel_post) {
                    s.scroll = line;
                }
            }
            Action::None
        }
        KeyCode::Char('m') => Action::MarkThreadRead(s.thread.thread_id),
        KeyCode::Char('o') => open_link_popup(&s.links, &mut s.link_popup, &mut s.sel_local),
        KeyCode::Char('u') => match s
            .posts
            .get(s.sel_post)
            .and_then(|p| p.view_url.clone())
            .or_else(|| s.thread.view_url.clone())
        {
            Some(url) => Action::OpenUrl(url),
            None => Action::None,
        },
        // XenForo's REST API exposes no thread-watch endpoint. Keep the
        // unsupported lowercase key explicit rather than silently ignoring a
        // command the old key contract treated as advertised.
        KeyCode::Char('w') => Action::Notice("Thread watching is not available here.".into()),
        // `1`-`9` open the nth picture of the selected post - the same
        // numbering the caption lines print, on every tier, and now in the
        // client's own viewer rather than a browser (#693/#697). The
        // numbering follows DISPLAY order (the message's own images first,
        // then the attachments it never referenced), so the digit under a
        // caption is the picture above it.
        KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
            open_post_image(s, c.to_digit(10).unwrap_or(0) as usize)
        }
        // Enter on a post with pictures opens the first one - the standing
        // "Enter-to-expand an image is not implemented" gap (#693). With no
        // picture it stays what it was: nothing.
        KeyCode::Enter => open_post_image(s, 1),
        _ => Action::None,
    }
}

/// What the nth picture of the selected post opens in (#693's numbering).
/// Digits reach ordinals 1-9; the click map names any of a post's pictures
/// through `Screen::open_image`, so a 10th+ caption is not a dead target
/// (#51).
pub(crate) fn open_post_image(s: &ThreadViewState, n: usize) -> Action {
    if n == 0 {
        return Action::None;
    }
    let Some(post) = s.posts.get(s.sel_post) else {
        return Action::None;
    };
    let chunks = common::bbcode::render(&post.message);
    let imgs = post_images(post, &chunks, &s.site.origin);
    match imgs.all.get(n - 1) {
        Some(img) => match image_open_for_post(post, img) {
            Some(open) => Action::OpenImage(open),
            // Nothing to paint: the browser is all it ever had.
            None => match img.open_url.clone() {
                Some(url) => Action::OpenUrl(url),
                None => Action::None,
            },
        },
        None => Action::None,
    }
}

/// `o`: list the links, or say that there are none.
pub(super) fn open_link_popup(links: &[String], open: &mut bool, sel: &mut usize) -> Action {
    if links.is_empty() {
        return Action::Notice("No links on this page.".into());
    }
    *sel = (*sel).min(links.len() - 1);
    *open = true;
    Action::None
}

/// The links popup's keys, for a thread and for a conversation.
pub(super) fn link_popup_key(
    links: &[String],
    open: &mut bool,
    sel: &mut usize,
    key: KeyEvent,
) -> Action {
    if links.is_empty() {
        *open = false;
        return Action::None;
    }
    *sel = (*sel).min(links.len() - 1);
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => *open = false,
        KeyCode::Up | KeyCode::Char('k') => *sel = sel.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => *sel = (*sel + 1).min(links.len() - 1),
        KeyCode::Enter => {
            *open = false;
            return Action::OpenUrl(links[*sel].clone());
        }
        _ => {}
    }
    Action::None
}

pub(super) fn link_popup_hints() -> Hints {
    Hints::with_short(
        &[("Enter", "open"), ("j/k", "move"), ("Esc", "close")],
        &[("Enter", "open"), ("j/k", ""), ("Esc", "close")],
        0,
    )
}

/// The reader may mark (or unmark) `post` as the solution — the parts of
/// `QuestionHandler::canMarkPostAsSolution` the client can know: signed in,
/// a question thread whose forum allows question actions, a visible post,
/// and the thread's own author or a moderator. The server still decides;
/// this keeps the key off the bar where it would only 403 (#122).
fn can_mark_solution(s: &ThreadViewState, post: &Post) -> bool {
    s.viewer_id != 0
        && s.thread.allows_question_actions()
        && post.state().is_visible()
        && (s.thread.user_id == s.viewer_id || s.viewer_moderates)
}

pub fn thread_view_hints(s: &ThreadViewState) -> Hints {
    // Issue #604: while an error is showing, the ordinary key bar (Reply,
    // like/vote, page keys that may not even be live yet) describes actions
    // over content that never loaded — advertise the one key that works.
    if s.error.is_some() {
        return Hints::with_short(
            &[("R", "retry"), ("Esc", "back")],
            &[("R", "retry"), ("Esc", "back")],
            0,
        );
    }
    if s.link_popup {
        return link_popup_hints();
    }
    // #708: the post-specific keys are advertised only where the API said
    // this reader may use them — a cap that 403s is the bug #561 fixed.
    let sel = s.posts.get(s.sel_post);
    let can_edit = sel.is_some_and(|p| p.can_edit);
    let can_delete = sel.is_some_and(|p| p.can_soft_delete);
    let can_reply = s.thread.can_reply();
    let can_react = sel.is_some_and(|p| p.can_react());
    let can_upvote = sel.is_some_and(|p| p.can_vote("up"));
    let can_downvote = sel.is_some_and(|p| p.can_vote("down"));
    // #716: say so where the reader would look. A draft they forgot about is
    // otherwise reachable only by pressing `r` and being surprised.
    let reply_cap = if s.has_draft { "resume draft" } else { "reply" };
    let mut keys: Vec<(&str, &str)> = Vec::with_capacity(16);
    if can_reply {
        keys.extend_from_slice(&[("r", reply_cap), ("Q", "quote")]);
    }
    // #710: only where there is something to play — a cap for a post with no
    // video is a cap that does nothing.
    if !s.selected_videos().is_empty() {
        keys.push(("W", "open video"));
    }
    if can_edit {
        keys.push(("e", "edit"));
    }
    if can_delete {
        keys.push((
            "D",
            if s.confirm_delete.is_some() {
                "confirm"
            } else {
                "delete"
            },
        ));
    }
    if let Some(post) = sel.filter(|p| can_mark_solution(s, p)) {
        // The call toggles, so the cap says which way this press goes.
        keys.push((
            "S",
            if s.thread.solution_post_id() == Some(post.post_id) {
                "unmark solution"
            } else {
                "solution"
            },
        ));
    }
    keys.extend_from_slice(&[("j/k", "scroll"), ("n/N", "post")]);
    if can_react {
        keys.push(("l", "like"));
    }
    if can_upvote {
        keys.push(("v", "vote"));
    }
    if can_downvote && !can_upvote {
        keys.push(("V", "downvote"));
    }
    keys.extend_from_slice(&[
        ("o", "links"),
        ("x", if s.reveal_spoilers { "hide" } else { "reveal" }),
        ("u", "web"),
        ("Esc", "back"),
    ]);
    let mut short = Vec::with_capacity(8);
    if can_reply {
        short.push(("r", "reply"));
    }
    short.extend_from_slice(&[("j/k", ""), ("n/N", "post")]);
    if can_react {
        short.push(("l", "like"));
    }
    short.extend_from_slice(&[
        ("o", "links"),
        ("x", if s.reveal_spoilers { "hide" } else { "reveal" }),
        ("Esc", "back"),
    ]);
    // A permission change may make edit/delete/video the primary action.
    // Keep that same primary cap first in both width variants.
    if short.first().map(|(key, _)| key) != keys.first().map(|(key, _)| key)
        && let Some(primary) = keys.first()
    {
        short.insert(0, *primary);
    }
    Hints {
        keys,
        short,
        primary: 0,
    }
}

pub fn thread_view_crumb(s: &ThreadViewState) -> String {
    s.thread.title.clone()
}

pub fn render_thread_view(
    s: &mut ThreadViewState,
    f: &mut ratatui::Frame,
    area: Rect,
    theme: &Theme,
    g: &Glyphs,
    hits: &mut HitMap,
) {
    let total = s.post_total();
    let right = format!(
        "{total} posts \u{00B7} page {} of {}",
        s.page.max(1),
        s.last_page.max(1)
    );
    let bottom = if s.posts.is_empty() {
        None
    } else {
        Some(format!(
            "post {} of {total}",
            s.post_number(s.sel_post.min(s.posts.len() - 1))
        ))
    };
    let block = chrome::panel(
        theme,
        g,
        &truncate(&s.thread.title, 60),
        true,
        Some(&right),
        bottom.as_deref(),
    );
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Cleared before every early return: a stale rect from the previous frame
    // would have the app paint an image over a spinner or an error.
    s.image_requests.clear();
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if s.loading && s.posts.is_empty() {
        f.render_widget(
            Paragraph::new(format!(
                "{} Loading thread…",
                chrome::spinner(g, chrome::spinner_tick())
            ))
            .style(theme.dim()),
            inner,
        );
        return;
    }
    if let Some(err) = &s.error {
        // `[`/`]` are only real once `last_page` is known — a failed FIRST
        // load leaves it at its `Default` of 0, so advertising "[/] to
        // change page" described two dead keys with no way to retry short
        // of Esc (issue #604).
        let hint = if s.last_page > 1 {
            "\n\nPress R to retry \u{00B7} [/] to change page."
        } else {
            "\n\nPress R to retry."
        };
        f.render_widget(
            Paragraph::new(format!("Error: {err}{hint}")).style(Style::new().fg(theme.error)),
            inner,
        );
        return;
    }

    // Lines are wrapped to a fixed width, so a resize has to rebuild them.
    if s.width != inner.width {
        s.width = inner.width;
        s.rebuild_lines(theme, g);
    }

    s.view_rows = inner.height as usize;
    let max_scroll = s.lines.len().saturating_sub(s.view_rows);
    if s.scroll > max_scroll {
        s.scroll = max_scroll;
    }
    // Sliced, not `Paragraph::scroll`: that offset is a `u16`, and a post on
    // this site can wrap past 65,536 rows (issue #558).
    let mut window = crate::editor::visible_window(&s.lines, s.scroll, inner.height);
    // The selected post's gutter, painted rather than baked (#25): `n`, `N`
    // and a click change only this paint, not the laid-out lines, so none of
    // them needs `rebuild_lines` (and its per-post `bbcode::render_at`) to
    // run again.
    let sel = s.sel_post.min(s.posts.len().saturating_sub(1));
    let sel_start = s.post_line_offsets.get(sel).copied().unwrap_or(0);
    let sel_end = s
        .post_line_offsets
        .get(sel + 1)
        .copied()
        .unwrap_or(s.lines.len());
    super::paint_selection_gutter(
        &mut window,
        s.scroll,
        sel_start..sel_end,
        g.gutter,
        Style::new().fg(theme.accent),
    );
    f.render_widget(Paragraph::new(window), inner);

    // Hits, in the order that makes the topmost one the most specific: the
    // post card under every row it owns, then the link and image rows over
    // it. `post_line_offsets` is the card boundary list `n`/`N` navigate by,
    // so this and the keyboard always agree about which post a row is in.
    for row in 0..inner.height {
        let line = s.scroll + row as usize;
        if line >= s.lines.len() {
            break;
        }
        let Some(post) = s.post_line_offsets.iter().rposition(|&start| start <= line) else {
            continue;
        };
        hits.push(
            Rect::new(inner.x, inner.y + row, inner.width, 1),
            Hit::Post(post),
        );
    }
    for &(line, n) in &s.link_lines {
        if line < s.scroll || line >= s.scroll + inner.height as usize {
            continue;
        }
        let Some(url) = s.links.get(n) else { continue };
        let y = inner.y + (line - s.scroll) as u16;
        hits.push(
            Rect::new(inner.x, y, inner.width, 1),
            Hit::Link(url.clone()),
        );
    }
    link_marker_hits(&s.lines, s.scroll, &s.links, inner, theme, hits);
    for &(line, n) in &s.image_lines {
        if line < s.scroll || line >= s.scroll + inner.height as usize {
            continue;
        }
        let y = inner.y + (line - s.scroll) as u16;
        hits.push(Rect::new(inner.x, y, inner.width, 1), Hit::Image(n));
    }
    // #710: the play rows. After the image rows, so a row that is somehow
    // both answers as the video it is.
    for &(line, n) in &s.video_lines {
        if line < s.scroll || line >= s.scroll + inner.height as usize {
            continue;
        }
        let y = inner.y + (line - s.scroll) as u16;
        hits.push(Rect::new(inner.x, y, inner.width, 1), Hit::Video(n));
    }

    // What the reader has actually had on screen (#694): the newest post
    // whose card has scrolled into view. This is the date the thread is
    // marked read up to, so a half-read thread stays half unread.
    {
        let bottom = s.scroll + inner.height as usize;
        let mut seen = s.seen_date;
        for (i, &line) in s.post_line_offsets.iter().enumerate() {
            if line < bottom
                && let Some(post) = s.posts.get(i)
            {
                seen = seen.max(post.post_date);
            }
        }
        s.seen_date = seen;
    }

    // Translate the reserved slots into absolute screen rects for the app to
    // paint. A slot that is only partly on screen is dropped rather than
    // clipped: kitty and sixel paint pixels, not cells, and half an image
    // would spill over the panel border.
    if s.images.inline() {
        let scroll = s.scroll;
        let mut reqs: Vec<images::Request> = Vec::with_capacity(s.image_slots.len());
        for slot in &s.image_slots {
            if slot.line < scroll {
                continue;
            }
            let y = inner.y as usize + (slot.line - scroll);
            if y + slot.rows as usize > inner.bottom() as usize {
                continue;
            }
            let x = inner.x as usize + slot.x as usize;
            if x + slot.cols as usize > inner.right() as usize {
                continue;
            }
            reqs.push(images::Request {
                key: slot.key.clone(),
                rect: Rect::new(x as u16, y as u16, slot.cols, slot.rows),
                full: false,
            });
        }
        s.image_requests = reqs;
    }

    if s.link_popup {
        render_link_popup(&s.links, s.sel_local, f, area, theme, g, hits);
    }
}

/// The links popup over `area`, for a thread and for a conversation.
pub(super) fn render_link_popup(
    links: &[String],
    sel: usize,
    f: &mut ratatui::Frame,
    area: Rect,
    theme: &Theme,
    g: &Glyphs,
    hits: &mut HitMap,
) {
    let popup_area =
        super::centered_box(area, area.width.min(70), (links.len() as u16 + 4).min(20));
    let popup = chrome::panel(
        theme,
        g,
        "Links",
        true,
        Some("Enter open \u{00B7} Esc close"),
        None,
    );
    let p_inner = popup.inner(popup_area);
    f.render_widget(ratatui::widgets::Clear, popup_area);
    f.render_widget(popup, popup_area);
    let items: Vec<ListItem> = links
        .iter()
        .enumerate()
        .map(|(i, url)| {
            ListItem::new(Line::from(vec![
                Span::styled(format!(" [{}] ", i + 1), Style::new().fg(theme.accent)),
                Span::styled(url.clone(), link_style(theme)),
            ]))
        })
        .collect();
    let sel = sel.min(links.len().saturating_sub(1));
    let mut state = ListState::default().with_selected(Some(sel));
    f.render_stateful_widget(
        List::new(items).highlight_style(theme.selected()),
        p_inner,
        &mut state,
    );
    // The popup is an overlay of this screen's own: clicking a row opens
    // that link, and clicking anywhere else — including its own border
    // and empty rows — closes it, rather than reaching a post behind it.
    hits.push(area, Hit::CloseOverlay);
    hits.rows(p_inner, state.offset(), links.len(), |i| {
        Hit::Link(links[i].clone())
    });
}

/// Inline link markers. A link inside a post body renders as `label [n]`
/// (hard rule 1 forbids OSC 8 in span content), so the bracketed number IS
/// the clickable part of that link — the `[n] url` rows under a thread's post
/// are the other half of the same affordance.
pub(super) fn link_marker_hits(
    lines: &[Line<'static>],
    scroll: usize,
    links: &[String],
    area: Rect,
    theme: &Theme,
    hits: &mut HitMap,
) {
    let link_mark = link_style(theme);
    for (row, line) in lines
        .iter()
        .skip(scroll)
        .take(area.height as usize)
        .enumerate()
    {
        let mut x = area.x;
        for span in &line.spans {
            let w = cell_width(&span.content) as u16;
            // The underline is what makes a marker a marker on the mono
            // tier: there `link` and body text are both Color::Reset, so
            // keying on the foreground alone turned every literal "[1]" in
            // a pasted log into a clickable link (#50). theme.link() never
            // omits it, and no body/code/dim style carries it.
            if span.style.fg == link_mark.fg
                && span.style.add_modifier.contains(Modifier::UNDERLINED)
                && let Some(n) = link_marker_index(&span.content)
                && let Some(url) = links.get(n - 1)
            {
                hits.push(
                    Rect::new(x, area.y + row as u16, w, 1),
                    Hit::Link(url.clone()),
                );
            }
            x = x.saturating_add(w);
        }
    }
}

/// The 1-based link number in an inline `[12]` marker — the shape
/// `chunk_lines` writes after a link's label (`wrap_spans` may have taken the
/// space before it into a span of its own). Callers also require the span to
/// carry the link colour and the number to name a real link, so a `[12]`
/// sitting in ordinary body text is not mistaken for one. The `[n] url` rows
/// under a post keep their trailing space, so they never match here — they
/// are registered whole, from `link_lines`.
fn link_marker_index(span: &str) -> Option<usize> {
    let inner = span.strip_prefix('[')?.strip_suffix(']')?;
    if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    inner.parse::<usize>().ok().filter(|n| *n > 0)
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    if cell_width(s) <= max {
        s.to_string()
    } else if max == 0 {
        String::new()
    } else {
        // Cells, not chars: reserve exactly one cell for the ellipsis so a
        // wide character never straddles it (issue #511). The cut walks
        // grapheme clusters so its width agrees with `cell_width` of the
        // whole result — a per-char walk under-measures an emoji presentation
        // sequence and returns `max + 1` cells (issue #595).
        let cut = chrome::take_cells(s, max - 1);
        format!("{cut}\u{2026}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glyph::UNICODE;
    use crate::screens::{Screen, home_state};
    use common::models::{Node, Post, Thread, User};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyEvent, KeyModifiers};

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn text(line: &Line<'static>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// Column (cell) index of `needle`, not the byte offset `str::find`
    /// returns — every glyph in this grammar is multi-byte and single-cell.
    fn col(s: &str, needle: &str) -> Option<usize> {
        s.find(needle).map(|b| s[..b].chars().count())
    }

    // ---------- row grammar ----------

    #[test]
    fn wide_grammar_matches_the_reference_artboard_columns() {
        // Main.dc.html: 120-column screen, 37-wide Forums pane, 83-wide list
        // pane -> 81 inner cells.
        let gram = Grammar::for_width(120);
        assert_eq!(gram, Grammar::Wide);
        assert_eq!(gram.fixed(), 37);
        assert_eq!(gram.title_width(81), 44);

        let theme = Theme::truecolor();
        let head = thread_list_header(&theme, gram, 81);
        let h = text(&head);
        assert_eq!(h.chars().count(), 81);
        assert_eq!(col(&h, "Thread"), Some(5));
        assert_eq!(col(&h, "Started by"), Some(51));
        assert_eq!(col(&h, "Replies"), Some(65));
        assert_eq!(col(&h, "Active"), Some(74));
        assert!(
            !h.contains('\u{2026}'),
            "the column header must never be clipped: {h}"
        );
    }

    #[test]
    fn narrow_grammar_matches_the_reference_artboard_columns() {
        // Narrow.dc.html: 80 columns, one pane -> 78 inner cells.
        let gram = Grammar::for_width(80);
        assert_eq!(gram, Grammar::Narrow);
        assert_eq!(gram.fixed(), 29);
        assert_eq!(gram.title_width(78), 49);

        let theme = Theme::truecolor();
        let t = Thread {
            title: "How do I control MS edge update schedule?".into(),
            username: "HItest".into(),
            prefix: Some("Windows 11".into()),
            reply_count: 27,
            is_unread: true,
            discussion_open: true,
            ..Default::default()
        };
        let row = text(&thread_row(
            &t,
            &theme,
            &UNICODE,
            &SiteConfig::windowsforum(),
            gram,
            78,
        ));
        assert_eq!(row.chars().count(), 78);
        assert_eq!(col(&row, "HItest"), Some(56));
        // Replies are right-aligned in a 4-cell column ending at 69.
        assert_eq!(col(&row, "27"), Some(68));
    }

    #[test]
    fn thread_row_puts_every_column_where_the_artboard_does() {
        let theme = Theme::truecolor();
        let t = Thread {
            title: "How do I control MS edge update schedule?".into(),
            username: "HItest".into(),
            prefix: Some("Windows 11".into()),
            reply_count: 27,
            is_unread: true,
            discussion_open: true,
            ..Default::default()
        };
        let line = thread_row(
            &t,
            &theme,
            &UNICODE,
            &SiteConfig::windowsforum(),
            Grammar::Wide,
            81,
        );
        let row = text(&line);
        assert_eq!(line.width(), 81, "{row}");
        assert_eq!(&row[..1], " ");
        assert_eq!(row.chars().nth(1), Some('\u{25CF}'), "unread column: {row}");
        // The prefix chip is inline, inside the title field.
        assert_eq!(col(&row, " Win11 "), Some(5));
        assert_eq!(col(&row, "How do I"), Some(13));
        assert_eq!(col(&row, "HItest"), Some(51));
        assert_eq!(col(&row, "27"), Some(70));
    }

    /// A CJK title must still be billed by cell width, not char count: 17
    /// ideographs are 34 cells, not 17, so the row must clip further than an
    /// ASCII title of the same char length would, and the row's own
    /// exact-width contract must still hold (issue #511).
    #[test]
    fn thread_row_keeps_exact_width_with_a_cjk_title() {
        let theme = Theme::truecolor();
        let t = Thread {
            title: "视频编辑软件推荐帮助教程升级指南".into(),
            username: "HItest".into(),
            reply_count: 27,
            is_unread: true,
            discussion_open: true,
            ..Default::default()
        };
        let line = thread_row(
            &t,
            &theme,
            &UNICODE,
            &SiteConfig::windowsforum(),
            Grammar::Wide,
            81,
        );
        assert_eq!(line.width(), 81, "{}", text(&line));
    }

    /// A moderator-visible thread can carry both a state chip and a prefix;
    /// the second chip must add to, not replace, the first chip's width.
    #[test]
    fn thread_row_keeps_exact_width_with_state_and_prefix_chips() {
        let theme = Theme::truecolor();
        let t = Thread {
            title: "Awaiting approval thread".into(),
            username: "moderator".into(),
            discussion_state: "deleted".into(),
            prefix: Some("Windows 11".into()),
            reply_count: 4,
            ..Default::default()
        };
        for inner in 42usize..=120 {
            for gram in [Grammar::Narrow, Grammar::Wide] {
                let line = thread_row(
                    &t,
                    &theme,
                    &UNICODE,
                    &SiteConfig::windowsforum(),
                    gram,
                    inner,
                );
                assert_eq!(
                    line.width(),
                    inner,
                    "state + prefix at inner {inner}: {}",
                    text(&line)
                );
            }
        }
    }

    #[test]
    fn thread_row_clips_the_title_and_keeps_the_row_width() {
        let theme = Theme::truecolor();
        let t = Thread {
            title: "Windows Incredibly Slow To Start; Constantly Locks Up; Phone Link Never Works"
                .into(),
            username: "Starwind Amada".into(),
            reply_count: 1,
            ..Default::default()
        };
        for inner in [40usize, 60, 71, 78, 81, 120] {
            for gram in [Grammar::Wide, Grammar::Narrow] {
                let line = thread_row(
                    &t,
                    &theme,
                    &UNICODE,
                    &SiteConfig::windowsforum(),
                    gram,
                    inner,
                );
                assert_eq!(line.width(), inner, "{gram:?} at inner {inner}");
            }
        }
        let row = text(&thread_row(
            &t,
            &theme,
            &UNICODE,
            &SiteConfig::windowsforum(),
            Grammar::Wide,
            81,
        ));
        assert!(
            row.contains('\u{2026}'),
            "long titles clip with an ellipsis"
        );
        // The author column clips too rather than pushing the age column.
        assert_eq!(col(&row, "Starwind"), Some(51));
        assert_eq!(row.chars().count(), 81);
    }

    #[test]
    fn type_mark_covers_every_thread_kind_including_closed() {
        let theme = Theme::truecolor();
        let open = Thread {
            discussion_open: true,
            ..Default::default()
        };
        let mark = |t: &Thread| type_mark(t, &theme, &UNICODE).0;

        // A plain open discussion has no type glyph at all.
        assert_eq!(mark(&open), " ");
        // Closed threads are the last arm: everything else outranks them.
        let closed = Thread {
            discussion_open: false,
            ..Default::default()
        };
        assert_eq!(mark(&closed), UNICODE.locked);
        assert_eq!(
            mark(&Thread {
                sticky: true,
                ..closed.clone()
            }),
            UNICODE.sticky,
            "sticky outranks locked"
        );
        assert_eq!(
            mark(&Thread {
                discussion_type: "article".into(),
                ..closed.clone()
            }),
            UNICODE.article,
            "article outranks locked"
        );
        // ...and it reaches the rendered row, dim, in the type column.
        let row = text(&thread_row(
            &closed,
            &theme,
            &UNICODE,
            &SiteConfig::windowsforum(),
            Grammar::Wide,
            81,
        ));
        assert_eq!(row.chars().nth(3), Some('\u{2298}'), "type column: {row}");
    }

    /// Live titles carrying an emoji presentation sequence (base + U+FE0F):
    /// unicode-width bills `™\u{FE0F}` as 2 cells for the string but 1 + 0 per
    /// char, so the old per-char cut returned `max + 1` cells and the row's
    /// padding subtraction underflowed — a panic inside `draw` (issue #595).
    #[test]
    fn thread_row_keeps_exact_width_with_a_variation_selector_title() {
        let theme = Theme::truecolor();
        for title in [
            "Mica\u{2122}\u{FE0F} App: The Beauty of Doing Nothing in Windows 11",
            "\u{26A0}\u{FE0F}SEVERE Windows 11 bug corrupts data on write",
            "\u{2139}\u{FE0F} BSOD AI Analyzer Tools",
        ] {
            let t = Thread {
                title: title.into(),
                username: "kemical".into(),
                reply_count: 27,
                is_unread: true,
                discussion_open: true,
                ..Default::default()
            };
            for inner in 40usize..=120 {
                for gram in [Grammar::Wide, Grammar::Narrow] {
                    let line = thread_row(
                        &t,
                        &theme,
                        &UNICODE,
                        &SiteConfig::windowsforum(),
                        gram,
                        inner,
                    );
                    if gram.title_width(inner) >= 4 {
                        assert_eq!(line.width(), inner, "{title:?} {gram:?} at inner {inner}");
                    } else {
                        // Degenerate panel: the title-only row is never padded,
                        // but must still never exceed the panel.
                        assert!(line.width() <= inner, "{title:?} {gram:?} at inner {inner}");
                    }
                }
            }
        }
    }

    /// `truncate` must never return more cells than it was given, for any cut
    /// point, including one that lands inside an emoji presentation sequence.
    #[test]
    fn truncate_never_exceeds_its_cell_budget() {
        for s in [
            "x\u{26A0}\u{FE0F}yyyy",
            "Mica\u{2122}\u{FE0F} App",
            "\u{2139}\u{FE0F}\u{2139}\u{FE0F}\u{2139}\u{FE0F}",
            "视频编辑软件",
        ] {
            for n in 0..=cell_width(s) + 2 {
                let out = truncate(s, n);
                assert!(
                    cell_width(&out) <= n,
                    "truncate({s:?}, {n}) = {out:?} is {} cells",
                    cell_width(&out)
                );
            }
        }
    }

    #[test]
    fn thread_row_survives_panels_too_small_for_the_grammar() {
        let theme = Theme::truecolor();
        let t = Thread {
            title: "A thread".into(),
            username: "someone".into(),
            ..Default::default()
        };
        for inner in 0..40usize {
            let line = thread_row(
                &t,
                &theme,
                &UNICODE,
                &SiteConfig::windowsforum(),
                Grammar::Wide,
                inner,
            );
            assert!(line.width() <= inner, "overflowed at inner {inner}");
        }
    }

    #[test]
    fn list_range_derives_the_last_page_backwards_from_the_total() {
        let mut s = ThreadListState {
            threads: vec![Thread::default(); 20],
            page: 1,
            last_page: 22,
            total: 431,
            ..Default::default()
        };
        assert_eq!(list_range(&s).as_deref(), Some("1\u{2013}20 of 431"));
        s.page = 2;
        assert_eq!(list_range(&s).as_deref(), Some("21\u{2013}40 of 431"));
        // The last page is short; counting forwards would overshoot.
        s.page = 22;
        s.threads.truncate(11);
        assert_eq!(list_range(&s).as_deref(), Some("421\u{2013}431 of 431"));
        // No total from the server -> no footer at all.
        s.total = 0;
        assert!(list_range(&s).is_none());
    }

    /// #699: paging moves by the WINDOW the fill built, not by one server
    /// page. With pages 1-3 on screen, `]` must go to 4 — `page + 1` would
    /// re-show page 2, which the reader has already scrolled past.
    #[test]
    fn paging_steps_over_every_page_the_fill_pulled_in() {
        let base = || ThreadListState {
            node_id: 4,
            threads: vec![Thread::default(); 60],
            page: 1,
            pages_loaded: 3,
            per_page: 20,
            last_page: 22,
            total: 431,
            ..Default::default()
        };
        let mut s = base();
        let act = thread_list_key(&mut s, KeyEvent::from(KeyCode::Char(']')));
        assert!(
            matches!(act, Action::LoadForum(4, 4)),
            "] must skip the whole window"
        );

        let mut s = base();
        s.page = 4;
        let act = thread_list_key(&mut s, KeyEvent::from(KeyCode::Char('[')));
        assert!(
            matches!(act, Action::LoadForum(4, 1)),
            "[ steps back a window"
        );

        // The window can run past the end: nothing to turn to then.
        let mut s = base();
        s.page = 20;
        s.pages_loaded = 3;
        let act = thread_list_key(&mut s, KeyEvent::from(KeyCode::Char(']')));
        assert!(matches!(act, Action::None), "no page after the last one");
    }

    /// #699: once the viewport fill holds several pages, the range spans all
    /// of them — and the arithmetic uses the server's own page size, because
    /// a 40-row list on page 2 does NOT mean pages are 40 rows long.
    #[test]
    fn list_range_spans_every_page_the_viewport_fill_pulled_in() {
        let s = ThreadListState {
            threads: vec![Thread::default(); 40],
            page: 1,
            pages_loaded: 2,
            per_page: 20,
            last_page: 22,
            total: 431,
            ..Default::default()
        };
        assert_eq!(list_range(&s).as_deref(), Some("1\u{2013}40 of 431"));

        let s = ThreadListState {
            threads: vec![Thread::default(); 40],
            page: 3,
            pages_loaded: 2,
            per_page: 20,
            last_page: 22,
            total: 431,
            ..Default::default()
        };
        assert_eq!(list_range(&s).as_deref(), Some("41\u{2013}80 of 431"));
        assert_eq!(page_cap(3, 2, 22), "pages 3-4 of 22");
        assert_eq!(page_cap(3, 1, 22), "page 3 of 22");
    }

    /// Prepending sticky threads (issue #518) must not inflate the `1–20 of
    /// 431` footer — sticky rows are outside XF's `pagination.total` and
    /// outside every page's own 20-row count.
    #[test]
    fn list_range_excludes_sticky_rows_from_the_page_count() {
        let mut s = ThreadListState {
            // 2 sticky rows prepended in front of a normal 20-row page.
            threads: vec![Thread::default(); 22],
            sticky_count: 2,
            page: 1,
            last_page: 22,
            total: 431,
            ..Default::default()
        };
        assert_eq!(list_range(&s).as_deref(), Some("1\u{2013}20 of 431"));
        s.page = 2;
        s.sticky_count = 0; // stickies only ever arrive on page 1
        s.threads = vec![Thread::default(); 20];
        assert_eq!(list_range(&s).as_deref(), Some("21\u{2013}40 of 431"));
    }

    // ---------- Forums panel ----------

    fn sample_nodes() -> Vec<Node> {
        vec![
            Node {
                node_id: 1,
                title: "Windows Forums".into(),
                node_type: "Category".into(),
                depth: 0,
                ..Default::default()
            },
            Node {
                node_id: 302,
                title: "Windows Help and Support".into(),
                node_type: "Forum".into(),
                parent_node_id: 1,
                depth: 1,
                ..Default::default()
            },
            Node {
                node_id: 303,
                title: "Windows Upgrade and Installation".into(),
                node_type: "Forum".into(),
                parent_node_id: 1,
                depth: 1,
                ..Default::default()
            },
            Node {
                node_id: 400,
                title: "BSOD AI Analyzer".into(),
                node_type: "LinkForum".into(),
                parent_node_id: 303,
                depth: 2,
                view_url: Some("https://example.com/bsod".into()),
                ..Default::default()
            },
        ]
    }

    #[test]
    fn forum_rows_follow_the_quick_block_then_caps_then_indented_forums() {
        let theme = Theme::truecolor();
        let s = ForumTreeState {
            nodes: sample_nodes(),
            ..Default::default()
        };
        let rows = forum_rows(&s, 302, &theme, &UNICODE, 35);
        let t: Vec<String> = rows.iter().map(|r| text(&r.line)).collect();
        assert_eq!(t[0], " QUICK");
        assert_eq!(t[1], " L  Latest posts");
        assert_eq!(t[2], " A  Ask the AI");
        assert_eq!(t[3], " 1  Windows News");
        assert_eq!(t[4], " 2  Security Alerts");
        assert_eq!(t[5], " 3  Windows Tutorials");
        assert_eq!(t[6], "");
        // Categories: CAPS at column 1.
        assert_eq!(t[7], " WINDOWS FORUMS");
        // The current forum carries the `›` marker; siblings are indented two.
        assert_eq!(t[8], " \u{203A} Windows Help and Support");
        assert_eq!(t[9], "   Windows Upgrade and Installation");
        // A link forum is marked and indented one level deeper.
        assert_eq!(t[10], "     BSOD AI Analyzer \u{2197}");
        // Only the four node rows map back to `nodes`.
        assert_eq!(rows[7].node, Some(0));
        assert_eq!(rows[10].node, Some(3));
        assert!(rows[0].node.is_none());
        // A click on the Ask row presses its key.
        assert_eq!(rows[2].key, Some("A"));
    }

    /// Ask the AI is on the Home menu where the site has it, and `A` opens
    /// it from either pane; elsewhere there is no row and `A` does nothing.
    #[test]
    fn the_quick_block_offers_ask_the_ai_only_where_the_site_has_it() {
        let theme = Theme::truecolor();
        let mut s = ForumTreeState {
            nodes: sample_nodes(),
            ..Default::default()
        };
        assert!(matches!(
            forum_tree_key(&mut s, key('A')),
            Action::OpenAskAi
        ));
        let mut h = HomeState {
            focus: Pane::List,
            ..Default::default()
        };
        assert!(matches!(home_key(&mut h, key('A')), Action::OpenAskAi));

        let mut other = SiteConfig::blank("other");
        other.features.ask_ai = false;
        s.site = std::sync::Arc::new(other);
        let rows = forum_rows(&s, 0, &theme, &UNICODE, 35);
        assert!(!rows.iter().any(|r| text(&r.line).contains("Ask the AI")));
        assert!(!matches!(
            forum_tree_key(&mut s, key('A')),
            Action::OpenAskAi
        ));
    }

    #[test]
    fn tree_window_keeps_the_selection_visible_and_leaves_room_for_more() {
        let mut scroll = 0usize;
        // Everything fits: no window, no indicator.
        assert_eq!(tree_window(10, 20, 3, &mut scroll), (0, 10));
        // Selection below the fold pulls the window down, reserving one row.
        scroll = 0;
        assert_eq!(tree_window(40, 10, 12, &mut scroll), (4, 13));
        assert_eq!(scroll, 4);
        // Selection above the window pulls it back up.
        assert_eq!(tree_window(40, 10, 2, &mut scroll), (2, 11));
        // Parked at the bottom: the whole height is rows, no indicator row.
        scroll = 0;
        assert_eq!(tree_window(40, 10, 39, &mut scroll), (30, 40));
    }

    // ---------- Home ----------

    fn home_with_data() -> HomeState {
        HomeState {
            tree: ForumTreeState {
                nodes: sample_nodes(),
                sel: 1,
                ..Default::default()
            },
            list: ThreadListState {
                node_id: 302,
                title: "Windows Help and Support".into(),
                threads: vec![
                    Thread {
                        thread_id: 1,
                        title: "How do I control MS edge update schedule?".into(),
                        username: "HItest".into(),
                        prefix: Some("Windows 11".into()),
                        reply_count: 27,
                        is_unread: true,
                        ..Default::default()
                    },
                    Thread {
                        thread_id: 2,
                        title: "Windows 12 is coming..".into(),
                        username: "kemical".into(),
                        reply_count: 26,
                        sticky: true,
                        ..Default::default()
                    },
                ],
                page: 1,
                last_page: 22,
                total: 431,
                ..Default::default()
            },
            focus: Pane::List,
            dual: true,
            ..Default::default()
        }
    }

    /// Issue #549: the wheel aims by the rects the last frame drew, so
    /// `render_home` has to record them — both halves when the layout is
    /// dual, and only the visible half when it is not (a zero-area `Rect`
    /// contains no point, so the off-screen pane can never take a wheel).
    #[test]
    fn render_home_records_the_pane_rects_the_wheel_routes_by() {
        let theme = Theme::truecolor();
        let mut s = home_with_data();

        let mut wide = Terminal::new(TestBackend::new(120, 24)).expect("terminal");
        wide.draw(|f| {
            render_home(
                &mut s,
                f,
                f.area(),
                &theme,
                &UNICODE,
                &mut crate::hit::HitMap::default(),
            )
        })
        .expect("draw");
        assert!(s.dual);
        assert_eq!(s.tree_rect, Rect::new(0, 0, TREE_PANE_COLS, 24));
        assert_eq!(
            s.list_rect,
            Rect::new(TREE_PANE_COLS, 0, 120 - TREE_PANE_COLS, 24)
        );

        // Narrow: one panel, the focused one (List here).
        let mut narrow = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        narrow
            .draw(|f| {
                render_home(
                    &mut s,
                    f,
                    f.area(),
                    &theme,
                    &UNICODE,
                    &mut crate::hit::HitMap::default(),
                )
            })
            .expect("draw");
        assert!(!s.dual);
        assert_eq!(s.list_rect, Rect::new(0, 0, 80, 24));
        assert_eq!(
            s.tree_rect,
            Rect::default(),
            "the hidden pane takes no wheel"
        );
    }

    /// In the two-pane Home the list pane's error says "Press r to retry",
    /// but with the Forums pane focused (where the keyboard starts) `r`
    /// reloaded the forum tree, and the list error stayed. With only the
    /// list in error, `r` retries the list from either pane; a tree error
    /// still owns `r` in the tree.
    #[test]
    fn home_r_retries_the_failed_list_from_the_tree_pane() {
        let r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
        let failed_list = || HomeState {
            dual: true,
            focus: Pane::Tree,
            list: ThreadListState {
                node_id: 4,
                page: 2,
                error: Some("HTTP 503".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut home = failed_list();
        assert!(matches!(home_key(&mut home, r), Action::LoadForum(4, 2)));
        assert!(home.list.loading && !home.tree.loading);

        let mut home = failed_list();
        home.tree.error = Some("HTTP 503".into());
        assert!(matches!(home_key(&mut home, r), Action::LoadNodes));
    }

    /// Home's thread rows are laid out by a `Grammar` chosen from the whole
    /// terminal's width, not the pane's, so the pane width alone does not
    /// key them: a 78-column single pane and a 115-column two-pane Home both
    /// give the list 76 inner cells, Narrow in one and Wide in the other. A
    /// resize between the two reused the other layout's rows under the new
    /// header.
    #[test]
    fn home_rows_rebuild_when_grammar_changes_at_equal_inner_width() {
        let theme = Theme::truecolor();
        let mut s = Screen::Home(HomeState {
            list: ThreadListState {
                node_id: 4,
                threads: vec![Thread {
                    thread_id: 1,
                    title: "A thread".into(),
                    username: "someone".into(),
                    reply_count: 12,
                    ..Default::default()
                }],
                ..Default::default()
            },
            focus: Pane::List,
            ..Default::default()
        });
        let draw = |s: &mut Screen, width: u16| {
            let mut term = Terminal::new(TestBackend::new(width, 10)).expect("terminal");
            term.draw(|f| {
                s.render(
                    f,
                    f.area(),
                    &theme,
                    &UNICODE,
                    &mut crate::hit::HitMap::default(),
                );
            })
            .expect("draw");
        };
        let rebuilds = |s: &Screen| match s {
            Screen::Home(h) => h.list.row_cache.rebuilds(),
            _ => panic!("home"),
        };
        draw(&mut s, 78);
        assert_eq!(rebuilds(&s), 1);
        draw(&mut s, 115);
        assert_eq!(rebuilds(&s), 2, "the Wide layout needs its own rows");
        draw(&mut s, 115);
        assert_eq!(rebuilds(&s), 2, "and keeps them while nothing changes");
    }

    /// The list panel's row cache (#23): an unchanged frame must not
    /// reformat, and an in-place change to a thread — the shape of a
    /// mark-read or an unread-count refresh, where `threads` is never
    /// replaced — must still invalidate, because the cache keys on a
    /// fingerprint of the data and not on a hand-maintained version.
    #[test]
    fn thread_list_rows_rebuild_on_in_place_change_not_per_frame() {
        let theme = Theme::truecolor();
        let mut s = Screen::ThreadList(ThreadListState {
            node_id: 4,
            threads: vec![
                Thread {
                    thread_id: 1,
                    title: "First thread".into(),
                    username: "u1".into(),
                    ..Default::default()
                },
                Thread {
                    thread_id: 2,
                    title: "Second thread".into(),
                    username: "u2".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        });
        let mut term = Terminal::new(TestBackend::new(80, 8)).expect("terminal");
        let draw_once = |s: &mut Screen, term: &mut Terminal<TestBackend>| {
            term.draw(|f| {
                s.render(
                    f,
                    f.area(),
                    &theme,
                    &UNICODE,
                    &mut crate::hit::HitMap::default(),
                );
            })
            .expect("draw");
        };
        draw_once(&mut s, &mut term);
        let Screen::ThreadList(list) = &s else {
            panic!("thread list")
        };
        assert_eq!(list.row_cache.rebuilds(), 1);
        draw_once(&mut s, &mut term);
        let Screen::ThreadList(list) = &s else {
            panic!("thread list")
        };
        assert_eq!(
            list.row_cache.rebuilds(),
            1,
            "an unchanged frame must not reformat"
        );

        if let Screen::ThreadList(list) = &mut s {
            list.threads[1].title = "Edited in place".into();
        }
        draw_once(&mut s, &mut term);
        let Screen::ThreadList(list) = &s else {
            panic!("thread list")
        };
        assert_eq!(list.row_cache.rebuilds(), 2);
        let buf = term.backend().buffer().clone();
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(
            text.contains("Edited in place"),
            "row must reflect the change: {text}"
        );
    }

    /// Render a screen headless and return the rows as strings.
    fn render_rows(screen: &mut Screen, w: u16, h: u16) -> Vec<String> {
        let theme = Theme::truecolor();
        let mut term = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        term.draw(|f| {
            let area = f.area();
            screen.render(
                f,
                area,
                &theme,
                &UNICODE,
                &mut crate::hit::HitMap::default(),
            );
        })
        .expect("draw");
        let buf = term.backend().buffer().clone();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn home_renders_two_panes_at_120_columns() {
        let mut screen = Screen::Home(home_with_data());
        let rows = render_rows(&mut screen, 120, 36);
        for (i, r) in rows.iter().enumerate() {
            assert_eq!(r.chars().count(), 120, "row {i} is not the frame width");
        }
        // The Forums pane is 37 wide, so its right border and the list pane's
        // left border are adjacent at columns 36 and 37.
        assert_eq!(rows[0].chars().nth(36), Some('\u{256E}'), "{}", rows[0]);
        assert_eq!(rows[0].chars().nth(37), Some('\u{256D}'), "{}", rows[0]);
        assert!(rows[0].contains(" Forums "), "{}", rows[0]);
        assert!(rows[0].contains("page 1 of 22"), "{}", rows[0]);
        assert!(
            rows[35].contains("1\u{2013}2 of 431"),
            "bottom title: {}",
            rows[35]
        );
        // QUICK block, then the tree, beside the column header and the rows.
        assert!(rows[1].contains("QUICK"), "{}", rows[1]);
        assert!(
            rows[1].contains("Thread") && rows[1].contains("Started by"),
            "{}",
            rows[1]
        );
        assert!(!rows[1].contains('\u{2026}'), "header clipped: {}", rows[1]);
        assert!(rows[2].contains("Latest posts"), "{}", rows[2]);
        assert!(rows[2].contains("How do I control"), "{}", rows[2]);
    }

    #[test]
    fn home_selection_band_spans_the_list_pane_width() {
        let theme = Theme::truecolor();
        let mut screen = Screen::Home(home_with_data());
        let mut term = Terminal::new(TestBackend::new(120, 36)).expect("terminal");
        term.draw(|f| {
            let area = f.area();
            screen.render(
                f,
                area,
                &theme,
                &UNICODE,
                &mut crate::hit::HitMap::default(),
            );
        })
        .expect("draw");
        let buf = term.backend().buffer().clone();
        // Row 2 of the frame is the first thread row (0 = borders, 1 = header).
        let y = 2u16;
        for x in 38..119u16 {
            assert_eq!(
                buf[(x, y)].style().bg,
                Some(theme.selected_bg),
                "selection band missing at column {x}"
            );
        }
        // …and it stops at the panel border.
        assert_ne!(buf[(37, y)].style().bg, Some(theme.selected_bg));
        assert_ne!(buf[(119, y)].style().bg, Some(theme.selected_bg));
    }

    #[test]
    fn home_falls_back_to_one_pane_at_80_columns() {
        let mut home = home_with_data();
        home.focus = Pane::List;
        let mut screen = Screen::Home(home);
        let rows = render_rows(&mut screen, 80, 24);
        for (i, r) in rows.iter().enumerate() {
            assert_eq!(r.chars().count(), 80, "row {i} is not the frame width");
        }
        assert!(rows[0].contains("Windows Help and Support"), "{}", rows[0]);
        // Narrow grammar: no column-header row, so row 1 is a thread already.
        assert!(!rows[1].contains("Started by"), "{}", rows[1]);
        assert!(rows[1].contains("How do I control"), "{}", rows[1]);
        // The Forums pane is not on screen while the list has focus.
        assert!(!rows[1].contains("QUICK"), "{}", rows[1]);

        // Tab shows the other half in the same single panel.
        let Screen::Home(h) = &mut screen else {
            unreachable!()
        };
        h.focus = Pane::Tree;
        let rows = render_rows(&mut screen, 80, 24);
        assert!(rows[0].contains(" Forums "), "{}", rows[0]);
        assert!(rows[1].contains("QUICK"), "{}", rows[1]);
    }

    #[test]
    fn home_renders_at_absurd_sizes_without_panicking() {
        for (w, h) in [
            (120u16, 36u16),
            (110, 30),
            (109, 30),
            (80, 24),
            (40, 10),
            (20, 5),
            (4, 3),
        ] {
            let mut screen = Screen::Home(home_with_data());
            let rows = render_rows(&mut screen, w, h);
            assert_eq!(rows.len(), h as usize);
        }
    }

    #[test]
    fn home_tab_moves_focus_and_enter_loads_into_the_pane() {
        let mut h = home_with_data();
        h.focus = Pane::Tree;
        // Tab moves focus, and does not leak an action to the app.
        let act = home_key(&mut h, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(act, Action::None));
        assert_eq!(h.focus, Pane::List);
        home_key(&mut h, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(h.focus, Pane::Tree);

        // Enter on a forum asks the app to load, and focus follows the load.
        let act = home_key(&mut h, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(act, Action::OpenThreadList(302, _)),
            "sel is the help forum"
        );
        assert_eq!(h.focus, Pane::List);

        // h / Left return focus to the tree instead of popping the screen.
        let act = home_key(&mut h, key('h'));
        assert!(matches!(act, Action::None));
        assert_eq!(h.focus, Pane::Tree);
    }

    #[test]
    fn home_keeps_every_pre_redesign_key_in_both_panes() {
        for focus in [Pane::Tree, Pane::List] {
            let mut h = home_with_data();
            h.focus = focus;
            assert!(matches!(
                home_key(&mut h, key('1')),
                Action::OpenThreadList(4, _)
            ));
            assert!(matches!(
                home_key(&mut h, key('2')),
                Action::OpenThreadList(84, _)
            ));
            assert!(matches!(
                home_key(&mut h, key('3')),
                Action::OpenThreadList(305, _)
            ));
            let mut h = home_with_data();
            h.focus = focus;
            assert!(matches!(
                home_key(&mut h, key('L')),
                Action::OpenLatestThreads
            ));
            assert!(matches!(home_key(&mut h, key('q')), Action::Quit));
        }
        // `m` marks read in either pane: the pane's forum, or the one under
        // the tree cursor.
        let mut h = home_with_data();
        h.focus = Pane::Tree;
        assert!(matches!(
            home_key(&mut h, key('m')),
            Action::MarkForumRead(302)
        ));
        // The list pane keeps its own verbs.
        let mut h = home_with_data();
        h.focus = Pane::List;
        assert!(matches!(
            home_key(&mut h, key('m')),
            Action::MarkForumRead(302)
        ));
        assert!(matches!(
            home_key(&mut h, key('N')),
            Action::StartNewThread(302)
        ));
        assert!(matches!(
            home_key(&mut h, key('r')),
            Action::LoadForum(302, 1)
        ));
        assert!(matches!(
            home_key(&mut h, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Action::OpenThread(t) if t.thread_id == 1
        ));
        // …and the tree pane keeps refresh + new thread.
        let mut h = home_with_data();
        h.focus = Pane::Tree;
        assert!(matches!(home_key(&mut h, key('r')), Action::LoadNodes));
        assert!(matches!(
            home_key(&mut h, key('N')),
            Action::StartNewThread(302)
        ));
    }

    /// Issue #552: "Latest posts" (node 0) has no real forum behind it — `N`
    /// and `m` must refuse with a status hint instead of opening a composer
    /// or firing a mark-read that 404s, and the key bar must not advertise
    /// either cap while node 0 is showing.
    #[test]
    fn n_and_m_on_latest_posts_refuse_with_a_hint_and_hide_from_the_bar() {
        let mut list = ThreadListState {
            node_id: 0,
            title: "Latest posts".into(),
            ..Default::default()
        };
        assert!(
            matches!(thread_list_key(&mut list, key('N')), Action::Notice(msg) if msg.contains("forum"))
        );
        assert!(
            matches!(thread_list_key(&mut list, key('m')), Action::Notice(msg) if msg.contains("forum"))
        );

        let hints = thread_list_hints(&list);
        assert!(
            !hints.keys.iter().any(|(k, _)| *k == "N" || *k == "m"),
            "{:?}",
            hints.keys
        );
        assert!(
            !hints.short.iter().any(|(k, _)| *k == "N" || *k == "m"),
            "{:?}",
            hints.short
        );

        // A real forum keeps both keys, in the bar and in behavior.
        let mut real = ThreadListState {
            node_id: 302,
            ..Default::default()
        };
        assert!(matches!(
            thread_list_key(&mut real, key('N')),
            Action::StartNewThread(302)
        ));
        assert!(matches!(
            thread_list_key(&mut real, key('m')),
            Action::MarkForumRead(302)
        ));
        let hints = thread_list_hints(&real);
        assert!(hints.keys.iter().any(|(k, _)| *k == "N"));
        assert!(hints.keys.iter().any(|(k, _)| *k == "m"));

        // Home's List pane forwards to the same guard (browse.rs:611).
        let mut h = home_with_data();
        h.focus = Pane::List;
        h.list.node_id = 0;
        assert!(matches!(home_key(&mut h, key('N')), Action::Notice(_)));
        assert!(matches!(home_key(&mut h, key('m')), Action::Notice(_)));
        let hints = home_hints(&h);
        assert!(!hints.keys.iter().any(|(k, _)| *k == "N" || *k == "m"));

        // The Tree pane's `N`/`m` are about the tree cursor, not the list's
        // node — they must stay advertised and functional regardless of
        // what node 0's list is showing.
        h.focus = Pane::Tree;
        let hints = home_hints(&h);
        assert!(hints.keys.iter().any(|(k, _)| *k == "N"));
        assert!(hints.keys.iter().any(|(k, _)| *k == "m"));
    }

    #[test]
    fn home_state_starts_on_the_tree_and_is_narrow_until_drawn() {
        let Screen::Home(h) = home_state(true) else {
            unreachable!()
        };
        assert_eq!(h.focus, Pane::Tree);
        assert!(!h.dual, "dual is a render-time fact, never a default");
        assert!(h.tree.loading);
    }

    // ---------- thread view ----------

    fn thread_view_fixture() -> ThreadViewState {
        let thread = Thread {
            thread_id: 101,
            title: "How do I control MS edge update schedule?".into(),
            username: "HItest".into(),
            user_id: 10,
            prefix: Some("Windows 11".into()),
            view_count: 686,
            reply_count: 27,
            is_watching: true,
            ..Default::default()
        };
        ThreadViewState {
            thread,
            forum_title: "Windows Help and Support".into(),
            posts: vec![
                Post {
                    post_id: 201,
                    user_id: 10,
                    username: "HItest".into(),
                    message: "Hi folks. I am using MS Edge as my default browser.".into(),
                    reaction_score: 0,
                    ..Default::default()
                },
                Post {
                    post_id: 202,
                    user_id: 125_694,
                    username: "WindowsForum AI".into(),
                    message: "Microsoft Edge supports a daily update-suppression window.".into(),
                    reaction_score: 2,
                    vote_score: 1,
                    user: Some(User {
                        user_id: 125_694,
                        username: "WindowsForum AI".into(),
                        custom_title: "site assistant".into(),
                        message_count: 48_102,
                        is_staff: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
            page: 1,
            last_page: 2,
            total: 28,
            width: 118,
            ..Default::default()
        }
    }

    /// #665: a fetch sets `loading` until its reply lands; the page keys and
    /// the R/Enter retry must refuse out loud instead of firing duplicates
    /// behind the shared gates (the ThreadView sibling of the #657 guards).
    /// #621: [SPOILER] bodies are hidden (black on black) until `x`
    /// reveals them; the toggle forces a rebuild and flips the hint. Links
    /// inside a hidden spoiler dim their [n] marker so it stops inviting
    /// an `o` that would read the invisible label.
    #[test]
    fn x_reveals_and_rehides_spoiler_bodies() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        let spoiler_post = Post {
            post_id: 203,
            user_id: 10,
            username: "HItest".into(),
            message: "before [ISPOILER]secret plans[/ISPOILER] after".into(),
            ..Default::default()
        };
        s.posts.push(spoiler_post);
        s.rebuild_lines(&theme, &crate::glyph::detect());

        // Hidden by default: the spoiler run paints black-on-black...
        let hidden = s.lines.iter().any(|l| {
            l.spans.iter().any(|sp| {
                sp.style.bg == Some(ratatui::style::Color::Black)
                    && sp.style.fg == Some(ratatui::style::Color::Black)
                    && sp.content.contains("secret")
            })
        });
        assert!(hidden, "the spoiler body must be hidden by default");

        // ...and `x` reveals it with the text's own colours.
        thread_view_key(&mut s, key('x'));
        assert!(s.reveal_spoilers, "the flag flipped");
        assert_eq!(s.width, 0, "the toggle must force rebuild_lines");
        s.rebuild_lines(&theme, &crate::glyph::detect());
        let revealed = s.lines.iter().any(|l| {
            l.spans.iter().any(|sp| {
                sp.content.contains("secret") && sp.style.bg != Some(ratatui::style::Color::Black)
            })
        });
        assert!(
            revealed,
            "the spoiler body must be readable after x: {:#?}",
            {
                let mut rows = Vec::new();
                for l in &s.lines {
                    for sp in &l.spans {
                        if sp.content.contains("secret") {
                            rows.push((sp.content.to_string(), sp.style));
                        }
                    }
                }
                rows
            }
        );

        // And `x` again re-hides.
        thread_view_key(&mut s, key('x'));
        assert!(!s.reveal_spoilers);
        s.rebuild_lines(&theme, &crate::glyph::detect());
        let hidden_again = s.lines.iter().any(|l| {
            l.spans.iter().any(|sp| {
                sp.content.contains("secret") && sp.style.fg == Some(ratatui::style::Color::Black)
            })
        });
        assert!(hidden_again, "x re-hides");
    }

    #[test]
    fn thread_view_hints_name_the_spoiler_toggle() {
        let mut s = thread_view_fixture();
        assert!(
            thread_view_hints(&s)
                .keys
                .iter()
                .any(|(k, d)| *k == "x" && *d == "reveal")
        );
        thread_view_key(&mut s, key('x'));
        assert!(
            thread_view_hints(&s)
                .keys
                .iter()
                .any(|(k, d)| *k == "x" && *d == "hide")
        );
    }

    #[test]
    fn thread_view_page_and_retry_keys_do_not_double_fire_while_loading() {
        let mut s = thread_view_fixture();
        s.page = 2;
        s.last_page = 5;

        let act = thread_view_key(&mut s, key(']'));
        assert!(matches!(&act, Action::LoadThread(101, 3)));
        assert!(matches!(
            thread_view_key(&mut s, key(']')),
            Action::Notice(_)
        ));
        assert!(matches!(
            thread_view_key(&mut s, key('[')),
            Action::Notice(_)
        ));
        s.loading = false;
        let act = thread_view_key(&mut s, key('['));
        assert!(matches!(&act, Action::LoadThread(101, 1)));

        // The retry arms refuse too, and a successful page change still
        // works once the reply lands.
        s.loading = true;
        let shift_r = KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT);
        assert!(matches!(
            thread_view_key(&mut s, shift_r),
            Action::Notice(_)
        ));
        s.error = Some("timed out".into());
        assert!(
            matches!(
                thread_view_key(&mut s, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                Action::Notice(_)
            ),
            "Enter-retry must refuse while loading"
        );
        s.loading = false;
        assert!(matches!(
            thread_view_key(&mut s, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Action::LoadThread(101, 2)
        ));
    }

    #[test]
    fn thread_view_cards_carry_the_design_furniture() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        s.rebuild_lines(&theme, &UNICODE);
        let all: Vec<String> = s.lines.iter().map(text).collect();

        // First line: chip · forum · started by · date · views · replies, and
        // the watching star pinned right.
        assert!(all[0].contains(" Win11 "), "{}", all[0]);
        assert!(all[0].contains("Windows Help and Support"), "{}", all[0]);
        assert!(all[0].contains("started by HItest"), "{}", all[0]);
        assert!(all[0].contains("686 views"), "{}", all[0]);
        assert!(all[0].contains("27 replies"), "{}", all[0]);
        assert!(
            all[0].trim_end().ends_with("\u{2605} watching"),
            "{}",
            all[0]
        );
        assert_eq!(s.lines[0].width(), 118);

        // Post header: 4-cell avatar slot, bold name, AI + STAFF chips, #n.
        let header = &all[2];
        assert_eq!(&header[..1], " ");
        assert!(header.contains(" HI "), "initials chip: {header}");
        assert!(header.contains("HItest"), "{header}");
        assert!(header.trim_end().ends_with("#1"), "{header}");
        assert_eq!(s.lines[2].width(), 118);

        let ai_header = all
            .iter()
            .find(|l| l.contains("WindowsForum AI"))
            .expect("AI post header");
        assert!(ai_header.contains(" AI "), "{ai_header}");
        assert!(ai_header.contains(" STAFF "), "{ai_header}");
        assert!(ai_header.trim_end().ends_with("#2"), "{ai_header}");
        assert!(
            all.iter()
                .any(|l| l.contains("site assistant") && l.contains("48,102 posts")),
            "meta line missing"
        );

        // Bodies sit behind a gutter; the footer is the reaction/vote pair.
        assert!(
            all.iter().any(|l| l.starts_with(" \u{2503} Hi folks.")),
            "gutter-prefixed body missing: {all:?}"
        );
        assert!(
            all.iter().any(|l| l.contains("\u{2661} 2   \u{25B2} 1")),
            "reaction/vote footer missing"
        );
    }

    #[test]
    fn thread_view_gutter_is_accent_on_the_selected_post_and_faint_elsewhere() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        s.sel_post = 1;
        s.rebuild_lines(&theme, &UNICODE);
        // The laid-out lines bake the gutter FAINT for every post (#25):
        // which post is selected is paint, not content, so a selection step
        // must not need a re-parse.
        let gutters: Vec<(usize, Option<ratatui::style::Color>)> = s
            .lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.spans.get(1).is_some_and(|sp| sp.content == "\u{2503}"))
            .map(|(i, l)| (i, l.spans[1].style.fg))
            .collect();
        assert!(gutters.len() > 1, "fixture: gutters on both posts");
        for (i, fg) in gutters {
            assert_eq!(fg, Some(theme.faint), "line {i} must bake faint");
        }

        // The accent appears at render time on the selected post's rows only.
        let mut term = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
        term.draw(|f| {
            render_thread_view(
                &mut s,
                f,
                f.area(),
                &theme,
                &UNICODE,
                &mut crate::hit::HitMap::default(),
            );
        })
        .expect("draw");
        let buf = term.backend().buffer().clone();
        let mut accent_rows = 0u32;
        let mut faint_rows = 0u32;
        for y in 0..24 {
            for x in 0..80 {
                if buf[(x, y)].symbol() == "\u{2503}" {
                    match buf[(x, y)].fg {
                        fg if fg == theme.accent => accent_rows += 1,
                        fg if fg == theme.faint => faint_rows += 1,
                        _ => {}
                    }
                }
            }
        }
        assert!(
            accent_rows > 0,
            "the selected post's gutter must paint accent"
        );
        assert!(faint_rows > 0, "the unselected post's gutter stays faint");

        // Issue #542's shape, under the new contract: `n` alone still moves
        // the accent (the next render paints it), and it must NOT need a
        // rebuild — no width invalidation, no re-parse.
        s.sel_post = 0;
        s.width = 80; // pretend a previous render already settled this width
        thread_view_key(&mut s, key('n'));
        assert_eq!(s.sel_post, 1);
        assert_eq!(
            s.width, 80,
            "a selection step must not invalidate the lines"
        );
    }

    // ---------- inline images (phase 3) ----------

    fn image_att(id: u32, name: &str, w: u32, h: u32) -> common::models::Attachment {
        common::models::Attachment {
            attachment_id: id,
            filename: name.into(),
            width: Some(w),
            height: Some(h),
            thumbnail_url: Some(format!("https://wf/thumb/{id}.png")),
            direct_url: Some(format!("https://wf/full/{id}.png")),
            ..Default::default()
        }
    }

    /// One post with two screenshots and a log file, and an author who has an
    /// avatar and enough profile for the meta row the avatar needs.
    fn thread_view_with_attachments() -> ThreadViewState {
        let mut s = thread_view_fixture();
        s.posts[0].attach_count = 3;
        s.posts[0].attachments = vec![
            image_att(1, "winver command returns this.webp", 1152, 720),
            image_att(2, "second shot.png", 800, 600),
            common::models::Attachment {
                attachment_id: 3,
                filename: "dump.txt".into(),
                direct_url: Some("https://wf/full/3.txt".into()),
                ..Default::default()
            },
        ];
        s.posts[0].user = Some(User {
            user_id: 10,
            username: "HItest".into(),
            custom_title: "Windows 11".into(),
            message_count: 14,
            avatar_urls: Some(common::models::AvatarUrls {
                s: Some("https://wf/avatar/s/10.jpg".into()),
                ..Default::default()
            }),
            ..Default::default()
        });
        s
    }

    /// #49: media inside a hidden spoiler is not lifted out of the text —
    /// the lift rendered a readable caption and, on graphics tiers, the
    /// picture itself, while the same file dims the placeholder "so an
    /// invisible picture must not invite o/1-9" (#621). Hidden, the chunk
    /// stays with the text path's black-on-black treatment; `x` lifts it.
    #[test]
    fn a_spoilered_image_stays_hidden_until_x_reveals_it() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        s.posts[0].message =
            "[SPOILER][IMG]https://example.com/secret.png[/IMG][/SPOILER] visible tail".into();
        s.rebuild_lines(&theme, &UNICODE);
        let all: Vec<String> = s.lines.iter().map(text).collect();
        assert!(
            !all.iter().any(|l| l.contains("1 of 1")),
            "no readable caption while the spoiler is hidden: {all:#?}"
        );
        assert!(all.iter().any(|l| l.contains("visible tail")), "{all:#?}");
        // The placeholder's [n] marker is dimmed, per the text path's own
        // rule - "an invisible picture must not invite o/1-9".
        let marker_dim = s
            .lines
            .iter()
            .find(|line| {
                let joined: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
                joined.contains("[image]")
            })
            .and_then(|line| {
                line.spans
                    .iter()
                    .find(|s| s.content == "[1]")
                    .map(|s| s.style)
            });
        assert_eq!(
            marker_dim.map(|st| st.fg),
            Some(theme.dim().fg),
            "the hidden picture's marker must be dim, not link-styled"
        );

        s.reveal_spoilers = true;
        s.rebuild_lines(&theme, &UNICODE);
        let all: Vec<String> = s.lines.iter().map(text).collect();
        assert!(
            all.iter().any(|l| l.contains("1 of 1")),
            "revealed, the picture is lifted with its caption: {all:#?}"
        );
    }

    /// #192: the same rule for an uploaded picture, which is a different tag.
    #[test]
    fn a_spoilered_attachment_stays_hidden_until_x_reveals_it() {
        let theme = Theme::truecolor();
        let mut s = thread_view_with_attachments();
        s.posts[0].message = "[SPOILER][ATTACH=full]1[/ATTACH][/SPOILER] visible tail".into();
        s.rebuild_lines(&theme, &UNICODE);
        let caption = |s: &ThreadViewState| {
            s.lines
                .iter()
                .map(text)
                .any(|l| l.contains("winver command returns this"))
        };
        assert!(!caption(&s), "hidden, the picture shows no caption");
        assert!(
            s.lines.iter().map(text).any(|l| l.contains("visible tail")),
            "the text after it stays"
        );

        s.reveal_spoilers = true;
        s.rebuild_lines(&theme, &UNICODE);
        assert!(caption(&s), "revealed, it is there");
    }

    /// #193: NO_COLOR sends no colours at all, so black on black is plain
    /// text there. The mono tier hides the words themselves.
    #[test]
    fn a_spoiler_is_hidden_without_colours_too() {
        let mut s = thread_view_fixture();
        s.posts[0].message =
            "before [SPOILER]secret [URL=https://a.test]plans[/URL][/SPOILER] after".into();
        for glyphs in [&UNICODE, &crate::glyph::ASCII] {
            s.reveal_spoilers = false;
            s.width = 0;
            s.rebuild_lines(&Theme::mono(), glyphs);
            let body = s.lines.iter().map(text).collect::<Vec<_>>().join("\n");
            assert!(
                body.contains("before ") && body.contains(" after"),
                "{body}"
            );
            assert!(!body.contains("secret"), "{body}");
            assert!(!body.contains("plans"), "{body}");
            let hidden = body.lines().find(|l| l.contains("before ")).expect("line");
            if glyphs.ascii {
                assert!(hidden.contains("###### #####"), "{hidden}");
            }

            s.reveal_spoilers = true;
            s.width = 0;
            s.rebuild_lines(&Theme::mono(), glyphs);
            let body = s.lines.iter().map(text).collect::<Vec<_>>().join("\n");
            assert!(body.contains("secret plans"), "{body}");
        }
    }

    /// #65: a hidden block must not leave `run_start` behind, or the tail
    /// pass re-renders everything before it — doubled text and doubled
    /// `[n]` links.
    #[test]
    fn a_hidden_block_does_not_duplicate_the_text_around_it() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        s.posts[0].message = "Look [SPOILER][IMG]https://example.com/a.png[/IMG][/SPOILER] mid [IMG]https://example.com/b.png[/IMG] end".into();
        s.rebuild_lines(&theme, &UNICODE);
        let all: Vec<String> = s.lines.iter().map(text).collect();
        let joined = all.join("\n");
        assert_eq!(joined.matches("Look").count(), 1, "{joined}");
        assert_eq!(joined.matches(" mid ").count(), 1, "{joined}");
        assert_eq!(joined.matches(" end").count(), 1, "{joined}");
        // The visible picture keeps its display-order caption: two images,
        // the hidden one numbered first.
        assert!(joined.contains("2 of 2"), "{joined}");
        assert!(
            !joined.contains("1 of 2"),
            "the hidden picture shows no caption: {joined}"
        );
    }

    #[test]
    fn text_tier_keeps_the_placeholder_line_and_says_which_digit_opens_it() {
        let theme = Theme::truecolor();
        let mut s = thread_view_with_attachments();
        assert_eq!(
            s.images.tier,
            crate::images::Tier::Text,
            "default is tier 5"
        );
        s.rebuild_lines(&theme, &UNICODE);
        let all: Vec<String> = s.lines.iter().map(text).collect();

        // The placeholder is unchanged, and `n of N` counts images only,
        // because the digits open images only.
        assert!(
            all.iter().any(|l| l.contains(
                "\u{25A3} winver command returns this.webp \u{00B7} 1152\u{00D7}720 \u{00B7} 1 of 2"
            )),
            "{all:#?}"
        );
        assert!(
            all.iter()
                .any(|l| l.contains("second shot.png \u{00B7} 800\u{00D7}600 \u{00B7} 2 of 2")),
            "{all:#?}"
        );
        // The log file is captioned but carries no index: no digit opens it.
        let log = all
            .iter()
            .find(|l| l.contains("dump.txt"))
            .expect("log caption");
        assert!(!log.contains(" of "), "{log}");

        // The ThreadText.dc.html hint.
        let hint = all
            .iter()
            .find(|l| l.contains("open them in your browser"))
            .expect("digit hint");
        assert!(hint.contains("1\u{2013}2"), "{hint}");
        assert!(hint.contains("kitty"), "{hint}");

        // Nothing is reserved and nothing will be painted.
        assert!(s.image_slots.is_empty());

        // And it survives an actual frame at 120x36.
        let mut screen = Screen::ThreadView(s);
        let rows = render_rows(&mut screen, 120, 36);
        let joined = rows.join("\n");
        assert!(
            joined.contains("winver command returns this.webp"),
            "{joined}"
        );
        assert!(joined.contains("open them in your browser"), "{joined}");
        let Screen::ThreadView(s) = &screen else {
            unreachable!()
        };
        assert!(s.image_requests.is_empty(), "the text tier paints nothing");
    }

    #[test]
    fn a_graphics_tier_reserves_the_image_box_and_the_avatar_slot() {
        let theme = Theme::truecolor();
        let mut s = thread_view_with_attachments();
        s.images = crate::images::Policy {
            tier: crate::images::Tier::Kitty,
            font: (10, 20),
        };
        s.rebuild_lines(&theme, &UNICODE);
        let all: Vec<String> = s.lines.iter().map(text).collect();

        // Captions stay; the hint does not (there is a picture instead).
        assert!(
            all.iter()
                .any(|l| l.contains("winver command returns this.webp"))
        );
        assert!(
            !all.iter().any(|l| l.contains("open them in your browser")),
            "{all:#?}"
        );

        // Slots: the avatar (2x5 at column 1) then the two screenshots
        // (behind the gutter at column 3), never the log file.
        assert_eq!(s.image_slots.len(), 3, "{:#?}", s.image_slots);
        let avatar = &s.image_slots[0];
        assert_eq!(avatar.key, "https://wf/avatar/s/10.jpg");
        assert_eq!((avatar.x, avatar.cols, avatar.rows), (1, 5, 2));

        let shot = &s.image_slots[1];
        assert_eq!(
            shot.key, "https://wf/thumb/1.png",
            "the thumbnail, not the full file"
        );
        assert_eq!(shot.x, 3, "images sit behind the post gutter");
        assert_eq!(
            (shot.cols, shot.rows),
            crate::images::fit(118, (1152, 720), (10, 20))
        );
        // Exactly `rows` blank gutter rows were reserved under the caption.
        for n in 0..shot.rows as usize {
            let row = &all[shot.line + n];
            assert_eq!(row.trim(), "\u{2503}", "reserved row {n}: {row:?}");
        }

        // A frame turns the visible slots into absolute rects.
        let mut screen = Screen::ThreadView(s);
        let _ = render_rows(&mut screen, 120, 36);
        let Screen::ThreadView(s) = &screen else {
            unreachable!()
        };
        assert!(!s.image_requests.is_empty());
        let inner_x = 1u16; // panel border
        assert_eq!(s.image_requests[0].rect.x, inner_x + 1, "avatar column");
        assert_eq!(s.image_requests[0].rect.width, 5);
        assert_eq!(s.image_requests[0].rect.height, 2);
        for req in &s.image_requests {
            assert!(
                req.rect.right() <= 119 && req.rect.bottom() <= 35,
                "an image escaped the panel: {req:?}"
            );
        }
    }

    #[test]
    fn an_image_that_does_not_fit_the_panel_is_dropped_rather_than_clipped() {
        let theme = Theme::truecolor();
        let mut s = thread_view_with_attachments();
        s.images = crate::images::Policy {
            tier: crate::images::Tier::Kitty,
            font: (10, 20),
        };
        s.rebuild_lines(&theme, &UNICODE);

        // At 20 rows the first screenshot still fits under the fold but the
        // second one's 12-row box runs past the panel's bottom border. Kitty
        // and sixel paint pixels, not cells, so half a box would spill over
        // the border instead of being clipped by it.
        let mut screen = Screen::ThreadView(s);
        let _ = render_rows(&mut screen, 120, 20);
        let Screen::ThreadView(s) = &screen else {
            unreachable!()
        };
        let keys: Vec<&str> = s.image_requests.iter().map(|r| r.key.as_str()).collect();
        assert!(keys.contains(&"https://wf/thumb/1.png"), "{keys:?}");
        assert!(
            !keys.contains(&"https://wf/thumb/2.png"),
            "a box running past the bottom edge must be dropped: {keys:?}"
        );
        for req in &s.image_requests {
            assert!(req.rect.y >= 1, "an image escaped the top border: {req:?}");
            assert!(
                req.rect.bottom() <= 19,
                "an image escaped the bottom: {req:?}"
            );
        }
    }

    /// #693: a picture the message references renders WHERE the message
    /// puts it, and only the attachments the message never mentioned are
    /// listed underneath — the same split XenForo renders.
    /// #710: a video in a post renders as a row you can press, not a link
    /// with a marker — and the row is where the message put it.
    #[test]
    fn a_video_renders_as_a_play_row_where_the_message_puts_it() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        s.posts[0].attachments.clear();
        s.posts[0].message = "Before.\n[MEDIA=youtube]dQw4w9WgXcQ[/MEDIA]\nAfter.".into();
        s.width = 0;
        s.rebuild_lines(&theme, &UNICODE);

        let text: Vec<String> = s
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
            .collect();
        let row = text
            .iter()
            .position(|l| l.contains("YouTube video \u{2014} open"))
            .unwrap_or_else(|| panic!("{text:#?}"));
        let before = text
            .iter()
            .position(|l| l.contains("Before."))
            .expect("before");
        let after = text
            .iter()
            .position(|l| l.contains("After."))
            .expect("after");
        assert!(before < row && row < after, "{before} {row} {after}");
        assert!(
            text[row].contains('\u{25B6}'),
            "the play glyph: {:?}",
            text[row]
        );

        // And the row is mapped, so a click can play THAT video.
        assert_eq!(s.video_lines, vec![(row, 0)], "{:?}", s.video_lines);

        // ASCII terminals get the ASCII glyph, never a missing one.
        s.width = 0;
        s.rebuild_lines(&theme, &crate::glyph::ASCII);
        let ascii: Vec<String> = s
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
            .collect();
        assert!(
            ascii.iter().any(|l| l.contains("> YouTube video")),
            "{ascii:#?}"
        );
    }

    /// #196: the words an author linked to a video are part of the post.
    #[test]
    fn a_linked_video_keeps_its_label() {
        let theme = Theme::truecolor();
        let body = |message: &str| {
            let mut s = thread_view_fixture();
            s.posts.truncate(1);
            s.posts[0].attachments.clear();
            s.posts[0].message = message.into();
            s.rebuild_lines(&theme, &UNICODE);
            assert_eq!(s.video_lines.len(), 1, "one play row: {message}");
            s.lines.iter().map(text).collect::<Vec<_>>()
        };
        let lines = body("Watch [URL=https://youtu.be/x]the explanation[/URL] first");
        let label = lines
            .iter()
            .position(|l| l.contains("Watch the explanation"))
            .unwrap_or_else(|| panic!("the label is in the text: {lines:#?}"));
        let row = lines
            .iter()
            .position(|l| l.contains("YouTube video"))
            .expect("play row");
        assert!(label < row, "{lines:#?}");

        // An address is what the play row is for already.
        for message in [
            "https://youtu.be/x",
            "[URL]https://youtu.be/x[/URL]",
            "[URL=https://www.youtube.com/watch?v=x]youtube.com/watch?v=x[/URL]",
            "[MEDIA=youtube]x[/MEDIA]",
        ] {
            let lines = body(message);
            let said = lines
                .iter()
                .filter(|l| l.to_lowercase().contains("youtu"))
                .count();
            assert_eq!(said, 1, "{message}: {lines:#?}");
        }
    }

    /// #200: whether the key bar offers `W` is known from the layout. It used
    /// to run the parser over the whole post, every frame.
    #[test]
    fn a_redraw_does_not_parse_the_selected_post() {
        let mut s = thread_view_fixture();
        s.sel_post = 0;
        s.posts[0].message = "[MEDIA=youtube]aaa[/MEDIA]".into();
        s.rebuild_lines(&Theme::truecolor(), &UNICODE);
        let offers_w =
            |s: &ThreadViewState| thread_view_hints(s).keys.iter().any(|(k, _)| *k == "W");
        assert!(offers_w(&s));
        // A parse would see this; the layout, which is what is on screen,
        // does not until it is redone.
        s.posts[0].message = "no video".into();
        assert!(offers_w(&s), "the hints parsed the post again");
        s.rebuild_lines(&Theme::truecolor(), &UNICODE);
        assert!(!offers_w(&s));
    }

    /// Two videos get two rows, mapped to their own indices, in message
    /// order — so clicking the second plays the second.
    #[test]
    fn each_video_gets_its_own_mapped_row() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        s.posts[0].attachments.clear();
        s.posts[0].message =
            "[MEDIA=youtube]aaa[/MEDIA]\nmiddle\n[MEDIA=youtube]bbb[/MEDIA]".into();
        s.width = 0;
        s.rebuild_lines(&theme, &UNICODE);
        assert_eq!(s.video_lines.len(), 2, "{:?}", s.video_lines);
        assert_eq!(s.video_lines[0].1, 0);
        assert_eq!(s.video_lines[1].1, 1);
        assert!(s.video_lines[0].0 < s.video_lines[1].0, "in message order");

        let videos = post_videos(s.posts.first());
        assert!(videos[0].0.contains("aaa") && videos[1].0.contains("bbb"));
    }

    /// #710: `W` plays the selected post's video, and the cap appears only
    /// where there is one — 25,839 posts on this site carry a YouTube embed,
    /// and every other post must not advertise a key that does nothing.
    #[test]
    fn w_plays_a_posts_video_and_only_offers_itself_when_there_is_one() {
        let mut s = thread_view_fixture();
        s.sel_post = 0;
        s.posts[0].message = "Just text, no video.".into();

        let caps: Vec<&str> = thread_view_hints(&s).keys.iter().map(|(k, _)| *k).collect();
        assert!(!caps.contains(&"W"), "no video, no cap: {caps:?}");
        assert!(matches!(
            thread_view_key(&mut s, key('W')),
            Action::Notice(_)
        ));

        // The `[MEDIA]` tag this site's posts actually use.
        s.posts[0].message = "Look:\n[MEDIA=youtube]dQw4w9WgXcQ[/MEDIA]\nGood, isn't it".into();
        let caps: Vec<&str> = thread_view_hints(&s).keys.iter().map(|(k, _)| *k).collect();
        assert!(caps.contains(&"W"), "{caps:?}");
        match thread_view_key(&mut s, key('W')) {
            Action::PlayVideo { url, title } => {
                assert!(url.contains("dQw4w9WgXcQ"), "{url}");
                assert!(title.contains("YouTube"), "{title}");
            }
            _ => panic!("W must play the post's video"),
        }

        // `v`/`V` are still the vote pair — the video key must not have
        // shadowed them.
        assert!(matches!(
            thread_view_key(&mut s, key('V')),
            Action::VotePost(_, _)
        ));
    }

    /// A post's videos come out in the order it mentions them, once each,
    /// and a plain pasted link counts.
    #[test]
    fn post_videos_are_found_in_order_without_duplicates() {
        let post = Post {
            post_id: 1,
            message: "[MEDIA=youtube]aaa[/MEDIA] then https://youtu.be/bbb \
                      and again [MEDIA=youtube]aaa[/MEDIA] plus \
                      https://windowsforum.com/threads/x.1/"
                .into(),
            ..Default::default()
        };
        let found = post_videos(Some(&post));
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].0.contains("aaa"), "{found:?}");
        assert!(found[1].0.contains("bbb"), "{found:?}");
        assert!(post_videos(None).is_empty());
    }

    #[test]
    fn linked_image_to_video_does_not_register_as_post_video_and_desync_play_rows() {
        let post = Post {
            post_id: 1,
            message:
                "[URL=https://youtu.be/linked-img][IMG]https://example.com/pic.png[/IMG][/URL] \
                      https://youtu.be/real-video"
                    .into(),
            ..Default::default()
        };
        let found = post_videos(Some(&post));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].0.contains("real-video"), "{found:?}");
    }

    /// #708: edit, delete and mark-solution are offered only where the API
    /// said this reader may — advertising a key that 403s is the bug #561
    /// fixed, and the server enforces regardless of what the bar says.
    #[test]
    fn post_actions_follow_the_permissions_the_api_sent() {
        let mut s = thread_view_fixture();
        s.posts[0].post_id = 500;
        s.posts[0].can_edit = false;
        s.posts[0].can_soft_delete = false;
        s.sel_post = 0;

        // Not permitted: the caps are absent and the keys refuse out loud
        // rather than sending a write that cannot succeed.
        let caps: Vec<&str> = thread_view_hints(&s).keys.iter().map(|(k, _)| *k).collect();
        assert!(!caps.contains(&"e") && !caps.contains(&"D"), "{caps:?}");
        assert!(matches!(
            thread_view_key(&mut s, key('e')),
            Action::Notice(_)
        ));
        assert!(matches!(
            thread_view_key(&mut s, key('D')),
            Action::Notice(_)
        ));

        // Permitted: both caps appear.
        s.posts[0].can_edit = true;
        s.posts[0].can_soft_delete = true;
        let caps: Vec<&str> = thread_view_hints(&s).keys.iter().map(|(k, _)| *k).collect();
        assert!(caps.contains(&"e") && caps.contains(&"D"), "{caps:?}");
        assert!(matches!(
            thread_view_key(&mut s, key('e')),
            Action::StartEditPost(_, _)
        ));
    }

    /// #122: `S` is a toggling write. It is offered — and sent — only on a
    /// question thread that allows question actions, on a visible post, to
    /// the thread's author or a moderator; everyone else gets a refusal, not
    /// a request. The cap says which way the toggle goes.
    #[test]
    fn mark_solution_is_gated_and_advertised() {
        let caps = |s: &ThreadViewState| -> Vec<(String, String)> {
            thread_view_hints(s)
                .keys
                .iter()
                .map(|(k, l)| (k.to_string(), l.to_string()))
                .collect()
        };
        let has_s = |s: &ThreadViewState| caps(s).iter().any(|(k, _)| k == "S");
        let mut s = thread_view_fixture();
        s.sel_post = 0;
        s.thread.user_id = 10;
        s.thread.discussion_type = "discussion".into();
        s.viewer_id = 10;
        assert!(!has_s(&s), "not a question thread");
        assert!(matches!(
            thread_view_key(&mut s, key('S')),
            Action::Notice(_)
        ));

        s.thread.discussion_type = "question".into();
        s.thread.question = Some(common::models::QuestionData {
            allow_question_actions: "no".into(),
            ..Default::default()
        });
        assert!(!has_s(&s), "the forum disallows question actions");
        assert!(matches!(
            thread_view_key(&mut s, key('S')),
            Action::Notice(_)
        ));

        s.thread.question.as_mut().unwrap().allow_question_actions = "yes".into();
        s.viewer_id = 99;
        assert!(!has_s(&s), "a reader who neither asked nor moderates");
        assert!(matches!(
            thread_view_key(&mut s, key('S')),
            Action::Notice(_)
        ));
        s.viewer_id = 0;
        assert!(
            matches!(thread_view_key(&mut s, key('S')), Action::Notice(_)),
            "signed out"
        );

        s.viewer_id = 10;
        assert!(
            caps(&s).contains(&("S".into(), "solution".into())),
            "{:?}",
            caps(&s)
        );
        let post_id = s.posts[0].post_id;
        assert!(
            matches!(thread_view_key(&mut s, key('S')), Action::MarkSolution { post_id: p, .. } if p == post_id)
        );
        s.thread.question.as_mut().unwrap().solution_post_id = post_id;
        s.thread.highlighted_post_ids.clear();
        assert!(
            caps(&s).contains(&("S".into(), "unmark solution".into())),
            "the toggle says it un-marks"
        );

        s.viewer_id = 99;
        s.viewer_moderates = true;
        assert!(has_s(&s), "a moderator may mark any thread's solution");
        s.posts[0].message_state = "deleted".into();
        assert!(!has_s(&s), "a deleted post cannot be the solution");
        assert!(matches!(
            thread_view_key(&mut s, key('S')),
            Action::Notice(_)
        ));
    }

    #[test]
    fn new_thread_caps_and_keys_follow_node_and_forum_permissions() {
        let captured: serde_json::Value = serde_json::from_str(include_str!(
            "../../../common/src/testdata/thread_permissions.json"
        ))
        .unwrap();
        let original: Node = serde_json::from_value(captured["thread"]["Forum"].clone()).unwrap();
        let offers = |hints: Hints, allowed: bool| {
            assert_eq!(hints.keys.iter().any(|(key, _)| *key == "N"), allowed);
            assert_eq!(hints.short.iter().any(|(key, _)| *key == "N"), allowed);
        };
        for permission in [Some(false), Some(true), None] {
            let allowed = permission != Some(false);
            let mut node = original.clone();
            node.parent_node_id = 1;
            node.depth = 1;
            node.type_data = Some(common::models::NodeTypeData {
                can_create_thread: permission,
            });
            let nodes = vec![
                Node {
                    node_id: 1,
                    node_type: "Category".into(),
                    ..Default::default()
                },
                node,
            ];
            for selected in [0, 1] {
                let mut tree = ForumTreeState {
                    nodes: nodes.clone(),
                    sel: selected,
                    ..Default::default()
                };
                offers(forum_tree_hints(&tree), allowed);
                assert_eq!(
                    matches!(forum_tree_key(&mut tree, key('N')), Action::StartNewThread(id) if id == original.node_id),
                    allowed
                );
                let mut home = HomeState {
                    tree,
                    focus: Pane::Tree,
                    ..Default::default()
                };
                offers(home_hints(&home), allowed);
                assert_eq!(
                    matches!(home_key(&mut home, key('N')), Action::StartNewThread(id) if id == original.node_id),
                    allowed
                );
            }
            let mut list = ThreadListState {
                node_id: original.node_id,
                can_create_thread: permission,
                ..Default::default()
            };
            offers(thread_list_hints(&list), allowed);
            assert_eq!(
                matches!(
                    thread_list_key(&mut list, key('N')),
                    Action::StartNewThread(_)
                ),
                allowed
            );
            let mut home = HomeState {
                list,
                focus: Pane::List,
                ..Default::default()
            };
            offers(home_hints(&home), allowed);
            assert_eq!(
                matches!(home_key(&mut home, key('N')), Action::StartNewThread(_)),
                allowed
            );
        }
        let mut latest = ThreadListState {
            can_create_thread: Some(true),
            ..Default::default()
        };
        offers(thread_list_hints(&latest), false);
        assert!(matches!(
            thread_list_key(&mut latest, key('N')),
            Action::Notice(_)
        ));
    }

    fn disjoint_category_nodes() -> Vec<Node> {
        vec![
            Node {
                node_id: 1,
                node_type: "Category".into(),
                ..Default::default()
            },
            Node {
                node_id: 2,
                node_type: "Category".into(),
                ..Default::default()
            },
            Node {
                node_id: 3,
                parent_node_id: 2,
                depth: 1,
                node_type: "Forum".into(),
                ..Default::default()
            },
        ]
    }

    #[test]
    fn empty_category_new_thread_does_not_cross_subtrees() {
        let mut tree = ForumTreeState {
            nodes: disjoint_category_nodes(),
            ..Default::default()
        };
        assert!(matches!(
            forum_tree_key(&mut tree, key('N')),
            Action::Notice(_)
        ));
        assert!(
            !forum_tree_hints(&tree)
                .keys
                .iter()
                .any(|(key, _)| *key == "N")
        );
    }

    #[test]
    fn empty_category_enter_and_right_do_not_cross_subtrees() {
        let mut tree = ForumTreeState {
            nodes: disjoint_category_nodes(),
            ..Default::default()
        };
        assert!(matches!(
            forum_tree_key(&mut tree, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Action::Notice(_)
        ));
        assert_eq!(tree.sel, 0);
        forum_tree_key(&mut tree, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(tree.sel, 0);
    }

    #[test]
    fn category_quick_open_stays_within_the_selected_subtree() {
        let mut nodes = disjoint_category_nodes();
        assert!(matches!(
            open_node_action(&nodes, 1, "empty"),
            Action::Notice(_)
        ));
        nodes.insert(
            1,
            Node {
                node_id: 4,
                parent_node_id: 1,
                depth: 1,
                node_type: "Forum".into(),
                ..Default::default()
            },
        );
        assert!(matches!(
            open_node_action(&nodes, 1, "first"),
            Action::OpenThreadList(4, _)
        ));
        assert!(
            matches!(
                open_node_action(&nodes, 2, "second"),
                Action::OpenThreadList(3, _)
            ),
            "an earlier category's forum is not the selected category's child"
        );
    }

    #[test]
    fn nested_category_resolution_uses_parent_links_even_without_depths() {
        for zero_depths in [false, true] {
            let mut nodes = vec![
                Node {
                    node_id: 1,
                    node_type: "Category".into(),
                    ..Default::default()
                },
                Node {
                    node_id: 2,
                    parent_node_id: 1,
                    depth: 1,
                    node_type: "Category".into(),
                    ..Default::default()
                },
                Node {
                    node_id: 3,
                    parent_node_id: 2,
                    depth: 2,
                    node_type: "Forum".into(),
                    ..Default::default()
                },
                Node {
                    node_id: 4,
                    node_type: "Category".into(),
                    ..Default::default()
                },
                Node {
                    node_id: 5,
                    parent_node_id: 4,
                    depth: 1,
                    node_type: "Forum".into(),
                    ..Default::default()
                },
            ];
            if zero_depths {
                for node in &mut nodes {
                    node.depth = 0;
                }
            }
            assert_eq!(category_forum(&nodes, 1).map(|node| node.node_id), Some(3));
            nodes.remove(2);
            assert!(
                category_forum(&nodes, 1).is_none(),
                "nested empty category cannot borrow the next root's child"
            );
            let mut tree = ForumTreeState {
                nodes,
                sel: 1,
                ..Default::default()
            };
            assert!(matches!(
                forum_tree_key(&mut tree, key('N')),
                Action::Notice(_)
            ));
            assert!(matches!(
                open_node_action(&tree.nodes, 1, "nested"),
                Action::Notice(_)
            ));
            assert!(matches!(
                forum_tree_key(&mut tree, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                Action::Notice(_)
            ));
            assert_eq!(tree.sel, 1);
        }
    }

    #[test]
    fn reply_reaction_and_vote_keys_follow_captured_api_permissions() {
        let reply: common::models::ThreadReply = serde_json::from_str(include_str!(
            "../../../common/src/testdata/thread_permissions.json"
        ))
        .unwrap();
        let mut s = thread_view_fixture();
        s.thread = reply.thread;
        s.posts = reply.posts;
        s.sel_post = 0;
        let hints = thread_view_hints(&s);
        for (cap, input) in [("r", 'r'), ("Q", 'Q'), ("l", 'l'), ("v", 'v'), ("V", 'V')] {
            assert!(
                !hints.keys.iter().any(|(key, _)| *key == cap),
                "forbidden full cap {cap}"
            );
            assert!(
                !hints.short.iter().any(|(key, _)| *key == cap),
                "forbidden short cap {cap}"
            );
            assert!(
                matches!(thread_view_key(&mut s, key(input)), Action::Notice(_)),
                "forbidden key {cap}"
            );
        }

        s.thread.discussion_open = false;
        s.thread.can_reply = Some(true);
        s.posts[0].can_react = Some(true);
        s.posts[0].can_content_vote = Some(true);
        s.posts[0].allowed_content_vote_types = Some(vec!["up".into()]);
        let hints = thread_view_hints(&s);
        for cap in ["r", "Q", "l", "v"] {
            assert!(
                hints.keys.iter().any(|(key, _)| *key == cap),
                "permitted cap {cap}"
            );
        }
        assert!(
            matches!(thread_view_key(&mut s, key('r')), Action::StartReply(_)),
            "moderators can reply when the server says so"
        );
        assert!(matches!(
            thread_view_key(&mut s, key('Q')),
            Action::StartReplyQuoting(..)
        ));
        assert!(matches!(
            thread_view_key(&mut s, key('l')),
            Action::ReactPost(_)
        ));
        assert!(
            matches!(thread_view_key(&mut s, key('v')), Action::VotePost(_, direction) if direction == "up")
        );
        assert!(matches!(
            thread_view_key(&mut s, key('V')),
            Action::Notice(_)
        ));

        s.posts[0].allowed_content_vote_types = Some(vec!["down".into()]);
        assert!(
            thread_view_hints(&s)
                .keys
                .iter()
                .any(|(key, _)| *key == "V")
        );
        assert!(matches!(
            thread_view_key(&mut s, key('v')),
            Action::Notice(_)
        ));
        assert!(
            matches!(thread_view_key(&mut s, key('V')), Action::VotePost(_, direction) if direction == "down")
        );
    }

    #[test]
    fn missing_optional_permissions_keep_existing_thread_actions() {
        let mut s = thread_view_fixture();
        s.thread.can_reply = None;
        s.posts[0].can_react = None;
        s.posts[0].can_content_vote = None;
        s.posts[0].allowed_content_vote_types = None;
        for input in ['r', 'Q', 'l', 'v', 'V'] {
            assert!(
                !matches!(thread_view_key(&mut s, key(input)), Action::Notice(_)),
                "legacy key {input}"
            );
        }
    }

    #[tokio::test]
    async fn internal_attachment_viewer_fetches_api_bytes_and_preserves_browser_url() {
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/attachments/private-png.7/"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/attachments/7/data"))
            .and(header("authorization", "Bearer test-image-access"))
            .and(query_param("hash", "temporary+hash"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/png")
                    .set_body_bytes(vec![1, 2, 3]),
            )
            .mount(&server)
            .await;
        let root = std::env::temp_dir().join(format!(
            "wftui-viewer-attachment-{}-{}",
            std::process::id(),
            server.address().port()
        ));
        let client = common::api::WfApiClient::with_store(
            common::token::Store::with_path(root.join("token.json")),
            server.uri(),
            "test-client",
        )
        .unwrap();
        client
            .set_tokens(common::token::TokenSet {
                access_token: "test-image-access".into(),
                refresh_token: "test-refresh".into(),
                expires_at: 9_999_999_999,
                scope: "attachment:read".into(),
                origin: server.uri(),
                client_id: "test-client".into(),
            })
            .await
            .unwrap();
        let direct = format!(
            "{}/attachments/private-png.7/?hash=temporary%2Bhash",
            server.uri()
        );
        let post = Post {
            post_id: 1,
            message: "[ATTACH]7[/ATTACH]".into(),
            attachments: vec![common::models::Attachment {
                attachment_id: 7,
                filename: "private.png".into(),
                direct_url: Some(direct.clone()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let chunks = common::bbcode::render(&post.message);
        let images = post_images(&post, &chunks, &server.uri());
        let open = image_open_for_post(&post, &images.all[0]).unwrap();
        assert_eq!(
            images.all[0].key.as_deref(),
            Some(open.key.as_str()),
            "inline full-file fallback uses the same API bytes"
        );
        assert!(client.image_uses_bearer(&open.key));
        assert_eq!(open.web_url.as_deref(), Some(direct.as_str()));
        assert_eq!(
            client.fetch_bytes(&open.key, 1024).await.unwrap(),
            vec![1, 2, 3]
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].url.path(),
            "/api/attachments/7/data",
            "no doomed browser-route request"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn attachment_thumbnail_and_public_cdn_image_urls_stay_cacheable() {
        let mut post = Post {
            post_id: 1,
            message: "[ATTACH]7[/ATTACH]".into(),
            attachments: vec![common::models::Attachment {
                attachment_id: 7,
                filename: "picture.png".into(),
                thumbnail_url: Some("https://cdn.example/thumb.png".into()),
                direct_url: Some("https://forum.example/attachments/picture-png.7/".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let chunks = common::bbcode::render(&post.message);
        let images = post_images(&post, &chunks, "https://forum.example");
        assert_eq!(
            images.all[0].key.as_deref(),
            Some("https://cdn.example/thumb.png")
        );
        let open = image_open_for_post(&post, &images.all[0]).unwrap();
        assert_eq!(open.key, "https://forum.example/api/attachments/7/data");
        assert_eq!(
            open.web_url.as_deref(),
            Some("https://forum.example/attachments/picture-png.7/")
        );
        post.attachments[0].direct_url =
            Some("https://cdn.example/full.png?hash=public-data-hash".into());
        let images = post_images(&post, &chunks, "https://forum.example");
        assert_eq!(
            image_open_for_post(&post, &images.all[0]).unwrap().key,
            "https://cdn.example/full.png?hash=public-data-hash"
        );

        post.message = "[IMG]https://forum.example/attachments/picture-png.7/[/IMG]".into();
        post.attachments.clear();
        let images = post_images(
            &post,
            &common::bbcode::render(&post.message),
            "https://forum.example",
        );
        assert!(
            images.all[0].full_key.is_none(),
            "untrusted IMG links are not attachment metadata"
        );
        assert_eq!(
            image_open_for_post(&post, &images.all[0]).unwrap().key,
            "https://forum.example/attachments/picture-png.7/"
        );
    }

    /// Deleting takes two presses, and anything else disarms it — a stray
    /// `D` must not remove a post.
    #[test]
    fn deleting_a_post_needs_a_second_press() {
        let mut s = thread_view_fixture();
        s.posts[0].post_id = 500;
        s.posts[0].can_soft_delete = true;
        s.sel_post = 0;

        assert!(matches!(
            thread_view_key(&mut s, key('D')),
            Action::Notice(_)
        ));
        assert_eq!(s.confirm_delete, Some(500), "the first press only arms it");
        // The bar says so while it is armed.
        assert!(
            thread_view_hints(&s)
                .keys
                .iter()
                .any(|(k, d)| *k == "D" && *d == "confirm"),
            "the key bar must say it is waiting for confirmation"
        );
        assert!(matches!(
            thread_view_key(&mut s, key('D')),
            Action::DeletePost { post_id: 500, .. }
        ));
        assert_eq!(s.confirm_delete, None, "and it disarms once it fires");

        // Any other key disarms: arming must not survive the reader moving.
        thread_view_key(&mut s, key('D'));
        assert_eq!(s.confirm_delete, Some(500));
        thread_view_key(&mut s, key('j'));
        assert_eq!(s.confirm_delete, None, "moving on disarms it");
        assert!(matches!(
            thread_view_key(&mut s, key('D')),
            Action::Notice(_)
        ));
    }

    /// #707: `Q` quotes the selected post into a reply, with the attribution
    /// WindowsForum's ContentIntegrity analyzer requires.
    #[test]
    fn q_quotes_the_selected_post_into_a_reply() {
        let mut s = thread_view_fixture();
        s.posts[0].post_id = 1008443;
        s.posts[0].user_id = 143605;
        s.posts[0].username = "HItest".into();
        s.posts[0].message = "Outer.\n[QUOTE=\"X, post: 1, member: 2\"]inner[/QUOTE]".into();
        s.sel_post = 0;

        match thread_view_key(&mut s, key('Q')) {
            Action::StartReplyQuoting(thread, post) => {
                assert_eq!(thread.thread_id, s.thread.thread_id);
                assert_eq!(post.post_id, 1008443);
                // The app builds the block; what the key owes is the right
                // post, since the attribution is derived from it.
                let q = common::bbcode::quote_block(
                    &post.username,
                    post.post_id,
                    post.user_id,
                    &post.message,
                );
                assert!(q.contains("post: 1008443, member: 143605"), "{q}");
                assert!(
                    !q.contains("inner"),
                    "the source's nested quote is stripped: {q}"
                );
            }
            other => panic!(
                "Q must quote the selected post, got {other:?}",
                other = match other {
                    Action::None => "None",
                    Action::Notice(_) => "Notice",
                    _ => "something else",
                }
            ),
        }

        // A thread whose posts have not arrived yet refuses out loud rather
        // than opening an empty quote.
        let mut empty = thread_view_fixture();
        empty.posts.clear();
        assert!(matches!(
            thread_view_key(&mut empty, key('Q')),
            Action::Notice(_)
        ));
    }

    /// #706: a banned member's name is struck through wherever it appears,
    /// the way the website strikes it — and only when the API actually said
    /// so, because XF gates `is_banned` to viewers who may bypass user
    /// privacy. An absent flag means "not told", never "not banned".
    #[test]
    fn a_banned_members_name_is_struck_through() {
        use ratatui::style::Modifier;
        let theme = Theme::truecolor();
        let banned = |is_banned: bool| User {
            user_id: 7,
            username: "spammer".into(),
            is_banned,
            ..Default::default()
        };

        // On a thread row.
        let row = |u: Option<User>| {
            let t = Thread {
                thread_id: 1,
                title: "A thread".into(),
                username: "spammer".into(),
                user: u,
                ..Default::default()
            };
            thread_row(
                &t,
                &theme,
                &UNICODE,
                &SiteConfig::windowsforum(),
                Grammar::Wide,
                100,
            )
        };
        let struck = |line: &ratatui::text::Line<'static>| {
            line.spans.iter().any(|s| {
                s.content.contains("spammer")
                    && s.style.add_modifier.contains(Modifier::CROSSED_OUT)
            })
        };
        assert!(
            struck(&row(Some(banned(true)))),
            "a banned author is struck"
        );
        assert!(
            !struck(&row(Some(banned(false)))),
            "an ordinary author is not"
        );
        assert!(
            !struck(&row(None)),
            "no flag means not told, and the client says nothing"
        );

        // On a post header, with the chip that teaches the convention.
        let header = |u: Option<User>| {
            let post = Post {
                post_id: 1,
                username: "spammer".into(),
                user: u,
                ..Default::default()
            };
            post_header_line(&post, 1, &theme, 100, &[125_694])
        };
        let h = header(Some(banned(true)));
        assert!(struck(&h));
        let text: String = h.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("BANNED"), "{text:?}");
        let text: String = header(Some(banned(false)))
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(!text.contains("BANNED"), "{text:?}");
    }

    /// #704: a moderator sees deleted and awaiting-approval content in the
    /// same lists as everything else, so the row has to say which is which.
    /// The struck-through title is what the eye catches; the chip names it.
    #[test]
    fn a_threads_state_shows_on_its_row() {
        use ratatui::style::Modifier;
        let theme = Theme::truecolor();
        let row_of = |state: &str| {
            let t = Thread {
                thread_id: 1,
                title: "A thread".into(),
                discussion_state: state.into(),
                is_unread: true,
                ..Default::default()
            };
            thread_row(
                &t,
                &theme,
                &UNICODE,
                &SiteConfig::windowsforum(),
                Grammar::Wide,
                100,
            )
        };

        let deleted = row_of("deleted");
        let text: String = deleted.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("deleted"), "the state is named: {text:?}");
        let title = deleted
            .spans
            .iter()
            .find(|s| s.content.contains("A thread"))
            .expect("the title");
        assert!(
            title.style.add_modifier.contains(Modifier::CROSSED_OUT),
            "a deleted thread's title is struck through"
        );

        let moderated = row_of("moderated");
        let text: String = moderated.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("awaiting approval"), "{text:?}");

        // A visible thread is untouched: unread still means bold, and no
        // chip steals title cells.
        let visible = row_of("visible");
        let text: String = visible.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            !text.contains("deleted") && !text.contains("awaiting"),
            "{text:?}"
        );
        let title = visible
            .spans
            .iter()
            .find(|s| s.content.contains("A thread"))
            .expect("the title");
        assert!(title.style.add_modifier.contains(Modifier::BOLD));
        assert!(!title.style.add_modifier.contains(Modifier::CROSSED_OUT));

        // Every row still fits its panel exactly, chip and all.
        for state in ["visible", "deleted", "moderated"] {
            for inner in 20..60usize {
                let t = Thread {
                    thread_id: 1,
                    title: "A rather longer thread title here".into(),
                    discussion_state: state.into(),
                    ..Default::default()
                };
                let row = thread_row(
                    &t,
                    &theme,
                    &UNICODE,
                    &SiteConfig::windowsforum(),
                    Grammar::Wide,
                    inner,
                );
                assert!(row.width() <= inner, "{state} overflowed at {inner}");
            }
        }
    }

    /// A post whose state an ordinary reader would never see says so above
    /// its body — the API only sends what the caller may see, so this is
    /// labelling, never gating.
    #[test]
    fn a_posts_state_is_named_above_its_body() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        s.posts[0].message_state = "deleted".into();
        s.posts[0].message = "the body".into();
        s.posts[0].attachments.clear();
        s.width = 0;
        s.rebuild_lines(&theme, &UNICODE);
        let text: Vec<String> = s
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
            .collect();
        let banner = text
            .iter()
            .position(|l| l.contains("deleted"))
            .unwrap_or_else(|| panic!("{text:#?}"));
        let body = text
            .iter()
            .position(|l| l.contains("the body"))
            .expect("body");
        assert!(banner < body, "the state is stated before the body");
        assert!(
            text[banner].contains("visible to moderators"),
            "{:?}",
            text[banner]
        );

        // A visible post gets no banner at all.
        s.posts[0].message_state = "visible".into();
        s.width = 0;
        s.rebuild_lines(&theme, &UNICODE);
        let text: Vec<String> = s
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
            .collect();
        assert!(
            !text.iter().any(|l| l.contains("visible to moderators")),
            "{text:#?}"
        );
    }

    /// #703: `[HR]` is a rule across the pane, not three dashes dropped
    /// mid-line. 52,557 posts on this site use it — every AI news article
    /// writes one — and XF renders it as `<hr />`.
    #[test]
    fn a_horizontal_rule_spans_the_pane_on_its_own_line() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        s.posts[0].message = "above[HR]below".into();
        s.posts[0].attachments.clear();
        s.width = 0;
        s.rebuild_lines(&theme, &UNICODE);

        let text: Vec<String> = s
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
            .collect();
        let rule_row = text
            .iter()
            .position(|l| l.contains("\u{2500}\u{2500}\u{2500}\u{2500}"))
            .unwrap_or_else(|| panic!("no rule in {text:#?}"));
        let above = text
            .iter()
            .position(|l| l.contains("above"))
            .expect("above");
        let below = text
            .iter()
            .position(|l| l.contains("below"))
            .expect("below");
        assert!(
            above < rule_row && rule_row < below,
            "the rule separates them"
        );

        // It spans the body, not a fixed stub, and shares its row with
        // nothing but the gutter.
        let rule_text = &text[rule_row];
        let dashes = rule_text.chars().filter(|c| *c == '\u{2500}').count();
        assert!(
            dashes > 20,
            "a rule spans the pane, got {dashes}: {rule_text:?}"
        );
        assert!(
            !rule_text.contains("above") && !rule_text.contains("below"),
            "the rule owns its line: {rule_text:?}"
        );

        // The ASCII glyph set draws it out of hyphens, like everything else.
        s.width = 0;
        s.rebuild_lines(&theme, &crate::glyph::ASCII);
        let ascii: Vec<String> = s
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
            .collect();
        assert!(
            ascii
                .iter()
                .any(|l| l.contains("-----") && !l.contains("above")),
            "{ascii:#?}"
        );
    }

    /// #702: `[CENTER]` and `[RIGHT]` land where the eye expects, and
    /// `[JUSTIFY]` deliberately does not stretch gaps — in a terminal that
    /// reads as damage, not as typesetting.
    #[test]
    fn alignment_pads_the_wrapped_rows() {
        use common::bbcode::Align;
        let theme = Theme::truecolor();
        let spans = vec![Span::styled("abc".to_string(), theme.base())];
        let text = |rows: Vec<Vec<Span<'static>>>| -> Vec<String> {
            rows.iter()
                .map(|r| r.iter().map(|s| s.content.as_ref()).collect())
                .collect()
        };
        assert_eq!(
            text(wrap_spans_aligned(&spans, 11, Align::Left)),
            vec!["abc"]
        );
        assert_eq!(
            text(wrap_spans_aligned(&spans, 11, Align::Center)),
            vec!["    abc"],
            "(11 - 3) / 2 = 4"
        );
        assert_eq!(
            text(wrap_spans_aligned(&spans, 11, Align::Right)),
            vec!["        abc"]
        );
        assert_eq!(
            text(wrap_spans_aligned(&spans, 11, Align::Justify)),
            vec!["abc"],
            "justify is left in a terminal"
        );
        // Every wrapped row of a centred paragraph is centred, and none of
        // them overflows the width.
        let long = vec![Span::styled(
            "one two three four five".to_string(),
            theme.base(),
        )];
        for row in wrap_spans_aligned(&long, 10, Align::Center) {
            let w: usize = row.iter().map(|s| cell_width(s.content.as_ref())).sum();
            assert!(w <= 10, "row overflowed: {w}");
        }
    }

    /// The post body really carries the colour, the highlight and the
    /// centring through to the drawn cells (#702) — the parser knowing them
    /// is only half the parity.
    #[test]
    fn a_posts_colors_and_alignment_reach_the_drawn_cells() {
        use ratatui::style::{Color, Modifier};
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        s.posts[0].message =
            "[COLOR=#ff0000]danger[/COLOR] [HIGHLIGHT]note[/HIGHLIGHT]\n[CENTER]mid[/CENTER]"
                .into();
        s.posts[0].attachments.clear();
        s.width = 0;
        s.rebuild_lines(&theme, &UNICODE);

        let mut red = None;
        let mut highlighted = false;
        for line in &s.lines {
            for sp in &line.spans {
                if sp.content.contains("danger") {
                    red = sp.style.fg;
                }
                if sp.content.contains("note") && sp.style.add_modifier.contains(Modifier::REVERSED)
                {
                    highlighted = true;
                }
            }
        }
        assert_eq!(
            red,
            Some(Color::Rgb(255, 0, 0)),
            "the colour reaches the cell"
        );
        assert!(highlighted, "highlight paints as XF's marker pen");

        // The centred line is padded, and the ones around it are not.
        let row = s
            .lines
            .iter()
            .find(|l| l.spans.iter().any(|sp| sp.content.contains("mid")))
            .expect("the centred line");
        let text: String = row.spans.iter().map(|sp| sp.content.as_ref()).collect();
        // Past the gutter (" | "), the centred word sits well inside the row.
        let body: String = text.chars().skip(3).collect();
        let lead = body.chars().take_while(|c| *c == ' ').count();
        assert!(lead > 4, "a centred line is padded: {text:?}");
        // A left-aligned line in the same post is not.
        let plain = s
            .lines
            .iter()
            .find(|l| l.spans.iter().any(|sp| sp.content.contains("danger")))
            .expect("the plain line");
        let ptext: String = plain.spans.iter().map(|sp| sp.content.as_ref()).collect();
        let pbody: String = ptext.chars().skip(3).collect();
        assert_eq!(
            pbody.chars().take_while(|c| *c == ' ').count(),
            0,
            "an unaligned line keeps its own margin: {ptext:?}"
        );
    }

    #[test]
    fn a_referenced_attachment_renders_where_the_message_puts_it() {
        let theme = Theme::truecolor();
        let mut s = thread_view_with_attachments();
        s.posts[0].message = "Before the picture.\n[ATTACH]1[/ATTACH]\nAfter the picture.".into();
        s.width = 0;
        s.rebuild_lines(&theme, &UNICODE);

        let text: Vec<String> = s
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
            .collect();
        let row_of = |needle: &str| {
            text.iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} missing from {text:#?}"))
        };
        let before = row_of("Before the picture");
        let shot = row_of("winver command returns this");
        let after = row_of("After the picture");
        assert!(before < shot && shot < after, "{before} {shot} {after}");

        // The referenced one is not repeated at the bottom; the unreferenced
        // second image still is, after the body.
        assert_eq!(
            text.iter()
                .filter(|l| l.contains("winver command returns this"))
                .count(),
            1,
            "a referenced attachment must not also be listed underneath"
        );
        let second = row_of("second shot.png");
        assert!(second > after, "unreferenced attachments follow the body");
        // Non-image attachments keep their caption row too.
        assert!(text.iter().any(|l| l.contains("dump.txt")));

        // The numbering is display order, so the digit under a caption is
        // the picture above it.
        assert!(text[shot].contains("1 of 2"), "{:?}", text[shot]);
        assert!(text[second].contains("2 of 2"), "{:?}", text[second]);

        // And `[attachment 1]` must not survive in the flow.
        assert!(
            !text.iter().any(|l| l.contains("[attachment")),
            "the placeholder text must be gone: {text:#?}"
        );
    }

    /// An `[ATTACH]` naming an id the post does not carry is not something
    /// this client can show: it stays the text it always was, and nothing is
    /// lifted out of the flow for it.
    #[test]
    fn an_unresolvable_attach_reference_stays_text() {
        let theme = Theme::truecolor();
        let mut s = thread_view_with_attachments();
        s.posts[0].message = "See [ATTACH]999[/ATTACH] please".into();
        s.width = 0;
        s.rebuild_lines(&theme, &UNICODE);
        let text: Vec<String> = s
            .lines
            .iter()
            .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
            .collect();
        assert!(
            text.iter().any(|l| l.contains("[attachment 999]")),
            "{text:#?}"
        );
    }

    /// Enter on a post with a picture opens the viewer — CLAUDE.md's
    /// standing "Enter-to-expand an image is not implemented" gap (#693).
    #[test]
    fn enter_expands_the_selected_posts_first_picture() {
        let mut s = thread_view_with_attachments();
        s.sel_post = 0;
        match thread_view_key(&mut s, KeyEvent::from(KeyCode::Enter)) {
            Action::OpenImage(open) => {
                assert_eq!(open.key, "https://wf/full/1.png");
                assert!(open.meta.contains("HItest") || open.meta.contains("kemical"));
            }
            _ => panic!("Enter must expand the first picture"),
        }
        // A post with no picture answers nothing at all.
        s.sel_post = 1;
        assert!(matches!(
            thread_view_key(&mut s, KeyEvent::from(KeyCode::Enter)),
            Action::None
        ));
    }

    #[test]
    fn digits_open_the_nth_image_of_the_selected_post() {
        let mut s = thread_view_with_attachments();
        s.sel_post = 0;

        // #693: the digit opens the picture in the client's own viewer now.
        // Full resolution `open_url` is preferred for the viewer over the
        // post flow's inline thumbnail.
        match thread_view_key(&mut s, key('1')) {
            Action::OpenImage(open) => {
                assert_eq!(open.web_url.as_deref(), Some("https://wf/full/1.png"));
                assert_eq!(open.key, "https://wf/full/1.png");
                assert_eq!(open.px, Some((1152, 720)));
            }
            _ => panic!("1 did not open the first image"),
        }
        match thread_view_key(&mut s, key('2')) {
            Action::OpenImage(open) => {
                assert_eq!(open.web_url.as_deref(), Some("https://wf/full/2.png"))
            }
            _ => panic!("2 did not open the second image"),
        }
        // The log file is the third attachment but not the third image.
        assert!(matches!(thread_view_key(&mut s, key('3')), Action::None));
        assert!(matches!(thread_view_key(&mut s, key('9')), Action::None));

        // The post with no attachments answers nothing at all.
        s.sel_post = 1;
        assert!(matches!(thread_view_key(&mut s, key('1')), Action::None));
    }

    #[test]
    fn a_post_without_a_meta_row_keeps_its_initials_chip() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        // No custom title, no post count, no join date, no attachments: the
        // meta row is dropped, so the second avatar row would be body text.
        s.posts[0].user = Some(User {
            user_id: 10,
            username: "HItest".into(),
            avatar_urls: Some(common::models::AvatarUrls {
                s: Some("https://wf/avatar/s/10.jpg".into()),
                ..Default::default()
            }),
            ..Default::default()
        });
        s.images = crate::images::Policy {
            tier: crate::images::Tier::Kitty,
            font: (10, 20),
        };
        s.rebuild_lines(&theme, &UNICODE);
        assert!(
            !s.image_slots.iter().any(|slot| slot.key.contains("avatar")),
            "an avatar must not overwrite the first line of a post body"
        );
    }

    #[test]
    fn thread_view_numbers_posts_across_pages() {
        let mut s = thread_view_fixture();
        // Last page of 28 posts, 2 shown -> #27 and #28.
        s.page = 2;
        assert_eq!(s.post_number(0), 27);
        assert_eq!(s.post_number(1), 28);
        assert_eq!(s.post_total(), 28);
        // First page counts forwards from this page's length.
        s.page = 1;
        assert_eq!(s.post_number(0), 1);
        assert_eq!(s.post_number(1), 2);
        // Without a pagination total, the reply count stands in.
        s.total = 0;
        assert_eq!(s.post_total(), 28);
    }

    #[test]
    fn thread_view_wraps_long_bodies_behind_the_gutter() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        s.posts[0].message = "word ".repeat(80);
        s.width = 60;
        s.rebuild_lines(&theme, &UNICODE);
        let body: Vec<&Line<'static>> = s
            .lines
            .iter()
            .filter(|l| text(l).starts_with(" \u{2503} word"))
            .collect();
        assert!(body.len() > 5, "the body should wrap over several lines");
        for l in body {
            assert!(l.width() <= 60, "wrapped line overflows: {}", text(l));
            assert_eq!(l.spans[1].content.as_ref(), "\u{2503}");
        }
    }

    /// Issue #559: a tab must not vanish. Ratatui's own grapheme filter
    /// drops a raw control byte outright when it draws a span, so a
    /// `[CODE]` block's tab-separated columns ("Name\tValue") fused into
    /// "NameValue" until the boundary (`chunk_lines`) expanded the tab to
    /// spaces before it ever became span content.
    #[test]
    fn chunk_lines_expands_tabs_instead_of_dropping_them() {
        let theme = Theme::truecolor();
        let mut links = Vec::new();
        let lines = bbcode_lines(
            "[CODE]Name\tValue[/CODE]",
            "https://x.example",
            &mut links,
            &theme,
            false,
        );
        assert_eq!(lines.len(), 1);
        let rendered: String = lines[0].iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(
            rendered, "Name    Value",
            "a tab must expand to spaces, not disappear"
        );

        // Prove it actually paints that way, not just that the string looks
        // right — this is what would have caught the regression even if
        // `chunk_lines`' own output happened to look correct.
        let mut term = Terminal::new(TestBackend::new(20, 1)).expect("terminal");
        term.draw(|f| {
            let line = Line::from(lines[0].clone());
            f.render_widget(Paragraph::new(line), f.area());
        })
        .expect("draw");
        let buf = term.backend().buffer().clone();
        let drawn: String = (0..20).map(|x| buf[(x, 0)].symbol().to_string()).collect();
        assert!(drawn.starts_with("Name    Value"), "drawn: {drawn:?}");
    }

    /// Issue #566: `wrap_spans` used `used == 0` as a stand-in for "a wrap
    /// just happened, drop the runoff whitespace" — but `used` also starts
    /// at 0 on every fresh call, so a line's OWN leading whitespace (a
    /// `[CODE]` block's indentation) was silently eaten the moment the line
    /// went through the wrapper at all, even when it was nowhere near the
    /// wrap width.
    #[test]
    fn wrap_spans_keeps_a_lines_own_leading_whitespace() {
        let out = wrap_spans(&[Span::raw("    if x:")], 40);
        assert_eq!(out.len(), 1);
        let joined: String = out[0].iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "    if x:", "the four leading spaces must survive");

        // A genuine wrap must still drop the separating space at the break,
        // not carry it onto the next row — that half of the old behaviour
        // must not regress.
        let out = wrap_spans(&[Span::raw("aaaaa bbbbb")], 5);
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0]
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "aaaaa"
        );
        assert_eq!(
            out[1]
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "bbbbb"
        );

        // Issue #579 (a round-6 regression in the #566 fix above): a
        // leading whitespace run *wider than the wrap width itself* must be
        // dropped as runoff, not opened onto its own blank row — `line` is
        // still empty at `used == 0`, so flushing it unconditionally pushed
        // an empty `Vec` before the real content.
        let joined =
            |v: &Vec<Span<'static>>| v.iter().map(|s| s.content.as_ref()).collect::<String>();
        let out = wrap_spans(&[Span::raw(format!("{}x", " ".repeat(12)))], 10);
        assert_eq!(
            out.iter().map(joined).collect::<Vec<_>>(),
            vec!["x".to_string()],
            "an oversized leading whitespace run must not open a spurious blank row"
        );

        // The same run with nothing after it (a trailing-space-only line
        // from a pasted log) must collapse to exactly one (empty) row, not
        // two — the old bug pushed the flushed empty row AND the trailing
        // `out.push(line)` unconditional flush at the end of the function.
        let out = wrap_spans(&[Span::raw(" ".repeat(12))], 10);
        assert_eq!(
            out.iter().map(joined).collect::<Vec<_>>(),
            vec![String::new()],
            "a whitespace-only line wider than the width must yield one row, not two"
        );
    }

    /// Issue #566: a `[CODE]` block's indentation must round-trip through
    /// `rebuild_lines` — the thread view's main reading surface — not just
    /// through `wrap_spans` in isolation.
    #[test]
    fn code_block_indentation_survives_rebuild_lines() {
        let theme = Theme::truecolor();
        let mut s = thread_view_fixture();
        s.posts[0].message = "[CODE]def f():\n    return 1[/CODE]".into();
        s.rebuild_lines(&theme, &UNICODE);
        let text =
            |l: &Line<'static>| -> String { l.spans.iter().map(|s| s.content.as_ref()).collect() };
        assert!(
            s.lines.iter().any(|l| text(l).contains("    return 1")),
            "the four-space indentation must survive: {:?}",
            s.lines.iter().map(text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn wrap_spans_hard_splits_a_token_longer_than_the_line() {
        let long = "x".repeat(25);
        let spans = vec![Span::raw(long)];
        let out = wrap_spans(&spans, 10);
        assert_eq!(out.len(), 3);
        for l in &out {
            let w: usize = l.iter().map(Span::width).sum();
            assert!(w <= 10);
        }
        let out = wrap_spans(&[Span::raw("abcdefghij")], 5);
        assert_eq!(
            out.iter()
                .map(|r| r.iter().map(|s| s.content.as_ref()).collect::<String>())
                .collect::<Vec<_>>(),
            ["abcde", "fghij"]
        );
        let out = wrap_spans(&[Span::raw("abcde ")], 5);
        assert_eq!(out.len(), 1, "wrap runoff does not add an empty row");
    }

    #[test]
    fn wrap_spans_keeps_presentation_and_zwj_graphemes_whole() {
        use unicode_segmentation::UnicodeSegmentation;
        for src in [
            "abcd⚠\u{fe0f}e",
            "👨‍👩‍👧‍👦zzzz",
            "1234a\u{301}bc",
            "漢字⚠\u{fe0f}end",
            "abcd \u{301}e",
        ] {
            for width in 2..=10 {
                let rows = wrap_spans(&[Span::raw(src)], width);
                let text: Vec<String> = rows
                    .iter()
                    .map(|r| r.iter().map(|s| s.content.as_ref()).collect())
                    .collect();
                assert_eq!(text.concat(), src, "no content is lost at width {width}");
                let graphemes: Vec<&str> = text.iter().flat_map(|s| s.graphemes(true)).collect();
                assert_eq!(
                    graphemes,
                    src.graphemes(true).collect::<Vec<_>>(),
                    "cluster split at width {width}: {text:?}"
                );
                assert!(
                    text.iter().all(|s| cell_width(s) <= width),
                    "overflow at width {width}: {text:?}"
                );
            }
        }
        let rows = wrap_spans(&[Span::raw("⚠\u{fe0f}⚠\u{fe0f}")], 1);
        assert_eq!(
            rows.len(),
            2,
            "an oversized final cluster does not add an empty row"
        );
        assert_eq!(
            rows.iter()
                .flatten()
                .map(|s| s.content.as_ref())
                .collect::<String>(),
            "⚠\u{fe0f}⚠\u{fe0f}"
        );
        assert!(
            rows.iter()
                .flatten()
                .all(|s| s.content.is_empty() || s.content == "⚠\u{fe0f}")
        );
    }

    #[test]
    fn wrapped_presentation_graphemes_reach_the_drawn_cells_without_clipping() {
        let theme = Theme::truecolor();
        // Two styles exercise the actual span renderer as well as the
        // wrapper; the first token used to occupy six cells in a five-cell
        // row and lose the presentation glyph at the Paragraph edge.
        let spans = [
            Span::styled("abcd⚠\u{fe0f}e", theme.title()),
            Span::styled("FG", theme.dim()),
        ];
        let rows = wrap_spans(&spans, 5);
        let mut term = Terminal::new(TestBackend::new(5, 4)).unwrap();
        term.draw(|f| {
            f.render_widget(
                Paragraph::new(rows.iter().cloned().map(Line::from).collect::<Vec<_>>()),
                f.area(),
            );
        })
        .unwrap();
        let buffer = term.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), "a");
        assert_eq!(buffer[(3, 0)].symbol(), "d");
        assert_eq!(buffer[(0, 1)].symbol(), "⚠\u{fe0f}");
        assert_eq!(buffer[(2, 1)].symbol(), "e");
        assert_eq!(buffer[(3, 1)].symbol(), "F");
        assert_eq!(buffer[(4, 1)].symbol(), "G");
        assert_eq!(
            buffer[(0, 1)].fg,
            theme.title().fg.unwrap_or(ratatui::style::Color::Reset)
        );
        assert_eq!(
            buffer[(3, 1)].fg,
            theme.dim().fg.unwrap_or(ratatui::style::Color::Reset)
        );
    }

    #[test]
    fn wrapping_joins_a_grapheme_across_styles_using_its_base_style() {
        let theme = Theme::truecolor();
        for parts in [
            ("abcd⚠", "\u{fe0f}e", "⚠\u{fe0f}", 5),
            (
                "abcd👨",
                "\u{200d}👩\u{200d}👧\u{200d}👦e",
                "👨\u{200d}👩\u{200d}👧\u{200d}👦",
                5,
            ),
            ("abcda", "\u{301}e", "a\u{301}", 4),
        ] {
            let spans = [
                Span::styled(parts.0, theme.title()),
                Span::styled(parts.1, theme.dim()),
            ];
            let rows = wrap_spans(&spans, parts.3);
            let mut terminal = Terminal::new(TestBackend::new(parts.3 as u16, 4)).unwrap();
            terminal
                .draw(|f| {
                    f.render_widget(
                        Paragraph::new(rows.into_iter().map(Line::from).collect::<Vec<_>>()),
                        f.area(),
                    )
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(0, 1)].symbol(), parts.2);
            assert_eq!(
                buffer[(0, 1)].fg,
                theme.title().fg.unwrap_or(ratatui::style::Color::Reset)
            );
        }
    }

    #[test]
    fn wrapping_preserves_explicit_newlines_and_blank_lines() {
        for (source, expected) in [
            ("first\nsecond", vec!["first", "second"]),
            ("first\n\nsecond\n", vec!["first", "", "second", ""]),
            ("first\r\nsecond", vec!["first", "second"]),
            ("\n", vec!["", ""]),
            ("", vec![""]),
        ] {
            let rows = wrap_spans(&[Span::raw(source)], 40);
            let text: Vec<String> = rows
                .iter()
                .map(|r| r.iter().map(|s| s.content.as_ref()).collect())
                .collect();
            assert_eq!(text, expected, "{source:?}");
        }
        let rows = wrap_spans(&[Span::raw("first\r"), Span::raw("\nsecond")], 40);
        assert_eq!(rows.len(), 2, "a CRLF spanning two styles is one newline");
    }

    #[test]
    fn wrapping_preserves_nonadditive_whole_span_widths() {
        for token in ["\u{644}\u{627}", "\u{a4f8}\u{a4fc}", "א\u{200d}ל"] {
            let source = format!("xx {token}");
            let width = cell_width(&source);
            let rows = wrap_spans(&[Span::raw(source.clone())], width);
            let text: Vec<String> = rows
                .iter()
                .map(|r| r.iter().map(|s| s.content.as_ref()).collect())
                .collect();
            assert_eq!(text, [source], "a whole-span fit must not be wrapped early");
        }
    }

    /// The wrap budget is terminal cells, not `char`s. A CJK run billed one
    /// cell per char builds lines twice the panel width, and the body is
    /// drawn with no `Wrap`, so the overflow is clipped away silently.
    #[test]
    fn wrap_spans_measures_double_width_text_in_cells() {
        // 25 ideographs = 50 cells, no break opportunity: the hard split.
        let cjk: String = "\u{5e73}".repeat(25);
        let out = wrap_spans(&[Span::raw(cjk)], 10);
        assert_eq!(out.len(), 5, "50 cells over a 10-cell line");
        for l in &out {
            let w: usize = l.iter().map(Span::width).sum();
            assert_eq!(w, 10, "a full line is exactly 10 cells");
        }

        // Word wrapping: five 4-cell words do not fit three to a 10-cell line.
        let words =
            "\u{6f22}\u{5b57} \u{6f22}\u{5b57} \u{6f22}\u{5b57} \u{6f22}\u{5b57} \u{6f22}\u{5b57}";
        let out = wrap_spans(&[Span::raw(words)], 10);
        for l in &out {
            let w: usize = l.iter().map(Span::width).sum();
            assert!(w <= 10, "wrapped line overflows: {w} cells");
        }
        assert!(out.len() >= 3, "{} lines", out.len());

        // An odd `room` must never split a double-width char across the edge.
        let out = wrap_spans(&[Span::raw("abc\u{5e73}\u{5e73}\u{5e73}\u{5e73}")], 8);
        for l in &out {
            let w: usize = l.iter().map(Span::width).sum();
            assert!(w <= 8, "wrapped line overflows: {w} cells");
        }

        // Degenerate: a panel narrower than one character still terminates,
        // and drops nothing.
        let out = wrap_spans(&[Span::raw("\u{5e73}\u{5e73}")], 1);
        assert!(out.len() >= 2, "{} lines", out.len());
        let joined: String = out.iter().flatten().map(|sp| sp.content.as_ref()).collect();
        assert_eq!(joined, "\u{5e73}\u{5e73}", "no character is dropped");
    }

    // ---------- retained behaviour ----------

    #[test]
    fn push_bbcode_keeps_inline_formatting_on_same_line() {
        let theme = Theme::dark();
        let mut lines = Vec::new();
        let mut links = Vec::new();
        push_bbcode(
            &mut lines,
            &mut links,
            "Hello [B]world[/B] from [URL=https://example.com]Windows[/URL]!",
            "https://x.example",
            &theme,
            false,
        );
        assert_eq!(
            lines.len(),
            1,
            "inline styling should remain on a single line"
        );
        assert_eq!(links.len(), 1);
        assert_eq!(links[0], "https://example.com");
    }

    #[test]
    fn push_bbcode_respects_newlines() {
        let theme = Theme::dark();
        let mut lines = Vec::new();
        let mut links = Vec::new();
        push_bbcode(
            &mut lines,
            &mut links,
            "Line 1 with [B]bold[/B]\nLine 2 with [I]italic[/I]\n\nLine 4",
            "https://x.example",
            &theme,
            false,
        );
        assert_eq!(lines.len(), 4);
    }

    #[test]
    fn link_popup_clamps_out_of_bounds_selection() {
        let mut state = ThreadViewState {
            links: vec![
                "https://example.com/1".into(),
                "https://example.com/2".into(),
            ],
            sel_local: 10,
            link_popup: false,
            ..Default::default()
        };

        let act = thread_view_key(&mut state, key('o'));
        assert!(matches!(act, Action::None));
        assert!(state.link_popup);
        assert_eq!(state.sel_local, 1);

        let act = thread_view_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(matches!(act, Action::OpenUrl(url) if url == "https://example.com/2"));
        assert!(!state.link_popup);
    }

    /// Issue #604: a first-load failure leaves `last_page` at its `Default`
    /// of 0, so `[`/`]` (both gated on `page`/`last_page`) must stay inert —
    /// but a retry key must exist and must clear once a load starts, and the
    /// hints must advertise it instead of the ordinary (dead) key bar.
    #[test]
    fn thread_view_error_state_has_a_working_retry_and_state_aware_hints() {
        let mut state = ThreadViewState {
            thread: Thread {
                thread_id: 42,
                ..Default::default()
            },
            error: Some("connection reset".into()),
            page: 1,
            last_page: 0,
            ..Default::default()
        };

        assert!(
            matches!(thread_view_key(&mut state, key('[')), Action::None),
            "`[` must stay inert before any page is known"
        );
        assert!(
            matches!(thread_view_key(&mut state, key(']')), Action::None),
            "`]` must stay inert before any page is known"
        );

        let act = thread_view_key(&mut state, key('R'));
        assert!(
            matches!(act, Action::LoadThread(id, page) if id == 42 && page == 1),
            "R must retry the same page"
        );
        assert!(
            state.loading,
            "R must set loading so the spinner shows while it retries"
        );

        // Enter also retries while an error is showing.
        state.loading = false;
        let act = thread_view_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(matches!(act, Action::LoadThread(id, page) if id == 42 && page == 1));

        let hints = thread_view_hints(&state);
        let names: Vec<&str> = hints.keys.iter().map(|(k, _)| *k).collect();
        assert!(
            names.contains(&"R"),
            "the error hint bar must advertise R: {names:?}"
        );
        assert!(
            !names.contains(&"r"),
            "the dead ordinary key bar must not show while erroring: {names:?}"
        );
    }

    #[test]
    fn forum_tree_category_navigation_and_actions() {
        let nodes = vec![
            Node {
                node_id: 301,
                title: "Windows Forums".into(),
                description: "Category root".into(),
                type_data: None,
                node_type: "Category".into(),
                parent_node_id: 0,
                depth: 0,
                view_url: None,
            },
            Node {
                node_id: 302,
                title: "Windows Help and Support".into(),
                description: "Help forum".into(),
                type_data: None,
                node_type: "Forum".into(),
                parent_node_id: 301,
                depth: 1,
                view_url: None,
            },
            Node {
                node_id: 400,
                title: "Documentation Link".into(),
                description: "External docs".into(),
                type_data: None,
                node_type: "LinkForum".into(),
                parent_node_id: 301,
                depth: 1,
                view_url: Some("https://example.com/docs".into()),
            },
        ];

        let mut state = ForumTreeState {
            nodes: nodes.clone(),
            sel: 0, // Points to Category 301
            ..Default::default()
        };

        // Enter on a Category steps into its first child forum, never opens it.
        let act = forum_tree_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(matches!(act, Action::None));
        assert_eq!(state.sel, 1);

        let act = forum_tree_key(&mut state, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert!(matches!(act, Action::None));
        assert_eq!(state.sel, 0);

        let act = forum_tree_key(
            &mut state,
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
        );
        assert!(matches!(act, Action::None));
        assert_eq!(state.sel, 1);

        let act = forum_tree_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(matches!(act, Action::OpenThreadList(id, _) if id == 302));

        state.sel = 2;
        let act = forum_tree_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        );
        assert!(matches!(act, Action::OpenUrl(url) if url == "https://example.com/docs"));

        state.sel = 0;
        let act = forum_tree_key(&mut state, key('N'));
        assert!(matches!(act, Action::StartNewThread(id) if id == 302));

        let act = open_node_action(&nodes, 301, "Windows Forums");
        assert!(matches!(act, Action::OpenThreadList(id, _) if id == 302));

        let act = forum_tree_key(&mut state, key('L'));
        assert!(matches!(act, Action::OpenLatestThreads));
    }

    #[test]
    fn thread_view_shortcuts_and_type_rendering() {
        let mut thread = Thread {
            thread_id: 101,
            title: "How do I fix BSOD on Windows 11?".into(),
            username: "Alice".into(),
            user_id: 10,
            discussion_type: "question".into(),
            vote_score: 5,
            highlighted_post_ids: vec![202],
            ..Default::default()
        };
        thread.type_data = serde_json::json!({ "solution_post_id": 202 });

        let posts = vec![
            Post {
                post_id: 201,
                thread_id: 101,
                user_id: 10,
                username: "Alice".into(),
                message: "Here is my crash dump...".into(),
                is_first_post: true,
                ..Default::default()
            },
            Post {
                post_id: 202,
                thread_id: 101,
                user_id: 20,
                username: "Bob_Guru".into(),
                message: "Update your GPU driver to v550+.".into(),
                vote_score: 12,
                ..Default::default()
            },
        ];

        let theme = Theme::dark();
        let mut state = ThreadViewState {
            thread,
            posts,
            width: 100,
            ..Default::default()
        };
        state.rebuild_lines(&theme, &UNICODE);

        let rendered: String = state.lines.iter().map(text).collect();
        assert!(
            rendered.contains("marked solution"),
            "expected the solution callout"
        );
        assert!(rendered.contains("Bob_Guru"));

        let act = thread_view_key(&mut state, key('p'));
        assert!(matches!(act, Action::OpenProfile(uid, name) if uid == 10 && name == "Alice"));

        let act = thread_view_key(&mut state, key('n'));
        assert!(matches!(act, Action::None));
        assert_eq!(state.sel_post, 1);

        let act = thread_view_key(&mut state, key('p'));
        assert!(matches!(act, Action::OpenProfile(uid, name) if uid == 20 && name == "Bob_Guru"));

        let act = thread_view_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('P'), KeyModifiers::SHIFT),
        );
        assert!(matches!(act, Action::OpenProfile(uid, name) if uid == 10 && name == "Alice"));

        let act = thread_view_key(&mut state, key('l'));
        assert!(matches!(act, Action::ReactPost(pid) if pid == 202));

        let act = thread_view_key(&mut state, key('v'));
        assert!(matches!(act, Action::VotePost(pid, vt) if pid == 202 && vt == "up"));

        let act = thread_view_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('V'), KeyModifiers::SHIFT),
        );
        assert!(matches!(act, Action::VotePost(pid, vt) if pid == 202 && vt == "down"));

        let act = thread_view_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT),
        );
        assert!(matches!(act, Action::None));
        assert_eq!(state.sel_post, 0);

        assert!(matches!(
            thread_view_key(&mut state, key('w')),
            Action::Notice(_)
        ));
        assert!(matches!(
            thread_view_key(&mut state, key('1')),
            Action::None
        ));
    }

    /// `post_header_line`'s `justify` used to clip the username by chars, not
    /// cells (`clip_to` -> `chars().take(room)`), so a CJK username came back
    /// wider than the room it was clipped to and the later
    /// `width - rw - used` subtraction underflowed (issue #545). Every width
    /// in this sweep must render without panicking and stay within `width`.
    #[test]
    fn post_header_line_wide_username_narrow_panel_does_not_panic() {
        let theme = Theme::truecolor();
        let post = Post {
            username: "\u{6f22}".repeat(10),
            post_date: 1_700_000_000,
            ..Default::default()
        };
        for width in [36usize, 40, 48, 58, 78] {
            let l = post_header_line(&post, 1, &theme, width, &[]);
            assert!(l.width() <= width, "width {width}: {}", text(&l));
        }
    }

    /// Same underflow, reached via `thread_summary_line`'s `is_watching`
    /// right-hand side (issue #545).
    #[test]
    fn thread_summary_line_wide_username_narrow_panel_does_not_panic() {
        let theme = Theme::truecolor();
        let g = &UNICODE;
        let state = ThreadViewState {
            thread: Thread {
                username: "\u{6f22}".repeat(12),
                is_watching: true,
                ..Default::default()
            },
            ..Default::default()
        };
        for width in [60usize, 70, 80, 90, 100] {
            let l = thread_summary_line(&state, &theme, g, width);
            assert!(l.width() <= width, "width {width}: {}", text(&l));
        }
    }

    #[test]
    fn thread_view_u_key_opens_selected_post_url() {
        let mut state = ThreadViewState {
            thread: Thread {
                thread_id: 10,
                view_url: Some("https://windowsforum.com/threads/10/".into()),
                ..Default::default()
            },
            posts: vec![
                Post {
                    post_id: 101,
                    view_url: Some("https://windowsforum.com/posts/101/".into()),
                    ..Default::default()
                },
                Post {
                    post_id: 102,
                    view_url: Some("https://windowsforum.com/posts/102/".into()),
                    ..Default::default()
                },
            ],
            sel_post: 1,
            ..Default::default()
        };
        let act = thread_view_key(&mut state, key('u'));
        assert!(
            matches!(act, Action::OpenUrl(ref url) if url == "https://windowsforum.com/posts/102/")
        );

        // Fallback to thread view_url when post view_url is missing
        state.posts[1].view_url = None;
        let act2 = thread_view_key(&mut state, key('u'));
        assert!(
            matches!(act2, Action::OpenUrl(ref url) if url == "https://windowsforum.com/threads/10/")
        );
    }

    #[test]
    fn thread_view_link_popup_hints_and_empty_links_notice() {
        let mut state = ThreadViewState {
            thread: Thread {
                thread_id: 1,
                title: "Test".into(),
                ..Default::default()
            },
            posts: vec![Post {
                post_id: 1,
                ..Default::default()
            }],
            links: Vec::new(),
            link_popup: false,
            ..Default::default()
        };

        // o with empty links gives a notice instead of a silent no-op
        let act = thread_view_key(&mut state, key('o'));
        assert!(matches!(act, Action::Notice(ref msg) if msg.contains("No links")));

        // when popup is active, hints reflect popup controls
        state.links.push("https://example.com".into());
        state.link_popup = true;
        let hints = thread_view_hints(&state);
        let labels: Vec<&str> = hints.keys.iter().map(|(k, _)| *k).collect();
        assert_eq!(labels, vec!["Enter", "j/k", "Esc"]);

        // q closes the popup
        let act2 = thread_view_key(&mut state, key('q'));
        assert!(matches!(act2, Action::None));
        assert!(!state.link_popup);
    }

    #[test]
    fn home_and_forum_tree_notices_on_non_forum_node() {
        let mut home = HomeState {
            focus: Pane::Tree,
            tree: ForumTreeState {
                nodes: vec![
                    Node {
                        node_id: 1,
                        title: "Main Category".into(),
                        node_type: "Category".into(),
                        ..Default::default()
                    },
                    Node {
                        node_id: 2,
                        title: "A Link Forum".into(),
                        node_type: "LinkForum".into(),
                        ..Default::default()
                    },
                ],
                sel: 0,
                ..Default::default()
            },
            ..Default::default()
        };

        // m on Category notifies instead of silent no-op
        let act = home_key(&mut home, key('m'));
        assert!(matches!(act, Action::Notice(ref msg) if msg.contains("Pick a forum first")));

        // m on LinkForum notifies
        home.tree.sel = 1;
        let act2 = home_key(&mut home, key('m'));
        assert!(matches!(act2, Action::Notice(ref msg) if msg.contains("Pick a forum first")));

        // N on LinkForum (no child forums) notifies instead of silent no-op
        let act3 = forum_tree_key(&mut home.tree, key('N'));
        assert!(matches!(act3, Action::Notice(ref msg) if msg.contains("Pick a forum first")));
    }
}
