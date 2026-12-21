//! Reading progress sync with AniList and MyAnimeList.
//! Each series (a folder, or a MangaDex manga) is linked to an entry on each site; finishing a
//! chapter raises the progress there (never lowers it).

use crate::net;
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    hash::{BuildHasher, Hasher},
    io::{Read, Write},
    net::TcpListener,
    time::Duration,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Service {
    AniList,
    Mal,
}

impl Service {
    pub const ALL: [Service; 2] = [Service::AniList, Service::Mal];
    pub fn name(self) -> &'static str {
        match self {
            Service::AniList => "AniList",
            Service::Mal => "MyAnimeList",
        }
    }
    pub fn key(self) -> &'static str {
        match self {
            Service::AniList => "anilist",
            Service::Mal => "mal",
        }
    }
    pub fn from_key(k: &str) -> Option<Service> {
        Service::ALL.into_iter().find(|s| s.key() == k)
    }
    pub fn signed_in(self) -> bool {
        net::secret_get(self.key()).is_some()
    }
    pub fn sign_out(self) {
        let _ = net::secret_set(self.key(), "");
    }
    pub fn page_url(self, id: i64) -> String {
        match self {
            Service::AniList => format!("https://anilist.co/manga/{id}"),
            Service::Mal => format!("https://myanimelist.net/manga/{id}"),
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct TrackSettings {
    pub anilist_client_id: String,
    pub mal_client_id: String,
}

pub const MAL_REDIRECT: &str = "http://localhost:53682/callback";

#[derive(Clone)]
pub struct Hit {
    pub id: i64,
    pub title: String,
    pub chapters: Option<i64>,
}

// ---------- AniList ----------

/// AniList shows the token on its "pin" page; the user pastes it back into the app.
pub fn anilist_auth_url(client_id: &str) -> String {
    format!("https://anilist.co/api/v2/oauth/authorize?client_id={}&response_type=token", net::url_encode(client_id))
}

fn anilist(query: &str, vars: Value, auth: bool) -> Result<Value> {
    let mut req = net::agent().post("https://graphql.anilist.co").header("Accept", "application/json");
    if auth {
        let t = net::secret_get("anilist").ok_or(anyhow!("Sign in to AniList in Settings"))?;
        req = req.header("Authorization", &format!("Bearer {t}"));
    }
    let v: Value = req.send_json(json!({ "query": query, "variables": vars }))?.body_mut().read_json()?;
    if let Some(e) = v["errors"][0]["message"].as_str() {
        bail!("AniList: {e}");
    }
    Ok(v["data"].clone())
}

// ---------- MyAnimeList (OAuth2 with PKCE, redirect to a local port) ----------

fn random_verifier() -> String {
    let s = std::collections::hash_map::RandomState::new();
    (0..4u64)
        .map(|i| {
            let mut h = s.build_hasher();
            h.write_u64(i);
            h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
            format!("{:016x}", h.finish())
        })
        .collect()
}

/// Opens MAL's sign-in page, waits for the browser to come back to our local port, then saves tokens.
pub fn mal_sign_in(client_id: &str, open: impl FnOnce(String)) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:53682").map_err(|_| anyhow!("Port 53682 is busy; close other sign-ins and retry"))?;
    let verifier = random_verifier();
    open(format!(
        "https://myanimelist.net/v1/oauth2/authorize?response_type=code&client_id={}&code_challenge={verifier}&code_challenge_method=plain&redirect_uri={}",
        net::url_encode(client_id),
        net::url_encode(MAL_REDIRECT)
    ));
    listener.set_nonblocking(false)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    let code = loop {
        if std::time::Instant::now() > deadline {
            bail!("Sign-in timed out");
        }
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).unwrap_or(0);
        let req = String::from_utf8_lossy(&buf[..n]);
        let target = req.split_whitespace().nth(1).unwrap_or("");
        let param = |k: &str| target.split(['?', '&']).find_map(|p| p.strip_prefix(&format!("{k}="))).map(str::to_string);
        let (code, err) = (param("code"), param("error"));
        let msg = if code.is_some() { "Signed in to MyAnimeList. You can close this tab." } else { "Sign-in failed. You can close this tab." };
        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<h2 style='font-family:sans-serif'>{msg}</h2>");
        if let Some(c) = code {
            break c;
        }
        if let Some(e) = err {
            bail!("MyAnimeList refused sign-in: {e}");
        }
    };
    let v: Value = net::agent()
        .post("https://myanimelist.net/v1/oauth2/token")
        .send_form([
            ("client_id", client_id),
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("code_verifier", verifier.as_str()),
            ("redirect_uri", MAL_REDIRECT),
        ])?
        .body_mut()
        .read_json()?;
    save_mal(&v)
}

fn save_mal(v: &Value) -> Result<()> {
    let (a, r) = (v["access_token"].as_str(), v["refresh_token"].as_str());
    let (Some(a), Some(r)) = (a, r) else { bail!("MyAnimeList did not return a token") };
    net::secret_set("mal", &format!("{a}\n{r}"))
}

fn mal(method: &str, path: &str, client_id: &str, form: Option<Vec<(&str, String)>>) -> Result<Value> {
    for attempt in 0..2 {
        let saved = net::secret_get("mal").ok_or(anyhow!("Sign in to MyAnimeList in Settings"))?;
        let (access, refresh) = saved.split_once('\n').unwrap_or((&saved, ""));
        let url = format!("https://api.myanimelist.net/v2{path}");
        let auth = format!("Bearer {access}");
        let res = match &form {
            None => net::agent().get(&url).header("Authorization", &auth).call(),
            Some(f) => {
                let r = if method == "PATCH" { net::agent().patch(&url) } else { net::agent().post(&url) };
                r.header("Authorization", &auth).send_form(f.iter().map(|(k, v)| (*k, v.as_str())))
            }
        };
        match res {
            Ok(mut r) => return Ok(r.body_mut().read_json()?),
            Err(ureq::Error::StatusCode(401)) if attempt == 0 => {
                let v: Value = net::agent()
                    .post("https://myanimelist.net/v1/oauth2/token")
                    .send_form([("client_id", client_id), ("grant_type", "refresh_token"), ("refresh_token", refresh)])
                    .map_err(|_| anyhow!("MyAnimeList session expired; sign in again"))?
                    .body_mut()
                    .read_json()?;
                save_mal(&v)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    bail!("MyAnimeList rejected the request")
}

// ---------- Common ----------

pub fn search(s: Service, query: &str, cfg: &TrackSettings) -> Result<Vec<Hit>> {
    match s {
        Service::AniList => {
            let d = anilist(
                "query($s:String){Page(perPage:12){media(search:$s,type:MANGA){id chapters title{romaji english}}}}",
                json!({ "s": query }),
                false,
            )?;
            Ok(d["Page"]["media"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|m| Hit {
                    id: m["id"].as_i64().unwrap_or(0),
                    title: m["title"]["english"].as_str().or(m["title"]["romaji"].as_str()).unwrap_or("?").to_string(),
                    chapters: m["chapters"].as_i64(),
                })
                .collect())
        }
        Service::Mal => {
            let path = format!("/manga?q={}&limit=12&fields=num_chapters", net::url_encode(query));
            let v = mal("GET", &path, &cfg.mal_client_id, None)?;
            Ok(v["data"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|d| Hit {
                    id: d["node"]["id"].as_i64().unwrap_or(0),
                    title: d["node"]["title"].as_str().unwrap_or("?").to_string(),
                    chapters: d["node"]["num_chapters"].as_i64().filter(|n| *n > 0),
                })
                .collect())
        }
    }
}

/// Sets chapter progress to `chapter` if that is higher than what the site has. Returns the new progress.
pub fn update(s: Service, id: i64, chapter: i64, cfg: &TrackSettings) -> Result<i64> {
    match s {
        Service::AniList => {
            let d = anilist("query($id:Int){Media(id:$id){mediaListEntry{progress}}}", json!({ "id": id }), true)?;
            let current = d["Media"]["mediaListEntry"]["progress"].as_i64().unwrap_or(0);
            if chapter <= current {
                return Ok(current);
            }
            anilist(
                "mutation($id:Int,$p:Int){SaveMediaListEntry(mediaId:$id,progress:$p,status:CURRENT){progress}}",
                json!({ "id": id, "p": chapter }),
                true,
            )?;
            Ok(chapter)
        }
        Service::Mal => {
            let v = mal("GET", &format!("/manga/{id}?fields=my_list_status"), &cfg.mal_client_id, None)?;
            let current = v["my_list_status"]["num_chapters_read"].as_i64().unwrap_or(0);
            if chapter <= current {
                return Ok(current);
            }
            let form = vec![("status", "reading".to_string()), ("num_chapters_read", chapter.to_string())];
            mal("PATCH", &format!("/manga/{id}/my_list_status"), &cfg.mal_client_id, Some(form))?;
            Ok(chapter)
        }
    }
}
