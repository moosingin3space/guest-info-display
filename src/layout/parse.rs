//! KDL source into [`schema`], with line-accurate diagnostics.
//!
//! Three tiers of problem, per the spec:
//!
//! - **Fatal** — syntax error, a document with neither `theme` nor `root`, or a
//!   limit breached. Nothing is produced; the caller keeps whatever was already
//!   on screen.
//! - **Node-level** ([`Severity::Error`]) — unknown widget, unknown property,
//!   wrong type. The offending node is skipped, its siblings are not.
//! - **Warning** — unknown `theme` key, a value clamped to its cap.
//!
//! The parser never returns a partially-applied document: either the caller
//! gets a tree it can render, or it gets fatal diagnostics and changes nothing.

use kdl::{KdlDocument, KdlEntry, KdlNode, KdlValue};
use miette::SourceSpan;

use super::schema::{
    Align, Background, Container, Direction, Fireworks, Fit, Ghosts, GradientDirection,
    GradientStop, Node, Padding, Rgba, Sizing, Style, TextAlign, Theme, Typography, Video, Weight,
    When, Widget,
};
use super::{Diagnostic, Severity, line_col};

/// A layout is a layout, not a payload.
pub const MAX_SOURCE_BYTES: usize = 256 * 1024;
/// Bounds render cost.
pub const MAX_NODES: usize = 512;
/// Bounds recursion in both parse and render.
pub const MAX_DEPTH: usize = 32;
/// Beyond this the queue can't be read from across a room anyway.
pub const MAX_UP_NEXT: usize = 25;
/// A night's worth of clips is dozens, not thousands.
pub const MAX_PLAYLIST: usize = 100;

/// The shortest `switch-every`, in seconds.
const MIN_SWITCH_EVERY: u32 = 10;

/// Widget and container node names, for dispatch and for "did you mean".
const WIDGET_NAMES: &[&str] = &[
    "column",
    "row",
    "card",
    "spacer",
    "clock",
    "date",
    "countdown",
    "now-playing",
    "up-next",
    "now-playing-strip",
    "cover-art",
    "wifi-qr",
    "qr",
    "text",
    "image",
    "video",
    "role-label",
    "settings-button",
];

#[derive(Debug)]
pub struct Parsed {
    pub theme: Theme,
    /// `None` when the document had no `root` node. The caller substitutes the
    /// built-in default tree, so re-colouring is the cheapest useful edit: a
    /// file containing only a `theme` block is valid and useful.
    pub root: Option<Node>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Parse a layout document.
///
/// `Err` carries fatal diagnostics — the document produced nothing usable.
/// `Ok` may still carry diagnostics for skipped nodes and clamped values.
pub fn parse(source: &str) -> Result<Parsed, Vec<Diagnostic>> {
    if source.len() > MAX_SOURCE_BYTES {
        return Err(vec![Diagnostic {
            severity: Severity::Error,
            message: format!(
                "layout is {} bytes, over the {MAX_SOURCE_BYTES} byte limit",
                source.len()
            ),
            line: 1,
            column: 1,
        }]);
    }

    let document: KdlDocument = match source.parse() {
        Ok(d) => d,
        Err(e) => {
            let mut out: Vec<Diagnostic> = e
                .diagnostics
                .iter()
                .map(|d| {
                    let (line, column) = line_col(source, d.span.offset());
                    Diagnostic {
                        severity: Severity::Error,
                        message: d
                            .message
                            .clone()
                            .unwrap_or_else(|| "invalid KDL syntax".to_string()),
                        line,
                        column,
                    }
                })
                .collect();
            if out.is_empty() {
                out.push(Diagnostic {
                    severity: Severity::Error,
                    message: "invalid KDL syntax".to_string(),
                    line: 1,
                    column: 1,
                });
            }
            return Err(out);
        }
    };

    // Limits are checked up front, on the raw document, so the conversion below
    // never has to unwind half-built state.
    let (count, depth) = measure(&document, 1);
    if count > MAX_NODES {
        return Err(vec![fatal(
            source,
            document.span(),
            format!("layout has {count} nodes, over the {MAX_NODES} limit"),
        )]);
    }
    if depth > MAX_DEPTH {
        return Err(vec![fatal(
            source,
            document.span(),
            format!("layout nests {depth} deep, over the {MAX_DEPTH} limit"),
        )]);
    }

    let mut p = Parser {
        source,
        diagnostics: Vec::new(),
        videos: 0,
    };

    let mut theme = None;
    let mut root = None;
    for node in document.nodes() {
        match node.name().value() {
            "theme" => {
                if theme.is_some() {
                    p.warn(node.span(), "duplicate `theme`, ignoring this one");
                    continue;
                }
                theme = Some(p.theme(node));
            }
            "root" => {
                if root.is_some() {
                    p.warn(node.span(), "duplicate `root`, ignoring this one");
                    continue;
                }
                root = Some(p.root(node));
            }
            other => {
                p.error(
                    node.span(),
                    format!("unknown top-level node `{other}`, expected `theme` or `root`"),
                );
            }
        }
    }

    if theme.is_none() && root.is_none() {
        return Err(vec![fatal(
            source,
            document.span(),
            "layout has neither a `theme` nor a `root` node".to_string(),
        )]);
    }

    Ok(Parsed {
        theme: theme.unwrap_or_default(),
        root,
        diagnostics: p.diagnostics,
    })
}

/// Node count and maximum depth of a raw document.
fn measure(doc: &KdlDocument, depth: usize) -> (usize, usize) {
    let mut count = 0;
    let mut max_depth = depth;
    for node in doc.nodes() {
        count += 1;
        if let Some(children) = node.children() {
            let (c, d) = measure(children, depth + 1);
            count += c;
            max_depth = max_depth.max(d);
        }
    }
    (count, max_depth)
}

fn fatal(source: &str, span: SourceSpan, message: String) -> Diagnostic {
    let (line, column) = line_col(source, span.offset());
    Diagnostic {
        severity: Severity::Error,
        message,
        line,
        column,
    }
}

/// A node's entries, split into positional arguments and named properties,
/// with consumption tracked so anything left over can be reported as unknown.
struct Entries<'a> {
    args: Vec<&'a KdlEntry>,
    props: Vec<(&'a str, &'a KdlEntry)>,
    used: Vec<bool>,
}

impl<'a> Entries<'a> {
    fn new(node: &'a KdlNode) -> Self {
        let mut args = Vec::new();
        let mut props = Vec::new();
        for entry in node.entries() {
            match entry.name() {
                Some(name) => props.push((name.value(), entry)),
                None => args.push(entry),
            }
        }
        let used = vec![false; props.len()];
        Self { args, props, used }
    }

    /// Take a property by name. KDL says the last occurrence wins, so scan from
    /// the end; every occurrence is marked used so duplicates aren't also
    /// reported as unknown.
    fn take(&mut self, name: &str) -> Option<&'a KdlEntry> {
        let mut found = None;
        for (i, (key, entry)) in self.props.iter().enumerate() {
            if *key == name {
                self.used[i] = true;
                found = Some(*entry);
            }
        }
        found
    }

    fn arg(&self, index: usize) -> Option<&'a KdlEntry> {
        self.args.get(index).copied()
    }

    fn leftovers(&self) -> Vec<(&'a str, &'a KdlEntry)> {
        self.props
            .iter()
            .zip(&self.used)
            .filter(|(_, used)| !**used)
            .map(|((name, entry), _)| (*name, *entry))
            .collect()
    }
}

struct Parser<'a> {
    source: &'a str,
    diagnostics: Vec<Diagnostic>,
    /// `video` nodes seen so far, for their ids.
    videos: u32,
}

impl<'a> Parser<'a> {
    fn push(&mut self, severity: Severity, span: SourceSpan, message: String) {
        let (line, column) = line_col(self.source, span.offset());
        self.diagnostics.push(Diagnostic {
            severity,
            message,
            line,
            column,
        });
    }

    fn error(&mut self, span: SourceSpan, message: impl Into<String>) {
        self.push(Severity::Error, span, message.into());
    }

    fn warn(&mut self, span: SourceSpan, message: impl Into<String>) {
        self.push(Severity::Warning, span, message.into());
    }

    // ---------------------------------------------------------------- values

    fn number(&mut self, entry: &KdlEntry, what: &str) -> Option<f32> {
        match entry.value() {
            KdlValue::Integer(i) => Some(*i as f32),
            KdlValue::Float(f) => Some(*f as f32),
            other => {
                self.error(
                    entry.span(),
                    format!("`{what}` expects a number, found {}", describe(other)),
                );
                None
            }
        }
    }

    fn string(&mut self, entry: &KdlEntry, what: &str) -> Option<String> {
        match entry.value() {
            KdlValue::String(s) => Some(s.clone()),
            other => {
                self.error(
                    entry.span(),
                    format!("`{what}` expects a string, found {}", describe(other)),
                );
                None
            }
        }
    }

    fn boolean(&mut self, entry: &KdlEntry, what: &str) -> Option<bool> {
        match entry.value() {
            KdlValue::Bool(b) => Some(*b),
            other => {
                self.error(
                    entry.span(),
                    format!(
                        "`{what}` expects #true or #false, found {}",
                        describe(other)
                    ),
                );
                None
            }
        }
    }

    fn color(&mut self, entry: &KdlEntry, what: &str) -> Option<Rgba> {
        let raw = self.string(entry, what)?;
        match parse_color(&raw) {
            Some(c) => Some(c),
            None => {
                self.error(
                    entry.span(),
                    format!("`{what}`: `{raw}` is not a #rrggbb or #rrggbbaa color"),
                );
                None
            }
        }
    }

    /// A string property drawn from a fixed vocabulary.
    fn keyword<T: Copy>(
        &mut self,
        entry: &KdlEntry,
        what: &str,
        options: &[(&str, T)],
    ) -> Option<T> {
        let raw = self.string(entry, what)?;
        match options.iter().find(|(name, _)| *name == raw) {
            Some((_, value)) => Some(*value),
            None => {
                let names: Vec<&str> = options.iter().map(|(n, _)| *n).collect();
                self.error(
                    entry.span(),
                    format!(
                        "`{what}`: unknown value `{raw}`, expected one of {}",
                        names.join(", ")
                    ),
                );
                None
            }
        }
    }

    fn sizing(&mut self, entry: &KdlEntry, what: &str) -> Option<Sizing> {
        match entry.value() {
            KdlValue::Integer(i) => Some(Sizing::Px(*i as f32)),
            KdlValue::Float(f) => Some(Sizing::Px(*f as f32)),
            KdlValue::String(s) if s == "fill" => Some(Sizing::Fill),
            KdlValue::String(s) if s == "auto" => Some(Sizing::Auto),
            other => {
                self.error(
                    entry.span(),
                    format!(
                        "`{what}` expects a number, \"fill\" or \"auto\", found {}",
                        describe(other)
                    ),
                );
                None
            }
        }
    }

    /// `padding=24`, `padding="20 32"` (block inline) or
    /// `padding="20 32 8 32"` (top right bottom left), matching CSS order.
    fn padding(&mut self, entry: &KdlEntry) -> Option<Padding> {
        match entry.value() {
            KdlValue::Integer(i) => return Some(Padding::all(*i as f32)),
            KdlValue::Float(f) => return Some(Padding::all(*f as f32)),
            KdlValue::String(_) => {}
            other => {
                self.error(
                    entry.span(),
                    format!(
                        "`padding` expects a number or a string of 1, 2 or 4 numbers, found {}",
                        describe(other)
                    ),
                );
                return None;
            }
        }

        let raw = self.string(entry, "padding")?;
        let parts: Result<Vec<f32>, _> = raw.split_whitespace().map(str::parse::<f32>).collect();
        let parts = match parts {
            Ok(p) => p,
            Err(_) => {
                self.error(
                    entry.span(),
                    format!("`padding`: `{raw}` is not a list of numbers"),
                );
                return None;
            }
        };
        match parts[..] {
            [all] => Some(Padding::all(all)),
            [block, inline] => Some(Padding::block_inline(block, inline)),
            [top, right, bottom, left] => Some(Padding {
                top,
                right,
                bottom,
                left,
            }),
            _ => {
                self.error(
                    entry.span(),
                    format!(
                        "`padding` takes 1, 2 or 4 numbers, found {} in `{raw}`",
                        parts.len()
                    ),
                );
                None
            }
        }
    }

    // ----------------------------------------------------------------- style

    /// Properties every node accepts. Consumed before widget-specific ones so
    /// leftovers can be reported as unknown.
    fn style(&mut self, entries: &mut Entries<'_>) -> Style {
        let mut style = Style::default();

        if let Some(e) = entries.take("width") {
            style.width = self.sizing(e, "width");
        }
        if let Some(e) = entries.take("height") {
            style.height = self.sizing(e, "height");
        }
        if let Some(e) = entries.take("flex") {
            style.flex = self.number(e, "flex");
        }
        if let Some(e) = entries.take("padding") {
            style.padding = self.padding(e);
        }
        if let Some(e) = entries.take("spacing") {
            style.spacing = self.number(e, "spacing");
        }
        if let Some(e) = entries.take("main-align") {
            style.main_align = self.keyword(e, "main-align", ALIGNMENTS);
        }
        if let Some(e) = entries.take("cross-align") {
            style.cross_align = match self.keyword(e, "cross-align", ALIGNMENTS) {
                // Freya's cross axis has no space distribution to do — there is
                // only one item across it. Clamp rather than reject: the intent
                // is obvious and the layout still renders.
                Some(Align::SpaceBetween | Align::SpaceAround) => {
                    self.warn(
                        e.span(),
                        "`cross-align` has no space-* modes, using \"start\"",
                    );
                    Some(Align::Start)
                }
                other => other,
            };
        }
        if let Some(e) = entries.take("when") {
            style.when = self.keyword(e, "when", CONDITIONS).unwrap_or_default();
        }

        style.typography = self.typography(entries);
        style
    }

    fn typography(&mut self, entries: &mut Entries<'_>) -> Typography {
        let mut t = Typography::default();
        if let Some(e) = entries.take("font-size") {
            t.font_size = self.number(e, "font-size");
        }
        if let Some(e) = entries.take("weight") {
            t.weight = self.keyword(e, "weight", WEIGHTS);
        }
        if let Some(e) = entries.take("color") {
            t.color = self.color(e, "color");
        }
        if let Some(e) = entries.take("align") {
            t.align = self.keyword(e, "align", TEXT_ALIGNMENTS);
        }
        if let Some(e) = entries.take("mono") {
            t.mono = self.boolean(e, "mono").unwrap_or(false);
        }
        t
    }

    // ------------------------------------------------------------------ tree

    fn root(&mut self, node: &KdlNode) -> Node {
        let mut entries = Entries::new(node);
        let mut style = self.style(&mut entries);
        self.report_leftovers(&entries);

        // `root` is implicitly full-bleed; an explicit width/height wins.
        style.width.get_or_insert(Sizing::Fill);
        style.height.get_or_insert(Sizing::Fill);

        let children = match node.children() {
            Some(doc) => self.children(doc),
            None => Vec::new(),
        };

        Node {
            style,
            widget: Widget::Container(Container {
                direction: Direction::Column,
                surface: false,
                children,
            }),
        }
    }

    fn children(&mut self, doc: &KdlDocument) -> Vec<Node> {
        doc.nodes().iter().filter_map(|n| self.widget(n)).collect()
    }

    /// One widget node. `None` means it was skipped and a diagnostic recorded —
    /// its siblings still render.
    fn widget(&mut self, node: &KdlNode) -> Option<Node> {
        let name = node.name().value();
        let mut entries = Entries::new(node);
        let style = self.style(&mut entries);

        let widget = match name {
            "column" | "row" | "card" => {
                let direction = if name == "row" {
                    Direction::Row
                } else if let Some(e) = entries.take("direction") {
                    self.keyword(e, "direction", DIRECTIONS)
                        .unwrap_or(Direction::Column)
                } else {
                    Direction::Column
                };
                let children = match node.children() {
                    Some(doc) => self.children(doc),
                    None => Vec::new(),
                };
                Widget::Container(Container {
                    direction,
                    surface: name == "card",
                    children,
                })
            }
            "spacer" => Widget::Spacer,
            "clock" => Widget::Clock {
                format: self
                    .opt_string(&mut entries, "format")
                    .unwrap_or_else(|| "%H:%M:%S".to_string()),
            },
            "date" => Widget::Date {
                format: self
                    .opt_string(&mut entries, "format")
                    .unwrap_or_else(|| "%A, %B %-d".to_string()),
            },
            "countdown" => {
                let Some(entry) = entries.arg(0) else {
                    self.error(
                        node.span(),
                        "`countdown` needs a moment to count to, e.g. \"2027-01-01 00:00\"",
                    );
                    return None;
                };
                let raw = self.string(entry, "countdown")?;
                let Some(target) = super::countdown::parse_target(&raw) else {
                    self.error(
                        entry.span(),
                        format!(
                            "`countdown`: `{raw}` is not a date and time like \"2027-01-01 00:00\""
                        ),
                    );
                    return None;
                };
                Widget::Countdown {
                    target,
                    heading: self.opt_string(&mut entries, "heading"),
                    done: self
                        .opt_string(&mut entries, "done")
                        .unwrap_or_else(|| "0".to_string()),
                }
            }
            "now-playing" => Widget::NowPlaying {
                heading: self
                    .opt_string(&mut entries, "heading")
                    .unwrap_or_else(|| "Now Playing".to_string()),
                cover_size: self.opt_number(&mut entries, "cover-size").unwrap_or(220.0),
                show_artist: self.opt_bool(&mut entries, "show-artist").unwrap_or(true),
            },
            "up-next" => {
                let raw = self.opt_number(&mut entries, "count").unwrap_or(5.0);
                let count = raw.max(0.0) as usize;
                let count = if count > MAX_UP_NEXT {
                    self.warn(
                        node.span(),
                        format!("`count` clamped to the {MAX_UP_NEXT} track maximum"),
                    );
                    MAX_UP_NEXT
                } else {
                    count
                };
                Widget::UpNext {
                    heading: self
                        .opt_string(&mut entries, "heading")
                        .unwrap_or_else(|| "Up Next".to_string()),
                    count,
                }
            }
            "now-playing-strip" => Widget::NowPlayingStrip {
                direction: entries
                    .take("direction")
                    .and_then(|e| self.keyword(e, "direction", DIRECTIONS))
                    .unwrap_or(Direction::Row),
                cover_size: self.opt_number(&mut entries, "cover-size").unwrap_or(64.0),
                show_next: self.opt_bool(&mut entries, "show-next").unwrap_or(true),
                next_label: self
                    .opt_string(&mut entries, "next-label")
                    .unwrap_or_else(|| "Up next".to_string()),
            },
            "cover-art" => Widget::CoverArt {
                size: self.opt_number(&mut entries, "size").unwrap_or(220.0),
            },
            "wifi-qr" => Widget::WifiQr {
                heading: self
                    .opt_string(&mut entries, "heading")
                    .unwrap_or_else(|| "Scan to connect to Wi-Fi".to_string()),
                size: self.opt_number(&mut entries, "size").unwrap_or(220.0),
            },
            "qr" => {
                let Some(entry) = entries.arg(0) else {
                    self.error(node.span(), "`qr` needs the text to encode, e.g. a URL");
                    return None;
                };
                let data = self.string(entry, "qr")?;
                if !crate::qr_code::fits(&data) {
                    self.error(
                        entry.span(),
                        format!("`qr`: {} bytes is too long for a QR code", data.len()),
                    );
                    return None;
                }
                Widget::Qr {
                    data,
                    heading: self.opt_string(&mut entries, "heading"),
                    caption: self.opt_string(&mut entries, "caption"),
                    size: self.opt_number(&mut entries, "size").unwrap_or(220.0),
                }
            }
            "text" => {
                let entry = entries.arg(0)?;
                let content = self.string(entry, "text")?;
                Widget::Text { content }
            }
            "image" => {
                let entry = entries.arg(0)?;
                let path = self.string(entry, "image")?;
                if let Err(why) = validate_asset_path(&path) {
                    self.error(entry.span(), format!("`{path}`: {why}"));
                    return None;
                }
                let fit = entries
                    .take("fit")
                    .and_then(|e| self.keyword(e, "fit", FITS))
                    .unwrap_or(Fit::Cover);
                Widget::Image { path, fit }
            }
            "video" => Widget::Video(self.video(node, &mut entries)?),
            "role-label" => Widget::RoleLabel,
            "settings-button" => Widget::SettingsButton {
                size: self.opt_number(&mut entries, "size").unwrap_or(24.0),
            },
            other => {
                let hint = match nearest_name(other) {
                    Some(suggestion) => format!(" — did you mean `{suggestion}`?"),
                    None => String::new(),
                };
                self.error(node.span(), format!("unknown widget `{other}`{hint}"));
                return None;
            }
        };

        // A leftover property means the author asked for something we don't
        // understand; skipping the node makes that visible rather than
        // silently rendering something they didn't ask for.
        if !entries.leftovers().is_empty() {
            self.report_leftovers(&entries);
            return None;
        }

        Some(Node { style, widget })
    }

    /// `video "a.mp4" "b.mp4"`, or one `item "a.mp4"` child per clip, or both
    /// — positional items first. One bad path drops that clip, not the node:
    /// the rest of the night's playlist still plays.
    fn video(&mut self, node: &KdlNode, entries: &mut Entries<'_>) -> Option<Video> {
        let mut sources: Vec<&KdlEntry> = entries.args.clone();
        if let Some(doc) = node.children() {
            for child in doc.nodes() {
                if child.name().value() != "item" {
                    self.error(
                        child.span(),
                        format!(
                            "unknown `video` child `{}`, expected `item`",
                            child.name().value()
                        ),
                    );
                    continue;
                }
                match Entries::new(child).arg(0) {
                    Some(entry) => sources.push(entry),
                    None => self.error(child.span(), "`item` needs a path"),
                }
            }
        }

        let mut items = Vec::new();
        for entry in sources {
            let Some(path) = self.string(entry, "video") else {
                continue;
            };
            if let Err(why) = validate_asset_path(&path) {
                self.error(entry.span(), format!("`{path}`: {why}"));
                continue;
            }
            if items.len() == MAX_PLAYLIST {
                self.warn(
                    entry.span(),
                    format!("playlist clamped to the {MAX_PLAYLIST} item maximum"),
                );
                break;
            }
            items.push(path);
        }

        if items.is_empty() {
            self.error(node.span(), "`video` needs at least one file to play");
            return None;
        }

        let id = self.videos;
        self.videos += 1;
        Some(Video {
            id,
            items,
            fit: entries
                .take("fit")
                .and_then(|e| self.keyword(e, "fit", FITS))
                .unwrap_or(Fit::Cover),
            // Muted by default: the music is the party's soundtrack, and a
            // clip that talks over it should be a deliberate choice.
            muted: self.opt_bool(entries, "muted").unwrap_or(true),
            looping: self.opt_bool(entries, "loop").unwrap_or(true),
            shuffle: self.opt_bool(entries, "shuffle").unwrap_or(false),
            wait_for_reflections: self
                .opt_bool(entries, "wait-for-reflections")
                .unwrap_or(false),
            switch_every: self.switch_every(entries),
        })
    }

    /// `switch-every=240`: seconds, and at least [`MIN_SWITCH_EVERY`], since
    /// every switch costs a moment of loading on each screen.
    fn switch_every(&mut self, entries: &mut Entries<'_>) -> Option<u32> {
        let entry = entries.take("switch-every")?;
        let seconds = self.number(entry, "switch-every")?;
        if seconds < MIN_SWITCH_EVERY as f32 {
            self.error(
                entry.span(),
                format!("`switch-every` is in seconds and has to be at least {MIN_SWITCH_EVERY}"),
            );
            return None;
        }
        Some(seconds.round() as u32)
    }

    fn report_leftovers(&mut self, entries: &Entries<'_>) {
        for (name, entry) in entries.leftovers() {
            self.error(entry.span(), format!("unknown property `{name}`"));
        }
    }

    fn opt_string(&mut self, entries: &mut Entries<'_>, name: &str) -> Option<String> {
        let entry = entries.take(name)?;
        self.string(entry, name)
    }

    fn opt_number(&mut self, entries: &mut Entries<'_>, name: &str) -> Option<f32> {
        let entry = entries.take(name)?;
        self.number(entry, name)
    }

    fn opt_bool(&mut self, entries: &mut Entries<'_>, name: &str) -> Option<bool> {
        let entry = entries.take(name)?;
        self.boolean(entry, name)
    }

    // ----------------------------------------------------------------- theme

    fn theme(&mut self, node: &KdlNode) -> Theme {
        let mut theme = Theme::default();
        let Some(children) = node.children() else {
            return theme;
        };

        for child in children.nodes() {
            let name = child.name().value();
            let mut entries = Entries::new(child);
            match name {
                "background" => {
                    if let Some(background) = self.background(child, &mut entries) {
                        theme.background = background;
                    }
                }
                "surface" | "surface-border" | "placeholder" | "text" | "muted-text" => {
                    let Some(entry) = entries.arg(0) else {
                        self.warn(child.span(), format!("`{name}` needs a color, ignoring"));
                        continue;
                    };
                    if let Some(color) = self.color(entry, name) {
                        match name {
                            "surface" => theme.surface = color,
                            "surface-border" => theme.surface_border = color,
                            "placeholder" => theme.placeholder = color,
                            "text" => theme.text = color,
                            _ => theme.muted_text = color,
                        }
                    }
                }
                "max-scale" => {
                    let Some(entry) = entries.arg(0) else {
                        self.warn(child.span(), "`max-scale` needs a number, ignoring");
                        continue;
                    };
                    match self.number(entry, name) {
                        Some(scale) if (1. ..=8.).contains(&scale) => theme.max_scale = scale,
                        Some(_) => {
                            self.warn(entry.span(), "`max-scale` runs from 1 to 8, ignoring")
                        }
                        None => {}
                    }
                }
                "font-family" | "mono-font-family" => {
                    let Some(entry) = entries.arg(0) else {
                        self.warn(child.span(), format!("`{name}` needs a name, ignoring"));
                        continue;
                    };
                    if let Some(family) = self.string(entry, name) {
                        if name == "font-family" {
                            theme.font_family = Some(family);
                        } else {
                            theme.mono_font_family = Some(family);
                        }
                    }
                }
                "fireworks" => theme.fireworks = self.fireworks(&mut entries),
                "ghosts" => theme.ghosts = Some(self.ghosts(&mut entries)),
                other => {
                    // A theme from a newer build should degrade, not blank the
                    // screen, so unknown keys are only a warning.
                    self.warn(
                        child.span(),
                        format!("unknown theme key `{other}`, ignoring"),
                    );
                }
            }
        }

        theme
    }

    /// `None` only for an unreadable `at`: a show that was meant to wait must
    /// not go off all evening instead.
    fn fireworks(&mut self, entries: &mut Entries<'_>) -> Option<Fireworks> {
        let mut fireworks = Fireworks::default();
        for entry in entries.args.clone() {
            fireworks.colors.extend(self.color(entry, "fireworks"));
        }
        if let Some(entry) = entries.take("at") {
            let raw = self.string(entry, "at")?;
            fireworks.at = super::countdown::parse_target(&raw);
            if fireworks.at.is_none() {
                self.warn(
                    entry.span(),
                    format!(
                        "`at`: `{raw}` is not a date and time like \"2027-01-01 00:00\", so no fireworks"
                    ),
                );
                return None;
            }
        }
        if let Some(entry) = entries.take("lasts") {
            match self.number(entry, "lasts") {
                Some(_) if fireworks.at.is_none() => self.warn(
                    entry.span(),
                    "`lasts` needs an `at` to count from, ignoring",
                ),
                Some(lasts) if lasts >= 1. => fireworks.lasts = lasts.round() as u32,
                Some(_) => self.warn(
                    entry.span(),
                    "`lasts` is in seconds and has to be at least 1, ignoring",
                ),
                None => {}
            }
        }
        if let Some(entry) = entries.take("every") {
            match self.number(entry, "every") {
                Some(every) if (0.3..=3600.).contains(&every) => fireworks.every = every,
                Some(_) => self.warn(
                    entry.span(),
                    "`every` is in seconds and runs from 0.3 to 3600, ignoring",
                ),
                None => {}
            }
        }
        if let Some(entry) = entries.take("opacity") {
            match self.number(entry, "opacity") {
                Some(opacity) if (0. ..=1.).contains(&opacity) => fireworks.opacity = opacity,
                Some(_) => self.warn(entry.span(), "`opacity` runs from 0 to 1, ignoring"),
                None => {}
            }
        }
        for (name, entry) in entries.leftovers() {
            self.warn(
                entry.span(),
                format!("unknown `fireworks` property `{name}`, ignoring"),
            );
        }
        Some(fireworks)
    }

    fn ghosts(&mut self, entries: &mut Entries<'_>) -> Ghosts {
        let mut ghosts = Ghosts::default();
        if let Some(entry) = entries.take("every") {
            match self.number(entry, "every") {
                Some(every) if every >= 2. => ghosts.every = every,
                Some(_) => self.warn(
                    entry.span(),
                    "`every` is in seconds and has to be at least 2, ignoring",
                ),
                None => {}
            }
        }
        if let Some(entry) = entries.take("opacity") {
            match self.number(entry, "opacity") {
                Some(opacity) if (0. ..=1.).contains(&opacity) => ghosts.opacity = opacity,
                Some(_) => self.warn(entry.span(), "`opacity` runs from 0 to 1, ignoring"),
                None => {}
            }
        }
        if let Some(entry) = entries.take("color")
            && let Some(color) = self.color(entry, "color")
        {
            ghosts.color = color;
        }
        // Theme keys only warn, so an unknown property does too.
        for (name, entry) in entries.leftovers() {
            self.warn(
                entry.span(),
                format!("unknown `ghosts` property `{name}`, ignoring"),
            );
        }
        ghosts
    }

    fn background(&mut self, node: &KdlNode, entries: &mut Entries<'_>) -> Option<Background> {
        if let Some(entry) = entries.arg(0) {
            return self.color(entry, "background").map(Background::Solid);
        }

        let gradient = node.children().and_then(|doc| doc.get("gradient"));
        let Some(gradient) = gradient else {
            self.warn(
                node.span(),
                "`background` needs a color or a `gradient` block, ignoring",
            );
            return None;
        };

        let mut gradient_entries = Entries::new(gradient);
        let direction = gradient_entries
            .take("to")
            .and_then(|e| self.keyword(e, "to", GRADIENT_DIRECTIONS))
            .unwrap_or(GradientDirection::Bottom);

        let mut stops = Vec::new();
        if let Some(doc) = gradient.children() {
            for stop in doc.nodes() {
                if stop.name().value() != "stop" {
                    self.warn(
                        stop.span(),
                        format!("unknown gradient node `{}`, ignoring", stop.name().value()),
                    );
                    continue;
                }
                let stop_entries = Entries::new(stop);
                let (Some(color_entry), Some(position_entry)) =
                    (stop_entries.arg(0), stop_entries.arg(1))
                else {
                    self.warn(stop.span(), "`stop` needs a color and a position, ignoring");
                    continue;
                };
                let (Some(color), Some(position)) = (
                    self.color(color_entry, "stop"),
                    self.number(position_entry, "stop"),
                ) else {
                    continue;
                };
                stops.push(GradientStop {
                    color,
                    position: position.clamp(0.0, 100.0) as i16,
                });
            }
        }

        if stops.len() < 2 {
            self.warn(
                gradient.span(),
                "`gradient` needs at least two stops, ignoring",
            );
            return None;
        }

        Some(Background::Gradient { direction, stops })
    }
}

const ALIGNMENTS: &[(&str, Align)] = &[
    ("start", Align::Start),
    ("center", Align::Center),
    ("end", Align::End),
    ("space-between", Align::SpaceBetween),
    ("space-around", Align::SpaceAround),
];

const TEXT_ALIGNMENTS: &[(&str, TextAlign)] = &[
    ("start", TextAlign::Start),
    ("center", TextAlign::Center),
    ("end", TextAlign::End),
];

const WEIGHTS: &[(&str, Weight)] = &[
    ("normal", Weight::Normal),
    ("semibold", Weight::SemiBold),
    ("bold", Weight::Bold),
];

const DIRECTIONS: &[(&str, Direction)] = &[("column", Direction::Column), ("row", Direction::Row)];

const FITS: &[(&str, Fit)] = &[("cover", Fit::Cover), ("contain", Fit::Contain)];

const CONDITIONS: &[(&str, When)] = &[
    ("always", When::Always),
    ("playing", When::Playing),
    ("idle", When::Idle),
    ("connected", When::Connected),
    ("disconnected", When::Disconnected),
    ("wifi-configured", When::WifiConfigured),
    ("wifi-unconfigured", When::WifiUnconfigured),
];

const GRADIENT_DIRECTIONS: &[(&str, GradientDirection)] = &[
    ("top", GradientDirection::Top),
    ("bottom", GradientDirection::Bottom),
    ("left", GradientDirection::Left),
    ("right", GradientDirection::Right),
    ("top-left", GradientDirection::TopLeft),
    ("top-right", GradientDirection::TopRight),
    ("bottom-left", GradientDirection::BottomLeft),
    ("bottom-right", GradientDirection::BottomRight),
];

fn describe(value: &KdlValue) -> String {
    match value {
        KdlValue::String(s) => format!("the string \"{s}\""),
        KdlValue::Integer(i) => format!("the number {i}"),
        KdlValue::Float(f) => format!("the number {f}"),
        KdlValue::Bool(b) => format!("#{b}"),
        KdlValue::Null => "#null".to_string(),
    }
}

fn parse_color(raw: &str) -> Option<Rgba> {
    let hex = raw.strip_prefix('#')?;
    if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    match hex.len() {
        6 => Some(Rgba::opaque(byte(0)?, byte(2)?, byte(4)?)),
        8 => Some(Rgba::new(byte(0)?, byte(2)?, byte(4)?, byte(6)?)),
        _ => None,
    }
}

/// Asset paths are relative to the layout file's directory and must stay inside
/// it. Absolute paths and `..` would let a layout read anything the sandbox can
/// see, and — more practically — would not survive being mirrored to a
/// reflection with a different filesystem.
fn validate_asset_path(path: &str) -> Result<(), &'static str> {
    use std::path::{Component, Path};

    if path.is_empty() {
        return Err("path is empty");
    }
    let path = Path::new(path);
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => return Err("`..` is not allowed in an asset path"),
            Component::RootDir | Component::Prefix(_) => {
                return Err("asset paths must be relative to the layout file");
            }
        }
    }
    Ok(())
}

/// Cheap "did you mean" over the widget names. Bounded edit distance keeps a
/// wild typo from suggesting something unrelated.
fn nearest_name(name: &str) -> Option<&'static str> {
    let max = if name.len() <= 4 { 1 } else { 2 };
    WIDGET_NAMES
        .iter()
        .map(|candidate| (*candidate, edit_distance(name, candidate)))
        .filter(|(_, d)| *d <= max)
        .min_by_key(|(_, d)| *d)
        .map(|(candidate, _)| candidate)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut current = vec![0; b_chars.len() + 1];

    for (i, ac) in a.chars().enumerate() {
        current[0] = i + 1;
        for (j, bc) in b_chars.iter().enumerate() {
            let cost = usize::from(ac != *bc);
            current[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(current[j] + 1);
        }
        std::mem::swap(&mut prev, &mut current);
    }
    prev[b_chars.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(source: &str) -> Parsed {
        match parse(source) {
            Ok(p) => p,
            Err(diags) => panic!("expected a parse, got fatal: {diags:?}"),
        }
    }

    fn children_of(node: &Node) -> &[Node] {
        match &node.widget {
            Widget::Container(c) => &c.children,
            other => panic!("expected a container, found {other:?}"),
        }
    }

    #[test]
    fn parses_a_minimal_tree() {
        let p = ok(r#"
            root {
                row padding="20 32" main-align="space-between" {
                    date
                    clock font-size=30 mono=#true
                }
            }
        "#);
        assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);

        let root = p.root.expect("root");
        let row = &children_of(&root)[0];
        assert_eq!(row.style.padding, Some(Padding::block_inline(20.0, 32.0)));
        assert_eq!(row.style.main_align, Some(Align::SpaceBetween));

        let kids = children_of(row);
        assert!(matches!(kids[0].widget, Widget::Date { .. }));
        assert!(matches!(kids[1].widget, Widget::Clock { .. }));
        assert_eq!(kids[1].style.typography.font_size, Some(30.0));
        assert!(kids[1].style.typography.mono);
    }

    #[test]
    fn theme_only_document_is_valid() {
        let p = ok(r##"theme { muted-text "#ffffffa0" }"##);
        assert!(p.root.is_none());
        assert_eq!(p.theme.muted_text, Rgba::new(255, 255, 255, 160));
        // Untouched keys keep the built-in values.
        assert_eq!(p.theme.surface, Theme::default().surface);
    }

    #[test]
    fn max_scale_is_a_number_in_range() {
        assert_eq!(ok("theme { max-scale 3 }").theme.max_scale, 3.);
        for bad in ["max-scale 0", "max-scale 20", "max-scale"] {
            let p = ok(&format!("theme {{ {bad} }}"));
            assert_eq!(p.theme.max_scale, Theme::default().max_scale, "{bad}");
            assert_eq!(p.diagnostics.len(), 1, "{bad}: {:?}", p.diagnostics);
        }
    }

    #[test]
    fn fireworks_take_colors_and_a_moment() {
        assert_eq!(ok("theme { }").theme.fireworks, None);
        assert_eq!(
            ok("theme { fireworks }").theme.fireworks,
            Some(Fireworks::default())
        );

        let p = ok(
            r##"theme { fireworks "#ffd76a" "#ffffff" at="2027-01-01" lasts=60 every=1 opacity=0.5 }"##,
        );
        assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);
        assert_eq!(
            p.theme.fireworks,
            Some(Fireworks {
                colors: vec![Rgba::opaque(255, 215, 106), Rgba::opaque(255, 255, 255)],
                at: super::super::countdown::parse_target("2027-01-01 00:00"),
                lasts: 60,
                every: 1.,
                opacity: 0.5,
            })
        );
    }

    #[test]
    fn fireworks_with_a_bad_moment_stay_off_rather_than_never_stop() {
        let p = ok(r#"theme { fireworks at="midnight" }"#);
        assert_eq!(p.theme.fireworks, None);
        assert_eq!(p.diagnostics.len(), 1, "{:?}", p.diagnostics);

        // Anything else out of range keeps its default.
        let p = ok("theme { fireworks lasts=60 every=0 opacity=3 sound=#true }");
        assert_eq!(p.theme.fireworks, Some(Fireworks::default()));
        assert_eq!(p.diagnostics.len(), 4, "{:?}", p.diagnostics);
    }

    #[test]
    fn ghosts_are_off_unless_asked_for() {
        assert_eq!(ok("theme { }").theme.ghosts, None);

        let p = ok("theme { ghosts }");
        assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);
        assert_eq!(p.theme.ghosts, Some(Ghosts::default()));

        let p = ok(r##"theme { ghosts every=45 opacity=0.5 color="#ff8a1a" }"##);
        assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);
        let ghosts = p.theme.ghosts.unwrap();
        assert_eq!(ghosts.every, 45.);
        assert_eq!(ghosts.opacity, 0.5);
        assert_eq!(ghosts.color, Rgba::opaque(255, 138, 26));
    }

    #[test]
    fn out_of_range_ghosts_keep_their_defaults_with_a_warning() {
        let p = ok("theme { ghosts every=0.5 opacity=3 speed=2 }");
        assert_eq!(p.theme.ghosts, Some(Ghosts::default()));
        assert_eq!(p.diagnostics.len(), 3, "{:?}", p.diagnostics);
        assert!(
            p.diagnostics
                .iter()
                .all(|d| d.severity == Severity::Warning)
        );
    }

    #[test]
    fn parses_a_gradient() {
        let p = ok(r##"
            theme {
                background {
                    gradient to="bottom-right" {
                        stop "#3b0a24" 0
                        stop "#7a1f3d" 100
                    }
                }
            }
        "##);
        assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);
        match p.theme.background {
            Background::Gradient { direction, stops } => {
                assert_eq!(direction, GradientDirection::BottomRight);
                assert_eq!(stops.len(), 2);
                assert_eq!(stops[0].color, Rgba::opaque(0x3b, 0x0a, 0x24));
                assert_eq!(stops[1].position, 100);
            }
            other => panic!("expected a gradient, found {other:?}"),
        }
    }

    #[test]
    fn solid_background() {
        let p = ok(r##"theme { background "#101010" }"##);
        assert_eq!(
            p.theme.background,
            Background::Solid(Rgba::opaque(16, 16, 16))
        );
    }

    #[test]
    fn unknown_widget_is_skipped_and_suggests() {
        let p = ok("root {\n  clok\n  date\n}");
        let root = p.root.expect("root");
        // The typo is gone; its sibling survives.
        assert_eq!(children_of(&root).len(), 1);
        assert!(matches!(children_of(&root)[0].widget, Widget::Date { .. }));

        assert_eq!(p.diagnostics.len(), 1);
        let d = &p.diagnostics[0];
        assert_eq!(d.severity, Severity::Error);
        assert_eq!(d.line, 2, "diagnostic should point at the typo's line");
        assert!(d.message.contains("did you mean `clock`"), "{}", d.message);
    }

    #[test]
    fn countdown_takes_a_moment_and_optional_words() {
        let p = ok(r#"
            root {
                countdown "2027-01-01 00:00" heading="2027 in" done="Happy New Year!"
                countdown "2027-01-01"
            }
        "#);
        assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);

        let root = p.root.expect("root");
        let kids = children_of(&root);
        let Widget::Countdown {
            target,
            heading,
            done,
        } = &kids[0].widget
        else {
            panic!("expected a countdown, found {:?}", kids[0].widget);
        };
        assert_eq!(target.to_string(), "2027-01-01 00:00:00");
        assert_eq!(heading.as_deref(), Some("2027 in"));
        assert_eq!(done, "Happy New Year!");
        assert!(matches!(
            &kids[1].widget,
            Widget::Countdown { target: t, heading: None, .. } if t == target
        ));
    }

    #[test]
    fn countdown_without_a_real_moment_is_skipped_with_an_error() {
        let p = ok("root {\n  countdown\n  countdown \"midnight\"\n  date\n}");
        let root = p.root.expect("root");
        assert_eq!(children_of(&root).len(), 1);
        let lines: Vec<_> = p.diagnostics.iter().map(|d| (d.severity, d.line)).collect();
        assert_eq!(lines, [(Severity::Error, 2), (Severity::Error, 3)]);
    }

    #[test]
    fn qr_takes_any_text_and_optional_words() {
        let p = ok(r#"
            root {
                qr "https://example.com/project" heading="Like this?" caption="example.com/project" size=180
                qr "plain text"
            }
        "#);
        assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);

        let root = p.root.expect("root");
        let kids = children_of(&root);
        match &kids[0].widget {
            Widget::Qr {
                data,
                heading,
                caption,
                size,
            } => {
                assert_eq!(data, "https://example.com/project");
                assert_eq!(heading.as_deref(), Some("Like this?"));
                assert_eq!(caption.as_deref(), Some("example.com/project"));
                assert_eq!(*size, 180.0);
            }
            other => panic!("expected a qr, found {other:?}"),
        }
        assert!(matches!(
            &kids[1].widget,
            Widget::Qr { heading: None, caption: None, size, .. } if *size == 220.0
        ));
    }

    #[test]
    fn qr_without_text_or_too_long_is_skipped_with_an_error() {
        let long = "x".repeat(5000);
        let p = ok(&format!(
            "root {{\n  qr heading=\"Hi\"\n  qr \"{long}\"\n  date\n}}"
        ));
        // Both codes are gone; their sibling survives.
        let root = p.root.expect("root");
        assert_eq!(children_of(&root).len(), 1);

        let errors: Vec<_> = p
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!(errors[0].line, 2);
        assert!(
            errors[0].message.contains("needs the text"),
            "{}",
            errors[0].message
        );
        assert_eq!(errors[1].line, 3);
        assert!(
            errors[1].message.contains("too long"),
            "{}",
            errors[1].message
        );
    }

    #[test]
    fn unknown_property_skips_the_node() {
        let p = ok("root {\n  clock tick-tock=#true\n}");
        assert!(children_of(&p.root.expect("root")).is_empty());
        assert_eq!(p.diagnostics.len(), 1);
        assert!(p.diagnostics[0].message.contains("unknown property"));
    }

    #[test]
    fn wrong_type_is_reported_with_a_line() {
        let p = ok("root {\n  clock\n  up-next count=\"lots\"\n}");
        let errors: Vec<_> = p
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .collect();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].line, 3);
        assert!(errors[0].message.contains("expects a number"));
    }

    #[test]
    fn up_next_count_is_clamped() {
        let p = ok("root { up-next count=500 }");
        match children_of(&p.root.expect("root"))[0].widget {
            Widget::UpNext { count, .. } => assert_eq!(count, MAX_UP_NEXT),
            ref other => panic!("expected up-next, found {other:?}"),
        }
        assert_eq!(p.diagnostics[0].severity, Severity::Warning);
    }

    #[test]
    fn escaping_asset_paths_are_rejected() {
        let p = ok(r#"root { image "../../etc/passwd" }"#);
        assert!(children_of(&p.root.expect("root")).is_empty());
        assert!(
            p.diagnostics[0].message.contains(".."),
            "{:?}",
            p.diagnostics
        );

        let p = ok(r#"root { image "/etc/passwd" }"#);
        assert!(p.diagnostics[0].message.contains("relative"));
    }

    #[test]
    fn unknown_theme_key_is_only_a_warning() {
        let p = ok(r##"theme { chartreuse "#00ff00" }"##);
        assert_eq!(p.diagnostics.len(), 1);
        assert_eq!(p.diagnostics[0].severity, Severity::Warning);
        assert_eq!(p.theme, Theme::default());
    }

    #[test]
    fn syntax_error_is_fatal_with_a_line() {
        let err = parse("root {\n  clock\n").expect_err("unterminated block");
        assert!(!err.is_empty());
    }

    #[test]
    fn empty_document_is_fatal() {
        parse("// nothing here\n").expect_err("no theme and no root");
    }

    #[test]
    fn unknown_top_level_node_is_skipped() {
        let p = ok("root { clock }\nsidebar { }");
        assert_eq!(p.diagnostics.len(), 1);
        assert!(p.diagnostics[0].message.contains("unknown top-level node"));
    }

    #[test]
    fn node_budget_is_fatal() {
        let mut source = String::from("root {\n");
        for _ in 0..MAX_NODES + 1 {
            source.push_str("  clock\n");
        }
        source.push('}');
        let err = parse(&source).expect_err("over the node budget");
        assert!(err[0].message.contains("nodes"), "{:?}", err);
    }

    #[test]
    fn depth_budget_is_fatal() {
        let mut source = String::from("root {\n");
        for _ in 0..MAX_DEPTH + 2 {
            source.push_str("column {\n");
        }
        for _ in 0..MAX_DEPTH + 2 {
            source.push_str("}\n");
        }
        source.push('}');
        let err = parse(&source).expect_err("over the depth budget");
        assert!(err[0].message.contains("deep"), "{:?}", err);
    }

    #[test]
    fn oversized_source_is_fatal() {
        let source = format!("root {{ text \"{}\" }}", "x".repeat(MAX_SOURCE_BYTES));
        parse(&source).expect_err("over the size limit");
    }

    #[test]
    fn colors_accept_both_lengths() {
        assert_eq!(parse_color("#ffffff"), Some(Rgba::opaque(255, 255, 255)));
        assert_eq!(parse_color("#ffffff0f"), Some(Rgba::new(255, 255, 255, 15)));
        assert_eq!(parse_color("#fff"), None);
        assert_eq!(parse_color("ffffff"), None);
        assert_eq!(parse_color("#gggggg"), None);
    }

    #[test]
    fn now_playing_strip_defaults_to_a_row_with_the_next_track() {
        let p = ok(
            "root {\n  now-playing-strip\n  now-playing-strip direction=\"column\" cover-size=96 show-next=#false next-label=\"Next\"\n}",
        );
        assert!(p.diagnostics.is_empty(), "{:?}", p.diagnostics);
        let root = p.root.expect("root");
        let kids = children_of(&root);
        assert_eq!(
            kids[0].widget,
            Widget::NowPlayingStrip {
                direction: Direction::Row,
                cover_size: 64.0,
                show_next: true,
                next_label: "Up next".to_string(),
            }
        );
        assert_eq!(
            kids[1].widget,
            Widget::NowPlayingStrip {
                direction: Direction::Column,
                cover_size: 96.0,
                show_next: false,
                next_label: "Next".to_string(),
            }
        );
    }

    fn video_of(source: &str) -> (Video, Vec<Diagnostic>) {
        let p = ok(source);
        match &children_of(&p.root.expect("root"))[0].widget {
            Widget::Video(v) => (v.clone(), p.diagnostics),
            other => panic!("expected a video, found {other:?}"),
        }
    }

    #[test]
    fn a_single_video_defaults_to_a_muted_cover_loop() {
        let (v, diagnostics) = video_of(r#"root { video "ghosts.mp4" }"#);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(
            v,
            Video {
                id: 0,
                items: vec!["ghosts.mp4".to_string()],
                fit: Fit::Cover,
                muted: true,
                looping: true,
                shuffle: false,
                wait_for_reflections: false,
                switch_every: None,
            }
        );
    }

    #[test]
    fn a_playlist_takes_arguments_then_items_with_options() {
        let (v, diagnostics) = video_of(
            r#"
            root {
                video "intro.mp4" fit="contain" muted=#false loop=#false shuffle=#true wait-for-reflections=#true {
                    item "clips/bats.mkv"
                    item "clips/fog.webm"
                }
            }
            "#,
        );
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(v.items, ["intro.mp4", "clips/bats.mkv", "clips/fog.webm"]);
        assert_eq!(v.fit, Fit::Contain);
        assert!(!v.muted && !v.looping && v.shuffle && v.wait_for_reflections);
        assert_eq!(v.switch_every, None);
    }

    #[test]
    fn switch_every_is_whole_seconds_with_a_floor() {
        let (v, diagnostics) = video_of(r#"root { video "a.mp4" "b.mp4" switch-every=240 }"#);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        assert_eq!(v.switch_every, Some(240));

        let (v, diagnostics) = video_of(r#"root { video "a.mp4" "b.mp4" switch-every=3 }"#);
        assert_eq!(v.switch_every, None);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    }

    #[test]
    fn video_ids_follow_document_order() {
        let p = ok(r#"root { row { video "a.mp4" }; video "b.mp4"; video "c.mp4" }"#);
        let mut ids = Vec::new();
        fn collect(n: &Node, ids: &mut Vec<u32>) {
            match &n.widget {
                Widget::Video(v) => ids.push(v.id),
                Widget::Container(c) => c.children.iter().for_each(|c| collect(c, ids)),
                _ => {}
            }
        }
        collect(&p.root.expect("root"), &mut ids);
        assert_eq!(ids, [0, 1, 2]);
    }

    #[test]
    fn a_bad_playlist_entry_drops_only_that_clip() {
        let (v, diagnostics) = video_of(
            r#"
            root {
                video {
                    item "../escape.mp4"
                    item "fine.mp4"
                    reel "not-an-item.mp4"
                }
            }
            "#,
        );
        assert_eq!(v.items, ["fine.mp4"]);
        assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
        assert!(diagnostics.iter().all(|d| d.severity == Severity::Error));
    }

    #[test]
    fn a_video_with_nothing_to_play_is_skipped() {
        let p = ok("root {\n  video\n  clock\n}");
        let root = p.root.expect("root");
        assert_eq!(children_of(&root).len(), 1, "the clock survives");
        assert!(p.diagnostics[0].message.contains("at least one file"));
        assert_eq!(p.diagnostics[0].line, 2);
    }

    #[test]
    fn an_oversized_playlist_is_clamped() {
        let items: String = (0..MAX_PLAYLIST + 5)
            .map(|i| format!("item \"{i}.mp4\"\n"))
            .collect();
        let (v, diagnostics) = video_of(&format!("root {{ video {{\n{items}}} }}"));
        assert_eq!(v.items.len(), MAX_PLAYLIST);
        assert_eq!(diagnostics[0].severity, Severity::Warning);
    }

    #[test]
    fn cross_align_space_modes_are_clamped() {
        let p = ok(r#"root { column cross-align="space-between" }"#);
        let root = p.root.expect("root");
        let column = &children_of(&root)[0];
        assert_eq!(column.style.cross_align, Some(Align::Start));
        assert_eq!(p.diagnostics[0].severity, Severity::Warning);
    }
}
