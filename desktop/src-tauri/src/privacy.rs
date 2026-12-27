//! 隐私屏的开关和收尾（遮罩本身见 ppdesk-privacy）。整台电脑只有一层遮罩，多个会话共用。
//!
//! - 只有本机用户能在设置里允许（默认关）：否则骗子远程后可以遮住屏幕操作，机主看不见也拦不住；
//! - 开着隐私屏的会话结束（断开、断网超时、出错、退出程序）时先锁屏、再撤遮罩，不露出桌面；
//! - 控制端自己关掉时直接撤，不锁屏。
//!
//! 开关和收尾都要等系统（建窗口、锁屏），一律在独立线程做，不能占主线程，也不能持 Core 的锁。

use ppdesk_core::i18n::pick;
use ppdesk_core::Core;
use ppdesk_privacy::{Event, Look, Shield};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use tauri::{AppHandle, Manager};

#[derive(Default)]
struct Inner {
    shield: Option<Shield>,
    /// 开了隐私屏的会话
    owners: HashSet<String>,
    /// 第几次开启：旧遮罩迟到的事件不处理
    gen: u64,
}

#[derive(Default)]
pub struct PrivacyMgr(Mutex<Inner>);

/// 屏保画面。背景由控制端选；底部两行（谁在用、怎么退出）始终显示，对方换不掉
fn look(app: &AppHandle, saver: &str, image: Vec<u8>) -> Look {
    let detail = if cfg!(windows) {
        pick("键盘和鼠标已停用，按 Ctrl+Alt+P 可结束远程并锁屏", "Keyboard and mouse are off. Press Ctrl+Alt+P to end the session and lock")
    } else {
        pick(
            "键盘和鼠标已停用，按 Control+Option+P 可结束远程并锁屏",
            "Keyboard and mouse are off. Press Control+Option+P to end the session and lock",
        )
    };
    let jpeg = match saver {
        "custom" => image,
        "black" => vec![],
        _ => {
            let name = if ["hills", "dunes", "clouds", "busy"].contains(&saver) { saver } else { "lake" };
            app.asset_resolver().get(format!("assets/privacy/{name}.jpg")).map(|a| a.bytes).unwrap_or_default()
        }
    };
    let headline =
        if saver == "busy" { pick("正在远程工作，请勿触碰电脑", "Working remotely. Please don't touch") } else { "" };
    Look {
        title: pick("PPDesk 正在远程使用这台电脑", "PPDesk is using this computer remotely").into(),
        detail: detail.into(),
        headline: headline.into(),
        en: pick("", "en") == "en",
        jpeg,
    }
}

fn spawn(f: impl FnOnce() + Send + 'static) {
    let _ = std::thread::Builder::new().name("ppdesk-privacy-ctl".into()).spawn(f);
}

fn state(on: bool, reason: &str) -> Value {
    json!({"t": "privacy-state", "on": on, "reason": reason})
}

fn broadcast(app: &AppHandle, on: bool, reason: &str) {
    // mac：抓屏过滤器要按新的遮罩窗口编号重建，否则对方看到的是黑屏
    app.state::<crate::host::HostManager>().privacy_all(state(on, reason), cfg!(target_os = "macos"));
}

impl PrivacyMgr {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 会话刚连上时告诉控制端：系统支不支持、本机用户允不允许、现在开没开
    pub fn caps(&self, core: &Core) -> Value {
        json!({
            "t": "privacy-caps",
            "support": ppdesk_privacy::supported(),
            "allowed": core.with(|a| a.sm.store.data.allow_privacy),
            "on": self.lock().shield.is_some(),
        })
    }

    /// 控制端点了开关，或开着时换了屏保
    pub fn request(app: &AppHandle, conn_id: &str, on: bool, saver: &str, image: Vec<u8>) {
        let (app, conn_id, saver) = (app.clone(), conn_id.to_string(), saver.to_string());
        spawn(move || {
            let mgr = app.state::<PrivacyMgr>();
            let mut g = mgr.lock();
            let hosts = app.state::<crate::host::HostManager>();
            if on {
                if let Err(code) = mgr.turn_on(&app, &mut g, &conn_id, look(&app, &saver, image)) {
                    log::warn!("[privacy] 没有开启：{code}");
                    hosts.privacy_one(&conn_id, state(g.shield.is_some(), code));
                    return;
                }
                log::info!("[privacy] 已开启 {conn_id}");
                broadcast(&app, true, "");
            } else {
                g.owners.remove(&conn_id);
                if !g.owners.is_empty() {
                    return hosts.privacy_one(&conn_id, state(true, "in-use"));
                }
                Self::take_down(&mut g);
                log::info!("[privacy] 控制端关闭 {conn_id}");
                broadcast(&app, false, "");
            }
        });
    }

    fn turn_on(&self, app: &AppHandle, g: &mut Inner, conn_id: &str, look: Look) -> Result<(), &'static str> {
        if !app.state::<Core>().with(|a| a.sm.store.data.allow_privacy) {
            return Err("not-allowed");
        }
        if ppdesk_privacy::screen_locked() {
            return Err("locked");
        }
        // 会话可能在排队期间已经结束：这时开了就没人来撤
        if !app.state::<crate::host::HostManager>().has(conn_id) {
            return Err("failed");
        }
        if let Some(s) = &g.shield {
            s.set_look(look);
            ppdesk_media::set_excluded_windows(s.window_ids());
        } else {
            g.gen += 1;
            let gen = g.gen;
            let (main, ev) = (app.clone(), app.clone());
            let shield = Shield::start(
                look,
                Arc::new(move |f| {
                    let _ = main.run_on_main_thread(f);
                }),
                Arc::new(move |e| Self::on_event(&ev, gen, e)),
            )
            .map_err(|e| {
                log::warn!("[privacy] 遮屏失败 {e:?}");
                e.code()
            })?;
            ppdesk_media::set_excluded_windows(shield.window_ids());
            g.shield = Some(shield);
        }
        g.owners.insert(conn_id.into());
        Ok(())
    }

    fn take_down(g: &mut Inner) {
        g.owners.clear();
        g.shield = None;
        ppdesk_media::set_excluded_windows(vec![]);
    }

    /// 先锁屏再撤遮罩
    fn lock_and_take_down(g: &mut Inner) {
        if g.shield.is_none() {
            return;
        }
        if ppdesk_privacy::lock_screen() {
            log::info!("[privacy] 已锁屏，撤掉遮罩");
        } else {
            // 一直盖着会让本机用户没法用电脑，只能撤
            log::error!("[privacy] 锁屏失败，仍撤掉遮罩");
        }
        Self::take_down(g);
    }

    /// 会话结束（HostManager 已把它移除）
    pub fn ended(app: &AppHandle, conn_id: &str) {
        let (app, conn_id) = (app.clone(), conn_id.to_string());
        spawn(move || {
            let mgr = app.state::<PrivacyMgr>();
            let mut g = mgr.lock();
            if g.owners.remove(&conn_id) && g.owners.is_empty() {
                Self::lock_and_take_down(&mut g);
                broadcast(&app, false, "locked");
            }
        });
    }

    /// 退出程序前（阻塞）
    pub fn finish(app: &AppHandle) {
        Self::lock_and_take_down(&mut app.state::<PrivacyMgr>().lock());
    }

    /// 遮罩线程的回调：不能在这里撤遮罩（会等它自己）
    fn on_event(app: &AppHandle, gen: u64, e: Event) {
        let app = app.clone();
        spawn(move || {
            let mgr = app.state::<PrivacyMgr>();
            let mut g = mgr.lock();
            if g.gen != gen || g.shield.is_none() {
                return;
            }
            log::info!("[privacy] 事件 {e:?}");
            match e {
                Event::Rebuilt => {
                    ppdesk_media::set_excluded_windows(g.shield.as_ref().map(|s| s.window_ids()).unwrap_or_default());
                    broadcast(&app, true, "");
                }
                Event::Locked => {
                    Self::take_down(&mut g);
                    broadcast(&app, false, "locked");
                }
                Event::Lost => {
                    Self::lock_and_take_down(&mut g);
                    broadcast(&app, false, "lost");
                }
                Event::LocalExit => {
                    Self::lock_and_take_down(&mut g);
                    drop(g);
                    app.state::<Core>().with(|a| a.sm.overlay_disconnect("all"));
                }
            }
        });
    }
}
