//! macOS 遮罩和本地键鼠拦截。窗口在主线程建；事件监听和状态检查在独立线程的 run loop 里。

use crate::{Event, Fail, Held, OnEvent, OnMain, Texts};
use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSFont, NSScreen, NSTextAlignment, NSTextField, NSWindow, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

type Ref = *mut c_void;
type TapCallback = extern "C" fn(Ref, u32, Ref, *mut c_void) -> Ref;

const FIELD_KEYCODE: u32 = 9;
const FIELD_BUTTON: u32 = 3;
/// 发出事件的进程；硬件事件是 0
const FIELD_SOURCE_PID: u32 = 41;
const TAP_DISABLED_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_USER: u32 = 0xFFFF_FFFF;
const FLAG_CONTROL: u64 = 1 << 18;
const FLAG_COMMAND: u64 = 1 << 20;
const KEY_Q: i64 = 12;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Debug)]
struct CGRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(tap: u32, place: u32, options: u32, mask: u64, cb: TapCallback, info: *mut c_void) -> Ref;
    fn CGEventTapEnable(tap: Ref, enable: bool);
    fn CGEventTapIsEnabled(tap: Ref) -> bool;
    fn CGEventGetIntegerValueField(ev: Ref, field: u32) -> i64;
    fn CGEventGetFlags(ev: Ref) -> u64;
    fn CGSessionCopyCurrentDictionary() -> Ref;
    fn CGShieldingWindowLevel() -> i32;
    fn CGGetActiveDisplayList(max: u32, ids: *mut u32, n: *mut u32) -> i32;
    fn CGDisplayBounds(id: u32) -> CGRect;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFRunLoopDefaultMode: Ref;
    static kCFBooleanTrue: Ref;
    fn CFMachPortCreateRunLoopSource(alloc: Ref, port: Ref, order: isize) -> Ref;
    fn CFMachPortInvalidate(port: Ref);
    fn CFRunLoopGetCurrent() -> Ref;
    fn CFRunLoopAddSource(rl: Ref, src: Ref, mode: Ref);
    fn CFRunLoopRunInMode(mode: Ref, secs: f64, once: bool) -> i32;
    fn CFDictionaryGetValue(d: Ref, k: *const c_void) -> Ref;
    fn CFStringCreateWithCString(alloc: Ref, s: *const c_char, enc: u32) -> Ref;
    fn CFRelease(o: Ref);
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
}

extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> Ref;
    fn dlsym(h: Ref, name: *const c_char) -> Ref;
}

thread_local! {
    /// 遮罩窗口只在主线程存取
    static WINDOWS: RefCell<Vec<Retained<NSWindow>>> = const { RefCell::new(vec![]) };
}

pub struct Shield {
    stop: Arc<AtomicBool>,
    ids: Arc<Mutex<Vec<u32>>>,
    on_main: OnMain,
    thread: Option<std::thread::JoinHandle<()>>,
}

pub fn supported() -> bool {
    true
}

pub fn screen_locked() -> bool {
    // SAFETY: 字典和键都由本函数释放
    unsafe {
        let d = CGSessionCopyCurrentDictionary();
        if d.is_null() {
            return false;
        }
        let k = CFStringCreateWithCString(std::ptr::null_mut(), c"CGSSessionScreenIsLocked".as_ptr(), 0x0800_0100);
        let locked = CFDictionaryGetValue(d, k) == kCFBooleanTrue;
        CFRelease(k);
        CFRelease(d);
        locked
    }
}

/// 与菜单「锁定屏幕」相同的系统函数（没有公开 API）
pub fn request_lock() {
    // SAFETY: 函数无参数、返回 int；取不到就只记日志
    unsafe {
        let h = dlopen(c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login".as_ptr(), 1);
        let f = if h.is_null() { h } else { dlsym(h, c"SACLockScreenImmediate".as_ptr()) };
        if f.is_null() {
            log::warn!("[privacy] 找不到系统锁屏函数");
            return;
        }
        let f: extern "C" fn() -> c_int = std::mem::transmute(f);
        f();
    }
}

fn layout() -> Vec<(u32, CGRect)> {
    let mut ids = [0u32; 16];
    let mut n = 0;
    // SAFETY: 缓冲区长度与 max 一致
    unsafe {
        CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut n);
        ids[..n as usize].iter().map(|i| (*i, CGDisplayBounds(*i))).collect()
    }
}

/// 在主线程执行并等结果
fn on_main_wait<T: Send + 'static>(on_main: &OnMain, f: impl FnOnce(MainThreadMarker) -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    on_main(Box::new(move || {
        if let Some(m) = MainThreadMarker::new() {
            let _ = tx.send(f(m));
        }
    }));
    rx.recv_timeout(Duration::from_secs(5)).ok()
}

#[allow(clippy::too_many_arguments)]
fn label(m: MainThreadMarker, text: &str, size: f64, white: f64, bold: bool, y: f64, w: f64, h: f64) -> Retained<NSTextField> {
    let l = NSTextField::labelWithString(&NSString::from_str(text), m);
    let font = if bold { NSFont::boldSystemFontOfSize(size) } else { NSFont::systemFontOfSize(size) };
    l.setFont(Some(&font));
    l.setTextColor(Some(&NSColor::colorWithWhite_alpha(white, 1.0)));
    l.setAlignment(NSTextAlignment::Center);
    l.setFrame(NSRect::new(NSPoint::new(20.0, y), NSSize::new(w - 40.0, h)));
    l
}

/// 建好并显示每个屏幕的遮罩，返回窗口编号；旧的随后撤掉
fn cover(m: MainThreadMarker, t: &Texts) -> Vec<u32> {
    let mut list = vec![];
    for s in NSScreen::screens(m).to_vec() {
        let f = s.frame();
        // SAFETY: 主线程建窗口；关闭时不自动释放，由 Retained 管理
        let w = unsafe {
            let w = NSWindow::initWithContentRect_styleMask_backing_defer(
                m.alloc(),
                f,
                NSWindowStyleMask::Borderless,
                NSBackingStoreType::Buffered,
                false,
            );
            w.setReleasedWhenClosed(false);
            w
        };
        w.setBackgroundColor(Some(&NSColor::blackColor()));
        w.setOpaque(true);
        w.setHasShadow(false);
        // 点击穿过遮罩，落到下面的窗口（远程操作要用）
        w.setIgnoresMouseEvents(true);
        // SAFETY: 无参数
        w.setLevel(unsafe { CGShieldingWindowLevel() } as isize);
        w.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        if let Some(v) = w.contentView() {
            let (cw, mid) = (f.size.width, f.size.height / 2.0);
            v.addSubview(&label(m, &t.title, 26.0, 0.94, true, mid, cw, 40.0));
            v.addSubview(&label(m, &t.detail, 15.0, 0.6, false, mid - 60.0, cw, 48.0));
        }
        w.setFrame_display(f, true);
        w.orderFrontRegardless();
        list.push(w);
    }
    let ids = list.iter().map(|w| w.windowNumber() as u32).collect();
    let old = WINDOWS.replace(list);
    old.iter().for_each(|w| w.orderOut(None));
    ids
}

struct Tap {
    port: AtomicPtr<c_void>,
    held: Mutex<(Held, Held)>,
    exit: AtomicBool,
}

extern "C" fn on_tap(_: Ref, typ: u32, ev: Ref, info: *mut c_void) -> Ref {
    // SAFETY: info 是 watch() 里的 Tap，监听存在期间有效；ev 由系统给出
    unsafe {
        let tap = &*(info as *const Tap);
        if typ == TAP_DISABLED_TIMEOUT || typ == TAP_DISABLED_USER {
            CGEventTapEnable(tap.port.load(Ordering::Relaxed), true);
            return ev;
        }
        if CGEventGetIntegerValueField(ev, FIELD_SOURCE_PID) != 0 {
            return ev; // 程序注入的（远程操作）
        }
        let mut h = tap.held.lock().unwrap_or_else(|e| e.into_inner());
        let block = match typ {
            10 | 11 => {
                let key = CGEventGetIntegerValueField(ev, FIELD_KEYCODE);
                let mods = FLAG_CONTROL | FLAG_COMMAND;
                if typ == 10 && key == KEY_Q && CGEventGetFlags(ev) & mods == mods {
                    tap.exit.store(true, Ordering::Relaxed);
                }
                h.0.block(key as usize, typ == 10)
            }
            // 修饰键：放行单独的修饰键不会触发操作，拦掉反而会粘键
            12 => false,
            1 | 3 | 25 => h.1.block(CGEventGetIntegerValueField(ev, FIELD_BUTTON) as usize, true),
            2 | 4 | 26 => h.1.block(CGEventGetIntegerValueField(ev, FIELD_BUTTON) as usize, false),
            _ => true,
        };
        if block {
            std::ptr::null_mut()
        } else {
            ev
        }
    }
}

fn watch(
    texts: Texts,
    on_main: OnMain,
    on_event: OnEvent,
    stop: Arc<AtomicBool>,
    ids: Arc<Mutex<Vec<u32>>>,
    tx: mpsc::Sender<Result<(), Fail>>,
) {
    let tap = Box::new(Tap { port: AtomicPtr::new(std::ptr::null_mut()), held: Mutex::default(), exit: AtomicBool::new(false) });
    // 全部事件类型（含触控板手势、媒体键）
    // SAFETY: tap 比监听活得久（函数末尾先停监听再释放）
    let port = unsafe { CGEventTapCreate(0, 0, 0, u64::MAX, on_tap, &*tap as *const Tap as *mut c_void) };
    if port.is_null() {
        let _ = tx.send(Err(Fail::NoAccessibility));
        return;
    }
    tap.port.store(port, Ordering::Relaxed);
    // SAFETY: port 有效；source 加进本线程的 run loop
    let src = unsafe {
        let s = CFMachPortCreateRunLoopSource(std::ptr::null_mut(), port, 0);
        CFRunLoopAddSource(CFRunLoopGetCurrent(), s, kCFRunLoopDefaultMode);
        CGEventTapEnable(port, true);
        s
    };
    let _ = tx.send(Ok(()));
    let mut shown = layout();
    let mut told = false;
    while !stop.load(Ordering::Relaxed) {
        // SAFETY: 本线程的 run loop
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.2, false) };
        if told || stop.load(Ordering::Relaxed) {
            continue;
        }
        let end = if screen_locked() {
            Some(Event::Locked)
        } else if tap.exit.load(Ordering::Relaxed) {
            Some(Event::LocalExit)
        // SAFETY: port 有效
        } else if !unsafe { CGEventTapIsEnabled(port) } {
            Some(Event::Lost)
        } else {
            None
        };
        if let Some(e) = end {
            told = true;
            on_event(e);
            continue;
        }
        let now = layout();
        if now != shown {
            let t = texts.clone();
            match on_main_wait(&on_main, move |m| cover(m, &t)) {
                Some(v) if v.len() >= now.len() => {
                    shown = now;
                    *ids.lock().unwrap_or_else(|e| e.into_inner()) = v;
                    on_event(Event::Rebuilt);
                }
                // AppKit 的屏幕列表比 CoreGraphics 慢一拍：下一轮再试
                Some(_) => {}
                None => {
                    told = true;
                    on_event(Event::Lost);
                }
            }
        }
    }
    // SAFETY: 停掉并释放上面建的监听
    unsafe {
        CGEventTapEnable(port, false);
        CFMachPortInvalidate(port);
        CFRelease(src);
        CFRelease(port);
    }
}

impl Shield {
    pub fn start(texts: Texts, on_main: OnMain, on_event: OnEvent) -> Result<Shield, Fail> {
        // SAFETY: 无参数
        if unsafe { AXIsProcessTrusted() } == 0 {
            return Err(Fail::NoAccessibility);
        }
        let t = texts.clone();
        let v = on_main_wait(&on_main, move |m| cover(m, &t)).filter(|v| !v.is_empty()).ok_or(Fail::Other("建遮罩窗口失败".into()))?;
        let mut s = Shield { stop: Arc::default(), ids: Arc::new(Mutex::new(v)), on_main: on_main.clone(), thread: None };
        let (tx, rx) = mpsc::channel();
        let (stop, ids) = (s.stop.clone(), s.ids.clone());
        s.thread = std::thread::Builder::new()
            .name("ppdesk-privacy".into())
            .spawn(move || watch(texts, on_main, on_event, stop, ids, tx))
            .map_err(|e| Fail::Other(e.to_string()))
            .map(Some)?;
        rx.recv().map_err(|_| Fail::Other("键鼠拦截线程异常退出".into()))??;
        Ok(s)
    }

    /// 遮罩的窗口编号（抓屏时排除）
    pub fn window_ids(&self) -> Vec<u32> {
        self.ids.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for Shield {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        (self.on_main)(Box::new(|| {
            WINDOWS.take().iter().for_each(|w| w.orderOut(None));
        }));
    }
}
