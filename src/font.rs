//! Font rendering on top of FreeType.
//!
//! Loads a system TrueType/OpenType font and renders anti-aliased text with
//! alpha blending onto the pixel buffer. Glyph rasterization and metrics come
//! from FreeType; this module owns font discovery, layout, and the blit.

use core::cell::RefCell;
use core::ops::Range;

use crate::platform::arena::ArrayVec;
use crate::platform::error::{Error, Result};
use crate::platform::freetype;
use crate::platform::fs::ScanPath;
use crate::platform::paged::PagedVec;
use crate::platform::syscall::{DT_DIR, DT_LNK, DT_REG, ENOENT};
use crate::platform::{env, fs};
use crate::{cache, fontpath, shm};

/// Font sizes for UI elements.
pub const INPUT_SIZE: f32 = 20.0;
pub const NAME_SIZE: f32 = 16.0;
pub const SUBTITLE_SIZE: f32 = 14.0;

/// Slots in the glyph cache. The launcher's repertoire is the characters of a
/// few dozen application names at three sizes, so a direct-mapped table this
/// size collides rarely and a collision only costs a re-rasterization.
const GLYPH_SLOTS: usize = 512;

/// Coverage bytes held for all cached glyphs together. At the sizes drawn here
/// a glyph's ink is a few hundred bytes, so this holds the whole working set
/// several times over. A glyph evicted from its slot leaves its ink behind, so
/// the arena does fill eventually, and then the cache starts over empty.
const INK_CAP: usize = 256 * 1024;

// A cache that has just started over can take any glyph.
const _: () = assert!(freetype::GLYPH_MAX <= INK_CAP);

/// A glyph that has been rasterized once: its metrics, and where its coverage
/// sits in the ink arena.
#[derive(Clone, Copy)]
struct Cached {
    ch: char,
    /// The pixel size it was rasterized at. Part of the key: the same character
    /// at two sizes is two glyphs.
    px: u32,
    left: i32,
    top: i32,
    width: usize,
    rows: usize,
    advance: f32,
    ink_at: usize,
    ink_len: usize,
}

/// Rasterized glyphs, kept until the ink arena fills.
///
/// Rasterizing means decomposing an outline and filling scanlines, and every
/// frame drew the same handful of characters afresh. A launcher opens, shows a
/// few names, and closes, so its glyph repertoire is tiny and fixed: the cache
/// fills during the first frame and every frame after it is hits.
///
/// Measurement reads the same entries as drawing, which is the point of putting
/// the advance in the cache rather than beside it. If the caret asked FreeType
/// for an advance while the blit used a cached one, the two could disagree, and
/// the caret would drift away from the text it is supposed to sit in.
struct GlyphCache {
    slots: [Option<Cached>; GLYPH_SLOTS],
    ink: PagedVec<u8, INK_CAP>,
}

impl GlyphCache {
    fn new() -> Result<Self> {
        Ok(Self {
            slots: [None; GLYPH_SLOTS],
            ink: PagedVec::new()?,
        })
    }

    /// Which slot a glyph belongs in. Characters used together (a run of ASCII)
    /// have to land in different slots, so the size is folded in with an odd
    /// multiplier rather than added.
    fn slot(ch: char, px: u32) -> usize {
        let key = (ch as u32)
            .wrapping_mul(31)
            .wrapping_add(px.wrapping_mul(2_654_435_761));
        (key as usize) % GLYPH_SLOTS
    }

    /// The cached glyph, rasterizing it first if this is its first sighting.
    /// None when the face cannot produce it.
    fn get(&mut self, face: &freetype::Face, ch: char, px: u32) -> Option<Cached> {
        let slot = Self::slot(ch, px);
        if let Some(hit) = self.slots[slot]
            && hit.ch == ch
            && hit.px == px
        {
            return Some(hit);
        }

        // A miss, or another glyph sitting in this slot. Rasterize, and take the
        // slot over: two characters that collide here are rare, and the loser is
        // simply rasterized again next time it is drawn.
        face.set_pixel_size(px).ok()?;
        let glyph = face.rasterize(ch);

        // Nothing records which ink an evicted glyph left behind, so a full
        // arena is cleared whole. Every caller is done with the glyph it got
        // before asking for the next, so no live glyph points into it.
        if self.ink.remaining() < glyph.coverage.len() {
            self.slots = [None; GLYPH_SLOTS];
            self.ink.clear();
        }
        let ink_at = self.ink.len();
        self.ink.extend_from_slice(&glyph.coverage).ok()?;

        let cached = Cached {
            ch,
            px,
            left: glyph.left,
            top: glyph.top,
            width: glyph.width,
            rows: glyph.rows,
            advance: glyph.advance,
            ink_at,
            ink_len: glyph.coverage.len(),
        };
        self.slots[slot] = Some(cached);
        Some(cached)
    }

    fn coverage(&self, g: &Cached) -> &[u8] {
        &self.ink[g.ink_at..g.ink_at + g.ink_len]
    }
}

/// Loaded font for text rendering.
pub struct Font {
    face: freetype::Face,
    /// Rasterized glyphs. Behind a cell because drawing takes the font by shared
    /// reference: filling the cache is not a change anyone can observe.
    cache: RefCell<GlyphCache>,
}

/// Preferred font filenames, most wanted first. A file's position here is its
/// rank, and the best-ranked one found anywhere is the one loaded.
const PREFERRED_FONTS: [&str; 12] = [
    "DejaVuSans.ttf",
    "NotoSans-Regular.ttf",
    "LiberationSans-Regular.ttf",
    "Inter-Regular.ttf",
    "Inter-Regular.otf",
    "Cantarell-Regular.otf",
    "Cantarell-VF.otf",
    "Ubuntu-R.ttf",
    "Roboto-Regular.ttf",
    "SourceSans3-Regular.otf",
    "SourceSansPro-Regular.otf",
    "SourceSansPro-Regular.ttf",
];

/// The fixed roots. Those that depend on the environment are added by font_roots.
const FONT_DIRS: [&str; 2] = ["/usr/share/fonts", "/usr/local/share/fonts"];

/// The host's font trees, bound into every Flatpak sandbox whatever its
/// permissions. The second is the user's own, so HOME is not walked beside it.
const HOST_FONT_DIRS: [&str; 2] = ["/run/host/fonts", "/run/host/user-fonts"];

/// The two system directories, plus either the user's own tree or the host's
/// two. The cases never both apply.
const MAX_FONT_ROOTS: usize = 4;

/// Paths kept per preferred name. The same name turns up under more than one
/// root, and distributions ship one font under two paths, so a name keeps a few
/// candidates: whether a file actually loads is not known until FreeType is
/// handed it, and the ones behind it have to still be there when it does not.
const PATHS_PER_NAME: usize = 3;

/// The paths found for each preferred name, indexed by that name's rank. A name
/// has its own slots, so no amount of one font crowds out another, and within a
/// slot the paths sit in the order the directories were walked.
type FontHits = [ArrayVec<ScanPath, PATHS_PER_NAME>; PREFERRED_FONTS.len()];

/// The trees to walk, highest priority first. Inside a Flatpak sandbox
/// /usr/share/fonts holds the runtime's own few fonts, so the host's go first
/// and the launcher renders in the session's face.
fn font_roots(in_flatpak: bool, home: Option<&str>) -> ArrayVec<ScanPath, MAX_FONT_ROOTS> {
    let mut roots: ArrayVec<ScanPath, MAX_FONT_ROOTS> = ArrayVec::new();
    let mut push = |dir: &str| {
        let mut path = ScanPath::new();
        if path.push_str(dir).is_ok() {
            let _ = roots.push(path);
        }
    };
    if in_flatpak {
        for dir in HOST_FONT_DIRS {
            push(dir);
        }
    }
    for dir in FONT_DIRS {
        push(dir);
    }
    // Inside a sandbox the user's tree is /run/host/user-fonts, walked above.
    if !in_flatpak && let Some(user_fonts) = home.and_then(|h| fs::join(h, ".local/share/fonts")) {
        let _ = roots.push(user_fonts);
    }
    roots
}

/// What becomes of text wider than its box.
#[derive(Clone, Copy)]
pub enum Overflow {
    /// It ends at the last glyph that fits whole.
    Stop,
    /// It is drawn this many pixels to the left, and glyphs are cut at the
    /// edges of the box.
    Scroll(u32),
}

impl Font {
    /// Load the best available system font.
    pub fn load() -> Result<Self> {
        let roots = font_roots(env::in_flatpak(), env::var("HOME"));
        Self::load_from(&roots, cache::path_of("font.bin").as_deref())
    }

    /// Load the best font under roots: the one the record names while nothing it
    /// depends on has changed, and otherwise the one a walk finds.
    fn load_from(roots: &[ScanPath], record: Option<&str>) -> Result<Self> {
        let start = fontpath::Fingerprint::new(&PREFERRED_FONTS, roots);
        let recorded = record
            .and_then(|r| fontpath::recall(r, start))
            .and_then(|path| load_face(&path).ok());
        Self::new(match recorded {
            Some(face) => face,
            None => walk(roots, start, record)?,
        })
    }

    /// Load the font at a path, for the tests that draw with the fixture font.
    #[cfg(test)]
    pub(crate) fn from_path(path: &str) -> Result<Self> {
        Self::new(load_face(path)?)
    }

    fn new(face: freetype::Face) -> Result<Self> {
        Ok(Self {
            face,
            cache: RefCell::new(GlyphCache::new()?),
        })
    }

    /// Render text onto a pixel buffer with alpha blending.
    /// y is the top of the text line. Returns the rendered width in pixels.
    #[allow(clippy::too_many_arguments)]
    pub fn render_text(
        &self,
        pixels: &mut [u32],
        buf_width: u32,
        buf_height: u32,
        x: u32,
        y: u32,
        text: &str,
        color: u32,
        max_width: u32,
        size: f32,
        overflow: Overflow,
    ) -> u32 {
        let px = pixel_size(size);
        // load_face validated every UI size, so this cannot fail for the sizes
        // the caller passes; the same holds at the other set_pixel_size sites.
        let _ = self.face.set_pixel_size(px);
        let (ascent, _descent) = self.face.line_metrics();

        let scroll = match overflow {
            Overflow::Stop => 0,
            Overflow::Scroll(scroll) => scroll,
        };
        // Unscrolled, the first glyph may reach a little left of its origin.
        let clip_left = if scroll > 0 { x as i32 } else { 0 };
        let clip = clip_left..(x + max_width) as i32;

        // The pen runs over the unscrolled text, so every glyph lands on the
        // same whole pixel relative to the others however far it is scrolled.
        let baseline_y = y as f32 + ascent;
        let mut cursor_x = x as f32;
        let max_x = (x + max_width + scroll) as f32;

        let mut cache = self.cache.borrow_mut();
        for ch in text.chars() {
            let Some(glyph) = cache.get(&self.face, ch, px) else {
                continue;
            };

            let past_the_end = match overflow {
                Overflow::Stop => cursor_x + glyph.advance > max_x,
                Overflow::Scroll(_) => cursor_x >= max_x,
            };
            if past_the_end {
                break;
            }

            let gx = cursor_x as i32 - scroll as i32 + glyph.left;
            let gy = baseline_y as i32 - glyph.top;

            // Clip to the text box: a glyph can fit by advance yet have ink
            // (italics, overhangs) reaching past it, which would bleed out.
            blit_coverage(
                pixels,
                buf_width,
                buf_height,
                &clip,
                gx,
                gy,
                cache.coverage(&glyph),
                glyph.width,
                glyph.rows,
                color,
            );

            cursor_x += glyph.advance;
        }

        (cursor_x - x as f32) as u32
    }

    /// The pen advance of a character, from the same cache the blit draws from.
    fn advance(&self, ch: char, px: u32) -> f32 {
        self.cache
            .borrow_mut()
            .get(&self.face, ch, px)
            .map(|g| g.advance)
            .unwrap_or(0.0)
    }

    /// Visual text height (ascent to descent) for a given font size.
    pub fn text_height(&self, size: f32) -> f32 {
        let _ = self.face.set_pixel_size(pixel_size(size));
        let (ascent, descent) = self.face.line_metrics();
        ascent - descent
    }

    /// Pixel x position of the caret at a given char offset.
    pub fn x_at_char_offset(&self, text: &str, char_offset: usize, size: f32) -> f32 {
        let px = pixel_size(size);
        text.chars()
            .take(char_offset)
            .map(|ch| self.advance(ch, px))
            .sum()
    }

    /// Find the char offset closest to a pixel x position (for mouse hit-testing).
    pub fn char_offset_at_x(&self, text: &str, x: f32, size: f32) -> usize {
        let px = pixel_size(size);
        let mut acc = 0.0f32;
        for (i, ch) in text.chars().enumerate() {
            let advance = self.advance(ch, px);
            if x < acc + advance / 2.0 {
                return i;
            }
            acc += advance;
        }
        text.chars().count()
    }
}

/// Map a UI font size to a FreeType pixel size. The sizes here are whole
/// numbers, so the half-up cast is an exact rounding; clamp to at least 1.
fn pixel_size(size: f32) -> u32 {
    let rounded = (size + 0.5) as u32;
    rounded.max(1)
}

/// Blit a coverage bitmap onto the pixel buffer with alpha blending.
#[allow(clippy::too_many_arguments)]
fn blit_coverage(
    pixels: &mut [u32],
    buf_width: u32,
    buf_height: u32,
    clip: &Range<i32>,
    gx: i32,
    gy: i32,
    bitmap: &[u8],
    glyph_width: usize,
    glyph_height: usize,
    color: u32,
) {
    // The coverage is one byte per pixel, row-major and tightly packed. A glyph
    // too large to rasterize has its size and no coverage, and draws nothing.
    if glyph_width == 0 || glyph_height == 0 || bitmap.len() < glyph_width * glyph_height {
        return;
    }

    // Most of a glyph is fully covered; an opaque color needs no blend there.
    let opaque = color >> 24 == 0xFF;

    // Clip once for the whole glyph rather than testing every pixel against
    // four bounds. What is left is the rectangle of the glyph that lands inside
    // the buffer and inside the text box, and every pixel in it is in range.
    let left = clip.start.max(0);
    let right = clip.end.min(buf_width as i32);
    let col_start = (left - gx).max(0) as usize;
    let col_end = ((right - gx).max(0) as usize).min(glyph_width);
    let row_start = (-gy).max(0) as usize;
    let row_end = ((buf_height as i32 - gy).max(0) as usize).min(glyph_height);
    if col_start >= col_end || row_start >= row_end {
        return;
    }

    for row in row_start..row_end {
        let coverage_row = &bitmap[row * glyph_width + col_start..row * glyph_width + col_end];
        let line = (gy + row as i32) as usize * buf_width as usize;
        let left = line + (gx + col_start as i32) as usize;

        for (i, &coverage) in coverage_row.iter().enumerate() {
            if coverage == 0 {
                continue;
            }
            let offset = left + i;
            pixels[offset] = if coverage == u8::MAX && opaque {
                color
            } else {
                shm::blend(pixels[offset], color, coverage)
            };
        }
    }
}

/// Walk the roots for the best font and record which one it was. Out of line
/// because its frame is large, and a function's whole frame is paged in on
/// entry: a start the record answers does not pay for it.
#[inline(never)]
fn walk(
    roots: &[ScanPath],
    start: fontpath::Fingerprint,
    record: Option<&str>,
) -> Result<freetype::Face> {
    // Each directory tree is walked once, checking every file against the
    // whole preference list. A font tree runs to hundreds of files across
    // dozens of subdirectories, so walking it per name is the expensive way
    // to ask the same question.
    //
    // The walk does not stop at the first top choice. Whether a file is a
    // font this can render is only known once FreeType has parsed it and
    // every UI size has been set on it, which happens below; a corrupt or
    // bitmap-only DejaVuSans.ttf must leave the fallbacks still collected.
    let mut hits: FontHits = core::array::from_fn(|_| ArrayVec::new());
    let mut walk = fontpath::Walk::new(start);
    for dir in roots {
        collect_fonts(dir, &mut hits, &mut walk);
    }

    // Preference order, and within a name the order the roots were walked.
    // A file that does not load falls through to the next candidate, so one
    // broken font cannot leave the launcher with none.
    for (passed_over, path) in hits.iter().flat_map(|slot| slot.iter()).enumerate() {
        if let Ok(face) = load_face(path) {
            // Repairing a broken file in place changes no directory, so a
            // choice made by passing one over is not recorded. A record that
            // cannot be written costs the next start a walk, nothing more.
            if passed_over == 0
                && let Some(record) = record
            {
                let _ = walk.save(record, path);
            }
            return Ok(face);
        }
    }

    Err(Error::msg(
        "no suitable system font found (install dejavu, noto, or liberation fonts)",
    ))
}

/// Open a font file and confirm it can be drawn at every UI size. The layout and
/// render paths set the size but cannot surface a failure, so a face that
/// rejects one (a bitmap strike font missing it) is refused here.
fn load_face(path: &str) -> Result<freetype::Face> {
    // Opening a named pipe waits for a writer, which would hang the start.
    if !fs::is_file(path) {
        return Err(Error::msg("font is not a regular file"));
    }
    let face = freetype::Face::open(path)?;
    for size in [INPUT_SIZE, NAME_SIZE, SUBTITLE_SIZE] {
        face.set_pixel_size(pixel_size(size))?;
    }
    Ok(face)
}

/// Walk a directory tree, recording every preferred name it holds against that
/// name's rank. A symlinked directory is not descended into, which breaks any
/// symlink cycle. A name whose slots are already full keeps the paths it has,
/// which are the ones found earliest and so in the highest-priority root. Every
/// directory is taken down in walk, along with whether it could be listed.
fn collect_fonts(dir: &str, hits: &mut FontHits, walk: &mut fontpath::Walk) {
    walk.visit(dir);
    let listed = fs::ReadDir::open(dir).and_then(|mut rd| {
        rd.for_each(|name, d_type| {
            let Some(path) = fs::join(dir, name) else {
                return;
            };
            let is_directory = match d_type {
                DT_DIR => true,
                DT_REG | DT_LNK => false,
                _ => fs::is_dir_nofollow(&path),
            };
            if is_directory {
                collect_fonts(&path, hits, walk);
            } else if let Some(rank) = PREFERRED_FONTS.iter().position(|f| *f == name) {
                let _ = hits[rank].push(path);
            }
        })
    });
    // A missing root holds no fonts, which is an answer. Any other failure
    // leaves fonts unseen.
    if listed.is_err_and(|e| e != Error::from_errno(ENOENT)) {
        walk.unlisted();
    }
}

#[cfg(test)]
mod tests {
    use crate::font::*;

    const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/test-font.ttf");

    fn load_fixture_font() -> Font {
        Font::from_path(FIXTURE).expect("load fixture font")
    }

    /// The preference list is a ranking, not a search order. One walk of the
    /// tree checks every file against the whole list, so the top choice wins
    /// however deep it sits and a lesser name at the root does not shadow it.
    #[test]
    fn font_discovery_ranks_by_preference_not_by_depth() {
        let base = format!(
            "{}/bnk_fonts_{}",
            std::env::temp_dir().display(),
            std::process::id()
        );
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(format!("{base}/sys/vendor/opentype")).expect("dirs");
        std::fs::create_dir_all(format!("{base}/user")).expect("dirs");
        let last = PREFERRED_FONTS[PREFERRED_FONTS.len() - 1];
        // The top choice sits two levels down in the first root; the last choice
        // has a root of its own, walked second. Splitting them across roots is
        // what makes the second assertion independent of the order getdents
        // happens to return names in. Only the filenames matter to the walk, so
        // these need no font bytes.
        std::fs::write(
            format!("{base}/sys/vendor/opentype/{}", PREFERRED_FONTS[0]),
            b"",
        )
        .expect("write first choice");
        std::fs::write(format!("{base}/user/{last}"), b"").expect("write last choice");

        let mut hits: FontHits = core::array::from_fn(|_| ArrayVec::new());
        let mut walk = fontpath::Walk::new(fontpath::Fingerprint::new(&[], &[]));
        collect_fonts(&format!("{base}/sys"), &mut hits, &mut walk);
        collect_fonts(&format!("{base}/user"), &mut hits, &mut walk);
        assert!(
            hits[0]
                .first()
                .is_some_and(|p| p.ends_with(PREFERRED_FONTS[0])),
            "the top choice should be found two directories down"
        );
        // Finding the top choice must not end the walk: the lesser name in the
        // next root is still recorded, because whether the top choice actually
        // loads is not known until FreeType has been handed it.
        assert!(
            hits[PREFERRED_FONTS.len() - 1]
                .first()
                .is_some_and(|p| p.ends_with(last)),
            "a later root should still be collected behind the top choice"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Font roots of a test's own, and the record a load of them keeps.
    struct Tree {
        base: String,
        roots: Vec<ScanPath>,
        record: String,
    }

    impl Tree {
        /// Two roots, sys walked before user. Only sys exists, with one
        /// directory inside.
        fn new(tag: &str) -> Self {
            let base = format!(
                "{}/bnk_fonts_{tag}_{}",
                std::env::temp_dir().display(),
                std::process::id()
            );
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(format!("{base}/sys/vendor")).expect("dirs");
            let roots = ["sys", "user"]
                .map(|root| fs::join(&base, root).expect("root"))
                .to_vec();
            let record = format!("{base}/cache/font.bin");
            Self {
                base,
                roots,
                record,
            }
        }

        fn path(&self, name: &str) -> String {
            format!("{}/{name}", self.base)
        }

        /// Put a font that loads at a path under the base.
        fn font(&self, name: &str) -> String {
            let path = self.path(name);
            std::fs::copy(FIXTURE, &path).expect("copy fixture");
            path
        }

        fn load(&self) -> Result<Font> {
            Font::load_from(&self.roots, Some(&self.record))
        }

        /// The font a start would take from the record without a walk.
        fn recorded(&self) -> Option<String> {
            let start = fontpath::Fingerprint::new(&PREFERRED_FONTS, &self.roots);
            fontpath::recall(&self.record, start).map(|p| p.as_str().to_string())
        }

        /// Wait until a change is certain to carry a later time than what is
        /// already there. Some kernels stamp files from a clock that moves only
        /// every few milliseconds.
        fn let_the_clock_move(&self) {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// A broken top choice must not cost the launcher its font. The first
    /// candidate here is a file that is not a font at all; loading has to fall
    /// through to the real one behind it. The choice is not recorded: repairing
    /// the first one in place changes no directory, and it is the one to use
    /// from then on.
    #[test]
    fn a_top_choice_that_does_not_load_falls_through_to_the_next() {
        let tree = Tree::new("broken");
        let top = tree.path(&format!("sys/{}", PREFERRED_FONTS[0]));
        std::fs::write(&top, b"not a font").expect("write broken");
        // In the root walked second, so a walk that stopped at the top choice
        // would never reach it.
        std::fs::create_dir(tree.path("user")).expect("dir");
        tree.font(&format!("user/{}", PREFERRED_FONTS[1]));

        tree.load().expect("the font behind the broken one");
        assert_eq!(tree.recorded(), None);

        tree.font(&format!("sys/{}", PREFERRED_FONTS[0]));
        tree.load().expect("the repaired font");
        assert_eq!(tree.recorded(), Some(top));
    }

    /// Opening a named pipe waits for a writer that never comes, so one under a
    /// preferred name has to be passed over unopened. The load runs on a thread
    /// of its own, so a hang fails the test instead of stopping the suite.
    #[test]
    fn a_named_pipe_is_passed_over() {
        let tree = Tree::new("pipe");
        let pipe = tree.path(&format!("sys/{}", PREFERRED_FONTS[0]));
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.expect("run mkfifo").success());
        tree.font(&format!("sys/{}", PREFERRED_FONTS[1]));

        let (roots, record) = (tree.roots.clone(), tree.record.clone());
        let (done, loaded) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(Font::load_from(&roots, Some(&record)).is_ok()));
        let loaded = loaded.recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(loaded, Ok(true), "the font behind the pipe");
    }

    /// The record alone is enough to load a font. The one it names here sits
    /// outside the roots, where no walk would find it.
    #[test]
    fn a_load_takes_the_recorded_font_without_a_walk() {
        let tree = Tree::new("recorded");
        assert!(tree.load().is_err(), "there is no font to walk to");

        let mut walk =
            fontpath::Walk::new(fontpath::Fingerprint::new(&PREFERRED_FONTS, &tree.roots));
        for dir in ["sys", "sys/vendor", "user"] {
            walk.visit(&tree.path(dir));
        }
        walk.save(&tree.record, FIXTURE).expect("save");
        tree.load().expect("the recorded font");
    }

    /// Whatever changes which font a walk would choose has to reach the next
    /// load, wherever in the trees it happens.
    #[test]
    fn a_change_to_any_font_directory_is_noticed() {
        let tree = Tree::new("changes");
        let mut expected = tree.font(&format!("sys/vendor/{}", PREFERRED_FONTS[5]));
        let settle = |expected: &str, what: &str| {
            assert_eq!(tree.recorded(), None, "{what} went unnoticed");
            tree.load().expect(what);
            assert_eq!(tree.recorded().as_deref(), Some(expected), "{what}");
            tree.let_the_clock_move();
        };
        settle(&expected, "the first load");

        // The directory holds as many names as before, so its size can stay put.
        let renamed = tree.path(&format!("sys/vendor/{}", PREFERRED_FONTS[4]));
        std::fs::rename(&expected, &renamed).expect("rename");
        expected = renamed;
        settle(&expected, "a font being renamed");

        expected = tree.font(&format!("sys/vendor/{}", PREFERRED_FONTS[3]));
        settle(&expected, "a font in a directory below a root");

        std::fs::create_dir(tree.path("sys/new")).expect("dir");
        expected = tree.font(&format!("sys/new/{}", PREFERRED_FONTS[2]));
        settle(&expected, "a font in a new directory");

        std::fs::create_dir(tree.path("user")).expect("dir");
        expected = tree.font(&format!("user/{}", PREFERRED_FONTS[1]));
        settle(&expected, "a font in a root that did not exist");

        std::fs::remove_file(&expected).expect("remove");
        expected = tree.path(&format!("sys/new/{}", PREFERRED_FONTS[2]));
        settle(&expected, "the chosen font being removed");

        std::fs::remove_dir_all(tree.path("sys/new")).expect("remove dir");
        expected = tree.path(&format!("sys/vendor/{}", PREFERRED_FONTS[3]));
        settle(&expected, "the chosen font's directory being removed");
    }

    /// A record answers for the roots and the preference list it was made with.
    #[test]
    fn a_record_for_other_roots_or_names_is_not_used() {
        let tree = Tree::new("other");
        tree.font(&format!("sys/{}", PREFERRED_FONTS[1]));
        tree.load().expect("load");
        assert!(tree.recorded().is_some());

        let recall = |names: &[&str], roots: &[ScanPath]| {
            fontpath::recall(&tree.record, fontpath::Fingerprint::new(names, roots))
        };
        assert!(recall(&PREFERRED_FONTS, &tree.roots[..1]).is_none());
        assert!(recall(&PREFERRED_FONTS[1..], &tree.roots).is_none());
    }

    /// The recorded font can go bad without any directory changing.
    #[test]
    fn a_recorded_font_that_stops_loading_is_passed_over() {
        let tree = Tree::new("overwritten");
        let top = tree.font(&format!("sys/{}", PREFERRED_FONTS[0]));
        tree.font(&format!("sys/{}", PREFERRED_FONTS[1]));
        tree.load().expect("load");

        std::fs::write(&top, b"not a font").expect("overwrite in place");
        assert_eq!(tree.recorded(), Some(top), "no directory changed");
        tree.load().expect("the font behind it");
    }

    /// A damaged record is no answer, whichever byte the damage is in.
    #[test]
    fn a_damaged_record_is_not_used() {
        let tree = Tree::new("damaged");
        let font = tree.font(&format!("sys/{}", PREFERRED_FONTS[0]));
        tree.load().expect("load");
        let good = std::fs::read(&tree.record).expect("read record");

        // The last byte only ends the last path, which is whole without it.
        for len in 0..good.len() - 1 {
            std::fs::write(&tree.record, &good[..len]).expect("write");
            assert_eq!(tree.recorded(), None, "cut to {len} bytes");
        }
        for at in 0..good.len() {
            let mut bad = good.clone();
            bad[at] ^= 1;
            std::fs::write(&tree.record, &bad).expect("write");
            assert_eq!(tree.recorded(), None, "damaged at byte {at}");
        }
        std::fs::write(&tree.record, &good).expect("write");
        assert_eq!(tree.recorded(), Some(font));
    }

    /// A directory that cannot be listed now may be listed next time without
    /// having changed, so a choice made without it is not recorded.
    #[test]
    fn a_walk_past_a_directory_it_could_not_list_is_not_recorded() {
        use std::os::unix::fs::PermissionsExt;
        let tree = Tree::new("locked");
        tree.font(&format!("sys/{}", PREFERRED_FONTS[1]));
        tree.font(&format!("sys/vendor/{}", PREFERRED_FONTS[0]));
        let vendor = tree.path("sys/vendor");
        let set_mode = |mode| {
            std::fs::set_permissions(&vendor, std::fs::Permissions::from_mode(mode)).expect("chmod")
        };

        set_mode(0o000);
        // Root lists any directory, and then there is nothing to test.
        let locked = std::fs::read_dir(&vendor).is_err();
        let loaded = tree.load();
        let recorded = tree.recorded();
        set_mode(0o755);
        loaded.expect("the font that can be reached");
        assert!(!locked || recorded.is_none(), "recorded {recorded:?}");
    }

    /// A record that left directories out would not notice a change to them.
    #[test]
    fn a_walk_through_too_many_directories_is_not_recorded() {
        let tree = Tree::new("many");
        tree.font(&format!("sys/{}", PREFERRED_FONTS[0]));
        for i in 0..100 {
            let name = format!("sys/{i:0>200}");
            std::fs::create_dir(tree.path(&name)).expect("dir");
        }
        tree.load().expect("load");
        assert!(!std::path::Path::new(&tree.record).exists());
    }

    #[test]
    fn text_height_is_positive() {
        let font = load_fixture_font();
        assert!(font.text_height(INPUT_SIZE) > 0.0);
    }

    #[test]
    fn cursor_x_grows_with_offset() {
        let font = load_fixture_font();
        let text = "Settings";
        let mut last = -1.0;
        for offset in 0..=text.chars().count() {
            let x = font.x_at_char_offset(text, offset, INPUT_SIZE);
            assert!(x > last, "x at offset {offset} should grow ({x} <= {last})");
            last = x;
        }
    }

    #[test]
    fn char_offset_round_trips_to_ends() {
        let font = load_fixture_font();
        let text = "Files";
        let count = text.chars().count();
        assert_eq!(font.char_offset_at_x(text, -5.0, INPUT_SIZE), 0);
        let full = font.x_at_char_offset(text, count, INPUT_SIZE);
        assert_eq!(font.char_offset_at_x(text, full + 50.0, INPUT_SIZE), count);
    }

    /// Two glyphs that share a cache slot evict each other on every draw, and
    /// each one stores its ink again when it comes back. Redrawing them until
    /// that has filled the arena twice over must leave the cache still able to
    /// draw a glyph it has never seen, one with more ink than either of them.
    #[test]
    fn glyphs_that_share_a_slot_never_run_the_cache_out_of_ink() {
        let font = load_fixture_font();
        let ink = |ch: char, size: f32| {
            font.face.set_pixel_size(pixel_size(size)).expect("size");
            font.face.rasterize(ch).coverage.len()
        };

        // The cache's own slot function picks the pair, so the test follows it
        // if the hash changes.
        let sizes = [INPUT_SIZE, NAME_SIZE, SUBTITLE_SIZE];
        let mut pair = None;
        'search: for &size_a in &sizes {
            for &size_b in sizes.iter().filter(|&&s| s != size_a) {
                for a in ' '..='~' {
                    for b in ' '..='~' {
                        let shared = GlyphCache::slot(a, pixel_size(size_a))
                            == GlyphCache::slot(b, pixel_size(size_b));
                        if shared && ink(a, size_a) + ink(b, size_b) > 0 {
                            pair = Some(((a, size_a), (b, size_b)));
                            break 'search;
                        }
                    }
                }
            }
        }
        let ((a, size_a), (b, size_b)) = pair.expect("two printable glyphs share a slot");
        let per_round = ink(a, size_a) + ink(b, size_b);
        let (fresh, fresh_size) = ('@', INPUT_SIZE);
        assert!(ink(fresh, fresh_size) > ink(a, size_a).max(ink(b, size_b)));

        let (w, h) = (64u32, 40u32);
        let mut scratch = vec![0u32; (w * h) as usize];
        for _ in 0..2 * (INK_CAP / per_round + 1) {
            for (ch, size) in [(a, size_a), (b, size_b)] {
                font.render_text(
                    &mut scratch,
                    w,
                    h,
                    0,
                    0,
                    &ch.to_string(),
                    !0,
                    w,
                    size,
                    Overflow::Stop,
                );
            }
        }

        let mut pixels = vec![0u32; (w * h) as usize];
        font.render_text(
            &mut pixels,
            w,
            h,
            0,
            0,
            &fresh.to_string(),
            !0,
            w,
            fresh_size,
            Overflow::Stop,
        );
        assert!(
            pixels.iter().any(|&p| p != 0),
            "a new glyph drawn after the churn still lays down ink"
        );
    }

    #[test]
    fn render_text_blends_pixels_and_reports_width() {
        let font = load_fixture_font();
        let (w, h) = (200u32, 40u32);
        let mut pixels = vec![0u32; (w * h) as usize];
        let width = font.render_text(
            &mut pixels,
            w,
            h,
            2,
            2,
            "Hi",
            0xFFFF_FFFF,
            w,
            NAME_SIZE,
            Overflow::Stop,
        );
        assert!(width > 0, "rendered width should be positive");
        assert!(
            pixels.iter().any(|&p| p != 0),
            "rendering should leave at least one blended pixel"
        );
    }

    /// Text is drawn with the same premultiplied compositing as everything else,
    /// so a color carrying alpha lands over what is under it rather than
    /// replacing it, and a color with no alpha at all covers nothing.
    #[test]
    fn render_text_composites_a_translucent_color() {
        let font = load_fixture_font();
        let (w, h) = (200u32, 40u32);
        let black = 0xFF00_0000;

        let mut pixels = vec![black; (w * h) as usize];
        font.render_text(
            &mut pixels,
            w,
            h,
            2,
            2,
            "Hi",
            0x8080_8080,
            w,
            NAME_SIZE,
            Overflow::Stop,
        );
        assert!(
            pixels.iter().any(|&p| p != black),
            "half-alpha white should still mark the buffer"
        );
        // Half alpha over black tops out at half gray. A pixel brighter than
        // that would mean the color had been stamped rather than composited.
        assert!(
            pixels.iter().all(|&p| p >> 16 & 0xFF <= 0x80),
            "no channel should exceed the color's own alpha"
        );

        let mut pixels = vec![black; (w * h) as usize];
        font.render_text(
            &mut pixels,
            w,
            h,
            2,
            2,
            "Hi",
            0x0000_0000,
            w,
            NAME_SIZE,
            Overflow::Stop,
        );
        assert!(
            pixels.iter().all(|&p| p == black),
            "a color with no alpha should leave the buffer alone"
        );
    }

    /// A glyph can land partly outside the buffer: the last one in a run reaches
    /// past the right edge, and a tall one at y=0 reaches above the top. The
    /// clipping is worked out once per glyph now, so an off-by-one there writes
    /// out of bounds rather than merely drawing wrong.
    #[test]
    fn a_glyph_hanging_off_the_edge_is_clipped_not_dropped() {
        let font = load_fixture_font();
        let (w, h) = (40u32, 24u32);

        // Text far wider than the buffer, drawn from the last few columns, so
        // every glyph but the first is entirely outside it.
        let mut pixels = vec![0u32; (w * h) as usize];
        let width = font.render_text(
            &mut pixels,
            w,
            h,
            w - 4,
            2,
            "WWWWWWWW",
            0xFFFF_FFFF,
            w * 4,
            NAME_SIZE,
            Overflow::Stop,
        );
        assert!(width > 0);

        // Drawn at the very top, where a glyph's ink rises above the baseline
        // and out of the buffer.
        let mut pixels = vec![0u32; (w * h) as usize];
        font.render_text(
            &mut pixels,
            w,
            h,
            0,
            0,
            "Wg",
            0xFFFF_FFFF,
            w,
            NAME_SIZE,
            Overflow::Stop,
        );

        // And with the text box ending before the buffer does, which is the case
        // the input field draws: the glyph fits the buffer but not the box.
        let mut pixels = vec![0u32; (w * h) as usize];
        font.render_text(
            &mut pixels,
            w,
            h,
            0,
            2,
            "WW",
            0xFFFF_FFFF,
            6,
            NAME_SIZE,
            Overflow::Stop,
        );
    }

    /// Scrolled text is the same picture moved left, cut at both edges of its
    /// box.
    #[test]
    fn scrolled_text_is_the_unscrolled_text_moved() {
        let font = load_fixture_font();
        let (w, h) = (400u32, 40u32);
        let (x, box_w, text) = (10, 50, "Wide jigs, Milk & all");
        let draw = |max_width, overflow| {
            let mut pixels = vec![0u32; (w * h) as usize];
            font.render_text(
                &mut pixels,
                w,
                h,
                x,
                2,
                text,
                !0,
                max_width,
                INPUT_SIZE,
                overflow,
            );
            pixels
        };
        let whole = draw(w - x, Overflow::Stop);
        for scroll in 1..60 {
            let scrolled = draw(box_w, Overflow::Scroll(scroll));
            for (i, &pixel) in scrolled.iter().enumerate() {
                let column = i as u32 % w;
                let expected = if (x..x + box_w).contains(&column) {
                    whole[i + scroll as usize]
                } else {
                    0
                };
                assert_eq!(pixel, expected, "column {column} at scroll {scroll}");
            }
        }
    }

    #[test]
    fn render_text_respects_max_width() {
        let font = load_fixture_font();
        let (w, h) = (200u32, 40u32);
        let mut full = vec![0u32; (w * h) as usize];
        let mut clipped = vec![0u32; (w * h) as usize];

        let full_w = font.render_text(
            &mut full,
            w,
            h,
            0,
            2,
            "WWWWWW",
            0xFFFF_FFFF,
            w,
            NAME_SIZE,
            Overflow::Stop,
        );
        // A max_width well under the full extent must cut the run short.
        let narrow = full_w / 2;
        let clipped_w = font.render_text(
            &mut clipped,
            w,
            h,
            0,
            2,
            "WWWWWW",
            0xFFFF_FFFF,
            narrow,
            NAME_SIZE,
            Overflow::Stop,
        );
        assert!(clipped_w <= narrow, "clipped width stays within max_width");
        assert!(clipped_w < full_w, "clipping should shorten the run");
    }

    fn roots(in_flatpak: bool, home: Option<&str>) -> Vec<String> {
        font_roots(in_flatpak, home)
            .iter()
            .map(|r| r.as_str().to_string())
            .collect()
    }

    #[test]
    fn font_roots_end_with_the_users_own_tree() {
        assert_eq!(
            roots(false, Some("/home/u")),
            [
                "/usr/share/fonts",
                "/usr/local/share/fonts",
                "/home/u/.local/share/fonts"
            ]
        );
    }

    #[test]
    fn font_roots_without_home_are_the_system_ones() {
        assert_eq!(
            roots(false, None),
            ["/usr/share/fonts", "/usr/local/share/fonts"]
        );
    }

    #[test]
    fn flatpak_font_roots_put_the_hosts_first_and_walk_home_once() {
        assert_eq!(
            roots(true, Some("/home/u")),
            [
                "/run/host/fonts",
                "/run/host/user-fonts",
                "/usr/share/fonts",
                "/usr/local/share/fonts"
            ]
        );
    }
}
