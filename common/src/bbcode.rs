//! BBCode → styled chunk renderer.
//!
//! Deliberately independent of any UI toolkit: output is a flat sequence of
//! `Chunk`s (styled text or hyperlinks) that the TUI maps onto ratatui spans
//! (with OSC-8 for links where the terminal supports them).
//!
//! House rule for unknown input: never silently drop content. Unknown tags
//! and malformed brackets pass through as literal text.

use std::borrow::Cow;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub code: bool,
    pub spoiler: bool,
    /// Quote nesting depth — the UI dims/indents by depth.
    pub quote_depth: u8,
    /// List nesting depth — the UI hangs bullets by depth.
    pub list_depth: u8,
    /// `[COLOR=…]`, resolved to RGB (#702). Innermost wins, and a value CSS
    /// would reject leaves the enclosing colour in place, as CSS does.
    pub color: Option<Rgb>,
    /// `[SIZE=n]` on XF's 1–7 scale, 4 being normal. A terminal cannot scale
    /// glyphs, so the renderer reads this as emphasis, not as points.
    pub size: Option<u8>,
    /// `[HEADING=n]` / `[H1]`–`[H3]`.
    pub heading: Option<u8>,
    /// `[CENTER]`, `[RIGHT]`, `[JUSTIFY]` — carried here because alignment
    /// belongs to the line, and only the renderer knows how wide a line is.
    pub align: Align,
    /// `[HIGHLIGHT]`.
    pub highlight: bool,
    /// `[FONT=…]` naming a monospace family — the one font distinction a
    /// terminal can honestly make.
    pub mono: bool,
}

/// A colour as XF resolves one: 8 bits per channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// Where a line sits in its width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Align {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

impl Align {
    fn parse(raw: &str) -> Option<Align> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "center" | "centre" => Some(Align::Center),
            "right" => Some(Align::Right),
            "justify" => Some(Align::Justify),
            "left" => Some(Align::Left),
            _ => None,
        }
    }
}

/// Parse a CSS colour the way XF's own output does: a named colour, `#rgb`,
/// `#rrggbb`, or `rgb()`/`rgba()`. Anything else is not a colour, and the
/// enclosing one stays in force (#702).
pub fn parse_color(raw: &str) -> Option<Rgb> {
    let v = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if let Some(hex) = v.strip_prefix('#') {
        // Byte length and byte slicing are only safe after proving that the
        // value is ASCII. Malformed forum content such as "#éa" must be
        // rejected, not allowed to index past a short Vec<char> or split a
        // UTF-8 code point.
        if !hex.as_bytes().iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let n = |s: &str| u8::from_str_radix(s, 16).ok();
        return match hex.len() {
            3 => {
                let d: Vec<char> = hex.chars().collect();
                Some(Rgb {
                    r: n(&format!("{}{}", d[0], d[0]))?,
                    g: n(&format!("{}{}", d[1], d[1]))?,
                    b: n(&format!("{}{}", d[2], d[2]))?,
                })
            }
            6 => Some(Rgb {
                r: n(&hex[0..2])?,
                g: n(&hex[2..4])?,
                b: n(&hex[4..6])?,
            }),
            _ => None,
        };
    }
    let lower = v.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("rgba(")
        .or_else(|| lower.strip_prefix("rgb("))
    {
        let body = rest.strip_suffix(')')?;
        let parts: Vec<&str> = body.split(',').collect();
        if parts.len() < 3 {
            return None;
        }
        let chan = |s: &str| -> Option<u8> {
            let s = s.trim();
            if let Some(pct) = s.strip_suffix('%') {
                let f: f32 = pct.trim().parse().ok()?;
                return Some((f.clamp(0.0, 100.0) * 2.55).round() as u8);
            }
            let f: f32 = s.parse().ok()?;
            Some(f.clamp(0.0, 255.0).round() as u8)
        };
        return Some(Rgb {
            r: chan(parts[0])?,
            g: chan(parts[1])?,
            b: chan(parts[2])?,
        });
    }
    named_color(&lower)
}

/// The CSS named colours XF's colour picker offers, plus the rest of the
/// basic set posts actually use. Not the full 148-name table: these are the
/// ones that appear in this site's own posts, and an unknown name correctly
/// falls through to "not a colour".
fn named_color(name: &str) -> Option<Rgb> {
    let rgb = |r, g, b| Some(Rgb { r, g, b });
    match name {
        "black" => rgb(0, 0, 0),
        "white" => rgb(255, 255, 255),
        "red" => rgb(255, 0, 0),
        "darkred" => rgb(139, 0, 0),
        "green" => rgb(0, 128, 0),
        "lime" => rgb(0, 255, 0),
        "limegreen" => rgb(50, 205, 50),
        "darkgreen" => rgb(0, 100, 0),
        "blue" => rgb(0, 0, 255),
        "darkblue" => rgb(0, 0, 139),
        "royalblue" => rgb(65, 105, 225),
        "navy" => rgb(0, 0, 128),
        "yellow" => rgb(255, 255, 0),
        "orange" => rgb(255, 165, 0),
        "darkorange" => rgb(255, 140, 0),
        "purple" => rgb(128, 0, 128),
        "rebeccapurple" => rgb(102, 51, 153),
        "magenta" | "fuchsia" => rgb(255, 0, 255),
        "pink" => rgb(255, 192, 203),
        "cyan" | "aqua" => rgb(0, 255, 255),
        "teal" => rgb(0, 128, 128),
        "gray" | "grey" => rgb(128, 128, 128),
        "darkgray" | "darkgrey" => rgb(169, 169, 169),
        "lightgray" | "lightgrey" => rgb(211, 211, 211),
        "silver" => rgb(192, 192, 192),
        "maroon" => rgb(128, 0, 0),
        "olive" => rgb(128, 128, 0),
        "brown" => rgb(165, 42, 42),
        "gold" => rgb(255, 215, 0),
        "indigo" => rgb(75, 0, 130),
        "violet" => rgb(238, 130, 238),
        "tan" => rgb(210, 180, 140),
        "transparent" => None,
        _ => None,
    }
}

/// Size values, mirroring `XF\BbCode\Renderer\Html::getTextSize` exactly
/// rather than guessing (#702).
///
/// XF's rule, and it is not the obvious one: a **pure integer** string maps
/// onto its 9/10/12/15/18/22/26-px ladder, where anything above 7 is the
/// TOP of that ladder (`[SIZE=200]` is the largest size, not an error); an
/// integer at or below zero means no size at all; otherwise only a bare
/// `Npx` is accepted, clamped to 8-36. Everything else — `+2`, `-1`,
/// `1.5em`, `120%` — renders with no size change, because XF's own
/// `strval(intval($x)) == strval($x)` test rejects them.
///
/// This site's posts carry all of those spellings, which is how the
/// difference was noticed: read as "two steps larger", `[SIZE=+2]` would
/// have drawn bold where the site draws nothing.
fn parse_size(raw: &str) -> Option<u8> {
    let v = raw
        .trim()
        .trim_matches('"')
        .replace("&quot;", "")
        .trim()
        .to_ascii_lowercase();
    // XF's "is this a pure integer?" test: the round-trip through intval,
    // compared with PHP's *loose* `==` — two numeric strings compare as
    // numbers, so `07` passes as 7 (XF draws it 26px, checked against the
    // live renderer). `intval` saturates at i64::MAX, so an integer past
    // that fails the round-trip and is no size at all — exactly where
    // Rust's i64 parse fails too (#118).
    let digits = v.strip_prefix('-').unwrap_or(&v);
    let pure_int = !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit());
    if pure_int {
        let n: i64 = v.parse().ok()?;
        if n <= 0 {
            return None;
        }
        // 1-6 are themselves; XF's `default` arm puts everything above on
        // the top rung.
        return Some(if n >= 7 { 7 } else { n as u8 });
    }
    let num = v.strip_suffix("px")?;
    if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    // The px branch takes `intval` of the digits, which saturates instead
    // of failing, and then clamps to 36: an enormous `Npx` is the top rung,
    // not "no size" (#118).
    let px: u32 = num.parse().unwrap_or(u32::MAX);
    Some(px_to_scale(px.clamp(8, 36) as f32))
}

/// A pixel size onto XF's ladder (9, 10, 12, 15, 18, 22, 26 px), by nearest
/// rung — the inverse of `getTextSize`'s own table.
fn px_to_scale(px: f32) -> u8 {
    const LADDER: [f32; 7] = [9.0, 10.0, 12.0, 15.0, 18.0, 22.0, 26.0];
    let mut best = 4u8;
    let mut best_d = f32::MAX;
    for (i, rung) in LADDER.iter().enumerate() {
        let d = (rung - px).abs();
        if d < best_d {
            best_d = d;
            best = i as u8 + 1;
        }
    }
    best
}

/// True for the families a terminal can honestly claim to render: it is all
/// monospace, so the only `[FONT]` distinction worth keeping is whether the
/// author asked for monospace on purpose.
fn is_monospace_font(raw: &str) -> bool {
    let v = raw.replace("&quot;", "").to_ascii_lowercase();
    [
        "monospace",
        "courier",
        "consolas",
        "menlo",
        "monaco",
        "mono",
    ]
    .iter()
    .any(|f| v.contains(f))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chunk {
    Text(String, Style),
    /// Visible label + target URL.
    Link(String, String, Style),
    /// `[IMG]url[/IMG]` — an inline image reference. Its own variant rather
    /// than a `Link` labelled `[image]` so a consumer can tell a picture
    /// apart from a link whose label merely reads that way: the compose
    /// preview turns these into a caption plus a real inline image, and
    /// guessing from a label would put a picture under `[URL=x][image][/URL]`.
    Image {
        url: String,
        /// The anchor target when the image sits inside `[URL=…]` — XF
        /// renders `<a href=full><img src=thumb></a>`, so `o`/the marker
        /// opens the anchor, not the picture (#620).
        link: Option<String>,
        style: Style,
    },
    /// `[HR]` — a horizontal rule. Its own variant because a rule spans the
    /// pane, and the parser has no idea how wide that is: emitting a fixed
    /// run of dashes (which is what this did until #703) draws a stub in the
    /// middle of a line instead of the rule XF renders as `<hr />`.
    Rule(Style),
    /// `[ATTACH]id[/ATTACH]` (and the `=full` / `type="full"` spellings) — an
    /// attachment referenced by id. Only whoever holds the post's (or the
    /// draft's) attachment list can turn the id into a URL, so the parser
    /// carries the id through untouched.
    Attach(String, Style),
}

/// An image a piece of BBCode points at, in source order — what
/// [`Chunk::image_ref`] and [`image_refs`] hand back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageRef {
    /// `[IMG]https://…[/IMG]`. Always http/https: any other scheme
    /// (`data:`, `javascript:`, `file:`) is dropped here rather than at the
    /// fetch, so no consumer can be talked into loading one.
    Url(String),
    /// `[ATTACH]id[/ATTACH]`, resolved against an attachment list by the
    /// caller. Non-numeric ids are dropped — XenForo attachment ids are
    /// integers.
    Attachment(u32),
}

impl Chunk {
    /// The image this chunk references, if it is one. `None` for text, links
    /// and for image references that cannot be fetched (a non-http `[IMG]`
    /// target, an `[ATTACH]` whose id is not a number).
    pub fn image_ref(&self) -> Option<ImageRef> {
        match self {
            Chunk::Image { url, .. } if is_http_url(url) => Some(ImageRef::Url(url.clone())),
            Chunk::Attach(id, _) => id.trim().parse::<u32>().ok().map(ImageRef::Attachment),
            _ => None,
        }
    }
}

/// Every image reference in `src`, in source order. Duplicates are kept: they
/// are separate references, and de-duplication is the caller's policy.
///
/// Tolerant in exactly the way [`render`] is, because it *is* `render`: tags
/// are case-insensitive, an unclosed `[IMG]` stays literal text, and an
/// `[IMG]` inside `[CODE]`/`[PLAIN]` is source, not a picture.
pub fn image_refs(src: &str) -> Vec<ImageRef> {
    render(src).iter().filter_map(Chunk::image_ref).collect()
}

/// True for an absolute http/https URL, scheme compared case-insensitively.
pub fn is_http_url(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

impl Style {
    /// Rebuild the style from per-frame-kind open counts. O(1) per call —
    /// the replacement for the O(depth) `from_stack` walk, which is what
    /// let the frame-depth cap go entirely (#622).
    fn from_counts(c: &FrameCounts) -> Style {
        Style {
            bold: c.bold > 0,
            italic: c.italic > 0,
            underline: c.underline > 0,
            strikethrough: c.strike > 0,
            code: c.code > 0,
            spoiler: c.spoiler > 0,
            quote_depth: c.quote.min(u8::MAX as u32) as u8,
            list_depth: c.list.min(u8::MAX as u32) as u8,
            color: c.colors.last().copied().flatten(),
            size: c.sizes.last().copied().flatten(),
            heading: c.headings.last().copied().flatten(),
            align: c.aligns.last().copied().unwrap_or_default(),
            highlight: c.highlight > 0,
            mono: c.mono > 0,
        }
    }
}

/// Per-frame-kind open counts — the incremental mirror of the frame stack.
/// Push/pop are O(1), so emission sites read `Style::from_counts` without
/// walking the stack, and nesting is limited by nothing but input size
/// (#622): XF declares `$maxDepth` but never enforces it, and real posts
/// nest 33 deep.
#[derive(Debug, Default, Clone)]
struct FrameCounts {
    bold: u32,
    italic: u32,
    underline: u32,
    strike: u32,
    spoiler: u32,
    code: u32,
    quote: u32,
    list: u32,
    highlight: u32,
    mono: u32,
    /// Value frames (#702). A count cannot express "innermost wins", so each
    /// of these is a stack of the *effective* value at that depth: push
    /// resolves against what was already in force, pop restores it, and both
    /// stay O(1) like the counters.
    colors: Vec<Option<Rgb>>,
    sizes: Vec<Option<u8>>,
    headings: Vec<Option<u8>>,
    aligns: Vec<Align>,
}

/// Apply (or, with `on = false`, reverse) `frame`'s style contribution.
fn apply_frame(frame: &Frame, c: &mut FrameCounts, on: bool) {
    macro_rules! bump {
        ($field:ident) => {{
            if on {
                c.$field = c.$field.saturating_add(1);
            } else {
                c.$field = c.$field.saturating_sub(1);
            }
        }};
    }
    match frame {
        Frame::Bold => bump!(bold),
        Frame::Italic => bump!(italic),
        Frame::Underline => bump!(underline),
        Frame::Strike => bump!(strike),
        Frame::Spoiler => bump!(spoiler),
        Frame::InlineCode | Frame::RichCode => bump!(code),
        Frame::Quote { .. } => bump!(quote),
        Frame::List(_) => bump!(list),
        // A heading always carries bold; popping it drops the contribution.
        Frame::TableHeader => bump!(bold),
        // `XF\BbCode\Renderer\Html::getHeadingTagMap`: 1/2/3 are h2/h3/h4
        // and everything else is a plain `div` — a block, but carrying no
        // heading weight at all. Level 0 here IS that div (#702).
        Frame::Heading(level) => {
            let real = (1..=3).contains(level);
            if real {
                bump!(bold);
            }
            if on {
                c.headings.push(real.then_some(*level));
            } else {
                c.headings.pop();
            }
        }
        // #702: the value frames. Each pushes the value that is in force
        // inside it — its own when the value parses, the enclosing one when
        // it does not, which is how CSS treats a value it cannot read.
        Frame::Color(v) => {
            if on {
                let inherited = c.colors.last().copied().flatten();
                c.colors.push(parse_color(v).or(inherited));
            } else {
                c.colors.pop();
            }
        }
        Frame::Size(v) => {
            if on {
                let inherited = c.sizes.last().copied().flatten();
                c.sizes.push(parse_size(v).or(inherited));
            } else {
                c.sizes.pop();
            }
        }
        Frame::Align(v) => {
            if on {
                let inherited = c.aligns.last().copied().unwrap_or_default();
                c.aligns.push(Align::parse(v).unwrap_or(inherited));
            } else {
                c.aligns.pop();
            }
        }
        Frame::Font(v) => {
            if is_monospace_font(v) {
                bump!(mono);
            }
        }
        Frame::Highlight => bump!(highlight),
        Frame::Link(_) | Frame::Table | Frame::TableRow | Frame::TableCell => {}
    }
}

/// The open tags, innermost last. A closing tag takes the innermost frame of
/// its own kind from wherever that sits, so the stack also keeps where the
/// frames of each kind are: looking for one through the whole stack made a
/// post of crossed or unmatched tags cost the square of its length (#195).
#[derive(Default)]
struct Frames {
    /// `None` where a frame was closed out of order. Never the last entry.
    frames: Vec<Option<Frame>>,
    /// For each `Kind`, the positions of its open frames, in order.
    open: [Vec<usize>; Kind::COUNT],
}

impl Frames {
    fn push(&mut self, frame: Frame) {
        self.open[Kind::of(&frame) as usize].push(self.frames.len());
        self.frames.push(Some(frame));
    }

    /// Close the innermost frame `[/name]` matches. The frames above it are
    /// unclosed inner tags and stay.
    fn take(&mut self, name: &str) -> Option<Frame> {
        let kind = *Kind::closed_by(name)
            .iter()
            .max_by_key(|kind| self.open[**kind as usize].last())?;
        let at = self.open[kind as usize].pop()?;
        let frame = self.frames[at].take();
        while self.frames.last().is_some_and(Option::is_none) {
            self.frames.pop();
        }
        frame
    }

    /// The innermost open list, which numbers the next item.
    fn list(&mut self) -> Option<&mut ListKind> {
        let at = *self.open[Kind::List as usize].last()?;
        match self.frames[at].as_mut() {
            Some(Frame::List(kind)) => Some(kind),
            _ => None,
        }
    }
}

/// Push a frame and keep the counters and the mirrored `Style` in step.
fn push_frame(stack: &mut Frames, c: &mut FrameCounts, style: &mut Style, frame: Frame) {
    apply_frame(&frame, c, true);
    *style = Style::from_counts(c);
    stack.push(frame);
}

/// Pop the innermost frame matching the closing tag name; false if none.
/// Only the matched frame's contribution is reversed (#622).
fn pop_matching(
    stack: &mut Frames,
    c: &mut FrameCounts,
    style: &mut Style,
    links: &mut Vec<String>,
    name: &str,
) -> bool {
    let Some(frame) = stack.take(name) else {
        return false;
    };
    if matches!(frame, Frame::Link(_)) {
        links.pop();
    }
    apply_frame(&frame, c, false);
    *style = Style::from_counts(c);
    true
}

/// What a closing tag looks for.
#[derive(Debug, Clone, Copy)]
enum Kind {
    Bold,
    Italic,
    Underline,
    Strike,
    Quote,
    List,
    Spoiler,
    InlineCode,
    RichCode,
    Heading,
    Color,
    Highlight,
    Size,
    Font,
    Align,
    Link,
    Table,
    TableRow,
    TableHeader,
    TableCell,
}

impl Kind {
    const COUNT: usize = Kind::TableCell as usize + 1;

    fn of(frame: &Frame) -> Kind {
        match frame {
            Frame::Bold => Kind::Bold,
            Frame::Italic => Kind::Italic,
            Frame::Underline => Kind::Underline,
            Frame::Strike => Kind::Strike,
            Frame::Quote { .. } => Kind::Quote,
            Frame::List(_) => Kind::List,
            Frame::Spoiler => Kind::Spoiler,
            Frame::InlineCode => Kind::InlineCode,
            Frame::RichCode => Kind::RichCode,
            Frame::Heading(_) => Kind::Heading,
            Frame::Color(_) => Kind::Color,
            Frame::Highlight => Kind::Highlight,
            Frame::Size(_) => Kind::Size,
            Frame::Font(_) => Kind::Font,
            Frame::Align(_) => Kind::Align,
            Frame::Link(_) => Kind::Link,
            Frame::Table => Kind::Table,
            Frame::TableRow => Kind::TableRow,
            Frame::TableHeader => Kind::TableHeader,
            Frame::TableCell => Kind::TableCell,
        }
    }

    /// The kinds of frame `[/name]` closes.
    fn closed_by(name: &str) -> &'static [Kind] {
        match name {
            "b" => &[Kind::Bold],
            "i" => &[Kind::Italic],
            "u" => &[Kind::Underline],
            "s" | "strike" => &[Kind::Strike],
            "sub" | "sup" => &[Kind::Italic, Kind::Bold],
            // #702 gave highlight its own frame; the closer table still paired
            // the name with Italic/Bold, so `[/HIGHLIGHT]` could never pop it —
            // it printed literally (leaking highlight to end of post) or stole
            // an enclosing bold/italic frame instead (#42).
            "highlight" => &[Kind::Highlight],
            "quote" => &[Kind::Quote],
            "list" => &[Kind::List],
            "spoiler" | "ispoiler" => &[Kind::Spoiler],
            "icode" | "inlinecode" => &[Kind::InlineCode],
            "code" => &[Kind::RichCode],
            "heading" | "h1" | "h2" | "h3" => &[Kind::Heading],
            "color" => &[Kind::Color],
            "size" => &[Kind::Size],
            "font" => &[Kind::Font],
            "left" | "center" | "right" | "justify" | "indent" => &[Kind::Align],
            "url" | "email" | "post" | "thread" => &[Kind::Link],
            "table" => &[Kind::Table],
            "tr" => &[Kind::TableRow],
            "th" => &[Kind::TableHeader],
            "td" => &[Kind::TableCell],
            _ => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListKind {
    Bullet,
    Numbered(usize),
    Alpha(usize),
}

impl ListKind {
    fn from_attr(attr: Option<&str>) -> Self {
        match attr {
            Some("1") => ListKind::Numbered(1),
            Some("a") | Some("A") => ListKind::Alpha(1),
            _ => ListKind::Bullet,
        }
    }

    fn next_marker(&mut self) -> String {
        match self {
            ListKind::Bullet => "• ".into(),
            ListKind::Numbered(n) => {
                let cur = *n;
                *n += 1;
                format!("{cur}. ")
            }
            ListKind::Alpha(n) => {
                let cur = *n;
                *n += 1;
                let c = (b'a' + ((cur - 1) % 26) as u8) as char;
                format!("{c}. ")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Frame {
    Bold,
    Italic,
    Underline,
    Strike,
    Quote {
        byline: Option<String>,
    },
    List(ListKind),
    Spoiler,
    InlineCode,
    /// `[CODE=rich]` — a code block whose body is BBCode (#114).
    RichCode,
    Heading(u8),
    Color(String),
    Highlight,
    Size(String),
    Font(String),
    Align(String),
    /// [URL=href] — content until [/URL] is the label.
    Link(String),
    Table,
    TableRow,
    TableHeader,
    TableCell,
}

/// Strip surrounding quotation marks ("..." or '...') and trim whitespace.
pub fn strip_quotes(s: &str) -> &str {
    let trimmed = s.trim();
    if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

/// Decode standard HTML entities commonly found in XenForo BBCode / API output.
pub fn decode_html_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        // No entity is longer than this, and a far `;` is not worth walking
        // to from every `&` in front of it (#195).
        const LONGEST: usize = 32;
        if let Some(semi) = after_amp.bytes().take(LONGEST).position(|b| b == b';') {
            let entity = &after_amp[..semi];
            let decoded: Option<Cow<'static, str>> = match entity {
                "amp" => Some("&".into()),
                "quot" => Some("\"".into()),
                "#039" | "apos" => Some("'".into()),
                "lt" => Some("<".into()),
                "gt" => Some(">".into()),
                "nbsp" | "#160" => Some(" ".into()),
                _ if entity.starts_with('#') => {
                    let num_str = &entity[1..];
                    let ch = if let Some(hex) = num_str
                        .strip_prefix('x')
                        .or_else(|| num_str.strip_prefix('X'))
                    {
                        u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                    } else {
                        num_str.parse::<u32>().ok().and_then(char::from_u32)
                    };
                    ch.map(|c| Cow::Owned(c.to_string()))
                }
                _ => None,
            };
            if let Some(d) = decoded {
                out.push_str(&d);
                rest = &after_amp[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

/// Parse XenForo quote attributes: e.g. "Alice, post: 12345, member: 678" -> ("Alice", Some(12345))
fn parse_quote_byline(raw: &str) -> (String, Option<u32>) {
    let unquoted = strip_quotes(raw);
    if let Some((author, rest)) = unquoted.split_once(',') {
        let post_id = rest.split(',').find_map(|part| {
            let part = part.trim();
            part.strip_prefix("post:")
                .and_then(|p| p.trim().parse::<u32>().ok())
        });
        (author.trim().to_string(), post_id)
    } else {
        (unquoted.to_string(), None)
    }
}

/// Resolve XenForo [MEDIA=site]id[/MEDIA] tags to valid hyperlinks and readable labels.
/// The video sites this client can hand to a player (#710).
///
/// Matched against the URLs `resolve_media` builds, so this is recognition of
/// our own output rather than a guess at the shape of the web — plus the
/// `youtu.be` short form and a bare `youtube.com/watch`, which posts carry as
/// plain links rather than `[MEDIA]` tags.
pub fn video_site(url: &str) -> Option<&'static str> {
    let u = url.trim().to_ascii_lowercase();
    let host_and_path = u
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(&u)
        .trim_start_matches("www.");
    if host_and_path.starts_with("youtube.com/watch")
        || host_and_path.starts_with("m.youtube.com/watch")
        || host_and_path.starts_with("youtu.be/")
        || host_and_path.starts_with("youtube.com/shorts/")
    {
        return Some("YouTube");
    }
    if host_and_path.starts_with("vimeo.com/") {
        return Some("Vimeo");
    }
    if host_and_path.starts_with("dailymotion.com/") || host_and_path.starts_with("dai.ly/") {
        return Some("Dailymotion");
    }
    None
}

fn resolve_media(site: &str, media_id: &str) -> (String, String) {
    let clean_id = media_id.trim();
    match site.to_ascii_lowercase().as_str() {
        "youtube" => (
            "[video: YouTube]".into(),
            format!("https://www.youtube.com/watch?v={clean_id}"),
        ),
        "vimeo" => (
            "[video: Vimeo]".into(),
            format!("https://vimeo.com/{clean_id}"),
        ),
        "twitter" => (
            "[media: Twitter/X]".into(),
            format!("https://twitter.com/x/status/{clean_id}"),
        ),
        "tiktok" => (
            "[video: TikTok]".into(),
            format!("https://www.tiktok.com/@user/video/{clean_id}"),
        ),
        "spotify" => (
            "[audio: Spotify]".into(),
            format!("https://open.spotify.com/track/{clean_id}"),
        ),
        other => {
            if clean_id.starts_with("http://") || clean_id.starts_with("https://") {
                (format!("[media: {other}]"), clean_id.to_string())
            } else {
                (
                    format!("[media: {other}]"),
                    format!("https://{other}.com/{clean_id}"),
                )
            }
        }
    }
}

fn ends_with_newline(chunks: &[Chunk]) -> bool {
    chunks.last().is_some_and(|c| match c {
        Chunk::Text(t, _) => t.ends_with('\n'),
        Chunk::Link(l, _, _) => l.ends_with('\n'),
        // Both render as a one-line placeholder, never a paragraph break.
        Chunk::Image { .. } | Chunk::Attach(..) => false,
        // A rule always ends its own line (#703).
        Chunk::Rule(_) => true,
    })
}

/// End the current line, unless it has ended already.
fn break_line(out: &mut Vec<Chunk>, style: &Style) {
    if !out.is_empty() && !ends_with_newline(out) {
        out.push(Chunk::Text("\n".into(), style.clone()));
    }
}

/// A quote, a list or a code block starts below what is in front of it, as
/// on the site (#197). An open link's label is in front of it too.
fn start_block(out: &mut Vec<Chunk>, pending: &mut Option<(String, String, usize)>, style: &Style) {
    flush_before_chunk(out, pending, style);
    break_line(out, style);
}

/// Does the source break the line here itself? Then a block adds no break of
/// its own, which would show as an empty line.
fn at_line_break(rest: &str) -> bool {
    rest.starts_with(['\n', '\r'])
}

/// The same after a block, where the closing tags of what is around it may
/// come first. The end of the post needs no break either.
fn ends_line(mut rest: &str) -> bool {
    while let Some(close) = rest
        .strip_prefix("[/")
        .and_then(|name| name.split_once(']'))
        .filter(|(name, _)| is_tag_name(name))
    {
        rest = close.1;
    }
    rest.is_empty() || at_line_break(rest)
}

fn emit_list_marker(out: &mut Vec<Chunk>, stack: &mut Frames, style: Style) {
    let marker = match stack.list() {
        Some(kind) => {
            // An item is a line of its own (#197).
            break_line(out, &style);
            kind.next_marker()
        }
        None => "• ".to_string(),
    };
    let mut st = style;
    st.bold = true;
    out.push(Chunk::Text(marker, st));
}

/// Render for the built-in site: `[POST]`/`[THREAD]`/`[GALLERY]` links
/// point at windowsforum.com. Screens render through [`render_at`] with the
/// session's origin; this is the fixed form the golden tests read.
pub fn render(src: &str) -> Vec<Chunk> {
    render_at(src, crate::config::BASE_URL)
}

/// Render with the links that name the site itself (`[POST=id]`,
/// `[THREAD=id]`, `[GALLERY=media, id]`) built on `origin`, so a post on
/// another forum links to that forum.
pub fn render_at(src: &str, origin: &str) -> Vec<Chunk> {
    let origin = origin.trim_end_matches('/');
    let mut out: Vec<Chunk> = Vec::new();
    let mut stack = Frames::default();
    // Incremental style mirror of `stack` (#622): O(1) push/pop instead of
    // an O(depth) walk per emitted chunk, which is what let the frame-depth
    // cap go.
    let mut counts = FrameCounts::default();
    let mut style = Style::default();
    // The open [URL] href, innermost last — the O(1) sibling of the frame
    // stack, so emit_text doesn't walk the stack per text run (#622).
    let mut links: Vec<String> = Vec::new();
    // `(buffered label, href, out.len() at open)` for the open [URL]
    // frame (#620, #663): out_at is what makes the href-as-label fallback
    // fire only for a body that produced no chunks at all.
    let mut link_label: Option<(String, String, usize)> = None;
    // Text runs buffered for the open [URL] frame, flushed as ONE
    // Chunk::Link when it closes (#620): XF renders one anchor around the
    // whole body, and the old per-run chunks gave every run its own [n]
    // marker. `None` = no link frame open.
    let mut misses = CloseMisses::default();
    let mut scan = TagScan::new(src);
    let mut rest = src;

    'outer: while !rest.is_empty() {
        let bracket = match rest.find('[') {
            Some(i) => i,
            None => {
                emit_text(&mut out, rest, style.clone(), &mut link_label);
                break;
            }
        };
        if bracket > 0 {
            emit_text(&mut out, &rest[..bracket], style.clone(), &mut link_label);
            rest = &rest[bracket..];
        }

        // Try to parse a tag at position 0.
        match parse_tag(rest, &mut scan) {
            Some(TagEvent::Open { name, value, len }) => {
                let raw_tag = &rest[..len];
                rest = &rest[len..];
                let tag_lower = name.to_ascii_lowercase();
                match tag_lower.as_str() {
                    "b" => push_frame(&mut stack, &mut counts, &mut style, Frame::Bold),
                    "i" => push_frame(&mut stack, &mut counts, &mut style, Frame::Italic),
                    "u" => push_frame(&mut stack, &mut counts, &mut style, Frame::Underline),
                    "s" | "strike" => {
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Strike)
                    }
                    "sub" | "sup" => push_frame(&mut stack, &mut counts, &mut style, Frame::Italic),
                    // #702: highlight is XF's marker pen, not bold — the
                    // renderer paints it as a background, which is what a
                    // reader recognises it by.
                    "highlight" => {
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Highlight)
                    }
                    "icode" | "inlinecode" => {
                        // XF's `icode` rule is `['plain' => true]` — children
                        // are literal, like [CODE]/[PHP]/[HTML]. Pushing a
                        // stack frame instead let the render loop keep
                        // scanning `[` inside the body, so a bracket in the
                        // content (e.g. `con2fb_map[i]`) opened a REAL `[i]`
                        // frame that leaked past `[/ICODE]` and a `[url]`
                        // opened a dangling link that swallowed the rest of
                        // the post (issue #540). Verbatim when a close tag
                        // exists; fall back to the old frame behaviour only
                        // when there is none, so an unclosed `[ICODE]` still
                        // degrades the way it always has rather than
                        // swallowing the rest of the document like [CODE]'s
                        // unclosed fallback does.
                        //
                        // `[ICODE=rich]` is the exception XF's own
                        // `parseValidateCode` makes: its children ARE BBCode
                        // (#114), so it is the frame, never the verbatim body.
                        if is_rich(value.as_deref()) {
                            push_frame(&mut stack, &mut counts, &mut style, Frame::InlineCode);
                        } else if let Some((inner, close_len)) = misses.split(src, rest, &tag_lower)
                        {
                            let mut st = style.clone();
                            st.code = true;
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text(decode_html_entities(inner), st));
                            rest = &rest[close_len..];
                        } else {
                            push_frame(&mut stack, &mut counts, &mut style, Frame::InlineCode);
                        }
                    }
                    // `[CODE=rich]`: XF parses the body as BBCode and draws
                    // it in a code box headed "Rich (BB code)" (#114) — the
                    // verbatim arm below printed `[B]bold[/B]` literally
                    // under a `[rich code]` header.
                    "code" if is_rich(value.as_deref()) => {
                        let mut hst = style.clone();
                        hst.bold = true;
                        flush_before_chunk(&mut out, &mut link_label, &style);
                        if !out.is_empty() && !ends_with_newline(&out) {
                            out.push(Chunk::Text("\n".into(), style.clone()));
                        }
                        out.push(Chunk::Text("[Rich (BB code)]\n".into(), hst));
                        // XF drops the blank lines that open the body.
                        rest = rest.trim_start_matches(['\r', '\n']);
                        push_frame(&mut stack, &mut counts, &mut style, Frame::RichCode);
                    }
                    "code" | "php" | "html" => {
                        let (inner, close_len) = take_until_close(rest, &tag_lower);
                        start_block(&mut out, &mut link_label, &style);
                        let mut st = style.clone();
                        st.code = true;
                        if let Some(v) = &value {
                            let clean_v = strip_quotes(v);
                            if !clean_v.is_empty() {
                                let mut hst = style.clone();
                                hst.bold = true;
                                flush_before_chunk(&mut out, &mut link_label, &style);
                                out.push(Chunk::Text(format!("[{clean_v} code]\n"), hst));
                            }
                        }
                        let decoded = decode_html_entities(inner.trim_matches('\n'));
                        flush_link_label(&mut out, &mut link_label, &style);
                        out.push(Chunk::Text(decoded, st.clone()));
                        flush_link_label(&mut out, &mut link_label, &style);
                        out.push(Chunk::Text("\n".into(), st));
                        rest = &rest[close_len..];
                    }
                    "plain" => {
                        let (inner, close_len) = take_until_close(rest, "plain");
                        emit_text(&mut out, inner, style.clone(), &mut link_label);
                        rest = &rest[close_len..];
                    }
                    "quote" => {
                        let byline = value.filter(|v| !v.trim().is_empty());
                        if byline.is_some() || !at_line_break(rest) {
                            start_block(&mut out, &mut link_label, &style);
                        }
                        if let Some(by) = &byline {
                            let (author, _) = parse_quote_byline(by);
                            let mut st = style.clone();
                            st.italic = true;
                            out.push(Chunk::Text(format!("{author} wrote:\n"), st));
                        }
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Quote { byline });
                    }
                    "list" => {
                        let kind = ListKind::from_attr(value.as_deref());
                        if !at_line_break(rest) {
                            start_block(&mut out, &mut link_label, &style);
                        }
                        push_frame(&mut stack, &mut counts, &mut style, Frame::List(kind));
                    }
                    "spoiler" | "ispoiler" => {
                        if let Some(title) = &value {
                            let clean = strip_quotes(title);
                            if !clean.is_empty() {
                                let mut st = style.clone();
                                st.bold = true;
                                flush_before_chunk(&mut out, &mut link_label, &style);
                                out.push(Chunk::Text(format!("[Spoiler: {clean}]\n"), st));
                            }
                        }
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Spoiler);
                    }
                    "color" => push_frame(
                        &mut stack,
                        &mut counts,
                        &mut style,
                        Frame::Color(value.unwrap_or_default()),
                    ),
                    "size" => push_frame(
                        &mut stack,
                        &mut counts,
                        &mut style,
                        Frame::Size(value.unwrap_or_default()),
                    ),
                    "font" => push_frame(
                        &mut stack,
                        &mut counts,
                        &mut style,
                        Frame::Font(value.unwrap_or_default()),
                    ),
                    "left" | "center" | "right" | "justify" => {
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Align(tag_lower))
                    }
                    "indent" => push_frame(
                        &mut stack,
                        &mut counts,
                        &mut style,
                        Frame::Align("indent".into()),
                    ),
                    "heading" => {
                        // `intval($option)`, then the 1/2/3 map — anything
                        // else (absent, 0, 9, "big") is a div, which this
                        // model spells level 0 (#702).
                        let level = value
                            .as_deref()
                            .and_then(|v| strip_quotes(v).trim().parse::<u8>().ok())
                            .filter(|n| (1..=3).contains(n))
                            .unwrap_or(0);
                        if !out.is_empty() && !ends_with_newline(&out) {
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text("\n".into(), style.clone()));
                        }
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Heading(level));
                    }
                    "h1" => {
                        if !out.is_empty() && !ends_with_newline(&out) {
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text("\n".into(), style.clone()));
                        }
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Heading(1));
                    }
                    "h2" => {
                        if !out.is_empty() && !ends_with_newline(&out) {
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text("\n".into(), style.clone()));
                        }
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Heading(2));
                    }
                    "h3" => {
                        if !out.is_empty() && !ends_with_newline(&out) {
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text("\n".into(), style.clone()));
                        }
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Heading(3));
                    }
                    "hr" => {
                        if !out.is_empty() && !ends_with_newline(&out) {
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text("\n".into(), style.clone()));
                        }
                        flush_before_chunk(&mut out, &mut link_label, &style);
                        // A rule is a block of its own: it owns its line, and
                        // whatever follows starts on the next one (#703).
                        out.push(Chunk::Rule(style.clone()));
                        out.push(Chunk::Text("\n".into(), style.clone()));
                    }
                    "table" => {
                        if !out.is_empty() && !ends_with_newline(&out) {
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text("\n".into(), style.clone()));
                        }
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Table);
                    }
                    "tr" => {
                        if !out.is_empty() && !ends_with_newline(&out) {
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text("\n".into(), style.clone()));
                        }
                        push_frame(&mut stack, &mut counts, &mut style, Frame::TableRow);
                    }
                    "th" => push_frame(&mut stack, &mut counts, &mut style, Frame::TableHeader),
                    "td" => push_frame(&mut stack, &mut counts, &mut style, Frame::TableCell),
                    "url" => match value.filter(|v| !v.trim().is_empty()) {
                        // XF stores entities in tag values exactly as in text
                        // (`&amp;` inside an href), so the target decodes like
                        // everything else (#650) — a literal `&amp;` in the
                        // href was a wrong link.
                        Some(href) => {
                            flush_link_label(&mut out, &mut link_label, &style);
                            let href = decode_html_entities(strip_quotes(&href));
                            link_label = Some((String::new(), href.clone(), out.len()));
                            links.push(href.clone());
                            push_frame(&mut stack, &mut counts, &mut style, Frame::Link(href));
                        }
                        None => {
                            flush_link_label(&mut out, &mut link_label, &style);
                            link_label = Some((String::new(), String::new(), out.len()));
                            links.push(String::new());
                            push_frame(
                                &mut stack,
                                &mut counts,
                                &mut style,
                                Frame::Link(String::new()),
                            );
                        }
                    },
                    "email" => match value.filter(|v| !v.trim().is_empty()) {
                        Some(target) => {
                            let clean = decode_html_entities(strip_quotes(&target));
                            let href = if clean.starts_with("mailto:") {
                                clean.to_string()
                            } else {
                                format!("mailto:{clean}")
                            };
                            flush_link_label(&mut out, &mut link_label, &style);
                            link_label = Some((String::new(), href.clone(), out.len()));
                            links.push(href.clone());
                            push_frame(&mut stack, &mut counts, &mut style, Frame::Link(href));
                        }
                        None => {
                            // XF's no-value form, `[email]addr[/email]`: the
                            // address is the tag BODY, not an attribute.
                            // Build the `mailto:` link the same way the
                            // value form does instead of leaving an empty
                            // href, which `emit_text` falls back to filling
                            // with the raw address as both label and target
                            // (issue #603).
                            if let Some((inner, close_len)) = misses.split(src, rest, "email") {
                                let st = style.clone();
                                let addr = decode_html_entities(inner.trim());
                                flush_before_chunk(&mut out, &mut link_label, &style);
                                out.push(Chunk::Link(addr.clone(), format!("mailto:{addr}"), st));
                                rest = &rest[close_len..];
                            } else {
                                links.push(String::new());
                                push_frame(
                                    &mut stack,
                                    &mut counts,
                                    &mut style,
                                    Frame::Link(String::new()),
                                );
                            }
                        }
                    },
                    "post" => {
                        let id = value.as_deref().map(strip_quotes).unwrap_or("");
                        let url = if !id.is_empty() {
                            format!("{origin}/posts/{id}/")
                        } else {
                            String::new()
                        };
                        flush_link_label(&mut out, &mut link_label, &style);
                        link_label = Some((String::new(), url.clone(), out.len()));
                        links.push(url.clone());
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Link(url));
                    }
                    "thread" => {
                        let id = value.as_deref().map(strip_quotes).unwrap_or("");
                        let url = if !id.is_empty() {
                            format!("{origin}/threads/{id}/")
                        } else {
                            String::new()
                        };
                        flush_link_label(&mut out, &mut link_label, &style);
                        link_label = Some((String::new(), url.clone(), out.len()));
                        links.push(url.clone());
                        push_frame(&mut stack, &mut counts, &mut style, Frame::Link(url));
                    }
                    "img" => {
                        if let Some((inner, close_len)) = misses.split(src, rest, "img") {
                            let st = style.clone();
                            // Entity-decoded like the [URL=] target (#650): a
                            // literal `&amp;` in the src was a dead image.
                            let trimmed = decode_html_entities(strip_quotes(inner.trim()));
                            if trimmed.is_empty() {
                                flush_before_chunk(&mut out, &mut link_label, &style);
                                out.push(Chunk::Text("[image]".into(), st));
                            } else {
                                let link = links.last().filter(|h| **h != trimmed).cloned();
                                flush_before_chunk(&mut out, &mut link_label, &style);
                                out.push(Chunk::Image {
                                    url: trimmed,
                                    link,
                                    style: st,
                                });
                            }
                            rest = &rest[close_len..];
                        } else if let Some(v) = &value {
                            let st = style.clone();
                            let url = decode_html_entities(strip_quotes(v));
                            let link = links.last().filter(|h| **h != url).cloned();
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Image {
                                url,
                                link,
                                style: st,
                            });
                        } else {
                            emit_text(&mut out, raw_tag, style.clone(), &mut link_label);
                        }
                    }
                    "media" => {
                        if let Some((inner, close_len)) = misses.split(src, rest, "media") {
                            let st = style.clone();
                            let site = value.as_deref().map(strip_quotes).unwrap_or("media");
                            let (label, url) = resolve_media(site, inner);
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Link(label, url, st));
                            rest = &rest[close_len..];
                        } else {
                            emit_text(&mut out, raw_tag, style.clone(), &mut link_label);
                        }
                    }
                    // XFMG's gallery embed (#672): `[GALLERY=media, <id>]`
                    // with an optional caption body — 29 live posts, mostly
                    // news reference lists. Renders as the caption (or a
                    // placeholder) linked to the media item's page, the
                    // same placeholder-plus-link treatment [MEDIA] gets.
                    "gallery" => {
                        if let Some((inner, close_len)) = misses.split(src, rest, "gallery") {
                            let st = style.clone();
                            let value = value.as_deref().map(strip_quotes).unwrap_or("");
                            let id = value
                                .split(',')
                                .nth(1)
                                .map(str::trim)
                                .filter(|id| !id.is_empty());
                            let url = id.map(|id| format!("{origin}/media/{id}/"));
                            if let Some(url) = url {
                                let caption = inner.trim();
                                let label = if caption.is_empty() {
                                    "[gallery media]".to_string()
                                } else {
                                    decode_html_entities(caption)
                                };
                                flush_before_chunk(&mut out, &mut link_label, &style);
                                out.push(Chunk::Link(label, url, st));
                                rest = &rest[close_len..];
                            } else {
                                emit_text(&mut out, raw_tag, style.clone(), &mut link_label);
                            }
                        } else {
                            emit_text(&mut out, raw_tag, style.clone(), &mut link_label);
                        }
                    }
                    "attach" => {
                        if let Some((inner, close_len)) = misses.split(src, rest, "attach") {
                            let st = style.clone();
                            let id = if inner.trim().is_empty() {
                                value.as_deref().map(strip_quotes).unwrap_or("").trim()
                            } else {
                                inner.trim()
                            };
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Attach(id.to_string(), st));
                            rest = &rest[close_len..];
                        } else if let Some(v) = &value {
                            let st = style.clone();
                            let clean = strip_quotes(v);
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Attach(clean.to_string(), st));
                        } else {
                            emit_text(&mut out, raw_tag, style.clone(), &mut link_label);
                        }
                    }
                    "user" => {
                        if let Some((inner, close_len)) = misses.split(src, rest, "user") {
                            let st = style.clone();
                            let name = inner.trim();
                            let name = name.strip_prefix('@').unwrap_or(name);
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text(format!("@{name}"), st));
                            rest = &rest[close_len..];
                        } else if let Some(v) = &value {
                            let st = style.clone();
                            let clean = strip_quotes(v);
                            let clean = clean.strip_prefix('@').unwrap_or(clean);
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text(format!("@{clean}"), st));
                        } else {
                            emit_text(&mut out, raw_tag, style.clone(), &mut link_label);
                        }
                    }
                    "*" => {
                        flush_before_chunk(&mut out, &mut link_label, &style);
                        emit_list_marker(&mut out, &mut stack, style.clone());
                    }
                    _ => {
                        // Unknown tag: literal passthrough, no frame pushed.
                        emit_text(&mut out, raw_tag, style.clone(), &mut link_label);
                    }
                }
            }
            Some(TagEvent::Close { name, len }) => {
                let raw_tag = &rest[..len];
                rest = &rest[len..];
                let tag_lower = name.to_ascii_lowercase();
                match tag_lower.as_str() {
                    "heading" | "h1" | "h2" | "h3" => {
                        if pop_matching(&mut stack, &mut counts, &mut style, &mut links, &tag_lower)
                            && !out.is_empty()
                            && !ends_with_newline(&out)
                        {
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text("\n".into(), style.clone()));
                        }
                    }
                    // Only a `[CODE=rich]` frame is ever open here; a plain
                    // CODE body was consumed whole with its closer.
                    "code" => {
                        if pop_matching(&mut stack, &mut counts, &mut style, &mut links, "code") {
                            if !out.is_empty() && !ends_with_newline(&out) {
                                flush_before_chunk(&mut out, &mut link_label, &style);
                                out.push(Chunk::Text("\n".into(), style.clone()));
                            }
                        } else {
                            emit_text(&mut out, raw_tag, style.clone(), &mut link_label);
                        }
                    }
                    "td" | "th" => {
                        if pop_matching(&mut stack, &mut counts, &mut style, &mut links, &tag_lower)
                        {
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text(" | ".into(), style.clone()));
                        }
                    }
                    "tr" => {
                        if pop_matching(&mut stack, &mut counts, &mut style, &mut links, "tr")
                            && !out.is_empty()
                            && !ends_with_newline(&out)
                        {
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text("\n".into(), style.clone()));
                        }
                    }
                    "table" => {
                        if pop_matching(&mut stack, &mut counts, &mut style, &mut links, "table")
                            && !out.is_empty()
                            && !ends_with_newline(&out)
                        {
                            flush_before_chunk(&mut out, &mut link_label, &style);
                            out.push(Chunk::Text("\n".into(), style.clone()));
                        }
                    }
                    "quote" | "list" => {
                        if !pop_matching(
                            &mut stack,
                            &mut counts,
                            &mut style,
                            &mut links,
                            &tag_lower,
                        ) {
                            emit_text(&mut out, raw_tag, style.clone(), &mut link_label);
                        } else if !ends_line(rest) {
                            start_block(&mut out, &mut link_label, &style);
                        }
                    }
                    // XF's hr is self-contained: the news template writes
                    // `[HR][/HR]` around every rule, and the close tag fell
                    // through to the unopened-closer arm and was emitted
                    // verbatim as a stray `[/HR]` line under the rule (#610).
                    "hr" => {}
                    _ => {
                        let links_before = links.len();
                        if pop_matching(&mut stack, &mut counts, &mut style, &mut links, &tag_lower)
                        {
                            // A [URL] frame just closed: flush its buffered
                            // label as the one Link chunk (#620).
                            if links.len() < links_before {
                                flush_link_label(&mut out, &mut link_label, &style);
                            }
                        } else {
                            // Closing tag for an unknown/unopened tag: keep it visible.
                            emit_text(&mut out, raw_tag, style.clone(), &mut link_label);
                        }
                    }
                }
            }
            Some(TagEvent::Star(len)) => {
                rest = &rest[len..];
                emit_list_marker(&mut out, &mut stack, style.clone());
            }
            None => {
                // Stray '[': literal.
                emit_text(&mut out, &rest[..1], style.clone(), &mut link_label);
                rest = &rest[1..];
                continue 'outer;
            }
        }
    }

    // An unclosed [URL=x] still owes its buffered label (#620).
    flush_link_label(&mut out, &mut link_label, &style);
    if out.is_empty() {
        out.push(Chunk::Text(String::new(), Style::default()));
    }
    out
}

/// Strip every `[QUOTE]…[/QUOTE]` block, nesting and all (#707).
///
/// This mirrors `XF\BbCode\ProcessorAction\StripQuotes`, which XF runs over a
/// post before offering it as a quote (`Str\Formatter::getBbCodeForQuote`):
/// the tag and everything inside it are removed outright. Everything else is
/// preserved byte for byte, which matters — WindowsForum's ContentIntegrity
/// addon re-derives a quote's fingerprint on save and compares it against
/// the source post, so a quote body that is not what XF would have produced
/// is recorded as an altered quote.
pub fn strip_quote_blocks(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut scan = TagScan::new(src);
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut plain_tag: Option<String> = None;
    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some((end, closing, name)) = tag_at(i, &mut scan)
        {
            let mut keep = depth == 0;
            if let Some(plain) = &plain_tag {
                // XF's parser does not recognize children of a plain tag.
                // In particular a BBCode sample containing [QUOTE] is text,
                // not a quote to remove (or an outer quote's closing tag).
                if closing && name == *plain && src[i + name.len() + 2..end - 1].is_empty() {
                    plain_tag = None;
                }
            } else if !closing && quote_plain_tag(&src[i..end], &name) {
                plain_tag = Some(name);
            } else if name == "quote" && closing {
                // An unmatched closer is literal text, as XF's parser treats
                // it — dropping it would delete characters the integrity
                // check's substring rule still needs (#43).
                depth = depth.saturating_sub(1);
            } else if name == "quote" {
                depth += 1;
                keep = false;
            }
            // A plain tag (including its opener and closer) is preserved in
            // the quote. Its children are never reconsidered as BBCode.
            if keep {
                out.push_str(&src[i..end]);
            }
            i = end;
            continue;
        }
        if depth == 0 {
            // Push the whole character, never a byte: slicing mid-codepoint
            // would corrupt the text the hash is taken over.
            let ch = src[i..].chars().next().unwrap_or('\u{fffd}');
            out.push(ch);
            i += ch.len_utf8();
        } else {
            let ch = src[i..].chars().next().unwrap_or('\u{fffd}');
            i += ch.len_utf8();
        }
    }
    out.trim().to_string()
}

/// The stock XF rule set's verbatim regions. CODE/ICODE=rich explicitly
/// permit BBCode children; ordinary code and plain tags do not. Invalid
/// option shapes must remain literal rather than hiding a real quote.
/// `CODE=rich` / `ICODE=rich`: the one option under which XF parses a code
/// tag's children as BBCode (`RuleSet::parseValidateCode`).
fn is_rich(value: Option<&str>) -> bool {
    value.is_some_and(|v| strip_quotes(v).eq_ignore_ascii_case("rich"))
}

fn quote_plain_tag(tag: &str, name: &str) -> bool {
    let option = &tag[name.len() + 1..tag.len() - 1];
    match name {
        "code" | "icode" => {
            option.is_empty()
                || option
                    .strip_prefix('=')
                    .is_some_and(|v| !strip_quotes(v).eq_ignore_ascii_case("rich"))
        }
        "plain" | "php" | "html" => option.is_empty(),
        "url" | "email" => option.is_empty(),
        "img" => option.is_empty() || option.starts_with(char::is_whitespace),
        "media" | "user" => option.starts_with('='),
        "attach" => true,
        _ => false,
    }
}

/// The tag starting at `at`, as `(end_offset, is_closing, lowercase_name)`.
/// `None` when the bracket does not open a well-formed tag.
///
/// The end of the tag is found by the same rules the render path applies
/// (`tag_close`, #602/#615): in `NAME="v]"` a `]` inside the quotes does
/// not close the tag (the terminator is `"]`), and in the attribute form
/// the first `]` outside a quoted value ends it — so the strip pass and
/// the parser can never disagree about where a `[QUOTE=…]` block ends (#43).
fn tag_at(at: usize, scan: &mut TagScan) -> Option<(usize, bool, String)> {
    /// Longest tag body we will look through for its terminator, matching
    /// the render path's cap.
    const TAG_BODY_SCAN: usize = 4096;
    let src = scan.src;
    let bytes = src.as_bytes();
    let mut i = at + 1;
    let closing = bytes.get(i) == Some(&b'/');
    if closing {
        i += 1;
    }
    let name_start = i;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'*') {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let name = src[name_start..i].to_ascii_lowercase();
    // Every fallback ends at the first `]` at or after `i`, like the render
    // path's. Byte scanning is safe: `"`, `'`, `]` and `[` are ASCII and
    // never appear inside a multi-byte UTF-8 sequence.
    let end = match bytes.get(i) {
        Some(b']') => i + 1,
        Some(b'=') if matches!(bytes.get(i + 1), Some(b'"' | b'\'')) => {
            // Quoted value form: the terminator is `delim]`, scanned with
            // the render path's cap; a value that never closes falls back
            // to the plain first `]`, exactly as tag_close does past its
            // cap.
            let delim = bytes[i + 1];
            let start = i + 2;
            let limit = bytes.len().min(start + TAG_BODY_SCAN);
            bytes[start..limit]
                .windows(2)
                .position(|w| w[0] == delim && w[1] == b']')
                .map(|p| start + p + 2)
                .or_else(|| scan.bracket(i).map(|p| p + 1))?
        }
        Some(b'=') => {
            // Unquoted value form — `[QUOTE=Trouble; 235284]`, the classic
            // XF byline: the render path ends it at the plain first `]`
            // and accepts anything between, brackets included (#84 — a
            // `[` refusal here disagreed with parse_tag and left such
            // quotes nested).
            scan.bracket(i)? + 1
        }
        Some(b) if b.is_ascii_whitespace() => {
            // Attribute form: the first `]` outside a quoted value, capped
            // like the render path (#615). An attribute form with no
            // `key=` option is literal text, not a tag — the render path's
            // own #616 rule, which the strip pass mirrors.
            let option = scan.option(i)?;
            let close = if option < i + TAG_BODY_SCAN {
                scan_attr_close(bytes, i, TAG_BODY_SCAN)
            } else {
                None
            };
            let close = close.or_else(|| scan.bracket(i))?;
            if option >= close {
                return None;
            }
            close + 1
        }
        _ => return None,
    };
    // parse_tag refuses an inner carrying a newline — a tag that spans
    // lines is literal text, and the strip pass agrees.
    if scan.line_end(name_start).is_some_and(|eol| eol < end - 1) {
        return None;
    }
    Some((end, closing, name))
}

/// Build the `[QUOTE]` block WindowsForum's integrity checker will accept
/// (#707).
///
/// The attribution is not decoration: `ContentIntegrity\Analyzer` parses
/// `post:` and `member:` out of it, requires both to be plain digits and to
/// appear once, checks `member` against the source post's real author, and
/// then requires the quote's semantic text to be a substring of the source
/// post's. So the body is the source message with nested quotes stripped —
/// exactly what XF's own "reply with quote" produces — and nothing else.
pub fn quote_block(username: &str, post_id: u32, user_id: u32, message: &str) -> String {
    let body = strip_quote_blocks(message);
    // The source segment is the text before the first attribute; XF writes
    // the username there. A comma inside it would be read as an attribute
    // separator, so it cannot carry one.
    let source = username.replace(',', " ");
    format!("[QUOTE=\"{source}, post: {post_id}, member: {user_id}\"]\n{body}\n[/QUOTE]\n\n")
}

/// Single-paragraph plain-text preview (thread list secondary line).
pub fn to_plain(src: &str) -> String {
    let mut s = String::new();
    for chunk in render(src) {
        match chunk {
            Chunk::Text(t, _) => s.push_str(&t),
            // In a one-line preview a rule is a separator, not a wall.
            Chunk::Rule(_) => s.push(' '),
            Chunk::Link(label, url, _) => {
                s.push_str(&label);
                if label != url && !url.is_empty() {
                    s.push_str(&format!(" ({url})"));
                }
            }
            Chunk::Image { url, .. } => {
                s.push_str("[image]");
                if !url.is_empty() {
                    s.push_str(&format!(" ({url})"));
                }
            }
            Chunk::Attach(id, _) => s.push_str(&format!("[attachment {id}]")),
        }
    }
    s.replace('\n', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

enum TagEvent {
    Open {
        name: String,
        value: Option<String>,
        len: usize,
    },
    Close {
        name: String,
        len: usize,
    },
    Star(usize),
}

/// Byte offset of the `]` that ends the tag starting at `s[0]`.
///
/// XF's rule for the value form is `[NAME="value"]` where the delimiter is
/// `"]` (Parser.php: `strpos($text, "$delim]", $startPos)`), so a `]` INSIDE a
/// quoted value is part of the value — `[url="…/computer[theverge.com]("]` and
/// `[QUOTE="[hun]tobias88, post: 1, member: 2"]` are both legal and render
/// correctly on the site. Ending the tag at the first `]` split them mid-value:
/// the href kept its opening quote (so `o` opened a site-relative URL) and the
/// rest of the value leaked into the body (issue #602).
///
/// Only the value form is special-cased; the attribute form (`[NAME attr="v"]`,
/// a space before the `=`), the close form and the bare form keep the first
/// `]` exactly as before. The scan for `"]` is capped so a hostile unterminated
/// quote cannot make the parse quadratic; past the cap it falls back to the
/// first `]`, which is what this function always used to return.
fn tag_close(s: &str, scan: &mut TagScan) -> Option<usize> {
    /// Longest quoted option value we will look through for the closing `"]`.
    const QUOTED_VALUE_SCAN: usize = 4096;
    let at = scan.at(s);
    let bytes = s.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'=' {
            let Some(&delim) = bytes.get(i + 1) else {
                break;
            };
            if delim != b'"' && delim != b'\'' {
                break;
            }
            let start = i + 2;
            let limit = bytes.len().min(start + QUOTED_VALUE_SCAN);
            // Byte scanning is safe: `"`, `'` and `]` are ASCII and never
            // appear inside a multi-byte UTF-8 sequence.
            if let Some(pos) = bytes
                .get(start..limit)
                .and_then(|hay| hay.windows(2).position(|w| w[0] == delim && w[1] == b']'))
            {
                return Some(start + pos + 1);
            }
            break;
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            // The tag name ends here. A `[` can never be part of the name
            // part that follows (only `=value` and ` attr` forms are legal),
            // and parse_tag's name check rejects any inner holding one — so
            // the bracket is literal no matter where a later `]` sits.
            // Refusing without looking for it is what keeps `[x[x[x…`
            // linear: the scan below otherwise walks from every bracket to
            // the next `]` (or end of input), quadratic on the UI thread
            // (the #607 class).
            if b == b'[' {
                return None;
            }
            if b.is_ascii_whitespace() {
                // Attribute form (`[NAME attr="v" …]`): the tag ends at the
                // first `]` OUTSIDE a quoted value — XF's attribute regex
                // allows `]` inside `"`/`'` quotes, and the news bot writes
                // alt text containing `[ICODE]…[/ICODE]`. The plain first-`]`
                // find ended such tags inside the alt text (#615). Without
                // an option in reach it is no tag whichever `]` ends it, so
                // a bracket-dense post does not pay the scan per bracket.
                if scan.bracket(at).is_some()
                    && scan
                        .option(at + i)
                        .is_some_and(|eq| eq < at + i + QUOTED_VALUE_SCAN)
                    && let Some(pos) = scan_attr_close(bytes, i, QUOTED_VALUE_SCAN)
                {
                    return Some(pos);
                }
            }
            break;
        }
        i += 1;
    }
    scan.bracket(at).map(|abs| abs - at)
}

/// First `]` at or after `from` that sits outside a quoted attribute value,
/// the walk capped like the value-form scan (#615). A quote that never
/// closes exhausts the cap and the caller falls back to the plain find.
fn scan_attr_close(bytes: &[u8], from: usize, cap: usize) -> Option<usize> {
    let limit = bytes.len().min(from + cap);
    let mut quote: Option<u8> = None;
    let mut i = from;
    while i < limit {
        let b = bytes[i];
        match quote {
            // Byte scanning is safe: quotes and `]` are ASCII and never
            // appear inside a multi-byte UTF-8 sequence.
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b']' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

/// The answer to "where is the next X at or after here", kept for the next
/// question. Offsets only ever move forward within one render, so one answer
/// holds for every later question up to the X it found. Asked once per
/// bracket without it, a bracket-dense post paid for the walk to a far X
/// each time — quadratic on the UI thread, the class the #607 close-tag miss
/// memo closed for `[/name]` scans.
#[derive(Default)]
struct NextAt {
    /// Offset the scan was asked from, and what it found (absolute in the
    /// source; `None` = there is none at or after it).
    entry: Option<(usize, Option<usize>)>,
}

impl NextAt {
    fn find(&mut self, at: usize, scan: impl FnOnce() -> Option<usize>) -> Option<usize> {
        if let Some((from, found)) = self.entry
            && at >= from
            && found.is_none_or(|pos| pos >= at)
        {
            return found;
        }
        let found = scan();
        self.entry = Some((at, found));
        found
    }
}

/// What reading a tag needs to know about the source beyond the tag's own
/// first characters. All offsets are absolute.
struct TagScan<'a> {
    src: &'a str,
    bracket: NextAt,
    line_end: NextAt,
    option: NextAt,
}

impl<'a> TagScan<'a> {
    fn new(src: &'a str) -> Self {
        TagScan {
            src,
            bracket: NextAt::default(),
            line_end: NextAt::default(),
            option: NextAt::default(),
        }
    }

    /// Where `rest`, a suffix of the source, starts.
    fn at(&self, rest: &str) -> usize {
        self.src.len() - rest.len()
    }

    /// First `]` at or after `at`. The memo is what keeps `[url="…` from a
    /// cut-off paste and `[u p` repeated from walking to it per bracket.
    fn bracket(&mut self, at: usize) -> Option<usize> {
        let src = self.src;
        self.bracket
            .find(at, || src[at..].find(']').map(|rel| at + rel))
    }

    /// First line break at or after `at`: no tag spans one.
    fn line_end(&mut self, at: usize) -> Option<usize> {
        let src = self.src;
        self.line_end
            .find(at, || src[at..].find(['\n', '\r']).map(|rel| at + rel))
    }

    /// First option at or after `at`: the `=` of a `key=`, which is a run of
    /// word characters immediately before it.
    fn option(&mut self, at: usize) -> Option<usize> {
        let b = self.src.as_bytes();
        self.option.find(at, || {
            (at.max(1)..b.len())
                .find(|&i| b[i] == b'=' && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'))
        })
    }
}

/// The run of tag-name characters `s` starts with, and what follows it.
fn split_name(s: &str) -> (&str, &str) {
    let end = s
        .bytes()
        .position(|b| !(b.is_ascii_alphanumeric() || b == b'_'))
        .unwrap_or(s.len());
    s.split_at(end)
}

/// Read the tag at the start of `s`, a suffix of the source.
///
/// Past the name this looks at nothing but `scan`'s memos until the tag is
/// known to be one: `s` may be the first of thousands of brackets in front of
/// the same far `]` (#195).
fn parse_tag(s: &str, scan: &mut TagScan) -> Option<TagEvent> {
    debug_assert!(s.starts_with('['));
    let at = scan.at(s);
    let close = tag_close(s, scan)?;
    if scan.line_end(at).is_some_and(|end| end < at + close) {
        return None;
    }
    let inner = &s[1..close];
    if let Some(name) = inner.strip_prefix('/') {
        let (name, after) = split_name(name.trim_start());
        if !is_tag_name(name) || !after.trim_start().is_empty() {
            return None;
        }
        return Some(TagEvent::Close {
            name: name.to_string(),
            len: close + 1,
        });
    }
    if let Some(after) = inner.trim_start().strip_prefix('*')
        && after.trim_start().is_empty()
    {
        return Some(TagEvent::Star(close + 1));
    }

    let (name, after) = split_name(inner);
    if !is_tag_name(name) {
        return None;
    }
    let value = if let Some(value) = after.strip_prefix('=') {
        // `[NAME=value]`, no space before the `=`: the real value form.
        Some(strip_quotes(value).to_string())
    } else if after.is_empty() {
        None
    } else {
        // A space after the name is the ATTRIBUTE form — `[NAME attr="v" …]`,
        // e.g. XF's auto-unfurl `[url unfurl="true"]` or `[ATTACH
        // type="full"]` — where `attr`'s value is NOT the tag's own value.
        // Returning it as `value` made every `[url unfurl="true"]…[/url]`
        // (XF's stored form for ~1,600 posts) resolve to the literal href
        // "true" instead of falling back to the link text (issue #539).
        //
        // XF only accepts this form when at least one `key=` option follows
        // (Parser.php: `if ($_options && $endChar == ']') openTag … else
        // pushText`) — `[i removed it]` and `[QUOTE = Trouble; 235284]` are
        // literal text, not a frame that swallows the rest of the post
        // (#616).
        let options = at + 1 + name.len();
        if !after.starts_with(char::is_whitespace)
            || scan.option(options).is_none_or(|eq| eq >= at + close)
        {
            return None;
        }
        None
    };

    Some(TagEvent::Open {
        name: name.to_string(),
        value,
        len: close + 1,
    })
}

fn is_tag_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 16
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Byte offset of the next `[/name]`, matched ASCII-case-insensitively in a
/// single forward pass.
///
/// It used to lowercase the *whole remaining document* per call (and the
/// callers below lowercased it a second time just to test for the close
/// tag), which made a post's parse cost quadratic in its tag count: 16 000
/// `[IMG]` tags took 425 ms, and every one of those parses happens on the UI
/// thread (issue #522). Scanning bytes is safe here because `[`, `/`, `]`
/// and ASCII letters never appear inside a multi-byte UTF-8 sequence.
fn find_close_tag(s: &str, name: &str) -> Option<usize> {
    let hay = s.as_bytes();
    let needle = name.as_bytes();
    let total = needle.len() + 3; // "[/" + name + "]"
    if hay.len() < total {
        return None;
    }
    let last = hay.len() - total;
    let mut i = 0usize;
    while i <= last {
        if hay[i] == b'['
            && hay[i + 1] == b'/'
            && hay[i + 2 + needle.len()] == b']'
            && hay[i + 2..i + 2 + needle.len()].eq_ignore_ascii_case(needle)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// `(content, bytes to consume)` for a tag that has a close tag; `None` when
/// it has none — the callers that used to ask `lower.contains("[/img]")`
/// first now ask this once and reuse the answer.
fn split_at_close<'a>(s: &'a str, name: &str) -> Option<(&'a str, usize)> {
    find_close_tag(s, name).map(|pos| (&s[..pos], pos + name.len() + 3))
}

/// Per-render memo of close-tag MISSES, one entry per tag name.
///
/// `find_close_tag` walks to end-of-input when there is no `[/name]`, and an
/// unclosed `[IMG]`/`[MEDIA]`/`[ATTACH]`/`[USER]`/`[EMAIL]`/`[ICODE]` does not
/// consume anything, so `"[IMG]".repeat(n)` used to cost Σ(n−k) byte steps —
/// 573 ms for a 100 KB post, re-paid on every resize and every `n`/`N`/`gg`/`G`
/// because the parse runs on the UI thread (issue #607). A miss at offset `o`
/// proves there is no `[/name]` at or after `o`, so every later query for that
/// name (offsets only ever move forward within one render) is answered from
/// here without a scan.
#[derive(Default)]
struct CloseMisses {
    /// `(tag name, lowest offset from which no close tag exists)`.
    entries: Vec<(String, usize)>,
}

impl CloseMisses {
    /// `split_at_close(rest, name)` with the miss memo in front of it. `rest`
    /// must be a suffix of `src` — it always is: `render` only ever advances
    /// it forward inside the source it was handed.
    fn split<'a>(&mut self, src: &str, rest: &'a str, name: &str) -> Option<(&'a str, usize)> {
        let offset = src.len() - rest.len();
        if let Some((_, from)) = self.entries.iter().find(|(n, _)| n == name)
            && offset >= *from
        {
            return None;
        }
        let found = split_at_close(rest, name);
        if found.is_none() {
            match self.entries.iter_mut().find(|(n, _)| n == name) {
                Some((_, from)) => *from = (*from).min(offset),
                None => self.entries.push((name.to_string(), offset)),
            }
        }
        found
    }
}

/// Find the closing tag for `name` (case-insensitive) returning content end
/// offset and the closing tag length.
fn take_until_close<'a>(s: &'a str, name: &str) -> (&'a str, usize) {
    split_at_close(s, name).unwrap_or((s, s.len()))
}

/// Emit plain text: inside a [URL] frame the whole run is a link; otherwise
/// bare http(s) URLs are auto-linked on the way through.
/// A non-text chunk (image/attach/icode/…) is about to be emitted inside a
/// `[URL]` frame (#663): flush any buffered label first so source order
/// holds, and otherwise mark the body non-empty so the close cannot add a
/// phantom href-as-label link on top of the chunk's own anchor.
///
/// The frame stays OPEN (#116): only the label so far is flushed, so text
/// after the chunk — `[URL=x]text [IMG]t[/IMG] more[/URL]` — is still the
/// anchor's. Dropping the pending frame here sent ` more` out as plain,
/// unlinked text. The frame keeps its start offset, and the chunk about to
/// land makes the body non-empty, so the close never adds a phantom
/// href-as-label link (#663); a whitespace-only run is spacing, not a label.
fn flush_before_chunk(
    out: &mut Vec<Chunk>,
    pending: &mut Option<(String, String, usize)>,
    style: &Style,
) {
    let Some((label, href, _)) = pending.as_mut() else {
        return;
    };
    let label = std::mem::take(label);
    if label.trim().is_empty() {
        if !label.is_empty() {
            out.push(Chunk::Text(label, style.clone()));
        }
    } else {
        let target = if href.is_empty() {
            label.clone()
        } else {
            href.clone()
        };
        out.push(Chunk::Link(label, target, style.clone()));
    }
}

/// Flush the buffered `[URL]` label as one `Chunk::Link` (#620). An empty
/// body means the href is the label (XF: `<a href="x"></a>` renders the
/// URL as the anchor text).
fn flush_link_label(
    out: &mut Vec<Chunk>,
    pending: &mut Option<(String, String, usize)>,
    style: &Style,
) {
    if let Some((label, href, out_at)) = pending.take() {
        // The href-as-label fallback applies only when the body produced NO
        // chunks at all (`[url=x][/url]`) — a body of non-text chunks (an
        // [IMG] inside the anchor) already carries its own anchor via
        // `Chunk::Image::link`, and a second self-link here was a phantom
        // marker plus a printed URL under every wrapped thumbnail (#663).
        let body_empty = out.len() == out_at && label.trim().is_empty();
        if body_empty && href.is_empty() {
            return;
        }
        // The body had chunks of its own (anchored already) and nothing but
        // spacing since the last of them: no link is owed (#116).
        if !body_empty && label.trim().is_empty() {
            if !label.is_empty() {
                out.push(Chunk::Text(label, style.clone()));
            }
            return;
        }
        let (label, target) = if href.is_empty() {
            (label.clone(), label)
        } else if body_empty {
            (href.clone(), href)
        } else {
            (label, href)
        };
        out.push(Chunk::Link(label, target, style.clone()));
    }
}

/// Emit plain text: inside a `[URL]` frame the run is buffered into the
/// anchor's label — flushed as ONE `Chunk::Link` when the frame closes
/// (#620), because XF renders one anchor around the whole body and per-run
/// chunks gave every run its own [n] marker; bare URLs inside the anchor
/// stop being auto-linked, a nested anchor not being a thing in HTML
/// either. Outside a frame, bare http(s) URLs are auto-linked.
fn emit_text(
    out: &mut Vec<Chunk>,
    text: &str,
    style: Style,
    pending: &mut Option<(String, String, usize)>,
) {
    // Inside a [URL] frame everything is the anchor's label.
    if let Some((label, _, _)) = pending {
        label.push_str(&decode_html_entities(text));
        return;
    }
    if text.is_empty() {
        return;
    }
    let decoded_text = decode_html_entities(text);
    let mut rest = decoded_text.as_str();
    while let Some(pos) = find_url(rest) {
        let (before, url, after) = split_url(rest, pos);
        if !before.is_empty() {
            out.push(Chunk::Text(before.to_string(), style.clone()));
        }
        out.push(Chunk::Link(url.to_string(), url.to_string(), style.clone()));
        rest = after;
    }
    if !rest.is_empty() {
        out.push(Chunk::Text(rest.to_string(), style));
    }
}

/// Offset of the next bare `http://` / `https://`, in one forward pass.
///
/// The lowercase-the-whole-remainder version this replaces was called once
/// per URL from `emit_text`, so a post that is mostly links cost O(n^2) —
/// 4 000 links took 75 ms, on the UI thread, per frame for a search page
/// (issue #522). Each scan here covers only the text up to the URL it
/// returns, and `emit_text` advances past it, so the whole run is linear.
fn find_url(s: &str) -> Option<usize> {
    fn starts_ci(hay: &[u8], needle: &[u8]) -> bool {
        hay.len() >= needle.len() && hay[..needle.len()].eq_ignore_ascii_case(needle)
    }
    let b = s.as_bytes();
    for i in 0..b.len() {
        if (b[i] | 0x20) == b'h'
            && (starts_ci(&b[i..], b"http://") || starts_ci(&b[i..], b"https://"))
        {
            return Some(i);
        }
    }
    None
}

/// Split `s` at the URL starting at `pos` into (before, url, after). The URL
/// ends at whitespace, a closing bracket/quote, or end-of-input (trailing
/// punctuation kept — imperfect, harmless). A `)` ends it only when it
/// closes nothing the URL itself opened (#115), the same balance rule as
/// `markdown::bare_url`: `…/wiki/X_(disambiguation)` keeps its paren, while
/// `(see https://x.example/a)` still stops before the prose's own.
fn split_url(s: &str, pos: usize) -> (&str, &str, &str) {
    let rest = &s[pos..];
    let mut depth = 0usize;
    let end = rest
        .char_indices()
        .find(|&(i, c)| {
            match c {
                '(' => depth += 1,
                ')' if depth > 0 => {
                    depth -= 1;
                    return false;
                }
                _ => {}
            }
            i > 0
                && matches!(
                    c,
                    ' ' | '\t' | '\n' | '\r' | ')' | ']' | '"' | '\'' | '<' | '>'
                )
        })
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    (&s[..pos], &rest[..end], &rest[end..])
}

#[cfg(test)]
mod tests {
    /// Issue #522: `render` must stay linear in the number of tags/URLs.
    /// Both scans used to lowercase the whole remaining input per tag/URL,
    /// which is quadratic — and every one of these parses runs on the UI
    /// thread (a search page re-parsed twenty messages twenty times a
    /// second). The bounds are deliberately loose: this is a complexity
    /// assertion, not a benchmark. Measured unoptimized on the dev box:
    /// 1.0 s before / 4.6 ms after for the 4 000-URL input.
    /// True when the machine is oversubscribed: absolute millisecond caps
    /// are meaningless under load (measured 4-40x swings at a load average
    /// of 13-16 on this sandbox), and the self-relative ratio asserts are
    /// what actually pins linearity. The caps still guard a quiet machine
    /// against algorithmic blowup.
    fn machine_busy() -> bool {
        std::fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|s| {
                s.split_whitespace()
                    .next()
                    .and_then(|f| f.parse::<f64>().ok())
            })
            .is_some_and(|load| {
                let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
                load > cpus as f64
            })
    }

    /// The absolute cap, enforced only on a quiet machine.
    fn cap(ms: f64, limit: f64, what: &str) {
        if machine_busy() {
            eprintln!("machine busy; skipping the absolute cap for {what} ({ms:.1} ms)");
        } else {
            assert!(ms < limit, "{what} took {ms:.1} ms (cap {limit})");
        }
    }

    #[test]
    fn render_is_linear_in_tag_and_url_count() {
        fn parse_ms(src: &str) -> f64 {
            // Best of three, like every linearity measurement here: the
            // minimum of three runs is stable under host load, and a real
            // quadratic blows every run.
            (0..3)
                .map(|_| {
                    let t = std::time::Instant::now();
                    let out = render(src);
                    assert!(!out.is_empty());
                    t.elapsed().as_secs_f64() * 1000.0
                })
                .fold(f64::INFINITY, f64::min)
        }

        let urls_4k = "see https://example.com/a here ".repeat(4000);
        let urls_16k = "see https://example.com/a here ".repeat(16000);
        let t4 = parse_ms(&urls_4k);
        assert!(
            t4 < 400.0,
            "4 000 URLs took {t4:.1} ms — the URL scan is not linear"
        );
        let t16 = parse_ms(&urls_16k);
        assert!(
            t16 < 8.0 * t4.max(1.0),
            "4x the input cost {:.1}x the time ({t4:.1} ms -> {t16:.1} ms): quadratic",
            t16 / t4.max(0.001)
        );

        // Same for close-tag search, which has its own scan.
        let imgs = "[IMG]https://example.com/a.png[/IMG] x ".repeat(4000);
        let ti = parse_ms(&imgs);
        cap(ti, 400.0, "4 000 [IMG] tags");
    }

    /// Issue #607: the same contract for UNCLOSED tags, which #522's fix did
    /// not cover. `[IMG]` with no `[/IMG]` consumes nothing and rescans the
    /// whole remainder (573 ms for 100 KB before the miss memo), and an
    /// unclosed `[B]` left a frame on the stack forever so every
    /// `Style::from_stack` walk grew with the post (312 ms for 80 KB before
    /// the depth cap; the cap bounds that walk at 20 frames, so the style
    /// itself needs no memo). Both re-run on every resize and every n/N/gg/G.
    /// Measured unoptimized on the dev box: 31 ms and 36 ms respectively.
    #[test]
    fn render_is_linear_in_unclosed_tags() {
        fn parse_ms(src: &str) -> f64 {
            // Best of three, like every linearity measurement here: the
            // minimum of three runs is stable under host load, and a real
            // quadratic blows every run.
            (0..3)
                .map(|_| {
                    let t = std::time::Instant::now();
                    let out = render(src);
                    assert!(!out.is_empty());
                    t.elapsed().as_secs_f64() * 1000.0
                })
                .fold(f64::INFINITY, f64::min)
        }

        let imgs = "[IMG]".repeat(20000); // 100 KB, accepted by XF verbatim
        let ti = parse_ms(&imgs);
        cap(ti, 500.0, "20 000 unclosed [IMG]");

        let bolds = "[B]x".repeat(20000); // 80 KB
        let tb = parse_ms(&bolds);
        cap(tb, 500.0, "20 000 unclosed [B]");

        // …and the growth is linear, not quadratic.
        let half = parse_ms(&"[IMG]".repeat(10000));
        assert!(
            ti < 8.0 * half.max(1.0),
            "2x the input cost {:.1}x the time ({half:.1} ms -> {ti:.1} ms): quadratic",
            ti / half.max(0.001)
        );
    }

    /// A bracket-dense post whose tags never parse. Three shapes, each once
    /// quadratic on the UI thread (the #607 class, with `]` instead of
    /// `[/name]`):
    /// - `[x[x[x…` made the name scan stop at the next `[` and the fallback
    ///   `find(']')` walk to the document's last `]` for every bracket;
    /// - `[u p` repeated walks to end-of-input through the same fallback;
    /// - `[url="paste` repeated (a cut-off paste) walks through the
    ///   unterminated-quote fallback, capped at 4096 bytes per bracket by
    ///   the #602 hardening.
    ///
    /// The first two must be flat-out linear; the third keeps its flat
    /// per-bracket cap but must not also grow with the document.
    #[test]
    fn render_is_linear_in_bracket_dense_posts() {
        fn parse_ms(src: &str) -> f64 {
            // Best of three: a scheduler star on a loaded host inflates one
            // sample, and both the absolute caps and the ratio asserts
            // compare two samples — the minimum approaches the true cost
            // and is stable under load, while a real quadratic blows every
            // sample anyway.
            (0..3)
                .map(|_| {
                    let t = std::time::Instant::now();
                    let out = render(src);
                    assert!(!out.is_empty());
                    t.elapsed().as_secs_f64() * 1000.0
                })
                .fold(f64::INFINITY, f64::min)
        }

        // 80 KB: every `[x` fails to parse, one `]` at the very end.
        let dense = format!("{}]", "[x".repeat(40000));
        let td = parse_ms(&dense);
        cap(td, 500.0, "40 000 `[x` and a late `]`");

        // ~80 KB: whitespace after the name, no `]` anywhere.
        let spaced = "[u p".repeat(20000);
        let ts = parse_ms(&spaced);
        cap(ts, 500.0, "20 000 `[u p` with no `]`");

        // ~24 KB: unterminated quoted values, no `]` anywhere.
        let truncated = "[url=\"paste".repeat(2000);
        let tt = parse_ms(&truncated);
        // The ratio assert below is the linearity pin; the absolute cap is
        // a load guard and has headroom for a busy machine (it measured
        // 200-220 ms here under parallel test load).
        cap(tt, 500.0, "2 000 truncated `[url=\"`");

        // …and the growth is linear, not quadratic.
        let dense_half = parse_ms(&format!("{}]", "[x".repeat(20000)));
        let spaced_half = parse_ms(&"[u p".repeat(10000));
        assert!(
            td < 8.0 * dense_half.max(1.0) && ts < 8.0 * spaced_half.max(1.0),
            "2x the input cost more than 8x the time (dense {dense_half:.1} -> {td:.1} ms, \
             spaced {spaced_half:.1} -> {ts:.1} ms): quadratic"
        );
    }

    /// #195: shapes that made one tag cost as much as everything before it.
    /// The parse runs on the UI thread, so each has to stay linear.
    #[test]
    fn crafted_tag_soup_stays_linear() {
        fn best_ms(run: fn(&str), src: &str) -> f64 {
            (0..3)
                .map(|_| {
                    let t = std::time::Instant::now();
                    run(src);
                    t.elapsed().as_secs_f64() * 1000.0
                })
                .fold(f64::INFINITY, f64::min)
        }
        type Shape = (&'static str, fn(usize) -> String);
        let shapes: [Shape; 8] = [
            ("closers nothing opened", |n| {
                "[b]".repeat(n) + &"[/i]".repeat(n)
            }),
            ("closers far below the top", |n| {
                "[b]".repeat(n) + &"[i]".repeat(n) + &"[/b]".repeat(n)
            }),
            ("items of a list far below", |n| {
                "[list]".to_string() + &"[b]".repeat(n) + &"[*]".repeat(n)
            }),
            ("nested openers", |n| "[x ".repeat(n) + "]"),
            ("nested openers, a far option", |n| "[x ".repeat(n) + "a=b]"),
            ("nested openers, no real option", |n| {
                "[x ".repeat(n) + &"= ".repeat(n) + "]"
            }),
            ("brackets before a far equals sign", |n| {
                "[!=".repeat(n) + &"[".repeat(n) + "]"
            }),
            ("ampersands before a far semicolon", |n| {
                "&".repeat(8 * n) + ";"
            }),
        ];
        type Pass = (&'static str, fn(&str));
        let passes: [Pass; 2] = [
            ("render", |src| assert!(!render(src).is_empty())),
            ("quote", |src| assert!(!strip_quote_blocks(src).is_empty())),
        ];
        for (name, shape) in shapes {
            for (pass, run) in passes {
                // Linear is 16x and quadratic 256x, which leaves room for a
                // loaded machine in between.
                let small = best_ms(run, &shape(1_000));
                let large = best_ms(run, &shape(16_000));
                assert!(
                    large < 96.0 * small.max(0.5),
                    "{pass}, {name}: 16x the input cost {:.0}x the time \
                     ({small:.1} ms -> {large:.1} ms)",
                    large / small.max(0.001)
                );
            }
        }
    }

    /// #197: a quote, a code block and a list start and end on lines of
    /// their own, whatever the author typed around them.
    #[test]
    fn block_tags_do_not_run_into_the_text_around_them() {
        let text = |src: &str| {
            render(src)
                .iter()
                .map(|c| match c {
                    Chunk::Text(t, _) | Chunk::Link(t, _, _) => t.as_str(),
                    _ => "",
                })
                .collect::<String>()
        };
        for (src, want) in [
            (
                "Thanks![QUOTE=\"Bob\"]x[/QUOTE]It worked",
                "Thanks!\nBob wrote:\nx\nIt worked",
            ),
            ("Thanks![QUOTE]x[/QUOTE]It worked", "Thanks!\nx\nIt worked"),
            ("Run[CODE]dir[/CODE]first", "Run\ndir\nfirst"),
            (
                "Run[CODE=cmd]dir[/CODE]first",
                "Run\n[cmd code]\ndir\nfirst",
            ),
            ("Try[LIST][*]a[/LIST]then", "Try\n\u{2022} a\nthen"),
            ("[LIST][*]a[*]b[/LIST]", "\u{2022} a\n\u{2022} b"),
            // Two quotes, one in the other.
            (
                "[QUOTE=A][QUOTE=B]x[/QUOTE]y[/QUOTE]z",
                "A wrote:\nB wrote:\nx\ny\nz",
            ),
            // The link in front is a line of its own as well.
            ("[URL=https://a.test]a[/URL][QUOTE]x[/QUOTE]", "a\nx"),
            // Where the source breaks the line already, nothing is added.
            ("a\n[QUOTE]x[/QUOTE]\nb", "a\nx\nb"),
            ("[B]a\n[QUOTE]x[/QUOTE][/B]\nb", "a\nx\nb"),
            ("a[QUOTE]\nx\n[/QUOTE]b", "a\nx\nb"),
            ("a[LIST]\n[*]x\n[/LIST]b", "a\n\u{2022} x\nb"),
            ("a\r\n[QUOTE]x[/QUOTE]\r\nb", "a\r\nx\r\nb"),
            ("[QUOTE]x[/QUOTE]", "x"),
        ] {
            assert_eq!(text(src), want, "{src:?}");
        }
    }

    /// The bracket fast-fail is a speed-up only: the soup itself stays
    /// visible verbatim, and a real tag after it still renders.
    #[test]
    fn bracket_soup_stays_literal_and_real_tags_still_render() {
        let src = "[x[x[x]hello [b]bold[/b]";
        let text = texts(&render(src)).concat();
        assert!(text.contains("[x[x[x]hello"), "{text:?}");
        assert!(text.contains("bold"), "{text:?}");
        assert!(!text.contains("[b]"), "{text:?}");
    }

    /// XF stores entities in tag values exactly as in text, and the target
    /// of a link or image must decode like the label does (#650): a literal
    /// `&amp;` in the href was a wrong link, in an [IMG] src a dead image.
    #[test]
    fn url_and_img_targets_are_entity_decoded() {
        let url = render("[url=\"https://x.test/?a=1&amp;b=2\"]link[/url]");
        match &url[0] {
            Chunk::Link(label, href, _) => {
                assert_eq!(label.as_str(), "link");
                assert_eq!(href, "https://x.test/?a=1&b=2", "the href must decode");
            }
            other => panic!("expected a link, got {other:?}"),
        }
        let img = render("[IMG]https://x.test/a&amp;b.png[/IMG]");
        let Chunk::Image { url, .. } = &img[0] else {
            panic!("expected an image, got {:?}", img[0])
        };
        assert_eq!(url, "https://x.test/a&b.png");
    }

    /// #616: XF only opens the attribute form when a `key=` option follows
    /// the space — `[i removed it]` and `[QUOTE = Trouble; 235284]` are
    /// literal text, not frames that swallow the rest of the post.
    #[test]
    fn attribute_form_without_an_option_is_literal_text() {
        let chunks = render("before [i removed it] after");
        let after = chunks
            .iter()
            .find(|c| matches!(c, Chunk::Text(t, _) if t.contains("after")))
            .unwrap();
        if let Chunk::Text(_, s) = after {
            assert!(!s.italic, "no option, no italic frame: {s:?}");
            assert!(!s.bold, "no option, no stray frame: {s:?}");
        }
        let all = texts(&chunks).concat();
        assert!(
            all.contains("[i removed it]"),
            "still visible verbatim: {all:?}"
        );

        // `[QUOTE = Trouble; 235284]` (space before `=`, no `key=`): literal.
        let chunks = render("[QUOTE = Trouble; 235284] body");
        let all = texts(&chunks).concat();
        assert!(all.contains("[QUOTE = Trouble; 235284]"), "{all:?}");
        assert!(
            !chunks
                .iter()
                .any(|c| matches!(c, Chunk::Text(_, s) if s.quote_depth > 0))
        );
    }

    /// #615: attribute-form values may contain `]` inside quotes (news alt
    /// text carries [ICODE]…[/ICODE]); the tag ends at the first `]`
    /// outside quotes, so the attachment id is the body, not the alt tail.
    #[test]
    fn attribute_form_close_skips_quoted_values() {
        let src = "[ATTACH alt=\"specs [ICODE]cmd[/ICODE] stats.\"]150883[/ATTACH]";
        match &render(src)[0] {
            Chunk::Attach(id, _) => assert_eq!(id, "150883", "src: {src}"),
            other => panic!("expected the attachment id, got {other:?}"),
        }
    }

    /// …and the attribute form with a real option still opens (#539's
    /// unfurl case, and `[ATTACH type=…]`).
    #[test]
    fn attribute_form_with_an_option_still_opens() {
        let chunks = render("[ATTACH type=\"full\"]1[/ATTACH]");
        assert!(matches!(&chunks[0], Chunk::Attach(id, _) if id == "1"));
        // Per #539, the attribute form has no tag *value*: the href falls
        // back to the link text itself.
        let chunks = render("[url unfurl=\"true\"]site[/url]");
        assert!(
            matches!(&chunks[0], Chunk::Link(l, h, _) if l == "site" && h == "site"),
            "{:?}",
            chunks[0]
        );
    }

    /// #620: a [URL] frame is ONE anchor around its whole body. An empty
    /// body renders the URL as its own label; runs inside the anchor merge
    /// into a single link (one [n] marker in the thread view), and an [IMG]
    /// inside the anchor carries the href for `o`/the marker while still
    /// painting from its own src.
    #[test]
    fn url_frame_wraps_its_whole_body() {
        let chunks = render("[url=https://example.com/x][/url] tail");
        assert!(
            matches!(&chunks[0], Chunk::Link(l, h, _)
                if l == "https://example.com/x" && h == "https://example.com/x"),
            "an empty body makes the URL its own label: {:?}",
            chunks[0]
        );

        let chunks = render("[URL=https://example.com][I]Jaws[/I] swims[/URL]");
        let links = chunks
            .iter()
            .filter(|c| matches!(c, Chunk::Link(..)))
            .count();
        assert_eq!(links, 1, "one anchor, not one per run: {chunks:?}");
        if let Chunk::Link(label, _, _) = &chunks[0] {
            assert_eq!(label, "Jaws swims");
        }

        let chunks =
            render("[URL=https://example.com/full][IMG]https://example.com/thumb[/IMG][/URL]");
        match &chunks[0] {
            Chunk::Image { url, link, .. } => {
                assert_eq!(url.as_str(), "https://example.com/thumb");
                assert_eq!(link.as_deref(), Some("https://example.com/full"));
            }
            other => panic!("expected the image, got {other:?}"),
        }
    }

    /// #672: XFMG gallery embeds (`[GALLERY=media, <id>]<caption>
    /// [/GALLERY]`, 29 live posts) render as the caption linked to the
    /// media item's page, with a placeholder label when there is no
    /// caption — and degrade to literal text without a close tag, like
    /// every other framed tag.
    /// A post on another forum links to that forum: the three tags whose
    /// href is the site itself build it on the origin the screen passes.
    #[test]
    fn render_at_uses_the_given_origin_for_post_thread_and_media_links() {
        let chunks = render_at(
            "[POST=5]p[/POST] [THREAD=7]t[/THREAD] [GALLERY=media, 9]g[/GALLERY]",
            "https://forum.example/",
        );
        let urls: Vec<&str> = chunks
            .iter()
            .filter_map(|c| match c {
                Chunk::Link(_, url, _) => Some(url.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            urls,
            [
                "https://forum.example/posts/5/",
                "https://forum.example/threads/7/",
                "https://forum.example/media/9/"
            ]
        );
        assert!(
            !format!("{chunks:?}").contains("windowsforum"),
            "{chunks:?}"
        );
    }

    #[test]
    fn gallery_embed_links_the_media_item() {
        let captioned = render("[GALLERY=media, 33005]Windows Registry Explained: Hives[/GALLERY]");
        match &captioned[0] {
            Chunk::Link(label, url, _) => {
                assert_eq!(
                    label, "Windows Registry Explained: Hives",
                    "the caption is the label"
                );
                assert_eq!(url, "https://windowsforum.com/media/33005/");
            }
            other => panic!("expected a link, got {other:?}"),
        }

        let bare = render("before [GALLERY=media, 759][/GALLERY] after");
        match &bare[1] {
            Chunk::Link(label, url, _) => {
                assert_eq!(label, "[gallery media]", "no caption: placeholder");
                assert_eq!(url, "https://windowsforum.com/media/759/");
            }
            other => panic!("expected a link, got {other:?}"),
        }
        let text = texts(&bare).concat();
        assert!(text.contains("before") && text.contains("after"));

        // No close tag: literal, like every other framed tag.
        let open = texts(&render("see [GALLERY=media, 1] here")).concat();
        assert!(open.contains("[GALLERY=media, 1]"), "{open:?}");
    }

    /// #610: the news template writes `[HR][/HR]` before every heading; the
    /// close tag fell through to the unopened-closer arm and rendered as a
    /// literal `[/HR]` line under every rule. XF's hr is self-contained —
    /// the close is consumed silently.
    #[test]
    fn hr_close_tag_is_consumed_not_rendered() {
        let chunks = render("[HR][/HR]\nText after");
        let text = texts(&chunks).concat();
        assert!(!text.contains("[/HR]"), "{text:?}");
        // #703: the rule is a chunk of its own now, not dashes in the text —
        // the renderer draws it across the pane.
        assert_eq!(
            chunks
                .iter()
                .filter(|c| matches!(c, Chunk::Rule(_)))
                .count(),
            1,
            "{chunks:#?}"
        );
        assert!(text.contains("Text after"), "{text:?}");
        // Search snippets go through `to_plain`, which must carry neither
        // the tag nor a stub of dashes.
        let plain = to_plain("[HR][/HR]rule");
        assert!(
            !plain.contains("[/HR]") && !plain.contains('\u{2500}'),
            "{plain:?}"
        );
        assert!(plain.contains("rule"), "{plain:?}");
    }

    /// Uncapped nesting must not change what a normally-nested post renders
    /// as, and a real depth-33 post renders like XF's (#622).
    #[test]
    fn uncapped_nesting_leaves_closed_tags_alone() {
        let src = "[QUOTE=\"a\"][B]bold [I]both[/I][/B] plain[/QUOTE]";
        let all = texts(&render(src)).concat();
        assert!(all.contains("a wrote:"), "{all:?}");
        assert!(all.contains("bold"), "{all:?}");
        assert!(all.contains("both"), "{all:?}");
        assert!(all.contains("plain"), "{all:?}");
        // #622: deep nesting renders like XF (which declares $maxDepth but
        // never enforces it) — no depth at which an open tag degrades to
        // literal text, and the closes still match.
        let deep = "[B]".repeat(40) + "x";
        let deep_text = texts(&render(&deep)).concat();
        assert!(!deep_text.contains("[B]"), "{deep_text:?}");
        assert_eq!(deep_text, "x", "{deep_text:?}");
    }

    use super::*;

    fn texts(chunks: &[Chunk]) -> Vec<&str> {
        chunks
            .iter()
            .filter_map(|c| match c {
                Chunk::Text(t, _) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn basic_formatting_flags() {
        let chunks = render("[B]bold[/B] [I]it[/I] [U]u[/U] [S]s[/S]");
        let (_, s0) = match &chunks[0] {
            Chunk::Text(t, s) => (t.as_str(), s),
            _ => panic!(),
        };
        assert!(s0.bold && !s0.italic);
        let it = chunks
            .iter()
            .find(|c| matches!(c, Chunk::Text(t, _) if t.contains("it")))
            .unwrap();
        if let Chunk::Text(_, s) = it {
            assert!(s.italic && !s.bold);
        }
    }

    #[test]
    fn url_with_label_is_link() {
        let chunks = render("[URL=https://example.com]click[/URL]");
        match &chunks[0] {
            Chunk::Link(label, url, _) => {
                assert_eq!(label, "click");
                assert_eq!(url, "https://example.com");
            }
            _ => panic!("expected link"),
        }
    }

    #[test]
    fn url_with_quotes_stripped() {
        let chunks = render(r#"[URL="https://example.com"]click[/URL]"#);
        match &chunks[0] {
            Chunk::Link(label, url, _) => {
                assert_eq!(label, "click");
                assert_eq!(url, "https://example.com");
            }
            _ => panic!("expected link"),
        }
    }

    /// Issue #603: XF's no-value form (`[email]addr[/email]`, 656 live
    /// posts) must build a `mailto:` href, same as `[EMAIL=addr]addr[/EMAIL]`
    /// — not leave an empty href that falls back to the raw address as both
    /// label and target.
    #[test]
    fn email_no_value_form_gets_a_mailto_href() {
        let chunks = render("[email]a@b.com[/email]");
        match &chunks[0] {
            Chunk::Link(label, url, _) => {
                assert_eq!(label, "a@b.com");
                assert_eq!(url, "mailto:a@b.com");
            }
            other => panic!("expected a link chunk, got {other:?}"),
        }
    }

    #[test]
    fn url_without_label_uses_url_as_label() {
        let chunks = render("[URL]https://example.com/x[/URL]");
        match &chunks[0] {
            Chunk::Link(label, url, _) => {
                assert_eq!(label, "https://example.com/x");
                assert_eq!(url, "https://example.com/x");
            }
            _ => panic!("expected link"),
        }
    }

    /// Issue #539: XF stores every pasted bare URL as
    /// `[url unfurl="true"]https://…[/url]` (~1,600 live posts). The space
    /// before `=` makes this the ATTRIBUTE form, not `[url=value]` — the
    /// link's href must fall back to its text, not become the literal
    /// string "true".
    #[test]
    fn url_with_unfurl_attribute_uses_the_link_text_as_href() {
        let chunks = render(r#"[url unfurl="true"]https://www.axios.com/x[/url]"#);
        match &chunks[0] {
            Chunk::Link(label, url, _) => {
                assert_eq!(label, "https://www.axios.com/x");
                assert_eq!(url, "https://www.axios.com/x");
            }
            other => panic!("expected link, got {other:?}"),
        }
        assert_eq!(
            to_plain(r#"see [url unfurl="true"]https://www.axios.com/x[/url] now"#),
            "see https://www.axios.com/x now"
        );
    }

    /// The real value form (`[URL='...']`, no space before `=`) must keep
    /// working exactly as before.
    #[test]
    fn url_with_quoted_value_form_is_unaffected() {
        let chunks = render("[URL='https://example.com']label[/URL]");
        match &chunks[0] {
            Chunk::Link(label, url, _) => {
                assert_eq!(label, "label");
                assert_eq!(url, "https://example.com");
            }
            other => panic!("expected link, got {other:?}"),
        }
    }

    /// Issue #602: XF ends a quoted option value at `"]`, so a `]` inside the
    /// quotes belongs to the value. Live post 954836 stores exactly this URL;
    /// the old first-`]` split kept the opening quote in the href (which made
    /// `o` open a site-relative URL) and pushed the rest into the label.
    #[test]
    fn quoted_value_may_contain_a_closing_bracket() {
        let chunks = render(
            "[url=\"https://nexphone.com/blog/the-tale-of-nexphone-one-phone-every-computer[theverge.com](\"]nexphone.com[/url]",
        );
        match &chunks[0] {
            Chunk::Link(label, url, _) => {
                assert_eq!(label, "nexphone.com");
                assert_eq!(
                    url,
                    "https://nexphone.com/blog/the-tale-of-nexphone-one-phone-every-computer[theverge.com]("
                );
            }
            other => panic!("expected link, got {other:?}"),
        }
        assert!(
            !texts(&chunks).concat().contains('"'),
            "no part of the quoted value may leak into the body"
        );
    }

    /// The same rule for a quote byline: four live usernames contain `]`.
    #[test]
    fn quoted_byline_may_contain_a_closing_bracket() {
        let chunks = render(r#"[QUOTE="[hun]tobias88, post: 1, member: 2"]hi[/QUOTE]"#);
        let all = texts(&chunks).concat();
        assert!(all.contains("[hun]tobias88 wrote:"), "{all:?}");
        assert!(all.contains("hi"), "{all:?}");
        assert!(
            !all.contains("member: 2"),
            "the byline must not leak: {all:?}"
        );
    }

    /// An unterminated quote must still parse the way it always did — the
    /// first `]` ends the tag — rather than swallowing the rest of the post.
    #[test]
    fn an_unterminated_quoted_value_falls_back_to_the_first_bracket() {
        let chunks = render("[URL=\"https://example.com]click[/URL] after");
        let all = texts(&chunks).concat();
        assert!(all.contains("after"), "{all:?}");
    }

    /// `[ATTACH type="full"]` is also the attribute form — must still resolve
    /// the attachment id from the tag's inner content, not from `type`'s
    /// value ("full").
    #[test]
    fn attach_type_attribute_does_not_leak_into_the_attachment_id() {
        let chunks = render(r#"[ATTACH type="full" alt="x"]1[/ATTACH]"#);
        match &chunks[0] {
            Chunk::Attach(id, _) => assert_eq!(id, "1"),
            other => panic!("expected an attachment chunk, got {other:?}"),
        }
    }

    /// Issue #540: `[ICODE]` content used to be parsed for nested tags
    /// instead of being verbatim (XF's `icode` rule is `plain => true`, like
    /// `[CODE]`). A bracket in the body must not open a real tag that leaks
    /// past `[/ICODE]`.
    #[test]
    fn icode_body_is_verbatim_and_does_not_leak_style_past_the_close() {
        let chunks = render("[ICODE]con2fb_map[i][/ICODE] rest");
        let code = chunks
            .iter()
            .find(|c| matches!(c, Chunk::Text(t, _) if t.contains("con2fb_map")))
            .expect("code chunk");
        match code {
            Chunk::Text(t, s) => {
                assert_eq!(
                    t, "con2fb_map[i]",
                    "the literal [i] must survive, not open Italic"
                );
                assert!(s.code);
            }
            other => panic!("expected text, got {other:?}"),
        }
        let after = chunks
            .iter()
            .find(|c| matches!(c, Chunk::Text(t, _) if t.contains("rest")))
            .expect("trailing text");
        if let Chunk::Text(_, s) = after {
            assert!(!s.italic, "italic leaked past [/ICODE]");
        }
    }

    /// A `[url]` opened inside `[ICODE]` must not push a real `Frame::Link`
    /// that swallows every following text run as a numbered self-link.
    #[test]
    fn icode_body_does_not_open_a_dangling_link_frame() {
        let chunks = render("[ICODE][url][/ICODE] see docs");
        let after = chunks
            .iter()
            .find(|c| matches!(c, Chunk::Text(t, _) if t.contains("see docs")));
        assert!(
            matches!(after, Some(Chunk::Text(_, _))),
            "expected a plain Text chunk after ICODE, got {chunks:?}"
        );
    }

    #[test]
    fn bare_urls_autolink() {
        let chunks = render("see https://example.com/a here");
        assert_eq!(
            chunks,
            vec![
                Chunk::Text("see ".into(), Style::default()),
                Chunk::Link(
                    "https://example.com/a".into(),
                    "https://example.com/a".into(),
                    Style::default()
                ),
                Chunk::Text(" here".into(), Style::default()),
            ]
        );
    }

    /// #115: a bare URL keeps the parentheses it balances (Wikipedia's
    /// disambiguation links), but still stops at prose's own closing one.
    #[test]
    fn bare_urls_keep_balanced_parentheses() {
        let links = |src: &str| -> Vec<String> {
            render(src)
                .into_iter()
                .filter_map(|c| match c {
                    Chunk::Link(_, u, _) => Some(u),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            links("see https://en.wikipedia.org/wiki/X_(disambiguation) end"),
            ["https://en.wikipedia.org/wiki/X_(disambiguation)"]
        );
        let chunks = render("see https://en.wikipedia.org/wiki/X_(disambiguation) end");
        assert_eq!(
            texts(&chunks).concat(),
            "see  end",
            "no stray paren: {chunks:?}"
        );
        assert_eq!(
            links("(see https://example.com/a) and"),
            ["https://example.com/a"]
        );
        assert_eq!(
            texts(&render("(see https://example.com/a) and")).concat(),
            "(see ) and"
        );
        assert_eq!(
            links("https://x.example/a_(b)_(c))"),
            ["https://x.example/a_(b)_(c)"]
        );
    }

    /// #116: XF draws ONE anchor around a [URL] body, so text after an image
    /// inside it is still linked; an image-only anchor still gets no phantom
    /// href-as-label link (#663).
    #[test]
    fn text_after_an_image_inside_a_url_keeps_the_link() {
        let chunks = render(
            "[URL=https://full.example/]text [IMG]https://t.example/a.png[/IMG] more[/URL] after",
        );
        let linked: Vec<(&str, &str)> = chunks
            .iter()
            .filter_map(|c| match c {
                Chunk::Link(l, u, _) => Some((l.as_str(), u.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            linked,
            [
                ("text ", "https://full.example/"),
                (" more", "https://full.example/")
            ],
            "{chunks:?}"
        );
        assert!(chunks.iter().any(
            |c| matches!(c, Chunk::Image { link: Some(l), .. } if l == "https://full.example/")
        ));
        assert_eq!(texts(&chunks).concat(), " after");

        for src in [
            "[URL=https://full.example/][IMG]https://t.example/a.png[/IMG][/URL]",
            "[URL=https://full.example/] [IMG]https://t.example/a.png[/IMG] [/URL]",
        ] {
            let chunks = render(src);
            assert!(
                !chunks.iter().any(|c| matches!(c, Chunk::Link(..))),
                "{src}: phantom link in {chunks:?}"
            );
            assert!(
                chunks
                    .iter()
                    .any(|c| matches!(c, Chunk::Image { link: Some(_), .. })),
                "{chunks:?}"
            );
        }
    }

    /// #114: `[CODE=rich]` / `[ICODE=rich]` bodies are BBCode (XF's
    /// `parseValidateCode`), drawn as code with their formatting; every
    /// other CODE option stays verbatim.
    #[test]
    fn rich_code_renders_its_bbcode() {
        let chunks = render("[CODE=rich]\n[B]bold[/B] plain[/CODE]after");
        let all = texts(&chunks).concat();
        assert!(
            !all.contains("[B]") && !all.contains("[rich code]"),
            "{all:?}"
        );
        assert!(all.starts_with("[Rich (BB code)]\n"), "{all:?}");
        let bold = chunks
            .iter()
            .find_map(|c| match c {
                Chunk::Text(t, s) if t == "bold" => Some(s.clone()),
                _ => None,
            })
            .expect("bold run");
        assert!(bold.bold && bold.code, "{bold:?}");
        let plain = chunks
            .iter()
            .find_map(|c| match c {
                Chunk::Text(t, s) if t.contains("plain") => Some(s.clone()),
                _ => None,
            })
            .unwrap();
        assert!(plain.code && !plain.bold);
        let after = chunks
            .iter()
            .find_map(|c| match c {
                Chunk::Text(t, s) if t.contains("after") => Some((t.clone(), s.clone())),
                _ => None,
            })
            .unwrap();
        assert!(!after.1.code, "the block closes: {chunks:?}");
        assert!(all.contains("plain\nafter"), "{all:?}");

        let chunks = render("x [ICODE=\"rich\"][I]it[/I][/ICODE] y");
        let it = chunks
            .iter()
            .find_map(|c| match c {
                Chunk::Text(t, s) if t == "it" => Some(s.clone()),
                _ => None,
            })
            .expect("italic run");
        assert!(it.italic && it.code, "{chunks:?}");
        assert_eq!(texts(&chunks).concat(), "x it y");

        let verbatim = texts(&render("[CODE=powershell][B]x[/B][/CODE]")).concat();
        assert!(verbatim.contains("[B]x[/B]"), "{verbatim:?}");
    }

    #[test]
    fn code_block_is_verbatim_and_does_not_corrupt_subsequent_text() {
        let chunks = render("[CODE]not [B]bold[/B] and [I]not it[/I][/CODE] after code");
        let code = &chunks[0];
        if let Chunk::Text(t, s) = code {
            assert!(s.code);
            assert!(t.contains("[B]bold[/B]"));
            assert!(!t.contains("after code"));
        } else {
            panic!("expected verbatim text");
        }

        // CRITICAL BUG VERIFICATION: Text after [/CODE] must NOT have s.code = true!
        let after = chunks
            .iter()
            .find(|c| matches!(c, Chunk::Text(t, _) if t.contains("after code")))
            .expect("should find after-code chunk");
        if let Chunk::Text(_, s) = after {
            assert!(!s.code, "text after [/CODE] must not inherit code style!");
        }
    }

    #[test]
    fn code_block_with_language_tag() {
        let chunks = render("[CODE=rust]let x = 42;[/CODE]");
        let all = texts(&chunks).concat();
        assert!(all.contains("[rust code]"));
        assert!(all.contains("let x = 42;"));
    }

    #[test]
    fn inline_code_tag() {
        let chunks = render("call [ICODE]println![/ICODE] here");
        let icode = chunks
            .iter()
            .find(|c| matches!(c, Chunk::Text(t, _) if t == "println!"))
            .unwrap();
        if let Chunk::Text(_, s) = icode {
            assert!(s.code);
        } else {
            panic!("expected code chunk");
        }
        let after = chunks
            .iter()
            .find(|c| matches!(c, Chunk::Text(t, _) if t.contains("here")))
            .unwrap();
        if let Chunk::Text(_, s) = after {
            assert!(!s.code);
        }
    }

    #[test]
    fn plain_tag_escapes_bbcode() {
        let chunks = render("[PLAIN][B]not bold[/B] and [URL]none[/URL][/PLAIN] outside");
        let all = texts(&chunks).concat();
        assert!(all.contains("[B]not bold[/B]"));
        assert!(!chunks.iter().any(|c| match c {
            Chunk::Text(_, s) => s.bold,
            _ => false,
        }));
    }

    #[test]
    fn php_block_without_close_takes_rest() {
        let chunks = render("[PHP]$x = 1;[/PHP]");
        if let Chunk::Text(t, s) = &chunks[0] {
            assert!(s.code && t.contains("$x = 1;"));
        } else {
            panic!("expected verbatim");
        }
    }

    #[test]
    fn quote_nesting_raises_depth() {
        let chunks = render("[QUOTE=alice]outer [QUOTE=bob]inner[/QUOTE] back[/QUOTE]");
        let depths: Vec<u8> = chunks
            .iter()
            .filter_map(|c| match c {
                Chunk::Text(_, s) => Some(s.quote_depth),
                _ => None,
            })
            .collect();
        assert!(depths.contains(&1));
        assert!(depths.contains(&2));
        assert!(depths.contains(&1)); // after inner close
    }

    #[test]
    fn quote_byline_renders_and_unquotes() {
        let chunks = render(r#"[QUOTE="Alice, post: 12345, member: 678"]hi there[/QUOTE]"#);
        let all = texts(&chunks).concat();
        assert!(all.contains("Alice wrote:"));
        assert!(!all.contains('"'));
        assert!(all.contains("hi there"));
    }

    #[test]
    fn list_items_get_bullets() {
        let chunks = render("[LIST]\n[*]one\n[*]two\n[/LIST]");
        let all = texts(&chunks).concat();
        assert!(all.contains("• one"));
        assert!(all.contains("• two"));
    }

    #[test]
    fn ordered_list_numbered_and_alpha() {
        let numbered = render("[LIST=1]\n[*]first\n[*]second\n[/LIST]");
        let all_num = texts(&numbered).concat();
        assert!(all_num.contains("1. first"));
        assert!(all_num.contains("2. second"));

        let alpha = render("[LIST=a]\n[*]alpha\n[*]beta\n[/LIST]");
        let all_alpha = texts(&alpha).concat();
        assert!(all_alpha.contains("a. alpha"));
        assert!(all_alpha.contains("b. beta"));
    }

    #[test]
    fn star_outside_list_still_bullets() {
        let chunks = render("[*] lone");
        assert!(texts(&chunks).concat().contains("• "));
    }

    #[test]
    fn unknown_tags_pass_through_as_text() {
        let src = "[FOOBAR=1]hi[/FOOBAR]";
        let chunks = render(src);
        assert_eq!(texts(&chunks).concat(), src);
    }

    #[test]
    fn unbalanced_tags_keep_content() {
        let chunks = render("[B]bold to the end");
        let all_bold = chunks
            .iter()
            .all(|c| matches!(c, Chunk::Text(_, s) if s.bold));
        assert!(all_bold);
    }

    #[test]
    fn stray_bracket_is_literal() {
        let chunks = render("a [ b [B]c[/B]");
        let all = texts(&chunks).concat();
        assert!(all.starts_with("a [ b "));
    }

    #[test]
    fn img_becomes_an_image_chunk() {
        let chunks = render("[IMG]https://example.com/pic.png[/IMG]");
        match &chunks[0] {
            Chunk::Image { url, .. } => assert_eq!(url, "https://example.com/pic.png"),
            other => panic!("expected an image chunk, got {other:?}"),
        }
        assert_eq!(
            to_plain("[IMG]https://example.com/pic.png[/IMG]"),
            "[image] (https://example.com/pic.png)"
        );
    }

    #[test]
    fn attach_and_user_markers_with_attributes() {
        let chunks = render(r#"[ATTACH type="full"]1234[/ATTACH] by [USER=9]bob[/USER]"#);
        match &chunks[0] {
            Chunk::Attach(id, _) => assert_eq!(id, "1234"),
            other => panic!("expected an attachment chunk, got {other:?}"),
        }
        assert!(texts(&chunks).concat().contains("@bob"));
        assert!(to_plain(r#"[ATTACH type="full"]1234[/ATTACH]"#).contains("[attachment 1234]"));
    }

    #[test]
    fn user_tag_xf_at_form_is_not_doubled() {
        // XF's MentionFormatter (userMentionKeepAt=1) stores the '@' inside the
        // tag body: [USER=142771]@Pittzey[/USER]. The client must not prefix a
        // second '@' on top of it.
        let chunks = render("[USER=142771]@Pittzey[/USER]");
        assert_eq!(texts(&chunks).concat(), "@Pittzey");
    }

    // ---------- image reference extraction ----------

    #[test]
    fn image_refs_collects_img_and_attach_in_source_order() {
        let refs = image_refs(
            "intro\n[IMG]https://a.example/1.png[/IMG]\n[ATTACH]12[/ATTACH]\n             [ATTACH=full]34[/ATTACH] [ATTACH type=\"full\"]56[/ATTACH]\n             [img]HTTP://B.example/2.PNG[/img]",
        );
        assert_eq!(
            refs,
            vec![
                ImageRef::Url("https://a.example/1.png".into()),
                ImageRef::Attachment(12),
                ImageRef::Attachment(34),
                ImageRef::Attachment(56),
                ImageRef::Url("HTTP://B.example/2.PNG".into()),
            ]
        );
    }

    #[test]
    fn image_refs_survive_nesting_and_reject_everything_unfetchable() {
        // Nested inside other tags: still an image, still in order.
        assert_eq!(
            image_refs("[QUOTE=\"bob\"][B][IMG]https://a.example/in-quote.png[/IMG][/B][/QUOTE]"),
            vec![ImageRef::Url("https://a.example/in-quote.png".into())]
        );
        // Duplicates are separate references; de-duplication is the caller's.
        assert_eq!(
            image_refs("[IMG]https://a/x.png[/IMG][IMG]https://a/x.png[/IMG]").len(),
            2
        );

        // Non-http schemes never become a fetchable reference.
        for src in [
            "[IMG]data:image/png;base64,AAAA[/IMG]",
            "[IMG]javascript:alert(1)[/IMG]",
            "[IMG]file:///etc/passwd[/IMG]",
            "[IMG]/relative/path.png[/IMG]",
            "[IMG][/IMG]",
        ] {
            assert!(image_refs(src).is_empty(), "{src} produced a reference");
        }
        // …but the content is still shown, never silently dropped.
        assert!(to_plain("[IMG]data:image/png;base64,AAAA[/IMG]").contains("data:image/png"));

        // A missing close tag stays literal text.
        assert!(image_refs("[IMG]https://a.example/1.png").is_empty());
        assert!(to_plain("[IMG]https://a.example/1.png").contains("[IMG]"));

        // An unclosed IMG after a closed one: the closed one still resolves,
        // the unclosed one stays literal.
        assert_eq!(
            image_refs("[IMG]https://a/1.png[/IMG] then [IMG]https://a/2.png"),
            vec![ImageRef::Url("https://a/1.png".into())]
        );

        // Source, not pictures.
        assert!(image_refs("[CODE][IMG]https://a.example/1.png[/IMG][/CODE]").is_empty());
        assert!(image_refs("[PLAIN][IMG]https://a.example/1.png[/IMG][/PLAIN]").is_empty());

        // A non-numeric attachment id is not an id.
        assert!(image_refs("[ATTACH]screenshot[/ATTACH]").is_empty());
    }

    #[test]
    fn media_youtube_resolves() {
        let chunks = render("[MEDIA=youtube]dQw4w9WgXcQ[/MEDIA]");
        match &chunks[0] {
            Chunk::Link(label, url, _) => {
                assert_eq!(label, "[video: YouTube]");
                assert_eq!(url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
            }
            _ => panic!("expected youtube link"),
        }
    }

    #[test]
    fn table_and_heading_rendering() {
        let chunks = render(
            "[HEADING=2]Section[/HEADING][TABLE][TR][TH]Header[/TH][/TR][TR][TD]Data[/TD][/TR][/TABLE]",
        );
        let all = texts(&chunks).concat();
        assert!(all.contains("Section"));
        assert!(all.contains("Header |"));
        assert!(all.contains("Data |"));
    }

    #[test]
    fn html_entity_decoding() {
        let chunks = render("Tom &amp; Jerry said &quot;hello&#039;s &lt;world&gt;&quot;");
        let all = texts(&chunks).concat();
        assert_eq!(all, "Tom & Jerry said \"hello's <world>\"");
    }

    #[test]
    fn spoiler_flagged() {
        let chunks = render("[ISPOILER]secret[/ISPOILER]");
        if let Chunk::Text(_, s) = &chunks[0] {
            assert!(s.spoiler);
        } else {
            panic!("expected spoiler text");
        }
    }

    #[test]
    fn crlf_is_tolerated() {
        let all = texts(&render("[B]a[/B]\r\n[B]b[/B]")).concat();
        assert!(all.contains("a") && all.contains("b"));
    }

    #[test]
    fn plain_preview_is_single_spaced_line() {
        let p = to_plain("line1\n\nline2   with    spaces [B]bold[/B]");
        assert_eq!(p, "line1 line2 with spaces bold");
    }

    #[test]
    fn empty_input_yields_one_empty_chunk() {
        assert_eq!(
            render(""),
            vec![Chunk::Text(String::new(), Style::default())]
        );
    }

    /// Issue #533: a multi-byte Unicode space inside an unrecognized `[...]`
    /// used to panic in `parse_tag`'s no-`=` branch (`&inner[space_pos + 1..]`
    /// assumed a one-byte space and sliced mid-codepoint). NBSP (U+00A0) is
    /// common in text pasted from the web/Word. The tag is unrecognized, so
    /// the whole bracket is passed through literally.
    #[test]
    fn multibyte_whitespace_in_a_tag_does_not_panic() {
        let nbsp = texts(&render("[Note\u{a0}here] x")).concat();
        assert!(nbsp.contains("[Note\u{a0}here]"), "got: {nbsp:?}");

        let ideographic = texts(&render("[x\u{3000}y] x")).concat();
        assert!(ideographic.contains("[x\u{3000}y]"), "got: {ideographic:?}");

        let thin = texts(&render("[a\u{2009}b] x")).concat();
        assert!(thin.contains("[a\u{2009}b]"), "got: {thin:?}");
    }

    /// Sweep every `char::is_whitespace` code point (not just the three
    /// spot-checked above) through the same no-`=` branch and assert `render`
    /// never panics, regardless of the space's UTF-8 width.
    #[test]
    fn every_whitespace_code_point_is_char_boundary_safe() {
        for cp in 0u32..0x11_0000 {
            let Some(c) = char::from_u32(cp) else {
                continue;
            };
            if !c.is_whitespace() {
                continue;
            }
            let src = format!("[a{c}b] x");
            let _ = render(&src); // must not panic
        }
    }
    // ---------- colour, size, alignment (#702) ----------

    fn style_of(src: &str, needle: &str) -> Style {
        for c in render(src) {
            if let Chunk::Text(t, st) = &c
                && t.contains(needle)
            {
                return st.clone();
            }
        }
        panic!("{needle:?} not found in {src:?}");
    }

    /// Real post bodies from this site, styled tags and all: the parser
    /// must terminate, keep every character of visible text, and produce
    /// the styles the tags asked for. CLAUDE.md's rule — parser changes get
    /// verified against real posts, because that is where the BBCode bugs
    /// have always been.
    #[test]
    fn real_posts_parse_completely_and_carry_their_styles() {
        // Captured from `xf_post` (the newest 40 posts using a styling tag).
        let corpus = include_str!("testdata/styled_posts.txt");
        let mut styled = 0usize;
        let mut posts = 0usize;
        for body in corpus.split("===WFTUI-POST-BOUNDARY===") {
            if body.trim().is_empty() {
                continue;
            }
            posts += 1;
            let chunks = render(body);
            for c in &chunks {
                if let Chunk::Text(_, st) = c
                    && (st.color.is_some()
                        || st.size.is_some()
                        || st.heading.is_some()
                        || st.align != Align::Left
                        || st.highlight
                        || st.mono)
                {
                    styled += 1;
                }
            }
            assert!(!chunks.is_empty(), "a real post rendered to nothing");
            // No tag this parser claims to handle may survive into the text
            // a reader sees — a leaked `[HEADING=1]` is the visible symptom
            // of a tag the parser stopped recognising.
            let plain = to_plain(body);
            for tag in [
                "[HEADING", "[heading", "[COLOR", "[color", "[SIZE", "[size", "[CENTER", "[center",
                "[B]", "[/B]", "[FONT", "[font",
            ] {
                assert!(
                    !plain.contains(tag),
                    "{tag} leaked into the rendered text of a real post"
                );
            }
        }
        assert!(
            posts >= 10,
            "the corpus should hold real posts, got {posts}"
        );
        assert!(
            styled >= posts,
            "these posts all carry styling tags: {styled} styled runs across {posts} posts"
        );
    }

    /// #710: the video URLs this client can hand to a player are the ones
    /// its own `[MEDIA]` handling produces, plus the shapes people paste by
    /// hand. Anything else is a link, not a video.
    #[test]
    fn video_urls_are_recognised_including_the_ones_we_build() {
        // Exactly what `resolve_media` emits for the 25,839 posts on this
        // site that carry `[MEDIA=youtube]`.
        let (_, url) = resolve_media("youtube", "dQw4w9WgXcQ");
        assert_eq!(video_site(&url), Some("YouTube"), "{url}");
        let (_, url) = resolve_media("vimeo", "12345");
        assert_eq!(video_site(&url), Some("Vimeo"), "{url}");

        for (url, want) in [
            ("https://youtu.be/dQw4w9WgXcQ", Some("YouTube")),
            ("https://www.youtube.com/watch?v=x", Some("YouTube")),
            ("http://m.youtube.com/watch?v=x", Some("YouTube")),
            ("https://www.youtube.com/shorts/x", Some("YouTube")),
            ("https://vimeo.com/12345", Some("Vimeo")),
            ("https://dai.ly/x", Some("Dailymotion")),
            // Not videos: a channel page, a lookalike host, an ordinary link.
            ("https://www.youtube.com/@someone", None),
            ("https://notyoutube.com/watch?v=x", None),
            ("https://windowsforum.com/threads/x.1/", None),
        ] {
            assert_eq!(video_site(url), want, "{url}");
        }
    }

    /// #707: the quote block this client writes has to survive
    /// WindowsForum's ContentIntegrity analyzer, which re-derives a quote's
    /// fingerprint on save and compares it against the source post.
    ///
    /// Verified against the analyzer itself, not against a reading of it: a
    /// block built by `quote_block` for a real post came back
    /// `valid=true, violations: 0`, while a wrong `member:` gave
    /// `quote_author_altered`, an edited body gave `quote_content_altered`,
    /// and leaving the source's own nested quote in gave
    /// `nested_quote_in_attributed_quote`. That last one is why the strip is
    /// not optional.
    #[test]
    fn a_quote_block_matches_the_integrity_contract() {
        let src = "Outer words.\n[QUOTE=\"Someone, post: 1, member: 2\"]\ninner\n[/QUOTE]\nAfter.";
        let q = quote_block("HItest", 1008443, 143605, src);

        // The attribution the analyzer parses: digits, each key once, and the
        // source segment before them.
        assert!(
            q.starts_with("[QUOTE=\"HItest, post: 1008443, member: 143605\"]"),
            "{q}"
        );
        assert!(q.trim_end().ends_with("[/QUOTE]"), "{q}");

        // The body carries the source's own words and NOT its nested quote —
        // a nested quote inside an attributed quote is a violation on its
        // own, whatever the text says.
        assert!(q.contains("Outer words."), "{q}");
        assert!(q.contains("After."), "{q}");
        assert!(
            !q.contains("inner"),
            "the nested quote must be stripped: {q}"
        );
        assert_eq!(
            q.matches("[QUOTE").count(),
            1,
            "exactly one quote block: {q}"
        );

        // A username containing a comma would read as an attribute
        // separator and make the attributes malformed.
        let q = quote_block("Smith, John", 5, 6, "hi");
        assert!(
            q.starts_with("[QUOTE=\"Smith  John, post: 5, member: 6\"]"),
            "{q}"
        );
    }

    /// Stripping is by tag, nesting and all, and leaves everything else
    /// exactly as it was — the integrity check compares the quote's text
    /// against the source's, so a stray transformation here reads as
    /// tampering there.
    #[test]
    fn stripping_quotes_leaves_the_rest_untouched() {
        assert_eq!(strip_quote_blocks("a [QUOTE]x[/QUOTE] b"), "a  b");

        // Audit r6 #821: the cap-fallback path is unit-consistent — see
        // tag_at_cap_fallback_ends_at_the_real_bracket below.
        assert_eq!(
            strip_quote_blocks("a [QUOTE=\"n, post: 1\"]x [QUOTE]deep[/QUOTE] y[/QUOTE] b"),
            "a  b",
            "nested blocks go with their parent"
        );
        assert_eq!(
            strip_quote_blocks("[quote]x[/quote]keep"),
            "keep",
            "case-insensitive"
        );
        // Everything that is not a quote survives byte for byte, including
        // the bracket-heavy things this forum's posts are full of.
        let kept =
            "[B]bold[/B] [ICODE]C:\\Program Files (x86)[/ICODE] con2fb_map[i] \u{6f22}\u{5b57}";
        assert_eq!(strip_quote_blocks(kept), kept);
        // An unclosed quote swallows the rest, as the parser does.
        assert_eq!(strip_quote_blocks("before [QUOTE]after"), "before");
    }

    /// Captured against XF's stock Parser/RuleSet + StripQuotes processor:
    /// a quote in a code sample is text, not a nested quote. Losing it also
    /// makes ContentIntegrity report our automatically generated quote as
    /// altered content.
    #[test]
    fn stripping_quotes_preserves_verbatim_samples_and_their_quote_closers() {
        for tag in ["CODE", "CODE=php", "ICODE", "PLAIN", "PHP", "HTML"] {
            let name = tag.split('=').next().unwrap();
            for literal in [
                "[QUOTE]literal[/QUOTE]",
                "unmatched [/QUOTE] then [QUOTE]open",
            ] {
                let sample = format!("[{tag}]before {literal} after[/{name}]");
                assert_eq!(strip_quote_blocks(&sample), sample, "{tag}");
                let nested = format!("keep[QUOTE]remove {sample} all[/QUOTE]tail");
                assert_eq!(strip_quote_blocks(&nested), "keeptail", "{tag}");
            }
        }
        assert_eq!(
            strip_quote_blocks("[CODE=rich][QUOTE]remove[/QUOTE]keep[/CODE]"),
            "[CODE=rich]keep[/CODE]"
        );
        assert_eq!(
            strip_quote_blocks("[ICODE=\"RiCh\"][QUOTE]remove[/QUOTE]keep[/ICODE]"),
            "[ICODE=\"RiCh\"]keep[/ICODE]"
        );
        let unclosed = "[CODE]before [QUOTE]literal[/QUOTE] after";
        assert_eq!(strip_quote_blocks(unclosed), unclosed);
        // An invalid option on a no-option plain tag does not make a real
        // quote opaque to XF's parser.
        assert_eq!(
            strip_quote_blocks("[PLAIN=x][QUOTE]remove[/QUOTE]keep[/PLAIN]"),
            "[PLAIN=x]keep[/PLAIN]"
        );
        let src = "[CODE]before [QUOTE]literal[/QUOTE] after[/CODE]";
        assert_eq!(
            quote_block("Alice", 7, 2, src),
            format!("[QUOTE=\"Alice, post: 7, member: 2\"]\n{src}\n[/QUOTE]\n\n")
        );
    }

    /// The strip pass must agree with the parser about where a quoted value
    /// ends (#602/#615): a byline like `[hun]tobias88` holds `[` and `]`
    /// inside `NAME="…"`, and the old first-`]`-and-no-`[` rule left the
    /// whole nested quote in the body — a nested attributed quote is the
    /// one thing the integrity analyzer fires on (#43).
    #[test]
    fn stripping_removes_a_quote_whose_byline_holds_brackets() {
        let src = "[QUOTE=\"[hun]tobias88, post: 1, member: 2\"]hi[/QUOTE] tail";
        assert_eq!(strip_quote_blocks(src), "tail");
        // End to end: quoting such a post must not nest an attributed
        // quote — the block carries exactly one `post:` key, our own.
        let q = quote_block("me", 9, 8, src);
        assert_eq!(q.matches("post:").count(), 1, "{q}");
        assert_eq!(q.matches("member:").count(), 1, "{q}");
        assert!(q.ends_with("tail\n[/QUOTE]\n\n"), "{q}");
    }

    /// A stray closer with no open block is literal text, as XF's parser
    /// treats it — dropping it would delete characters the integrity
    /// check's substring rule needs (#43).
    #[test]
    fn a_stray_quote_closer_is_literal_text() {
        let src = "a [/QUOTE] b";
        assert_eq!(strip_quote_blocks(src), src);
    }

    /// The unquoted value form is still a quote: `[QUOTE=Trouble; 235284]`
    /// is the classic XF byline, and the #43 rewrite of `tag_at` had
    /// dropped it — quoting a post that quotes this form left it nested
    /// (#64).
    #[test]
    fn stripping_removes_the_unquoted_byline_form() {
        assert_eq!(
            strip_quote_blocks("a [QUOTE=Trouble; 235284]x[/QUOTE] b"),
            "a  b"
        );
        // And the produced block carries exactly our own attribution.
        let q = quote_block("me", 9, 8, "[QUOTE=Trouble; 235284]hi[/QUOTE] tail");
        assert_eq!(q.matches("post:").count(), 1, "{q}");
        assert_eq!(q.matches("member:").count(), 1, "{q}");
        assert!(q.ends_with("tail\n[/QUOTE]\n\n"), "{q}");
    }

    /// #703: `[HR]` is a rule of its own, not a run of dashes glued into the
    /// text. XF renders `<hr />`, and 52,557 posts here use it — including
    /// the `[HR][/HR]` spelling the news template writes (#610).
    #[test]
    fn a_rule_is_its_own_chunk() {
        let chunks = render("above[HR]below");
        let rules = chunks
            .iter()
            .filter(|c| matches!(c, Chunk::Rule(_)))
            .count();
        assert_eq!(rules, 1, "{chunks:#?}");
        // It separates the two runs rather than joining them.
        let rule_at = chunks
            .iter()
            .position(|c| matches!(c, Chunk::Rule(_)))
            .unwrap();
        let text_before: String = chunks[..rule_at]
            .iter()
            .filter_map(|c| match c {
                Chunk::Text(t, _) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let text_after: String = chunks[rule_at..]
            .iter()
            .filter_map(|c| match c {
                Chunk::Text(t, _) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert!(text_before.contains("above") && !text_before.contains("below"));
        assert!(text_after.contains("below"));

        // The closing half of `[HR][/HR]` still emits nothing extra (#610).
        assert_eq!(
            render("[HR][/HR]")
                .iter()
                .filter(|c| matches!(c, Chunk::Rule(_)))
                .count(),
            1
        );
        assert!(
            !to_plain("a[HR]b").contains('\u{2500}'),
            "no dashes in a preview"
        );
    }

    /// Every colour spelling XF's editor and its users actually produce.
    #[test]
    fn colors_parse_the_way_css_does() {
        for (src, want) in [
            ("#ff0000", Some(Rgb { r: 255, g: 0, b: 0 })),
            ("#F00", Some(Rgb { r: 255, g: 0, b: 0 })),
            ("red", Some(Rgb { r: 255, g: 0, b: 0 })),
            ("  Red ", Some(Rgb { r: 255, g: 0, b: 0 })),
            ("\"#00ff00\"", Some(Rgb { r: 0, g: 255, b: 0 })),
            (
                "rgb(18, 52, 86)",
                Some(Rgb {
                    r: 18,
                    g: 52,
                    b: 86,
                }),
            ),
            (
                "rgba(18,52,86,0.5)",
                Some(Rgb {
                    r: 18,
                    g: 52,
                    b: 86,
                }),
            ),
            ("rgb(100%, 0%, 0%)", Some(Rgb { r: 255, g: 0, b: 0 })),
            (
                "rebeccapurple",
                Some(Rgb {
                    r: 102,
                    g: 51,
                    b: 153,
                }),
            ),
            // CSS lime is #0f0; limegreen is the darker 50,205,50 — they
            // are different colours and were conflated (#44).
            ("lime", Some(Rgb { r: 0, g: 255, b: 0 })),
            (
                "limegreen",
                Some(Rgb {
                    r: 50,
                    g: 205,
                    b: 50,
                }),
            ),
            ("nonsense", None),
            ("#12345", None),
            ("#éa", None),
            ("#€€", None),
            ("transparent", None),
        ] {
            assert_eq!(parse_color(src), want, "{src:?}");
        }
    }

    /// Colour reaches the text, nests innermost-first, and a value CSS would
    /// reject leaves the enclosing colour in force rather than clearing it.
    #[test]
    fn color_tags_style_their_text_and_nest() {
        assert_eq!(
            style_of("[COLOR=red]hot[/COLOR]", "hot").color,
            Some(Rgb { r: 255, g: 0, b: 0 })
        );
        assert_eq!(
            style_of("[COLOR=red]a[COLOR=#0000ff]b[/COLOR]c[/COLOR]", "b").color,
            Some(Rgb { r: 0, g: 0, b: 255 }),
            "innermost wins"
        );
        assert_eq!(
            style_of("[COLOR=red]a[COLOR=#0000ff]b[/COLOR]c[/COLOR]", "c").color,
            Some(Rgb { r: 255, g: 0, b: 0 }),
            "and the outer one comes back"
        );
        assert_eq!(
            style_of("[COLOR=red]a[COLOR=bogus]b[/COLOR]c[/COLOR]", "b").color,
            Some(Rgb { r: 255, g: 0, b: 0 }),
            "an unreadable value inherits, as CSS does"
        );
        assert_eq!(style_of("[COLOR=red]a[/COLOR]b", "b").color, None);
        // Colour rides alongside the other marks rather than replacing them.
        let st = style_of("[B][COLOR=#008000]bold green[/COLOR][/B]", "bold green");
        assert!(st.bold && st.color == Some(Rgb { r: 0, g: 128, b: 0 }));
    }

    /// Sizes on XF's 1-7 scale, and the CSS lengths it also accepts.
    #[test]
    fn sizes_parse_on_xfs_scale() {
        assert_eq!(style_of("[SIZE=6]big[/SIZE]", "big").size, Some(6));
        assert_eq!(style_of("[SIZE=2]small[/SIZE]", "small").size, Some(2));
        assert_eq!(style_of("[SIZE=\"5\"]q[/SIZE]", "q").size, Some(5));
        assert_eq!(style_of("[SIZE=26px]px[/SIZE]", "px").size, Some(7));
        assert_eq!(style_of("[SIZE=nope]bad[/SIZE]", "bad").size, None);
    }

    /// Headings carry their level and bold; `[HIGHLIGHT]` is its own mark,
    /// not a synonym for bold.
    /// Every size spelling that appears in this site's own posts — checked
    /// against the live table, which is where the two surprises came from:
    /// `[SIZE=+2]` (relative, and Rust reads "+2" as 2) and `[SIZE=200]`
    /// (a pixel size past the 1-7 scale).
    /// Every size spelling this site's own posts carry, checked against
    /// `XF\BbCode\Renderer\Html::getTextSize` rather than against
    /// intuition — the two that matter both go the opposite way to the
    /// obvious reading:
    ///
    /// - `[SIZE=+2]` is NOT "two steps larger": XF's integer test rejects
    ///   the `+`, the px regex rejects it too, and the tag renders with no
    ///   size at all. (Rust's own `parse` accepts "+2" as 2, so the naive
    ///   version drew this near-smallest.)
    /// - `[SIZE=200]` is not out of range, it is XF's `default` arm — the
    ///   LARGEST size.
    #[test]
    fn sizes_cover_the_spellings_real_posts_use() {
        assert_eq!(parse_size("+2"), None, "XF renders no size change for +n");
        assert_eq!(parse_size("+0"), None);
        assert_eq!(parse_size("-1"), None, "an integer <= 0 is no size");
        assert_eq!(parse_size("0"), None);
        assert_eq!(
            parse_size("200"),
            Some(7),
            "past the scale is the top of it"
        );
        assert_eq!(parse_size("9"), Some(7));
        assert_eq!(parse_size("\"3\""), Some(3));
        assert_eq!(parse_size("4"), Some(4));
        // Only a bare `Npx` is a length; XF clamps it to 8-36.
        assert_eq!(parse_size("9px"), Some(1));
        assert_eq!(parse_size("100px"), Some(7), "clamped to 36px");
        assert_eq!(parse_size("1.5em"), None);
        assert_eq!(parse_size("120%"), None);
    }

    /// #118, against what XF's own renderer drew for each value on this
    /// server (`$app->bbCode()->render("[SIZE=v]x[/SIZE]", 'html', …)`):
    /// `999…px` → 36px, the top rung; a pure integer past i64 → no size
    /// (intval saturates, so the round-trip fails); `07` → 26px (PHP's
    /// loose `==` reads two numeric strings as numbers).
    #[test]
    fn huge_and_zero_padded_sizes_follow_the_live_renderer() {
        assert_eq!(
            parse_size("999999999999999999999999px"),
            Some(7),
            "XF: 36px"
        );
        assert_eq!(parse_size("99999999999px"), Some(7));
        assert_eq!(parse_size("40px"), Some(7));
        assert_eq!(parse_size("999999999999999999999999"), None, "XF: no size");
        assert_eq!(
            parse_size("9223372036854775807"),
            Some(7),
            "i64::MAX still round-trips"
        );
        assert_eq!(parse_size("9223372036854775808"), None);
        assert_eq!(parse_size("07"), Some(7), "XF: 26px");
        assert_eq!(parse_size("02"), Some(2));
        assert_eq!(parse_size("00"), None);
        assert_eq!(
            style_of("[SIZE=999999999999999999999999px]big[/SIZE]", "big").size,
            Some(7)
        );
    }

    #[test]
    fn headings_and_highlight_carry_their_own_meaning() {
        let h = style_of("[HEADING=2]Title[/HEADING]", "Title");
        assert_eq!(h.heading, Some(2));
        assert!(h.bold);
        let h1 = style_of("[H1]Big[/H1]", "Big");
        assert_eq!(h1.heading, Some(1));

        // The most-used tag on this site (100k+ posts), so its edges matter:
        // XF maps 1/2/3 to h2/h3/h4 and EVERYTHING else to a plain div, which
        // carries no heading weight at all.
        assert_eq!(style_of("[HEADING=3]C[/HEADING]", "C").heading, Some(3));
        for src in [
            "[HEADING]none[/HEADING]",
            "[HEADING=0]zero[/HEADING]",
            "[HEADING=9]nine[/HEADING]",
            "[HEADING=big]word[/HEADING]",
        ] {
            let st = style_of(
                src,
                src.split(']').nth(1).unwrap().split('[').next().unwrap(),
            );
            assert_eq!(st.heading, None, "{src}");
            assert!(!st.bold, "a div is not bold either: {src}");
        }
        // Lowercase spelling is what most of this site's posts actually use.
        assert_eq!(
            style_of("[heading=2]lower[/heading]", "lower").heading,
            Some(2)
        );

        let hl = style_of("[HIGHLIGHT]look[/HIGHLIGHT]", "look");
        assert!(hl.highlight, "highlight is its own mark");
        assert!(!hl.bold, "and it is not bold (#702)");
    }

    /// The close side of highlight (#42): the #702 frame needs its own
    /// closer pairing, or `[/HIGHLIGHT]` either prints literally (leaking
    /// highlight to the end of the post) or steals an enclosing frame.
    #[test]
    fn a_highlight_closer_ends_the_highlight_and_nothing_else() {
        let chunks = render("[HIGHLIGHT]look[/HIGHLIGHT] after");
        let text: String = chunks
            .iter()
            .map(|c| match c {
                Chunk::Text(t, _) => t.as_str(),
                _ => "",
            })
            .collect();
        assert_eq!(text, "look after", "the closer must never print literally");
        let after = style_of("[HIGHLIGHT]look[/HIGHLIGHT] after", "after");
        assert!(!after.highlight, "highlight must end at its closer");
        // An enclosing italic survives its own closer: [/HIGHLIGHT] pops
        // the highlight frame, not the innermost bold/italic.
        let inner = style_of("[I]a[HIGHLIGHT]b[/HIGHLIGHT]c[/I]", "c");
        assert!(inner.italic, "[/HIGHLIGHT] must not steal the italic frame");
        assert!(
            !inner.highlight,
            "and the highlight still ends where it should"
        );
        let outer = style_of("[I]a[HIGHLIGHT]b[/HIGHLIGHT]c[/I]", "a");
        assert!(outer.italic);
        assert!(!outer.highlight);
    }

    /// Alignment is carried on the style, because only the renderer knows
    /// how wide a line is.
    #[test]
    fn alignment_is_carried_to_the_renderer() {
        assert_eq!(
            style_of("[CENTER]middle[/CENTER]", "middle").align,
            Align::Center
        );
        assert_eq!(style_of("[RIGHT]end[/RIGHT]", "end").align, Align::Right);
        assert_eq!(
            style_of("[JUSTIFY]even[/JUSTIFY]", "even").align,
            Align::Justify
        );
        assert_eq!(style_of("plain", "plain").align, Align::Left);
        // Nesting: the inner block wins, and the outer one comes back.
        assert_eq!(
            style_of("[CENTER]a[RIGHT]b[/RIGHT]c[/CENTER]", "b").align,
            Align::Right
        );
        assert_eq!(
            style_of("[CENTER]a[RIGHT]b[/RIGHT]c[/CENTER]", "c").align,
            Align::Center
        );
    }

    /// A terminal is all monospace, so the only `[FONT]` distinction worth
    /// keeping is whether the author asked for monospace on purpose.
    #[test]
    fn a_monospace_font_is_the_only_font_distinction() {
        assert!(style_of("[FONT=Courier New]code-ish[/FONT]", "code-ish").mono);
        assert!(style_of("[FONT=monospace]m[/FONT]", "m").mono);
        assert!(!style_of("[FONT=Georgia]serif[/FONT]", "serif").mono);
    }

    /// Unbalanced value tags must not leak their value past the post, the
    /// way #622's unbalanced marks must not.
    #[test]
    fn an_unclosed_value_tag_does_not_leak_past_its_line() {
        let chunks = render("[COLOR=red]a[/COLOR][SIZE=7]b");
        let last = chunks
            .iter()
            .rev()
            .find_map(|c| match c {
                Chunk::Text(t, st) if t.contains('b') => Some(st.clone()),
                _ => None,
            })
            .expect("b");
        assert_eq!(last.size, Some(7));
        assert_eq!(last.color, None, "the closed colour is gone");
    }

    /// Audit r6 #821: `plain_close` returns the index AFTER the `]` while
    /// `scan_attr_close` returns the index OF it, and the attribute arm's
    /// shared `+ 1` assumed the latter. On a capped attribute block (no
    /// `]` findable inside the 4096-byte scan) the old fallback produced
    /// end = bracket + 2 — one byte past the tag.
    #[test]
    fn tag_at_cap_fallback_ends_at_the_real_bracket() {
        let attrs = "x".repeat(4200);
        let src = format!("[QUOTE a=\"{attrs}\"]body");
        let bracket = src.find(']').expect("a bracket");
        // The `]` sits past the 4096-byte TAG_BODY_SCAN cap, so the
        // attribute scan gives up and the plain find (with the unit fix)
        // decides the end.
        assert!(bracket > 4096);
        let (end, closing, name) =
            tag_at(0, &mut TagScan::new(&src)).expect("capped attr tag must resolve");
        assert_eq!(name, "quote");
        assert!(!closing);
        assert_eq!(end, bracket + 1, "end is the exclusive end of the real `]`");
    }
}
