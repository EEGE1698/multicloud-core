//! mcm 視窗版：Tauri 2 視窗＋系統匣，介面在 `ui/`，所有動作都交給 `mcm_app::App::call`
//! （跟測試用的 HTTP 橋同一個入口）。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use mcm_app::{ApiError, App, AppOptions};
use serde_json::Value;
use std::time::Duration;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tauri_plugin_notification::NotificationExt;

/// 介面呼叫的唯一指令：`invoke('api', { cmd, args })`。在背景執行緒跑，不會卡住視窗。
#[tauri::command]
async fn api(state: tauri::State<'_, App>, cmd: String, args: Value) -> Result<Value, ApiError> {
    let app = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || app.call(&cmd, args))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
}

fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn main() {
    // `--tray`：登入 Windows 時自動啟動用，只開在系統匣、不跳出視窗（排程照跑）。
    let tray_only = std::env::args().any(|a| a == "--tray");
    let core = match App::new(AppOptions::default_paths()) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mcm 啟動失敗：{e}");
            std::process::exit(1);
        }
    };
    let for_setup = core.clone();
    let for_close = core.clone();
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .manage(core.clone())
        .invoke_handler(tauri::generate_handler![api])
        .setup(move |app| {
            // 核心的事件（進度、同步結果…）原封不動推給介面。
            let handle = app.handle().clone();
            for_setup.events().add_sink(move |name, payload| {
                let _ = handle.emit(name, payload.clone());
                // 自動同步跑完：系統通知（視窗沒開也看得到）。
                if name == "notify" {
                    let title = payload["title"].as_str().unwrap_or("mcm");
                    let body = payload["body"].as_str().unwrap_or("");
                    let _ = handle.notification().builder().title(title).body(body).show();
                }
            });
            if tray_only {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.hide();
                }
            }
            let show = MenuItem::with_id(app, "show", "顯示視窗", true, None::<&str>)?;
            let pause = MenuItem::with_id(app, "pause", "全部暫停", true, None::<&str>)?;
            let resume = MenuItem::with_id(app, "resume", "全部繼續", true, None::<&str>)?;
            let quit = MenuItem::with_id(
                app,
                "quit",
                "結束（進行中的工作會先安全停下）",
                true,
                None::<&str>,
            )?;
            let menu = Menu::with_items(app, &[&show, &pause, &resume, &quit])?;
            let jobs = for_setup.clone();
            let mut tray = TrayIconBuilder::with_id("main")
                .tooltip("mcm")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(move |app, ev| match ev.id().as_ref() {
                    "show" => show_main(app),
                    "pause" => jobs.jobs().pause_all(),
                    "resume" => jobs.jobs().resume_all(),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, ev| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = ev
                    {
                        show_main(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;
            Ok(())
        })
        .on_window_event(move |window, event| {
            // 還有工作在跑、或有排程要跑時關視窗：縮到系統匣繼續跑（設定裡可以關掉）。
            if let WindowEvent::CloseRequested { api, .. } = event {
                if (for_close.busy() || for_close.has_schedules()) && for_close.close_to_tray() {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("mcm 視窗啟動失敗");
    app.run(move |_handle, event| {
        if let RunEvent::Exit = event {
            // 取消還在跑的工作，讓它們收拾自己的暫存檔（最多等 5 秒）。
            core.shutdown(Duration::from_secs(5));
        }
    });
}
