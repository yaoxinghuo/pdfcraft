use std::collections::HashMap;

use pdfcraft_fonts::Std14;

use super::{Dict, Document, EditError, ObjRef, Object, Rgb, added, literal, undrawable};
use crate::text::{MAX_TYPE3_GLYPHS, Type3Glyph, type3_glyph, write_type3_glyphs};

/// The kinds of page marks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkKind {
    HeaderFooter,
    Watermark,
    Background,
}

impl MarkKind {
    pub(crate) fn tag(self) -> &'static str {
        match self {
            MarkKind::HeaderFooter => "HeaderFooter",
            MarkKind::Watermark => "Watermark",
            MarkKind::Background => "Background",
        }
    }
}

/// Header and footer settings (Acrobat's Add Header and Footer dialog).
#[derive(Clone, Debug, PartialEq)]
pub struct HeaderFooter {
    /// Left, centre and right header text, then left, centre and right footer text. Tokens:
    /// `<<1>>` page number, `<<n>>` page count, `<<1 of n>>`, `<<1/n>>`, `<<Page 1>>`,
    /// `<<Page 1 of n>>`, dates `<<m/d/yyyy>>`, `<<mm/dd/yyyy>>`, `<<d/m/yyyy>>`, `<<yyyy-mm-dd>>`,
    /// `<<yyyy/mm/dd>>`, `<<yyyy/m/d>>`, `<<m/d/yy>>`, `<<mmmm d, yyyy>>`, the dotted day-first
    /// dates of German-speaking and much of Central and Eastern Europe `<<dd.mm.yyyy>>`,
    /// `<<d.m.yyyy>>`, `<<dd.mm.yy>>`, `<<d.m.yy>>`, and Bates numbers `<<Bates Number#6#1#PRE#SUF>>`
    /// (digits, start, prefix, suffix).
    pub text: [String; 6],
    /// The standard face the text is drawn in (#3754): Helvetica (the default), Times or Courier.
    pub font: added::Family,
    pub font_size: f64,
    pub color: Rgb,
    pub underline: bool,
    /// Margins in points: top, bottom, left, right (the text's distance from the page edges).
    pub margins: [f64; 4],
    /// The number `<<1>>` shows on the first page of the range.
    pub start_number: u32,
    /// Shrink the page content so the header and footer don't cover it (Acrobat's Appearance
    /// Options): the original content is scaled down evenly into the band the header and footer
    /// leave free, centred across the page. Remove and Update take the scaling away again.
    pub shrink: bool,
}

impl Default for HeaderFooter {
    /// Acrobat's defaults: 8 pt black, margins 0.5 in top and bottom, 1 in left and right.
    fn default() -> Self {
        Self {
            text: Default::default(),
            font: added::Family::Helvetica,
            font_size: 8.0,
            color: [0.0; 3],
            underline: false,
            margins: [36.0, 36.0, 72.0, 72.0],
            start_number: 1,
            shrink: false,
        }
    }
}

impl HeaderFooter {
    /// The first character [`add_header_footer`] would refuse: outside WinAnsiEncoding and not
    /// drawable by any face this build has (#125; builds with craft-fonts draw CJK marks with
    /// generated outline fonts). Tokens only add ASCII (Bates prefixes and suffixes are part of
    /// the template), so checking the templates covers every page (and a `\r` that would be
    /// drawn is refused too). The dialog asks this too, so its preview never offers text that
    /// applying refuses (#2013).
    pub fn first_undrawable(&self) -> Option<char> {
        self.text.iter().find_map(|t| mark_undrawable(t))
    }

    /// The room the header and the footer take at the top and the bottom of a page, in points:
    /// the margin, the lines of the tallest box, and a clearance of half the font size. A side
    /// without text takes none. This is the room [`HeaderFooter::shrink`] keeps free.
    pub fn bands(&self) -> (f64, f64) {
        let size = self.font_size;
        let line_h = size * 1.2;
        let lines = |boxes: &[String]| boxes.iter().filter(|t| !t.trim().is_empty()).map(|t| t.lines().count().max(1)).max();
        let (header, footer) = self.text.split_at(3);
        // Header lines hang below the top margin (a full line each); the footer's last line sits
        // on the bottom margin, so only its capitals (0.8 of the size) rise above it.
        let top = lines(header).map_or(0.0, |n| self.margins[0] + size + (n - 1) as f64 * line_h + size / 2.0);
        let bottom = lines(footer).map_or(0.0, |n| self.margins[1] + size * 0.8 + (n - 1) as f64 * line_h + size / 2.0);
        (top, bottom)
    }
}

/// The `cm` that shrinks a page's original content (user space) into the band `hf` leaves free,
/// for a page shown `size` (display space) with view matrix `view` (display to user space): an
/// even scale, centred across, the content's bottom on the footer's band.
pub(crate) fn shrink_matrix(hf: &HeaderFooter, size: (f64, f64), view: [f64; 6]) -> Result<[f64; 6], EditError> {
    let (w, h) = size;
    let (top, bottom) = hf.bands();
    let free = h - top - bottom;
    if !(free.is_finite() && free >= 1.0 && w.is_finite() && w > 0.0) {
        return Err(EditError::Invalid("the header and footer margins leave no room for the page content to shrink into".into()));
    }
    let k = free / h;
    let v = kurbo::Affine::new(view);
    let det = v.determinant();
    if !(det.is_finite() && det.abs() > 1e-12) {
        return Err(EditError::Invalid("the page can't be shrunk: its view matrix is degenerate".into()));
    }
    let shrink = kurbo::Affine::new([k, 0.0, 0.0, k, (w - w * k) / 2.0, bottom]);
    // User space to display space, shrink there, and back.
    Ok((v * shrink * v.inverse()).as_coeffs())
}

/// A picture for a background or watermark (Acrobat: Source ▸ File): an XObject already in
/// the document, an image (drawn into a unit square) or a form (a page of a PDF).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MarkSource {
    pub xobject: pdfcraft_cos::ObjRef,
    /// Its natural size in points.
    pub size: (f64, f64),
    /// An image XObject (unit square); otherwise a form whose `/Matrix` maps it to `size`.
    pub image: bool,
}

/// A watermark: text, or a picture from a file (`source`; the text is then ignored).
#[derive(Clone, Debug, PartialEq)]
pub struct Watermark {
    pub text: String,
    pub source: Option<MarkSource>,
    /// Pictures: size relative to the page (1.0 fits the page).
    pub scale: f64,
    /// 0 = fit: about half the page diagonal.
    pub font_size: f64,
    pub color: Rgb,
    /// 0–1.
    pub opacity: f64,
    /// Degrees counter-clockwise (Acrobat's 45° runs from bottom-left to top-right).
    pub rotation: f64,
    /// Draw behind the page content instead of on top.
    pub behind: bool,
    /// Offset of the centre from the page centre, in points (right, up).
    pub offset: [f64; 2],
}

impl Watermark {
    /// The first character of a text watermark [`add_watermark`] would refuse: outside
    /// WinAnsiEncoding and not drawable by any face this build has (#125; builds with
    /// craft-fonts draw CJK with generated outline fonts). A picture watermark draws no text.
    pub fn first_undrawable(&self) -> Option<char> {
        match self.source {
            Some(_) => None,
            None => mark_undrawable(self.text.trim()),
        }
    }
}

impl Default for Watermark {
    fn default() -> Self {
        Self {
            text: String::new(),
            source: None,
            scale: 0.5,
            font_size: 0.0,
            color: [0.6, 0.6, 0.6],
            opacity: 0.5,
            rotation: 45.0,
            behind: false,
            offset: [0.0; 2],
        }
    }
}

/// A background behind the page content: a solid colour, or a picture from a file.
#[derive(Clone, Debug, PartialEq)]
pub struct Background {
    pub color: Rgb,
    pub opacity: f64,
    pub source: Option<MarkSource>,
    /// Pictures: size relative to the page (1.0 fits the page).
    pub scale: f64,
    /// Replace a white backdrop the page paints itself, which would hide the background
    /// ([`backdrop`](crate::backdrop)). Removing the background turns it back on where that is
    /// still safe ([`backdrops_left_off`](crate::backdrops_left_off) are the pages where it isn't).
    pub replace_backdrop: bool,
}

impl Default for Background {
    /// A light yellow that still reads as a colour on screen (a near-white default looked as if
    /// nothing had happened).
    fn default() -> Self {
        Self { color: [1.0, 0.95, 0.7], opacity: 1.0, source: None, scale: 1.0, replace_backdrop: true }
    }
}

/// Drawing a picture mark: fitted to the page at `scale`, centred (plus `offset`), turned by
/// `rotation` degrees. Returns the content and the resource name it uses.
pub(crate) fn picture(src: &MarkSource, page: (f64, f64), scale: f64, rotation: f64, offset: [f64; 2]) -> String {
    let (w, h) = page;
    let (sw, sh) = (src.size.0.max(0.01), src.size.1.max(0.01));
    let k = (w / sw).min(h / sh) * if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    let (dw, dh) = (sw * k, sh * k);
    let (s, c) = rotation.to_radians().sin_cos();
    let (cx, cy) = (w / 2.0 + offset[0], h / 2.0 + offset[1]);
    // Centre, rotate, then place the picture's box (unit square for images).
    let place = if src.image {
        format!("{} 0 0 {} {} {} cm", n(dw), n(dh), n(-dw / 2.0), n(-dh / 2.0))
    } else {
        format!("{} 0 0 {} {} {} cm", n(k), n(k), n(-dw / 2.0), n(-dh / 2.0))
    };
    format!("{} {} {} {} {} {} cm\n{place}\n/PCPic{} Do\n", n(c), n(s), n(-s), n(c), n(cx), n(cy), src.xobject.num)
}

/// Register a mark picture in the page's own resources (`/PCPic<num>`). The resource copy starts
/// from `page.dict`, which already has inherited attributes filled in, so a page that inherits
/// its whole `/Resources` keeps the inherited entries instead of masking them.
pub(crate) fn add_picture_resource(doc: &mut Document, page: &pdfcraft_model::Page, src: &MarkSource) -> Result<(), EditError> {
    let mut res = page.dict.get(b"Resources").map(|r| doc.resolve(r)).and_then(|r| r.as_dict().cloned()).unwrap_or_default();
    let mut xo = res.get(b"XObject").map(|x| doc.resolve(x)).and_then(|x| x.as_dict().cloned()).unwrap_or_default();
    xo.set(format!("PCPic{}", src.xobject.num).into_bytes(), Object::Ref(src.xobject));
    res.set(b"XObject".to_vec(), Object::Dict(xo));
    doc.update_dict(page.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(res)))?;
    Ok(())
}

/// Values tokens need that come from outside the document.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Context {
    /// Today's date: (year, month 1–12, day 1–31).
    pub date: (i64, u32, u32),
}

// Model-derived transforms can contain tiny scale factors; retain their PDF decimal precision.
pub(crate) fn matrix_number(value: f64) -> String {
    let mut bytes = Vec::new();
    pdfcraft_cos::serialize(&Object::Real(value), &mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(crate) fn n(v: f64) -> String {
    let s = format!("{:.3}", if v.abs() < 5e-4 { 0.0 } else { v });
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.into() }
}

pub(crate) fn rgb(c: Rgb) -> String {
    let c = c.map(|x| x.clamp(0.0, 1.0));
    format!("{} {} {} rg", n(c[0]), n(c[1]), n(c[2]))
}

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// Expand `<<…>>` tokens for page `index` (0-based within the range) of `count`.
pub fn expand(template: &str, page_number: u32, count: usize, bates: u64, cx: &Context) -> String {
    let (y, m, d) = cx.date;
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("<<") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find(">>") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let token = &after[..end];
        let p = page_number;
        let value = match token {
            "1" => p.to_string(),
            "n" => count.to_string(),
            "1 of n" => format!("{p} of {count}"),
            "1/n" => format!("{p}/{count}"),
            "Page 1" => format!("Page {p}"),
            "Page 1 of n" => format!("Page {p} of {count}"),
            "m/d" => format!("{m}/{d}"),
            "m/d/yy" => format!("{m}/{d}/{:02}", y.rem_euclid(100)),
            "m/d/yyyy" => format!("{m}/{d}/{y}"),
            "mm/dd/yy" => format!("{m:02}/{d:02}/{:02}", y.rem_euclid(100)),
            "mm/dd/yyyy" => format!("{m:02}/{d:02}/{y}"),
            "d/m/yy" => format!("{d}/{m}/{:02}", y.rem_euclid(100)),
            "d/m/yyyy" => format!("{d}/{m}/{y}"),
            "dd/mm/yyyy" => format!("{d:02}/{m:02}/{y}"),
            "d.m.yy" => format!("{d}.{m}.{:02}", y.rem_euclid(100)),
            "d.m.yyyy" => format!("{d}.{m}.{y}"),
            "dd.mm.yy" => format!("{d:02}.{m:02}.{:02}", y.rem_euclid(100)),
            "dd.mm.yyyy" => format!("{d:02}.{m:02}.{y}"),
            "yyyy-mm-dd" => format!("{y}-{m:02}-{d:02}"),
            "yyyy/mm/dd" => format!("{y}/{m:02}/{d:02}"),
            "yyyy/m/d" => format!("{y}/{m}/{d}"),
            "mmmm d, yyyy" => format!("{} {d}, {y}", MONTHS[(m.clamp(1, 12) - 1) as usize]),
            t if t.starts_with("Bates Number") => {
                // Bates Number#digits#start#prefix#suffix (start is applied by the caller).
                let parts: Vec<&str> = t.split('#').collect();
                let digits = parts.get(1).and_then(|d| d.parse::<usize>().ok()).unwrap_or(6).clamp(1, 15);
                format!("{}{:0digits$}{}", parts.get(3).unwrap_or(&""), bates, parts.get(4).unwrap_or(&""))
            }
            _ => {
                // Not a token: emit one `<` and retry, so a later token is still found.
                out.push('<');
                rest = &rest[start + 1..];
                continue;
            }
        };
        out.push_str(&value);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// The Bates start number in a template (`<<Bates Number#digits#start#…>>`), if any.
pub(crate) fn bates_start(template: &str) -> Option<u64> {
    let i = template.find("<<Bates Number")?;
    let t = &template[i + 2..];
    let t = &t[..t.find(">>")?];
    t.split('#').nth(2).and_then(|s| s.parse().ok()).or(Some(1))
}

#[cfg(test)]
mod expand_tests {
    use super::*;

    #[test]
    fn expand_token_after_extra_angle_brackets() {
        let cx = Context::default();
        assert_eq!(expand("<<<1>>>", 3, 9, 1, &cx), "<3>");
        assert_eq!(expand("<< <<1>>", 3, 9, 1, &cx), "<< 3");
        assert_eq!(expand("<<x>> <<1>>", 3, 9, 1, &cx), "<<x>> 3");
    }
}

/// A mark's non-WinAnsi characters as generated Type 3 font objects, written once into the
/// document and shared by every page the mark lands on; [`register_mark_fonts`] names them in
/// each page's own resources (the names differ only where a page already uses a base name).
pub(crate) struct MarkGlyphs {
    /// The faces used, in the order the text first took a character from each.
    groups: Vec<MarkGroup>,
    /// Character → (group, font slot in the group, code there).
    at: HashMap<char, (usize, usize, u8)>,
    /// Character → advance in em units (the Type 3 font's own `/Widths` basis).
    widths: HashMap<char, f64>,
}

/// The generated fonts of one face a mark uses.
struct MarkGroup {
    /// The canonical names `write_type3_glyphs` used (`PCJp`, `PCJp1`, …; `PCZh`, …; `PCLat`, …).
    bases: Vec<String>,
    /// The shared font objects; parallel to `bases`.
    objects: Vec<ObjRef>,
}

impl MarkGlyphs {
    /// `c`'s generated glyph: (group, font slot, code). `None` for WinAnsi characters.
    fn code(&self, c: char) -> Option<(usize, usize, u8)> {
        self.at.get(&c).copied()
    }

    /// `c`'s advance in em units.
    fn width(&self, c: char) -> Option<f64> {
        self.widths.get(&c).copied()
    }
}

/// Whether `face`'s outlines can draw `c`: the same test the generated-font build applies, so
/// `first_undrawable` and the page writers refuse exactly the same characters (#2013).
fn face_draws(face: &pdfcraft_fonts::CraftFont, c: char) -> bool {
    matches!(type3_glyph(face, c), Ok(Some(_)))
}

/// The faces a mark's text may draw with, best first: the Japanese document faces for the
/// mark's weight (`serif` picks the Mincho faces first, for Times-styled headers), the Chinese
/// `Hans` faces, then the bundled Latin face. A character only a Hans face draws — a
/// Simplified-Chinese-only character — marks the text as Chinese, so those faces lead instead
/// and the whole mark keeps Chinese forms rather than mixing the Japanese variants in.
fn mark_faces(text: &str, serif: bool) -> Vec<&'static pdfcraft_fonts::CraftFont> {
    let jpan = pdfcraft_fonts::document_japanese_fonts_for_style(serif, false);
    let hans = pdfcraft_fonts::document_hans_fonts();
    let prefer_hans = text
        .chars()
        .any(|c| !pdfcraft_fonts::win_ansi_encodable(c) && hans.iter().any(|f| face_draws(f, c)) && !jpan.iter().any(|f| face_draws(f, c)));
    let (first, second) = if prefer_hans { (hans, jpan) } else { (jpan, hans) };
    first.into_iter().chain(second).chain(pdfcraft_fonts::document_latin_fonts(false)).collect()
}

/// The first character of mark `text` nothing in this build draws: outside WinAnsiEncoding and
/// not drawable by any mark face. A `\r\n` is a line break, but a lone `\r` is refused like any
/// other undrawable character — `str::lines` would silently split on it too, changing the text.
fn mark_undrawable(text: &str) -> Option<char> {
    let mut faces = None;
    for piece in text.split("\r\n") {
        if piece.contains('\r') {
            return Some('\r');
        }
        let undrawable = piece.lines().flat_map(str::chars).find(|c| {
            !pdfcraft_fonts::win_ansi_encodable(*c) && !faces.get_or_insert_with(|| mark_faces(text, false)).iter().any(|f| face_draws(f, *c))
        });
        if undrawable.is_some() {
            return undrawable;
        }
    }
    None
}

/// The glyphs a mark needs for `text`, or `None` when the standard fonts draw all of it: every
/// non-WinAnsi character's outline from the first of [`mark_faces`] that has it, one generated
/// font set per face, shared by every page. All outlines are read before any font object is
/// written, so a character no face draws refuses the mark unchanged — with the same answer
/// `first_undrawable` gave (#2013).
pub(crate) fn mark_glyphs(doc: &mut Document, text: &str, serif: bool) -> Result<Option<MarkGlyphs>, EditError> {
    let faces = mark_faces(text, serif);
    let mut per_face: Vec<Vec<Type3Glyph>> = faces.iter().map(|_| Vec::new()).collect();
    let mut who = HashMap::new();
    let mut widths = HashMap::new();
    for piece in text.split("\r\n") {
        // A lone CR is refused like `mark_undrawable` refuses it (#2013 keeps them in step);
        // `str::lines` would silently split on it too, changing the text.
        if piece.contains('\r') {
            return Err(undrawable('\r'));
        }
        for ch in piece.lines().flat_map(str::chars) {
            if pdfcraft_fonts::win_ansi_encodable(ch) || who.contains_key(&ch) {
                continue;
            }
            let mut taken = false;
            for (i, face) in faces.iter().enumerate() {
                let Ok(Some((path, width))) = type3_glyph(face, ch) else { continue };
                let Some(glyphs) = per_face.get_mut(i) else { continue };
                let code = u8::try_from(glyphs.len() % MAX_TYPE3_GLYPHS + 1)
                    .map_err(|_| EditError::Invalid("the mark text has too many unique characters".into()))?;
                glyphs.push(Type3Glyph { code, ch, path, width });
                who.insert(ch, i);
                widths.insert(ch, width);
                taken = true;
                break;
            }
            if !taken {
                return Err(undrawable(ch));
            }
        }
    }
    if who.is_empty() {
        return Ok(None);
    }
    let mut groups = Vec::new();
    let mut at = HashMap::with_capacity(who.len());
    for (face, glyphs) in faces.iter().zip(per_face) {
        if glyphs.is_empty() {
            continue;
        }
        // The fonts land in a scratch resource dict and are promoted to shared objects, so
        // every page can name the same font objects under its own free names.
        let mut scratch = Dict::new();
        let fb = write_type3_glyphs(doc, &mut scratch, face, false, glyphs, MAX_TYPE3_GLYPHS);
        let mut objects = Vec::with_capacity(fb.names.len());
        for name in &fb.names {
            let Some(font) = scratch.get(name.as_bytes()).cloned() else {
                return Err(EditError::Invalid("a generated mark font is missing".into()));
            };
            objects.push(doc.add(font));
        }
        let gi = groups.len();
        for (ch, (slot, code)) in fb.codes {
            at.insert(ch, (gi, slot, code));
        }
        groups.push(MarkGroup { bases: fb.names, objects });
    }
    Ok(Some(MarkGlyphs { groups, at, widths }))
}

/// Name the mark's shared generated fonts in `page`'s own resources — under each base name
/// still free there, `<base>_1`, `<base>_2`, … where the page already uses it — and return the
/// per-page names in group order (each group parallel to its font slots). The copy starts from
/// `page.dict` (inherited attributes filled in), so a page that inherits `/Resources` keeps the
/// inherited entries rather than masking them.
pub(crate) fn register_mark_fonts(doc: &mut Document, page: &pdfcraft_model::Page, glyphs: &MarkGlyphs) -> Result<Vec<Vec<String>>, EditError> {
    let mut res = page.dict.get(b"Resources").map(|r| doc.resolve(r)).and_then(|r| r.as_dict().cloned()).unwrap_or_default();
    let mut fonts = res.get(b"Font").map(|f| doc.resolve(f)).and_then(|f| f.as_dict().cloned()).unwrap_or_default();
    let mut names = Vec::with_capacity(glyphs.groups.len());
    for group in &glyphs.groups {
        let mut slots = Vec::with_capacity(group.objects.len());
        for (base, obj) in group.bases.iter().zip(&group.objects) {
            let mut name = base.clone();
            let mut suffix = 0usize;
            while fonts.contains(name.as_bytes()) {
                suffix = suffix.saturating_add(1);
                name = format!("{base}_{suffix}");
            }
            fonts.set(name.clone().into_bytes(), Object::Ref(*obj));
            slots.push(name);
        }
        names.push(slots);
    }
    res.set(b"Font".to_vec(), Object::Dict(fonts));
    doc.update_dict(page.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(res)))?;
    Ok(names)
}

/// The WinAnsi byte `c` shows as in a standard font (a tab is drawn as a space, like `win_ansi`).
fn mark_byte(c: char) -> u8 {
    if c == '\t' { b' ' } else { pdfcraft_fonts::win_ansi_byte(c).unwrap_or(b' ') }
}

/// The width `line` draws at `size` in the mark's fonts: the standard face's advance for
/// WinAnsi characters, the generated glyph's own advance for the rest.
pub(crate) fn mark_width(line: &str, size: f64, face: Std14, glyphs: Option<&MarkGlyphs>) -> f64 {
    line.chars()
        .map(|c| {
            if pdfcraft_fonts::win_ansi_encodable(c) {
                face.advance(mark_byte(c), size)
            } else {
                glyphs.and_then(|g| g.width(c)).unwrap_or(0.0) * size
            }
        })
        .sum()
}

/// The ops drawing `line` at (`x`, `y`): a `Tm`, then a `Tf`/`Tj` pair per maximal run of one
/// font — `std_name` (the mark's standard face, at `size`) for WinAnsi characters and the
/// page's names for the generated fonts ([`register_mark_fonts`]) for the rest.
pub(crate) fn mark_line_ops(x: f64, y: f64, std_name: &str, size: f64, line: &str, glyphs: Option<&MarkGlyphs>, names: &[Vec<String>]) -> Vec<u8> {
    let mut ops = format!("1 0 0 1 {} {} Tm ", n(x), n(y)).into_bytes();
    for (name, bytes) in mark_runs(line, std_name, glyphs, names) {
        ops.extend(format!("/{name} {} Tf ", n(size)).into_bytes());
        ops.extend(literal(&bytes));
        ops.extend_from_slice(b" Tj\n");
    }
    ops
}

/// `line` as (font resource name, bytes) runs: WinAnsi encodable characters use `std_name`, the
/// others the generated font's name in the page's resources. A character no face drew is
/// skipped — `first_undrawable`/`mark_glyphs` have already refused it.
fn mark_runs(line: &str, std_name: &str, glyphs: Option<&MarkGlyphs>, names: &[Vec<String>]) -> Vec<(String, Vec<u8>)> {
    let mut runs: Vec<(String, Vec<u8>)> = Vec::new();
    for ch in line.chars() {
        let (name, byte) = if pdfcraft_fonts::win_ansi_encodable(ch) {
            (std_name.to_string(), mark_byte(ch))
        } else {
            let Some((gi, slot, code)) = glyphs.and_then(|g| g.code(ch)) else { continue };
            let Some(name) = names.get(gi).and_then(|g| g.get(slot)) else { continue };
            (name.clone(), code)
        };
        match runs.last_mut() {
            Some((n, b)) if *n == name => b.push(byte),
            _ => runs.push((name, vec![byte])),
        }
    }
    runs
}
