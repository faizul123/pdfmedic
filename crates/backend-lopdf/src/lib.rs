//! Pure-Rust PDF backend.
//!
//! * `lopdf` parses the file; a small content-stream interpreter in this crate
//!   (CTM, text state, paths, XObjects) yields text runs, paths and images with
//!   positions. lopdf has no layout engine, so glyph widths come from the
//!   font's `/Widths` (simple fonts) or an 0.5 em estimate (CID fonts):
//!   bounding boxes are approximate, unlike PDFium / MuPDF.
//! * `hayro` (pure-Rust rasterizer) renders pages. The file is parsed a second
//!   time by hayro, lazily, on the first render.
//!
//! No C code, no shared library: the whole backend is `cargo build` only.

use lopdf::{Dictionary, Document, Encoding, Object, ObjectId};
use pipeline_core::geometry::rect_to_display;
use pipeline_core::image::{DynamicImage, RgbaImage};
use pipeline_core::{
    BBox, Error, ImageObject, Metadata, PageContentSummary, PageGeometry, PdfBackend, PdfDoc, RawAnnotation,
    RawImage, RawPageScan, RawPath, RawText, Result, ScanOptions, TextLine,
};
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

pub struct LopdfBackend;

fn be<E: std::fmt::Display>(e: E) -> Error {
    Error::Backend(e.to_string())
}

impl PdfBackend for LopdfBackend {
    fn name(&self) -> &'static str {
        "lopdf+hayro"
    }

    fn open<'a>(&'a self, path: &Path) -> Result<Box<dyn PdfDoc + 'a>> {
        let bytes = std::fs::read(path)?;
        let doc = Document::load_mem(&bytes).map_err(be)?;
        let pages: Vec<ObjectId> = doc.get_pages().into_values().collect();
        Ok(Box::new(LopdfDoc { doc, pages, bytes, hayro: OnceLock::new() }))
    }
}

pub struct LopdfDoc {
    doc: Document,
    pages: Vec<ObjectId>,
    bytes: Vec<u8>,
    hayro: OnceLock<std::result::Result<hayro::hayro_syntax::Pdf, String>>,
}

// ---- small helpers ----------------------------------------------------------

type M = [f32; 6];
const ID: M = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// `a` then `b` (PDF row-vector convention: p' = p * a * b).
fn mul(a: &M, b: &M) -> M {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

fn apply(m: &M, x: f32, y: f32) -> (f32, f32) {
    (x * m[0] + y * m[2] + m[4], x * m[1] + y * m[3] + m[5])
}

fn nums(ops: &[Object]) -> Vec<f32> {
    ops.iter().filter_map(|o| o.as_float().ok()).collect()
}

fn mat(ops: &[Object]) -> Option<M> {
    let n = nums(ops);
    (n.len() == 6).then(|| [n[0], n[1], n[2], n[3], n[4], n[5]])
}

/// Bounding box of points (user space).
#[derive(Clone, Copy)]
struct Ext {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl Ext {
    fn empty() -> Self {
        Self { x0: f32::MAX, y0: f32::MAX, x1: f32::MIN, y1: f32::MIN }
    }
    fn add(&mut self, (x, y): (f32, f32)) {
        self.x0 = self.x0.min(x);
        self.y0 = self.y0.min(y);
        self.x1 = self.x1.max(x);
        self.y1 = self.y1.max(y);
    }
    fn valid(&self) -> bool {
        self.x0 <= self.x1 && self.y0 <= self.y1
    }
    fn of_quad(m: &M, w: f32, h0: f32, h1: f32) -> Self {
        let mut e = Self::empty();
        for (x, y) in [(0.0, h0), (w, h0), (w, h1), (0.0, h1)] {
            e.add(apply(m, x, y));
        }
        e
    }
}

fn rgb_of(n: &[f32]) -> Option<[u8; 3]> {
    let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    match n.len() {
        1 => Some([c(n[0]); 3]),
        3 => Some([c(n[0]), c(n[1]), c(n[2])]),
        4 => {
            let k = 1.0 - n[3];
            Some([c((1.0 - n[0]) * k), c((1.0 - n[1]) * k), c((1.0 - n[2]) * k)])
        }
        _ => None,
    }
}

// ---- interpreter output ------------------------------------------------------

/// One shown string (Tj / TJ / ' / ").
struct Run {
    text: String,
    ext: Ext,
    /// Effective font size (Tf size scaled by text matrix and CTM).
    size: f32,
    /// Baseline origin and direction in user space.
    origin: (f32, f32),
    dir: (f32, f32),
    hidden: bool,
}

struct PathItem {
    ext: Ext,
    filled: bool,
    stroked: bool,
    fill_rgb: Option<[u8; 3]>,
    stroke_rgb: Option<[u8; 3]>,
    curves: usize,
}

struct ImgItem {
    ext: Ext,
    id: Option<ObjectId>,
    w: u32,
    h: u32,
}

#[derive(Default)]
struct Walk {
    runs: Vec<Run>,
    paths: Vec<PathItem>,
    images: Vec<ImgItem>,
    objects: usize,
    truncated: bool,
}

struct FontInfo<'a> {
    enc: Option<Encoding<'a>>,
    two_byte: bool,
    first_char: i64,
    widths: Vec<f32>,
    /// Width for missing glyphs, in 1/1000 em.
    default_w: f32,
}

#[derive(Clone)]
struct Gs {
    ctm: M,
    fill: Option<[u8; 3]>,
    stroke: Option<[u8; 3]>,
    // text state
    font: Vec<u8>,
    size: f32,
    tc: f32,
    tw: f32,
    tz: f32,
    tl: f32,
    trise: f32,
    tr: i64,
}

impl Default for Gs {
    fn default() -> Self {
        Self {
            ctm: ID,
            fill: Some([0, 0, 0]),
            stroke: Some([0, 0, 0]),
            font: Vec::new(),
            size: 0.0,
            tc: 0.0,
            tw: 0.0,
            tz: 1.0,
            tl: 0.0,
            trise: 0.0,
            tr: 0,
        }
    }
}

impl LopdfDoc {
    fn page_id(&self, idx: usize) -> Result<ObjectId> {
        self.pages.get(idx).copied().ok_or_else(|| Error::Backend(format!("no page {idx}")))
    }

    fn page_dict(&self, idx: usize) -> Result<&Dictionary> {
        self.doc.get_dictionary(self.page_id(idx)?).map_err(be)
    }

    /// Inheritable page attribute (MediaBox, Rotate, Resources...).
    fn inherited(&self, idx: usize, key: &[u8]) -> Option<&Object> {
        let mut d = self.page_dict(idx).ok()?;
        for _ in 0..32 {
            if let Ok(v) = d.get(key) {
                return self.doc.dereference(v).ok().map(|(_, o)| o);
            }
            let parent = d.get(b"Parent").ok()?.as_reference().ok()?;
            d = self.doc.get_dictionary(parent).ok()?;
        }
        None
    }

    /// (x0, y0, x1, y1) of the CropBox (falls back to MediaBox), and /Rotate.
    fn boxes(&self, idx: usize) -> (Ext, u16) {
        let rect = |key: &[u8]| {
            self.inherited(idx, key).and_then(|o| o.as_array().ok()).map(|a| {
                let n: Vec<f32> =
                    a.iter().filter_map(|o| self.doc.dereference(o).ok()?.1.as_float().ok()).collect();
                n
            })
        };
        let r = rect(b"CropBox").filter(|n| n.len() == 4).or_else(|| rect(b"MediaBox")).unwrap_or_default();
        let ext = if r.len() == 4 {
            Ext { x0: r[0].min(r[2]), y0: r[1].min(r[3]), x1: r[0].max(r[2]), y1: r[1].max(r[3]) }
        } else {
            Ext { x0: 0.0, y0: 0.0, x1: 612.0, y1: 792.0 }
        };
        let rot = self.inherited(idx, b"Rotate").and_then(|o| o.as_i64().ok()).unwrap_or(0).rem_euclid(360);
        (ext, ((rot / 90) * 90) as u16)
    }

    /// User-space extent -> displayed BBox.
    fn to_bbox(&self, e: &Ext, page: &Ext, rot: u16) -> BBox {
        let (w0, h0) = (page.x1 - page.x0, page.y1 - page.y0);
        rect_to_display(e.x0 - page.x0, e.y0 - page.y0, e.x1 - page.x0, e.y1 - page.y0, w0, h0, rot)
    }

    fn resources(&self, idx: usize) -> Option<&Dictionary> {
        self.inherited(idx, b"Resources").and_then(|o| o.as_dict().ok())
    }

    fn deref_dict<'d>(&'d self, d: &'d Dictionary, key: &[u8]) -> Option<&'d Dictionary> {
        let o = d.get(key).ok()?;
        self.doc.dereference(o).ok()?.1.as_dict().ok()
    }

    fn font_info<'d>(&'d self, res: &'d Dictionary, name: &[u8]) -> Option<FontInfo<'d>> {
        let fonts = self.deref_dict(res, b"Font")?;
        let f = self.deref_dict(fonts, name)?;
        let subtype = f.get(b"Subtype").ok().and_then(|o| o.as_name().ok()).unwrap_or(b"");
        let two_byte = subtype == b"Type0";
        let enc = f.get_font_encoding(&self.doc).ok();
        let get_num = |d: &Dictionary, k: &[u8]| {
            d.get(k).ok().and_then(|o| self.doc.dereference(o).ok()).and_then(|(_, o)| o.as_float().ok())
        };
        let first_char = get_num(f, b"FirstChar").unwrap_or(0.0) as i64;
        let widths = f
            .get(b"Widths")
            .ok()
            .and_then(|o| self.doc.dereference(o).ok())
            .and_then(|(_, o)| o.as_array().ok())
            .map(|a| a.iter().filter_map(|o| self.doc.dereference(o).ok()?.1.as_float().ok()).collect())
            .unwrap_or_default();
        let default_w = if two_byte {
            f.get(b"DescendantFonts")
                .ok()
                .and_then(|o| self.doc.dereference(o).ok())
                .and_then(|(_, o)| o.as_array().ok()?.first().cloned())
                .and_then(|o| self.doc.dereference(&o).ok().and_then(|(_, o)| o.as_dict().ok().cloned()))
                .and_then(|d| get_num(&d, b"DW"))
                .unwrap_or(1000.0)
                .min(1000.0)
                * 0.5
        } else {
            500.0
        };
        Some(FontInfo { enc, two_byte, first_char, widths, default_w })
    }

    /// Walk the page content (and form XObjects) once.
    fn walk(&self, idx: usize, max_objects: usize, want_text: bool) -> Result<Walk> {
        let pid = self.page_id(idx)?;
        let content = self.doc.get_and_decode_page_content(pid).map_err(be)?;
        let mut out = Walk::default();
        let empty = Dictionary::new();
        let res = self.resources(idx).unwrap_or(&empty);
        let mut cache = HashMap::new();
        self.run_ops(&content.operations, res, Gs::default(), &mut out, max_objects, want_text, 0, &mut cache);
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_ops<'d>(
        &'d self,
        ops: &[lopdf::content::Operation],
        res: &'d Dictionary,
        start: Gs,
        out: &mut Walk,
        max_objects: usize,
        want_text: bool,
        depth: usize,
        fonts: &mut HashMap<Vec<u8>, Option<FontInfo<'d>>>,
    ) {
        let mut gs = start;
        let mut stack: Vec<Gs> = Vec::new();
        let (mut tm, mut tlm) = (ID, ID);
        let mut path = Ext::empty();
        let mut curves = 0usize;
        let mut cur = (0.0f32, 0.0f32);
        // Fonts are resolved per resource dictionary; form XObjects get a fresh cache.
        let mut local_fonts: HashMap<Vec<u8>, Option<FontInfo<'d>>> = HashMap::new();
        let fonts_map = if depth == 0 { fonts } else { &mut local_fonts };

        for op in ops {
            if out.objects >= max_objects {
                out.truncated = true;
                return;
            }
            let o = &op.operands;
            match op.operator.as_str() {
                "q" => stack.push(gs.clone()),
                "Q" => {
                    if let Some(g) = stack.pop() {
                        gs = g;
                    }
                }
                "cm" => {
                    if let Some(m) = mat(o) {
                        gs.ctm = mul(&m, &gs.ctm);
                    }
                }
                "g" | "rg" | "k" => gs.fill = rgb_of(&nums(o)),
                "G" | "RG" | "K" => gs.stroke = rgb_of(&nums(o)),
                "sc" | "scn" => gs.fill = rgb_of(&nums(o)).or(gs.fill),
                "SC" | "SCN" => gs.stroke = rgb_of(&nums(o)).or(gs.stroke),
                // path construction
                "m" | "l" => {
                    let n = nums(o);
                    if n.len() == 2 {
                        cur = (n[0], n[1]);
                        path.add(apply(&gs.ctm, n[0], n[1]));
                    }
                }
                "c" | "v" | "y" => {
                    let n = nums(o);
                    for p in n.chunks_exact(2) {
                        path.add(apply(&gs.ctm, p[0], p[1]));
                    }
                    if n.len() >= 2 {
                        cur = (n[n.len() - 2], n[n.len() - 1]);
                    }
                    curves += 1;
                }
                "re" => {
                    let n = nums(o);
                    if n.len() == 4 {
                        for (x, y) in [(n[0], n[1]), (n[0] + n[2], n[1] + n[3])] {
                            path.add(apply(&gs.ctm, x, y));
                        }
                        path.add(apply(&gs.ctm, n[0] + n[2], n[1]));
                        path.add(apply(&gs.ctm, n[0], n[1] + n[3]));
                        cur = (n[0], n[1]);
                    }
                }
                "h" => {
                    let _ = cur;
                }
                "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" | "n" => {
                    let opn = op.operator.as_str();
                    let filled = !matches!(opn, "S" | "s" | "n");
                    let stroked = matches!(opn, "S" | "s" | "B" | "B*" | "b" | "b*");
                    if path.valid() && opn != "n" {
                        out.objects += 1;
                        out.paths.push(PathItem {
                            ext: path,
                            filled,
                            stroked,
                            fill_rgb: if filled { gs.fill } else { None },
                            stroke_rgb: if stroked { gs.stroke } else { None },
                            curves,
                        });
                    }
                    path = Ext::empty();
                    curves = 0;
                }
                // text
                "BT" => {
                    tm = ID;
                    tlm = ID;
                }
                "Tf" => {
                    if let (Some(n), Some(sz)) =
                        (o.first().and_then(|x| x.as_name().ok()), o.get(1).and_then(|x| x.as_float().ok()))
                    {
                        gs.font = n.to_vec();
                        gs.size = sz;
                    }
                }
                "Tc" => gs.tc = nums(o).first().copied().unwrap_or(0.0),
                "Tw" => gs.tw = nums(o).first().copied().unwrap_or(0.0),
                "Tz" => gs.tz = nums(o).first().copied().unwrap_or(100.0) / 100.0,
                "TL" => gs.tl = nums(o).first().copied().unwrap_or(0.0),
                "Ts" => gs.trise = nums(o).first().copied().unwrap_or(0.0),
                "Tr" => gs.tr = o.first().and_then(|x| x.as_i64().ok()).unwrap_or(0),
                "Td" | "TD" => {
                    let n = nums(o);
                    if n.len() == 2 {
                        if op.operator == "TD" {
                            gs.tl = -n[1];
                        }
                        tlm = mul(&[1.0, 0.0, 0.0, 1.0, n[0], n[1]], &tlm);
                        tm = tlm;
                    }
                }
                "Tm" => {
                    if let Some(m) = mat(o) {
                        tlm = m;
                        tm = m;
                    }
                }
                "T*" => {
                    tlm = mul(&[1.0, 0.0, 0.0, 1.0, 0.0, -gs.tl], &tlm);
                    tm = tlm;
                }
                "Tj" | "TJ" | "'" | "\"" => {
                    if matches!(op.operator.as_str(), "'" | "\"") {
                        if op.operator == "\"" {
                            let n = nums(o);
                            if n.len() >= 2 {
                                gs.tw = n[0];
                                gs.tc = n[1];
                            }
                        }
                        tlm = mul(&[1.0, 0.0, 0.0, 1.0, 0.0, -gs.tl], &tlm);
                        tm = tlm;
                    }
                    let font = fonts_map.entry(gs.font.clone()).or_insert_with(|| self.font_info(res, &gs.font));
                    let start_m = mul(&tm, &gs.ctm);
                    let mut text = String::new();
                    let mut adv_total = 0.0f32;
                    let mut items: Vec<&Object> = Vec::new();
                    match op.operator.as_str() {
                        "TJ" => {
                            if let Some(a) = o.first().and_then(|x| x.as_array().ok()) {
                                items.extend(a.iter());
                            }
                        }
                        _ => {
                            if let Some(s) = o.last() {
                                items.push(s);
                            }
                        }
                    }
                    for it in items {
                        match it {
                            Object::String(bytes, _) => {
                                let (adv, s) = advance(font.as_ref(), bytes, &gs, want_text);
                                adv_total += adv;
                                text.push_str(&s);
                            }
                            other => {
                                if let Ok(k) = other.as_float() {
                                    let dx = -k / 1000.0 * gs.size * gs.tz;
                                    adv_total += dx;
                                    // A large negative kern is a word gap.
                                    if want_text && k < -200.0 && !text.ends_with(' ') && !text.is_empty() {
                                        text.push(' ');
                                    }
                                }
                            }
                        }
                    }
                    tm = mul(&[1.0, 0.0, 0.0, 1.0, adv_total, 0.0], &tm);
                    let fs = gs.size;
                    let ext = Ext::of_quad(&start_m, adv_total.max(0.01), gs.trise - 0.22 * fs, gs.trise + 0.78 * fs);
                    let (ox, oy) = apply(&start_m, 0.0, 0.0);
                    let (dx, dy) = (start_m[0], start_m[1]);
                    let scale_y = (start_m[2] * start_m[2] + start_m[3] * start_m[3]).sqrt();
                    out.objects += 1;
                    out.runs.push(Run {
                        text,
                        ext,
                        size: fs * scale_y,
                        origin: (ox, oy),
                        dir: (dx, dy),
                        hidden: gs.tr == 3 || gs.tr == 7,
                    });
                }
                "Do" => {
                    let Some(name) = o.first().and_then(|x| x.as_name().ok()) else { continue };
                    let Some(xobjs) = self.deref_dict(res, b"XObject") else { continue };
                    let Ok(r) = xobjs.get(name) else { continue };
                    let id = r.as_reference().ok();
                    let Ok((_, obj)) = self.doc.dereference(r) else { continue };
                    let Ok(stream) = obj.as_stream() else { continue };
                    let st = stream.dict.get(b"Subtype").ok().and_then(|x| x.as_name().ok()).unwrap_or(b"");
                    if st == b"Image" {
                        let dim = |k: &[u8]| stream.dict.get(k).ok().and_then(|x| x.as_i64().ok()).unwrap_or(0);
                        out.objects += 1;
                        out.images.push(ImgItem {
                            ext: Ext::of_quad(&gs.ctm, 1.0, 0.0, 1.0),
                            id,
                            w: dim(b"Width").max(0) as u32,
                            h: dim(b"Height").max(0) as u32,
                        });
                    } else if st == b"Form" && depth < 8 {
                        let fm = stream.dict.get(b"Matrix").ok().and_then(|x| x.as_array().ok()).and_then(|a| mat(a));
                        let mut g2 = gs.clone();
                        g2.ctm = mul(&fm.unwrap_or(ID), &gs.ctm);
                        let fres = self.deref_dict(&stream.dict, b"Resources").unwrap_or(res);
                        let Ok(data) = stream.decompressed_content().or_else(|_| Ok::<_, ()>(stream.content.clone()))
                        else {
                            continue;
                        };
                        if let Ok(c) = lopdf::content::Content::decode(&data) {
                            let mut dummy = HashMap::new();
                            self.run_ops(&c.operations, fres, g2, out, max_objects, want_text, depth + 1, &mut dummy);
                        }
                    }
                }
                "BI" | "EI" => {
                    // Inline image: unit square through the CTM.
                    if op.operator == "BI" {
                        out.objects += 1;
                        out.images.push(ImgItem { ext: Ext::of_quad(&gs.ctm, 1.0, 0.0, 1.0), id: None, w: 0, h: 0 });
                    }
                }
                _ => {}
            }
        }
    }

    fn walk_lines(&self, idx: usize) -> Result<(Vec<Run>, Ext, u16)> {
        let (page, rot) = self.boxes(idx);
        let w = self.walk(idx, usize::MAX, true)?;
        Ok((w.runs, page, rot))
    }

    fn hayro(&self) -> Result<&hayro::hayro_syntax::Pdf> {
        self.hayro
            .get_or_init(|| hayro::hayro_syntax::Pdf::new(self.bytes.clone()).map_err(|e| format!("{e:?}")))
            .as_ref()
            .map_err(|e| Error::Backend(format!("hayro: {e}")))
    }
}

/// Advance (text space units * size) and decoded text of one string.
fn advance(font: Option<&FontInfo<'_>>, bytes: &[u8], gs: &Gs, want_text: bool) -> (f32, String) {
    let (two, fc, widths, dw) = match font {
        Some(f) => (f.two_byte, f.first_char, &f.widths[..], f.default_w),
        None => (false, 0, &[][..], 500.0),
    };
    let mut w = 0.0f32;
    let step = if two { 2 } else { 1 };
    for ch in bytes.chunks(step) {
        let code = ch.iter().fold(0i64, |a, b| (a << 8) | *b as i64);
        let gw = if two {
            dw
        } else {
            usize::try_from(code - fc).ok().and_then(|i| widths.get(i)).copied().filter(|v| *v > 0.0).unwrap_or(dw)
        };
        let space = if !two && code == 32 { gs.tw } else { 0.0 };
        w += (gw / 1000.0 * gs.size + gs.tc + space) * gs.tz;
    }
    let text = if want_text {
        match font.and_then(|f| f.enc.as_ref()) {
            Some(enc) => Document::decode_text(enc, bytes).unwrap_or_default(),
            None => String::from_utf8_lossy(bytes).into_owned(),
        }
    } else {
        String::new()
    };
    (w, text)
}

/// Group runs into lines: same baseline direction, close baseline, small gap.
fn group_lines(runs: &[Run]) -> Vec<(String, Ext, f32)> {
    let mut lines: Vec<(String, Ext, f32, (f32, f32), (f32, f32))> = Vec::new();
    for r in runs.iter().filter(|r| !r.hidden && !r.text.trim().is_empty()) {
        let len = (r.dir.0 * r.dir.0 + r.dir.1 * r.dir.1).sqrt().max(1e-6);
        let d = (r.dir.0 / len, r.dir.1 / len);
        let fs = r.size.max(1.0);
        let joined = lines.last_mut().is_some_and(|(text, ext, size, o, ld)| {
            if (ld.0 - d.0).abs() > 0.05 || (ld.1 - d.1).abs() > 0.05 {
                return false;
            }
            // Perpendicular distance of the new origin from the line's baseline.
            let (vx, vy) = (r.origin.0 - o.0, r.origin.1 - o.1);
            let perp = (vx * -d.1 + vy * d.0).abs();
            // Along-line gap from the line's far end.
            let end_along = {
                let corners = [(ext.x0, ext.y0), (ext.x1, ext.y0), (ext.x0, ext.y1), (ext.x1, ext.y1)];
                corners.iter().map(|(x, y)| (x - o.0) * d.0 + (y - o.1) * d.1).fold(f32::MIN, f32::max)
            };
            let along = vx * d.0 + vy * d.1;
            if perp > 0.35 * fs || along < end_along - 2.0 * fs || along > end_along + 3.0 * fs {
                return false;
            }
            if along > end_along + 0.15 * fs && !text.ends_with(' ') && !r.text.starts_with(' ') {
                text.push(' ');
            }
            text.push_str(&r.text);
            ext.add((r.ext.x0, r.ext.y0));
            ext.add((r.ext.x1, r.ext.y1));
            *size = size.max(fs);
            true
        });
        if !joined {
            lines.push((r.text.clone(), r.ext, fs, r.origin, d));
        }
    }
    lines.into_iter().map(|(t, e, s, _, _)| (t, e, s)).collect()
}

impl PdfDoc for LopdfDoc {
    fn page_count(&self) -> usize {
        self.pages.len()
    }

    fn metadata(&self) -> Result<Metadata> {
        let info = self
            .doc
            .trailer
            .get(b"Info")
            .ok()
            .and_then(|o| self.doc.dereference(o).ok())
            .and_then(|(_, o)| o.as_dict().ok());
        let get = |k: &[u8]| {
            info.and_then(|d| d.get(k).ok())
                .and_then(|o| self.doc.dereference(o).ok())
                .and_then(|(_, o)| lopdf::decode_text_string(o).ok())
                .filter(|s| !s.is_empty())
        };
        Ok(Metadata {
            title: get(b"Title"),
            author: get(b"Author"),
            subject: get(b"Subject"),
            keywords: get(b"Keywords"),
            creator: get(b"Creator"),
            producer: get(b"Producer"),
            creation_date: get(b"CreationDate"),
            modification_date: get(b"ModDate"),
            pdf_version: Some(self.doc.version.clone()),
            page_count: self.page_count(),
        })
    }

    fn page_geometry(&self, idx: usize) -> Result<PageGeometry> {
        self.page_id(idx)?;
        let (e, rotation) = self.boxes(idx);
        let (w, h) = (e.x1 - e.x0, e.y1 - e.y0);
        let (width_pt, height_pt) = if rotation % 180 == 90 { (h, w) } else { (w, h) };
        Ok(PageGeometry { width_pt, height_pt, rotation })
    }

    fn render_page(&self, idx: usize, dpi: f32, max_dim: u32) -> Result<DynamicImage> {
        use hayro::vello_cpu::color::palette::css::WHITE;
        use hayro::{PixmapSettings, RenderCache, RenderSettings};
        let pdf = self.hayro()?;
        let page = pdf.pages().get(idx).ok_or_else(|| Error::Backend(format!("hayro: no page {idx}")))?;
        let (w, h) = page.render_dimensions();
        let mut scale = dpi / 72.0;
        let longest = w.max(h) * scale;
        if longest > max_dim as f32 {
            scale *= max_dim as f32 / longest;
        }
        // vello_cpu canvases are u16-sized.
        scale = scale.min(65535.0 / w.max(h).max(1.0));
        let cache = RenderCache::new();
        let pix = hayro::render(
            page,
            &cache,
            &Default::default(),
            &RenderSettings::default(),
            &PixmapSettings { x_scale: scale, y_scale: scale, bg_color: WHITE },
        );
        let (pw, ph) = (pix.width() as u32, pix.height() as u32);
        // White background => alpha is 255 everywhere, premultiplied == straight.
        let buf = pix.data_as_u8_slice().to_vec();
        RgbaImage::from_raw(pw, ph, buf)
            .map(DynamicImage::ImageRgba8)
            .ok_or_else(|| Error::Backend("hayro: bad pixmap size".into()))
    }

    fn content_summary(&self, idx: usize) -> Result<PageContentSummary> {
        let w = self.walk(idx, usize::MAX, true)?;
        let text_chars = w.runs.iter().map(|r| r.text.chars().filter(|c| !c.is_whitespace()).count()).sum();
        Ok(PageContentSummary { text_chars, image_objects: w.images.len(), path_objects: w.paths.len() })
    }

    fn page_text_lines(&self, idx: usize) -> Result<Vec<TextLine>> {
        let (runs, page, rot) = self.walk_lines(idx)?;
        Ok(group_lines(&runs)
            .into_iter()
            .map(|(text, ext, font_size)| TextLine {
                text: text.trim_end().to_string(),
                bbox: self.to_bbox(&ext, &page, rot),
                font_size,
            })
            .collect())
    }

    fn page_images(&self, idx: usize, with_pixels: bool) -> Result<Vec<ImageObject>> {
        let (page, rot) = self.boxes(idx);
        let w = self.walk(idx, usize::MAX, false)?;
        let pid = self.page_id(idx)?;
        // Decoding is only implemented for what lopdf exposes raw: DCT (JPEG) streams
        // are decoded by `image`, others are skipped.
        let decoded: HashMap<ObjectId, DynamicImage> = if with_pixels {
            self.doc
                .get_page_images(pid)
                .unwrap_or_default()
                .into_iter()
                .filter(|im| im.filters.as_ref().is_some_and(|f| f.iter().any(|x| x == "DCTDecode")))
                .filter_map(|im| {
                    pipeline_core::image::load_from_memory_with_format(im.content, pipeline_core::image::ImageFormat::Jpeg)
                        .ok()
                        .map(|d| (im.id, d))
                })
                .collect()
        } else {
            HashMap::new()
        };
        Ok(w
            .images
            .into_iter()
            .map(|im| ImageObject {
                bbox: self.to_bbox(&im.ext, &page, rot),
                width_px: im.w,
                height_px: im.h,
                image: im.id.and_then(|id| decoded.get(&id).cloned()),
            })
            .collect())
    }

    fn text_orientation(&self, idx: usize) -> Result<Option<(u16, f32)>> {
        let (runs, _, rot) = self.walk_lines(idx)?;
        let mut buckets = [0usize; 4];
        let mut total = 0usize;
        for r in &runs {
            let n = r.text.chars().filter(|c| !c.is_whitespace()).count();
            if n == 0 {
                continue;
            }
            // Counter-clockwise baseline angle in user space (y up).
            let ccw = r.dir.1.atan2(r.dir.0).to_degrees();
            let display_cw = (-ccw + rot as f32).rem_euclid(360.0);
            let correction = (360.0 - display_cw).rem_euclid(360.0);
            let b = (((correction + 45.0) / 90.0).floor() as usize) % 4;
            buckets[b] += n;
            total += n;
        }
        if total == 0 {
            return Ok(None);
        }
        let (best, n) = buckets.iter().enumerate().max_by_key(|(_, n)| **n).map(|(i, n)| (i, *n)).unwrap();
        Ok(Some(((best as u16) * 90, n as f32 / total as f32)))
    }

    fn page_scan(&self, idx: usize, opts: &ScanOptions) -> Result<RawPageScan> {
        let (page, rot) = self.boxes(idx);
        let w = self.walk(idx, opts.max_objects, true)?;
        let mut scan = RawPageScan { truncated: w.truncated, ..Default::default() };
        let mut nonws = 0usize;
        for r in &w.runs {
            let n = r.text.chars().filter(|c| !c.is_whitespace()).count();
            if nonws < opts.text_sample_chars {
                if !scan.text_sample.is_empty() && !scan.text_sample.ends_with(' ') {
                    scan.text_sample.push(' ');
                }
                scan.text_sample.push_str(r.text.trim());
                nonws += n;
            }
            scan.texts.push(RawText {
                bbox: self.to_bbox(&r.ext, &page, rot),
                font_size: r.size.max(1.0),
                hidden: r.hidden,
                chars: n,
            });
        }
        for p in &w.paths {
            scan.paths.push(RawPath {
                bbox: self.to_bbox(&p.ext, &page, rot),
                filled: p.filled,
                stroked: p.stroked,
                fill_rgb: p.fill_rgb,
                stroke_rgb: p.stroke_rgb,
                curve_segments: p.curves,
            });
        }
        for im in &w.images {
            scan.images.push(RawImage { bbox: self.to_bbox(&im.ext, &page, rot), width_px: im.w, height_px: im.h });
        }
        // Annotations (links skipped).
        if let Some(annots) = self.page_dict(idx)?.get(b"Annots").ok().and_then(|o| self.doc.dereference(o).ok()) {
            if let Ok(arr) = annots.1.as_array() {
                for a in arr {
                    let Some(d) = self.doc.dereference(a).ok().and_then(|(_, o)| o.as_dict().ok()) else { continue };
                    let st = d.get(b"Subtype").ok().and_then(|x| x.as_name().ok()).unwrap_or(b"");
                    let kind = match st {
                        b"Link" | b"Popup" => continue,
                        b"Stamp" => "stamp",
                        b"Widget" => "widget",
                        b"Ink" => "ink",
                        b"FreeText" => "freetext",
                        b"Highlight" => "highlight",
                        b"Text" => "text",
                        _ => "other",
                    };
                    let r: Vec<f32> = d
                        .get(b"Rect")
                        .ok()
                        .and_then(|o| o.as_array().ok())
                        .map(|a| a.iter().filter_map(|o| o.as_float().ok()).collect())
                        .unwrap_or_default();
                    if r.len() != 4 {
                        continue;
                    }
                    let e = Ext { x0: r[0].min(r[2]), y0: r[1].min(r[3]), x1: r[0].max(r[2]), y1: r[1].max(r[3]) };
                    scan.annotations.push(RawAnnotation { bbox: self.to_bbox(&e, &page, rot), kind: kind.into() });
                }
            }
        }
        Ok(scan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_order() {
        // translate then scale: point (1,1) -> (2,2) -> (20,20)
        let t = [1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        let s = [10.0, 0.0, 0.0, 10.0, 0.0, 0.0];
        assert_eq!(apply(&mul(&t, &s), 1.0, 1.0), (20.0, 20.0));
    }

    #[test]
    fn cmyk_black() {
        assert_eq!(rgb_of(&[0.0, 0.0, 0.0, 1.0]), Some([0, 0, 0]));
        assert_eq!(rgb_of(&[1.0]), Some([255, 255, 255]));
    }
}
