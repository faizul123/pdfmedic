//! MuPDF backend (via `mupdf` 0.8, MuPDF built from source and linked statically).
//!
//! MuPDF page space is already top-left origin, y down, with `/Rotate` applied,
//! so boxes only need the page-bounds offset removed.
//!
//! License: MuPDF is AGPL-3.0 (or commercial). This crate is opt-in
//! (`pdfpipe` feature `mupdf`) so the default build stays permissive.

use mupdf::pdf::{PdfAnnotationType, PdfDocument, PdfPage};
use mupdf::drawing::{DrawingItem, DrawingType};
use mupdf::text_page::TextBlockType;
use mupdf::{Colorspace, Matrix, MetadataName, Page, Rect, TextPageFlags};
use pipeline_core::image::{DynamicImage, GrayImage, RgbImage, RgbaImage};
use pipeline_core::{
    BBox, Error, ImageObject, Metadata, PageContentSummary, PageGeometry, PdfBackend, PdfDoc, RawAnnotation,
    RawImage, RawPageScan, RawPath, RawText, Result, ScanOptions, TextLine,
};
use std::path::Path;

pub struct MupdfBackend;

fn be<E: std::fmt::Display>(e: E) -> Error {
    Error::Backend(e.to_string())
}

impl PdfBackend for MupdfBackend {
    fn name(&self) -> &'static str {
        "mupdf"
    }

    fn open<'a>(&'a self, path: &Path) -> Result<Box<dyn PdfDoc + 'a>> {
        let p = path.to_str().ok_or_else(|| Error::Backend("non-UTF-8 path".into()))?;
        let doc = PdfDocument::open(p).map_err(be)?;
        Ok(Box::new(MupdfDoc { doc }))
    }
}

struct MupdfDoc {
    doc: PdfDocument,
}

fn bbox(r: &Rect, origin: &Rect) -> BBox {
    BBox { x0: r.x0 - origin.x0, y0: r.y0 - origin.y0, x1: r.x1 - origin.x0, y1: r.y1 - origin.y0 }
}

fn rgb(c: Option<[f32; 3]>) -> Option<[u8; 3]> {
    c.map(|c| c.map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8))
}

fn pixmap_to_image(pix: &mupdf::Pixmap) -> Option<DynamicImage> {
    let (w, h, n) = (pix.width(), pix.height(), pix.n() as usize);
    let stride = pix.stride() as usize;
    let s = pix.samples();
    let mut buf = Vec::with_capacity((w * h) as usize * n);
    for row in 0..h as usize {
        buf.extend_from_slice(&s[row * stride..row * stride + w as usize * n]);
    }
    match n {
        1 => GrayImage::from_raw(w, h, buf).map(DynamicImage::ImageLuma8),
        3 => RgbImage::from_raw(w, h, buf).map(DynamicImage::ImageRgb8),
        4 => RgbaImage::from_raw(w, h, buf).map(DynamicImage::ImageRgba8),
        _ => None,
    }
}

impl MupdfDoc {
    fn page(&self, idx: usize) -> Result<Page> {
        self.doc.load_page(idx as i32).map_err(be)
    }

    fn text_page(&self, page: &Page, images: bool) -> Result<mupdf::TextPage> {
        let mut f = TextPageFlags::PRESERVE_LIGATURES | TextPageFlags::PRESERVE_WHITESPACE;
        if images {
            f |= TextPageFlags::PRESERVE_IMAGES;
        }
        page.to_text_page(f).map_err(be)
    }

    fn rotation(page: Page) -> u16 {
        PdfPage::try_from(page)
            .ok()
            .and_then(|p| p.rotation().ok())
            .map(|r| (r.rem_euclid(360) / 90 * 90) as u16)
            .unwrap_or(0)
    }
}

impl PdfDoc for MupdfDoc {
    fn page_count(&self) -> usize {
        self.doc.page_count().unwrap_or(0).max(0) as usize
    }

    fn metadata(&self) -> Result<Metadata> {
        let get = |n| self.doc.metadata(n).ok().filter(|s: &String| !s.is_empty());
        Ok(Metadata {
            title: get(MetadataName::Title),
            author: get(MetadataName::Author),
            subject: get(MetadataName::Subject),
            keywords: get(MetadataName::Keywords),
            creator: get(MetadataName::Creator),
            producer: get(MetadataName::Producer),
            creation_date: get(MetadataName::CreationDate),
            modification_date: get(MetadataName::ModDate),
            pdf_version: get(MetadataName::Format),
            page_count: self.page_count(),
        })
    }

    fn page_geometry(&self, idx: usize) -> Result<PageGeometry> {
        let page = self.page(idx)?;
        let b = page.bounds().map_err(be)?;
        Ok(PageGeometry { width_pt: b.x1 - b.x0, height_pt: b.y1 - b.y0, rotation: Self::rotation(page) })
    }

    fn render_page(&self, idx: usize, dpi: f32, max_dim: u32) -> Result<DynamicImage> {
        let page = self.page(idx)?;
        let b = page.bounds().map_err(be)?;
        let mut scale = dpi / 72.0;
        let longest = (b.x1 - b.x0).max(b.y1 - b.y0) * scale;
        if longest > max_dim as f32 {
            scale *= max_dim as f32 / longest;
        }
        let pix = page.to_pixmap(&Matrix::new_scale(scale, scale), &Colorspace::device_rgb(), false, true).map_err(be)?;
        pixmap_to_image(&pix).ok_or_else(|| Error::Backend("mupdf: unexpected pixmap layout".into()))
    }

    fn content_summary(&self, idx: usize) -> Result<PageContentSummary> {
        let page = self.page(idx)?;
        let tp = self.text_page(&page, true)?;
        let (mut text_chars, mut image_objects) = (0, 0);
        for blk in tp.blocks() {
            match blk.r#type() {
                TextBlockType::Image => image_objects += 1,
                _ => {
                    for l in blk.lines() {
                        text_chars += l.chars().filter(|c| c.char().is_some_and(|c| !c.is_whitespace())).count();
                    }
                }
            }
        }
        let path_objects = page.drawings().map_err(be)?.len();
        Ok(PageContentSummary { text_chars, image_objects, path_objects })
    }

    fn page_text_lines(&self, idx: usize) -> Result<Vec<TextLine>> {
        let page = self.page(idx)?;
        let origin = page.bounds().map_err(be)?;
        let tp = self.text_page(&page, false)?;
        let mut out = Vec::new();
        for blk in tp.blocks() {
            if !matches!(blk.r#type(), TextBlockType::Text) {
                continue;
            }
            for l in blk.lines() {
                let text: String = l.chars().filter_map(|c| c.char()).collect();
                if text.trim().is_empty() {
                    continue;
                }
                let font_size = l.chars().next().map(|c| c.size()).unwrap_or(0.0);
                out.push(TextLine { text: text.trim_end().to_string(), bbox: bbox(&l.bounds(), &origin), font_size });
            }
        }
        Ok(out)
    }

    fn page_images(&self, idx: usize, with_pixels: bool) -> Result<Vec<ImageObject>> {
        let page = self.page(idx)?;
        let origin = page.bounds().map_err(be)?;
        let tp = self.text_page(&page, true)?;
        let mut out = Vec::new();
        for blk in tp.blocks() {
            if !matches!(blk.r#type(), TextBlockType::Image) {
                continue;
            }
            let img = blk.image();
            let (w, h) = img.as_ref().map(|i| (i.width(), i.height())).unwrap_or((0, 0));
            let image = if with_pixels {
                img.and_then(|i| i.to_pixmap().ok()).and_then(|p| pixmap_to_image(&p))
            } else {
                None
            };
            out.push(ImageObject { bbox: bbox(&blk.bounds(), &origin), width_px: w, height_px: h, image });
        }
        Ok(out)
    }

    fn text_orientation(&self, idx: usize) -> Result<Option<(u16, f32)>> {
        let page = self.page(idx)?;
        let tp = self.text_page(&page, false)?;
        let mut buckets = [0usize; 4];
        let mut total = 0usize;
        for blk in tp.blocks() {
            for l in blk.lines() {
                for c in l.chars() {
                    if !c.char().is_some_and(|c| !c.is_whitespace()) {
                        continue;
                    }
                    let q = c.quad();
                    // Displayed space is y-down, so atan2 gives the clockwise angle.
                    let cw = (q.ur.y - q.ul.y).atan2(q.ur.x - q.ul.x).to_degrees().rem_euclid(360.0);
                    let correction = (360.0 - cw).rem_euclid(360.0);
                    buckets[(((correction + 45.0) / 90.0).floor() as usize) % 4] += 1;
                    total += 1;
                }
            }
        }
        if total == 0 {
            return Ok(None);
        }
        let (best, n) = buckets.iter().enumerate().max_by_key(|(_, n)| **n).map(|(i, n)| (i, *n)).unwrap();
        Ok(Some(((best as u16) * 90, n as f32 / total as f32)))
    }

    fn page_scan(&self, idx: usize, opts: &ScanOptions) -> Result<RawPageScan> {
        let page = self.page(idx)?;
        let origin = page.bounds().map_err(be)?;
        let mut scan = RawPageScan::default();
        let tp = self.text_page(&page, true)?;
        let mut nonws = 0usize;
        let mut objects = 0usize;
        for blk in tp.blocks() {
            if objects >= opts.max_objects {
                scan.truncated = true;
                break;
            }
            match blk.r#type() {
                TextBlockType::Image => {
                    let (w, h) = blk.image().map(|i| (i.width(), i.height())).unwrap_or((0, 0));
                    scan.images.push(RawImage { bbox: bbox(&blk.bounds(), &origin), width_px: w, height_px: h });
                    objects += 1;
                }
                _ => {
                    for l in blk.lines() {
                        let mut n = 0usize;
                        let mut size = 0.0f32;
                        // MuPDF reports neither FILLED nor STROKED for render-mode-3 text.
                        let mut visible = false;
                        for c in l.chars() {
                            let Some(ch) = c.char() else { continue };
                            size = size.max(c.size());
                            let fl = c.flags();
                            visible |= fl.intersects(mupdf::TextCharFlags::FILLED | mupdf::TextCharFlags::STROKED);
                            if !ch.is_whitespace() {
                                n += 1;
                            }
                            if nonws < opts.text_sample_chars {
                                scan.text_sample.push(ch);
                                if !ch.is_whitespace() {
                                    nonws += 1;
                                }
                            }
                        }
                        if !scan.text_sample.ends_with(' ') {
                            scan.text_sample.push(' ');
                        }
                        scan.texts.push(RawText {
                            bbox: bbox(&l.bounds(), &origin),
                            font_size: size.max(1.0),
                            hidden: !visible && n > 0,
                            chars: n,
                        });
                        objects += 1;
                    }
                }
            }
        }
        for d in page.drawings().map_err(be)? {
            if objects >= opts.max_objects {
                scan.truncated = true;
                break;
            }
            let filled = matches!(d.drawing_type, DrawingType::Fill | DrawingType::FillStroke);
            let stroked = matches!(d.drawing_type, DrawingType::Stroke | DrawingType::FillStroke);
            scan.paths.push(RawPath {
                bbox: bbox(&d.rect, &origin),
                filled,
                stroked,
                fill_rgb: if filled { rgb(d.fill) } else { None },
                stroke_rgb: if stroked { rgb(d.color) } else { None },
                curve_segments: d.items.iter().filter(|i| matches!(i, DrawingItem::Curve(..))).count(),
            });
            objects += 1;
        }
        if let Ok(pp) = PdfPage::try_from(page) {
            for a in pp.annotations() {
                let kind = match a.r#type() {
                    Ok(PdfAnnotationType::Link) | Ok(PdfAnnotationType::Popup) => continue,
                    Ok(PdfAnnotationType::Stamp) => "stamp",
                    Ok(PdfAnnotationType::Widget) => "widget",
                    Ok(PdfAnnotationType::Ink) => "ink",
                    Ok(PdfAnnotationType::FreeText) => "freetext",
                    Ok(PdfAnnotationType::Highlight) => "highlight",
                    Ok(PdfAnnotationType::Text) => "text",
                    _ => "other",
                };
                if let Ok(r) = a.bounds() {
                    scan.annotations.push(RawAnnotation { bbox: bbox(&r, &origin), kind: kind.into() });
                }
            }
        }
        Ok(scan)
    }
}
