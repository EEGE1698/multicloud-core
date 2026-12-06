//! BT：不連外網，在本機開一個做種的工作階段，再用程式的 BT 模組從它那裡下載（種子檔與磁力連結兩種）。

use librqbit::spawn_utils::BlockingSpawner;
use librqbit::{create_torrent, AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session, SessionOptions};
use mcm_app::bt::{Bt, BtConfig, Source};
use mcm_app::events::EventBus;
use mcm_app::jobs::{JobManager, JobMeta, JobState};
use serde_json::json;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

struct Seeder {
    rt: tokio::runtime::Runtime,
    session: Arc<Session>,
}

impl Seeder {
    fn new(dir: &Path) -> Seeder {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let session = rt
            .block_on(Session::new_with_opts(
                dir.to_path_buf(),
                SessionOptions {
                    dht: None,
                    disable_trackers: true,
                    disable_local_service_discovery: true,
                    ipv4_only: true,
                    listen: Some(ListenerOptions {
                        listen_addr: "127.0.0.1:0".parse().unwrap(),
                        ipv4_only: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ))
            .unwrap();
        Seeder { rt, session }
    }

    /// 為 `path` 做種子並開始做種；回傳（種子檔內容，info hash）。
    fn seed(&self, path: &Path) -> (Vec<u8>, String) {
        let spawner = self.rt.block_on(async { BlockingSpawner::new(2) });
        let created = self
            .rt
            .block_on(create_torrent(
                path,
                CreateTorrentOptions {
                    name: None,
                    trackers: vec![],
                    piece_length: Some(32 * 1024),
                },
                &spawner,
            ))
            .unwrap();
        let bytes = created.as_bytes().unwrap().to_vec();
        let hash = created.info_hash().as_string();
        let out = created.output_folder.to_string_lossy().into_owned();
        let s = self.session.clone();
        let b2 = bytes.clone();
        let h = self
            .rt
            .block_on(async move {
                s.add_torrent(
                    AddTorrent::from_bytes(b2),
                    Some(AddTorrentOptions {
                        overwrite: true,
                        output_folder: Some(out),
                        disable_trackers: true,
                        ..Default::default()
                    }),
                )
                .await
            })
            .unwrap()
            .into_handle()
            .unwrap();
        // 等它檢查完、開始做種
        for _ in 0..200 {
            if h.stats().finished {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(h.stats().finished, "做種的那邊沒有準備好");
        (bytes, hash)
    }

    fn addr(&self) -> SocketAddr {
        self.session.listen_addr().unwrap()
    }
}

fn data(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

fn leecher(dir: &Path) -> Arc<Bt> {
    Arc::new(Bt::new(
        dir.to_path_buf(),
        BtConfig {
            dht: false,
            lsd: false,
            trackers: false,
            listen: Some("127.0.0.1:0".parse().unwrap()),
        },
    ))
}

fn run_job(jobs: &JobManager, f: impl FnOnce(&mcm_app::jobs::JobCtx) -> Result<Option<serde_json::Value>, String> + Send + 'static) -> mcm_app::jobs::JobView {
    let id = jobs.submit(
        JobMeta {
            kind: "download".into(),
            title: "bt".into(),
            from: None,
            to: None,
            items: 1,
            retryable: false,
        },
        Box::new(f),
    );
    let v = jobs.wait(id, Duration::from_secs(120)).expect("工作沒有結束");
    v
}

#[test]
fn torrent_and_magnet_download_from_a_local_seeder() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    // 多個檔案（含子資料夾、中文檔名）＋單一檔案
    let pack = src.join("合集");
    std::fs::create_dir_all(pack.join("sub")).unwrap();
    std::fs::write(pack.join("a.bin"), data(300_000, 1)).unwrap();
    std::fs::write(pack.join("sub/影片.mp4"), data(123_457, 2)).unwrap();
    std::fs::write(pack.join("小.txt"), b"hello").unwrap();
    let single = src.join("one.iso");
    std::fs::write(&single, data(200_001, 3)).unwrap();

    let seeder = Seeder::new(&tmp.path().join("seed-state"));
    let (multi_torrent, _) = seeder.seed(&pack);
    let (_, single_hash) = seeder.seed(&single);
    let peer = seeder.addr();

    let bt = leecher(&tmp.path().join("bt-state"));
    let jobs = JobManager::new(EventBus::new(), 2);

    // 1) 種子檔（多個檔案）：保留原本的資料夾
    let out1 = tmp.path().join("work1");
    let (b, o) = (bt.clone(), out1.clone());
    let v = run_job(&jobs, move |ctx| {
        let meta = b.resolve(ctx, &Source::Torrent(multi_torrent), &[peer])?;
        assert!(meta.multi);
        assert_eq!(meta.name, "合集");
        assert_eq!(meta.files.len(), 3);
        let dir = o.join(&meta.name);
        b.download(ctx, &meta, &dir, &[peer])?;
        Ok(Some(json!({"total": meta.total})))
    });
    assert_eq!(v.state, JobState::Done, "{:?}", v.errors);
    assert_eq!(v.bytes_done, 300_000 + 123_457 + 5);
    assert_eq!(std::fs::read(out1.join("合集/a.bin")).unwrap(), data(300_000, 1));
    assert_eq!(std::fs::read(out1.join("合集/sub/影片.mp4")).unwrap(), data(123_457, 2));
    assert_eq!(std::fs::read(out1.join("合集/小.txt")).unwrap(), b"hello");

    // 2) 磁力連結（單一檔案）：資訊從做種的那邊拿（磁力裡附 x.pe）
    let magnet = format!("magnet:?xt=urn:btih:{single_hash}&dn=one.iso&x.pe={peer}");
    let hints = mcm_app::bt::magnet_peers(&magnet);
    assert_eq!(hints, vec![peer]);
    let out2 = tmp.path().join("work2");
    let (b, o) = (bt.clone(), out2.clone());
    let v = run_job(&jobs, move |ctx| {
        let meta = b.resolve(ctx, &Source::Magnet(magnet), &hints)?;
        assert!(!meta.multi);
        b.download(ctx, &meta, &o, &hints)?;
        Ok(None)
    });
    assert_eq!(v.state, JobState::Done, "{:?}", v.errors);
    assert_eq!(std::fs::read(out2.join("one.iso")).unwrap(), data(200_001, 3));

    // 3) 同一個種子再下載一次到同一個資料夾：已經有的部分檢查過就算完成（接著下載的情況）
    let (b, o) = (bt.clone(), out2.clone());
    let single_bytes = std::fs::read(tmp.path().join("work2/one.iso")).unwrap();
    assert_eq!(single_bytes.len(), 200_001);
    let magnet2 = format!("magnet:?xt=urn:btih:{single_hash}");
    let v = run_job(&jobs, move |ctx| {
        let meta = b.resolve(ctx, &Source::Magnet(magnet2), &[peer])?;
        b.download(ctx, &meta, &o, &[peer])?;
        Ok(None)
    });
    assert_eq!(v.state, JobState::Done, "{:?}", v.errors);
    assert!(!out2.join("one (2).iso").exists());

    // 4) 找不到資訊的磁力（唯一的來源接了連線卻不回應）：取消要能停下來
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_addr = silent.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for c in silent.incoming().flatten() {
            held.push(c);
        }
    });
    let lonely = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string();
    let b = bt.clone();
    let id = jobs.submit(
        JobMeta {
            kind: "download".into(),
            title: "lonely".into(),
            from: None,
            to: None,
            items: 1,
            retryable: false,
        },
        Box::new(move |ctx| {
            b.resolve(ctx, &Source::Magnet(lonely), &[silent_addr])?;
            Ok(None)
        }),
    );
    std::thread::sleep(Duration::from_millis(800));
    jobs.cancel(id);
    let v = jobs.wait(id, Duration::from_secs(20)).expect("取消後沒有停下來");
    assert_eq!(v.state, JobState::Cancelled, "{:?} {:?}", v.message, v.errors);

    bt.stop();
    let _: PathBuf = out1;
}
