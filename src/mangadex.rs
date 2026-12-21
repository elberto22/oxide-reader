//! MangaDex: search, read online, download chapters, and account sync (follows, status, read markers).
//! API rules followed: real User-Agent, ~4 req/s, no auth on image hosts, MangaDex@Home reporting,
//! credit to MangaDex and scanlation groups.

use crate::net::{self, Task, Throttle};
use anyhow::{Context, Result, anyhow, bail};
use eframe::egui::{self, RichText, vec2};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

const API: &str = "https://api.mangadex.org";
const TOKEN_URL: &str = "https://auth.mangadex.org/realms/mangadex/protocol/openid-connect/token";

static THROTTLE: std::sync::LazyLock<Throttle> = std::sync::LazyLock::new(|| Throttle::new(Duration::from_millis(250)));
static DATA_SAVER: AtomicBool = AtomicBool::new(false);
/// (client id, access token, when it was issued)
static SESSION: Mutex<Option<(String, String, Instant)>> = Mutex::new(None);

// ---------- Library paths: online chapters are stored as "mangadex://<manga id>/<chapter id>" ----------

pub fn chapter_path(manga: &str, chapter: &str) -> PathBuf {
    PathBuf::from(format!("mangadex://{manga}/{chapter}"))
}

pub fn parse_path(p: &Path) -> Option<(String, String)> {
    let s = p.to_str()?.strip_prefix("mangadex://")?;
    let (m, c) = s.split_once('/')?;
    Some((m.to_string(), c.to_string()))
}

// ---------- Data ----------

#[derive(Clone, Default)]
pub struct Manga {
    pub id: String,
    pub title: String,
    pub description: String,
    pub cover: Option<String>,
    pub status: String,
    pub year: Option<i64>,
    pub author: String,
    pub tags: Vec<String>,
    pub anilist: Option<i64>,
    pub mal: Option<i64>,
}

#[derive(Clone, Default)]
pub struct Chapter {
    pub id: String,
    pub manga: String,
    pub volume: Option<String>,
    pub chapter: Option<String>,
    pub title: String,
    pub pages: i64,
    pub external: Option<String>,
    pub group: String,
    pub date: String,
}

impl Chapter {
    pub fn label(&self) -> String {
        let mut s = String::new();
        if let Some(v) = &self.volume {
            s += &format!("Vol. {v} ");
        }
        s += &match &self.chapter {
            Some(c) => format!("Ch. {c}"),
            None => "Oneshot".into(),
        };
        if !self.title.is_empty() {
            s += &format!(" - {}", self.title);
        }
        s
    }
}

/// Picks the best language from a localized map: preferred, English, romaji, else any.
fn localized(v: &Value, lang: &str) -> String {
    for k in [lang, "en", "ja-ro", "ko-ro", "zh-ro"] {
        if let Some(s) = v[k].as_str() {
            return s.to_string();
        }
    }
    v.as_object().and_then(|o| o.values().find_map(Value::as_str)).unwrap_or_default().to_string()
}

fn rel<'a>(v: &'a Value, kind: &str) -> impl Iterator<Item = &'a Value> {
    v["relationships"].as_array().into_iter().flatten().filter(move |r| r["type"] == kind)
}

fn parse_manga(v: &Value, lang: &str) -> Manga {
    let a = &v["attributes"];
    let id = v["id"].as_str().unwrap_or_default().to_string();
    let mut title = localized(&a["title"], lang);
    // The main title is often romaji; prefer an alt title in the user's language if there is one.
    if a["title"][lang].is_null()
        && let Some(t) = a["altTitles"].as_array().into_iter().flatten().find_map(|t| t[lang].as_str())
    {
        title = t.to_string();
    }
    let cover = rel(v, "cover_art")
        .find_map(|r| r["attributes"]["fileName"].as_str())
        .map(|f| format!("https://uploads.mangadex.org/covers/{id}/{f}.256.jpg"));
    let id_num = |k: &str| a["links"][k].as_str().and_then(|s| s.parse().ok());
    Manga {
        title,
        description: strip_markdown(&localized(&a["description"], lang)),
        cover,
        status: a["status"].as_str().unwrap_or_default().to_string(),
        year: a["year"].as_i64(),
        author: rel(v, "author").filter_map(|r| r["attributes"]["name"].as_str()).collect::<Vec<_>>().join(", "),
        tags: a["tags"].as_array().into_iter().flatten().map(|t| localized(&t["attributes"]["name"], lang)).collect(),
        anilist: id_num("al"),
        mal: id_num("mal"),
        id,
    }
}

fn parse_chapter(v: &Value) -> Chapter {
    let a = &v["attributes"];
    let s = |k: &str| a[k].as_str().filter(|s| !s.is_empty()).map(str::to_string);
    Chapter {
        id: v["id"].as_str().unwrap_or_default().to_string(),
        manga: rel(v, "manga").find_map(|r| r["id"].as_str()).unwrap_or_default().to_string(),
        volume: s("volume"),
        chapter: s("chapter"),
        title: s("title").unwrap_or_default(),
        pages: a["pages"].as_i64().unwrap_or(0),
        external: s("externalUrl"),
        group: rel(v, "scanlation_group").filter_map(|r| r["attributes"]["name"].as_str()).collect::<Vec<_>>().join(", "),
        date: s("readableAt").or(s("publishAt")).map(|d| d.chars().take(10).collect()).unwrap_or_default(),
    }
}

// ---------- HTTP ----------

fn call(method: &str, path: &str, query: &[(&str, String)], body: Option<Value>, auth: bool) -> Result<Value> {
    let url = format!("{API}{path}");
    for attempt in 0..3 {
        THROTTLE.wait();
        let token = if auth { Some(format!("Bearer {}", access_token()?)) } else { None };
        let res = match method {
            "GET" | "DELETE" => {
                let mut r = if method == "GET" { net::agent().get(&url) } else { net::agent().delete(&url) };
                for (k, v) in query {
                    r = r.query(*k, v);
                }
                if let Some(t) = &token {
                    r = r.header("Authorization", t);
                }
                r.call()
            }
            _ => {
                let mut r = net::agent().post(&url);
                for (k, v) in query {
                    r = r.query(*k, v);
                }
                if let Some(t) = &token {
                    r = r.header("Authorization", t);
                }
                match &body {
                    Some(b) => r.send_json(b),
                    None => r.send_empty(),
                }
            }
        };
        match res {
            Ok(mut resp) => return Ok(resp.body_mut().with_config().limit(64 << 20).read_json()?),
            // Rate limited: back off instead of retrying immediately (repeated 429s get the IP banned).
            Err(ureq::Error::StatusCode(429)) if attempt < 2 => std::thread::sleep(Duration::from_secs(5)),
            Err(ureq::Error::StatusCode(401)) if auth && attempt == 0 => {
                if let Some(s) = SESSION.lock().unwrap().as_mut() {
                    s.2 = Instant::now() - Duration::from_secs(3600); // force a token refresh
                }
            }
            Err(ureq::Error::StatusCode(c)) => bail!("MangaDex returned HTTP {c} for {path}"),
            Err(e) => return Err(e.into()),
        }
    }
    bail!("MangaDex is rate limiting us; try again in a minute")
}

fn get(path: &str, query: &[(&str, String)]) -> Result<Value> {
    call("GET", path, query, None, false)
}

pub struct Prefs {
    pub lang: String,
    pub ratings: Vec<&'static str>,
}

pub fn search(q: &str, p: &Prefs, offset: usize) -> Result<(Vec<Manga>, usize)> {
    let mut query = vec![
        ("limit", "40".into()),
        ("offset", offset.to_string()),
        ("includes[]", "cover_art".into()),
        ("includes[]", "author".into()),
        ("availableTranslatedLanguage[]", p.lang.clone()),
    ];
    if q.trim().is_empty() {
        query.push(("order[followedCount]", "desc".into()));
    } else {
        query.push(("title", q.trim().into()));
        query.push(("order[relevance]", "desc".into()));
    }
    query.extend(p.ratings.iter().map(|r| ("contentRating[]", r.to_string())));
    let v = get("/manga", &query)?;
    let list = v["data"].as_array().into_iter().flatten().map(|m| parse_manga(m, &p.lang)).collect();
    Ok((list, v["total"].as_u64().unwrap_or(0) as usize))
}

pub fn feed(manga: &str, lang: &str) -> Result<Vec<Chapter>> {
    let mut out = Vec::new();
    loop {
        let v = get(
            &format!("/manga/{manga}/feed"),
            &[
                ("limit", "500".into()),
                ("offset", out.len().to_string()),
                ("translatedLanguage[]", lang.into()),
                ("order[volume]", "asc".into()),
                ("order[chapter]", "asc".into()),
                ("includes[]", "scanlation_group".into()),
                ("contentRating[]", "safe".into()),
                ("contentRating[]", "suggestive".into()),
                ("contentRating[]", "erotica".into()),
                ("contentRating[]", "pornographic".into()),
            ],
        )?;
        let page: Vec<Chapter> = v["data"].as_array().into_iter().flatten().map(parse_chapter).collect();
        let total = v["total"].as_u64().unwrap_or(0) as usize;
        let done = page.is_empty();
        out.extend(page.into_iter().map(|mut c| {
            c.manga = manga.to_string();
            c
        }));
        // The API refuses offset + limit > 10,000.
        if done || out.len() >= total || out.len() + 500 > 10_000 {
            return Ok(out);
        }
    }
}

pub fn chapter_pages(chapter: &str) -> Result<Vec<String>> {
    let v = get(&format!("/at-home/server/{chapter}"), &[])?;
    let base = v["baseUrl"].as_str().ok_or(anyhow!("no image server"))?;
    let hash = v["chapter"]["hash"].as_str().unwrap_or_default();
    let (dir, key) = if DATA_SAVER.load(Relaxed) { ("data-saver", "dataSaver") } else { ("data", "data") };
    Ok(v["chapter"][key].as_array().into_iter().flatten().filter_map(Value::as_str).map(|f| format!("{base}/{dir}/{hash}/{f}")).collect())
}

/// Downloads one page image. Images from volunteer MangaDex@Home servers must be reported back.
pub fn fetch_page(url: &str) -> Result<Vec<u8>> {
    let start = Instant::now();
    let res = net::agent().get(url).call();
    let (ok, cached, data) = match res {
        Ok(r) => {
            let cached = r.headers().get("X-Cache").and_then(|h| h.to_str().ok()).is_some_and(|h| h.starts_with("HIT"));
            match net::bytes(r) {
                Ok(b) => (true, cached, Ok(b)),
                Err(e) => (false, cached, Err(e)),
            }
        }
        Err(e) => (false, false, Err(e.into())),
    };
    if !url.contains("mangadex.org") {
        let report = json!({
            "url": url,
            "success": ok,
            "cached": cached,
            "bytes": data.as_ref().map_or(0, Vec::len),
            "duration": start.elapsed().as_millis() as u64,
        });
        // Fire and forget: the reader should not wait for the report round-trip.
        std::thread::spawn(move || {
            let _ = net::agent().post("https://api.mangadex.network/report").send_json(report);
        });
    }
    data
}

/// Saves a chapter as a CBZ inside `dir`/<manga title>/.
pub fn download(c: &Chapter, manga_title: &str, dir: &Path) -> Result<PathBuf> {
    let folder = dir.join(net::safe_name(manga_title));
    std::fs::create_dir_all(&folder)?;
    let mut name = c.label();
    if !c.group.is_empty() {
        name += &format!(" [{}]", c.group);
    }
    let dest = folder.join(format!("{}.cbz", net::safe_name(&name)));
    let urls = chapter_pages(&c.id)?;
    if urls.is_empty() {
        bail!("this chapter has no pages on MangaDex");
    }
    let tmp = dest.with_extension("part");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&tmp)?);
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (i, url) in urls.iter().enumerate() {
        let ext = url.rsplit('.').next().unwrap_or("jpg");
        let data = fetch_page(url).with_context(|| format!("page {}", i + 1))?;
        zip.start_file(format!("{:04}.{ext}", i + 1), opts)?;
        zip.write_all(&data)?;
    }
    zip.finish()?;
    std::fs::rename(&tmp, &dest)?;
    Ok(dest)
}

// ---------- Account (personal API client) ----------

pub fn logged_in() -> bool {
    SESSION.lock().unwrap().is_some() || net::secret_get("mangadex-refresh").is_some()
}

fn token_request(form: &[(&str, &str)]) -> Result<Value> {
    let body: String = form.iter().map(|(k, v)| format!("{k}={}", net::url_encode(v))).collect::<Vec<_>>().join("&");
    let resp = net::agent()
        .post(TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(body.as_bytes());
    match resp {
        Ok(mut r) => Ok(r.body_mut().read_json()?),
        Err(ureq::Error::StatusCode(c)) => bail!("MangaDex login failed (HTTP {c}). Check the client ID, secret, username and password."),
        Err(e) => Err(e.into()),
    }
}

/// Logs in once; only the refresh token and client secret are kept (in Windows Credential Manager), never the password.
pub fn login(client_id: &str, secret: &str, user: &str, pass: &str) -> Result<()> {
    let v = token_request(&[
        ("grant_type", "password"),
        ("username", user),
        ("password", pass),
        ("client_id", client_id),
        ("client_secret", secret),
    ])?;
    let access = v["access_token"].as_str().ok_or(anyhow!("no access token"))?;
    net::secret_set("mangadex-refresh", v["refresh_token"].as_str().unwrap_or_default())?;
    net::secret_set("mangadex-secret", secret)?;
    *SESSION.lock().unwrap() = Some((client_id.to_string(), access.to_string(), Instant::now()));
    Ok(())
}

pub fn logout() {
    *SESSION.lock().unwrap() = None;
    let _ = net::secret_set("mangadex-refresh", "");
    let _ = net::secret_set("mangadex-secret", "");
}

pub fn set_client(client_id: &str) {
    let mut s = SESSION.lock().unwrap();
    if s.as_ref().is_none_or(|s| s.0 != client_id) {
        *s = Some((client_id.to_string(), String::new(), Instant::now() - Duration::from_secs(3600)));
    }
}

fn access_token() -> Result<String> {
    let mut guard = SESSION.lock().unwrap();
    let (client, token, at) = guard.as_mut().ok_or(anyhow!("Log in to MangaDex in Settings first"))?;
    // Access tokens last 15 minutes.
    if at.elapsed() > Duration::from_secs(14 * 60) || token.is_empty() {
        let refresh = net::secret_get("mangadex-refresh").ok_or(anyhow!("Log in to MangaDex in Settings first"))?;
        let secret = net::secret_get("mangadex-secret").unwrap_or_default();
        let v = token_request(&[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("client_id", client), ("client_secret", &secret)])?;
        *token = v["access_token"].as_str().ok_or(anyhow!("MangaDex session expired; log in again"))?.to_string();
        if let Some(r) = v["refresh_token"].as_str() {
            net::secret_set("mangadex-refresh", r)?;
        }
        *at = Instant::now();
    }
    Ok(token.clone())
}

pub fn follows(lang: &str) -> Result<Vec<Manga>> {
    let mut out = Vec::new();
    loop {
        let v = call(
            "GET",
            "/user/follows/manga",
            &[("limit", "100".into()), ("offset", out.len().to_string()), ("includes[]", "cover_art".into())],
            None,
            true,
        )?;
        let page: Vec<Manga> = v["data"].as_array().into_iter().flatten().map(|m| parse_manga(m, lang)).collect();
        let total = v["total"].as_u64().unwrap_or(0) as usize;
        let done = page.is_empty();
        out.extend(page);
        if done || out.len() >= total || out.len() >= 2000 {
            return Ok(out);
        }
    }
}

/// Latest chapters of followed manga, newest first, with each manga's title.
pub fn updates(lang: &str) -> Result<Vec<(Chapter, String)>> {
    let v = call(
        "GET",
        "/user/follows/manga/feed",
        &[
            ("limit", "100".into()),
            ("translatedLanguage[]", lang.into()),
            ("order[readableAt]", "desc".into()),
            ("includes[]", "manga".into()),
            ("includes[]", "scanlation_group".into()),
        ],
        None,
        true,
    )?;
    Ok(v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let title = rel(c, "manga").map(|m| localized(&m["attributes"]["title"], lang)).next().unwrap_or_default();
            (parse_chapter(c), title)
        })
        .collect())
}

pub struct AccountState {
    pub following: bool,
    pub status: Option<String>,
    pub read: HashSet<String>,
}

pub fn account_state(manga: &str) -> Result<AccountState> {
    let following = match call("GET", &format!("/user/follows/manga/{manga}"), &[], None, true) {
        Ok(_) => true,
        Err(e) if e.to_string().contains("HTTP 404") => false,
        Err(e) => return Err(e),
    };
    let status = call("GET", &format!("/manga/{manga}/status"), &[], None, true)?["status"].as_str().map(str::to_string);
    let read = call("GET", &format!("/manga/{manga}/read"), &[], None, true)?["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    Ok(AccountState { following, status, read })
}

pub fn set_follow(manga: &str, follow: bool) -> Result<()> {
    call(if follow { "POST" } else { "DELETE" }, &format!("/manga/{manga}/follow"), &[], None, true).map(|_| ())
}

pub const STATUSES: &[(&str, &str)] = &[
    ("reading", "Reading"),
    ("on_hold", "On hold"),
    ("plan_to_read", "Plan to read"),
    ("dropped", "Dropped"),
    ("re_reading", "Re-reading"),
    ("completed", "Completed"),
];

pub fn set_status(manga: &str, status: Option<&str>) -> Result<()> {
    call("POST", &format!("/manga/{manga}/status"), &[], Some(json!({ "status": status })), true).map(|_| ())
}

pub fn mark_read(manga: &str, chapter: &str, read: bool) -> Result<()> {
    let key = if read { "chapterIdsRead" } else { "chapterIdsUnread" };
    call("POST", &format!("/manga/{manga}/read"), &[], Some(json!({ key: [chapter] })), true).map(|_| ())
}

// ---------- Screen ----------

#[derive(Clone, Serialize, Deserialize)]
pub struct MdSettings {
    pub lang: String,
    pub data_saver: bool,
    pub suggestive: bool,
    pub erotica: bool,
    pub client_id: String,
    pub username: String,
}

impl Default for MdSettings {
    fn default() -> Self {
        MdSettings { lang: "en".into(), data_saver: false, suggestive: true, erotica: false, client_id: String::new(), username: String::new() }
    }
}

impl MdSettings {
    pub fn prefs(&self) -> Prefs {
        let mut ratings = vec!["safe"];
        if self.suggestive {
            ratings.push("suggestive");
        }
        if self.erotica {
            ratings.push("erotica");
        }
        DATA_SAVER.store(self.data_saver, Relaxed);
        Prefs { lang: self.lang.clone(), ratings }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum View {
    Browse,
    Follows,
    Updates,
}

struct Page {
    manga: Manga,
    chapters: Option<Result<Vec<Chapter>, String>>,
    chapters_task: Option<Task<Vec<Chapter>>>,
    account: Option<AccountState>,
    account_task: Option<Task<AccountState>>,
    reverse: bool,
}

pub enum Action {
    None,
    Open { path: PathBuf, title: String, manga: Manga },
    Downloaded(PathBuf),
    Status(String),
}

pub struct MdUi {
    view: View,
    query: String,
    results: Vec<Manga>,
    total: usize,
    search_task: Option<Task<(Vec<Manga>, usize)>>,
    detail_task: Option<Task<(Vec<Manga>, usize)>>,
    follows: Option<Vec<Manga>>,
    follows_task: Option<Task<Vec<Manga>>>,
    updates: Option<Vec<(Chapter, String)>>,
    updates_task: Option<Task<Vec<(Chapter, String)>>>,
    page: Option<Page>,
    downloads: Vec<(String, Task<PathBuf>)>,
    jobs: Vec<Task<()>>,
    error: Option<String>,
    started: bool,
}

impl Default for MdUi {
    fn default() -> Self {
        MdUi {
            view: View::Browse,
            query: String::new(),
            results: Vec::new(),
            total: 0,
            search_task: None,
            detail_task: None,
            follows: None,
            follows_task: None,
            updates: None,
            updates_task: None,
            page: None,
            downloads: Vec::new(),
            jobs: Vec::new(),
            error: None,
            started: false,
        }
    }
}

fn manga_card(ui: &mut egui::Ui, covers: &mut net::Covers, m: &Manga) -> bool {
    let (rect, resp) = ui.allocate_exact_size(crate::CARD, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let cover = egui::Rect::from_min_size(rect.min, crate::COVER);
        let tex = m.cover.as_deref().and_then(|u| covers.get(ui.ctx(), u));
        crate::paint_cover(ui, cover, tex.as_ref(), &m.title, resp.hovered());
        let text = egui::Rect::from_min_max(egui::pos2(rect.min.x, cover.max.y + 6.0), rect.max);
        let mut job = egui::text::LayoutJob::simple_singleline(m.title.clone(), egui::FontId::proportional(14.0), ui.visuals().strong_text_color());
        job.wrap = egui::text::TextWrapping { max_rows: 2, overflow_character: Some('…'), max_width: crate::CARD.x, ..Default::default() };
        crate::card_text(ui, text, job);
    }
    resp.on_hover_text(&m.title).clicked()
}

impl MdUi {
    pub fn ui(&mut self, ui: &mut egui::Ui, s: &mut MdSettings, covers: &mut net::Covers, downloads: &Path) -> Action {
        let ctx = ui.ctx().clone();
        let mut action = Action::None;
        let prefs = s.prefs();
        if !self.started {
            self.started = true;
            self.run_search(&ctx, &prefs, 0);
        }
        if let Some(r) = net::take(&mut self.search_task) {
            match r {
                Ok((list, total)) => {
                    self.results.extend(list);
                    self.total = total;
                }
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = net::take(&mut self.follows_task) {
            match r {
                Ok(v) => self.follows = Some(v),
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = net::take(&mut self.updates_task) {
            match r {
                Ok(v) => self.updates = Some(v),
                Err(e) => self.error = Some(e),
            }
        }
        self.downloads.retain(|(name, t)| match t.poll() {
            None => true,
            Some(Ok(p)) => {
                action = Action::Downloaded(p);
                false
            }
            Some(Err(e)) => {
                action = Action::Status(format!("Download of {name} failed: {e}"));
                false
            }
        });
        self.jobs.retain(|t| match t.poll() {
            None => true,
            Some(Err(e)) => {
                action = Action::Status(e);
                false
            }
            Some(Ok(())) => false,
        });

        // Header
        ui.horizontal(|ui| {
            ui.heading("MangaDex");
            ui.add_space(12.0);
            let logged = logged_in();
            for (v, name) in [(View::Browse, "Browse"), (View::Follows, "Followed"), (View::Updates, "Updates")] {
                let enabled = v == View::Browse || logged;
                let r = ui.add_enabled(enabled, egui::Button::selectable(self.view == v && self.page.is_none(), name));
                let r = if enabled { r } else { r.on_disabled_hover_text("Log in to MangaDex in Settings") };
                if r.clicked() {
                    self.view = v;
                    self.page = None;
                    if v == View::Follows && self.follows.is_none() && self.follows_task.is_none() {
                        let lang = s.lang.clone();
                        self.follows_task = Some(Task::spawn(&ctx, move || follows(&lang)));
                    }
                    if v == View::Updates && self.updates.is_none() && self.updates_task.is_none() {
                        let lang = s.lang.clone();
                        self.updates_task = Some(Task::spawn(&ctx, move || updates(&lang)));
                    }
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.hyperlink_to(RichText::new("Data from MangaDex").small(), "https://mangadex.org");
                if !self.downloads.is_empty() {
                    ui.spinner();
                    ui.label(format!("Downloading {}…", self.downloads.len()));
                }
            });
        });
        if let Some(e) = &self.error {
            let mut close = false;
            ui.horizontal(|ui| {
                ui.colored_label(ui.visuals().error_fg_color, e);
                close = ui.small_button("✖").clicked();
            });
            if close {
                self.error = None;
            }
        }
        ui.add_space(4.0);

        if self.page.is_some() {
            return self.manga_page(ui, s, covers, downloads, action);
        }
        let mut open = None;
        match self.view {
            View::Browse => {
                ui.horizontal(|ui| {
                    let r = ui.add(egui::TextEdit::singleline(&mut self.query).hint_text("Search manga…").desired_width(320.0));
                    let go = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if crate::theme::primary(ui, "Search").clicked() || go {
                        self.results.clear();
                        self.run_search(&ctx, &prefs, 0);
                    }
                    if self.search_task.is_some() {
                        ui.spinner();
                    }
                    ui.label(RichText::new(if self.query.trim().is_empty() { "Most followed" } else { "" }).weak());
                });
                ui.add_space(6.0);
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(16.0, 16.0);
                        for m in &self.results {
                            if manga_card(ui, covers, m) {
                                open = Some(m.clone());
                            }
                        }
                    });
                    if self.results.len() < self.total && self.search_task.is_none() && ui.button("Load more").clicked() {
                        self.run_search(&ctx, &prefs, self.results.len());
                    }
                });
            }
            View::Follows => match self.follows.clone() {
                None => {
                    ui.spinner();
                }
                Some(list) => {
                    if ui.button("⟳ Refresh").clicked() {
                        let lang = s.lang.clone();
                        self.follows = None;
                        self.follows_task = Some(Task::spawn(&ctx, move || follows(&lang)));
                    }
                    egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(16.0, 16.0);
                            for m in &list {
                                if manga_card(ui, covers, m) {
                                    open = Some(m.clone());
                                }
                            }
                        });
                    });
                }
            },
            View::Updates => match &self.updates {
                None => {
                    ui.spinner();
                }
                Some(list) => {
                    let mut reload = false;
                    egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                        reload = ui.button("⟳ Refresh").clicked();
                        for (c, title) in list {
                            crate::card_frame(ui).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(RichText::new(title).strong());
                                        ui.label(format!("{}   ·   {}   ·   {}", c.label(), c.group, c.date));
                                    });
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if c.pages > 0 && crate::theme::primary(ui, "Read").clicked() {
                                            action = Action::Open {
                                                path: chapter_path(&c.manga, &c.id),
                                                title: c.label(),
                                                manga: Manga { id: c.manga.clone(), title: title.clone(), ..Default::default() },
                                            };
                                        }
                                        if ui.button("Open manga").clicked() {
                                            open = Some(Manga { id: c.manga.clone(), title: title.clone(), ..Default::default() });
                                        }
                                    });
                                });
                            });
                        }
                    });
                    if reload {
                        let lang = s.lang.clone();
                        self.updates = None;
                        self.updates_task = Some(Task::spawn(&ctx, move || updates(&lang)));
                    }
                }
            },
        }
        if let Some(m) = open {
            self.open_manga(&ctx, m, &s.lang);
        }
        action
    }

    fn run_search(&mut self, ctx: &egui::Context, p: &Prefs, offset: usize) {
        let (q, p) = (self.query.clone(), Prefs { lang: p.lang.clone(), ratings: p.ratings.clone() });
        self.search_task = Some(Task::spawn(ctx, move || search(&q, &p, offset)));
    }

    fn open_manga(&mut self, ctx: &egui::Context, m: Manga, lang: &str) {
        let (id, l) = (m.id.clone(), lang.to_string());
        let full = m.description.is_empty();
        let chapters_task = Some(Task::spawn(ctx, move || feed(&id, &l)));
        let account_task = logged_in().then(|| {
            let id = m.id.clone();
            Task::spawn(ctx, move || account_state(&id))
        });
        self.page = Some(Page { manga: m, chapters: None, chapters_task, account: None, account_task, reverse: true });
        // Manga opened from the updates list lack details; fetch them.
        if full {
            let (id, l) = (self.page.as_ref().unwrap().manga.id.clone(), lang.to_string());
            let t = Task::spawn(ctx, move || {
                let v = get(&format!("/manga/{id}"), &[("includes[]", "cover_art".into()), ("includes[]", "author".into())])?;
                Ok((vec![parse_manga(&v["data"], &l)], usize::MAX))
            });
            self.detail_task = Some(t);
        }
    }

    fn manga_page(&mut self, ui: &mut egui::Ui, s: &mut MdSettings, covers: &mut net::Covers, downloads: &Path, mut action: Action) -> Action {
        let ctx = ui.ctx().clone();
        if let Some(Ok((mut v, _))) = net::take(&mut self.detail_task)
            && let (Some(m), Some(p)) = (v.pop(), self.page.as_mut())
        {
            p.manga = m;
        }
        let p = self.page.as_mut().unwrap();
        if let Some(r) = net::take(&mut p.chapters_task) {
            p.chapters = Some(r);
        }
        if let Some(r) = net::take(&mut p.account_task) {
            match r {
                Ok(a) => p.account = Some(a),
                Err(e) => self.error = Some(e),
            }
        }
        let mut back = false;
        let id = p.manga.id.clone();
        ui.horizontal(|ui| back = ui.button("⬅ Back").clicked());
        ui.add_space(6.0);
        ui.horizontal_top(|ui| {
            let tex = p.manga.cover.as_deref().and_then(|u| covers.get(&ctx, u));
            let (r, _) = ui.allocate_exact_size(crate::COVER * 1.2, egui::Sense::hover());
            crate::paint_cover(ui, r, tex.as_ref(), &p.manga.title, false);
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.label(RichText::new(&p.manga.title).size(26.0).strong());
                let mut meta = Vec::new();
                if !p.manga.author.is_empty() {
                    meta.push(p.manga.author.clone());
                }
                if let Some(y) = p.manga.year {
                    meta.push(y.to_string());
                }
                if !p.manga.status.is_empty() {
                    meta.push(p.manga.status.clone());
                }
                ui.label(RichText::new(meta.join("  ·  ")).weak());
                ui.horizontal_wrapped(|ui| {
                    for t in p.manga.tags.iter().take(12) {
                        crate::chip(ui, t);
                    }
                });
                ui.add_space(4.0);
                egui::ScrollArea::vertical().id_salt("desc").max_height(110.0).show(ui, |ui| {
                    ui.label(&p.manga.description);
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if let Some(a) = &mut p.account {
                        let label = if a.following { "★ Following" } else { "☆ Follow" };
                        if ui.button(label).clicked() {
                            a.following = !a.following;
                            let (id, f) = (id.clone(), a.following);
                            self.jobs.push(Task::spawn(&ctx, move || set_follow(&id, f)));
                        }
                        let current = a.status.clone();
                        let text = STATUSES.iter().find(|s| Some(s.0) == current.as_deref()).map_or("No status", |s| s.1);
                        egui::ComboBox::from_id_salt("md_status").selected_text(text).show_ui(ui, |ui| {
                            for (key, name) in std::iter::once(&("", "No status")).chain(STATUSES) {
                                if ui.selectable_label(current.as_deref().unwrap_or("") == *key, *name).clicked() {
                                    a.status = (!key.is_empty()).then(|| key.to_string());
                                    let (id, st) = (id.clone(), a.status.clone());
                                    self.jobs.push(Task::spawn(&ctx, move || set_status(&id, st.as_deref())));
                                }
                            }
                        });
                    } else if logged_in() {
                        ui.spinner();
                    }
                    ui.hyperlink_to("View on MangaDex", format!("https://mangadex.org/title/{id}"));
                });
            });
        });
        ui.add_space(8.0);
        ui.separator();
        match &p.chapters {
            None => {
                ui.spinner();
            }
            Some(Err(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            Some(Ok(list)) if list.is_empty() => {
                ui.label(format!("No chapters in language \"{}\". Change the language in Settings.", s.lang));
            }
            Some(Ok(list)) => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{} chapters", list.len())).strong());
                    ui.checkbox(&mut p.reverse, "Newest first");
                });
                let order: Vec<&Chapter> = if p.reverse { list.iter().rev().collect() } else { list.iter().collect() };
                let row_h = 44.0;
                egui::ScrollArea::vertical().auto_shrink(false).show_rows(ui, row_h, order.len(), |ui, range| {
                    for c in &order[range] {
                        let read = p.account.as_ref().is_some_and(|a| a.read.contains(&c.id));
                        ui.horizontal(|ui| {
                            ui.set_height(row_h - 8.0);
                            let label = RichText::new(c.label());
                            ui.label(if read { label.weak() } else { label.strong() });
                            ui.label(RichText::new(format!("{}  ·  {}", c.group, c.date)).weak().small());
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if let Some(url) = &c.external {
                                    ui.hyperlink_to("Read on publisher site ↗", url);
                                    return;
                                }
                                if crate::theme::primary(ui, "Read").clicked() {
                                    action = Action::Open {
                                        path: chapter_path(&id, &c.id),
                                        title: c.label(),
                                        manga: p.manga.clone(),
                                    };
                                }
                                let busy = self.downloads.iter().any(|(n, _)| *n == c.id);
                                if ui.add_enabled(!busy, egui::Button::new("⬇")).on_hover_text("Download as CBZ").clicked() {
                                    let (c2, t, d) = ((*c).clone(), p.manga.title.clone(), downloads.join("MangaDex"));
                                    self.downloads.push((c.id.clone(), Task::spawn(&ctx, move || download(&c2, &t, &d))));
                                }
                                if let Some(a) = &mut p.account {
                                    let txt = if read { "Mark unread" } else { "Mark read" };
                                    if ui.small_button(txt).clicked() {
                                        if read {
                                            a.read.remove(&c.id);
                                        } else {
                                            a.read.insert(c.id.clone());
                                        }
                                        let (m, ch) = (id.clone(), c.id.clone());
                                        self.jobs.push(Task::spawn(&ctx, move || mark_read(&m, &ch, !read)));
                                    }
                                }
                            });
                        });
                    }
                });
            }
        }
        if back {
            self.page = None;
        }
        let _ = s;
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefetch_order() {
        let mut s = PrefetchState { urls: vec![], pages: vec![], queue: (0..6).collect(), wanted: 0, closed: false };
        s.requeue(3);
        let order: Vec<usize> = std::iter::from_fn(|| s.queue.pop()).collect();
        assert_eq!(order, [3, 4, 5, 2, 1, 0]);
    }

    /// Talks to the real MangaDex API: `cargo test -- --ignored live`.
    #[test]
    #[ignore]
    fn live() {
        let prefs = Prefs { lang: "en".into(), ratings: vec!["safe"] };
        let (list, total) = search("one punch", &prefs, 0).unwrap();
        assert!(total > 0 && !list.is_empty());
        let m = &list[0];
        println!("{} ({}) cover={:?}", m.title, m.id, m.cover);
        let chapters = feed(&m.id, "en").unwrap();
        println!("{} chapters", chapters.len());
        let c = chapters.iter().find(|c| c.external.is_none() && c.pages > 0).expect("a readable chapter");
        let pages = chapter_pages(&c.id).unwrap();
        println!("chapter {} has {} pages, first {}", c.label(), pages.len(), pages[0]);
        let img = fetch_page(&pages[0]).unwrap();
        assert!(image::load_from_memory(&img).is_ok());
    }
}

/// Downloads a whole chapter on a few parallel connections, nearest pages first,
/// so turning pages rarely waits on the network.
pub struct Prefetch {
    state: std::sync::Arc<(std::sync::Mutex<PrefetchState>, std::sync::Condvar)>,
    len: usize,
}

struct PrefetchState {
    urls: Vec<String>,
    pages: Vec<Option<Result<Vec<u8>, String>>>,
    /// Pages not yet started, re-sorted whenever the reader moves.
    queue: Vec<usize>,
    wanted: usize,
    closed: bool,
}

impl PrefetchState {
    fn requeue(&mut self, from: usize) {
        self.wanted = from;
        // Upcoming pages first, then the ones behind.
        // Sorted ascending and popped from the end: next upcoming page last, so it downloads first.
        self.queue.sort_by_key(|&i| if i >= from { (1, usize::MAX - (i - from)) } else { (0, i) });
    }
}

const PARALLEL: usize = 4;

impl Prefetch {
    pub fn start(chapter: String, urls: Vec<String>) -> Prefetch {
        let len = urls.len();
        let mut st = PrefetchState { urls, pages: vec![None; len], queue: (0..len).collect(), wanted: 0, closed: false };
        st.requeue(0);
        let state = std::sync::Arc::new((std::sync::Mutex::new(st), std::sync::Condvar::new()));
        for _ in 0..PARALLEL.min(len) {
            let (state, chapter) = (state.clone(), chapter.clone());
            std::thread::spawn(move || loop {
                let (i, url) = {
                    let mut s = state.0.lock().unwrap();
                    if s.closed {
                        return;
                    }
                    let Some(i) = s.queue.pop() else { return };
                    (i, s.urls[i].clone())
                };
                let mut res = fetch_page(&url);
                if res.is_err() {
                    // Image server links expire after ~15 minutes; get fresh ones and retry once.
                    if let Ok(fresh) = chapter_pages(&chapter)
                        && let Some(u) = fresh.get(i)
                    {
                        res = fetch_page(u);
                        state.0.lock().unwrap().urls = fresh;
                    }
                }
                let mut s = state.0.lock().unwrap();
                s.pages[i] = Some(res.map_err(|e| e.to_string()));
                state.1.notify_all();
            });
        }
        Prefetch { state, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Bytes of page `i`, waiting for its download if needed.
    pub fn get(&self, i: usize) -> Result<Vec<u8>> {
        let (lock, cv) = &*self.state;
        let mut s = lock.lock().unwrap();
        if s.wanted != i && s.pages[i].is_none() {
            s.requeue(i);
        }
        loop {
            if let Some(r) = &s.pages[i] {
                return r.clone().map_err(|e| anyhow!(e));
            }
            s = cv.wait(s).unwrap();
        }
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        // Closing the chapter stops the remaining downloads.
        self.state.0.lock().unwrap().closed = true;
    }
}

#[cfg(test)]
mod speed {
    /// `cargo test speed -- --ignored --nocapture`: serial vs parallel download of one real chapter.
    #[test]
    #[ignore]
    fn speed() {
        use super::*;
        let prefs = Prefs { lang: "en".into(), ratings: vec!["safe"] };
        let m = &search("jujutsu kaisen", &prefs, 0).unwrap().0[0];
        let c = feed(&m.id, "en").unwrap().into_iter().find(|c| c.external.is_none() && c.pages > 10).unwrap();
        let urls = chapter_pages(&c.id).unwrap();
        let t = Instant::now();
        for u in urls.iter().take(8) {
            fetch_page(u).unwrap();
        }
        println!("serial: 8 pages in {:?}", t.elapsed());
        let urls = chapter_pages(&c.id).unwrap();
        let t = Instant::now();
        let p = Prefetch::start(c.id.clone(), urls);
        p.get(0).unwrap();
        println!("parallel: first page after {:?}", t.elapsed());
        for i in 0..8 {
            p.get(i).unwrap();
        }
        println!("parallel: 8 pages in {:?}", t.elapsed());
        let bytes = p.get(0).unwrap();
        let t = Instant::now();
        let img = image::load_from_memory(&bytes).unwrap().to_rgba8();
        println!("decode {}x{}: {:?}", img.width(), img.height(), t.elapsed());
        let t = Instant::now();
        let look = crate::source::Look { interp: crate::source::Interp::Lanczos3, ..Default::default() };
        crate::source::process(&img, Some([900, 1300]), 4096, &look);
        println!("resize (lanczos3): {:?}", t.elapsed());
    }
}

/// Index of the `)` that closes an already-open `(`, allowing balanced parentheses inside (URLs have them).
fn closing_paren(s: &str) -> Option<usize> {
    let mut depth = 0;
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => return Some(i),
            ')' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// MangaDex descriptions are Markdown; show `[text](url)` links as their text and drop bold/italic/rule markers.
fn strip_markdown(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        match after.find("](").and_then(|mid| closing_paren(&after[mid + 2..]).map(|close| (mid, mid + 2 + close))) {
            Some((mid, close)) if !after[..mid].contains('[') => {
                out += &rest[..open];
                out += &after[..mid];
                rest = &after[close + 1..];
            }
            _ => {
                out += &rest[..=open];
                rest = after;
            }
        }
    }
    out += rest;
    out.lines()
        .filter(|l| l.trim() != "---" && l.trim() != "___")
        .map(|l| l.replace("**", "").replace("__", ""))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

#[cfg(test)]
mod markdown_tests {
    #[test]
    fn strips_links_and_emphasis() {
        let s = "Extra chapters: [Ubunchu! translation](https://x.io/a_(b)) and **bold**\n\n---\n[not a link";
        assert_eq!(super::strip_markdown(s), "Extra chapters: Ubunchu! translation and bold\n\n[not a link");
    }
}
