#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod colorize;
mod db;
mod input;
mod mangadex;
mod net;
mod opds;
mod reader;
mod source;
mod theme;
mod tracking;

use db::{Db, Info};
use eframe::egui::{self, Color32, CornerRadius, Rect, RichText, Sense, TextureHandle, pos2, vec2};
use input::{Cmd, Keymap};
use net::Task;
use reader::{Action, ChapterRef, ReadSettings, Reader};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::mpsc::{Receiver, Sender, channel},
    time::{Duration, Instant},
};
use tracking::{Service, TrackSettings};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
enum Shelf {
    All,
    Continue,
    Favorites,
    Label(String),
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Sort {
    Name,
    RecentlyRead,
}

#[derive(Clone, Copy, PartialEq)]
enum Screen {
    Library,
    MangaDex,
    Catalogs,
    Settings,
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    read: ReadSettings,
    shelf: Shelf,
    sort: Sort,
    theme: String,
    custom: theme::Palette,
    keymap: Keymap,
    md: mangadex::MdSettings,
    track: TrackSettings,
    catalogs: Vec<opds::Catalog>,
    model: Option<PathBuf>,
    downloads: PathBuf,
    /// Display names for MangaDex chapters in the history.
    md_titles: HashMap<PathBuf, String>,
    #[serde(default)]
    md_covers: HashMap<PathBuf, String>,
    /// Update AniList/MyAnimeList automatically when a chapter is finished.
    auto_track: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            read: ReadSettings::default(),
            shelf: Shelf::All,
            sort: Sort::Name,
            theme: "Dark".into(),
            custom: theme::THEMES[0].1,
            keymap: Keymap::default(),
            md: Default::default(),
            track: Default::default(),
            catalogs: vec![],
            model: None,
            downloads: dirs::document_dir().unwrap_or_else(std::env::temp_dir).join("Oxide Reader Downloads"),
            md_titles: HashMap::new(),
            md_covers: HashMap::new(),
            auto_track: true,
        }
    }
}

impl Settings {
    fn palette(&self) -> theme::Palette {
        theme::THEMES.iter().find(|(n, _)| *n == self.theme).map_or(self.custom, |(_, p)| *p)
    }
}

enum Thumb {
    Loading,
    Ready(TextureHandle),
    Failed,
}

/// A reader tab. `id` stays stable while tabs are closed and reordered.
struct Tab {
    id: u64,
    r: Reader,
}

/// The "link this series to AniList / MyAnimeList" window.
struct TrackWin {
    series: String,
    query: String,
    service: Service,
    search: Option<Task<Vec<tracking::Hit>>>,
    hits: Vec<tracking::Hit>,
}

/// Login form state for Settings.
#[derive(Default)]
struct Forms {
    md_secret: String,
    md_password: String,
    anilist_token: String,
    capture: Option<Cmd>,
    new_label: String,
    rename: String,
}

struct App {
    db: Db,
    infos: HashMap<PathBuf, Info>,
    labels: HashMap<PathBuf, Vec<String>>,
    settings: Settings,
    folders: Vec<PathBuf>,
    comics: Vec<PathBuf>,
    scanning: Option<Receiver<Vec<PathBuf>>>,
    screen: Screen,
    tabs: Vec<Tab>,
    active: Option<usize>,
    next_id: u64,
    temp: PathBuf,
    thumbs: HashMap<PathBuf, Thumb>,
    thumb_tx: Sender<PathBuf>,
    thumb_rx: Receiver<(PathBuf, Option<egui::ColorImage>)>,
    search: String,
    covers: net::Covers,
    logo: TextureHandle,
    md: mangadex::MdUi,
    opds: opds::OpdsUi,
    pad: Receiver<Cmd>,
    /// Chapter lists being fetched for MangaDex tabs: (tab id, task).
    chapter_tasks: Vec<(u64, Task<Vec<ChapterRef>>)>,
    /// Background jobs whose only result is a message for the status line.
    jobs: Vec<Task<String>>,
    login: Option<Task<String>>,
    synced: HashSet<PathBuf>,
    track_win: Option<TrackWin>,
    forms: Forms,
    status: Option<(String, Instant)>,
}

pub const CARD: egui::Vec2 = vec2(158.0, 282.0);
pub const COVER: egui::Vec2 = vec2(158.0, 228.0);

fn title(p: &Path) -> String {
    let name = if p.is_dir() { p.file_name() } else { p.file_stem() };
    name.unwrap_or(p.as_os_str()).to_string_lossy().into_owned()
}

/// Key used for presets and tracking links: the folder a comic sits in, or the MangaDex manga.
fn series_of(p: &Path) -> String {
    match mangadex::parse_path(p) {
        Some((manga, _)) => format!("mangadex:{manga}"),
        None => p.parent().unwrap_or(p).to_string_lossy().into_owned(),
    }
}

/// Other comics in the same folder, in reading order, for next/previous chapter.
fn sibling_chapters(p: &Path) -> Vec<ChapterRef> {
    let Some(dir) = p.parent() else { return vec![] };
    let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| source::is_archive(p) || (p.is_dir() && !source::images_in(p).is_empty()))
        .collect();
    if v.len() < 2 {
        return vec![];
    }
    v.sort_by(|a, b| source::natural_cmp(&title(a), &title(b)));
    v.into_iter().map(|p| ChapterRef { title: title(&p), number: source::chapter_number(&title(&p)), path: p }).collect()
}

/// Makes (or loads from disk) small cover images, one comic at a time.
fn thumb_worker(rx: Receiver<PathBuf>, tx: Sender<(PathBuf, Option<egui::ColorImage>)>, ctx: egui::Context, dir: PathBuf, temp: PathBuf) {
    for path in rx {
        let file = dir.join(format!("{:016x}.png", source::path_hash(&path)));
        let img = image::open(&file).map(|i| i.to_rgba8()).ok().or_else(|| {
            let page = source::Source::open(&path, &temp).and_then(|mut s| s.page(0)).ok()?;
            let t = image::DynamicImage::ImageRgba8(page).thumbnail(316, 456).to_rgba8();
            let _ = t.save(&file);
            Some(t)
        });
        let img = img.map(|t| egui::ColorImage::from_rgba_unmultiplied([t.width() as _, t.height() as _], t.as_raw()));
        let _ = tx.send((path, img));
        ctx.request_repaint();
    }
}

/// A rounded card background for list rows.
pub fn card_frame(ui: &egui::Ui) -> egui::Frame {
    egui::Frame::NONE.fill(ui.visuals().window_fill).corner_radius(10).inner_margin(10).stroke(ui.visuals().widgets.noninteractive.bg_stroke)
}

/// A small rounded tag (genres, labels).
pub fn chip(ui: &mut egui::Ui, text: &str) {
    egui::Frame::NONE.fill(ui.visuals().faint_bg_color).corner_radius(10).inner_margin(egui::Margin::symmetric(8, 2)).show(ui, |ui| {
        ui.label(RichText::new(text).small());
    });
}

/// Draws a cover image filling `r` (cropped to keep its aspect ratio) with rounded corners.
/// Without an image the title is shown instead; `hover` adds a lift shadow.
pub fn paint_cover(ui: &egui::Ui, r: Rect, tex: Option<&TextureHandle>, title: &str, hover: bool) {
    let round = CornerRadius::same(8);
    let p = ui.painter();
    if hover {
        p.add(egui::epaint::Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(90) }.as_shape(r, round));
    }
    p.rect_filled(r, round, ui.visuals().faint_bg_color);
    if tex.is_none() && !title.is_empty() {
        let galley = p.layout(title.to_string(), egui::FontId::proportional(14.0), ui.visuals().weak_text_color(), r.width() - 20.0);
        p.galley(r.center() - galley.size() / 2.0, galley, Color32::WHITE);
    }
    if let Some(t) = tex {
        let s = t.resolution_vec2();
        let (ta, ra) = (s.x / s.y, r.width() / r.height());
        let uv = if ta > ra {
            let w = ra / ta;
            Rect::from_min_max(pos2(0.5 - w / 2.0, 0.0), pos2(0.5 + w / 2.0, 1.0))
        } else {
            let h = ta / ra;
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, h))
        };
        p.add(egui::epaint::RectShape::filled(r, round, Color32::WHITE).with_texture(t.id(), uv));
    }
}

impl App {
    fn new(cc: &eframe::CreationContext) -> anyhow::Result<App> {
        let data = portable_dir().map_or_else(|| dirs::data_dir().unwrap_or_else(std::env::temp_dir).join("oxide-reader"), |d| d.join("library"));
        let thumbs_dir = data.join("thumbs");
        std::fs::create_dir_all(&thumbs_dir)?;
        // RAR/7z comics are extracted here; cleared each launch so it does not grow forever.
        let temp = std::env::temp_dir().join("oxide-reader");
        let _ = std::fs::remove_dir_all(&temp);
        std::fs::create_dir_all(&temp)?;

        let db = Db::open(&data.join("library.db"))?;
        let settings: Settings = cc.storage.and_then(|s| eframe::get_value(s, "settings")).unwrap_or_default();
        theme::apply(&cc.egui_ctx, &settings.palette());
        if !settings.md.client_id.is_empty() {
            mangadex::set_client(&settings.md.client_id);
        }
        let (thumb_tx, wrx) = channel();
        let (wtx, thumb_rx) = channel();
        let (ctx, t2) = (cc.egui_ctx.clone(), temp.clone());
        std::thread::spawn(move || thumb_worker(wrx, wtx, ctx, thumbs_dir, t2));

        let mut app = App {
            infos: db.infos(),
            labels: db.labels(),
            folders: db.folders(),
            db,
            settings,
            comics: vec![],
            scanning: None,
            screen: Screen::Library,
            tabs: vec![],
            active: None,
            next_id: 0,
            temp,
            thumbs: HashMap::new(),
            thumb_tx,
            thumb_rx,
            search: String::new(),
            covers: net::Covers::new(&cc.egui_ctx),
            logo: {
                let i = image::load_from_memory(include_bytes!("../assets/icon-128.png")).expect("bundled icon").to_rgba8();
                let img = egui::ColorImage::from_rgba_unmultiplied([i.width() as usize, i.height() as usize], &i);
                cc.egui_ctx.load_texture("logo", img, egui::TextureOptions::LINEAR)
            },
            md: Default::default(),
            opds: Default::default(),
            pad: input::gamepad(&cc.egui_ctx),
            chapter_tasks: vec![],
            jobs: vec![],
            login: None,
            synced: HashSet::new(),
            track_win: None,
            forms: Forms::default(),
            status: None,
        };
        app.rescan();
        // "Open with" / drag onto the exe passes the comic path as the first argument.
        if let Some(p) = std::env::args_os().nth(1) {
            app.open_or_add(&cc.egui_ctx, &std::path::absolute(&p).unwrap_or_else(|_| p.into()));
        }
        Ok(app)
    }

    fn say(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), Instant::now()));
    }

    fn rescan(&mut self) {
        let (tx, rx) = channel();
        let folders = self.folders.clone();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            for f in &folders {
                source::scan(f, &mut out);
            }
            let _ = tx.send(out);
        });
        self.scanning = Some(rx);
    }

    fn add_folder(&mut self, f: &Path) {
        if !self.folders.iter().any(|x| x == f) {
            self.db.add_folder(f);
            self.folders = self.db.folders();
        }
        self.rescan();
    }

    /// Dropped or passed on the command line: a folder holding comics (not pages) joins the library, anything else opens.
    fn open_or_add(&mut self, ctx: &egui::Context, p: &Path) {
        if p.is_dir() && source::images_in(p).is_empty() {
            self.add_folder(p);
        } else {
            self.open(ctx, p, None);
        }
    }

    /// Opens `p` in a new tab (or switches to the tab already showing it).
    /// `md` carries the manga for MangaDex chapters so the chapter list and tracker links can be filled in.
    fn open(&mut self, ctx: &egui::Context, p: &Path, md: Option<(&mangadex::Manga, String)>) {
        if let Some(i) = self.tabs.iter().position(|t| t.r.path == p) {
            self.active = Some(i);
            return;
        }
        let mut r = Reader::new(ctx, self.temp.clone());
        r.series = series_of(p);
        if let Some((manga, label)) = &md {
            // MangaDex lists AniList/MAL ids for many titles; link them so tracking works out of the box.
            for (svc, id) in [(Service::AniList, manga.anilist), (Service::Mal, manga.mal)] {
                if let Some(id) = id
                    && !self.db.tracks(&r.series).iter().any(|(k, ..)| k == svc.key())
                {
                    self.db.set_track(&r.series, svc.key(), Some((id, &manga.title)));
                }
            }
            self.settings.md_titles.insert(p.to_path_buf(), format!("{} — {label}", manga.title));
            if let Some(c) = &manga.cover {
                self.settings.md_covers.insert(p.to_path_buf(), c.clone());
            }
            let (id, lang, tab) = (manga.id.clone(), self.settings.md.lang.clone(), self.next_id);
            let task = Task::spawn(ctx, move || {
                Ok(mangadex::feed(&id, &lang)?
                    .into_iter()
                    .filter(|c| c.external.is_none() && c.pages > 0)
                    .map(|c| ChapterRef {
                        path: mangadex::chapter_path(&id, &c.id),
                        number: c.chapter.as_deref().and_then(|n| n.parse().ok()),
                        title: c.label(),
                    })
                    .collect())
            });
            self.chapter_tasks.push((tab, task));
        } else if mangadex::parse_path(p).is_none() {
            r.chapters = sibling_chapters(p);
        }
        self.tabs.push(Tab { id: self.next_id, r });
        self.next_id += 1;
        let i = self.tabs.len() - 1;
        self.load_into(i, p);
        self.active = Some(i);
    }

    /// Loads comic `p` into tab `i` (also used for next/previous chapter).
    fn load_into(&mut self, i: usize, p: &Path) {
        let info = self.infos.entry(p.to_path_buf()).or_default();
        info.last_read = Some(db::now());
        // Finished comics start over from the beginning.
        let page = if info.pages > 0 && info.page + 1 >= info.pages { 0 } else { info.page };
        self.db.save(p, info);
        let r = &mut self.tabs[i].r;
        r.open(p, page, self.db.bookmarks(p));
        r.title = self.settings.md_titles.get(p).cloned().unwrap_or_else(|| title(p));
        if let Some(c) = r.chapters.iter().find(|c| c.path == p)
            && mangadex::parse_path(p).is_some()
        {
            let manga = r.title.split(" — ").next().unwrap_or_default().to_string();
            r.title = format!("{manga} — {}", c.title);
            self.settings.md_titles.insert(p.to_path_buf(), r.title.clone());
        }
        r.preset = self.db.preset(&r.series).and_then(|j| serde_json::from_str(&j).ok());
    }

    fn close_tab(&mut self, i: usize) {
        self.tabs.remove(i);
        self.active = match self.active {
            Some(a) if a == i => (!self.tabs.is_empty()).then(|| i.min(self.tabs.len() - 1)),
            Some(a) if a > i => Some(a - 1),
            a => a,
        };
    }

    /// Comics shown for the current shelf, search and sort.
    fn visible(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = match &self.settings.shelf {
            Shelf::All => self.comics.clone(),
            Shelf::Continue => self.infos.iter().filter(|(_, i)| i.last_read.is_some()).map(|(p, _)| p.clone()).collect(),
            Shelf::Favorites => self.infos.iter().filter(|(_, i)| i.favorite).map(|(p, _)| p.clone()).collect(),
            Shelf::Label(l) => self.labels.iter().filter(|(_, ls)| ls.contains(l)).map(|(p, _)| p.clone()).collect(),
        };
        let q = self.search.to_lowercase();
        v.retain(|p| self.display_title(p).to_lowercase().contains(&q));
        let last = |p: &PathBuf| std::cmp::Reverse(self.infos.get(p).and_then(|i| i.last_read));
        if self.settings.shelf == Shelf::Continue || self.settings.sort == Sort::RecentlyRead {
            v.sort_by_key(last);
        } else {
            v.sort_by(|a, b| source::natural_cmp(&self.display_title(a), &self.display_title(b)));
        }
        v
    }

    fn display_title(&self, p: &Path) -> String {
        self.settings.md_titles.get(p).cloned().unwrap_or_else(|| title(p))
    }

    fn all_labels(&self) -> Vec<String> {
        let mut v: Vec<String> = self.labels.values().flatten().cloned().collect();
        v.sort();
        v.dedup();
        v
    }

    // ---------------- Layout pieces ----------------

    fn tab_bar(&mut self, root: &mut egui::Ui) {
        let mut close = None;
        egui::Panel::top("tabs").frame(egui::Frame::NONE.fill(root.visuals().window_fill).inner_margin(egui::Margin::symmetric(8, 6))).show(root, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if ui.add(egui::Button::selectable(self.active.is_none(), RichText::new("🏠 Home").strong())).clicked() {
                    self.active = None;
                }
                egui::ScrollArea::horizontal().id_salt("tabscroll").show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (i, t) in self.tabs.iter().enumerate() {
                            let on = self.active == Some(i);
                            let frame = egui::Frame::NONE
                                .fill(if on { ui.visuals().selection.bg_fill } else { ui.visuals().faint_bg_color })
                                .corner_radius(8)
                                .inner_margin(egui::Margin::symmetric(10, 4));
                            frame.show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let mut name = t.r.title.clone();
                                    if name.chars().count() > 28 {
                                        name = name.chars().take(26).collect::<String>() + "…";
                                    }
                                    let mut txt = RichText::new(name);
                                    if on {
                                        txt = txt.color(theme::on(ui.visuals().selection.bg_fill));
                                    }
                                    if ui.add(egui::Label::new(txt).sense(Sense::click())).on_hover_text(&t.r.title).clicked() {
                                        self.active = Some(i);
                                    }
                                    if ui.add(egui::Button::new("✕").small().frame(false)).on_hover_text("Close tab (Ctrl+W)").clicked() {
                                        close = Some(i);
                                    }
                                });
                            });
                        }
                    });
                });
                if let Some(i) = self.active {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("🔗 Tracking").on_hover_text("Link this series to AniList / MyAnimeList").clicked() {
                            let r = &self.tabs[i].r;
                            let q = r.title.split(" — ").next().unwrap_or(&r.title).to_string();
                            self.track_win = Some(TrackWin::new(r.series.clone(), q));
                        }
                    });
                }
            });
        });
        if let Some(i) = close {
            self.close_tab(i);
        }
    }

    fn sidebar(&mut self, root: &mut egui::Ui) {
        egui::Panel::left("nav").resizable(false).exact_size(210.0).show(root, |ui| {
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.add_space(6.0);
                ui.add(egui::Image::new(&self.logo).fit_to_exact_size(vec2(30.0, 30.0)));
                ui.label(RichText::new("Oxide Reader").heading().strong().color(ui.visuals().selection.bg_fill));
            });
            ui.add_space(16.0);
            let item = |ui: &mut egui::Ui, on: bool, text: &str| {
                let b = egui::Button::selectable(on, RichText::new(text).size(15.0)).min_size(vec2(ui.available_width(), 32.0));
                ui.add(b).clicked()
            };
            let lib = self.screen == Screen::Library;
            for (shelf, text) in [(Shelf::All, "📖  Library"), (Shelf::Continue, "⏱  Continue reading"), (Shelf::Favorites, "★  Favorites")] {
                if item(ui, lib && self.settings.shelf == shelf, text) {
                    self.screen = Screen::Library;
                    self.settings.shelf = shelf;
                }
            }
            let labels = self.all_labels();
            if !labels.is_empty() {
                ui.add_space(10.0);
                ui.label(RichText::new("LABELS").small().weak());
            }
            for l in labels {
                let on = lib && self.settings.shelf == Shelf::Label(l.clone());
                let b = egui::Button::selectable(on, format!("🏷  {l}")).min_size(vec2(ui.available_width(), 28.0));
                let r = ui.add(b);
                if r.clicked() {
                    self.screen = Screen::Library;
                    self.settings.shelf = Shelf::Label(l.clone());
                }
                r.context_menu(|ui| {
                    ui.label("Rename label");
                    ui.text_edit_singleline(&mut self.forms.rename);
                    if ui.button("Rename").clicked() && !self.forms.rename.trim().is_empty() {
                        self.db.rename_label(&l, self.forms.rename.trim());
                        self.labels = self.db.labels();
                        self.settings.shelf = Shelf::Label(self.forms.rename.trim().to_string());
                        self.forms.rename.clear();
                        ui.close();
                    }
                    ui.separator();
                    if ui.button("Delete label").clicked() {
                        for p in self.labels.keys() {
                            self.db.set_label(p, &l, false);
                        }
                        self.labels = self.db.labels();
                        self.settings.shelf = Shelf::All;
                        ui.close();
                    }
                });
            }
            ui.add_space(10.0);
            ui.label(RichText::new("ONLINE").small().weak());
            if item(ui, self.screen == Screen::MangaDex, "🌐  MangaDex") {
                self.screen = Screen::MangaDex;
            }
            if item(ui, self.screen == Screen::Catalogs, "🗄  OPDS catalogs") {
                self.screen = Screen::Catalogs;
            }
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.add_space(10.0);
                if item(ui, self.screen == Screen::Settings, "⚙  Settings") {
                    self.screen = Screen::Settings;
                }
                if !self.tabs.is_empty() {
                    ui.label(RichText::new(format!("{} open tab(s)", self.tabs.len())).small().weak());
                }
            });
        });
    }

    fn library(&mut self, ctx: &egui::Context, root: &mut egui::Ui) {
        let heading = match &self.settings.shelf {
            Shelf::All => "Library".to_string(),
            Shelf::Continue => "Continue reading".into(),
            Shelf::Favorites => "Favorites".into(),
            Shelf::Label(l) => l.clone(),
        };
        egui::Panel::top("lib_top").frame(egui::Frame::NONE.inner_margin(egui::Margin { left: 20, right: 20, top: 16, bottom: 10 }).fill(root.visuals().panel_fill)).show(root, |ui| {
            ui.horizontal(|ui| {
                ui.heading(RichText::new(heading).strong());
                if self.scanning.is_some() {
                    ui.spinner();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::primary(ui, "➕ Add folder").clicked()
                        && let Some(f) = rfd::FileDialog::new().pick_folder()
                    {
                        self.add_folder(&f);
                    }
                    if ui.button("📄 Open file").clicked()
                        && let Some(f) = rfd::FileDialog::new()
                            .add_filter("Comics", &["cbz", "zip", "cbr", "rar", "cb7", "7z", "pdf", "epub"])
                            .pick_file()
                    {
                        self.open(ctx, &f, None);
                    }
                    ui.menu_button(format!("📁 Folders ({})", self.folders.len()), |ui| {
                        if self.folders.is_empty() {
                            ui.label("No folders yet");
                        }
                        for f in self.folders.clone() {
                            ui.horizontal(|ui| {
                                if ui.small_button("✕").on_hover_text("Remove from library").clicked() {
                                    self.db.remove_folder(&f);
                                    self.folders = self.db.folders();
                                    self.rescan();
                                }
                                ui.label(f.to_string_lossy());
                            });
                        }
                        if ui.button("⟳ Rescan").clicked() {
                            self.rescan();
                        }
                    });
                    if self.settings.shelf != Shelf::Continue {
                        egui::ComboBox::from_id_salt("sort")
                            .selected_text(match self.settings.sort {
                                Sort::Name => "Sort: Name",
                                Sort::RecentlyRead => "Sort: Recent",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.settings.sort, Sort::Name, "Name");
                                ui.selectable_value(&mut self.settings.sort, Sort::RecentlyRead, "Recently read");
                            });
                    }
                    ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("🔍 Search").desired_width(200.0));
                });
            });
        });

        let items = self.visible();
        egui::CentralPanel::default().frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(20, 6)).fill(root.visuals().panel_fill)).show(root, |ui| {
            if items.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new(if self.folders.is_empty() && self.settings.shelf == Shelf::All {
                            "Add a folder with your comics and manga, open a file, or drop one onto this window.\n\nSupported: CBZ, CBR, CB7, ZIP, RAR, 7Z, PDF, EPUB and folders of images.\nOr browse MangaDex and OPDS catalogs from the sidebar."
                        } else {
                            "Nothing here yet."
                        })
                        .size(16.0)
                        .weak(),
                    );
                });
                return;
            }
            let gap = 18.0;
            ui.spacing_mut().item_spacing = vec2(gap, gap);
            let cols = ((ui.available_width() + gap) / (CARD.x + gap)).floor().max(1.0) as usize;
            let rows = items.len().div_ceil(cols);
            egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, CARD.y, rows, |ui, range| {
                for row in range {
                    ui.horizontal(|ui| {
                        for p in items.iter().skip(row * cols).take(cols) {
                            self.card(ctx, ui, p);
                        }
                    });
                }
            });
        });
    }

    fn card(&mut self, ctx: &egui::Context, ui: &mut egui::Ui, p: &PathBuf) {
        let (rect, resp) = ui.allocate_exact_size(CARD, Sense::click());
        let lift = ui.ctx().animate_bool(resp.id, resp.hovered()) * 4.0;
        let cover = Rect::from_min_size(rect.min - vec2(0.0, lift), COVER);
        // MangaDex history uses the series cover instead of downloading the chapter's first page.
        let md_cover = self.settings.md_covers.get(p).cloned();
        let tex = if let Some(url) = md_cover {
            self.covers.get(ctx, &url)
        } else { match self.thumbs.get(p) {
            Some(Thumb::Ready(t)) => Some(t.clone()),
            Some(_) => None,
            None => {
                self.thumbs.insert(p.clone(), Thumb::Loading);
                let _ = self.thumb_tx.send(p.clone());
                None
            }
        } };
        paint_cover(ui, cover, tex.as_ref(), "", lift > 0.0);
        let painter = ui.painter();
        match self.thumbs.get(p) {
            Some(Thumb::Failed) => {
                painter.text(cover.center(), egui::Align2::CENTER_CENTER, "⚠", egui::FontId::proportional(32.0), Color32::GRAY);
            }
            Some(Thumb::Loading) => {
                painter.text(cover.center(), egui::Align2::CENTER_CENTER, "…", egui::FontId::proportional(28.0), Color32::GRAY);
            }
            _ => {}
        }
        let info = self.infos.get(p).cloned().unwrap_or_default();
        if info.pages > 0 && info.last_read.is_some() {
            let done = ((info.page + 1) as f32 / info.pages as f32).min(1.0);
            let track = Rect::from_min_size(pos2(cover.left() + 8.0, cover.bottom() - 10.0), vec2(COVER.x - 16.0, 4.0));
            painter.rect_filled(track, 2.0, Color32::from_black_alpha(140));
            painter.rect_filled(Rect::from_min_size(track.min, vec2(track.width() * done, 4.0)), 2.0, ui.visuals().selection.bg_fill);
        }
        if info.favorite {
            let c = cover.right_top() + vec2(-16.0, 16.0);
            painter.circle_filled(c, 12.0, Color32::from_black_alpha(150));
            painter.text(c, egui::Align2::CENTER_CENTER, "★", egui::FontId::proportional(15.0), Color32::GOLD);
        }
        if mangadex::parse_path(p).is_some() {
            let r = Rect::from_min_size(cover.left_top() + vec2(8.0, 8.0), vec2(26.0, 18.0));
            painter.rect_filled(r, 4.0, Color32::from_rgb(255, 103, 64));
            painter.text(r.center(), egui::Align2::CENTER_CENTER, "MD", egui::FontId::proportional(11.0), Color32::WHITE);
        }
        let mut job = egui::text::LayoutJob::default();
        job.append(&self.display_title(p), 0.0, egui::TextFormat { color: ui.visuals().strong_text_color(), font_id: egui::FontId::proportional(14.0), ..Default::default() });
        if info.pages > 0 {
            let sub = if info.page + 1 >= info.pages { "\nFinished".to_string() } else { format!("\nPage {} of {}", info.page + 1, info.pages) };
            job.append(&sub, 0.0, egui::TextFormat { color: ui.visuals().weak_text_color(), font_id: egui::FontId::proportional(12.0), ..Default::default() });
        }
        job.wrap = egui::text::TextWrapping { max_rows: 3, break_anywhere: false, overflow_character: Some('…'), max_width: CARD.x };
        let label_rect = Rect::from_min_max(pos2(rect.left(), cover.bottom() + lift + 6.0), rect.max);
        card_text(ui, label_rect, job);
        let resp = resp.on_hover_text(p.to_string_lossy());
        if resp.clicked() {
            self.open(ctx, p, None);
        }
        resp.context_menu(|ui| {
            let info = self.infos.entry(p.clone()).or_default();
            if ui.button(if info.favorite { "☆ Remove from favorites" } else { "★ Add to favorites" }).clicked() {
                info.favorite = !info.favorite;
                self.db.save(p, info);
                ui.close();
            }
            if ui.button("↺ Mark as unread").clicked() {
                info.page = 0;
                info.last_read = None;
                self.db.save(p, info);
                ui.close();
            }
            ui.menu_button("🏷 Labels", |ui| {
                let mine = self.labels.get(p).cloned().unwrap_or_default();
                for l in self.all_labels() {
                    let mut on = mine.contains(&l);
                    if ui.checkbox(&mut on, &l).changed() {
                        self.db.set_label(p, &l, on);
                        self.labels = self.db.labels();
                    }
                }
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.forms.new_label).hint_text("New label").desired_width(120.0));
                    if ui.button("Add").clicked() && !self.forms.new_label.trim().is_empty() {
                        self.db.set_label(p, self.forms.new_label.trim(), true);
                        self.labels = self.db.labels();
                        self.forms.new_label.clear();
                    }
                });
            });
            if ui.button("🔗 Tracking…").clicked() {
                self.track_win = Some(TrackWin::new(series_of(p), title(p.parent().unwrap_or(p))));
                ui.close();
            }
            if mangadex::parse_path(p).is_some() && ui.button("✕ Remove from history").clicked() {
                self.db.forget(p);
                self.infos.remove(p);
                self.labels.remove(p);
                ui.close();
            }
        });
    }

    // ---------------- Settings ----------------

    fn settings_ui(&mut self, ctx: &egui::Context, root: &mut egui::Ui) {
        egui::CentralPanel::default().frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(24, 16)).fill(root.visuals().panel_fill)).show(root, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.set_max_width(820.0);
                ui.heading(RichText::new("Settings").strong());
                ui.add_space(10.0);
                section(ui, "Theme", |ui| self.theme_ui(ctx, ui));
                section(ui, "Keyboard shortcuts", |ui| self.keys_ui(ctx, ui));
                section(ui, "Tap zones & gamepad", |ui| {
                    ui.label("Clicking the left, middle or right part of a page runs:");
                    ui.horizontal(|ui| {
                        for (i, name) in ["Left", "Middle", "Right"].iter().enumerate() {
                            egui::ComboBox::from_label(*name).selected_text(self.settings.keymap.taps[i].label()).show_ui(ui, |ui| {
                                for c in Cmd::ALL {
                                    ui.selectable_value(&mut self.settings.keymap.taps[i], c, c.label());
                                }
                            });
                        }
                    });
                    ui.add_space(6.0);
                    ui.label(RichText::new("Gamepad buttons (Xbox / PlayStation / generic controllers)").strong());
                    egui::Grid::new("pad").striped(true).show(ui, |ui| {
                        for (_, c, name) in input::PAD {
                            ui.label(*name);
                            ui.label(c.label());
                            ui.end_row();
                        }
                    });
                });
                section(ui, "MangaDex", |ui| self.mangadex_settings(ctx, ui));
                section(ui, "Tracking (AniList & MyAnimeList)", |ui| self.tracking_settings(ctx, ui));
                section(ui, "AI colorizing", |ui| {
                    ui.label("Colorizing runs an ONNX image-to-image model you provide (for example a manga colorization model exported to .onnx).");
                    ui.label(RichText::new("Input: an RGB image (1×3×H×W, values 0–1). Output: the colored image in the same layout.").weak().small());
                    ui.horizontal(|ui| {
                        let name = self.settings.model.as_ref().map_or("No model chosen".into(), |m| m.to_string_lossy().into_owned());
                        ui.label(name);
                        if ui.button("Choose model…").clicked()
                            && let Some(f) = rfd::FileDialog::new().add_filter("ONNX model", &["onnx"]).pick_file()
                        {
                            self.settings.model = Some(f);
                        }
                        if self.settings.model.is_some() && ui.button("Remove").clicked() {
                            self.settings.model = None;
                        }
                    });
                    ui.label(RichText::new("Needs onnxruntime.dll next to the app (it is downloaded with the build).").weak().small());
                });
                section(ui, "Downloads", |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Downloaded chapters and books go to:");
                        ui.monospace(self.settings.downloads.to_string_lossy());
                        if ui.button("Change…").clicked()
                            && let Some(f) = rfd::FileDialog::new().pick_folder()
                        {
                            self.settings.downloads = f;
                        }
                    });
                    ui.label(RichText::new("This folder is added to your library automatically after the first download.").weak().small());
                });
                section(ui, "About", |ui| {
                    ui.label("Oxide Reader — a desktop reader for comics, manga and webtoons.");
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Online manga provided by");
                        ui.hyperlink_to("MangaDex", "https://mangadex.org");
                        ui.label("and the scanlation groups credited on each chapter. This app is free and not affiliated with MangaDex.");
                    });
                });
            });
        });
    }

    fn theme_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(10.0, 10.0);
            for (name, p) in theme::THEMES.iter().map(|(n, p)| (n.to_string(), *p)).chain([("Custom".to_string(), self.settings.custom)]) {
                let on = self.settings.theme == name;
                let (r, resp) = ui.allocate_exact_size(vec2(110.0, 74.0), Sense::click());
                let c = |x: [u8; 3]| Color32::from_rgb(x[0], x[1], x[2]);
                let painter = ui.painter();
                painter.rect_filled(r, 10.0, c(p.bg));
                painter.rect_filled(Rect::from_min_size(r.min + vec2(8.0, 8.0), vec2(30.0, 40.0)), 4.0, c(p.panel));
                painter.rect_filled(Rect::from_min_size(r.min + vec2(44.0, 8.0), vec2(58.0, 18.0)), 4.0, c(p.card));
                painter.rect_filled(Rect::from_min_size(r.min + vec2(44.0, 30.0), vec2(34.0, 18.0)), 9.0, c(p.accent));
                painter.text(r.left_bottom() + vec2(8.0, -6.0), egui::Align2::LEFT_BOTTOM, &name, egui::FontId::proportional(12.0), c(p.text));
                let stroke = if on { egui::Stroke::new(3.0, ui.visuals().selection.bg_fill) } else { egui::Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color) };
                painter.rect_stroke(r, 10.0, stroke, egui::StrokeKind::Outside);
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    self.settings.theme = name;
                    changed = true;
                }
            }
        });
        if self.settings.theme == "Custom" {
            ui.add_space(6.0);
            let p = &mut self.settings.custom;
            egui::Grid::new("custom").show(ui, |ui| {
                for (label, col) in [("Background", &mut p.bg), ("Panels", &mut p.panel), ("Cards & buttons", &mut p.card), ("Text", &mut p.text), ("Accent", &mut p.accent)] {
                    ui.label(label);
                    changed |= ui.color_edit_button_srgb(col).changed();
                    ui.end_row();
                }
                ui.label("Dark theme");
                changed |= ui.checkbox(&mut p.dark, "").changed();
                ui.end_row();
            });
        }
        if changed {
            theme::apply(ctx, &self.settings.palette());
        }
    }

    fn keys_ui(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        // Recording a new shortcut: the next key press (with modifiers) becomes the binding.
        if let Some(c) = self.forms.capture {
            let pressed = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Key { key, pressed: true, modifiers, .. } => Some(input::shortcut_text(*key, *modifiers)),
                    _ => None,
                })
            });
            if let Some(k) = pressed {
                if k != "Escape" {
                    self.settings.keymap.keys.retain(|(_, x)| *x != k);
                    self.settings.keymap.keys.push((c, k));
                }
                self.forms.capture = None;
            }
        }
        ui.label(RichText::new("Click + and press a key (with Ctrl / Shift / Alt if you like). Esc cancels.").weak());
        egui::Grid::new("keys").striped(true).num_columns(2).spacing(vec2(16.0, 6.0)).show(ui, |ui| {
            for c in Cmd::ALL {
                ui.label(c.label());
                ui.horizontal_wrapped(|ui| {
                    for k in self.settings.keymap.keys_for(c) {
                        let chip = egui::Button::new(RichText::new(format!("{k}  ✕")).monospace()).corner_radius(6);
                        if ui.add(chip).on_hover_text("Remove").clicked() {
                            self.settings.keymap.keys.retain(|(x, y)| !(*x == c && *y == k));
                        }
                    }
                    let recording = self.forms.capture == Some(c);
                    if ui.add(egui::Button::selectable(recording, if recording { "Press a key…" } else { "+" })).clicked() {
                        self.forms.capture = if recording { None } else { Some(c) };
                    }
                });
                ui.end_row();
            }
        });
        if ui.button("Reset shortcuts to defaults").clicked() {
            self.settings.keymap = Keymap::default();
        }
    }

    fn mangadex_settings(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        let s = &mut self.settings.md;
        egui::Grid::new("mdprefs").num_columns(2).spacing(vec2(12.0, 6.0)).show(ui, |ui| {
            ui.label("Chapter language");
            egui::ComboBox::from_id_salt("mdlang").selected_text(&s.lang).show_ui(ui, |ui| {
                for l in ["en", "ja", "es", "es-la", "pt-br", "fr", "de", "it", "ru", "tr", "id", "vi", "pl", "ko", "zh", "zh-hk", "ar", "th"] {
                    ui.selectable_value(&mut s.lang, l.to_string(), l);
                }
            });
            ui.end_row();
            ui.label("Content");
            ui.horizontal(|ui| {
                ui.checkbox(&mut s.suggestive, "Suggestive");
                ui.checkbox(&mut s.erotica, "Erotica");
            });
            ui.end_row();
            ui.label("Images");
            ui.checkbox(&mut s.data_saver, "Data saver (smaller, compressed pages)");
            ui.end_row();
        });
        ui.add_space(8.0);
        ui.label(RichText::new("Account").strong());
        if mangadex::logged_in() {
            ui.horizontal(|ui| {
                ui.label(format!("✅ Logged in as {}", s.username));
                if ui.button("Log out").clicked() {
                    mangadex::logout();
                }
            });
            ui.label(RichText::new("Follows, reading status and read markers sync with your MangaDex account.").weak().small());
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Needs a personal API client: create one under");
            ui.hyperlink_to("mangadex.org → Settings → API Clients", "https://mangadex.org/settings");
            ui.label("and wait for it to be approved.");
        });
        egui::Grid::new("mdlogin").num_columns(2).spacing(vec2(12.0, 6.0)).show(ui, |ui| {
            ui.label("Client ID");
            ui.add(egui::TextEdit::singleline(&mut s.client_id).hint_text("personal-client-…").desired_width(320.0));
            ui.end_row();
            ui.label("Client secret");
            ui.add(egui::TextEdit::singleline(&mut self.forms.md_secret).password(true).desired_width(320.0));
            ui.end_row();
            ui.label("Username");
            ui.add(egui::TextEdit::singleline(&mut s.username).desired_width(320.0));
            ui.end_row();
            ui.label("Password");
            ui.add(egui::TextEdit::singleline(&mut self.forms.md_password).password(true).desired_width(320.0));
            ui.end_row();
        });
        let ready = !s.client_id.is_empty() && !self.forms.md_secret.is_empty() && !s.username.is_empty() && !self.forms.md_password.is_empty();
        ui.horizontal(|ui| {
            if ui.add_enabled(ready && self.login.is_none(), egui::Button::new("Log in")).clicked() {
                let (c, sec, u, p) = (s.client_id.clone(), std::mem::take(&mut self.forms.md_secret), s.username.clone(), std::mem::take(&mut self.forms.md_password));
                self.login = Some(Task::spawn(ctx, move || mangadex::login(&c, &sec, &u, &p).map(|_| "Logged in to MangaDex".to_string())));
            }
            if self.login.is_some() {
                ui.spinner();
            }
        });
        ui.label(RichText::new("Your password is only sent to MangaDex. The login is kept in Windows Credential Manager.").weak().small());
    }

    fn tracking_settings(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.checkbox(&mut self.settings.auto_track, "Update my list when I finish a chapter");
        ui.add_space(6.0);
        // AniList: implicit grant; AniList shows the token on its page and the user pastes it here.
        ui.label(RichText::new("AniList").strong());
        if Service::AniList.signed_in() {
            ui.horizontal(|ui| {
                ui.label("✅ Signed in");
                if ui.button("Sign out").clicked() {
                    Service::AniList.sign_out();
                }
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.label("Create an API client at");
                ui.hyperlink_to("anilist.co/settings/developer", "https://anilist.co/settings/developer");
                ui.label("with redirect URL https://anilist.co/api/v2/oauth/pin");
            });
            ui.horizontal(|ui| {
                ui.label("Client ID");
                ui.add(egui::TextEdit::singleline(&mut self.settings.track.anilist_client_id).desired_width(120.0));
                if ui.add_enabled(!self.settings.track.anilist_client_id.is_empty(), egui::Button::new("Sign in…")).clicked() {
                    ctx.open_url(egui::OpenUrl::new_tab(tracking::anilist_auth_url(&self.settings.track.anilist_client_id)));
                }
            });
            ui.horizontal(|ui| {
                ui.label("Paste the token AniList shows:");
                ui.add(egui::TextEdit::singleline(&mut self.forms.anilist_token).password(true).desired_width(260.0));
                if ui.add_enabled(!self.forms.anilist_token.trim().is_empty(), egui::Button::new("Save")).clicked() {
                    match net::secret_set("anilist", self.forms.anilist_token.trim()) {
                        Ok(_) => self.say("Signed in to AniList"),
                        Err(e) => self.say(format!("Could not save the AniList token: {e}")),
                    }
                    self.forms.anilist_token.clear();
                }
            });
        }
        ui.add_space(8.0);
        ui.label(RichText::new("MyAnimeList").strong());
        if Service::Mal.signed_in() {
            ui.horizontal(|ui| {
                ui.label("✅ Signed in");
                if ui.button("Sign out").clicked() {
                    Service::Mal.sign_out();
                }
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.label("Create an API client (type \"other\") at");
                ui.hyperlink_to("myanimelist.net/apiconfig", "https://myanimelist.net/apiconfig");
                ui.label(format!("with App Redirect URL {}", tracking::MAL_REDIRECT));
            });
            ui.horizontal(|ui| {
                ui.label("Client ID");
                ui.add(egui::TextEdit::singleline(&mut self.settings.track.mal_client_id).desired_width(280.0));
                let can = !self.settings.track.mal_client_id.is_empty() && self.login.is_none();
                if ui.add_enabled(can, egui::Button::new("Sign in…")).clicked() {
                    let (id, c2) = (self.settings.track.mal_client_id.clone(), ctx.clone());
                    self.login = Some(Task::spawn(ctx, move || {
                        tracking::mal_sign_in(&id, |url| {
                            c2.open_url(egui::OpenUrl::new_tab(url));
                            c2.request_repaint();
                        })
                        .map(|_| "Signed in to MyAnimeList".to_string())
                    }));
                }
                if self.login.is_some() {
                    ui.spinner();
                    ui.label("Finish signing in in your browser…");
                }
            });
        }
    }

    fn tracking_window(&mut self, ctx: &egui::Context) {
        let Some(w) = &mut self.track_win else { return };
        let mut open = true;
        let mut link = None;
        let mut unlink = None;
        egui::Window::new("Tracking").open(&mut open).collapsible(false).default_width(460.0).show(ctx, |ui| {
            ui.label(RichText::new(&w.series).weak().small());
            let links = self.db.tracks(&w.series);
            for svc in [Service::AniList, Service::Mal] {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(svc.name()).strong());
                    match links.iter().find(|(k, ..)| k == svc.key()) {
                        Some((_, id, t)) => {
                            ui.hyperlink_to(t, svc.page_url(*id));
                            if ui.small_button("Unlink").clicked() {
                                unlink = Some(svc);
                            }
                        }
                        None => {
                            ui.label(RichText::new("not linked").weak());
                        }
                    }
                    if !svc.signed_in() {
                        ui.label(RichText::new("(sign in under Settings)").weak().small());
                    }
                });
            }
            ui.separator();
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt("tsvc").selected_text(w.service.name()).show_ui(ui, |ui| {
                    ui.selectable_value(&mut w.service, Service::AniList, "AniList");
                    ui.selectable_value(&mut w.service, Service::Mal, "MyAnimeList");
                });
                let r = ui.add(egui::TextEdit::singleline(&mut w.query).hint_text("Search title").desired_width(220.0));
                let go = ui.button("Search").clicked() || (r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                if go && !w.query.trim().is_empty() {
                    let (svc, q, cfg) = (w.service, w.query.clone(), self.settings.track.clone());
                    w.search = Some(Task::spawn(ctx, move || tracking::search(svc, &q, &cfg)));
                }
            });
            if let Some(r) = net::take(&mut w.search) {
                match r {
                    Ok(h) => w.hits = h,
                    Err(e) => {
                        w.hits.clear();
                        ui.colored_label(ui.visuals().error_fg_color, e);
                    }
                }
            }
            if w.search.is_some() {
                ui.spinner();
            }
            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                for h in &w.hits {
                    ui.horizontal(|ui| {
                        if ui.button("Link").clicked() {
                            link = Some((w.service, h.id, h.title.clone()));
                        }
                        ui.label(&h.title);
                        if let Some(c) = h.chapters {
                            ui.label(RichText::new(format!("{c} ch.")).weak());
                        }
                    });
                }
            });
        });
        let series = w.series.clone();
        if let Some((svc, id, t)) = link {
            self.db.set_track(&series, svc.key(), Some((id, &t)));
        }
        if let Some(svc) = unlink {
            self.db.set_track(&series, svc.key(), None);
        }
        if !open {
            self.track_win = None;
        }
    }

    /// When a chapter is finished: update AniList/MAL and MangaDex read markers (once per chapter per session).
    fn sync_finished(&mut self, ctx: &egui::Context) {
        let Some(i) = self.active else { return };
        let r = &self.tabs[i].r;
        if !r.finished || self.synced.contains(&r.path) {
            return;
        }
        self.synced.insert(r.path.clone());
        if let Some((manga, chapter)) = mangadex::parse_path(&r.path)
            && mangadex::logged_in()
        {
            self.jobs.push(Task::spawn(ctx, move || mangadex::mark_read(&manga, &chapter, true).map(|_| String::new())));
        }
        if !self.settings.auto_track {
            return;
        }
        let number = r.chapters.iter().find(|c| c.path == r.path).and_then(|c| c.number).or_else(|| source::chapter_number(&title(&r.path)));
        let Some(n) = number else { return };
        for (key, id, name) in self.db.tracks(&r.series) {
            let Some(svc) = Service::from_key(&key).filter(|s| s.signed_in()) else { continue };
            let cfg = self.settings.track.clone();
            self.jobs.push(Task::spawn(ctx, move || {
                let now = tracking::update(svc, id, n.floor() as i64, &cfg)?;
                Ok(format!("{}: {name} → chapter {now}", svc.name()))
            }));
        }
    }

    fn poll_tasks(&mut self) {
        for (id, task) in std::mem::take(&mut self.chapter_tasks) {
            match task.poll() {
                None => self.chapter_tasks.push((id, task)),
                Some(Ok(list)) => {
                    if let Some(t) = self.tabs.iter_mut().find(|t| t.id == id) {
                        t.r.chapters = list;
                        let p = t.r.path.clone();
                        if let Some(c) = t.r.chapters.iter().find(|c| c.path == p) {
                            let manga = t.r.title.split(" — ").next().unwrap_or_default().to_string();
                            t.r.title = format!("{manga} — {}", c.title);
                        }
                    }
                }
                Some(Err(e)) => self.say(format!("Could not load the chapter list: {e}")),
            }
        }
        let mut msgs = vec![];
        self.jobs.retain(|t| match t.poll() {
            None => true,
            Some(Ok(m)) => {
                msgs.push(m);
                false
            }
            Some(Err(e)) => {
                msgs.push(e);
                false
            }
        });
        if let Some(r) = net::take(&mut self.login) {
            msgs.push(r.unwrap_or_else(|e| format!("Sign-in failed: {e}")));
        }
        for m in msgs.into_iter().filter(|m| !m.is_empty()) {
            self.say(m);
        }
    }

    fn status_toast(&mut self, ctx: &egui::Context) {
        let Some((msg, at)) = &self.status else { return };
        if at.elapsed() > Duration::from_secs(5) {
            self.status = None;
            return;
        }
        egui::Area::new(egui::Id::unique("status")).anchor(egui::Align2::RIGHT_BOTTOM, vec2(-20.0, -50.0)).show(ctx, |ui| {
            egui::Frame::popup(ui.style()).inner_margin(12).corner_radius(10).show(ui, |ui| {
                ui.set_max_width(380.0);
                ui.label(msg);
            });
        });
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

/// A titled card grouping related settings.
fn section(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style()).fill(ui.visuals().window_fill).corner_radius(12).inner_margin(16).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title).size(18.0).strong());
        ui.add_space(6.0);
        body(ui);
    });
    ui.add_space(12.0);
}

impl TrackWin {
    fn new(series: String, query: String) -> TrackWin {
        let service = if Service::Mal.signed_in() && !Service::AniList.signed_in() { Service::Mal } else { Service::AniList };
        TrackWin { series, query, service, search: None, hits: vec![] }
    }
}

impl eframe::App for App {
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = &root.ctx().clone();
        if let Some(rx) = &self.scanning
            && let Ok(found) = rx.try_recv()
        {
            self.comics = found;
            self.scanning = None;
        }
        for (p, img) in self.thumb_rx.try_iter() {
            let t = match img {
                Some(img) => Thumb::Ready(ctx.load_texture(p.to_string_lossy(), img, egui::TextureOptions::LINEAR)),
                None => Thumb::Failed,
            };
            self.thumbs.insert(p, t);
        }
        if let Some(p) = ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf())) {
            self.open_or_add(ctx, &p);
        }
        self.poll_tasks();
        let pad: Vec<Cmd> = self.pad.try_iter().collect();

        if !self.tabs.is_empty() {
            self.tab_bar(root);
        }
        if let Some(i) = self.active {
            let model = self.settings.model.clone();
            let action = self.tabs[i].r.ui(root, &mut self.settings.read, &self.db, &self.settings.keymap, &pad, model.as_deref());
            match action {
                Action::None => {}
                Action::Chapter(c) => {
                    let p = self.tabs[i].r.chapters[c].path.clone();
                    self.load_into(i, &p);
                }
                Action::Cmd(Cmd::Back) => self.active = None,
                Action::Cmd(Cmd::CloseTab) => self.close_tab(i),
                Action::Cmd(Cmd::NextTab) => self.active = Some((i + 1) % self.tabs.len()),
                Action::Cmd(Cmd::PrevTab) => self.active = Some((i + self.tabs.len() - 1) % self.tabs.len()),
                Action::Cmd(_) => {}
            }
            // Save progress whenever the page or page count changes.
            if let Some(t) = self.active.and_then(|a| self.tabs.get(a)) {
                let r = &t.r;
                if let Some(info) = self.infos.get_mut(&r.path)
                    && r.len > 0
                    && (info.page != r.page || info.pages != r.len)
                {
                    info.page = r.page;
                    info.pages = r.len;
                    info.last_read = Some(db::now());
                    self.db.save(&r.path, info);
                }
            }
            self.sync_finished(ctx);
        } else {
            if !self.tabs.is_empty() {
                let k = self.settings.keymap.pressed(ctx, false);
                if k.contains(&Cmd::NextTab) {
                    self.active = Some(0);
                }
            }
            self.sidebar(root);
            match self.screen {
                Screen::Library => self.library(ctx, root),
                Screen::Settings => self.settings_ui(ctx, root),
                Screen::MangaDex => {
                    let dl = self.settings.downloads.clone();
                    let mut action = mangadex::Action::None;
                    egui::CentralPanel::default().frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(20, 14)).fill(root.visuals().panel_fill)).show(root, |ui| {
                        action = self.md.ui(ui, &mut self.settings.md, &mut self.covers, &dl);
                    });
                    match action {
                        mangadex::Action::None => {}
                        mangadex::Action::Open { path, title, manga } => self.open(ctx, &path, Some((&manga, title))),
                        mangadex::Action::Downloaded(p) => {
                            self.add_folder(&dl);
                            self.say(format!("Downloaded {}", title(&p)));
                        }
                        mangadex::Action::Status(s) => self.say(s),
                    }
                }
                Screen::Catalogs => {
                    let dl = self.settings.downloads.clone();
                    let mut action = opds::Action::None;
                    egui::CentralPanel::default().frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(20, 14)).fill(root.visuals().panel_fill)).show(root, |ui| {
                        action = self.opds.ui(ui, &mut self.settings.catalogs, &mut self.covers, &dl);
                    });
                    match action {
                        opds::Action::None => {}
                        opds::Action::Downloaded(p) => {
                            self.add_folder(&dl);
                            self.open(ctx, &p, None);
                        }
                        opds::Action::Status(s) => self.say(s),
                    }
                }
            }
        }
        self.tracking_window(ctx);
        self.status_toast(ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "settings", &self.settings);
    }
}

/// Portable mode: with `portable.txt` next to the executable, all data lives in a `data` folder beside it.
fn portable_dir() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    dir.join("portable.txt").exists().then(|| dir.join("data"))
}

fn main() -> eframe::Result {
    // Carry the library and settings over from the old "Comic Reader" name.
    if portable_dir().is_none()
        && let Some(d) = dirs::data_dir()
    {
        for (old, new) in [("comic-reader", "oxide-reader"), ("Comic Reader", "Oxide Reader")] {
            if d.join(old).exists() && !d.join(new).exists() {
                let _ = std::fs::rename(d.join(old), d.join(new));
            }
        }
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 860.0])
            .with_min_inner_size([720.0, 480.0])
            .with_title("Oxide Reader")
            .with_drag_and_drop(true)
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png")).unwrap_or_default()),
        persistence_path: portable_dir().map(|d| d.join("settings")),
        ..Default::default()
    };
    eframe::run_native("Oxide Reader", options, Box::new(|cc| Ok(Box::new(App::new(cc)?))))
}

/// Paints a card's caption without allocating layout space (allocating would push the next card in a wrapped grid down).
pub fn card_text(ui: &egui::Ui, r: Rect, job: egui::text::LayoutJob) {
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    ui.painter().with_clip_rect(r).galley(r.left_top(), galley, ui.visuals().text_color());
}
