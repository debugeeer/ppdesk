//! 隐私屏整机测试（只在一次性的测试机上跑：会遮屏、最后锁屏）：先装好系统服务，再 `privacy <输出目录>`。
//! `privacy --hold`：开着隐私屏不动，供测试强制结束。

#[cfg(not(windows))]
fn main() {
    eprintln!("只支持 Windows");
}

#[cfg(windows)]
fn main() {
    use ppdesk_input::RawInjector;
    use ppdesk_lock::Op;
    use ppdesk_media::{CaptureParams, Frame, FrameData, FrameSink};
    use ppdesk_privacy::{screen_locked, Look, Shield, TEST_VISIBLE};
    use std::io::{BufRead, BufReader};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let start = |prefix: &str| {
        let t = Instant::now();
        let s = Shield::start(
            Look {
                title: format!("{prefix}PPDesk 正在远程使用这台电脑"),
                detail: "键盘和鼠标已停用。按 Ctrl+Alt+P 可结束远程并锁屏".into(),
                jpeg: include_bytes!("../../../ui/assets/privacy/lake.jpg").to_vec(),
                ..Default::default()
            },
            Arc::new(|f| f()),
            Arc::new(|e| println!("事件 {e:?}")),
        )
        .expect("开隐私屏");
        println!("开启用时 {} ms", t.elapsed().as_millis());
        s
    };
    let sleep = |ms| std::thread::sleep(Duration::from_millis(ms));
    let arg = std::env::args().nth(1).expect("输出目录");
    if arg == "--hold" {
        let _s = start("");
        sleep(60_000);
        return;
    }
    let dir = std::path::PathBuf::from(arg);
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
    // 两张图里亮度差超过 12 的像素比例
    let differ = |a: &str, b: &str| -> f64 {
        let read = |n: &str| std::fs::read(dir.join(format!("{n}.pgm"))).unwrap();
        let (a, b) = (read(a), read(b));
        a.iter().zip(&b).filter(|(x, y)| x.abs_diff(**y) > 12).count() as f64 / a.len() as f64
    };
    let mut inj = RawInjector::default();
    sleep(2500);
    let before = shot("1-before");

    let s = start("");
    sleep(1500);
    let remote = shot("2-remote-view");
    inj.inject(Op::Move { x: 200, y: 200 });
    sleep(200);
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: p 有效
    unsafe { GetCursorPos(&mut p) };
    println!("注入移动后指针 {},{}", p.x, p.y);
    drop(s);
    let quiet_off = !screen_locked();
    sleep(1000);

    let s = start(TEST_VISIBLE);
    sleep(1500);
    shot("3-physical-view");
    let mut start_menu = || {
        inj.inject(Op::Key { vk: 0x5B, ext: true, down: true });
        inj.inject(Op::Key { vk: 0x5B, ext: true, down: false });
        sleep(2500);
    };
    start_menu();
    shot("4-physical-start-menu");
    start_menu();
    drop(s);
    sleep(1000);

    // 主程序被强制结束：应先锁屏再撤遮罩
    let mut child =
        std::process::Command::new(std::env::current_exe().unwrap()).arg("--hold").stdout(std::process::Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    println!("子进程：{}", line.trim());
    sleep(1000);
    child.kill().unwrap();
    let t = Instant::now();
    while !screen_locked() && t.elapsed().as_secs() < 10 {
        sleep(50);
    }
    let locked = screen_locked();
    let _ = child.wait();
    println!("强制结束后锁屏 {locked}，{} ms", t.elapsed().as_millis());

    assert!(before > 0.2 && (before - remote).abs() < 0.1, "远程画面应不受遮罩影响");
    assert!((p.x - 200).abs() <= 1 && (p.y - 200).abs() <= 1, "注入的鼠标应放行");
    assert!(quiet_off, "正常关闭不应锁屏");
    // 屏保只有时间会变；开始菜单露出来会差一大片
    let leak = differ("3-physical-view", "4-physical-start-menu");
    println!("打开开始菜单前后，显示器画面差异 {:.1}%", leak * 100.0);
    assert!(differ("1-before", "3-physical-view") > 0.5, "显示器上应是屏保，不是桌面");
    assert!(leak < 0.02, "开始菜单露出来了");
    assert!(line.contains("开启用时") && locked, "主程序被结束后应锁屏");
    println!("全部通过");
}
