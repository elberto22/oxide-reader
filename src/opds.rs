//! OPDS 1.x catalogs (Komga, Kavita, Calibre, Ubooquity…): browse, search and download.
//! shortcut: OPDS 2.0 (JSON) feeds and page streaming (OPDS-PSE) are not supported; books are downloaded first.

use crate::net::{self, Task};
use anyhow::{Result, anyhow};
use eframe::egui::{self, RichText, vec2};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Catalog {
    pub name: String,
    pub url: String,
    pub username: String,
}

impl Catalog {
    pub fn auth(&self) -> Option<String> {
        (!self.username.is_empty()).then(|| net::basic_auth(&self.username, &net::secret_get(&self.secret_key()).unwrap_or_default()))
    }
    pub fn secret_key(&self) -> String {
        format!("opds:{}", self.url)
    }
}

#[derive(Clone)]
pub struct Entry {
    pub title: String,
    pub summary: String,
    pub author: String,
    pub nav: Option<String>,
    pub download: Option<(String, String)>,
    pub cover: Option<String>,
}

pub struct Feed {
    pub title: String,
    pub entries: Vec<Entry>,
    pub next: Option<String>,
    pub search: Option<String>,
}

/// Resolves a link found in a feed against the feed's own URL.
fn absolute(base: &str, href: &str) -> String {
    if href.contains("://") {
        return href.to_string();
    }
    let origin_end = base.find("://").map(|i| i + 3).and_then(|s| base[s..].find('/').map(|e| s + e)).unwrap_or(base.len());
    if href.starts_with('/') {
        format!("{}{href}", &base[..origin_end])
    } else {
        let dir = &base[..base.rfind('/').filter(|&i| i >= origin_end).map_or(base.len(), |i| i + 1)];
        let sep = if dir.ends_with('/') { "" } else { "/" };
        format!("{dir}{sep}{href}")
    }
}

fn ext_for(mime: &str, href: &str) -> &'static str {
    let m = mime.to_lowercase();
    if m.contains("epub") {
        "epub"
    } else if m.contains("pdf") {
        "pdf"
    } else if m.contains("rar") || m.contains("cbr") {
        "cbr"
    } else if m.contains("7z") || m.contains("cb7") {
        "cb7"
    } else if m.contains("zip") || m.contains("cbz") {
        "cbz"
    } else {
        let e = href.split(['?', '#']).next().unwrap_or("").rsplit('.').next().unwrap_or("").to_lowercase();
        ["cbz", "cbr", "cb7", "zip", "rar", "7z", "pdf", "epub"].into_iter().find(|x| *x == e).unwrap_or("cbz")
    }
}

pub fn parse(xml: &str, url: &str) -> Result<Feed> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| anyhow!("Not an OPDS feed: {e}"))?;
    let root = doc.root_element();
    let text = |n: roxmltree::Node, tag: &str| {
        n.children().find(|c| c.has_tag_name(tag)).and_then(|c| c.text()).unwrap_or_default().trim().to_string()
    };
    let feed_links = links(root);
    let find = |ls: &[(&str, &str, &str)], rel: &str| ls.iter().find(|l| l.0 == rel).map(|l| absolute(url, l.2));
    let entries = root
        .children()
        .filter(|c| c.has_tag_name("entry"))
        .map(|e| {
            let ls = links(e);
            let download = ls
                .iter()
                .find(|l| l.0.starts_with("http://opds-spec.org/acquisition"))
                .map(|l| (absolute(url, l.2), ext_for(l.1, l.2).to_string()));
            let nav = ls.iter().find(|l| l.1.contains("atom+xml")).map(|l| absolute(url, l.2)).filter(|_| download.is_none());
            let cover = find(&ls, "http://opds-spec.org/image/thumbnail").or_else(|| find(&ls, "http://opds-spec.org/image"));
            let author = e.children().find(|c| c.has_tag_name("author")).map(|a| text(a, "name")).unwrap_or_default();
            let summary = if text(e, "summary").is_empty() { text(e, "content") } else { text(e, "summary") };
            Entry { title: text(e, "title"), summary, author, nav, download, cover }
        })
        .collect();
    let search = feed_links.iter().find(|l| l.0 == "search").map(|l| (l.1.to_string(), absolute(url, l.2)));
    Ok(Feed {
        title: text(root, "title"),
        entries,
        next: find(&feed_links, "next"),
        // Atom search links carry the template; OpenSearch description links are resolved on first search.
        search: search.map(|(_, href)| href),
    })
}

fn fetch(url: &str, auth: Option<&str>) -> Result<Feed> {
    let body = net::get_bytes(url, auth)?;
    parse(&String::from_utf8_lossy(&body), url)
}

/// Turns a feed's search link into a URL for `query` (handles OpenSearch description documents).
fn search_url(link: &str, query: &str, auth: Option<&str>) -> Result<String> {
    let template = if link.contains("{searchTerms}") {
        link.to_string()
    } else {
        let body = net::get_bytes(link, auth)?;
        let xml = String::from_utf8_lossy(&body);
        let doc = roxmltree::Document::parse(&xml)?;
        let urls: Vec<_> = doc.descendants().filter(|n| n.has_tag_name("Url")).collect();
        let pick = urls.iter().find(|u| u.attribute("type").unwrap_or("").contains("atom")).or(urls.first());
        absolute(link, pick.and_then(|u| u.attribute("template")).ok_or(anyhow!("this catalog has no search"))?)
    };
    Ok(template.replace("{searchTerms}", &net::url_encode(query)).replace("{startPage?}", "1").replace("{count?}", "50"))
}

pub enum Action {
    None,
    Downloaded(PathBuf),
    Status(String),
}

#[derive(Default)]
pub struct OpdsUi {
    catalog: Option<usize>,
    stack: Vec<Feed>,
    task: Option<Task<Feed>>,
    more: Option<Task<Feed>>,
    downloads: Vec<(String, Task<PathBuf>)>,
    query: String,
    error: Option<String>,
    edit: Option<(Option<usize>, Catalog, String)>,
}

impl OpdsUi {
    fn load(&mut self, ctx: &egui::Context, url: String, auth: Option<String>, search: Option<(String, String)>) {
        self.error = None;
        self.task = Some(Task::spawn(ctx, move || {
            let url = match search {
                Some((link, q)) => search_url(&link, &q, auth.as_deref())?,
                None => url,
            };
            fetch(&url, auth.as_deref())
        }));
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, catalogs: &mut Vec<Catalog>, covers: &mut net::Covers, downloads: &Path) -> Action {
        let ctx = ui.ctx().clone();
        let mut action = Action::None;
        if let Some(r) = net::take(&mut self.task) {
            match r {
                Ok(f) => self.stack.push(f),
                Err(e) => self.error = Some(e),
            }
        }
        if let Some(r) = net::take(&mut self.more) {
            match (r, self.stack.last_mut()) {
                (Ok(f), Some(cur)) => {
                    cur.entries.extend(f.entries);
                    cur.next = f.next;
                }
                (Err(e), _) => self.error = Some(e),
                _ => {}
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

        ui.horizontal(|ui| {
            ui.heading("Catalogs");
            ui.label(RichText::new("OPDS servers such as Komga, Kavita or Calibre").weak());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if crate::theme::primary(ui, "＋ Add catalog").clicked() {
                    self.edit = Some((None, Catalog::default(), String::new()));
                }
                if !self.downloads.is_empty() {
                    ui.spinner();
                    ui.label(format!("Downloading {}…", self.downloads.len()));
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            for (i, c) in catalogs.iter().enumerate() {
                let r = ui.add(egui::Button::selectable(self.catalog == Some(i), &c.name));
                if r.clicked() {
                    self.catalog = Some(i);
                    self.stack.clear();
                    self.load(&ctx, c.url.clone(), c.auth(), None);
                }
                r.context_menu(|ui| {
                    if ui.button("Edit").clicked() {
                        let pass = net::secret_get(&c.secret_key()).unwrap_or_default();
                        self.edit = Some((Some(i), c.clone(), pass));
                    }
                });
            }
        });
        self.edit_dialog(&ctx, catalogs);
        if catalogs.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| ui.label(RichText::new("Add an OPDS catalog to browse and download from your comic server.").weak()));
            return action;
        }
        if let Some(e) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
        let Some(cat) = self.catalog.and_then(|i| catalogs.get(i)).cloned() else {
            ui.label(RichText::new("Pick a catalog above.").weak());
            return action;
        };
        let auth = cat.auth();
        ui.separator();
        let mut go = None;
        ui.horizontal(|ui| {
            if ui.add_enabled(self.stack.len() > 1, egui::Button::new("⬅ Back")).clicked() {
                self.stack.pop();
            }
            if let Some(f) = self.stack.last() {
                ui.label(RichText::new(&f.title).strong().size(18.0));
                if let Some(link) = &f.search {
                    let r = ui.add(egui::TextEdit::singleline(&mut self.query).hint_text("Search catalog…").desired_width(220.0));
                    if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !self.query.trim().is_empty() {
                        go = Some((link.clone(), self.query.trim().to_string()));
                    }
                }
            }
            if self.task.is_some() {
                ui.spinner();
            }
        });
        if let Some(s) = go {
            self.load(&ctx, String::new(), auth.clone(), Some(s));
        }
        let Some(feed) = self.stack.last() else { return action };
        let mut nav_to = None;
        let mut load_more = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let (navs, books): (Vec<&Entry>, Vec<&Entry>) = feed.entries.iter().partition(|e| e.download.is_none());
            for e in navs {
                if let Some(url) = &e.nav {
                    let r = crate::card_frame(ui)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(RichText::new(format!("📁  {}", e.title)).strong());
                            if !e.summary.is_empty() {
                                ui.label(RichText::new(&e.summary).weak().small());
                            }
                        })
                        .response
                        .interact(egui::Sense::click());
                    if r.clicked() {
                        nav_to = Some(url.clone());
                    }
                }
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(16.0, 16.0);
                for e in books {
                    let Some((url, ext)) = &e.download else { continue };
                    ui.allocate_ui(vec2(crate::CARD.x, crate::CARD.y + 30.0), |ui| {
                        ui.vertical(|ui| {
                            let (r, resp) = ui.allocate_exact_size(crate::COVER, egui::Sense::hover());
                            let tex = e.cover.as_deref().and_then(|u| covers.get_auth(&ctx, u, auth.as_deref()));
                            crate::paint_cover(ui, r, tex.as_ref(), &e.title, resp.hovered());
                            ui.add(egui::Label::new(RichText::new(&e.title).strong()).truncate()).on_hover_text(&e.summary);
                            if !e.author.is_empty() {
                                ui.add(egui::Label::new(RichText::new(&e.author).weak().small()).truncate());
                            }
                            let busy = self.downloads.iter().any(|(n, _)| *n == e.title);
                            if ui.add_enabled(!busy, egui::Button::new(format!("⬇ Download .{ext}"))).clicked() {
                                let dest = downloads.join("OPDS").join(net::safe_name(&cat.name)).join(format!("{}.{ext}", net::safe_name(&e.title)));
                                let (url, auth) = (url.clone(), auth.clone());
                                self.downloads.push((
                                    e.title.clone(),
                                    Task::spawn(&ctx, move || {
                                        std::fs::create_dir_all(dest.parent().unwrap())?;
                                        net::download(&url, auth.as_deref(), &dest)?;
                                        Ok(dest)
                                    }),
                                ));
                            }
                        });
                    });
                }
            });
            if let Some(next) = &feed.next
                && self.more.is_none()
                && ui.button("Load more").clicked()
            {
                load_more = Some(next.clone());
            }
        });
        if let Some(url) = nav_to {
            self.load(&ctx, url, auth.clone(), None);
        }
        if let Some(url) = load_more {
            let a = auth.clone();
            self.more = Some(Task::spawn(&ctx, move || fetch(&url, a.as_deref())));
        }
        action
    }

    fn edit_dialog(&mut self, ctx: &egui::Context, catalogs: &mut Vec<Catalog>) {
        let Some((idx, cat, pass)) = &mut self.edit else { return };
        let mut close = false;
        egui::Window::new(if idx.is_some() { "Edit catalog" } else { "Add catalog" })
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                egui::Grid::new("cat").num_columns(2).spacing(vec2(10.0, 8.0)).show(ui, |ui| {
                    ui.label("Name");
                    ui.add(egui::TextEdit::singleline(&mut cat.name).hint_text("My Komga"));
                    ui.end_row();
                    ui.label("Feed URL");
                    ui.add(egui::TextEdit::singleline(&mut cat.url).hint_text("http://server:25600/opds/v1.2/catalog").desired_width(320.0));
                    ui.end_row();
                    ui.label("Username");
                    ui.text_edit_singleline(&mut cat.username);
                    ui.end_row();
                    ui.label("Password");
                    ui.add(egui::TextEdit::singleline(pass).password(true));
                    ui.end_row();
                });
                ui.label(RichText::new("The password is stored in Windows Credential Manager.").weak().small());
                ui.horizontal(|ui| {
                    let valid = !cat.name.trim().is_empty() && cat.url.starts_with("http");
                    if ui.add_enabled(valid, egui::Button::new("Save")).clicked() {
                        let _ = net::secret_set(&cat.secret_key(), pass);
                        match idx {
                            Some(i) => catalogs[*i] = cat.clone(),
                            None => catalogs.push(cat.clone()),
                        }
                        close = true;
                    }
                    if let Some(i) = *idx
                        && ui.button("Remove").clicked()
                    {
                        let _ = net::secret_set(&catalogs[i].secret_key(), "");
                        catalogs.remove(i);
                        self.catalog = None;
                        self.stack.clear();
                        close = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if close {
            self.edit = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_feed() {
        let xml = r#"<feed xmlns="http://www.w3.org/2005/Atom"><title>Root</title>
            <link rel="next" href="?page=2" type="application/atom+xml"/>
            <link rel="search" href="/opds/search?q={searchTerms}" type="application/atom+xml"/>
            <entry><title>Series</title><link rel="subsection" href="series/1" type="application/atom+xml;profile=opds-catalog;kind=acquisition"/></entry>
            <entry><title>Book 1</title><author><name>Ann</name></author>
              <link rel="http://opds-spec.org/acquisition" href="/books/1/file" type="application/vnd.comicbook+zip"/>
              <link rel="http://opds-spec.org/image/thumbnail" href="/books/1/thumb"/></entry></feed>"#;
        let f = parse(xml, "http://host:8080/opds/catalog").unwrap();
        assert_eq!(f.title, "Root");
        assert_eq!(f.next.as_deref(), Some("http://host:8080/opds/?page=2"));
        assert_eq!(f.search.as_deref(), Some("http://host:8080/opds/search?q={searchTerms}"));
        assert_eq!(f.entries[0].nav.as_deref(), Some("http://host:8080/opds/series/1"));
        assert_eq!(f.entries[1].download, Some(("http://host:8080/books/1/file".into(), "cbz".into())));
        assert_eq!(f.entries[1].author, "Ann");
    }
}

/// (rel, type, href) of every <link> directly under `n`.
fn links<'a>(n: roxmltree::Node<'a, '_>) -> Vec<(&'a str, &'a str, &'a str)> {
    n.children()
        .filter(|c| c.has_tag_name("link"))
        .map(|l| (l.attribute("rel").unwrap_or(""), l.attribute("type").unwrap_or(""), l.attribute("href").unwrap_or("")))
        .collect()
}
