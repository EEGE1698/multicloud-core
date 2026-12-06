//! 下載中心的指令：預覽、加入、重試、取消、移除、工具安裝、百度登入、PikPak 雲端解壓。

use super::{args, clean_remote_path, expand_input, ok, remote_place, stamp_now, App, JobSpec};
use crate::downloads::{self, Dest, DlTask, Env, Stage};
use crate::error::ApiError;
use crate::jobs::{JobCtx, JobMeta, JobState, Task};
use crate::loc::{display, fs_path, Loc};
use crate::remote;
use crate::settings::now_secs;
use crate::ytdlp::MediaOptions;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;

/// 「開始中」的記號：工作已經要送出、還不知道編號。
const STARTING: u64 = 0;
/// 多久清一次過期的下載暫存（秒）。
const SWEEP_EVERY: i64 = 600;

#[derive(Deserialize)]
struct DestArg {
    #[serde(default)]
    dest: Option<String>,
    /// 你的百度網盤裡的資料夾（經 BaiduPCS-Go）。
    #[serde(default)]
    baidu: Option<String>,
}

fn short_url(u: &str) -> String {
    let s: String = u.chars().take(80).collect();
    if s.len() < u.len() {
        format!("{s}…")
    } else {
        s
    }
}

impl App {
    fn emit_task(&self, t: &DlTask) {
        self.core.events.emit("downloads", json!({ "tasks": [t.view()] }));
    }

    /// 目的地：百度、雲端帳號、或本機資料夾（不存在的話開始下載時才建）。空白＝設定裡的下載資料夾。
    fn dl_dest(&self, d: &DestArg) -> Result<Dest, ApiError> {
        if let Some(p) = d.baidu.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            let p = format!("/{}", clean_remote_path(p));
            return Ok(Dest::Baidu { path: p });
        }
        let raw = d.dest.as_deref().map(str::trim).unwrap_or("");
        let raw = if raw.is_empty() { self.core.settings.get().download_folder() } else { raw.to_string() };
        if let Some(l) = remote_place(&self.core, &raw) {
            return Ok(Dest::Place { loc: l });
        }
        let p = expand_input(&raw);
        if p.is_empty() || !fs_path(&p).is_absolute() {
            return Err(ApiError::bad_args(format!("目的地要是完整的資料夾路徑或「帳號:路徑」：{raw}")));
        }
        if fs_path(&p).is_file() {
            return Err(ApiError::bad_args(format!("目的地是檔案，不是資料夾：{p}")));
        }
        Ok(Dest::Place { loc: Loc::local(p) })
    }

    fn dest_kind(&self, dest: &Dest) -> Option<String> {
        match dest {
            Dest::Place { loc: Loc::Remote { remote, .. } } => self.core.accounts.get(&self.core.rclone, remote).map(|a| a.kind),
            _ => None,
        }
    }

    fn baidu_ready(&self) -> bool {
        self.core.baidu.who_cached(&self.core.tools).is_some()
    }

    pub(super) fn dl_meta(&self, id: &str) -> Result<JobMeta, ApiError> {
        let t = self
            .core
            .downloads
            .get(id)
            .ok_or_else(|| ApiError::new("not_found", "找不到這個下載任務"))?;
        Ok(JobMeta {
            kind: "download".into(),
            title: format!("下載「{}」", t.name()),
            from: Some(short_url(&t.url)),
            to: Some(t.dest.display()),
            items: 1,
            retryable: true,
        })
    }

    /// 送出工作前先占住這個任務（同一個任務不會同時跑兩個）。
    pub(super) fn dl_claim(&self, id: &str) -> Result<(), ApiError> {
        let mut busy = false;
        let found = self.core.downloads.update(id, |t| {
            if t.job.is_some() {
                busy = true;
            } else {
                t.job = Some(STARTING);
                t.stage = Stage::Queued;
                t.message = None;
            }
        });
        match found {
            None => Err(ApiError::new("not_found", "找不到這個下載任務")),
            Some(_) if busy => Err(ApiError::new("busy", "這個任務已經在進行中")),
            Some(t) => {
                self.emit_task(&t);
                Ok(())
            }
        }
    }

    /// 工作送出了：記下編號（工作已經自己記過、或已經結束就不動）。
    pub(super) fn dl_claimed(&self, id: &str, job: u64) {
        if let Some(t) = self.core.downloads.update(id, |t| {
            if t.job == Some(STARTING) {
                t.job = Some(job);
            }
        }) {
            self.emit_task(&t);
        }
    }

    /// 工作已經結束、任務卻還掛著它（被取消時還在排隊沒跑到、或程式出錯）：把任務收尾。
    fn dl_reconcile(&self) {
        let core = &self.core;
        for t in core.downloads.list() {
            let Some(j) = t.job.filter(|j| *j != STARTING) else { continue };
            let view = core.jobs.get(j);
            if view.as_ref().is_some_and(|v| !v.state.finished()) {
                continue;
            }
            let cancelled = view.as_ref().is_some_and(|v| v.state == JobState::Cancelled);
            let msg = view.and_then(|v| v.message);
            if let Some(t) = core.downloads.update(&t.id, |t| {
                if t.job != Some(j) {
                    return;
                }
                t.job = None;
                if !t.stage.finished() {
                    t.stage = if cancelled { Stage::Cancelled } else { Stage::Failed };
                    t.finished = Some(now_secs());
                    if !cancelled {
                        t.message = msg.clone().or_else(|| Some("工作意外結束".into()));
                    }
                }
            }) {
                self.emit_task(&t);
            }
        }
    }

    /// 有空位就開始排隊中的任務（先加的先做）。
    pub fn dl_pump(&self) {
        let core = &self.core;
        if core.quitting.load(Ordering::Acquire) || core.jobs.is_shut_down() {
            return;
        }
        let _g = core.dl_pump.lock().unwrap_or_else(|e| e.into_inner());
        self.dl_reconcile();
        let max = core.settings.get().dl_concurrent;
        let mut active = core.downloads.active();
        for id in core.downloads.queued() {
            if active >= max {
                break;
            }
            if self.start(JobSpec::Download { task: id }).is_ok() {
                active += 1;
            }
        }
    }

    /// 排程每次推進：每 10 分鐘清一次過期的下載暫存。
    pub(super) fn dl_tick(&self, now: i64) {
        let core = &self.core;
        {
            let mut last = core.dl_swept.lock().unwrap_or_else(|e| e.into_inner());
            if now - *last < SWEEP_EVERY {
                return;
            }
            *last = now;
        }
        let hours = core.settings.get().dl_cache_hours;
        for id in downloads::sweep_cache(&core.downloads, &core.dl_cache, hours, now) {
            if let Some(t) = core.downloads.get(&id) {
                self.emit_task(&t);
            }
        }
    }

    /// 背景工作：跑一個下載任務。
    pub(super) fn dl_run(&self, ctx: &JobCtx, id: &str, stamp: &str, workers: usize) -> Result<Option<Value>, String> {
        let core = &self.core;
        let Some(t) = core.downloads.update(id, |t| {
            t.job = Some(ctx.id());
            t.stage = Stage::Queued;
            t.message = None;
            t.finished = None;
        }) else {
            return Err("找不到這個下載任務（可能已經從清單移除）".into());
        };
        self.emit_task(&t);
        let s = core.settings.get();
        let env = Env {
            rc: &core.rclone,
            tools: &core.tools,
            bt: &core.bt,
            baidu: &core.baidu,
            cache_root: &core.dl_cache,
            down_rate: s.down_bps(),
            workers,
            stamp: stamp.to_string(),
        };
        let set = |stage: Stage| {
            if let Some(t) = core.downloads.update(id, |t| t.stage = stage) {
                self.emit_task(&t);
            }
        };
        let r = downloads::run_task(&env, ctx, &t, &set);
        let now = now_secs();
        let quitting = core.quitting.load(Ordering::Acquire);
        let cancelled = ctx.is_cancelled();
        let bytes_seen = ctx.bytes_done();
        let updated = core.downloads.update(id, |t| {
            t.job = None;
            match &r {
                Ok(o) => {
                    t.stage = Stage::Done;
                    t.finished = Some(now);
                    if o.title.is_some() {
                        t.title = o.title.clone();
                    }
                    t.files = o.files.clone();
                    t.bytes = o.bytes;
                    t.message = o.note.clone();
                    t.cache = o.cache.clone();
                }
                // 結束程式時被停下：下次開啟接著做。
                Err(_) if quitting => {
                    t.stage = Stage::Queued;
                }
                Err(_) if cancelled => {
                    t.stage = Stage::Cancelled;
                    t.finished = Some(now);
                    t.message = None;
                }
                Err(e) => {
                    t.stage = Stage::Failed;
                    t.finished = Some(now);
                    t.message = Some(e.clone());
                    t.bytes = t.bytes.max(bytes_seen);
                }
            }
        });
        if let Some(t) = &updated {
            // 暫存保留 0 小時：驗證完就清掉。
            if t.stage == Stage::Done && t.cache.is_some() && s.dl_cache_hours == 0 {
                downloads::clean_work(t, &core.dl_cache);
                core.downloads.update(id, |x| x.cache = None);
            }
            self.emit_task(t);
            if !quitting {
                self.dl_notify(t, s.notify.as_str());
            }
            if t.stage == Stage::Done {
                core.events.emit("fs_changed", json!({}));
            }
        }
        if !quitting {
            self.dl_pump();
        }
        r.map(|o| Some(json!({ "task": id, "files": o.files, "note": o.note })))
    }

    fn dl_notify(&self, t: &DlTask, pref: &str) {
        let name = t.name();
        let (title, level) = match t.stage {
            Stage::Done if pref == "always" => ("下載完成", "ok"),
            Stage::Failed if pref != "never" => ("下載失敗", "warn"),
            _ => return,
        };
        let body = match t.stage {
            Stage::Failed => format!("{name}：{}", t.message.clone().unwrap_or_default()),
            _ => format!("{name} → {}", t.dest.display()),
        };
        self.core.events.emit("notify", json!({ "title": title, "body": body, "level": level }));
    }

    fn tool_job(&self, id: String) -> Result<Value, ApiError> {
        let spec = crate::tools::spec(&id).ok_or_else(|| ApiError::bad_args(format!("不認得的工具：{id}")))?;
        let core = self.core.clone();
        let label = spec.label;
        let task: Task = Box::new(move |ctx| {
            ctx.set_message(&format!("下載 {label}（官方 GitHub 發行頁）…"));
            let token = ctx.cancel_token();
            let mut last = 0u64;
            let mut sized = false;
            let r = core.tools.install(
                &id,
                &mut |got, total| {
                    if let (Some(t), false) = (total, sized) {
                        ctx.set_totals(1, t);
                        sized = true;
                    }
                    if got > last {
                        ctx.add_bytes(got - last);
                        last = got;
                    }
                },
                &|| token.is_cancelled(),
            );
            core.events.emit("tools", json!({}));
            r.map(|(ver, path)| {
                ctx.set_message(&format!("已安裝 {label} {ver}"));
                Some(json!({ "version": ver, "path": display(&path) }))
            })
        });
        let job = self.core.jobs.submit_urgent(
            JobMeta {
                kind: "tool".into(),
                title: format!("安裝 {label}"),
                from: Some(format!("github.com/{}", spec.repo)),
                to: None,
                items: 1,
                retryable: false,
            },
            task,
        );
        ok(json!({ "id": job }))
    }

    /// 下載中心的指令；不是這裡的回傳 `None`。
    pub(super) fn dl_call(&self, cmd: &str, a: Value) -> Option<Result<Value, ApiError>> {
        Some(self.dl_call_inner(cmd, a))
    }

    fn dl_call_inner(&self, cmd: &str, a: Value) -> Result<Value, ApiError> {
        let core = &self.core;
        match cmd {
            "dl_list" => {
                self.dl_reconcile();
                let s = core.settings.get();
                ok(json!({
                    "tasks": core.downloads.list().iter().map(DlTask::view).collect::<Vec<_>>(),
                    "defaults": {
                        "dest": s.download_folder(),
                        "media": s.media_defaults(),
                        "concurrent": s.dl_concurrent,
                        "cache_hours": s.dl_cache_hours,
                    },
                }))
            }
            "dl_preview" | "dl_add" => {
                #[derive(Deserialize)]
                struct A {
                    text: String,
                    #[serde(default)]
                    password: Option<String>,
                    #[serde(flatten)]
                    dest: DestArg,
                    #[serde(default)]
                    media: Option<MediaOptions>,
                }
                let A { text, password, dest, media } = args(a)?;
                if text.lines().filter(|l| !l.trim().is_empty()).count() > 1000 {
                    return Err(ApiError::bad_args("一次最多 1000 行，請分批加入"));
                }
                let dest = self.dl_dest(&dest)?;
                let kind = self.dest_kind(&dest);
                let needs_baidu = matches!(dest, Dest::Baidu { .. }) || text.contains("baidu.com");
                let baidu_ok = needs_baidu && self.baidu_ready();
                let items = downloads::preview(&text, password.as_deref(), &dest, kind.as_deref(), baidu_ok);
                if cmd == "dl_preview" {
                    return ok(json!({ "items": items, "dest": dest, "dest_text": dest.display() }));
                }
                let media = media.unwrap_or_else(|| core.settings.get().media_defaults());
                let now = now_secs();
                let mut added = Vec::new();
                let mut skipped = Vec::new();
                for p in items {
                    let Some(route) = p.route.filter(|_| p.problem.is_none()) else {
                        skipped.push(p);
                        continue;
                    };
                    added.push(DlTask {
                        id: core.downloads.new_id(),
                        url: p.url.clone(),
                        password: p.password.clone(),
                        kind: p.kind,
                        route,
                        dest: dest.clone(),
                        media: media.clone(),
                        stage: Stage::Queued,
                        title: None,
                        files: Vec::new(),
                        message: p.note.clone(),
                        created: now,
                        finished: None,
                        bytes: 0,
                        cache: None,
                        job: None,
                    });
                }
                if added.is_empty() && skipped.is_empty() {
                    return Err(ApiError::bad_args("沒有找到連結（一行一個；百度提取碼可以寫在同一行）"));
                }
                core.downloads.add(added.clone());
                core.events.emit(
                    "downloads",
                    json!({ "tasks": added.iter().map(DlTask::view).collect::<Vec<_>>() }),
                );
                self.dl_pump();
                ok(json!({
                    "added": added.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
                    "skipped": skipped,
                }))
            }
            "dl_retry" => {
                #[derive(Deserialize)]
                struct A {
                    id: String,
                }
                let A { id } = args(a)?;
                let t = core
                    .downloads
                    .get(&id)
                    .ok_or_else(|| ApiError::new("not_found", "找不到這個下載任務"))?;
                if t.job.is_some() {
                    return Err(ApiError::new("busy", "這個任務已經在進行中"));
                }
                if t.stage == Stage::Done {
                    return Err(ApiError::bad_args("這個任務已經完成了；要再下載一次請重新加入連結"));
                }
                if let Some(t) = core.downloads.update(&id, |t| {
                    t.stage = Stage::Queued;
                    t.message = None;
                    t.finished = None;
                }) {
                    self.emit_task(&t);
                }
                self.dl_pump();
                ok(json!({}))
            }
            "dl_cancel" => {
                #[derive(Deserialize)]
                struct A {
                    id: String,
                }
                let A { id } = args(a)?;
                let t = core
                    .downloads
                    .get(&id)
                    .ok_or_else(|| ApiError::new("not_found", "找不到這個下載任務"))?;
                match t.job {
                    Some(j) if j != STARTING => {
                        core.jobs.cancel(j);
                        // 還在排隊沒跑到的工作被取消就不會跑：直接收尾。
                        self.dl_reconcile();
                    }
                    Some(_) => return Err(ApiError::new("busy", "正在開始，等一下再取消")),
                    None if t.stage.finished() => {}
                    None => {
                        if let Some(t) = core.downloads.update(&id, |t| {
                            t.stage = Stage::Cancelled;
                            t.finished = Some(now_secs());
                        }) {
                            self.emit_task(&t);
                        }
                    }
                }
                ok(json!({}))
            }
            "dl_remove" => {
                #[derive(Deserialize)]
                struct A {
                    ids: Vec<String>,
                }
                let A { ids } = args(a)?;
                let mut removed = Vec::new();
                for id in ids {
                    let Some(t) = core.downloads.get(&id) else { continue };
                    if t.job.is_some() {
                        return Err(ApiError::new("busy", "進行中的任務要先取消才能移除"));
                    }
                    // 沒做完的：工作資料夾裡只有下載到一半的東西，一起清掉；做完的：只清暫存（檔案已經在目的地）。
                    downloads::clean_work(&t, &core.dl_cache);
                    core.downloads.remove(&id);
                    removed.push(id);
                }
                core.events.emit("downloads", json!({ "removed": removed }));
                ok(json!({ "removed": removed }))
            }
            "dl_clear_done" => {
                let ids: Vec<String> = core
                    .downloads
                    .list()
                    .into_iter()
                    .filter(|t| t.stage == Stage::Done && t.job.is_none())
                    .map(|t| t.id)
                    .collect();
                self.dl_call_inner("dl_remove", json!({ "ids": ids }))
            }
            "dl_bookmark_sources" => ok(json!({
                "sources": crate::bookmarks::sources()
                    .into_iter()
                    .map(|(label, p)| json!({ "label": label, "path": display(&p) }))
                    .collect::<Vec<_>>(),
            })),
            "dl_bookmarks" => {
                #[derive(Deserialize)]
                struct A {
                    path: String,
                }
                let A { path } = args(a)?;
                let p = fs_path(&expand_input(&path));
                let list = crate::bookmarks::read(&p).map_err(|m| ApiError::new("bad_file", m))?;
                ok(crate::bookmarks::preview(list))
            }
            "tools" => ok(json!({ "tools": core.tools.status(), "dir": display(core.tools.dir()) })),
            "tool_install" => {
                #[derive(Deserialize)]
                struct A {
                    id: String,
                }
                let A { id } = args(a)?;
                self.tool_job(id)
            }
            "baidu_status" => {
                let installed = core.tools.find("baidupcs").is_some();
                let user = if installed { core.baidu.who_cached(&core.tools) } else { None };
                ok(json!({ "installed": installed, "user": user }))
            }
            "baidu_login" => {
                #[derive(Deserialize)]
                struct A {
                    bduss: String,
                    #[serde(default)]
                    stoken: String,
                }
                let A { bduss, stoken } = args(a)?;
                if core.tools.find("baidupcs").is_none() {
                    return Err(ApiError::new("no_tool", "先在「工具」安裝 BaiduPCS-Go"));
                }
                let c2 = core.clone();
                let task: Task = Box::new(move |ctx| {
                    ctx.set_message("用你的百度 Cookie 登入…");
                    let r = c2.baidu.login(&c2.tools, &bduss, &stoken);
                    c2.events.emit("baidu", json!({}));
                    r.map(|u| Some(json!({ "user": u })))
                });
                let id = core.jobs.submit_urgent(
                    JobMeta {
                        kind: "login".into(),
                        title: "登入百度網盤".into(),
                        from: None,
                        to: None,
                        items: 1,
                        retryable: false,
                    },
                    task,
                );
                ok(json!({ "id": id }))
            }
            "pikpak_decompress" => {
                #[derive(Deserialize)]
                struct A {
                    loc: Loc,
                    #[serde(default)]
                    password: Option<String>,
                }
                let A { loc, password } = args(a)?;
                let Loc::Remote { remote: rem, path } = loc else {
                    return Err(ApiError::bad_args("只有 PikPak 上的壓縮檔可以雲端解壓"));
                };
                if core.accounts.get(&core.rclone, &rem).map(|a| a.kind) != Some("pikpak".into()) {
                    return Err(ApiError::bad_args("雲端解壓只有 PikPak 有"));
                }
                let path = clean_remote_path(&path);
                let mut opt = serde_json::Map::new();
                if let Some(p) = password.filter(|p| !p.is_empty()) {
                    opt.insert("password".into(), json!(p));
                }
                let v = core.rclone.rc(
                    "backend/command",
                    json!({
                        "command": "decompress",
                        "fs": remote::fs_at(&rem, remote::parent_of(&path)),
                        "arg": [remote::name_of(&path)],
                        "opt": opt,
                    }),
                )?;
                core.events.emit("fs_changed", json!({}));
                ok(json!({ "result": v["result"].clone(), "stamp": stamp_now() }))
            }
            other => Err(ApiError::new("unknown_command", format!("不認得的指令：{other}"))),
        }
    }
}
