//! Shared HTTP client, background tasks and saved secrets.

use anyhow::{Result, anyhow};
use eframe::egui;
use std::{
    io::Read,
    path::Path,
    sync::{
        Mutex, OnceLock,
        mpsc::{Receiver, TryRecvError, channel},
    },
    time::{Duration, Instant},
};

const USER_AGENT: &str = concat!("oxide-reader/", env!("CARGO_PKG_VERSION"), " (desktop comic and manga reader)");

pub fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        // Use the Windows certificate store, like a browser would (some image servers need it).
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build();
        ureq::Agent::config_builder()
            .user_agent(USER_AGENT)
            .tls_config(tls)
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .into()
    })
}

/// Spaces out calls to one API so we stay under its rate limit (MangaDex: ~5 requests/second).
pub struct Throttle {
    next: Mutex<Instant>,
    gap: Duration,
}

impl Throttle {
    pub fn new(gap: Duration) -> Throttle {
        Throttle { next: Mutex::new(Instant::now()), gap }
    }
    pub fn wait(&self) {
        let mut next = self.next.lock().unwrap();
        let now = Instant::now();
        if *next > now {
            std::thread::sleep(*next - now);
        }
        *next = Instant::now() + self.gap;
    }
}

/// Reads a whole response body, allowing large files (pages, downloads).
pub fn bytes(mut resp: ureq::http::Response<ureq::Body>) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    resp.body_mut().with_config().limit(1 << 30).reader().read_to_end(&mut v)?;
    Ok(v)
}

pub fn get_bytes(url: &str, auth: Option<&str>) -> Result<Vec<u8>> {
    let mut req = agent().get(url);
    if let Some(a) = auth {
        req = req.header("Authorization", a);
    }
    bytes(req.call()?)
}

/// Downloads to `dest` via a temporary file so a failed download never leaves a broken comic behind.
pub fn download(url: &str, auth: Option<&str>, dest: &Path) -> Result<()> {
    let data = get_bytes(url, auth)?;
    let tmp = dest.with_extension("part");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, dest)?;
    Ok(())
}

/// A job running on a background thread; poll it once per frame.
pub struct Task<T>(Receiver<Result<T, String>>);

impl<T: Send + 'static> Task<T> {
    pub fn spawn(ctx: &egui::Context, f: impl FnOnce() -> Result<T> + Send + 'static) -> Task<T> {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(f().map_err(|e| format!("{e:#}")));
            ctx.request_repaint();
        });
        Task(rx)
    }

    pub fn poll(&self) -> Option<Result<T, String>> {
        match self.0.try_recv() {
            Ok(r) => Some(r),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("background job stopped".into())),
        }
    }
}

/// Polls an optional task, clearing it when finished.
pub fn take<T: Send + 'static>(task: &mut Option<Task<T>>) -> Option<Result<T, String>> {
    let r = task.as_ref()?.poll();
    if r.is_some() {
        *task = None;
    }
    r
}

/// Passwords and tokens live in Windows Credential Manager, not in our database.
pub fn secret_get(name: &str) -> Option<String> {
    ["oxide-reader", "comic-reader"].iter().find_map(|svc| keyring::Entry::new(svc, name).ok()?.get_password().ok()) // old name: secrets saved before the rebrand
}

pub fn secret_set(name: &str, value: &str) -> Result<()> {
    let e = keyring::Entry::new("oxide-reader", name).map_err(|e| anyhow!("{e}"))?;
    if value.is_empty() {
        let _ = e.delete_credential();
        Ok(())
    } else {
        e.set_password(value).map_err(|e| anyhow!("{e}"))
    }
}

pub fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Makes a string safe to use as a Windows file name.
pub fn safe_name(s: &str) -> String {
    let s: String = s.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let s = s.trim().trim_end_matches('.').to_string();
    if s.is_empty() { "untitled".into() } else { s.chars().take(120).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_urls() {
        assert_eq!(url_encode("a b&c"), "a%20b%26c");
        assert_eq!(safe_name("Vol. 1: Who?"), "Vol. 1_ Who_");
        assert_eq!(safe_name(" .. "), "untitled");
    }

    #[test]
    fn basic_auth() {
        assert_eq!(super::basic_auth("Aladdin", "open sesame"), "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
        assert_eq!(super::basic_auth("a", "b"), "Basic YTpi");
    }
}

/// Online cover images (MangaDex, OPDS), fetched on a few background threads and kept as textures.
pub struct Covers {
    tx: std::sync::mpsc::Sender<(String, Option<String>)>,
    rx: Receiver<(String, Option<egui::ColorImage>)>,
    pub map: std::collections::HashMap<String, Option<egui::TextureHandle>>,
}

impl Covers {
    pub fn new(ctx: &egui::Context) -> Covers {
        let (tx, wrx) = channel::<(String, Option<String>)>();
        let (wtx, rx) = channel();
        let wrx = std::sync::Arc::new(Mutex::new(wrx));
        for _ in 0..4 {
            let (wrx, wtx, ctx) = (wrx.clone(), wtx.clone(), ctx.clone());
            std::thread::spawn(move || {
                let next = || wrx.lock().unwrap().recv();
                while let Ok((url, auth)) = next() {
                    let img = get_bytes(&url, auth.as_deref()).ok().and_then(|b| image::load_from_memory(&b).ok()).map(|i| {
                        let t = i.thumbnail(300, 430).to_rgba8();
                        egui::ColorImage::from_rgba_unmultiplied([t.width() as usize, t.height() as usize], &t)
                    });
                    let _ = wtx.send((url, img));
                    ctx.request_repaint();
                }
            });
        }
        Covers { tx, rx, map: Default::default() }
    }

    /// Texture for `url`, starting a download the first time it is asked for.
    pub fn get(&mut self, ctx: &egui::Context, url: &str) -> Option<egui::TextureHandle> {
        self.get_auth(ctx, url, None)
    }

    pub fn get_auth(&mut self, ctx: &egui::Context, url: &str, auth: Option<&str>) -> Option<egui::TextureHandle> {
        for (u, img) in self.rx.try_iter() {
            let tex = img.map(|i| ctx.load_texture(&u, i, egui::TextureOptions::LINEAR));
            self.map.insert(u, tex);
        }
        match self.map.get(url) {
            Some(t) => t.clone(),
            None => {
                self.map.insert(url.to_string(), None);
                let _ = self.tx.send((url.to_string(), auth.map(str::to_string)));
                None
            }
        }
    }
}

/// HTTP Basic auth header value.
pub fn basic_auth(user: &str, pass: &str) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let data = format!("{user}:{pass}").into_bytes();
    let mut out = String::from("Basic ");
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            out.push(if i <= chunk.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

