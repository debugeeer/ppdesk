//! 隐私屏：远程期间给被控电脑的每台显示器盖一层全屏遮罩（抓屏时排除，远程画面照常），并停用本地键鼠。
//!
//! - Windows：开始菜单、通知的窗口层级高于普通置顶窗口，遮罩由系统服务启动的进程来盖（见 service.rs）。遮罩窗口设 `WDA_EXCLUDEFROMCAPTURE`（Win10 2004 起），低级键鼠钩子只放行注入的事件；
//! - macOS：遮罩窗口的编号交给抓屏过滤器排除（macOS 15 起 `sharingType = none` 对 ScreenCaptureKit 不再有效），
//!   事件监听只放行程序注入的事件。
//!
//! 遮罩盖不上就返回错误，绝不能让对方误以为已经隐藏。按键内容不写日志。

use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac as imp;
#[cfg(windows)]
mod service;
#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use service::{agent, request_name, SERVICE_PROTO};
#[cfg(windows)]
mod imp {
    pub use crate::service::Shield;
    pub use crate::win::{request_lock, screen_locked, supported};
}
/// 整机测试：标题以它开头时遮罩会被抓到（只在调试版里有效）
#[cfg(all(windows, debug_assertions))]
#[doc(hidden)]
pub const TEST_VISIBLE: &str = "[test-visible]";
#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::*;
    pub struct Shield;
    impl Shield {
        pub fn start(_: Look, _: OnMain, _: OnEvent) -> Result<Shield, Fail> {
            Err(Fail::Unsupported)
        }
        pub fn window_ids(&self) -> Vec<u32> {
            vec![]
        }
        pub fn set_look(&self, _: Look) {}
    }
    pub fn supported() -> bool {
        false
    }
    pub fn screen_locked() -> bool {
        false
    }
    pub fn request_lock() {}
}

/// 当前会话是否已锁屏
pub use imp::screen_locked;
/// 本机系统能不能用隐私屏
pub use imp::supported;
/// 正在生效的隐私屏；drop 即撤掉遮罩、恢复本地键鼠
pub use imp::Shield;

/// 遮罩画什么
#[derive(Clone, Debug, Default)]
pub struct Look {
    /// 底部提示：谁在用、怎么退出。换成什么背景都显示，机主始终看得到
    pub title: String,
    pub detail: String,
    /// 不为空时画在正中，代替时间日期（「请勿触碰」那款）
    pub headline: String,
    /// 日期用英文
    pub en: bool,
    /// 背景图（JPEG），空 = 纯黑
    pub jpeg: Vec<u8>,
}

/// 现在的 (时间, 日期)
pub(crate) fn clock(en: bool, month: u32, day: u32, week: u32, hour: u32, minute: u32) -> (String, String) {
    const MONTHS: [&str; 12] =
        ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const WEEK: [&str; 7] = ["日", "一", "二", "三", "四", "五", "六"];
    let (m, w) = ((month.clamp(1, 12) - 1) as usize, (week % 7) as usize);
    let date = if en { format!("{}, {} {day}", DAYS[w], MONTHS[m]) } else { format!("{month}月{day}日 星期{}", WEEK[w]) };
    (format!("{hour:02}:{minute:02}"), date)
}

/// 按 1080p 设计稿缩放；竖屏按宽度
pub(crate) fn unit(w: f64, h: f64) -> f64 {
    (h / 1080.0).min(w / 1400.0)
}

/// 把闭包放到主线程执行（macOS 的窗口只能在主线程建）
pub type OnMain = Arc<dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync>;
pub type OnEvent = Arc<dyn Fn(Event) + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// 坐在电脑前的人按了应急键：结束远程并锁屏
    LocalExit,
    /// 系统已锁屏：要让出键盘给本机用户输密码
    Locked,
    /// 显示器变了、遮罩重建过（macOS 要按新的窗口编号重开抓屏）
    Rebuilt,
    /// 遮罩或键鼠拦截失效
    Lost,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fail {
    /// 系统版本不支持
    Unsupported,
    /// Windows 没装系统服务，或服务是旧版（在设置里重新打开「允许隐私屏」）
    NoService,
    /// macOS 没有「辅助功能」权限，拦不住本地键鼠
    NoAccessibility,
    Other(String),
}

impl Fail {
    pub fn code(&self) -> &'static str {
        match self {
            Fail::Unsupported => "unsupported",
            Fail::NoService => "service",
            Fail::NoAccessibility => "accessibility",
            Fail::Other(_) => "failed",
        }
    }
}

/// 锁屏并等系统确认；没锁成返回 false
pub fn lock_screen() -> bool {
    let start = Instant::now();
    let mut asked: Option<Instant> = None;
    while start.elapsed() < Duration::from_secs(6) {
        if screen_locked() {
            return true;
        }
        if asked.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
            imp::request_lock();
            asked = Some(Instant::now());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// 本地按键 / 鼠标键：遮罩出现前就按着的，抬起要放行，否则系统会以为一直按着（粘键）
#[derive(Default)]
pub(crate) struct Held([u64; 4]);

impl Held {
    /// 返回这个事件要不要拦掉
    pub(crate) fn block(&mut self, code: usize, down: bool) -> bool {
        let (i, bit) = ((code >> 6) & 3, 1u64 << (code & 63));
        if down {
            self.0[i] |= bit;
            return true;
        }
        let seen = self.0[i] & bit != 0;
        self.0[i] &= !bit;
        seen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_text() {
        assert_eq!(clock(false, 12, 27, 0, 9, 5), ("09:05".into(), "12月27日 星期日".into()));
        assert_eq!(clock(true, 1, 2, 6, 23, 0), ("23:00".into(), "Saturday, January 2".into()));
    }

    #[test]
    fn keys_held_before_shield_can_be_released() {
        let mut h = Held::default();
        assert!(!h.block(0xA2, false), "之前按着的键，抬起要放行");
        assert!(h.block(0xA2, true));
        assert!(h.block(0xA2, false), "拦了按下，抬起也要拦");
        assert!(!h.block(0xA2, false));
    }
}
