//! Library state on disk: folders, reading progress, favorites, bookmarks, labels,
//! per-series reading presets and links to tracking sites.

use rusqlite::{Connection, params};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Default)]
pub struct Info {
    pub page: usize,
    pub pages: usize,
    pub favorite: bool,
    pub last_read: Option<i64>,
}

pub struct Db(Connection);

fn key(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

impl Db {
    pub fn open(file: &Path) -> rusqlite::Result<Db> {
        let c = Connection::open(file)?;
        c.execute_batch(
            "create table if not exists folders(path text primary key);
             create table if not exists comics(path text primary key, page integer not null default 0,
                 pages integer not null default 0, favorite integer not null default 0, last_read integer);
             create table if not exists bookmarks(path text not null, page integer not null, primary key(path, page));
             create table if not exists labels(path text not null, label text not null, primary key(path, label));
             create table if not exists presets(series text primary key, settings text not null);
             create table if not exists tracks(series text not null, service text not null, remote_id integer not null,
                 title text not null, primary key(series, service));",
        )?;
        Ok(Db(c))
    }

    pub fn folders(&self) -> Vec<PathBuf> {
        let mut s = self.0.prepare("select path from folders order by path").unwrap();
        s.query_map([], |r| r.get::<_, String>(0)).unwrap().flatten().map(PathBuf::from).collect()
    }

    pub fn add_folder(&self, p: &Path) {
        let _ = self.0.execute("insert or ignore into folders values (?1)", [key(p)]);
    }

    pub fn remove_folder(&self, p: &Path) {
        let _ = self.0.execute("delete from folders where path = ?1", [key(p)]);
    }

    pub fn infos(&self) -> HashMap<PathBuf, Info> {
        let mut s = self.0.prepare("select path, page, pages, favorite, last_read from comics").unwrap();
        s.query_map([], |r| {
            Ok((
                PathBuf::from(r.get::<_, String>(0)?),
                Info { page: r.get::<_, i64>(1)? as usize, pages: r.get::<_, i64>(2)? as usize, favorite: r.get(3)?, last_read: r.get(4)? },
            ))
        })
        .unwrap()
        .flatten()
        .collect()
    }

    pub fn save(&self, p: &Path, i: &Info) {
        let _ = self.0.execute(
            "insert into comics values (?1, ?2, ?3, ?4, ?5) on conflict(path) do update set
             page = ?2, pages = ?3, favorite = ?4, last_read = ?5",
            params![key(p), i.page as i64, i.pages as i64, i.favorite, i.last_read],
        );
    }

    pub fn bookmarks(&self, p: &Path) -> Vec<usize> {
        let mut s = self.0.prepare("select page from bookmarks where path = ?1 order by page").unwrap();
        s.query_map([key(p)], |r| r.get::<_, i64>(0).map(|n| n as usize)).unwrap().flatten().collect()
    }

    pub fn toggle_bookmark(&self, p: &Path, page: usize) {
        let n = self.0.execute("delete from bookmarks where path = ?1 and page = ?2", params![key(p), page as i64]);
        if n == Ok(0) {
            let _ = self.0.execute("insert into bookmarks values (?1, ?2)", params![key(p), page as i64]);
        }
    }
}

impl Db {
    /// All labels per comic.
    pub fn labels(&self) -> HashMap<PathBuf, Vec<String>> {
        let mut s = self.0.prepare("select path, label from labels order by label").unwrap();
        let mut m: HashMap<PathBuf, Vec<String>> = HashMap::new();
        for (p, l) in s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap().flatten() {
            m.entry(p.into()).or_default().push(l);
        }
        m
    }

    pub fn set_label(&self, p: &Path, label: &str, on: bool) {
        let sql = if on { "insert or ignore into labels values (?1, ?2)" } else { "delete from labels where path = ?1 and label = ?2" };
        let _ = self.0.execute(sql, params![key(p), label]);
    }

    pub fn rename_label(&self, from: &str, to: &str) {
        let _ = self.0.execute("update or ignore labels set label = ?2 where label = ?1", params![from, to]);
        let _ = self.0.execute("delete from labels where label = ?1", params![from]);
    }

    /// Reading settings saved for a series, as JSON.
    pub fn preset(&self, series: &str) -> Option<String> {
        self.0.query_row("select settings from presets where series = ?1", [series], |r| r.get(0)).ok()
    }

    pub fn set_preset(&self, series: &str, json: Option<&str>) {
        let _ = match json {
            Some(j) => self.0.execute("insert or replace into presets values (?1, ?2)", params![series, j]),
            None => self.0.execute("delete from presets where series = ?1", [series]),
        };
    }

    /// (service key, remote id, remote title) links for a series.
    pub fn tracks(&self, series: &str) -> Vec<(String, i64, String)> {
        let mut s = self.0.prepare("select service, remote_id, title from tracks where series = ?1").unwrap();
        s.query_map([series], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap().flatten().collect()
    }

    pub fn set_track(&self, series: &str, service: &str, link: Option<(i64, &str)>) {
        let _ = match link {
            Some((id, title)) => self.0.execute("insert or replace into tracks values (?1, ?2, ?3, ?4)", params![series, service, id, title]),
            None => self.0.execute("delete from tracks where series = ?1 and service = ?2", [series, service]),
        };
    }

    /// Forget everything about one comic (used for MangaDex history entries).
    pub fn forget(&self, p: &Path) {
        let _ = self.0.execute("delete from comics where path = ?1", [key(p)]);
        let _ = self.0.execute("delete from bookmarks where path = ?1", [key(p)]);
        let _ = self.0.execute("delete from labels where path = ?1", [key(p)]);
    }
}

pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let p = Path::new("C:/comics/a.cbz");
        db.save(p, &Info { page: 3, pages: 20, favorite: true, last_read: Some(5) });
        db.save(p, &Info { page: 4, pages: 20, favorite: true, last_read: Some(6) });
        let i = &db.infos()[p];
        assert_eq!((i.page, i.pages, i.favorite, i.last_read), (4, 20, true, Some(6)));
        db.toggle_bookmark(p, 7);
        db.toggle_bookmark(p, 2);
        assert_eq!(db.bookmarks(p), [2, 7]);
        db.toggle_bookmark(p, 7);
        assert_eq!(db.bookmarks(p), [2]);
        db.set_label(p, "Action", true);
        db.set_label(p, "Fav", true);
        db.rename_label("Fav", "Action");
        assert_eq!(db.labels()[p], ["Action"]);
        db.set_preset("s", Some("{}"));
        assert_eq!(db.preset("s").as_deref(), Some("{}"));
        db.set_track("s", "mal", Some((5, "X")));
        assert_eq!(db.tracks("s"), [("mal".to_string(), 5, "X".to_string())]);
        db.set_track("s", "mal", None);
        assert!(db.tracks("s").is_empty());
    }
}
