//! Windows：主程序 ↔ 遮罩进程。
//!
//! 普通程序的置顶窗口盖不住开始菜单和通知。「锁屏后也能远程控制」的 SYSTEM 服务按需在用户会话里启动遮罩进程
//! （SYSTEM 身份、带 UIAccess，窗口层级最高；前台是管理员程序时也拦得住本地键鼠）。
//!
//! - 主程序置位 [`request_name`] 事件 → 服务启动遮罩进程 → 主程序连它的管道，发文字，之后每 100ms 一问一答。
//!   管道是同步句柄，同时读写会互相卡住，所以只用一问一答。
//! - 主程序发「撤掉」就直接撤；**管道断开（主程序崩溃、被结束）则先锁屏再撤**，不露出桌面。
//! - 本机用户按应急键时遮罩进程自己锁屏并撤掉，不依赖主程序。

use crate::win::{Cover, Scene};
use crate::{lock_screen, screen_locked, Event, Fail, Look, OnEvent, OnMain};
use std::fs::File;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};

/// 服务支持的隐私屏协议版本，装服务时写进注册表；改了管道格式就加 1
pub const SERVICE_PROTO: u32 = 1;
const MAX_TEXT: usize = 2048;
const MAX_SIDE: u32 = 4096;
const POLL: Duration = Duration::from_millis(100);

const ASK: u8 = b'p';
const OFF: u8 = b'x';
/// 换画面，后面跟一份画面内容
const LOOK: u8 = b'l';
const OK: u8 = 0;
const LOCAL_EXIT: u8 = 1;
const LOCKED: u8 = 2;
const LOST: u8 = 3;
const UNSUPPORTED: u8 = 0x80;
const FAILED: u8 = 0x81;

fn pipe_name(session: u32) -> String {
    format!(r"\\.\pipe\ppdesk-privacy-{session}")
}

/// 请服务启动遮罩进程的事件
pub fn request_name(session: u32) -> String {
    format!(r"Global\PPDeskPrivacy-{session}")
}

fn write_text(p: &mut File, s: &str) -> std::io::Result<()> {
    p.write_all(&(s.len() as u32).to_le_bytes())?;
    p.write_all(s.as_bytes())
}

/// 对端数据不可信：限长，必须是 UTF-8
fn read_text(p: &mut File) -> Option<String> {
    let mut n = [0; 4];
    p.read_exact(&mut n).ok()?;
    let n = u32::from_le_bytes(n) as usize;
    if n > MAX_TEXT {
        return None;
    }
    let mut b = vec![0; n];
    p.read_exact(&mut b).ok()?;
    String::from_utf8(b).ok()
}

/// 解码背景图。在主程序里做：图可能是控制端传来的，不能让 SYSTEM 进程去解码不可信的数据
fn scene(l: &Look) -> Scene {
    use zune_core::bytestream::ZCursor;
    use zune_core::colorspace::ColorSpace;
    use zune_core::options::DecoderOptions;
    let mut s = Scene { title: l.title.clone(), detail: l.detail.clone(), headline: l.headline.clone(), en: l.en, ..Default::default() };
    if l.jpeg.is_empty() {
        return s;
    }
    let o = DecoderOptions::default()
        .set_max_width(MAX_SIDE as usize)
        .set_max_height(MAX_SIDE as usize)
        .jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(&l.jpeg), o);
    match d.decode().map(|p| (p, d.dimensions())) {
        Ok((p, Some((w, h)))) if p.len() == w * h * 4 => (s.w, s.h, s.pixels) = (w as u32, h as u32, p),
        r => log::warn!("[privacy] 背景图解码失败，改用纯黑 {:?}", r.err()),
    }
    s
}

fn write_scene(p: &mut File, s: &Scene) -> std::io::Result<()> {
    write_text(p, &s.title)?;
    write_text(p, &s.detail)?;
    write_text(p, &s.headline)?;
    p.write_all(&[s.en as u8])?;
    p.write_all(&s.w.to_le_bytes())?;
    p.write_all(&s.h.to_le_bytes())?;
    p.write_all(&s.pixels)
}

fn read_scene(p: &mut File) -> Option<Scene> {
    let (title, detail, headline) = (read_text(p)?, read_text(p)?, read_text(p)?);
    let mut b = [0; 9];
    p.read_exact(&mut b).ok()?;
    let n = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let (w, h) = (n(1), n(5));
    if w > MAX_SIDE || h > MAX_SIDE {
        return None;
    }
    let mut pixels = vec![0; w as usize * h as usize * 4];
    p.read_exact(&mut pixels).ok()?;
    Some(Scene { title, detail, headline, en: b[0] != 0, w, h, pixels })
}

fn ask(p: &mut File, cmd: u8) -> std::io::Result<u8> {
    p.write_all(&[cmd])?;
    let mut r = [0];
    p.read_exact(&mut r)?;
    Ok(r[0])
}

// ------------------------------------------------------------------ 主程序

pub struct Shield {
    next: Arc<Mutex<Option<Look>>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn open(look: &Look) -> Result<File, Fail> {
    let session = ppdesk_lock::current_session().ok_or(Fail::Other("取不到会话编号".into()))?;
    let name = ppdesk_lock::wide(&request_name(session));
    // SAFETY: 事件由服务创建，打开后只置位
    unsafe {
        let h = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
        if h.is_null() {
            return Err(Fail::NoService);
        }
        SetEvent(h);
        CloseHandle(h);
    }
    let t = Instant::now();
    let mut p = loop {
        match ppdesk_lock::connect_pipe(&pipe_name(session)) {
            Ok(p) => break p,
            Err(e) if t.elapsed() > Duration::from_secs(6) => return Err(Fail::Other(format!("连不上遮罩进程：{e}"))),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    let io = |e: std::io::Error| Fail::Other(format!("遮罩进程没有响应：{e}"));
    write_scene(&mut p, &scene(look)).map_err(io)?;
    let mut r = [0];
    p.read_exact(&mut r).map_err(io)?;
    match r[0] {
        OK => Ok(p),
        UNSUPPORTED => Err(Fail::Unsupported),
        _ => Err(Fail::Other("遮罩进程没能遮住屏幕".into())),
    }
}

impl Shield {
    pub fn start(look: Look, _on_main: OnMain, on_event: OnEvent) -> Result<Shield, Fail> {
        if !crate::win::supported() {
            return Err(Fail::Unsupported);
        }
        let mut p = open(&look)?;
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let next = Arc::new(Mutex::new(None::<Look>));
        let n = next.clone();
        let thread = std::thread::Builder::new()
            .name("ppdesk-privacy".into())
            .spawn(move || {
                while !s.load(Ordering::Relaxed) {
                    let l = n.lock().unwrap_or_else(|e| e.into_inner()).take();
                    if let Some(l) = l {
                        let sc = scene(&l);
                        if p.write_all(&[LOOK]).and_then(|_| write_scene(&mut p, &sc)).is_err() {
                            return on_event(Event::Lost);
                        }
                    }
                    let e = match ask(&mut p, ASK) {
                        Ok(OK) => {
                            std::thread::sleep(POLL);
                            continue;
                        }
                        Ok(LOCAL_EXIT) => Event::LocalExit,
                        Ok(LOCKED) => Event::Locked,
                        _ => Event::Lost,
                    };
                    return on_event(e);
                }
                // 等它回话：撤完才回
                let _ = ask(&mut p, OFF);
            })
            .map_err(|e| Fail::Other(e.to_string()))?;
        Ok(Shield { next, stop, thread: Some(thread) })
    }

    /// 换画面，遮罩不撤
    pub fn set_look(&self, l: Look) {
        *self.next.lock().unwrap_or_else(|e| e.into_inner()) = Some(l);
    }

    /// Windows 由窗口自己的属性排除抓屏，不需要编号
    pub fn window_ids(&self) -> Vec<u32> {
        vec![]
    }
}

impl Drop for Shield {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ------------------------------------------------------------------ 遮罩进程（SYSTEM，用户会话的普通桌面）

/// 只服务一个连接，撤掉遮罩后返回
pub fn agent(session: u32, user_sid: &str) -> Result<(), String> {
    if ppdesk_lock::current_session() != Some(session) {
        return Err("遮罩进程不在目标会话里".into());
    }
    let (tx, rx) = mpsc::channel();
    let sid = user_sid.to_string();
    std::thread::spawn(move || tx.send(ppdesk_lock::accept_pipe(&pipe_name(session), &sid, true)));
    // 没人来连就退出，不常驻
    let mut p = rx.recv_timeout(Duration::from_secs(10)).map_err(|_| "没有等到主程序连接")??;
    let sc = read_scene(&mut p).ok_or("画面内容无效")?;
    let state = Arc::new(AtomicU8::new(OK));
    let s = state.clone();
    let on_event: OnEvent = Arc::new(move |e| {
        let v = match e {
            Event::LocalExit => LOCAL_EXIT,
            Event::Locked => LOCKED,
            Event::Lost => LOST,
            Event::Rebuilt => return,
        };
        s.store(v, Ordering::SeqCst);
    });
    let cover = match Cover::start(sc, on_event) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            let _ = p.write_all(&[if e == Fail::Unsupported { UNSUPPORTED } else { FAILED }]);
            return Err(format!("遮屏失败 {e:?}"));
        }
    };
    // 读管道会一直等，放到另一个线程：主程序卡住时应急键照样有效
    let (tx, rx) = mpsc::channel();
    let s = state.clone();
    let c = Arc::downgrade(&cover);
    std::thread::spawn(move || {
        let _ = p.write_all(&[OK]);
        let mut b = [0];
        while p.read_exact(&mut b).is_ok() {
            if b[0] == OFF {
                let _ = tx.send(p);
                return;
            }
            if b[0] == LOOK {
                let Some(sc) = read_scene(&mut p) else { return };
                if let Some(c) = c.upgrade() {
                    c.set_scene(sc);
                }
                continue;
            }
            if p.write_all(&[s.load(Ordering::SeqCst)]).is_err() {
                return;
            }
        }
    });
    let bye = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(p) => break Some(p),
            // 主程序没打招呼就断开了
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                lock_screen();
                break None;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if state.load(Ordering::SeqCst) != OK {
            lock_screen();
            // 让主程序读到原因再退出
            std::thread::sleep(POLL * 4);
            break None;
        }
    };
    drop(cover);
    if let Some(mut p) = bye {
        let _ = p.write_all(&[OK]);
        // 进程退出会丢掉还没读走的数据
        let _ = p.read(&mut [0]);
    }
    debug_assert!(state.load(Ordering::SeqCst) == OK || screen_locked());
    Ok(())
}
