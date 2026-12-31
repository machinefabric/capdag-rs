//! How the terminal interface looks: the uikit's palette, the glyphs lines
//! and marks are drawn with, and what kind of thing a medium is.
//!
//! The palette is FabricLoomUIKit's own (`styles/foundations.scss`), both
//! appearances, so a machine reads the same on the desktop and in a
//! terminal: midnight navy or ice white, with an ice-blue accent; blue for
//! what comes in, green for what goes out, yellow for a warning, red for what
//! is wrong. A terminal that does not draw 24-bit colour is given the nearest
//! of its 256; one told `NO_COLOR` is given none, and everything a colour says
//! is also said by a glyph or a word.

use ratatui::style::{Color, Modifier, Style};

use capdag::MediaUrn;

/// Which of the uikit's two appearances.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appearance {
    Light,
    Dark,
}

/// How many colours the terminal draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    /// 24-bit colour.
    TrueColor,
    /// The xterm 256-colour palette.
    Indexed,
    /// None: `NO_COLOR`, or output that is not a terminal.
    None,
}

impl ColorDepth {
    /// What the environment says the terminal draws. `NO_COLOR` (any value,
    /// per no-color.org) wins; `COLORTERM=truecolor|24bit` is how terminals
    /// announce 24-bit colour.
    pub fn from_environment() -> Self {
        if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
            return ColorDepth::None;
        }
        match std::env::var("COLORTERM").as_deref() {
            Ok("truecolor") | Ok("24bit") => ColorDepth::TrueColor,
            _ => ColorDepth::Indexed,
        }
    }
}

/// Which glyphs lines and marks are drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlyphSet {
    /// Box drawing and geometric shapes.
    Unicode,
    /// Seven-bit ASCII only, for a terminal or font without box drawing.
    Ascii,
}

impl GlyphSet {
    /// What the locale says the terminal can show: UTF-8 unless the locale
    /// names another encoding. An explicit choice (`--glyphs`) overrides it.
    pub fn from_environment() -> Self {
        let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()));
        match locale {
            Some(value) => {
                let upper = value.to_ascii_uppercase();
                if upper.contains("UTF-8") || upper.contains("UTF8") {
                    GlyphSet::Unicode
                } else {
                    // `C`, `POSIX`, or a locale naming another encoding.
                    GlyphSet::Ascii
                }
            }
            // No locale at all: Windows terminals and most macOS ones draw
            // UTF-8 without saying so.
            None => GlyphSet::Unicode,
        }
    }
}

/// A colour of the palette, before the terminal's depth is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// The uikit's tokens in one appearance: `ink_2` is its `--mf-ink-2`.
#[derive(Debug, Clone, Copy)]
struct Palette {
    canvas: Rgb,
    surface: Rgb,
    surface_raised: Rgb,
    surface_muted: Rgb,
    ink: Rgb,
    ink_2: Rgb,
    ink_3: Rgb,
    line: Rgb,
    line_strong: Rgb,
    accent: Rgb,
    accent_soft: Rgb,
    blue: Rgb,
    blue_soft: Rgb,
    green: Rgb,
    green_soft: Rgb,
    amber: Rgb,
    amber_soft: Rgb,
    red: Rgb,
    red_soft: Rgb,
}

const DARK: Palette = Palette {
    canvas: Rgb(0x07, 0x10, 0x22),
    surface: Rgb(0x0b, 0x18, 0x30),
    surface_raised: Rgb(0x11, 0x21, 0x3d),
    surface_muted: Rgb(0x15, 0x27, 0x47),
    ink: Rgb(0xed, 0xf6, 0xff),
    ink_2: Rgb(0xa9, 0xc0, 0xda),
    ink_3: Rgb(0x86, 0xa0, 0xbd),
    line: Rgb(0x21, 0x3a, 0x59),
    line_strong: Rgb(0x35, 0x50, 0x6f),
    accent: Rgb(0xa8, 0xe4, 0xff),
    accent_soft: Rgb(0x14, 0x35, 0x53),
    blue: Rgb(0xaa, 0xb6, 0xff),
    blue_soft: Rgb(0x1f, 0x2a, 0x57),
    green: Rgb(0x7f, 0xe3, 0xc4),
    green_soft: Rgb(0x10, 0x34, 0x3a),
    amber: Rgb(0xec, 0xdf, 0x7c),
    amber_soft: Rgb(0x2f, 0x32, 0x22),
    red: Rgb(0xff, 0xa9, 0xa0),
    red_soft: Rgb(0x40, 0x20, 0x2f),
};

const LIGHT: Palette = Palette {
    canvas: Rgb(0xee, 0xf4, 0xfa),
    surface: Rgb(0xf8, 0xfb, 0xfe),
    surface_raised: Rgb(0xf8, 0xfb, 0xfe),
    surface_muted: Rgb(0xe6, 0xee, 0xf7),
    ink: Rgb(0x0a, 0x1b, 0x36),
    ink_2: Rgb(0x46, 0x60, 0x7f),
    ink_3: Rgb(0x58, 0x71, 0x90),
    line: Rgb(0xcb, 0xd9, 0xe8),
    line_strong: Rgb(0x9d, 0xb1, 0xc8),
    accent: Rgb(0x0b, 0x5a, 0x9c),
    accent_soft: Rgb(0xd5, 0xe6, 0xf5),
    blue: Rgb(0x4a, 0x4f, 0xb8),
    blue_soft: Rgb(0xe4, 0xe5, 0xf8),
    green: Rgb(0x0b, 0x6b, 0x57),
    green_soft: Rgb(0xd6, 0xee, 0xe7),
    amber: Rgb(0x6f, 0x58, 0x00),
    amber_soft: Rgb(0xf3, 0xec, 0xc8),
    red: Rgb(0xb0, 0x28, 0x1f),
    red_soft: Rgb(0xf7, 0xdf, 0xdd),
};

/// What a mark or a line means, which decides its colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tone {
    /// Text that matters most: titles.
    Ink,
    /// Secondary text: subtitles, values.
    Secondary,
    /// Tertiary text and idle lines.
    Muted,
    /// Borders.
    Border,
    /// Strong borders: a step card.
    BorderStrong,
    /// What comes in.
    Source,
    /// What goes out.
    Target,
    /// The system's accent: focus, selection, what is in progress.
    Accent,
    /// A warning; a constant in the source.
    Warning,
    Success,
    Danger,
}

/// The look of everything drawn: palette, depth, glyphs.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub appearance: Appearance,
    pub depth: ColorDepth,
    pub glyphs: GlyphSet,
    palette: Palette,
}

impl Theme {
    pub fn new(appearance: Appearance, depth: ColorDepth, glyphs: GlyphSet) -> Self {
        Self {
            appearance,
            depth,
            glyphs,
            palette: match appearance {
                Appearance::Dark => DARK,
                Appearance::Light => LIGHT,
            },
        }
    }

    fn color(&self, rgb: Rgb) -> Option<Color> {
        match self.depth {
            ColorDepth::TrueColor => Some(Color::Rgb(rgb.0, rgb.1, rgb.2)),
            ColorDepth::Indexed => Some(Color::Indexed(nearest_xterm_256(rgb))),
            ColorDepth::None => None,
        }
    }

    fn tone_rgb(&self, tone: Tone) -> Rgb {
        let p = &self.palette;
        match tone {
            Tone::Ink => p.ink,
            Tone::Secondary => p.ink_2,
            Tone::Muted => p.ink_3,
            Tone::Border => p.line_strong,
            Tone::BorderStrong => p.ink_3,
            Tone::Source => p.blue,
            Tone::Target => p.green,
            Tone::Accent => p.accent,
            Tone::Warning => p.amber,
            Tone::Success => p.green,
            Tone::Danger => p.red,
        }
    }

    /// The foreground of a tone. Without colour, the tones that carry a
    /// state keep a modifier, so a failure is still told from a success.
    pub fn fg(&self, tone: Tone) -> Style {
        match self.color(self.tone_rgb(tone)) {
            Some(color) => Style::default().fg(color),
            None => match tone {
                Tone::Ink | Tone::Danger => Style::default().add_modifier(Modifier::BOLD),
                Tone::Muted | Tone::Border => Style::default().add_modifier(Modifier::DIM),
                Tone::Accent => Style::default().add_modifier(Modifier::REVERSED),
                _ => Style::default(),
            },
        }
    }

    /// The ground the graph is drawn on.
    pub fn canvas(&self) -> Style {
        match self.color(self.palette.canvas) {
            Some(color) => Style::default().bg(color),
            None => Style::default(),
        }
    }

    /// A card's ground.
    pub fn surface(&self, raised: bool) -> Style {
        let rgb = if raised {
            self.palette.surface_raised
        } else {
            self.palette.surface
        };
        match self.color(rgb) {
            Some(color) => Style::default().bg(color),
            None => Style::default(),
        }
    }

    /// The soft ground of a tone: a selected row, a banner.
    pub fn soft(&self, tone: Tone) -> Style {
        let p = &self.palette;
        let rgb = match tone {
            Tone::Source => p.blue_soft,
            Tone::Target | Tone::Success => p.green_soft,
            Tone::Warning => p.amber_soft,
            Tone::Danger => p.red_soft,
            Tone::Accent => p.accent_soft,
            _ => p.surface_muted,
        };
        match self.color(rgb) {
            Some(color) => Style::default().bg(color),
            None => Style::default().add_modifier(Modifier::REVERSED),
        }
    }

    /// The ground of chrome: bars, panels, palettes.
    pub fn chrome(&self) -> Style {
        match self.color(self.palette.surface) {
            Some(color) => Style::default().bg(color).fg(self.color(self.palette.ink).expect("same depth")),
            None => Style::default(),
        }
    }

    /// A thin separator line.
    pub fn rule(&self) -> Style {
        match self.color(self.palette.line) {
            Some(color) => Style::default().fg(color),
            None => Style::default().add_modifier(Modifier::DIM),
        }
    }
}

/// The xterm 256-colour index that looks closest to `rgb`: of the 6×6×6 cube
/// and the 24-step grey ramp. Closest to the eye (OKLab) and not channel by channel,
/// by which a steel blue is given a teal and a green a cyan. The sixteen
/// colours before them are left out, since a terminal draws those as its user
/// set them.
pub fn nearest_xterm_256(rgb: Rgb) -> u8 {
    let wanted = oklab(rgb);
    let distance = |index: u8| -> f64 {
        let given = oklab(xterm_256(index));
        (0..3).map(|i| (given[i] - wanted[i]).powi(2)).sum()
    };
    (16..=255).min_by(|&a, &b| distance(a).total_cmp(&distance(b))).expect("240 colours")
}

/// A colour's channels in linear light, 0 to 1.
fn linear(rgb: Rgb) -> [f64; 3] {
    [rgb.0, rgb.1, rgb.2].map(|v| {
        let v = f64::from(v) / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    })
}

/// A colour as the eye tells colours apart: lightness, green to red, blue to
/// yellow (<https://bottosson.github.io/posts/oklab/>).
fn oklab(rgb: Rgb) -> [f64; 3] {
    let [r, g, b] = linear(rgb);
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    [
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    ]
}

/// The colour xterm draws for `index`, from 16 on.
fn xterm_256(index: u8) -> Rgb {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    if index >= 232 {
        let grey = 8 + 10 * (index - 232);
        return Rgb(grey, grey, grey);
    }
    let cube = usize::from(index - 16);
    Rgb(LEVELS[cube / 36], LEVELS[cube / 6 % 6], LEVELS[cube % 6])
}

/// What kind of thing a medium is — the uikit's classifier
/// (`src/media-kind.js`), read from the parsed URN's tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Image,
    Audio,
    Video,
    Document,
    Text,
    Table,
    Record,
    Numeric,
    Boolean,
    Model,
    Live,
    Urn,
    None,
    Binary,
}

const TEXT_EXTENSIONS: [&str; 8] = ["txt", "md", "rst", "log", "csv", "json", "yaml", "ndjson"];

impl MediaKind {
    /// The kind of `urn`, in the uikit's order of precedence.
    pub fn of(urn: &MediaUrn) -> Self {
        let marker = |tag: &str| urn.has_marker_tag(tag);
        if marker("void") {
            return MediaKind::None;
        }
        if marker("live") {
            return MediaKind::Live;
        }
        if ["cap-urn", "media-urn", "cap-definition", "media-definition"]
            .iter()
            .any(|tag| marker(tag))
        {
            return MediaKind::Urn;
        }
        if ["model-spec", "embeddings", "embedding-vector"].iter().any(|tag| marker(tag)) {
            return MediaKind::Model;
        }
        if marker("audio") {
            return MediaKind::Audio;
        }
        if marker("video") {
            return MediaKind::Video;
        }
        if marker("image") {
            return MediaKind::Image;
        }
        if marker("document") {
            return MediaKind::Document;
        }
        if marker("bool") {
            return MediaKind::Boolean;
        }
        if marker("numeric") || marker("integer") {
            return MediaKind::Numeric;
        }
        // A format or an encoding counts only where the URN guarantees one:
        // `?fmt` and `!enc` say neither.
        let guarantees = |any: &str| urn.conforms_to(&MediaUrn::from_string(any).expect("a media URN"));
        if urn.exact_value("fmt") == Some("csv") || marker("list") {
            return MediaKind::Table;
        }
        if guarantees("media:fmt") || marker("record") {
            return MediaKind::Record;
        }
        if urn
            .exact_value("ext")
            .is_some_and(|ext| TEXT_EXTENSIONS.contains(&ext))
        {
            return MediaKind::Text;
        }
        if guarantees("media:enc") {
            return MediaKind::Text;
        }
        MediaKind::Binary
    }
}

/// A mark a node is drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Media(MediaKind),
    /// A step: a cap.
    Operation,
    /// A map.
    Map,
}

/// One cell's line directions: north, east, south, west.
pub const NORTH: u8 = 0b0001;
pub const EAST: u8 = 0b0010;
pub const SOUTH: u8 = 0b0100;
pub const WEST: u8 = 0b1000;

impl GlyphSet {
    /// The glyph for a cell whose line runs in `directions`. `rounded` turns
    /// a corner into an arc.
    pub fn line(self, directions: u8, rounded: bool) -> char {
        if self == GlyphSet::Ascii {
            return match directions {
                d if d == NORTH | SOUTH || d == NORTH || d == SOUTH => '|',
                d if d == EAST | WEST || d == EAST || d == WEST => '-',
                0 => ' ',
                _ => '+',
            };
        }
        match directions {
            0 => ' ',
            d if d == NORTH | SOUTH => '│',
            d if d == EAST | WEST => '─',
            d if d == NORTH => '╵',
            d if d == SOUTH => '╷',
            d if d == EAST => '╶',
            d if d == WEST => '╴',
            d if d == NORTH | EAST => {
                if rounded { '╰' } else { '└' }
            }
            d if d == EAST | SOUTH => {
                if rounded { '╭' } else { '┌' }
            }
            d if d == SOUTH | WEST => {
                if rounded { '╮' } else { '┐' }
            }
            d if d == WEST | NORTH => {
                if rounded { '╯' } else { '┘' }
            }
            d if d == NORTH | EAST | SOUTH => '├',
            d if d == EAST | SOUTH | WEST => '┬',
            d if d == SOUTH | WEST | NORTH => '┤',
            d if d == WEST | NORTH | EAST => '┴',
            _ => '┼',
        }
    }

    /// The head an edge ends in, entering a node from its left.
    pub fn arrow_right(self) -> char {
        match self {
            GlyphSet::Unicode => '▸',
            GlyphSet::Ascii => '>',
        }
    }

    pub fn icon(self, icon: Icon) -> char {
        if self == GlyphSet::Ascii {
            return match icon {
                Icon::Operation => '*',
                Icon::Map => '%',
                Icon::Media(kind) => match kind {
                    MediaKind::Image => 'i',
                    MediaKind::Audio => 'a',
                    MediaKind::Video => 'v',
                    MediaKind::Document => 'd',
                    MediaKind::Text => 't',
                    MediaKind::Table => '#',
                    MediaKind::Record => 'r',
                    MediaKind::Numeric => 'n',
                    MediaKind::Boolean => 'b',
                    MediaKind::Model => 'm',
                    MediaKind::Live => 'o',
                    MediaKind::Urn => '@',
                    MediaKind::None => '0',
                    MediaKind::Binary => 'x',
                },
            };
        }
        match icon {
            Icon::Operation => '◇',
            Icon::Map => '∀',
            Icon::Media(kind) => match kind {
                MediaKind::Image => '◩',
                MediaKind::Audio => '♫',
                MediaKind::Video => '▣',
                MediaKind::Document => '▤',
                MediaKind::Text => '≡',
                MediaKind::Table => '▦',
                MediaKind::Record => '⁘',
                MediaKind::Numeric => '#',
                MediaKind::Boolean => '◑',
                MediaKind::Model => '◆',
                MediaKind::Live => '◉',
                MediaKind::Urn => '@',
                MediaKind::None => '∅',
                MediaKind::Binary => '▪',
            },
        }
    }

    /// The mark of what cannot be.
    pub fn failed(self) -> char {
        match self {
            GlyphSet::Unicode => '✗',
            GlyphSet::Ascii => 'X',
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TEST13020: a medium's kind follows the uikit's precedence, read from
    // the parsed URN — an audio file with an extension is audio, a CSV is a
    // table though it is text, JSON is a record, a utf-8 text is text, and
    // bytes with no telling tag are binary.
    #[test]
    fn test13020_media_kind_follows_the_uikit_precedence() {
        let kind = |urn: &str| MediaKind::of(&MediaUrn::from_string(urn).expect(urn));
        assert_eq!(kind("media:audio;ext=wav"), MediaKind::Audio);
        assert_eq!(kind("media:document;ext=pdf"), MediaKind::Document);
        assert_eq!(kind("media:enc=utf8;ext=csv;fmt=csv"), MediaKind::Table);
        assert_eq!(kind("media:fmt=json;record"), MediaKind::Record);
        assert_eq!(kind("media:enc=utf8;ext=txt"), MediaKind::Text);
        assert_eq!(kind("media:enc=utf8"), MediaKind::Text);
        assert_eq!(kind("media:audio;live;microphone"), MediaKind::Live);
        assert_eq!(kind("media:void"), MediaKind::None);
        assert_eq!(kind("media:ext=bin"), MediaKind::Binary);
        // A format or an encoding counts only where the URN guarantees one.
        assert_eq!(kind("media:fmt"), MediaKind::Record);
        assert_eq!(kind("media:?fmt;enc=utf8"), MediaKind::Text);
        assert_eq!(kind("media:enc"), MediaKind::Text);
        assert_eq!(kind("media:?enc"), MediaKind::Binary);
        assert_eq!(kind("media:!enc"), MediaKind::Binary);
    }

    // TEST13021: every combination of line directions has a glyph that
    // connects exactly those sides — a junction is never drawn where lines
    // only cross, and a corner is never drawn as a straight line.
    #[test]
    fn test13021_line_glyphs_connect_exactly_their_directions() {
        // The sides each box-drawing glyph connects, read off the glyph.
        let sides = |c: char| -> u8 {
            match c {
                '│' => NORTH | SOUTH,
                '─' => EAST | WEST,
                '╵' => NORTH,
                '╷' => SOUTH,
                '╶' => EAST,
                '╴' => WEST,
                '└' | '╰' => NORTH | EAST,
                '┌' | '╭' => EAST | SOUTH,
                '┐' | '╮' => SOUTH | WEST,
                '┘' | '╯' => WEST | NORTH,
                '├' => NORTH | EAST | SOUTH,
                '┬' => EAST | SOUTH | WEST,
                '┤' => SOUTH | WEST | NORTH,
                '┴' => WEST | NORTH | EAST,
                '┼' => NORTH | EAST | SOUTH | WEST,
                other => panic!("unexpected glyph {other:?}"),
            }
        };
        for directions in 1u8..16 {
            for rounded in [false, true] {
                let glyph = GlyphSet::Unicode.line(directions, rounded);
                assert_eq!(sides(glyph), directions, "directions {directions:04b} drew {glyph:?}");
            }
        }
    }

    // TEST13022: a terminal of 256 colours is given the one that looks nearest.
    // The dark grounds, each a step nearer the eye, stay steps apart; quiet text
    // stays blue, success green and a warning yellow; and a colour the terminal
    // has is itself.
    #[test]
    fn test13022_indexed_colour_is_the_nearest_xterm_entry() {
        for index in [16, 21, 110, 196, 232, 255] {
            assert_eq!(xterm_256(nearest_xterm_256(xterm_256(index))), xterm_256(index));
        }
        let grounds = [DARK.canvas, DARK.surface, DARK.surface_raised].map(nearest_xterm_256);
        assert!(grounds.windows(2).all(|pair| pair[0] < pair[1]), "the dark grounds are steps apart: {grounds:?}");
        let given = |c: Rgb| xterm_256(nearest_xterm_256(c));
        for quiet in [DARK.ink_2, DARK.ink_3, LIGHT.ink_2, LIGHT.ink_3] {
            let Rgb(r, g, b) = given(quiet);
            assert!(b > g && g >= r, "{quiet:?} is still blue: {:?}", given(quiet));
        }
        let Rgb(r, g, b) = given(DARK.green);
        assert!(g > b && g > r, "success is green, not the accent's blue: {:?}", given(DARK.green));
        for warning in [DARK.amber, LIGHT.amber] {
            let Rgb(r, g, b) = given(warning);
            assert!(r > b && g > b, "{warning:?} is still yellow: {:?}", given(warning));
        }
    }

    /// How far apart two colours are in light, as WCAG measures it: 1 to 21.
    fn contrast(a: Rgb, b: Rgb) -> f64 {
        let luminance = |c: Rgb| {
            let [r, g, b] = linear(c);
            0.2126 * r + 0.7152 * g + 0.0722 * b
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    // TEST13023: what is written can be read, in both appearances and at both
    // depths: every tone text is set in stands at least 3 to 1 off every ground
    // it is drawn on, and the titles 7 to 1.
    #[test]
    fn test13023_every_tone_is_read_on_every_ground() {
        const TONES: [Tone; 9] = [
            Tone::Ink,
            Tone::Secondary,
            Tone::Muted,
            Tone::Source,
            Tone::Target,
            Tone::Accent,
            Tone::Warning,
            Tone::Success,
            Tone::Danger,
        ];
        let drawn = |color: Option<Color>| match color.expect("a colour") {
            Color::Rgb(r, g, b) => Rgb(r, g, b),
            Color::Indexed(index) => xterm_256(index),
            other => panic!("{other:?} is neither depth's"),
        };
        for appearance in [Appearance::Light, Appearance::Dark] {
            for depth in [ColorDepth::TrueColor, ColorDepth::Indexed] {
                let theme = Theme::new(appearance, depth, GlyphSet::Unicode);
                for tone in TONES {
                    let text = drawn(theme.fg(tone).fg);
                    for ground in [theme.canvas(), theme.surface(false), theme.surface(true), theme.chrome(), theme.soft(tone)] {
                        let apart = contrast(text, drawn(ground.bg));
                        let least = if tone == Tone::Ink { 7.0 } else { 3.0 };
                        assert!(apart >= least, "{appearance:?} {depth:?} {tone:?} on {:?}: {apart:.2}", ground.bg);
                    }
                }
            }
        }
    }

    // TEST13024: a theme draws in its own appearance: each has the canvas, the
    // ink and the accent of its palette, and none of the other's.
    #[test]
    fn test13024_each_appearance_draws_its_own_palette() {
        let rgb = |c: Rgb| Some(Color::Rgb(c.0, c.1, c.2));
        for (appearance, own, other) in [(Appearance::Light, LIGHT, DARK), (Appearance::Dark, DARK, LIGHT)] {
            let theme = Theme::new(appearance, ColorDepth::TrueColor, GlyphSet::Unicode);
            assert_eq!(theme.canvas().bg, rgb(own.canvas));
            assert_eq!(theme.chrome().fg, rgb(own.ink));
            assert_eq!(theme.fg(Tone::Accent).fg, rgb(own.accent));
            assert_ne!(theme.canvas().bg, rgb(other.canvas));
        }
    }
}
