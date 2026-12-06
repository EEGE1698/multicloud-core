//! 把分享頁、短網址變成可以直接下載的網址。
//!
//! - MyPPT、LURL、LOAD.tw 這類短網址／圖片影片分享：跟著轉址走；頁面要密碼就送出你給的密碼
//!   （只用你給的，不猜）；再從頁面裡找影片、音樂、檔案連結。
//! - Google Drive 公開檔案：走官方的下載網址；大檔案會先出現「無法掃描病毒」的確認頁，照它的表單送出。
//! - OneDrive 公開分享：用官方的 shares 介面換成下載網址；SharePoint 分享加 `download=1`。
//! - 其他網頁：是檔案就直接下載；是網頁就找裡面的影音或檔案連結，找不到交給 yt-dlp 試試看。
//!
//! 這些網站的頁面隨時會改，這裡只做通用的判斷，沒有針對單一網站的寫死規則。

use crate::links::{host_of, LinkKind};
use std::io::Read;
use std::time::Duration;

/// 一個可以直接下載的網址，連同要帶的來源頁與 Cookie（同一個連線代理）。
#[derive(Clone)]
pub struct Fetch {
    pub url: String,
    pub referer: Option<String>,
    pub agent: ureq::Agent,
}

impl Fetch {
    pub fn plain(url: &str) -> Fetch {
        Fetch {
            url: url.to_string(),
            referer: None,
            agent: agent_for(url),
        }
    }
}

pub enum Resolved {
    /// 直接下載這個檔案。
    File(Fetch),
    /// 交給 yt-dlp（影音串流、或認不出來的網頁）。
    Media(String),
}

/// 帶 Cookie 的連線代理（密碼頁通常靠 Cookie 記住你已經輸入過密碼）。
/// 系統有設代理伺服器就走代理，但連本機（127.0.0.1、localhost）不走。
pub fn agent_for(url: &str) -> ureq::Agent {
    let local = host_of(url).is_some_and(|h| h == "127.0.0.1" || h == "localhost" || h == "[::1]");
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(Duration::from_secs(60))
        .redirects(10)
        .try_proxy_from_env(!local)
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36")
        .build()
}

const MAX_HTML: u64 = 3 * 1024 * 1024;

fn is_html(r: &ureq::Response) -> bool {
    let ct = r.content_type().to_lowercase();
    ct.contains("text/html") || ct.contains("application/xhtml")
}

fn read_html(r: ureq::Response) -> String {
    let mut buf = Vec::new();
    let _ = r.into_reader().take(MAX_HTML).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn status_text(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(404, _) => "網址不存在（404），連結可能已經失效".into(),
        ureq::Error::Status(403, _) => "網站拒絕（403），可能要登入或連結已經失效".into(),
        ureq::Error::Status(c, r) => format!("網站回應 {c} {}", r.status_text()),
        e => format!("連不上：{e}"),
    }
}

/// 網頁的一個標籤（只取需要的：名稱與屬性）。
#[derive(Debug, Clone)]
struct Tag {
    name: String,
    attrs: Vec<(String, String)>,
}

impl Tag {
    fn attr(&self, k: &str) -> Option<&str> {
        self.attrs.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
    }
}

fn entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(j) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..j];
        let ch = match ent {
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "nbsp" => Some(' '),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32),
            _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[j + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// 依序列出網頁裡的標籤（含結束標籤，名稱前面加 `/`）。不處理 script 內容。
fn tags(html: &str) -> Vec<Tag> {
    let b = html.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'<' {
            i += 1;
            continue;
        }
        // 註解
        if html[i..].starts_with("<!--") {
            i = html[i..].find("-->").map(|j| i + j + 3).unwrap_or(b.len());
            continue;
        }
        let mut j = i + 1;
        let closing = j < b.len() && b[j] == b'/';
        if closing {
            j += 1;
        }
        let ns = j;
        while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'-' || b[j] == b':') {
            j += 1;
        }
        if j == ns {
            i += 1;
            continue;
        }
        let name = html[ns..j].to_ascii_lowercase();
        let mut attrs = Vec::new();
        // 屬性：name、name=value、name="value"、name='value'
        loop {
            while j < b.len() && (b[j].is_ascii_whitespace() || b[j] == b'/') {
                j += 1;
            }
            if j >= b.len() || b[j] == b'>' {
                j += 1;
                break;
            }
            let an = j;
            while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'=' && b[j] != b'>' && b[j] != b'/' {
                j += 1;
            }
            let aname = html[an..j].to_ascii_lowercase();
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            let mut val = String::new();
            if j < b.len() && b[j] == b'=' {
                j += 1;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
                    let q = b[j];
                    let vs = j + 1;
                    j = vs;
                    while j < b.len() && b[j] != q {
                        j += 1;
                    }
                    val = entities(&html[vs..j.min(b.len())]);
                    j += 1;
                } else {
                    let vs = j;
                    while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'>' {
                        j += 1;
                    }
                    val = entities(&html[vs..j]);
                }
            }
            if aname.is_empty() {
                j += 1;
                continue;
            }
            attrs.push((aname, val));
        }
        let skip_body = !closing && (name == "script" || name == "style");
        out.push(Tag {
            name: if closing { format!("/{name}") } else { name.clone() },
            attrs,
        });
        i = j;
        if skip_body {
            let end = format!("</{name}");
            match html[i.min(html.len())..].to_ascii_lowercase().find(&end) {
                Some(k) => i += k,
                None => break,
            }
        }
    }
    out
}

/// 相對網址換成完整網址。
fn absolute(base: &str, rel: &str) -> Option<String> {
    let rel = rel.trim();
    if rel.is_empty() || rel.starts_with("javascript:") || rel.starts_with("data:") || rel.starts_with('#') {
        return None;
    }
    let b = url::Url::parse(base).ok()?;
    let u = b.join(rel).ok()?;
    matches!(u.scheme(), "http" | "https").then(|| u.to_string())
}

#[derive(Debug, Default)]
struct Form {
    action: Option<String>,
    method: String,
    id: Option<String>,
    fields: Vec<(String, String)>,
    password: Option<String>,
    submit: Option<(String, String)>,
}

fn forms(all: &[Tag]) -> Vec<Form> {
    let mut out: Vec<Form> = Vec::new();
    let mut open = false;
    for t in all {
        match t.name.as_str() {
            "form" => {
                out.push(Form {
                    action: t.attr("action").map(str::to_string),
                    method: t.attr("method").unwrap_or("get").to_ascii_lowercase(),
                    id: t.attr("id").map(str::to_string),
                    ..Default::default()
                });
                open = true;
            }
            "/form" => open = false,
            "input" | "button" if open => {
                let f = out.last_mut().expect("form");
                let ty = t.attr("type").unwrap_or(if t.name == "button" { "submit" } else { "text" }).to_ascii_lowercase();
                let Some(name) = t.attr("name").filter(|n| !n.is_empty()) else { continue };
                let val = t.attr("value").unwrap_or("").to_string();
                match ty.as_str() {
                    "password" => f.password = Some(name.to_string()),
                    "submit" | "image" => {
                        if f.submit.is_none() {
                            f.submit = Some((name.to_string(), val));
                        }
                    }
                    "checkbox" | "radio" => {
                        if t.attr("checked").is_some() {
                            f.fields.push((name.to_string(), if val.is_empty() { "on".into() } else { val }));
                        }
                    }
                    "file" | "reset" | "button" => {}
                    _ => f.fields.push((name.to_string(), val)),
                }
            }
            _ => {}
        }
    }
    out
}

const MEDIA_EXTS: &[&str] = &["mp4", "m4v", "mov", "webm", "mkv", "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus"];
const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "heic", "bmp"];

fn ext_of(url: &str) -> String {
    crate::links::last_segment(url)
        .and_then(|s| s.rsplit_once('.').map(|(_, e)| e.to_lowercase()))
        .unwrap_or_default()
}

/// 頁面裡最像「這一頁要給你的檔案」的網址：影片／音樂 → og:video → 檔案連結 →（短網址才看）圖片。
fn pick_media(base: &str, html: &str, allow_images: bool) -> Option<String> {
    let all = tags(html);
    let abs = |v: &str| absolute(base, v);
    for t in &all {
        if matches!(t.name.as_str(), "video" | "audio" | "source") {
            if let Some(u) = t.attr("src").and_then(abs) {
                return Some(u);
            }
        }
    }
    for t in &all {
        if t.name == "meta" {
            let p = t.attr("property").or_else(|| t.attr("name")).unwrap_or("").to_ascii_lowercase();
            if matches!(p.as_str(), "og:video" | "og:video:url" | "og:video:secure_url" | "twitter:player:stream") {
                if let Some(u) = t.attr("content").and_then(abs) {
                    return Some(u);
                }
            }
        }
    }
    for t in &all {
        if t.name == "a" {
            if let Some(u) = t.attr("href").and_then(abs) {
                let e = ext_of(&u);
                if !e.is_empty() && crate::links::classify(&u) == LinkKind::Direct {
                    return Some(u);
                }
            }
        }
    }
    if !allow_images {
        return None;
    }
    for t in &all {
        if t.name == "meta" && t.attr("property").is_some_and(|p| p.eq_ignore_ascii_case("og:image")) {
            if let Some(u) = t.attr("content").and_then(abs) {
                return Some(u);
            }
        }
    }
    // 最後：原始碼裡出現的影片或圖片網址（有些頁面用程式放進去）。
    let low = html.to_lowercase();
    for scheme in ["https://", "http://"] {
        let mut from = 0;
        while let Some(i) = low[from..].find(scheme) {
            let s = from + i;
            let end = html[s..]
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '\\' | ')'))
                .map(|e| s + e)
                .unwrap_or(html.len());
            let cand = entities(&html[s..end]);
            let e = ext_of(&cand);
            if MEDIA_EXTS.contains(&e.as_str()) || IMAGE_EXTS.contains(&e.as_str()) || e == "m3u8" {
                return Some(cand);
            }
            from = end.max(s + 1);
        }
    }
    None
}

/// 送出密碼表單；回傳送出後的回應。
fn submit(agent: &ureq::Agent, page: &str, f: &Form, password: &str) -> Result<ureq::Response, String> {
    let action = f
        .action
        .as_deref()
        .and_then(|a| absolute(page, a))
        .unwrap_or_else(|| page.to_string());
    let mut fields: Vec<(String, String)> = f.fields.clone();
    if let Some(p) = &f.password {
        fields.push((p.clone(), password.to_string()));
    }
    if let Some(s) = &f.submit {
        fields.push(s.clone());
    }
    let pairs: Vec<(&str, &str)> = fields.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let r = if f.method == "post" {
        agent.post(&action).set("Referer", page).send_form(&pairs)
    } else {
        let mut req = agent.get(&action).set("Referer", page);
        for (k, v) in &pairs {
            req = req.query(k, v);
        }
        req.call()
    };
    r.map_err(status_text)
}

/// 短網址、一般網頁：跟著轉址、送密碼、找檔案。
fn resolve_page(kind: LinkKind, url: &str, password: Option<&str>) -> Result<Resolved, String> {
    let agent = agent_for(url);
    let resp = agent.get(url).call().map_err(status_text)?;
    let mut page = resp.get_url().to_string();
    if !is_html(&resp) {
        return Ok(Resolved::File(Fetch {
            url: page,
            referer: None,
            agent,
        }));
    }
    let mut html = read_html(resp);
    let all = tags(&html);
    if let Some(f) = forms(&all).into_iter().find(|f| f.password.is_some()) {
        let Some(pw) = password.filter(|p| !p.is_empty()) else {
            return Err("這個連結要密碼：在「密碼」欄填入後重試".into());
        };
        let r = submit(&agent, &page, &f, pw)?;
        let after = r.get_url().to_string();
        if !is_html(&r) {
            return Ok(Resolved::File(Fetch {
                url: after,
                referer: Some(page),
                agent,
            }));
        }
        html = read_html(r);
        page = after;
        if forms(&tags(&html)).iter().any(|f| f.password.is_some()) && pick_media(&page, &html, false).is_none() {
            return Err("密碼不對（送出後還是要密碼）".into());
        }
    }
    let short = kind == LinkKind::ShortLink;
    match pick_media(&page, &html, short) {
        Some(u) if ext_of(&u) == "m3u8" => Ok(Resolved::Media(u)),
        Some(u) => Ok(Resolved::File(Fetch {
            url: u,
            referer: Some(page),
            agent,
        })),
        None if short => Err("在這個頁面找不到可以下載的檔案（網站可能改版了）".into()),
        None => Ok(Resolved::Media(url.to_string())),
    }
}

/// Google Drive 公開檔案。
fn resolve_gdrive(id: &str) -> Result<Resolved, String> {
    let url = format!("https://drive.usercontent.google.com/download?id={id}&export=download");
    let agent = agent_for(&url);
    let resp = agent.get(&url).call().map_err(status_text)?;
    let page = resp.get_url().to_string();
    if !is_html(&resp) {
        return Ok(Resolved::File(Fetch {
            url: page,
            referer: None,
            agent,
        }));
    }
    let html = read_html(resp);
    let all = tags(&html);
    let fs = forms(&all);
    let f = fs
        .iter()
        .find(|f| f.id.as_deref() == Some("download-form"))
        .or_else(|| fs.iter().find(|f| f.action.as_deref().is_some_and(|a| a.contains("download"))));
    let Some(f) = f else {
        return Err("Google Drive 不讓下載：檔案可能沒有公開，或這個檔案今天的下載次數已經超過上限".into());
    };
    let action = f
        .action
        .as_deref()
        .and_then(|a| absolute(&page, a))
        .unwrap_or_else(|| page.clone());
    let mut u = url::Url::parse(&action).map_err(|e| e.to_string())?;
    {
        let mut q = u.query_pairs_mut();
        for (k, v) in &f.fields {
            q.append_pair(k, v);
        }
    }
    Ok(Resolved::File(Fetch {
        url: u.to_string(),
        referer: Some(page),
        agent,
    }))
}

fn b64url(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let n = match chunk.len() {
            3 => (chunk[0] as u32) << 16 | (chunk[1] as u32) << 8 | chunk[2] as u32,
            2 => (chunk[0] as u32) << 16 | (chunk[1] as u32) << 8,
            _ => (chunk[0] as u32) << 16,
        };
        for i in 0..=chunk.len() {
            out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// OneDrive／SharePoint 公開分享的下載網址。
pub fn onedrive_download_url(url: &str) -> Option<String> {
    let host = host_of(url)?;
    if host == "1drv.ms" || host.ends_with("onedrive.live.com") {
        return Some(format!("https://api.onedrive.com/v1.0/shares/u!{}/root/content", b64url(url.trim().as_bytes())));
    }
    if host.ends_with(".sharepoint.com") {
        let mut u = url::Url::parse(url.trim()).ok()?;
        let kept: Vec<(String, String)> = u.query_pairs().filter(|(k, _)| k != "download").map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        {
            let mut q = u.query_pairs_mut();
            q.clear();
            for (k, v) in &kept {
                q.append_pair(k, v);
            }
            q.append_pair("download", "1");
        }
        return Some(u.to_string());
    }
    None
}

/// 解析一個連結，變成可以下載的網址（或交給 yt-dlp）。會連網。
pub fn resolve(kind: LinkKind, url: &str, password: Option<&str>) -> Result<Resolved, String> {
    match kind {
        LinkKind::Direct => Ok(Resolved::File(Fetch::plain(&crate::links::download_url(url)))),
        LinkKind::Gdrive => {
            let id = crate::links::drive_file_id(url).ok_or("看不懂這個 Google Drive 連結")?;
            resolve_gdrive(&id)
        }
        LinkKind::OneDrive => {
            let u = onedrive_download_url(url).ok_or("看不懂這個 OneDrive 連結")?;
            Ok(Resolved::File(Fetch::plain(&u)))
        }
        LinkKind::Video => Ok(Resolved::Media(url.to_string())),
        LinkKind::ShortLink | LinkKind::Page => resolve_page(kind, url, password),
        LinkKind::Magnet | LinkKind::Torrent | LinkKind::BaiduShare | LinkKind::PikpakShare => {
            Err("這種連結不是一般網址".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_and_forms_are_read() {
        let html = r#"<html><head><meta property="og:video" content="/v/clip.mp4"><script>var a = "<form>";</script></head>
        <body><!-- <input type=password name=fake> -->
        <form id=f1 method="POST" action="/unlock"><input type="hidden" name="token" value="a&amp;b">
        <input type=password name='pw'><input type="checkbox" name="keep" checked><button name="go" value="1">開</button></form>
        <form action="/search"><input name="q" value="x"></form></body></html>"#;
        let all = tags(html);
        let fs = forms(&all);
        assert_eq!(fs.len(), 2, "{fs:?}");
        assert_eq!(fs[0].method, "post");
        assert_eq!(fs[0].action.as_deref(), Some("/unlock"));
        assert_eq!(fs[0].password.as_deref(), Some("pw"));
        assert_eq!(fs[0].fields, vec![("token".to_string(), "a&b".to_string()), ("keep".to_string(), "on".to_string())]);
        assert_eq!(fs[0].submit, Some(("go".to_string(), "1".to_string())));
        assert!(fs[1].password.is_none());
        assert_eq!(pick_media("https://s.example/p/1", html, false).as_deref(), Some("https://s.example/v/clip.mp4"));
    }

    #[test]
    fn media_is_picked_in_order() {
        let base = "https://h.example/x/page";
        assert_eq!(
            pick_media(base, r#"<a href="/doc.pdf">pdf</a><video><source src="m.mp4" type="video/mp4"></video>"#, false).as_deref(),
            Some("https://h.example/x/m.mp4")
        );
        assert_eq!(pick_media(base, r#"<a href="/about">x</a><a href="files/a.zip">zip</a>"#, false).as_deref(), Some("https://h.example/x/files/a.zip"));
        let img = r#"<meta property="og:image" content="https://cdn.example/i/abc.jpg">"#;
        assert_eq!(pick_media(base, img, false), None);
        assert_eq!(pick_media(base, img, true).as_deref(), Some("https://cdn.example/i/abc.jpg"));
        let js = r#"<script>player.load("https://cdn.example/v/a.m3u8?t=1");</script>"#;
        assert_eq!(pick_media(base, js, true).as_deref(), Some("https://cdn.example/v/a.m3u8?t=1"));
        assert_eq!(pick_media(base, "<p>nothing</p>", true), None);
    }

    #[test]
    fn entities_are_decoded() {
        assert_eq!(entities("a&amp;b&#39;c&#x41;&unknown;&"), "a&b'cA&unknown;&");
    }

    #[test]
    fn onedrive_links_become_download_urls() {
        let u = onedrive_download_url("https://1drv.ms/u/s!AbCd").unwrap();
        assert!(u.starts_with("https://api.onedrive.com/v1.0/shares/u!aHR0cHM6Ly8xZHJ2Lm1zL3UvcyFBYkNk/root/content"), "{u}");
        let s = onedrive_download_url("https://contoso.sharepoint.com/:u:/g/personal/x/EAbc?e=1&download=0").unwrap();
        assert!(s.ends_with("e=1&download=1"), "{s}");
        assert_eq!(onedrive_download_url("https://example.com/x"), None);
    }
}
