//! 隐私屏整机测试（只在一次性的测试机上跑：会遮屏、最后锁屏）：`privacy <输出目录>`

#[cfg(not(windows))]
fn main() {
    eprintln!("只支持 Windows");
}

#[cfg(windows)]
fn main() {
    use ppdesk_input::RawInjector;
    use ppdesk_lock::Op;
    use ppdesk_media::{CaptureParams, Frame, FrameData, FrameSink};
    use ppdesk_privacy::{Shield, Texts, CAPTURE_COVER_FOR_TEST};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::Magnification::{MagInitialize, MagSetFullscreenColorEffect, MagUninitialize, MAGCOLOREFFECT};
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let dir = std::path::PathBuf::from(std::env::args().nth(1).expect("输出目录"));
    let sleep = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
    let d = ppdesk_media::list_displays(false).into_iter().next().expect("没有显示器");
    let last: Arc<Mutex<Option<Frame>>> = Arc::default();
    let l = last.clone();
    let sink: FrameSink = Arc::new(move |f| *l.lock().unwrap() = Some(f));
    let cap = ppdesk_media::start_capture(&d, CaptureParams { max_width: 1280, fps: 15 }, sink).expect("抓屏");
    // 存图，返回亮度大于 24 的像素比例（黑底在 NV12 里是 16）
    let shot = |name: &str| -> f64 {
        let f = last.lock().unwrap().clone().expect("没有画面");
        let FrameData::Nv12(p) = f.data;
        let y = &p[..(f.width * f.height) as usize];
        let mut out = format!("P5 {} {} 255\n", f.width, f.height).into_bytes();
        out.extend_from_slice(y);
        std::fs::write(dir.join(format!("{name}.pgm")), out).unwrap();
        let lit = y.iter().filter(|v| **v > 24).count() as f64 / y.len() as f64;
        println!("{name}: 非黑像素 {:.1}%，路径 {}", lit * 100.0, cap.path());
        lit
    };
    let start = || {
        Shield::start(
            Texts { title: "PPDesk 正在远程使用，屏幕已隐藏".into(), detail: "键盘和鼠标已停用。按 Ctrl+Alt+Del 可结束远程并锁屏".into() },
            Arc::new(|f| f()),
            Arc::new(|e| println!("事件 {e:?}")),
        )
        .expect("开隐私屏")
    };
    let mut inj = RawInjector::default();
    let mut start_menu = || {
        inj.inject(Op::Key { vk: 0x5B, ext: true, down: true });
        inj.inject(Op::Key { vk: 0x5B, ext: true, down: false });
        std::thread::sleep(std::time::Duration::from_millis(2500));
    };
    sleep(2500);
    let before = shot("1-before");

    let s = start();
    sleep(1500);
    let remote = shot("2-remote-view");
    let mut m = RawInjector::default();
    m.inject(Op::Move { x: 200, y: 200 });
    sleep(200);
    let mut p = POINT { x: 0, y: 0 };
    unsafe { GetCursorPos(&mut p) };
    println!("注入移动后指针 {},{}", p.x, p.y);
    drop(s);

    CAPTURE_COVER_FOR_TEST.store(true, Ordering::Relaxed);
    let s = start();
    sleep(1500);
    let physical = shot("3-physical-view");
    start_menu();
    let menu = shot("4-physical-start-menu");
    start_menu();
    drop(s);
    CAPTURE_COVER_FOR_TEST.store(false, Ordering::Relaxed);
    sleep(1500);

    // 备用办法：全屏颜色变换乘 0。抓屏会不会跟着变黑
    unsafe {
        let ok = MagInitialize();
        let mut e: MAGCOLOREFFECT = std::mem::zeroed();
        e.transform[24] = 1.0;
        let set = MagSetFullscreenColorEffect(&e);
        println!("放大镜颜色变换 init={ok} set={set}");
        m.inject(Op::Move { x: 400, y: 400 });
        start_menu();
        shot("5-mag-remote-view");
        start_menu();
        MagUninitialize();
    }
    sleep(1000);

    let s = start();
    sleep(500);
    let locked = ppdesk_privacy::lock_screen();
    println!("锁屏 {locked}");
    sleep(800);
    drop(s);

    assert!(before > 0.2 && (before - remote).abs() < 0.1, "远程画面应不受遮罩影响");
    assert!(physical < 0.1, "显示器上应只剩遮罩");
    assert!((p.x - 200).abs() <= 1 && (p.y - 200).abs() <= 1, "注入的鼠标应放行");
    assert!(locked, "应能锁屏");
    println!("开始菜单露出：{}", menu > physical + 0.02);
}
