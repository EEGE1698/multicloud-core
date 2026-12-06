//! BT（磁力連結、種子檔）：用內建的 librqbit，不用另外裝程式。
//!
//! 一個下載任務一個種子：先取得種子資訊（磁力連結要先從其他人那裡拿到），
//! 再下載到任務自己的工作資料夾；下載完就停止做種、從 BT 工作階段移除（檔案留著，之後放到目的地）。
//! 工作階段第一次用到才啟動，跑在自己的執行緒池裡；上下行限速執行中就能改。

use crate::jobs::JobCtx;
use librqbit::dht::DhtPersistenceConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerOptions, Session,
    SessionOptions,
};
use std::future::Future;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CANCELLED: &str = "已取消";
/// 磁力連結找種子資訊最多等多久（沒有人在分享的連結會一直找不到）。
const RESOLVE_LIMIT: Duration = Duration::from_secs(15 * 60);
/// 種子檔最大多少（一般幾百 KB；太大的不是種子檔）。
const MAX_TORRENT_FILE: u64 = 20 * 1024 * 1024;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// BT 的網路設定（測試時全部關掉、只連本機）。
#[derive(Clone, Debug)]
pub struct BtConfig {
    /// DHT：沒有 tracker 的磁力連結要靠它找人。
    pub dht: bool,
    /// 區域網路裡互相找（LSD）。
    pub lsd: bool,
    /// 跟 tracker 連線。
    pub trackers: bool,
    /// 接受別人連進來的位址（`None`＝所有網卡、隨機連接埠）。
    pub listen: Option<SocketAddr>,
}

impl Default for BtConfig {
    fn default() -> Self {
        BtConfig {
            dht: true,
            lsd: true,
            trackers: true,
            listen: None,
        }
    }
}

/// 要下載的種子從哪來。
#[derive(Clone, Debug)]
pub enum Source {
    Magnet(String),
    /// 種子檔內容。
    Torrent(Vec<u8>),
}

/// 種子裡有什麼。
#[derive(Clone, Debug)]
pub struct Meta {
    pub name: String,
    pub info_hash: String,
    /// （種子裡的相對路徑，大小）；不含對齊用的填充檔。
    pub files: Vec<(String, u64)>,
    pub total: u64,
    /// 超過一個檔案（下載到「工作資料夾/種子名稱」底下，保留原本的資料夾）。
    pub multi: bool,
    /// 種子檔內容（磁力連結取到的資訊也存成這個，第二次就不用再找）。
    pub torrent: Vec<u8>,
    /// 找資訊時遇到的人（下載時先連他們）。
    pub peers: Vec<SocketAddr>,
}

struct Running {
    rt: tokio::runtime::Runtime,
    session: Arc<Session>,
}

impl Running {
    /// 在 BT 的執行緒池上等一件事做完；每 0.3 秒看一次是不是被取消、有沒有超過時間。
    fn block<F: Future>(&self, ctx: &JobCtx, fut: F, limit: Option<Duration>) -> Result<F::Output, String> {
        self.rt.block_on(async {
            tokio::pin!(fut);
            let start = Instant::now();
            loop {
                tokio::select! {
                    out = &mut fut => return Ok(out),
                    _ = tokio::time::sleep(Duration::from_millis(300)) => {
                        if ctx.is_cancelled() {
                            return Err(CANCELLED.to_string());
                        }
                        if limit.is_some_and(|l| start.elapsed() > l) {
                            return Err("timeout".to_string());
                        }
                    }
                }
            }
        })
    }

    fn remove(&self, id: usize) {
        let s = self.session.clone();
        let _ = self.rt.block_on(async move { s.delete(id.into(), false).await });
    }
}

/// 種子不管怎麼結束（完成、取消、出錯），都從工作階段拿掉：停止做種，檔案留著。
struct Managed<'a> {
    run: &'a Running,
    id: usize,
}

impl Drop for Managed<'_> {
    fn drop(&mut self) {
        self.run.remove(self.id);
    }
}

pub struct Bt {
    dir: PathBuf,
    cfg: BtConfig,
    run: Mutex<Option<Arc<Running>>>,
    /// （下載，上傳）位元組／秒，0＝不限。
    limits: Mutex<(u64, u64)>,
}

fn bps(v: u64) -> Option<NonZeroU32> {
    NonZeroU32::new(v.min(u32::MAX as u64) as u32)
}

impl Bt {
    /// `dir` 放 DHT 的狀態（下次啟動比較快找到人）。
    pub fn new(dir: PathBuf, cfg: BtConfig) -> Bt {
        Bt {
            dir,
            cfg,
            run: Mutex::new(None),
            limits: Mutex::new((0, 0)),
        }
    }

    fn running(&self) -> Result<Arc<Running>, String> {
        let mut g = lock(&self.run);
        if let Some(r) = g.as_ref() {
            return Ok(r.clone());
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| crate::error::io_text(&e))?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("mcm-bt")
            .build()
            .map_err(|e| format!("BT 啟動失敗：{e}"))?;
        let (down, up) = *lock(&self.limits);
        let make = |ipv4_only: bool| SessionOptions {
            dht: self.cfg.dht.then(|| DhtSessionConfig {
                bootstrap_addrs: None,
                port: None,
                persistence: Some(DhtPersistenceConfig {
                    dump_interval: None,
                    config_filename: Some(self.dir.join("dht.json")),
                }),
            }),
            disable_trackers: !self.cfg.trackers,
            disable_local_service_discovery: !self.cfg.lsd,
            listen: Some(match self.cfg.listen {
                Some(a) => ListenerOptions {
                    listen_addr: a,
                    ipv4_only,
                    ..Default::default()
                },
                None if ipv4_only => ListenerOptions {
                    listen_addr: (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
                    ipv4_only,
                    ..Default::default()
                },
                None => ListenerOptions::default(),
            }),
            ipv4_only,
            ratelimits: librqbit::limits::LimitsConfig {
                upload_bps: bps(up),
                download_bps: bps(down),
            },
            ..Default::default()
        };
        let ipv4 = self.cfg.listen.is_some_and(|a| a.is_ipv4());
        let first = rt.block_on(Session::new_with_opts(self.dir.join("downloads"), make(ipv4)));
        // 有些電腦關掉了 IPv6（建不了 IPv6 的連線）：改成只用 IPv4 再試一次。
        let session = match first {
            Ok(s) => s,
            Err(e) if !ipv4 && is_no_ipv6(&format!("{e:#}")) => rt
                .block_on(Session::new_with_opts(self.dir.join("downloads"), make(true)))
                .map_err(|e| format!("BT 啟動失敗：{e:#}"))?,
            Err(e) => return Err(format!("BT 啟動失敗：{e:#}")),
        };
        let r = Arc::new(Running { rt, session });
        *g = Some(r.clone());
        Ok(r)
    }

    /// 上下行限速（位元組／秒，0＝不限）；正在下載的馬上套用。
    pub fn set_limits(&self, down: u64, up: u64) {
        *lock(&self.limits) = (down, up);
        if let Some(r) = lock(&self.run).as_ref() {
            r.session.ratelimits.set_download_bps(bps(down));
            r.session.ratelimits.set_upload_bps(bps(up));
        }
    }

    /// 接受連入的位址（還沒啟動是 `None`）。
    pub fn listen_addr(&self) -> Option<SocketAddr> {
        lock(&self.run).as_ref().and_then(|r| r.session.listen_addr())
    }

    /// 結束程式時：停掉所有種子、關掉工作階段。
    pub fn stop(&self) {
        let Some(r) = lock(&self.run).take() else { return };
        let s = r.session.clone();
        r.rt.block_on(async move { s.stop().await });
        if let Ok(r) = Arc::try_unwrap(r) {
            r.rt.shutdown_timeout(Duration::from_secs(2));
        }
    }

    /// 取得種子資訊（磁力連結會先從其他人那裡拿；種子檔直接讀）。
    pub fn resolve(&self, ctx: &JobCtx, src: &Source, extra_peers: &[SocketAddr]) -> Result<Meta, String> {
        let run = self.running()?;
        let add = match src {
            Source::Magnet(m) => AddTorrent::from_url(m.clone()),
            Source::Torrent(b) => AddTorrent::from_bytes(b.clone()),
        };
        let opts = AddTorrentOptions {
            list_only: true,
            initial_peers: (!extra_peers.is_empty()).then(|| extra_peers.to_vec()),
            disable_trackers: !self.cfg.trackers,
            ..Default::default()
        };
        if matches!(src, Source::Magnet(_)) {
            ctx.set_message("正在找種子資訊（磁力連結要先從其他人那裡取得）…");
        }
        let s = run.session.clone();
        let r = match run.block(ctx, async move { s.add_torrent(add, Some(opts)).await }, Some(RESOLVE_LIMIT)) {
            Ok(r) => r,
            Err(e) if e == "timeout" => {
                return Err("找不到種子資訊：15 分鐘內沒有人回應（可能已經沒有人在分享）".into());
            }
            Err(e) => return Err(e),
        };
        let l = match r {
            Ok(AddTorrentResponse::ListOnly(l)) => l,
            Ok(_) => return Err("取得種子資訊時發生意外（種子已經在下載中）".into()),
            Err(e) => return Err(format!("看不懂這個種子：{e:#}")),
        };
        let info_hash = l.info_hash.as_string();
        let name = l
            .info
            .name()
            .map(|n| n.into_owned())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| info_hash.clone());
        let mut files = Vec::new();
        let mut count = 0usize;
        for fd in l.info.iter_file_details() {
            count += 1;
            if fd.attrs().padding {
                continue;
            }
            let parts = fd.filename.to_vec();
            files.push((parts.join("/"), fd.len));
        }
        let total = files.iter().map(|f| f.1).sum();
        Ok(Meta {
            name,
            info_hash,
            files,
            total,
            multi: count > 1,
            torrent: l.torrent_bytes.to_vec(),
            peers: l.seen_peers,
        })
    }

    /// 下載到 `out`（單一檔案：`out/檔名`；多個檔案：`out/種子裡的路徑`）。
    /// 暫停＝種子暫停；取消或出錯＝從工作階段拿掉（已下載的部分留著，重試時接著下載）。
    pub fn download(&self, ctx: &JobCtx, meta: &Meta, out: &Path, extra_peers: &[SocketAddr]) -> Result<(), String> {
        std::fs::create_dir_all(out).map_err(|e| crate::error::io_text(&e))?;
        let run = self.running()?;
        let mut peers = meta.peers.clone();
        for p in extra_peers {
            if !peers.contains(p) {
                peers.push(*p);
            }
        }
        let opts = AddTorrentOptions {
            // 工作資料夾是這個任務自己的：接著上次下載到一半的檔案繼續（先檢查已經有的部分）。
            overwrite: true,
            output_folder: Some(crate::loc::display(out)),
            initial_peers: (!peers.is_empty()).then_some(peers),
            disable_trackers: !self.cfg.trackers,
            ..Default::default()
        };
        let s = run.session.clone();
        let add = AddTorrent::from_bytes(meta.torrent.clone());
        let resp = run
            .block(ctx, async move { s.add_torrent(add, Some(opts)).await }, None)?
            .map_err(|e| format!("BT 加入失敗：{e:#}"))?;
        let (id, handle) = match resp {
            AddTorrentResponse::Added(id, h) => (id, h),
            AddTorrentResponse::AlreadyManaged(..) => {
                return Err("這個種子已經在另一個下載任務裡進行中".into());
            }
            AddTorrentResponse::ListOnly(_) => return Err("BT 加入失敗（只列出了檔案）".into()),
        };
        let _managed = Managed { run: &run, id };
        ctx.set_totals(meta.files.len() as u64, meta.total);
        ctx.set_running();
        ctx.set_message("");
        let mut counted = 0u64;
        let mut last_note = Instant::now() - Duration::from_secs(10);
        loop {
            if ctx.is_cancelled() {
                return Err(CANCELLED.into());
            }
            if ctx.is_paused() {
                let _ = run.rt.block_on(run.session.pause(&handle));
                if ctx.checkpoint().is_err() {
                    return Err(CANCELLED.into());
                }
                let (s, h) = (run.session.clone(), handle.clone());
                run.rt
                    .block_on(async move { s.unpause(&h).await })
                    .map_err(|e| format!("BT 繼續失敗：{e:#}"))?;
            }
            let st = handle.stats();
            if let Some(e) = &st.error {
                return Err(format!("BT 下載出錯：{e}"));
            }
            if st.progress_bytes > counted {
                ctx.add_bytes(st.progress_bytes - counted);
                counted = st.progress_bytes;
            }
            if st.finished {
                break;
            }
            if last_note.elapsed() > Duration::from_secs(2) {
                last_note = Instant::now();
                let peers = st.live.as_ref().map(|l| l.snapshot.peer_stats.live).unwrap_or(0);
                ctx.set_message(&if peers == 0 {
                    "正在找來源…".to_string()
                } else {
                    format!("連到 {peers} 個來源")
                });
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        for _ in &meta.files {
            ctx.file_done();
        }
        ctx.set_message("");
        Ok(())
    }
}

/// 錯誤是「這台電腦不支援 IPv6」（Linux os error 97、Windows 10047）。
fn is_no_ipv6(e: &str) -> bool {
    e.contains("os error 97") || e.contains("os error 10047") || e.contains("Address family not supported")
}

/// 磁力連結裡附的來源位址（`x.pe=ip:port`，BEP 9）。
pub fn magnet_peers(m: &str) -> Vec<SocketAddr> {
    let q = m.split_once('?').map(|(_, q)| q).unwrap_or("");
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .filter(|(k, _)| k.eq_ignore_ascii_case("x.pe"))
        .filter_map(|(_, v)| crate::links::percent_decode(v).parse::<SocketAddr>().ok())
        .collect()
}

/// 下載網路上的種子檔（最大 20 MB）。
pub fn fetch_torrent(url: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let agent = crate::sites::agent_for(url);
    let resp = agent.get(url).call().map_err(|e| format!("種子檔下載失敗：{e}"))?;
    let mut buf = Vec::new();
    resp.into_reader()
        .take(MAX_TORRENT_FILE + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("種子檔下載失敗：{e}"))?;
    if buf.len() as u64 > MAX_TORRENT_FILE {
        return Err("這個檔案太大，不是種子檔".into());
    }
    if !buf.starts_with(b"d") {
        return Err("下載到的不是種子檔（可能要先登入那個網站）".into());
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnet_peer_hints_are_read() {
        let m = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=x&x.pe=127.0.0.1:6881&x.pe=%5B%3A%3A1%5D%3A7000&x.pe=host.example:1";
        let p = magnet_peers(m);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0], "127.0.0.1:6881".parse().unwrap());
        assert_eq!(p[1], "[::1]:7000".parse().unwrap());
        assert!(magnet_peers("magnet:?xt=urn:btih:00").is_empty());
    }

    #[test]
    fn rates_fit_librqbit() {
        assert_eq!(bps(0), None);
        assert_eq!(bps(1000).map(|v| v.get()), Some(1000));
        assert_eq!(bps(u64::MAX).map(|v| v.get()), Some(u32::MAX));
    }
}
