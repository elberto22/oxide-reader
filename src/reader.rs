//! The reading view (one per tab). Pages are decoded on a background thread so turning pages never blocks the UI.

use crate::colorize::Colorizer;
use crate::db::Db;
use crate::input::{Cmd, Keymap};
use crate::source::{Interp, Look, Source, process};
use eframe::egui::{self, Color32, Rect, RichText, Sense, TextureHandle, TextureOptions, pos2, vec2};
use image::RgbaImage;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{Receiver, Sender, channel},
    },
};

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum Layout {
    Single,
    Double,
    Webtoon,
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum Fit {
    Page,
    Width,
    Height,
    Original,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadSettings {
    pub layout: Layout,
    pub rtl: bool,
    pub fit: Fit,
    pub look: Look,
}

impl Default for ReadSettings {
    fn default() -> Self {
        ReadSettings { layout: Layout::Single, rtl: false, fit: Fit::Page, look: Look::default() }
    }
}

/// Another chapter of the same series, for "next/previous chapter".
#[derive(Clone)]
pub struct ChapterRef {
    pub path: PathBuf,
    pub title: String,
    pub number: Option<f32>,
}

/// What a texture was produced for; a page is re-requested when this changes.
#[derive(Clone, Copy, PartialEq)]
struct Want {
    target: Option<[u32; 2]>,
    max_side: u32,
    look: Look,
    color: bool,
}

enum Req {
    Open(PathBuf, u64),
    Model(Option<PathBuf>),
    Page(u64, usize, Want),
}

enum Resp {
    Opened(u64, Result<usize, String>),
    Page(u64, usize, Want, [u32; 2], Result<egui::ColorImage, String>),
}

fn worker(rx: Receiver<Req>, tx: Sender<Resp>, ctx: egui::Context, temp: PathBuf) {
    let mut src: Option<Source> = None;
    let mut generation = 0;
    // (page, colorized) → decoded image; a few kept so zoom/filter changes do not re-decode.
    let mut decoded: VecDeque<((usize, bool), Arc<RgbaImage>)> = VecDeque::new();
    let mut model: Option<PathBuf> = None;
    let mut colorizer: Option<Result<Colorizer, String>> = None;
    while let Ok(first) = rx.recv() {
        let mut batch: Vec<Req> = std::iter::once(first).chain(rx.try_iter()).collect();
        for r in &batch {
            if let Req::Model(m) = r
                && *m != model
            {
                model = m.clone();
                colorizer = None;
                decoded.retain(|((_, c), _)| !c);
            }
        }
        // Only the newest Open matters; requests queued before it are for the old comic.
        if let Some(pos) = batch.iter().rposition(|r| matches!(r, Req::Open(..))) {
            let Req::Open(path, g) = batch.drain(..=pos).last().unwrap() else { unreachable!() };
            generation = g;
            decoded.clear();
            let res = Source::open(&path, &temp);
            let _ = tx.send(Resp::Opened(generation, res.as_ref().map(Source::len).map_err(|e| e.to_string())));
            ctx.request_repaint();
            src = res.ok();
        }
        for (n, req) in batch.iter().enumerate() {
            let Req::Page(g, idx, want) = *req else { continue };
            let superseded = batch[n + 1..].iter().any(|r| matches!(r, Req::Page(_, i, _) if *i == idx));
            let Some(src) = src.as_mut().filter(|_| g == generation && !superseded) else { continue };
            let mut get = |key: (usize, bool)| -> anyhow::Result<Arc<RgbaImage>> {
                if let Some((_, img)) = decoded.iter().find(|(k, _)| *k == key) {
                    return Ok(img.clone());
                }
                let img = src.page(key.0)?;
                let img = if key.1 {
                    let path = model.as_ref().ok_or(anyhow::anyhow!("Choose a colorizing model in Settings first"))?;
                    let c = colorizer.get_or_insert_with(|| Colorizer::load(path).map_err(|e| e.to_string()));
                    c.as_mut().map_err(|e| anyhow::anyhow!("{e}"))?.run(&img)?
                } else {
                    img
                };
                let img = Arc::new(img);
                decoded.push_front((key, img.clone()));
                decoded.truncate(6);
                Ok(img)
            };
            let raw = get((idx, want.color));
            let orig = raw.as_ref().map(|r| [r.width(), r.height()]).unwrap_or([1, 1]);
            let img = raw.map_err(|e| e.to_string()).map(|r| {
                let out = process(&r, want.target, want.max_side, &want.look);
                egui::ColorImage::from_rgba_unmultiplied([out.width() as _, out.height() as _], out.as_raw())
            });
            let _ = tx.send(Resp::Page(generation, idx, want, orig, img));
            ctx.request_repaint();
        }
    }
}

struct Tex {
    handle: TextureHandle,
    want: Want,
}

pub struct Reader {
    pub path: PathBuf,
    pub title: String,
    /// Key for presets and tracking links: the containing folder, or "mangadex:<id>".
    pub series: String,
    pub chapters: Vec<ChapterRef>,
    pub len: usize,
    pub page: usize,
    pub error: Option<String>,
    pub bookmarks: Vec<usize>,
    /// Per-series settings; None means the global defaults are used.
    pub preset: Option<ReadSettings>,
    /// Set once the last page has been reached, so tracking updates only once per chapter.
    pub finished: bool,
    pub colorize: bool,
    generation: u64,
    tx: Sender<Req>,
    rx: Receiver<Resp>,
    tex: HashMap<usize, Tex>,
    sizes: HashMap<usize, [u32; 2]>,
    errors: HashMap<usize, String>,
    pending: Vec<(usize, Want)>,
    zoom: f32,
    show_bars: bool,
    scroll_to: Option<usize>,
    scroll_by: f32,
    wheel: f32,
    model_sent: Option<Option<PathBuf>>,
    pending_chapter: Option<usize>,
}

pub enum Action {
    None,
    /// An app-level command (back to library, tab switching).
    Cmd(Cmd),
    /// Open `chapters[i]` in this tab.
    Chapter(usize),
}

/// Start page of the double-page spread containing `p` (page 0, the cover, is shown alone).
fn spread_start(p: usize) -> usize {
    if p == 0 { 0 } else { p - (1 - p % 2) }
}

fn step(layout: Layout, page: usize, forward: bool, len: usize) -> usize {
    let p = match (layout, forward) {
        (Layout::Double, true) => if page == 0 { 1 } else { spread_start(page) + 2 },
        (Layout::Double, false) => if spread_start(page) <= 1 { 0 } else { spread_start(page) - 2 },
        (_, true) => page + 1,
        (_, false) => page.saturating_sub(1),
    };
    p.min(len.saturating_sub(1))
}

impl Reader {
    pub fn new(ctx: &egui::Context, temp: PathBuf) -> Reader {
        let (tx, wrx) = channel();
        let (wtx, rx) = channel();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || worker(wrx, wtx, ctx2, temp));
        Reader {
            path: PathBuf::new(),
            title: String::new(),
            series: String::new(),
            chapters: vec![],
            len: 0,
            page: 0,
            error: None,
            bookmarks: vec![],
            preset: None,
            finished: false,
            colorize: false,
            generation: 0,
            tx,
            rx,
            tex: HashMap::new(),
            sizes: HashMap::new(),
            errors: HashMap::new(),
            pending: vec![],
            zoom: 1.0,
            show_bars: true,
            scroll_to: None,
            scroll_by: 0.0,
            wheel: 0.0,
            model_sent: None,
            pending_chapter: None,
        }
    }

    pub fn open(&mut self, path: &Path, page: usize, bookmarks: Vec<usize>) {
        self.generation += 1;
        let _ = self.tx.send(Req::Open(path.to_path_buf(), self.generation));
        self.path = path.to_path_buf();
        self.len = 0;
        self.page = page;
        self.error = None;
        self.bookmarks = bookmarks;
        self.finished = false;
        self.tex.clear();
        self.sizes.clear();
        self.errors.clear();
        self.pending.clear();
        self.zoom = 1.0;
        self.scroll_to = Some(page);
    }

    pub fn chapter_index(&self) -> Option<usize> {
        self.chapters.iter().position(|c| c.path == self.path)
    }

    fn goto(&mut self, p: usize) {
        self.page = p.min(self.len.saturating_sub(1));
        self.scroll_to = Some(self.page);
    }

    fn receive(&mut self, ctx: &egui::Context, nearest: bool) {
        for r in self.rx.try_iter() {
            match r {
                Resp::Opened(g, res) if g == self.generation => match res {
                    Ok(n) => {
                        self.len = n;
                        self.page = self.page.min(n.saturating_sub(1));
                        if n == 0 {
                            self.error = Some("This comic has no pages.".into());
                        }
                    }
                    Err(e) => self.error = Some(e),
                },
                Resp::Page(g, idx, want, orig, img) if g == self.generation => {
                    self.pending.retain(|&(i, w)| !(i == idx && w == want));
                    self.sizes.insert(idx, orig);
                    match img {
                        Ok(img) => {
                            let opts = if nearest {
                                TextureOptions::NEAREST
                            } else {
                                TextureOptions { mipmap_mode: Some(egui::TextureFilter::Linear), ..TextureOptions::LINEAR }
                            };
                            let handle = ctx.load_texture(format!("page{idx}"), img, opts);
                            self.tex.insert(idx, Tex { handle, want });
                            self.errors.remove(&idx);
                        }
                        Err(e) => {
                            self.errors.insert(idx, e);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Ask for page `idx` drawn at `px` physical pixels, unless it is already there or on its way.
    fn request(&mut self, idx: usize, px: egui::Vec2, s: &ReadSettings, max_side: u32) {
        let target = s.look.interp.on_cpu().then(|| [px.x.round().max(1.0) as u32, px.y.round().max(1.0) as u32]);
        let want = Want { target, max_side, look: s.look, color: self.colorize };
        let have = self.tex.get(&idx).is_some_and(|t| t.want == want);
        let failed = self.errors.contains_key(&idx) && !self.tex.contains_key(&idx);
        if idx < self.len && !have && !failed && !self.pending.contains(&(idx, want)) {
            self.pending.push((idx, want));
            let _ = self.tx.send(Req::Page(self.generation, idx, want));
        }
    }

    fn size(&self, idx: usize) -> egui::Vec2 {
        self.sizes.get(&idx).map_or(vec2(1000.0, 1450.0), |s| vec2(s[0] as f32, s[1] as f32))
    }

    fn paint(&self, ui: &mut egui::Ui, idx: usize, r: Rect) {
        if let Some(t) = self.tex.get(&idx) {
            let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            ui.painter().image(t.handle.id(), r, uv, Color32::WHITE);
            if self.pending.iter().any(|(i, w)| *i == idx && w.color != t.want.color) {
                ui.put(Rect::from_center_size(r.center(), vec2(32.0, 32.0)), egui::Spinner::new());
            }
        } else if let Some(e) = self.errors.get(&idx) {
            let err = ui.visuals().error_fg_color;
            ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, e, egui::FontId::proportional(15.0), err);
        } else {
            ui.put(Rect::from_center_size(r.center(), vec2(32.0, 32.0)), egui::Spinner::new());
        }
    }

    fn toggle_fullscreen(ctx: &egui::Context) {
        let fs = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fs));
    }

    /// Runs one command. Returns an action when the app has to handle it.
    fn run(&mut self, c: Cmd, s: &mut ReadSettings, db: &Db) -> Action {
        let ch = self.chapter_index();
        match c {
            Cmd::Next => {
                let p = step(s.layout, self.page, true, self.len);
                // Past the last page: continue with the next chapter.
                if p == self.page && self.len > 0 && ch.is_some_and(|i| i + 1 < self.chapters.len()) {
                    return Action::Chapter(ch.unwrap() + 1);
                }
                if s.layout == Layout::Webtoon {
                    self.goto(self.page + 1);
                } else {
                    self.goto(p);
                }
            }
            Cmd::Prev => {
                if self.page == 0 && ch.is_some_and(|i| i > 0) {
                    return Action::Chapter(ch.unwrap() - 1);
                }
                self.goto(step(s.layout, self.page, false, self.len));
            }
            Cmd::First => self.goto(0),
            Cmd::Last => self.goto(self.len),
            Cmd::ScrollUp => self.scroll_by += 200.0,
            Cmd::ScrollDown => self.scroll_by -= 200.0,
            Cmd::NextChapter => {
                if let Some(i) = ch.filter(|i| i + 1 < self.chapters.len()) {
                    return Action::Chapter(i + 1);
                }
            }
            Cmd::PrevChapter => {
                if let Some(i) = ch.filter(|i| *i > 0) {
                    return Action::Chapter(i - 1);
                }
            }
            Cmd::ZoomIn => self.zoom = (self.zoom * 1.2).min(10.0),
            Cmd::ZoomOut => self.zoom = (self.zoom / 1.2).max(0.1),
            Cmd::ZoomReset => self.zoom = 1.0,
            Cmd::Bookmark => self.toggle_bookmark(db),
            Cmd::ToggleUi => self.show_bars = !self.show_bars,
            Cmd::Fullscreen => {}
            Cmd::CycleLayout => {
                s.layout = match s.layout {
                    Layout::Single => Layout::Double,
                    Layout::Double => Layout::Webtoon,
                    Layout::Webtoon => Layout::Single,
                };
                self.scroll_to = Some(self.page);
            }
            Cmd::CycleFit => {
                s.fit = match s.fit {
                    Fit::Page => Fit::Width,
                    Fit::Width => Fit::Height,
                    Fit::Height => Fit::Original,
                    Fit::Original => Fit::Page,
                }
            }
            Cmd::MangaMode => s.rtl = !s.rtl,
            Cmd::Colorize => self.colorize = !self.colorize,
            Cmd::Nothing => {}
            other => return Action::Cmd(other),
        }
        Action::None
    }

    pub fn ui(&mut self, root: &mut egui::Ui, global: &mut ReadSettings, db: &Db, keymap: &Keymap, pad: &[Cmd], model: Option<&Path>) -> Action {
        let ctx = &root.ctx().clone();
        let mut local = self.preset.clone();
        let s = local.as_mut().unwrap_or(global);
        self.receive(ctx, s.look.interp == Interp::Nearest);
        if self.model_sent.as_ref().map(|m| m.as_deref()) != Some(model) {
            self.model_sent = Some(model.map(Path::to_path_buf));
            let _ = self.tx.send(Req::Model(model.map(Path::to_path_buf)));
        }
        let mut action = Action::None;

        // Commands from the keyboard and gamepad. In manga mode the arrow keys follow the reading direction.
        let mut cmds: Vec<Cmd> = pad.to_vec();
        // Only typing in a text box blocks shortcuts. A clicked button or the cover that opened this
        // chapter keeps focus otherwise, which would swallow the arrow keys and Space.
        if !ctx.text_edit_focused() {
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
            let flip = s.rtl && s.layout != Layout::Webtoon;
            cmds.extend(keymap.pressed(ctx, flip));
        }
        let zoom = ctx.input(|i| i.zoom_delta());
        self.zoom = (self.zoom * zoom).clamp(0.1, 10.0);

        if self.show_bars {
            self.toolbar(root, s, db, model.is_some(), &mut cmds);
        }
        for c in cmds {
            if c == Cmd::Fullscreen {
                Self::toggle_fullscreen(ctx);
            }
            match self.run(c, s, db) {
                Action::None => {}
                a => action = a,
            }
        }

        let mut taps = None;
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(root.visuals().extreme_bg_color)).show(root, |ui| {
            if let Some(e) = &self.error {
                ui.centered_and_justified(|ui| {
                    ui.label(RichText::new(format!("Could not open this comic:\n{e}")).color(ui.visuals().error_fg_color).size(16.0))
                });
                return;
            }
            if self.len == 0 {
                ui.centered_and_justified(|ui| ui.spinner());
                return;
            }
            let max_side = ctx.input(|i| i.max_texture_side) as u32;
            taps = if s.layout == Layout::Webtoon { self.webtoon(ui, s, max_side) } else { self.paged(ui, s, max_side) };
        });
        // Tap zones: left, middle and right third of the page, each bound to a command.
        if let Some(zone) = taps {
            let mut c = keymap.taps[zone];
            if s.rtl && s.layout != Layout::Webtoon && zone != 1 {
                c = match c {
                    Cmd::Next => Cmd::Prev,
                    Cmd::Prev => Cmd::Next,
                    c => c,
                };
            }
            if c == Cmd::Fullscreen {
                Self::toggle_fullscreen(ctx);
            }
            if let a @ (Action::Cmd(_) | Action::Chapter(_)) = self.run(c, s, db) {
                action = a;
            }
        }
        if let Some(i) = self.pending_chapter.take() {
            action = Action::Chapter(i);
        }
        if self.len > 0 && self.page + 1 >= self.len {
            self.finished = true;
        }

        // Per-series preset: save whenever its settings change.
        if local != self.preset {
            if let Some(p) = &local {
                db.set_preset(&self.series, serde_json::to_string(p).ok().as_deref());
            }
            self.preset = local;
        }

        // Drop textures far from where the reader is to bound memory.
        let page = self.page;
        self.tex.retain(|i, _| i.abs_diff(page) <= 10);
        action
    }

    fn toolbar(&mut self, root: &mut egui::Ui, s: &mut ReadSettings, db: &Db, has_model: bool, cmds: &mut Vec<Cmd>) {
        egui::Panel::top("reader_top").show(root, |ui| {
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button("⬅ Library").on_hover_text("Esc").clicked() {
                    cmds.push(Cmd::Back);
                }
                ui.separator();
                egui::ComboBox::from_id_salt("layout").selected_text(format!("{:?}", s.layout)).show_ui(ui, |ui| {
                    for l in [Layout::Single, Layout::Double, Layout::Webtoon] {
                        if ui.selectable_value(&mut s.layout, l, format!("{l:?}")).clicked() {
                            self.scroll_to = Some(self.page);
                        }
                    }
                });
                ui.add_enabled(s.layout != Layout::Webtoon, egui::Checkbox::new(&mut s.rtl, "Manga ⇦"))
                    .on_hover_text("Right-to-left reading (M)");
                egui::ComboBox::from_id_salt("fit").selected_text(format!("Fit: {:?}", s.fit)).show_ui(ui, |ui| {
                    for f in [Fit::Page, Fit::Width, Fit::Height, Fit::Original] {
                        ui.selectable_value(&mut s.fit, f, format!("{f:?}"));
                    }
                });
                if ui.small_button("−").clicked() {
                    cmds.push(Cmd::ZoomOut);
                }
                if ui.small_button(format!("{:.0}%", self.zoom * 100.0)).on_hover_text("Reset zoom").clicked() {
                    cmds.push(Cmd::ZoomReset);
                }
                if ui.small_button("+").clicked() {
                    cmds.push(Cmd::ZoomIn);
                }
                ui.menu_button("🎨 Image", |ui| {
                    ui.label(RichText::new("Interpolation").strong());
                    ui.horizontal_wrapped(|ui| {
                        for f in Interp::ALL {
                            ui.selectable_value(&mut s.look.interp, f, format!("{f:?}"));
                        }
                    });
                    ui.separator();
                    ui.label(RichText::new("Color filters").strong());
                    ui.add(egui::Slider::new(&mut s.look.brightness, -0.5..=0.5).text("Brightness"));
                    ui.add(egui::Slider::new(&mut s.look.contrast, 0.5..=2.0).text("Contrast"));
                    ui.add(egui::Slider::new(&mut s.look.saturation, 0.0..=2.0).text("Saturation"));
                    ui.checkbox(&mut s.look.grayscale, "Grayscale");
                    ui.checkbox(&mut s.look.invert, "Invert (night reading)");
                    if ui.button("Reset filters").clicked() {
                        s.look = Look { interp: s.look.interp, ..Look::default() };
                    }
                });
                let r = ui
                    .add_enabled(has_model, egui::Button::selectable(self.colorize, "🖌 Colorize"))
                    .on_hover_text("AI colorize black-and-white pages (C)")
                    .on_disabled_hover_text("Choose a colorizing model in Settings → AI colorizing");
                if r.clicked() {
                    cmds.push(Cmd::Colorize);
                }
                ui.separator();
                let marked = self.bookmarks.contains(&self.page);
                if ui.add(egui::Button::selectable(marked, "🔖")).on_hover_text("Bookmark this page (B)").clicked() {
                    cmds.push(Cmd::Bookmark);
                }
                ui.menu_button(format!("Bookmarks ({})", self.bookmarks.len()), |ui| {
                    if self.bookmarks.is_empty() {
                        ui.label("No bookmarks yet");
                    }
                    for b in self.bookmarks.clone() {
                        if ui.button(format!("Page {}", b + 1)).clicked() {
                            self.goto(b);
                            ui.close();
                        }
                    }
                });
                ui.menu_button("Preset", |ui| {
                    let mut on = self.preset.is_some();
                    if ui.checkbox(&mut on, "Remember these settings for this series").changed() {
                        if on {
                            self.preset = Some(s.clone());
                        } else {
                            self.preset = None;
                            db.set_preset(&self.series, None);
                        }
                    }
                    ui.label(RichText::new("Layout, fit, direction and filters are saved per series.").weak().small());
                });
                if !self.chapters.is_empty() {
                    let ch = self.chapter_index();
                    ui.separator();
                    if ui.add_enabled(ch.is_some_and(|i| i > 0), egui::Button::new("◀ Prev chapter")).on_hover_text("Previous chapter").clicked() {
                        cmds.push(Cmd::PrevChapter);
                    }
                    let label = ch.map(|i| self.chapters[i].title.clone()).unwrap_or_else(|| "Chapters".into());
                    egui::ComboBox::from_id_salt("chapters").selected_text(label).width(200.0).height(400.0).show_ui(ui, |ui| {
                        for (i, c) in self.chapters.iter().enumerate() {
                            if ui.selectable_label(Some(i) == ch, &c.title).clicked() && Some(i) != ch {
                                self.scroll_to = None;
                                self.pending_chapter = Some(i);
                            }
                        }
                    });
                    if ui
                        .add_enabled(ch.is_some_and(|i| i + 1 < self.chapters.len()), egui::Button::new("Next chapter ▶"))
                        .on_hover_text("Next chapter")
                        .clicked()
                    {
                        cmds.push(Cmd::NextChapter);
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Fullscreen").on_hover_text("Fullscreen (F11)").clicked() {
                        cmds.push(Cmd::Fullscreen);
                    }
                    ui.add(egui::Label::new(RichText::new(&self.title).weak()).truncate());
                });
            });
            ui.add_space(2.0);
        });
        if self.len > 0 {
            egui::Panel::bottom("reader_bottom").show(root, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let mut p = self.page + 1;
                    ui.spacing_mut().slider_width = (ui.available_width() - 110.0).max(50.0);
                    let slider = egui::Slider::new(&mut p, 1..=self.len).text(format!("/ {}", self.len)).trailing_fill(true);
                    if ui.add(slider).changed() {
                        self.goto(p - 1);
                    }
                });
                ui.add_space(2.0);
            });
        }
    }

    fn toggle_bookmark(&mut self, db: &Db) {
        db.toggle_bookmark(&self.path, self.page);
        self.bookmarks = db.bookmarks(&self.path);
    }

    fn spread(&self, layout: Layout, p: usize) -> Vec<usize> {
        let st = spread_start(p);
        if layout == Layout::Double && st != 0 && st + 1 < self.len { vec![st, st + 1] } else if layout == Layout::Double { vec![st] } else { vec![p] }
    }

    /// Points-per-image-pixel scale for showing `idxs` side by side in `avail`.
    fn scale(&self, idxs: &[usize], avail: egui::Vec2, s: &ReadSettings, ppp: f32) -> f32 {
        let total_w: f32 = idxs.iter().map(|&i| self.size(i).x).sum();
        let max_h = idxs.iter().map(|&i| self.size(i).y).fold(1.0, f32::max);
        let fit = match s.fit {
            Fit::Page => (avail.x / total_w).min(avail.y / max_h),
            Fit::Width => avail.x / total_w,
            Fit::Height => avail.y / max_h,
            Fit::Original => 1.0 / ppp,
        };
        fit * self.zoom
    }

    /// Draws the current spread. Returns the tap zone (0..3) if the page was clicked.
    fn paged(&mut self, ui: &mut egui::Ui, s: &ReadSettings, max_side: u32) -> Option<usize> {
        let avail = ui.available_size();
        let ppp = ui.ctx().pixels_per_point();
        let mut idxs = self.spread(s.layout, self.page);
        let scale = self.scale(&idxs, avail, s, ppp);
        // Preload the neighbouring spreads at the same scale.
        let ahead = step(s.layout, self.page, true, self.len);
        let behind = step(s.layout, self.page, false, self.len);
        for p in [ahead, step(s.layout, ahead, true, self.len), behind] {
            for i in self.spread(s.layout, p) {
                self.request(i, self.size(i) * scale * ppp, s, max_side);
            }
        }
        for &i in &idxs {
            self.request(i, self.size(i) * scale * ppp, s, max_side);
        }
        if s.rtl {
            idxs.reverse();
        }
        let content = vec2(
            idxs.iter().map(|&i| self.size(i).x).sum::<f32>() * scale,
            idxs.iter().map(|&i| self.size(i).y).fold(0.0, f32::max) * scale,
        );
        let fits = content.y <= avail.y + 1.0;

        // Mouse wheel turns pages when there is nothing to scroll.
        if fits && !ui.input(|i| i.modifiers.command) && ui.ui_contains_pointer() {
            self.wheel += ui.input(|i| i.smooth_scroll_delta.y);
            if self.wheel.abs() >= 40.0 {
                let p = step(s.layout, self.page, self.wheel < 0.0, self.len);
                self.goto(p);
                self.wheel = 0.0;
            }
        }

        let page_before = self.page;
        let scroll_by = std::mem::take(&mut self.scroll_by);
        let mut tap = None;
        egui::ScrollArea::both().auto_shrink(false).id_salt(("paged", page_before)).show(ui, |ui| {
            if scroll_by != 0.0 {
                ui.scroll_with_delta(vec2(0.0, scroll_by));
            }
            let (rect, resp) = ui.allocate_exact_size(content.max(avail), Sense::click());
            let mut x = rect.center().x - content.x / 2.0;
            for &i in &idxs {
                let sz = self.size(i) * scale;
                let top = if fits { rect.center().y - sz.y / 2.0 } else { rect.top() };
                self.paint(ui, i, Rect::from_min_size(pos2(x, top), sz));
                x += sz.x;
            }
            if resp.clicked()
                && let Some(pos) = resp.interact_pointer_pos()
            {
                let clip = ui.clip_rect();
                let t = (pos.x - clip.left()) / clip.width();
                tap = Some(if t < 0.3 { 0 } else if t > 0.7 { 2 } else { 1 });
            }
        });
        tap
    }

    fn webtoon(&mut self, ui: &mut egui::Ui, s: &ReadSettings, max_side: u32) -> Option<usize> {
        let avail = ui.available_size();
        let ppp = ui.ctx().pixels_per_point();
        let w = avail.x.min(800.0 * self.zoom);
        // shortcut: unloaded pages use a guessed height, so the scrollbar can shift as pages load; fine unless it bothers users.
        let heights: Vec<f32> = (0..self.len).map(|i| w * self.size(i).y / self.size(i).x).collect();
        let tops: Vec<f32> = heights.iter().scan(0.0, |y, h| Some(std::mem::replace(y, *y + h))).collect();
        let total: f32 = heights.iter().sum();

        let mut area = egui::ScrollArea::vertical().auto_shrink(false).id_salt("webtoon");
        if let Some(p) = self.scroll_to.take() {
            area = area.vertical_scroll_offset(tops[p.min(self.len - 1)]);
        }
        let scroll_by = std::mem::take(&mut self.scroll_by);
        let mut tap = None;
        area.show_viewport(ui, |ui, vp| {
            if scroll_by != 0.0 {
                ui.scroll_with_delta(vec2(0.0, scroll_by * 2.0));
            }
            let (rect, resp) = ui.allocate_exact_size(vec2(avail.x, total), Sense::click());
            let x = rect.center().x - w / 2.0;
            let margin = vp.height();
            for i in 0..self.len {
                let (top, h) = (tops[i], heights[i]);
                if top + h < vp.min.y - margin || top > vp.max.y + margin {
                    continue;
                }
                self.request(i, vec2(w, h) * ppp, s, max_side);
                self.paint(ui, i, Rect::from_min_size(pos2(x, rect.top() + top), vec2(w, h)));
            }
            let mid = vp.center().y;
            self.page = tops.iter().rposition(|&t| t <= mid).unwrap_or(0);
            // At the very bottom the last page counts as read even if it is short.
            if vp.max.y >= total - 2.0 {
                self.page = self.len - 1;
            }
            if resp.clicked() {
                tap = Some(1);
            }
        });
        tap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_page_steps() {
        // Spreads: [0] [1,2] [3,4] [5]
        assert_eq!(spread_start(0), 0);
        assert_eq!(spread_start(2), 1);
        assert_eq!(spread_start(3), 3);
        assert_eq!(step(Layout::Double, 0, true, 6), 1);
        assert_eq!(step(Layout::Double, 2, true, 6), 3);
        assert_eq!(step(Layout::Double, 4, true, 6), 5);
        assert_eq!(step(Layout::Double, 5, true, 6), 5);
        assert_eq!(step(Layout::Double, 5, false, 6), 3);
        assert_eq!(step(Layout::Double, 2, false, 6), 0);
        assert_eq!(step(Layout::Double, 0, false, 6), 0);
        assert_eq!(step(Layout::Single, 0, false, 6), 0);
    }
}
