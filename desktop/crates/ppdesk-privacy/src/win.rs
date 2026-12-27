//! Windows 遮罩和本地键鼠拦截。全部在一个独立线程里：窗口、钩子、定时检查共用它的消息循环。

use crate::{clock, unit, Event, Fail, Held, OnEvent};
use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Shutdown::LockWorkStation;
use windows_sys::Win32::System::StationsAndDesktops::{CloseDesktop, OpenInputDesktop, DESKTOP_SWITCHDESKTOP};
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetTickCount64};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    VK_CONTROL, VK_LCONTROL, VK_LMENU, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RWIN,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const TICK_MS: u32 = 200;
/// 低级钩子回调超时后系统会悄悄摘掉它：每隔这么多次检查重装一遍
const REHOOK_TICKS: u32 = 15;

/// 本地 Ctrl+Alt 同时按着的最近时刻（GetTickCount64），用来认出本机用户按了 Ctrl+Alt+Del
static CTRL_ALT_AT: AtomicU64 = AtomicU64::new(0);
/// 本地按了 Win+L 或 Ctrl+Alt+P
static EXIT_KEY: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct Hooked {
    keys: Held,
    buttons: Held,
    ctrl: bool,
    alt: bool,
    win: bool,
}

thread_local! {
    static HOOKED: RefCell<Hooked> = RefCell::default();
    static SCENE: RefCell<Option<Arc<Scene>>> = const { RefCell::new(None) };
    static DISPLAY_CHANGED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 画面内容：文字和已解码的背景（BGRX，一行 w 个像素）
#[derive(Default)]
pub struct Scene {
    pub title: String,
    pub detail: String,
    pub headline: String,
    pub en: bool,
    pub w: u32,
    pub h: u32,
    pub pixels: Vec<u8>,
}

/// 遮罩本体，跑在系统服务启动的进程里（见 service.rs）
pub struct Cover {
    thread_id: u32,
    /// 要换的画面，遮罩线程下一次检查时取走
    next: Arc<Mutex<Option<Scene>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn last_error(what: &str) -> Fail {
    Fail::Other(format!("{what}：{}", std::io::Error::last_os_error()))
}

/// 真的建一个（不显示的）窗口试 WDA_EXCLUDEFROMCAPTURE：Win10 2004 之前会失败
pub fn supported() -> bool {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OK.get_or_init(|| {
        std::thread::spawn(|| match create(&RECT { left: 0, top: 0, right: 16, bottom: 16 }) {
            Ok(h) => {
                // SAFETY: h 是本线程刚建的窗口
                unsafe { DestroyWindow(h) };
                true
            }
            Err(e) => {
                log::info!("[privacy] 不支持隐私屏 {e:?}");
                false
            }
        })
        .join()
        .unwrap_or(false)
    })
}

pub fn screen_locked() -> bool {
    ppdesk_lock::locked()
}

pub fn request_lock() {
    // SAFETY: 无参数
    if unsafe { LockWorkStation() } == 0 {
        log::warn!("[privacy] LockWorkStation 失败 {}", std::io::Error::last_os_error());
    }
}

impl Cover {
    pub fn start(scene: Scene, on_event: OnEvent) -> Result<Cover, Fail> {
        if !supported() {
            return Err(Fail::Unsupported);
        }
        let (tx, rx) = mpsc::channel();
        let next = Arc::new(Mutex::new(None));
        let n = next.clone();
        let thread = std::thread::Builder::new()
            .name("ppdesk-privacy".into())
            .spawn(move || run(scene, n, on_event, tx))
            .map_err(|e| Fail::Other(e.to_string()))?;
        match rx.recv() {
            Ok(Ok(thread_id)) => Ok(Cover { thread_id, next, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(Fail::Other("遮罩线程异常退出".into())),
        }
    }
}

impl Cover {
    pub fn set_scene(&self, s: Scene) {
        *self.next.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
    }
}

impl Drop for Cover {
    fn drop(&mut self) {
        // SAFETY: 向自己建的线程发退出消息；线程已退出时返回失败，无副作用
        unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 建一个不显示的遮罩窗口，并确认它确实会被抓屏排除
fn create(r: &RECT) -> Result<HWND, Fail> {
    let class = wide("PPDeskPrivacy");
    // SAFETY: 所有指针在调用期间有效；类重复注册返回 0，不影响建窗口
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let inst = GetModuleHandleW(null());
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: inst,
            hbrBackground: GetStockObject(BLACK_BRUSH) as HBRUSH,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);
        // TRANSPARENT + LAYERED：鼠标点击穿过遮罩，落到下面的窗口（远程操作要用）
        let h = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class.as_ptr(),
            null(),
            WS_POPUP,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            null_mut(),
            null_mut(),
            inst,
            null(),
        );
        if h.is_null() {
            return Err(last_error("建遮罩窗口失败"));
        }
        let mut got = 0;
        if SetLayeredWindowAttributes(h, 0, 255, LWA_ALPHA) == 0
            || SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE) == 0
            || GetWindowDisplayAffinity(h, &mut got) == 0
            || got != WDA_EXCLUDEFROMCAPTURE
        {
            let e = last_error("遮罩不能从抓屏里排除");
            DestroyWindow(h);
            return Err(e);
        }
        // 整机测试用：不从抓屏里排除，抓到的就是显示器上实际看到的（正式版没有）
        #[cfg(debug_assertions)]
        if SCENE.with_borrow(|t| t.as_ref().is_some_and(|t| t.title.starts_with(crate::TEST_VISIBLE))) {
            SetWindowDisplayAffinity(h, WDA_NONE);
        }
        Ok(h)
    }
}

unsafe extern "system" fn on_monitor(_: HMONITOR, _: HDC, r: *mut RECT, out: LPARAM) -> windows_sys::core::BOOL {
    // SAFETY: out 是 monitors() 里的 Vec，枚举期间有效
    unsafe { (*(out as *mut Vec<RECT>)).push(*r) };
    1
}

fn monitors() -> Vec<RECT> {
    let mut v: Vec<RECT> = vec![];
    // SAFETY: 回调只在本次调用期间使用 v
    unsafe { EnumDisplayMonitors(null_mut(), null(), Some(on_monitor), &mut v as *mut _ as LPARAM) };
    v
}

fn destroy(list: &mut Vec<HWND>) {
    for h in list.drain(..) {
        // SAFETY: 本线程建的窗口
        unsafe { DestroyWindow(h) };
    }
}

/// 给每台显示器盖上遮罩
fn cover() -> Result<Vec<HWND>, Fail> {
    let ms = monitors();
    if ms.is_empty() {
        return Err(Fail::Other("取不到显示器".into()));
    }
    let mut list = vec![];
    for r in &ms {
        match create(r) {
            Ok(h) => list.push(h),
            Err(e) => {
                destroy(&mut list);
                return Err(e);
            }
        }
    }
    for h in &list {
        // SAFETY: 本线程建的窗口
        unsafe {
            ShowWindow(*h, SW_SHOWNOACTIVATE);
            UpdateWindow(*h);
        }
    }
    raise(&list);
    Ok(list)
}

/// 其它置顶窗口后出现时会盖住遮罩，定时提到最前
fn raise(list: &[HWND]) {
    for h in list {
        // SAFETY: 本线程建的窗口
        unsafe { SetWindowPos(*h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW) };
    }
}

struct Hooks(HHOOK, HHOOK);

impl Hooks {
    fn install() -> Result<Hooks, Fail> {
        // SAFETY: 回调是本模块的静态函数；低级钩子在本线程的消息循环里执行
        unsafe {
            let inst = GetModuleHandleW(null());
            let k = SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_key), inst, 0);
            if k.is_null() {
                return Err(last_error("拦截本地键盘失败"));
            }
            let m = SetWindowsHookExW(WH_MOUSE_LL, Some(on_mouse), inst, 0);
            if m.is_null() {
                let e = last_error("拦截本地鼠标失败");
                UnhookWindowsHookEx(k);
                return Err(e);
            }
            Ok(Hooks(k, m))
        }
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        // SAFETY: install 得到的钩子
        unsafe {
            UnhookWindowsHookEx(self.0);
            UnhookWindowsHookEx(self.1);
        }
    }
}

unsafe extern "system" fn on_key(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: 系统保证 l 指向 KBDLLHOOKSTRUCT
        let k = unsafe { &*(l as *const KBDLLHOOKSTRUCT) };
        if k.flags & LLKHF_INJECTED == 0 {
            let down = matches!(w as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
            let block = HOOKED.with_borrow_mut(|h| {
                match k.vkCode as u16 {
                    VK_CONTROL | VK_LCONTROL | VK_RCONTROL => h.ctrl = down,
                    VK_MENU | VK_LMENU | VK_RMENU => h.alt = down,
                    VK_LWIN | VK_RWIN => h.win = down,
                    0x4C if down && h.win => EXIT_KEY.store(true, Ordering::Relaxed),
                    0x50 if down && h.ctrl && h.alt => EXIT_KEY.store(true, Ordering::Relaxed),
                    _ => {}
                }
                if h.ctrl && h.alt {
                    // SAFETY: 无参数
                    CTRL_ALT_AT.store(unsafe { GetTickCount64() }, Ordering::Relaxed);
                }
                h.keys.block(k.vkCode as usize, down)
            });
            if block {
                return 1;
            }
        }
    }
    // SAFETY: 原样传给下一个钩子
    unsafe { CallNextHookEx(null_mut(), code, w, l) }
}

unsafe extern "system" fn on_mouse(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: 系统保证 l 指向 MSLLHOOKSTRUCT
        let m = unsafe { &*(l as *const MSLLHOOKSTRUCT) };
        if m.flags & LLMHF_INJECTED == 0 {
            let button = match w as u32 {
                WM_LBUTTONDOWN => Some((0, true)),
                WM_LBUTTONUP => Some((0, false)),
                WM_RBUTTONDOWN => Some((1, true)),
                WM_RBUTTONUP => Some((1, false)),
                WM_MBUTTONDOWN => Some((2, true)),
                WM_MBUTTONUP => Some((2, false)),
                WM_XBUTTONDOWN => Some((3 + (m.mouseData >> 16 & 1) as usize, true)),
                WM_XBUTTONUP => Some((3 + (m.mouseData >> 16 & 1) as usize, false)),
                _ => None,
            };
            if button.is_none_or(|(b, down)| HOOKED.with_borrow_mut(|h| h.buttons.block(b, down))) {
                return 1;
            }
        }
    }
    // SAFETY: 原样传给下一个钩子
    unsafe { CallNextHookEx(null_mut(), code, w, l) }
}

unsafe extern "system" fn wnd_proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(h);
            0
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            DISPLAY_CHANGED.set(true);
            0
        }
        // SAFETY: 默认处理
        _ => unsafe { DefWindowProcW(h, msg, w, l) },
    }
}

/// (月, 日, 星期, 时, 分)
fn now() -> (u32, u32, u32, u32, u32) {
    // SAFETY: 写入栈上的结构
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    (t.wMonth as u32, t.wDay as u32, t.wDayOfWeek as u32, t.wHour as u32, t.wMinute as u32)
}

fn paint(h: HWND) {
    // SAFETY: 在 WM_PAINT 里成对使用 BeginPaint / EndPaint，GDI 对象用完释放
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let screen = BeginPaint(h, &mut ps);
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(h, &mut r);
        // 先在内存里画好再一次贴上，换分钟时不闪
        let dc = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, r.right, r.bottom);
        let old = SelectObject(dc, bmp as HGDIOBJ);
        FillRect(dc, &r, GetStockObject(BLACK_BRUSH) as HBRUSH);
        if let Some(s) = SCENE.with_borrow(|s| s.clone()) {
            draw(dc, r.right, r.bottom, &s);
        }
        BitBlt(screen, 0, 0, r.right, r.bottom, dc, 0, 0, SRCCOPY);
        SelectObject(dc, old);
        DeleteObject(bmp as HGDIOBJ);
        DeleteDC(dc);
        EndPaint(h, &ps);
    }
}

/// # Safety
/// `dc` 是有效的内存 DC
unsafe fn draw(dc: HDC, w: i32, h: i32, s: &Scene) {
    let (sw, sh) = (s.w as i32, s.h as i32);
    if sw > 0 && sh > 0 && s.pixels.len() == s.w as usize * s.h as usize * 4 {
        // 铺满屏幕，多出来的两边裁掉
        let k = (w as f64 / sw as f64).max(h as f64 / sh as f64);
        let (dw, dh) = ((sw as f64 * k).ceil() as i32, (sh as f64 * k).ceil() as i32);
        // SAFETY: 像素长度已核对，负高度 = 自上而下
        unsafe {
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = sw;
            bi.bmiHeader.biHeight = -sh;
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            SetStretchBltMode(dc, HALFTONE);
            SetBrushOrgEx(dc, 0, 0, null_mut());
            StretchDIBits(
                dc,
                (w - dw) / 2,
                (h - dh) / 2,
                dw,
                dh,
                0,
                0,
                sw,
                sh,
                s.pixels.as_ptr() as *const _,
                &bi,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
        }
    }
    let u = unit(w as f64, h as f64);
    let px = |v: f64| (v * u).round() as i32;
    let text = |face: &str, s: &str, size: f64, weight: i32, color: u32, top: i32| {
        // SAFETY: 字体用完释放，字符串以 NUL 结尾
        unsafe {
            let face = wide(face);
            let f = CreateFontW(-px(size), 0, 0, 0, weight, 0, 0, 0, 1, 0, 0, ANTIALIASED_QUALITY as u32, 0, face.as_ptr());
            let old = SelectObject(dc, f as HGDIOBJ);
            SetBkMode(dc, TRANSPARENT as _);
            SetTextColor(dc, color);
            let s = wide(s);
            let mut b = RECT { left: px(40.0), right: w - px(40.0), top, bottom: h };
            DrawTextW(dc, s.as_ptr(), -1, &mut b, DT_CENTER | DT_WORDBREAK | DT_NOPREFIX);
            SelectObject(dc, old);
            DeleteObject(f as HGDIOBJ);
        }
    };
    const UI: &str = "Microsoft YaHei UI";
    if s.headline.is_empty() {
        let (mo, d, wk, hh, mm) = now();
        let (time, date) = clock(s.en, mo, d, wk, hh, mm);
        text("Segoe UI Light", &time, 188.0, 300, 0x00FF_FFFF, px(90.0));
        text(UI, &date, 34.0, 400, 0x00FF_FFFF, px(338.0));
    } else {
        text(UI, &s.headline, 96.0, 700, 0x00FF_FFFF, h / 2 - px(150.0));
    }
    text(UI, &s.title, 54.0, 400, 0x00FF_FFFF, h - px(208.0));
    text(UI, &s.detail, 40.0, 400, 0x00E8_E8E8, h - px(122.0));
}

/// 现在是不是普通桌面（不是 Ctrl+Alt+Del / 锁屏 / UAC 的安全桌面）
fn on_user_desktop() -> bool {
    // SAFETY: 打开成功的句柄随即关闭
    unsafe {
        let d = OpenInputDesktop(0, 0, DESKTOP_SWITCHDESKTOP);
        if d.is_null() {
            return false;
        }
        CloseDesktop(d);
        true
    }
}

fn run(scene: Scene, next: Arc<Mutex<Option<Scene>>>, on_event: OnEvent, tx: mpsc::Sender<Result<u32, Fail>>) {
    SCENE.set(Some(Arc::new(scene)));
    CTRL_ALT_AT.store(0, Ordering::Relaxed);
    EXIT_KEY.store(false, Ordering::Relaxed);
    let started = Hooks::install().and_then(|h| cover().map(|c| (h, c)));
    let (mut hooks, mut covers) = match started {
        Ok(v) => v,
        Err(e) => {
            let _ = tx.send(Err(e));
            return;
        }
    };
    DISPLAY_CHANGED.set(false);
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    // SAFETY: 建立消息队列后才把线程号交出去，退出消息不会丢；定时器随线程结束
    let timer = unsafe {
        PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE);
        let _ = tx.send(Ok(GetCurrentThreadId()));
        SetTimer(null_mut(), 0, TICK_MS, None)
    };
    let mut ticks = 0u32;
    let mut told = false;
    let mut minute = now().4;
    let mut tell = |e: Event| {
        // 结束类的事件只报一次，之后等调用方 drop
        if !std::mem::replace(&mut told, true) {
            on_event(e);
        }
    };
    // SAFETY: 标准消息循环
    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        if !(msg.hwnd.is_null() && msg.message == WM_TIMER) {
            // SAFETY: 派发本线程的消息
            unsafe { DispatchMessageW(&msg) };
            continue;
        }
        ticks += 1;
        if screen_locked() {
            tell(Event::Locked);
            continue;
        }
        if EXIT_KEY.swap(false, Ordering::Relaxed) {
            tell(Event::LocalExit);
            continue;
        }
        if !on_user_desktop() {
            // SAFETY: 无参数
            let now = unsafe { GetTickCount64() };
            let at = CTRL_ALT_AT.load(Ordering::Relaxed);
            if at != 0 && now.saturating_sub(at) < 3000 {
                tell(Event::LocalExit);
            }
            // 安全桌面上钩子收不到抬起，回来后重新算
            HOOKED.with_borrow_mut(|h| *h = Hooked::default());
            continue;
        }
        if DISPLAY_CHANGED.replace(false) {
            // 先盖上新的再撤旧的，中间不露出桌面
            match cover() {
                Ok(c) => destroy(&mut std::mem::replace(&mut covers, c)),
                Err(e) => {
                    log::warn!("[privacy] 显示器变化后重建遮罩失败 {e:?}");
                    tell(Event::Lost);
                }
            }
            DISPLAY_CHANGED.set(false);
        }
        raise(&covers);
        let scene = next.lock().unwrap_or_else(|e| e.into_inner()).take();
        let m = now().4;
        if scene.is_some() || m != minute {
            minute = m;
            if let Some(s) = scene {
                SCENE.set(Some(Arc::new(s)));
            }
            for h in &covers {
                // SAFETY: 本线程建的窗口；整屏在内存里画好再贴，不需要先擦背景
                unsafe { InvalidateRect(*h, null(), 0) };
            }
        }
        if ticks.is_multiple_of(REHOOK_TICKS) {
            match Hooks::install() {
                Ok(h) => hooks = h,
                Err(e) => {
                    log::warn!("[privacy] 重装键鼠拦截失败 {e:?}");
                    tell(Event::Lost);
                }
            }
        }
    }
    // SAFETY: 上面建的定时器
    unsafe { KillTimer(null_mut(), timer) };
    drop(hooks);
    destroy(&mut covers);
}
