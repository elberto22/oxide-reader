//! Opening comics (archives, PDFs, EPUBs, image folders, MangaDex chapters) and decoding pages.


use anyhow::{Context, Result, anyhow, bail};
use image::RgbaImage;
use pdfium_render::prelude::*;
use serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    fs::{self, File},
    hash::{Hash, Hasher},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};

const ARCHIVE_EXTS: &[&str] = &["cbz", "zip", "cbr", "rar", "cb7", "7z", "pdf", "epub"];
const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp", "tif", "tiff"];

fn ext(p: &Path) -> String {
    p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

pub fn is_image(p: &Path) -> bool {
    IMAGE_EXTS.contains(&ext(p).as_str())
}

pub fn is_archive(p: &Path) -> bool {
    p.is_file() && ARCHIVE_EXTS.contains(&ext(p).as_str())
}

/// Image files directly inside `dir`, in natural order.
pub fn images_in(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_image(p))
        .collect();
    v.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
    v
}

/// Image files anywhere under `dir` (extracted archives may nest pages in folders).
fn images_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            images_recursive(&p, out);
        } else if is_image(&p) {
            out.push(p);
        }
    }
}

/// Recursively finds comics under `root`: archive files and folders that directly hold images.
pub fn scan(root: &Path, out: &mut Vec<PathBuf>) {
    let mut has_images = false;
    for e in fs::read_dir(root).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            scan(&p, out);
        } else if is_archive(&p) {
            out.push(p);
        } else if is_image(&p) {
            has_images = true;
        }
    }
    if has_images {
        out.push(root.to_path_buf());
    }
}

/// "page2" < "page10".
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut s = String::new();
                    while let Some(c) = it.peek().copied().filter(char::is_ascii_digit) {
                        s.push(c);
                        it.next();
                    }
                    s
                };
                let (na, nb) = (take(&mut a), take(&mut b));
                let (ta, tb) = (na.trim_start_matches('0'), nb.trim_start_matches('0'));
                let o = ta.len().cmp(&tb.len()).then(ta.cmp(tb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                let o = x.to_lowercase().cmp(y.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                a.next();
                b.next();
            }
        }
    }
}

pub fn path_hash(p: &Path) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    p.hash(&mut h);
    h.finish()
}

fn pdfium() -> Result<&'static Pdfium> {
    static PDFIUM: OnceLock<Result<Pdfium, String>> = OnceLock::new();
    PDFIUM
        .get_or_init(|| {
            let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
            exe_dir
                .ok_or(PdfiumError::LoadLibraryFunctionNameError("exe dir".into()))
                .and_then(|d| Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(&d)))
                .or_else(|_| Pdfium::bind_to_system_library())
                .map(Pdfium::new)
                .map_err(|_| "PDF support needs pdfium.dll next to oxide-reader.exe".to_string())
        })
        .as_ref()
        .map_err(|e| anyhow!("{e}"))
}

pub enum Source {
    Zip(zip::ZipArchive<File>, Vec<String>),
    Files(Vec<PathBuf>),
    Pdf(PdfDocument<'static>),
    /// Online chapter: page URLs, refreshed if the image server link expires.
    Remote(crate::mangadex::Prefetch),
}

impl Source {
    /// `temp` is where RAR/7z archives get extracted (they lack cheap random access).
    pub fn open(path: &Path, temp: &Path) -> Result<Source> {
        if let Some((_, chapter)) = crate::mangadex::parse_path(path) {
            let urls = crate::mangadex::chapter_pages(&chapter)?;
            if urls.is_empty() {
                bail!("this chapter has no pages on MangaDex (it may be hosted on another site)");
            }
            return Ok(Source::Remote(crate::mangadex::Prefetch::start(chapter, urls)));
        }
        if path.is_dir() {
            return Ok(Source::Files(images_in(path)));
        }
        let src = match ext(path).as_str() {
            "cbz" | "zip" => {
                let z = zip::ZipArchive::new(File::open(path)?)?;
                let mut names: Vec<String> =
                    z.file_names().flatten().filter(|n| is_image(Path::new(n.as_ref()))).map(|n| n.into_owned()).collect();
                names.sort_by(|a, b| natural_cmp(a, b));
                Source::Zip(z, names)
            }
            "epub" => {
                let mut z = zip::ZipArchive::new(File::open(path)?)?;
                let names = epub_pages(&mut z)?;
                Source::Zip(z, names)
            }
            "cbr" | "rar" | "cb7" | "7z" => {
                let dir = temp.join(format!("{:016x}", path_hash(path)));
                if !dir.exists() {
                    // Unique per call: the reader and thumbnail threads may extract the same file at once.
                    static N: AtomicU64 = AtomicU64::new(0);
                    let tmp = dir.with_extension(format!("part{}", N.fetch_add(1, Relaxed)));
                    fs::create_dir_all(&tmp)?;
                    let res = if matches!(ext(path).as_str(), "cbr" | "rar") {
                        extract_rar(path, &tmp)
                    } else {
                        sevenz_rust2::decompress_file(path, &tmp).context("7z extraction failed")
                    };
                    // Rename only when complete so a half-extracted folder is never reused.
                    if res.is_err() || (fs::rename(&tmp, &dir).is_err() && dir.exists()) {
                        let _ = fs::remove_dir_all(&tmp);
                    }
                    res?;
                }
                let mut files = Vec::new();
                images_recursive(&dir, &mut files);
                files.sort_by(|a, b| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()));
                Source::Files(files)
            }
            "pdf" => Source::Pdf(pdfium()?.load_pdf_from_file(path, None)?),
            e => bail!("unsupported file type .{e}"),
        };
        if src.len() == 0 {
            bail!("no pages found");
        }
        Ok(src)
    }

    pub fn len(&self) -> usize {
        match self {
            Source::Zip(_, n) => n.len(),
            Source::Files(f) => f.len(),
            Source::Pdf(d) => d.pages().len() as usize,
            Source::Remote(p) => p.len(),
        }
    }

    pub fn page(&mut self, i: usize) -> Result<RgbaImage> {
        let bytes = match self {
            Source::Zip(z, names) => {
                let mut buf = Vec::new();
                z.by_name(&names[i])?.read_to_end(&mut buf)?;
                buf
            }
            Source::Files(f) => fs::read(&f[i])?,
            Source::Remote(p) => p.get(i)?,
            Source::Pdf(d) => {
                let page = d.pages().get(i as i32)?;
                let cfg = PdfRenderConfig::new().set_target_width(2000).set_maximum_height(4000);
                let bmp = page.render_with_config(&cfg)?;
                let (w, h) = (bmp.width() as u32, bmp.height() as u32);
                return RgbaImage::from_raw(w, h, bmp.as_rgba_bytes()).ok_or(anyhow!("bad PDF bitmap"));
            }
        };
        Ok(image::load_from_memory(&bytes)?.to_rgba8())
    }
}

fn zip_text(z: &mut zip::ZipArchive<File>, name: &str) -> Result<String> {
    let mut s = String::new();
    z.by_name(name).with_context(|| format!("EPUB is missing {name}"))?.read_to_string(&mut s)?;
    Ok(s)
}

/// Resolves `rel` against the folder of `base` inside a zip ("OEBPS/text/p1.xhtml" + "../img/1.jpg").
fn zip_join(base: &str, rel: &str) -> String {
    let rel = rel.split('#').next().unwrap_or("").replace("%20", " ");
    let mut parts: Vec<&str> = base.split('/').collect();
    parts.pop();
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// Image references (`<img src>`, SVG `<image href>`) in an XHTML document, in order.
fn img_refs(html: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for (i, _) in html.match_indices('<') {
        let rest = &html[i + 1..];
        if !(rest.starts_with("img") || rest.starts_with("image")) {
            continue;
        }
        let tag = &rest[..rest.find('>').unwrap_or(rest.len())];
        for attr in ["src=", "xlink:href=", "href="] {
            if let Some(p) = tag.find(attr) {
                let v = &tag[p + attr.len()..];
                if let Some(q) = v.chars().next().filter(|c| *c == '"' || *c == '\'') {
                    out.extend(v[1..].split(q).next());
                    break;
                }
            }
        }
    }
    out
}

/// Pages of an EPUB in reading (spine) order: image items and the images inside each XHTML page.
/// shortcut: text-only (novel) EPUBs have no images and are rejected; a text renderer would be needed.
fn epub_pages(z: &mut zip::ZipArchive<File>) -> Result<Vec<String>> {
    let container = zip_text(z, "META-INF/container.xml")?;
    let doc = roxmltree::Document::parse(&container)?;
    let opf_path = doc
        .descendants()
        .find(|n| n.has_tag_name("rootfile"))
        .and_then(|n| n.attribute("full-path"))
        .ok_or(anyhow!("EPUB has no rootfile"))?
        .to_string();
    let opf = zip_text(z, &opf_path)?;
    let doc = roxmltree::Document::parse(&opf)?;
    let manifest: std::collections::HashMap<&str, (&str, &str)> = doc
        .descendants()
        .filter(|n| n.has_tag_name("item"))
        .filter_map(|n| Some((n.attribute("id")?, (n.attribute("href")?, n.attribute("media-type").unwrap_or("")))))
        .collect();
    let mut pages = Vec::new();
    for idref in doc.descendants().filter(|n| n.has_tag_name("itemref")).filter_map(|n| n.attribute("idref")) {
        let Some(&(href, kind)) = manifest.get(idref) else { continue };
        let item = zip_join(&opf_path, href);
        if kind.starts_with("image/") {
            pages.push(item);
        } else if let Ok(html) = zip_text(z, &item) {
            pages.extend(img_refs(&html).into_iter().map(|r| zip_join(&item, r)));
        }
    }
    pages.dedup();
    if pages.is_empty() {
        bail!("this EPUB has no images (text-only books are not supported yet)");
    }
    Ok(pages)
}

/// Chapter number from a name like "Vol.2 Ch.15.5", "c012", "Chapter 7" or "Berserk 101".
pub fn chapter_number(name: &str) -> Option<f32> {
    let lower = name.to_lowercase();
    let num_at = |s: &str| -> Option<f32> {
        let s = s.trim_start_matches(['.', ' ', '_', '-', '#']);
        let end = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
        s[..end].trim_end_matches('.').parse().ok()
    };
    for key in ["chapter", "chap", "ch", "c"] {
        for (i, _) in lower.match_indices(key) {
            let before_ok = i == 0 || !lower.as_bytes()[i - 1].is_ascii_alphabetic();
            if let Some(n) = num_at(&lower[i + key.len()..]).filter(|_| before_ok) {
                return Some(n);
            }
        }
    }
    // Otherwise the last number in the name, unless it is a volume ("Vol. 3" is not chapter 3).
    if lower.contains("vol") {
        return None;
    }
    let digits: Vec<(usize, &str)> = lower.match_indices(|c: char| c.is_ascii_digit()).collect();
    let (last, _) = *digits.last()?;
    let start = lower[..=last].rfind(|c: char| !(c.is_ascii_digit() || c == '.')).map_or(0, |i| i + 1);
    num_at(&lower[start..])
}

fn extract_rar(path: &Path, dest: &Path) -> Result<()> {
    let mut a = unrar::Archive::new(path).open_for_processing().map_err(|e| anyhow!("{e}"))?;
    while let Some(h) = a.read_header().map_err(|e| anyhow!("{e}"))? {
        a = if h.entry().is_file() { h.extract_with_base(dest) } else { h.skip() }
            .map_err(|e| anyhow!("{e}"))?;
    }
    Ok(())
}

/// Image resampling, as in OpenComic's "image interpolation" setting.
/// Nearest/Linear are done by the GPU; the others resample on the CPU to the exact display size.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum Interp {
    Nearest,
    Linear,
    Cubic,
    Gaussian,
    Lanczos3,
}

impl Interp {
    pub const ALL: [Interp; 5] = [Interp::Nearest, Interp::Linear, Interp::Cubic, Interp::Gaussian, Interp::Lanczos3];
    pub fn on_cpu(self) -> bool {
        !matches!(self, Interp::Nearest | Interp::Linear)
    }
}

/// Everything that changes how a decoded page is turned into pixels on screen.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct Look {
    pub interp: Interp,
    pub brightness: f32, // -1..1
    pub contrast: f32,   // 0..2, 1 = unchanged
    pub grayscale: bool,
    #[serde(default = "one")]
    pub saturation: f32, // 0..2, 1 = unchanged
    #[serde(default)]
    pub invert: bool,
}

fn one() -> f32 {
    1.0
}

impl Default for Look {
    fn default() -> Self {
        Look { interp: Interp::Linear, brightness: 0.0, contrast: 1.0, grayscale: false, saturation: 1.0, invert: false }
    }
}

/// Resize (when `target` is set) and color-adjust a page.
pub fn process(img: &RgbaImage, target: Option<[u32; 2]>, max_side: u32, look: &Look) -> RgbaImage {
    use image::imageops::FilterType as F;
    let (w, h) = img.dimensions();
    let [mut tw, mut th] = target.unwrap_or([w, h]);
    // shortcut: pages taller than the GPU texture limit get scaled down, tile them if long webtoon strips look blurry.
    let fit = (max_side as f32 / tw.max(th) as f32).min(1.0);
    tw = ((tw as f32 * fit) as u32).max(1);
    th = ((th as f32 * fit) as u32).max(1);
    let mut out = if (tw, th) == (w, h) {
        img.clone()
    } else {
        let f = match look.interp {
            Interp::Nearest => F::Nearest,
            Interp::Linear => F::Triangle,
            Interp::Cubic => F::CatmullRom,
            Interp::Gaussian => F::Gaussian,
            Interp::Lanczos3 => F::Lanczos3,
        };
        image::imageops::resize(img, tw, th, f)
    };
    if look.brightness != 0.0 || look.contrast != 1.0 || look.grayscale || look.saturation != 1.0 || look.invert {
        let sat = if look.grayscale { 0.0 } else { look.saturation };
        for p in out.pixels_mut() {
            let mut c = [p[0], p[1], p[2]].map(|v| v as f32 / 255.0);
            let luma = 0.299 * c[0] + 0.587 * c[1] + 0.114 * c[2];
            c = c.map(|v| luma + (v - luma) * sat);
            if look.invert {
                c = c.map(|v| 1.0 - v);
            }
            for (i, v) in c.iter().enumerate() {
                p[i] = (((v - 0.5) * look.contrast + 0.5 + look.brightness).clamp(0.0, 1.0) * 255.0) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chapter_numbers() {
        assert_eq!(chapter_number("Vol.2 Ch.15.5 - The End"), Some(15.5));
        assert_eq!(chapter_number("one_piece_c012"), Some(12.0));
        assert_eq!(chapter_number("Chapter 7"), Some(7.0));
        assert_eq!(chapter_number("Berserk 101"), Some(101.0));
        assert_eq!(chapter_number("Oneshot"), None);
        assert_eq!(chapter_number("Series Vol. 3"), None);
    }

    #[test]
    fn epub_paths() {
        assert_eq!(zip_join("OEBPS/content.opf", "text/p1.xhtml"), "OEBPS/text/p1.xhtml");
        assert_eq!(zip_join("OEBPS/text/p1.xhtml", "../img/a%201.jpg#x"), "OEBPS/img/a 1.jpg");
        assert_eq!(img_refs(r#"<p/><img class="x" src="../i/1.jpg"/><svg><image xlink:href='2.png'/></svg>"#), ["../i/1.jpg", "2.png"]);
    }

    #[test]
    fn natural_order() {
        let mut v = vec!["p10.jpg", "p2.jpg", "P1.jpg", "p02b.jpg", "cover.jpg"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["cover.jpg", "P1.jpg", "p2.jpg", "p02b.jpg", "p10.jpg"]);
    }

    #[test]
    fn color_adjust() {
        let img = RgbaImage::from_pixel(2, 2, image::Rgba([100, 150, 200, 255]));
        let look = Look { grayscale: true, ..Look::default() };
        let out = process(&img, None, 4096, &look);
        let p = out.get_pixel(0, 0);
        assert!(p[0] == p[1] && p[1] == p[2] && p[3] == 255);
        let big = process(&img, Some([8, 8]), 4, &Look::default());
        assert_eq!(big.dimensions(), (4, 4)); // clamped to max texture side
    }
}
