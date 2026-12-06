//! 連結分類：貼進下載中心的每一行（或書籤）是什麼，該走哪一條路。只看網址本身，不連網。

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// 直接下載的檔案（http／https）。
    Direct,
    /// 影音網站（交給 yt-dlp）。
    Video,
    Magnet,
    /// .torrent 檔的網址。
    Torrent,
    /// 百度網盤分享（要提取碼）。
    BaiduShare,
    /// PikPak 分享。
    PikpakShare,
    /// MyPPT／LOAD.tw／LURL.cc 這類短網址、檔案託管（可能要密碼）。
    ShortLink,
    /// Google Drive 檔案連結。
    Gdrive,
    /// OneDrive／SharePoint 分享連結。
    #[serde(rename = "onedrive")]
    OneDrive,
    /// 一般網頁（預設不下載）。
    Page,
}

impl LinkKind {
    pub fn label(self) -> &'static str {
        match self {
            LinkKind::Direct => "直接下載",
            LinkKind::Video => "影音（yt-dlp）",
            LinkKind::Magnet => "磁力連結",
            LinkKind::Torrent => "種子檔",
            LinkKind::BaiduShare => "百度分享",
            LinkKind::PikpakShare => "PikPak 分享",
            LinkKind::ShortLink => "短網址／檔案託管",
            LinkKind::Gdrive => "Google Drive 檔案",
            LinkKind::OneDrive => "OneDrive 分享",
            LinkKind::Page => "一般網頁（不下載）",
        }
    }
}

/// 影音網站（yt-dlp 支援、VideoProc 下載器也支援的常見站）。不在清單裡的網頁可以手動選「當成影音」。
const VIDEO_HOSTS: &[&str] = &[
    "youtube.com", "youtu.be", "youtube-nocookie.com", "music.youtube.com",
    "bilibili.com", "b23.tv", "vimeo.com", "dailymotion.com", "dai.ly",
    "twitter.com", "x.com", "facebook.com", "fb.watch", "instagram.com", "tiktok.com",
    "twitch.tv", "soundcloud.com", "nicovideo.jp", "nico.ms", "vlive.tv", "weibo.com",
    "douyin.com", "ixigua.com", "youku.com", "iqiyi.com", "v.qq.com", "mgtv.com",
    "ted.com", "archive.org", "reddit.com", "v.redd.it", "streamable.com", "rumble.com",
    "bandcamp.com", "mixcloud.com", "pornhub.com", "xvideos.com", "naver.com", "kakao.com",
    "line.me", "pinterest.com", "tumblr.com", "vk.com", "ok.ru", "odysee.com", "kick.com",
];

const SHORT_HOSTS: &[&str] = &["myppt.cc", "lurl.cc", "load.tw"];

const FILE_EXTS: &[&str] = &[
    "zip", "rar", "7z", "tar", "gz", "bz2", "xz", "zst", "iso", "img", "dmg", "exe", "msi", "apk",
    "mp4", "mkv", "mov", "avi", "wmv", "flv", "webm", "m4v", "ts", "m2ts",
    "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "wma", "alac", "aiff",
    "pdf", "epub", "mobi", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "csv", "json",
    "jpg", "jpeg", "png", "gif", "webp", "heic", "tif", "tiff", "bmp", "raw", "cr2", "nef", "arw", "psd",
    "srt", "ass", "vtt", "bin", "deb", "rpm", "pkg",
];

/// 網址的主機名稱（小寫，去掉 `www.` 與連接埠）。
pub fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let host = rest.split(['/', '?', '#']).next()?;
    let host = host.rsplit_once('@').map(|(_, h)| h).unwrap_or(host);
    let host = host.split(':').next()?.to_lowercase();
    Some(host.strip_prefix("www.").unwrap_or(&host).to_string())
}

fn host_is(host: &str, list: &[&str]) -> bool {
    list.iter().any(|h| host == *h || host.ends_with(&format!(".{h}")))
}

/// 網址路徑的最後一段（不含查詢字串）。
pub fn last_segment(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let path = rest.split(['?', '#']).next()?;
    let (_, path) = path.split_once('/')?;
    let seg = path.rsplit('/').next()?;
    (!seg.is_empty()).then(|| percent_decode(seg))
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let hex = |c: u8| (c as char).to_digit(16);
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(x), Some(y)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((x * 16 + y) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn classify(url: &str) -> LinkKind {
    let u = url.trim();
    let low = u.to_lowercase();
    if low.starts_with("magnet:?") {
        return LinkKind::Magnet;
    }
    if !(low.starts_with("http://") || low.starts_with("https://")) {
        return LinkKind::Page;
    }
    let Some(host) = host_of(u) else { return LinkKind::Page };
    let path = low.split_once("://").map(|(_, r)| r).unwrap_or("");
    if host_is(&host, &["pan.baidu.com", "yun.baidu.com"]) && (path.contains("/s/") || path.contains("surl=")) {
        return LinkKind::BaiduShare;
    }
    if host_is(&host, &["mypikpak.com"]) && path.contains("/s/") {
        return LinkKind::PikpakShare;
    }
    if host_is(&host, SHORT_HOSTS) {
        return LinkKind::ShortLink;
    }
    if host_is(&host, &["drive.google.com", "docs.google.com"]) && drive_file_id(u).is_some() {
        return LinkKind::Gdrive;
    }
    if host == "1drv.ms" || host_is(&host, &["onedrive.live.com"]) || host.ends_with(".sharepoint.com") {
        return LinkKind::OneDrive;
    }
    let ext = last_segment(u)
        .and_then(|s| s.rsplit_once('.').map(|(_, e)| e.to_lowercase()))
        .unwrap_or_default();
    if ext == "torrent" {
        return LinkKind::Torrent;
    }
    if host_is(&host, &["dropbox.com"]) && (path.contains("/s/") || path.contains("/scl/fi/")) {
        return LinkKind::Direct;
    }
    if host_is(&host, VIDEO_HOSTS) {
        return LinkKind::Video;
    }
    if FILE_EXTS.contains(&ext.as_str()) {
        return LinkKind::Direct;
    }
    LinkKind::Page
}

/// 真的要拿來下載的網址（Dropbox 分享改成直接下載）。
pub fn download_url(url: &str) -> String {
    let u = url.trim().to_string();
    if host_of(&u).map(|h| host_is(&h, &["dropbox.com"])).unwrap_or(false) {
        if u.contains("dl=0") {
            return u.replace("dl=0", "dl=1");
        }
        if !u.contains("dl=1") {
            return format!("{u}{}dl=1", if u.contains('?') { "&" } else { "?" });
        }
    }
    u
}

/// Google Drive 檔案連結裡的檔案代號。
pub fn drive_file_id(url: &str) -> Option<String> {
    let ok = |s: &str| s.len() >= 10 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if let Some(i) = url.find("/file/d/") {
        let id: String = url[i + 8..].chars().take_while(|c| *c != '/' && *c != '?' && *c != '#').collect();
        return ok(&id).then_some(id);
    }
    if let Some(i) = url.find("id=") {
        let id: String = url[i + 3..].chars().take_while(|c| *c != '&' && *c != '#').collect();
        return ok(&id).then_some(id);
    }
    None
}

/// 從一行文字裡取出網址與（行尾的）提取碼：支援「網址 提取碼: abcd」「網址?pwd=abcd」。
pub fn split_line(line: &str) -> Option<(String, Option<String>)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let start = line.find("magnet:?").or_else(|| line.find("https://")).or_else(|| line.find("http://"))?;
    let rest = &line[start..];
    let url: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
    let after = rest[url.len()..].trim();
    let mut pw = None;
    for key in ["提取碼", "提取码", "密碼", "密码", "pwd", "password", "code"] {
        if let Some(i) = after.find(key) {
            let v: String = after[i + key.len()..]
                .trim_start_matches([':', '：', '=', ' '])
                .chars()
                .take_while(|c| !c.is_whitespace())
                .collect();
            if !v.is_empty() {
                pw = Some(v);
                break;
            }
        }
    }
    if pw.is_none() {
        if let Some(i) = url.find("pwd=") {
            let v: String = url[i + 4..].chars().take_while(|c| *c != '&' && *c != '#').collect();
            if !v.is_empty() {
                pw = Some(v);
            }
        }
    }
    Some((url, pw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_sorted_into_the_right_route() {
        let cases = [
            ("magnet:?xt=urn:btih:abcdef", LinkKind::Magnet),
            ("https://www.youtube.com/watch?v=dQw4w9WgXcQ", LinkKind::Video),
            ("https://youtu.be/dQw4w9WgXcQ", LinkKind::Video),
            ("https://m.bilibili.com/video/BV1xx", LinkKind::Video),
            ("https://pan.baidu.com/s/1AbCdEf", LinkKind::BaiduShare),
            ("https://pan.baidu.com/share/init?surl=AbCd", LinkKind::BaiduShare),
            ("https://mypikpak.com/s/VNxyz", LinkKind::PikpakShare),
            ("https://lurl.cc/AbC12", LinkKind::ShortLink),
            ("https://myppt.cc/xYz", LinkKind::ShortLink),
            ("https://drive.google.com/file/d/1AbCdEfGhIjKlMn/view?usp=sharing", LinkKind::Gdrive),
            ("https://1drv.ms/u/s!AbCdEf", LinkKind::OneDrive),
            ("https://contoso-my.sharepoint.com/:u:/g/personal/a/EAbc", LinkKind::OneDrive),
            ("https://example.com/files/setup.exe", LinkKind::Direct),
            ("https://example.com/a/%E7%85%A7%E7%89%87.JPG?x=1", LinkKind::Direct),
            ("https://example.com/x/ubuntu.iso.torrent", LinkKind::Torrent),
            ("https://www.dropbox.com/s/abc/report.pdf?dl=0", LinkKind::Direct),
            ("https://example.com/blog/post", LinkKind::Page),
            ("ftp://example.com/x.zip", LinkKind::Page),
        ];
        for (u, k) in cases {
            assert_eq!(classify(u), k, "{u}");
        }
    }

    #[test]
    fn helpers() {
        assert_eq!(host_of("https://user@WWW.Example.com:8080/a"), Some("example.com".into()));
        assert_eq!(last_segment("https://e.com/a/%E7%85%A7%E7%89%87.jpg?x=1"), Some("照片.jpg".into()));
        assert_eq!(last_segment("https://e.com/"), None);
        assert_eq!(download_url("https://www.dropbox.com/s/abc/r.pdf?dl=0"), "https://www.dropbox.com/s/abc/r.pdf?dl=1");
        assert_eq!(download_url("https://www.dropbox.com/scl/fi/abc/r.pdf?rlkey=x"), "https://www.dropbox.com/scl/fi/abc/r.pdf?rlkey=x&dl=1");
        assert_eq!(drive_file_id("https://drive.google.com/open?id=1AbCdEfGhIjK&x=1"), Some("1AbCdEfGhIjK".into()));
        assert_eq!(percent_decode("a%20b+c%zz%e"), "a b+c%zz%e");
        assert_eq!(percent_decode("%E4%B8%AD"), "中");
    }

    #[test]
    fn lines_with_extraction_codes() {
        assert_eq!(
            split_line("連結：https://pan.baidu.com/s/1AbC 提取碼: x7k2 --來自百度"),
            Some(("https://pan.baidu.com/s/1AbC".into(), Some("x7k2".into())))
        );
        assert_eq!(
            split_line("https://pan.baidu.com/s/1AbC?pwd=q9w8"),
            Some(("https://pan.baidu.com/s/1AbC?pwd=q9w8".into(), Some("q9w8".into())))
        );
        assert_eq!(split_line("  # 註解"), None);
        assert_eq!(split_line("沒有網址"), None);
        assert_eq!(split_line("magnet:?xt=urn:btih:abc&dn=x"), Some(("magnet:?xt=urn:btih:abc&dn=x".into(), None)));
    }
}
