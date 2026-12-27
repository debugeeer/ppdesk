//! macOS 隐私屏整机测试（只在一次性的测试机上跑：会遮屏、停用键鼠、最后锁屏）：`privacy_mac <输出目录>`

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("只支持 macOS");
}

#[cfg(target_os = "macos")]
fn main() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use std::sync::{mpsc, Arc, Mutex};

    let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();
    let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
    let tx = Arc::new(Mutex::new(tx));
    let t = std::thread::spawn(move || test::run(Arc::new(move |f| tx.lock().unwrap().send(f).unwrap())));
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopDefaultMode: *mut std::ffi::c_void;
        fn CFRunLoopRunInMode(mode: *mut std::ffi::c_void, secs: f64, once: bool) -> i32;
    }
    while !t.is_finished() {
        while let Ok(f) = rx.try_recv() {
            f();
        }
        // SAFETY: 主线程的 run loop
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.02, false) };
    }
    if t.join().is_err() {
        std::process::exit(1);
    }
}

#[cfg(target_os = "macos")]
mod test {
    use ppdesk_media::{CaptureParams, Frame, FrameData, FrameSink};
    use ppdesk_privacy::{lock_screen, Look, OnMain, Shield};
    use std::ffi::c_void;
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[link(name = "CoreVideo", kind = "framework")]
    extern "C" {
        fn CVPixelBufferLockBaseAddress(b: *const c_void, flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(b: *const c_void, flags: u64) -> i32;
        fn CVPixelBufferGetBaseAddressOfPlane(b: *const c_void, plane: usize) -> *const u8;
        fn CVPixelBufferGetBytesPerRowOfPlane(b: *const c_void, plane: usize) -> usize;
    }

    fn mean_luma(f: &Frame) -> Option<f64> {
        let FrameData::PixelBuffer(pb) = &f.data else { return None };
        let b = pb.buffer() as *const _ as *const c_void;
        let (w, h) = (f.width as usize, f.height as usize);
        // SAFETY: 只读锁定期间读 Y 平面，每行只读 w 字节
        unsafe {
            if CVPixelBufferLockBaseAddress(b, 1) != 0 {
                return None;
            }
            let (base, row) = (CVPixelBufferGetBaseAddressOfPlane(b, 0), CVPixelBufferGetBytesPerRowOfPlane(b, 0));
            let sum: u64 = (0..h).map(|y| std::slice::from_raw_parts(base.add(y * row), w).iter().map(|v| *v as u64).sum::<u64>()).sum();
            CVPixelBufferUnlockBaseAddress(b, 1);
            Some(sum as f64 / (w * h) as f64)
        }
    }

    pub fn run(on_main: OnMain) {
        let sleep = |ms| std::thread::sleep(Duration::from_millis(ms));
        let dir = std::env::args().nth(1).expect("输出目录");
        // 显示器上实际看到的
        let physical = |name: &str| {
            let ok = Command::new("screencapture").args(["-x", &format!("{dir}/{name}.png")]).status().unwrap();
            println!("{name} {ok}");
        };
        let d = ppdesk_media::list_displays(false).into_iter().next().expect("没有显示器");
        // 对方看到的：平均亮度（420v 的 Y 平面）
        let remote = |name: &str| -> f64 {
            let luma = Arc::new(AtomicU32::new(0));
            let l = luma.clone();
            let sink: FrameSink = Arc::new(move |f: Frame| {
                if let Some(v) = mean_luma(&f) {
                    l.store((v * 100.0) as u32, Ordering::Relaxed);
                }
            });
            let cap = ppdesk_media::start_capture(&d, CaptureParams { max_width: 1280, fps: 15 }, sink).expect("抓屏");
            std::thread::sleep(Duration::from_millis(2000));
            drop(cap);
            let v = luma.load(Ordering::Relaxed) as f64 / 100.0;
            println!("{name} 平均亮度 {v}");
            v
        };
        physical("1-before");
        let before = remote("远程-遮罩前");
        let s = Shield::start(
            Look {
                title: "PPDesk 正在远程使用这台电脑".into(),
                detail: "键盘和鼠标已停用。按 Control+Option+P 可结束远程并锁屏".into(),
                jpeg: include_bytes!("../../../ui/assets/privacy/lake.jpg").to_vec(),
                ..Default::default()
            },
            on_main,
            Arc::new(|e| println!("事件 {e:?}")),
        )
        .expect("开隐私屏");
        sleep(1000);
        physical("2-covered");
        // 不排除时远程也应是黑的（确认下面的对比有意义）
        let raw = remote("远程-未排除");
        ppdesk_media::set_excluded_windows(s.window_ids());
        let after = remote("远程-已排除");
        // 换一款：窗口重建后按新编号排除，远程画面仍不受影响
        s.set_look(Look {
            title: "PPDesk 正在远程使用这台电脑".into(),
            detail: "键盘和鼠标已停用。按 Control+Option+P 可结束远程并锁屏".into(),
            headline: "正在远程工作，请勿触碰电脑".into(),
            jpeg: include_bytes!("../../../ui/assets/privacy/busy.jpg").to_vec(),
            ..Default::default()
        });
        ppdesk_media::set_excluded_windows(s.window_ids());
        sleep(500);
        physical("3-changed");
        let changed = remote("远程-换屏保后");
        let locked = lock_screen();
        println!("锁屏 {locked}");
        drop(s);
        sleep(500);
        println!("遮罩已撤，当前锁屏 {}", ppdesk_privacy::screen_locked());
        assert!((raw - before).abs() > 3.0, "不排除时应抓到遮罩");
        assert!((before - after).abs() < 8.0, "远程画面应不受遮罩影响");
        assert!((before - changed).abs() < 8.0, "换屏保后远程画面应不受影响");
        assert!(locked, "应能锁屏");
        println!("全部通过");
    }
}
