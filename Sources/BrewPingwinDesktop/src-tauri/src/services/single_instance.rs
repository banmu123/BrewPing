//! 单实例守卫：同一个登录会话里**只允许跑一个 BrewPing**。
//!
//! # 为什么必须有这道闸
//!
//! 没有它的时候，重复双击图标会起第二个进程，而第二个进程照样会：
//! - 再起一遍 HTTP 服务 —— 8787 被占用后**静默回落到别的端口**；
//! - 再起一遍 mDNS 广播、再建一遍托盘图标。
//!
//! 结果是用户/手机端可能连到**旧的**那个实例（历史坑：「8787 被旧进程占 → curl 静默
//! 打旧进程」就是这么来的），而且菜单栏里出现两个一样的图标。
//!
//! # 机制（按平台，语义一致）
//!
//! - **Windows**：具名互斥体（`CreateMutexW`）。第一个进程创建成功并持有句柄直到
//!   退出；第二个进程拿到 `ERROR_ALREADY_EXISTS`，于是把已有窗口拎到前台后自己退出。
//!   用「会话内」命名空间（不写 `Global\`），不让别的用户会话被牵连。
//! - **macOS**：Unix domain socket 占位（`~/.brewping/instance.sock`）。
//!   第一个实例 `bind` 成功后常驻监听；第二个实例 `connect` 成功即说明已有实例，
//!   于是写一行 `show` 让前者把窗口拉到前台，自己退出。
//!   崩溃残留的 socket 文件会在下次启动时被识别并清理（先连、连不上才删）。
//!
//! 为什么不用「扫描进程列表 / 按标题找窗口」：两端都不可靠（macOS 上需要
//! Accessibility 权限与 NSRunningApplication，Windows 上标题可被本地化改写），
//! 而且自研 IPC 容易留下「第二个实例卡住不退出」的死角。
//!
//! 注意：`cargo test` 与真实应用用的是不同互斥体名 / 不同 socket 路径，
//! 这样「应用正在运行时跑测试」不会互相干扰。

#[cfg(not(windows))]
use std::path::PathBuf;

/// 互斥体名 / socket 名。后缀是固定的随机串，避免与其它程序相撞。
const MUTEX_NAME: &str = "BrewPing.SingleInstance.6f1c9d2a";

/// 主窗口标题，**必须**与 `tauri.conf.json` 的 `app.windows[0].title` 一致 ——
/// 第二个实例靠它把已有窗口找回来。
#[cfg(windows)]
const MAIN_WINDOW_TITLE: &str = "BrewPing";

/// 拿到窗口后最多重试几次（每次 300ms）。
/// 让「第一个实例还在初始化、窗口尚未创建」时也能等到它出现。
#[cfg(windows)]
const FOCUS_RETRIES: u32 = 5;

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 尝试成为唯一实例。`true` = 本进程就是第一个。
    ///
    /// 失败（`CreateMutexW` 返回 0）时**放行**：宁可允许重复启动，
    /// 也不要因为一个 Win32 调用失败就把用户挡在应用外面。
    pub fn acquire(name: &str) -> bool {
        let name = wide(name);
        unsafe {
            // bInitialOwner = 0：只要「存在性」这一个语义，不取初始所有权。
            let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if handle == 0 {
                log::warn!("single-instance: CreateMutexW 失败，放行启动");
                return true;
            }
            // 句柄故意不关：它必须活到进程结束，才代表「本实例还活着」。
            // 进程退出时由内核自动回收。
            let already = GetLastError() == ERROR_ALREADY_EXISTS;
            if already {
                log::info!("single-instance: 已有实例在运行");
                false
            } else {
                true
            }
        }
    }

    /// 把已有实例的主窗口拎到前台。找不到就返回 false（调用方决定要不要重试）。
    pub fn focus_window(title: &str) -> bool {
        let title = wide(title);
        unsafe {
            let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
            if hwnd == 0 {
                return false;
            }
            // 先解除最小化再置前：只 SetForegroundWindow 对最小化窗口不生效。
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
            true
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    /// 收到「显示窗口」请求时做什么（由 `lib.rs` 的 setup 注册）。
    ///
    /// 用 `OnceLock<Box<dyn Fn>>` 而不是直接持有 `AppHandle`：本模块要在
    /// `Builder` 之前（`run()` 顶端）就判定单实例，那时 AppHandle 还不存在。
    type ShowHandler = Box<dyn Fn() + Send + Sync + 'static>;
    static SHOW_HANDLER: OnceLock<Mutex<Option<ShowHandler>>> = OnceLock::new();

    fn handler_slot() -> &'static Mutex<Option<ShowHandler>> {
        SHOW_HANDLER.get_or_init(|| Mutex::new(None))
    }

    /// 注册「把主窗口拉到前台」的动作。
    pub fn set_show_handler(f: ShowHandler) {
        *handler_slot().lock().expect("show handler poisoned") = Some(f);
    }

    fn trigger_show() {
        if let Some(f) = handler_slot()
            .lock()
            .expect("show handler poisoned")
            .as_ref()
        {
            f();
        } else {
            // 第一个实例还没 setup 完（窗口未建）。不重试：第二个实例马上就会退出，
            // 用户的观感是「按了一下没反应」，再按一次即可（此时 handler 已就绪）。
            log::info!("single-instance: 收到 show 请求，但窗口尚未就绪");
        }
    }

    /// 尝试成为唯一实例。`true` = 本进程就是第一个（并已开始监听）。
    ///
    /// 判定顺序很重要：**先 connect 再 bind**。
    /// - connect 成功 → 已有实例在跑（socket 文件不是残留）；
    /// - connect 失败 → 文件可能是上次崩溃的残留 → 删掉重绑；
    /// - bind 失败 → 无法判定，放行（宁可重复启动，也不把用户挡在门外）。
    pub fn acquire_at(path: &Path) -> bool {
        if UnixStream::connect(path).is_ok() {
            log::info!("single-instance: 已有实例在监听 {}", path.display());
            return false;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::remove_file(path);
        match UnixListener::bind(path) {
            Ok(listener) => {
                std::thread::Builder::new()
                    .name("BrewPing single-instance".to_string())
                    .spawn(move || accept_loop(listener))
                    .ok();
                true
            }
            Err(e) => {
                log::warn!(
                    "single-instance: bind {} 失败（{e}），放行启动",
                    path.display()
                );
                true
            }
        }
    }

    fn accept_loop(listener: UnixListener) {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            // 协议极小：一行文本，`show` = 把主窗口拉到前台。
            // 非阻塞读，避免第二个实例异常退出时把监听线程卡死。
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(500)));
            let mut buf = [0u8; 64];
            let n = stream.read(&mut buf).unwrap_or(0);
            let cmd = String::from_utf8_lossy(&buf[..n]).trim().to_string();
            match cmd.as_str() {
                "show" | "" => trigger_show(),
                other => log::info!("single-instance: 未知请求 {other:?}"),
            }
            let _ = stream.flush();
        }
    }

    /// 通知已有实例显示主窗口。连不上 = 没有实例在跑（返回 false）。
    pub fn focus_window_at(path: &Path) -> bool {
        match UnixStream::connect(path) {
            Ok(mut s) => s.write_all(b"show\n").is_ok(),
            Err(_) => false,
        }
    }

    pub fn default_socket_path() -> PathBuf {
        super::super::paths::file("instance.sock")
    }
}

/// socket 路径（仅非 Windows 使用）。
#[cfg(not(windows))]
fn socket_path() -> PathBuf {
    imp::default_socket_path()
}

/// 本进程是否为唯一实例。`false` = 该退出了。
pub fn acquire() -> bool {
    #[cfg(windows)]
    {
        imp::acquire(MUTEX_NAME)
    }
    #[cfg(not(windows))]
    {
        imp::acquire_at(&socket_path())
    }
}

/// 注册「显示主窗口」动作（仅非 Windows；Windows 靠 `FindWindowW`）。
pub fn set_show_handler<F: Fn() + Send + Sync + 'static>(f: F) {
    #[cfg(not(windows))]
    imp::set_show_handler(Box::new(f));
    #[cfg(windows)]
    {
        let _ = f;
    }
}

/// 通知已有实例把窗口显示出来（带重试，等它把窗口建好）。
pub fn focus_existing() {
    #[cfg(windows)]
    {
        for attempt in 0..FOCUS_RETRIES {
            if imp::focus_window(MAIN_WINDOW_TITLE) {
                return;
            }
            if attempt + 1 < FOCUS_RETRIES {
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
        }
        log::warn!("single-instance: 没找到已有实例的窗口，仍然退出本进程");
    }
    #[cfg(not(windows))]
    {
        // 非 Windows：socket 里已经写入了 show 请求，第一个实例会自己拉窗口。
        // 这里等一小会儿再退出，避免「握手包还没被 accept 就被进程终止」。
        let path = socket_path();
        if !imp::focus_window_at(&path) {
            log::warn!(
                "single-instance: 连接 {} 失败，仍然退出本进程",
                path.display()
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
}

/// 测试用：可注入互斥体名 / socket 路径的入口。
#[cfg(all(test, windows))]
mod tests {
    use super::imp;

    /// 同名互斥体在同一进程里创建两次，第二次必须拿到 ALREADY_EXISTS。
    /// 用随机名，避免与真实运行中的应用（或其它测试）互踩。
    #[test]
    fn second_acquire_with_same_name_is_rejected() {
        let name = format!("BrewPing.SingleInstance.test.{}", uuid::Uuid::new_v4());
        assert!(imp::acquire(&name), "第一次应当拿到所有权");
        assert!(!imp::acquire(&name), "第二次必须被拒绝");
    }

    /// 不同名字互不影响（防止「一次误判把后来所有启动都挡掉」）。
    #[test]
    fn different_names_do_not_collide() {
        let a = format!("BrewPing.SingleInstance.test.{}", uuid::Uuid::new_v4());
        let b = format!("BrewPing.SingleInstance.test.{}", uuid::Uuid::new_v4());
        assert!(imp::acquire(&a));
        assert!(imp::acquire(&b));
    }

    /// 找不到窗口时必须安全返回，不能 panic（用户可能已把窗口关掉只留托盘）。
    #[test]
    fn focus_missing_window_is_safe() {
        let missing = format!("brewping-nonexistent-{}", uuid::Uuid::new_v4());
        assert!(!imp::focus_window(&missing));
    }
}

#[cfg(all(test, not(windows)))]
mod tests_unix {
    use super::imp;
    use std::path::PathBuf;
    use uuid::Uuid;

    fn temp_socket(tag: &str) -> PathBuf {
        // 必须短：AF_UNIX 的 sun_path 只有 104 字节（macOS），
        // `std::env::temp_dir()` 在 macOS 上是 /var/folders/xx/…/T/（约 50 字节），
        // 再拼用例名与完整 UUID 就会超限 → bind 直接失败（EINVAL/ENAMETOOLONG）。
        PathBuf::from(format!(
            "/tmp/bp-si-{}-{}.sock",
            tag,
            &Uuid::new_v4().simple().to_string()[..8]
        ))
    }

    // TC-SI-01  首次 acquire 成功；同路径第二次必须被拒绝
    #[test]
    fn second_acquire_on_same_socket_is_rejected() {
        let path = temp_socket("dup");
        assert!(imp::acquire_at(&path), "第一次应当拿到所有权");
        // 监听线程可能还没 accept，但 connect 已能成功 → 判定为「已有实例」
        assert!(!imp::acquire_at(&path), "第二次必须被拒绝");
        let _ = std::fs::remove_file(&path);
    }

    // TC-SI-02  不同 socket 互不影响
    #[test]
    fn different_sockets_do_not_collide() {
        let a = temp_socket("a");
        let b = temp_socket("b");
        assert!(imp::acquire_at(&a));
        assert!(imp::acquire_at(&b));
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
    }

    // TC-SI-03  ★ 崩溃残留的 socket 文件必须被清理并重新占用（否则应用再也起不来）
    #[test]
    fn stale_socket_file_is_reclaimed() {
        let path = temp_socket("stale");
        // 模拟崩溃残留：一个普通文件占着这个名字，没有任何进程监听
        std::fs::write(&path, b"").unwrap();
        assert!(imp::acquire_at(&path), "残留文件不应当挡住启动");
        assert!(!imp::acquire_at(&path), "重新占用后第二个实例仍应被拒绝");
        let _ = std::fs::remove_file(&path);
    }

    // TC-SI-04  focus 在没有实例时必须安全返回 false，不能 panic
    #[test]
    fn focus_without_instance_is_safe() {
        let path = temp_socket("nofocus");
        assert!(!imp::focus_window_at(&path));
        let _ = std::fs::remove_file(&path);
    }

    // TC-SI-05  ★ 第二个实例的 show 请求必须触发第一个实例的 handler
    #[test]
    fn show_request_triggers_handler() {
        let path = temp_socket("show");
        assert!(imp::acquire_at(&path));
        let hit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = hit.clone();
        imp::set_show_handler(Box::new(move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst)
        }));
        assert!(imp::focus_window_at(&path), "应当能连上监听端");
        // 监听线程是异步 accept：给它一点时间
        for _ in 0..40 {
            if hit.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            hit.load(std::sync::atomic::Ordering::SeqCst),
            "show 请求未触发回调"
        );
        let _ = std::fs::remove_file(&path);
    }
}
