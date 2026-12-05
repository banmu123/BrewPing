//! 应用内更新：**唯一的状态机** + 官方 updater 插件的适配层。
//!
//! # 为什么状态放在 Rust
//!
//! 「检查 → 有新版 → 下载 → 安装 → 重启」这条链上有两处天然竞态（用户连点、
//! 8 秒自动检查与手动检查撞车、定时器 24h 触发时正在下载）。若 React 与 Rust
//! 各存一份状态，必然出现「界面显示可更新、后端其实在下载」这类互相矛盾。
//!
//! 因此：**状态只存在于 [`UpdateManager`]**，前端只做两件事 ——
//! 读快照（`get_update_state`）+ 发命令（check / download / install / dismiss）。
//! 每次状态变化都广播 `update-state-changed`，前端整体替换而不是自己拼接。
//!
//! # 安全边界
//!
//! - 下载/安装**全部**走 `tauri-plugin-updater`：签名校验（`pubkey`）、更新包
//!   解包、Windows 安装器生命周期都是插件内置行为，本模块**不**自己下载、
//!   不覆盖应用目录、不执行任何脚本；
//! - 更新地址固定在 `tauri.conf.json` 的 `plugins.updater.endpoints`，
//!   前端无法传入 URL / 路径 / 签名（我们的命令一律不接受这些参数）；
//! - 未配置 `pubkey` 时整个功能进入 [`UpdatePhase::Unsupported`]，
//!   而不是「假装可用」——没有公钥就根本没法验签，装了也不安全。
//!
//! # 平台差异
//!
//! - macOS：`install` 之后调用 Tauri 的 process relaunch 重新拉起应用
//!   （更新包是 `.app.tar.gz`，由插件替换 app bundle）；
//! - Windows：安装器（NSIS）自己负责替换与重启，**我们只退出应用**，
//!   再调一次 relaunch 会和安装器抢启动（这是官方文档明确提醒的坑）。

use serde::Serialize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 启动后延迟多久做第一次自动检查（给窗口与 Agent 探测让路）。
pub const AUTO_CHECK_DELAY: Duration = Duration::from_secs(8);
/// 自动检查间隔。
pub const AUTO_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// 手动检查也复用同一份「最近检查」缓存时的时间窗（只用于跳过自动检查）。
const CHECK_CACHE: Duration = AUTO_CHECK_INTERVAL;
/// 检查失败后的自动重试退避。
///
/// 🚨 失败**不得**进入 24h 成功缓存（否则「启动时断网 → 一整天不再尝试」）。
/// 退避只放在内存里、不落盘：重启后的首次自动检查会再试一次，
/// 这正是「检查失败后重启仍能在合理时间重新尝试」的要求。
const FAILURE_BACKOFF: Duration = Duration::from_secs(10 * 60);
/// 进度广播节流：下载可能每秒上百个 chunk，全量 emit 会冲垮 webview。
const PROGRESS_THROTTLE: Duration = Duration::from_millis(250);

// ─── 对外状态 ────────────────────────────────────────────────────────────────

/// 更新状态机的九个阶段（与前端 `UpdatePhase` 一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdatePhase {
    /// 未做过任何检查（或已重置）。
    Idle,
    /// 正在请求 manifest。
    Checking,
    /// 已是最新。
    UpToDate,
    /// 有可用新版本，等用户决定。
    Available,
    /// 正在下载（带进度）。
    Downloading,
    /// 下载完成，等用户点「安装并重启」。
    Downloaded,
    /// 正在安装（随后会重启/退出，用户看到的最后状态）。
    Installing,
    /// 出错（可能可重试）。
    Error,
    /// 本机/本构建不具备更新能力（未配置公钥、开发模式安装等）。
    Unsupported,
}

impl UpdatePhase {
    /// 是否占着「不能被新检查/新下载覆盖」的状态。
    ///
    /// `Downloaded` **也算**：下载完成后如果允许重新检查，`available` 与进度会被
    /// 清掉、已下载字节会和后端 pending 脱钩 —— 等待安装期间必须冻结。
    /// 解冻出口只有三个：安装成功、明确取消（`reset`）、安装失败后的重置。
    fn is_busy(self) -> bool {
        matches!(
            self,
            UpdatePhase::Checking
                | UpdatePhase::Downloading
                | UpdatePhase::Downloaded
                | UpdatePhase::Installing
        )
    }
}

/// 一个可用的新版本（只暴露界面需要的字段）。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableUpdate {
    pub version: String,
    pub current_version: String,
    /// 更新说明（Markdown / 纯文本，由 manifest 的 `notes` 提供）。
    pub notes: Option<String>,
    /// 发布时刻（ISO8601）。
    pub date: Option<String>,
}

/// 下载进度。
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub downloaded: u64,
    /// manifest / 响应头没给总长时为 None。
    pub total: Option<u64>,
    /// 0–100；总长未知时为 None（前端显示不确定进度条）。
    pub percent: Option<u8>,
}

/// 下载进度的累计器（纯逻辑，可直接测）。
///
/// 🚨 Tauri updater 的 `on_chunk` 回调参数是**当前块长度**（chunk_length），
/// **不是**累计下载量 —— 官方 Rust 示例都要自己在闭包里累加。这里抽成结构：
/// - 真实后端不再手写（避免再次把 chunk 误当累计量）；
/// - 累加 / 单调 / 溢出 / 钳位语义有独立单测。
#[derive(Debug, Clone, Copy, Default)]
pub struct DownloadAccumulator {
    downloaded: u64,
}

impl DownloadAccumulator {
    /// 吃进一个 chunk（块长度），返回 `(累计下载量, 官方回调给的总长)`。
    ///
    /// `saturating_add` 防溢出：即使 total/chunk 出现异常大值，累计量也只会
    /// 饱和在 `u64::MAX`，不会回绕变小（那会让进度条「倒退」）。
    pub fn on_chunk(&mut self, chunk_len: usize, total: Option<u64>) -> (u64, Option<u64>) {
        self.downloaded = self.downloaded.saturating_add(chunk_len as u64);
        (self.downloaded, total)
    }

    pub fn downloaded(&self) -> u64 {
        self.downloaded
    }
}

/// 百分比：0–100（钳位）；total 缺失或为 0 → `None`（不确定进度，**绝不除零**）。
pub fn percent_of(downloaded: u64, total: Option<u64>) -> Option<u8> {
    let total = total?;
    if total == 0 {
        return None;
    }
    // 用 u128 做中间量：`downloaded * 100` 在 u64 下会溢出（total 接近 u64::MAX 时），
    // 溢出会 panic（debug）/ 回绕（release，进度直接乱跳）。
    let percent = (downloaded.min(total) as u128) * 100 / (total as u128);
    Some(percent.min(100) as u8)
}

/// 供前端渲染的完整快照。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSnapshot {
    pub phase: UpdatePhase,
    pub current_version: String,
    pub available: Option<AvailableUpdate>,
    pub progress: Option<DownloadProgress>,
    pub error: Option<String>,
    /// 用户点过「稍后提醒」的版本号。
    pub dismissed_version: Option<String>,
    /// `available` 是否正是被忽略的那个版本（前端据此隐藏横幅，但设置页仍可见）。
    pub suppressed: bool,
    /// 上次成功检查时刻（ISO8601）。
    pub last_checked_at: Option<String>,
    /// 是否开发模式（安装被禁用，仅供界面提示）。
    pub dev_mode: bool,
    /// 本构建能否接收更新；false 时看 `unsupported_reason`。
    pub supported: bool,
    pub unsupported_reason: Option<String>,
    /// 当前是否允许发起检查（未在检查/下载/安装）。
    pub can_check: bool,
    /// 当前是否允许下载（处于 available 或可重试的 error）。
    pub can_download: bool,
    /// 当前是否允许安装（下载完成）。
    pub can_install: bool,
    /// 出错后是否可以重试下载。
    pub can_retry_download: bool,
}

impl UpdateSnapshot {
    fn initial(current_version: String, dev_mode: bool) -> Self {
        Self {
            phase: UpdatePhase::Idle,
            current_version,
            available: None,
            progress: None,
            error: None,
            dismissed_version: None,
            suppressed: false,
            last_checked_at: None,
            dev_mode,
            supported: true,
            unsupported_reason: None,
            can_check: true,
            can_download: false,
            can_install: false,
            can_retry_download: false,
        }
    }

    /// 由阶段推导派生字段（**唯一**推导点，避免前后端各写一套）。
    fn refresh_flags(&mut self) {
        let busy = self.phase.is_busy();
        self.suppressed = match (&self.available, &self.dismissed_version) {
            (Some(a), Some(d)) => &a.version == d,
            _ => false,
        };
        self.can_check = self.supported && !busy;
        self.can_download = self.supported
            && (self.phase == UpdatePhase::Available
                || (self.phase == UpdatePhase::Error && self.can_retry_download));
        self.can_install = self.supported && self.phase == UpdatePhase::Downloaded;
        if self.phase != UpdatePhase::Error {
            // 非错误态不保留旧错误文案（否则界面会同时显示「已下载」和上次失败原因）
            self.error = None;
        }
        if self.phase != UpdatePhase::Downloading && self.phase != UpdatePhase::Downloaded {
            self.progress = None;
        }
    }
}

// ─── 后端抽象（真实实现 = tauri-plugin-updater；测试 = 脚本化桩）──────────────

pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
pub type ProgressFn = Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

/// 更新后端。真实实现见 `TauriUpdaterBackend`（在 `lib.rs` 里构造）。
///
/// 抽出 trait 的目的：**状态机不依赖真实 Release 就能测**（任务要求 14 个场景
/// 全部可用脚本化桩覆盖）。
pub trait UpdateBackend: Send + Sync + 'static {
    /// 当前安装版本（来自 Tauri app 的 package 版本）。
    fn current_version(&self) -> String;
    /// 开发模式：检查可以跑，但安装必须被拒绝。
    fn is_dev(&self) -> bool;
    /// 本构建是否配置了可用的更新源（pubkey + endpoints）。
    ///
    /// `Err(reason)` → 状态机直接进入 `Unsupported(reason)`，不发请求、不装东西。
    fn availability(&self) -> Result<(), String>;
    /// 请求 manifest。`Ok(None)` = 已是最新。
    fn check<'a>(&'a self) -> BoxFuture<'a, Result<Option<AvailableUpdate>, String>>;
    /// 下载（内部必须完成签名校验，校验失败返回 Err）。
    fn download<'a>(&'a self, progress: ProgressFn) -> BoxFuture<'a, Result<(), String>>;
    /// 安装已下载的更新包。
    fn install<'a>(&'a self) -> BoxFuture<'a, Result<(), String>>;
    /// 安装后的进程收尾：macOS 重新拉起；Windows 交给安装器（只退出）。
    fn after_install<'a>(&'a self) -> BoxFuture<'a, Result<(), String>>;
    /// 明确放弃当前更新（清 pending 与已下载字节）。
    fn clear(&self);
}

/// 安装前的持久化 / 清理钩子。返回 Err 则**中止安装**。
///
/// 异步：钩子里要停掉 HTTP / mDNS（tokio 锁），而安装流程本身就在 async 上下文里，
/// 用 `async_runtime::block_on` 会直接 panic（"Cannot start a runtime within a runtime"）。
pub type PreInstallHook = Arc<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>;
/// 状态变化广播。
pub type SnapshotSink = Arc<dyn Fn(&UpdateSnapshot) + Send + Sync>;

// ─── 管理器 ──────────────────────────────────────────────────────────────────

pub struct UpdateManager {
    backend: Arc<dyn UpdateBackend>,
    state: Mutex<UpdateSnapshot>,
    /// 串行化所有「会改变状态的操作」。`try_lock` 失败 = 已有任务在跑 → 直接拒绝，
    /// 这正是「下载中不得重复发起下载/检查」的实现方式（而不是靠界面禁用按钮）。
    op_lock: tokio::sync::Mutex<()>,
    sink: Mutex<Option<SnapshotSink>>,
    pre_install: Mutex<Option<PreInstallHook>>,
    suspend: Mutex<Option<SuspendHook>>,
    resume: Mutex<Option<ResumeHook>>,
    /// 记住「稍后提醒」与上次检查时间（重启后仍然有效）。
    store_path: PathBuf,
    last_check: Mutex<Option<Instant>>,
    /// 上次检查**失败**的时刻（只影响自动检查的短退避，不落盘）。
    last_failure: Mutex<Option<Instant>>,
    last_progress_emit: Mutex<Option<Instant>>,
}

/// 安装前「停后台服务」的钩子（数据检查之外的第二步）。
///
/// 必须独立于 [`PreInstallHook`]：数据检查失败时服务还没停、无需恢复；
/// 只有停了服务之后安装失败，才需要 [`ResumeHook`] 把服务拉回来。
pub type SuspendHook = Arc<dyn Fn() -> BoxFuture<'static, Result<(), String>> + Send + Sync>;
/// 安装失败后的服务恢复钩子。**必须幂等**（实现方负责，见 `lifecycle.rs`）。
pub type ResumeHook = Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>;

/// `update.json` 的落盘结构（**不含任何凭据**，只有版本号与时间）。
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct StoredUpdateState {
    #[serde(rename = "dismissedVersion", skip_serializing_if = "Option::is_none")]
    dismissed_version: Option<String>,
    #[serde(rename = "lastCheckedAt", skip_serializing_if = "Option::is_none")]
    last_checked_at: Option<String>,
}

impl UpdateManager {
    pub fn new(backend: Arc<dyn UpdateBackend>, store_path: PathBuf) -> Arc<Self> {
        let mut snapshot = UpdateSnapshot::initial(backend.current_version(), backend.is_dev());
        if let Err(reason) = backend.availability() {
            snapshot.phase = UpdatePhase::Unsupported;
            snapshot.supported = false;
            snapshot.unsupported_reason = Some(reason);
        } else if let Some(stored) = load_store(&store_path) {
            snapshot.dismissed_version = stored.dismissed_version;
            snapshot.last_checked_at = stored.last_checked_at;
        }
        snapshot.refresh_flags();
        Arc::new(Self {
            backend,
            state: Mutex::new(snapshot),
            op_lock: tokio::sync::Mutex::new(()),
            sink: Mutex::new(None),
            pre_install: Mutex::new(None),
            store_path,
            last_check: Mutex::new(None),
            last_failure: Mutex::new(None),
            suspend: Mutex::new(None),
            resume: Mutex::new(None),
            last_progress_emit: Mutex::new(None),
        })
    }

    pub fn set_sink(&self, sink: SnapshotSink) {
        *self.sink.lock().expect("update sink poisoned") = Some(sink);
    }

    pub fn set_pre_install_hook(&self, hook: PreInstallHook) {
        *self.pre_install.lock().expect("update hook poisoned") = Some(hook);
    }

    pub fn set_suspend_hook(&self, hook: SuspendHook) {
        *self.suspend.lock().expect("suspend hook poisoned") = Some(hook);
    }

    pub fn set_resume_hook(&self, hook: ResumeHook) {
        *self.resume.lock().expect("resume hook poisoned") = Some(hook);
    }

    pub fn snapshot(&self) -> UpdateSnapshot {
        self.state.lock().expect("update state poisoned").clone()
    }

    fn mutate<F: FnOnce(&mut UpdateSnapshot)>(&self, f: F) {
        let snap = {
            let mut guard = self.state.lock().expect("update state poisoned");
            f(&mut guard);
            guard.refresh_flags();
            guard.clone()
        };
        if let Some(sink) = self.sink.lock().expect("update sink poisoned").as_ref() {
            sink(&snap);
        }
    }

    /// 检查更新。`manual = true` 绕过 24h 缓存与失败退避（但不绕过互斥/冻结）。
    pub async fn check(self: Arc<Self>, manual: bool) -> UpdateSnapshot {
        let Ok(_guard) = self.op_lock.try_lock() else {
            // 已有任务在跑：保持现状，不去打断它。
            return self.snapshot();
        };
        let snap = self.snapshot();
        // 已下载待安装：重新检查会清掉 available/进度、让已下载字节与 pending
        // 脱钩 —— 冻结，直到安装成功 / 明确取消 / 失败重置。
        if snap.phase == UpdatePhase::Downloaded {
            return snap;
        }
        if !snap.supported {
            return snap;
        }
        if !manual && self.should_skip_auto_check() {
            return self.snapshot();
        }

        self.mutate(|s| {
            s.phase = UpdatePhase::Checking;
            s.available = None;
            s.progress = None;
            s.error = None;
        });
        match self.backend.check().await {
            Ok(None) => self.mutate(|s| {
                s.phase = UpdatePhase::UpToDate;
                s.available = None;
                s.can_retry_download = false;
            }),
            Ok(Some(update)) => self.mutate(|s| {
                s.phase = UpdatePhase::Available;
                s.available = Some(update);
                s.can_retry_download = false;
            }),
            Err(e) => {
                // 🚨 失败不进 24h 成功缓存：只记一个短退避（内存），重启后
                // 首次自动检查照常重试。
                *self.last_failure.lock().expect("failure clock poisoned") = Some(Instant::now());
                self.mutate(|s| {
                    s.phase = UpdatePhase::Error;
                    s.error = Some(e);
                    s.can_retry_download = false;
                });
            }
        }
        // 只有真正拿到服务器答复（最新 / 有新版）才刷新 24h 缓存
        if matches!(
            self.snapshot().phase,
            UpdatePhase::UpToDate | UpdatePhase::Available
        ) {
            self.mark_checked();
            *self.last_failure.lock().expect("failure clock poisoned") = None;
        }
        self.snapshot()
    }

    /// 下载（必须由用户触发；重复调用会在互斥处被拒）。
    pub async fn download(self: Arc<Self>) -> UpdateSnapshot {
        let Ok(_guard) = self.op_lock.try_lock() else {
            return self.snapshot();
        };
        let snap = self.snapshot();
        let downloadable = snap.supported
            && (snap.phase == UpdatePhase::Available
                || (snap.phase == UpdatePhase::Error && snap.can_retry_download));
        if !downloadable {
            return snap;
        }

        self.mutate(|s| {
            s.phase = UpdatePhase::Downloading;
            s.progress = Some(DownloadProgress {
                downloaded: 0,
                total: None,
                percent: None,
            });
            s.error = None;
        });

        let me = self.clone();
        let progress: ProgressFn = Arc::new(move |downloaded, total| {
            me.on_progress(downloaded, total);
        });
        match self.backend.download(progress).await {
            Ok(()) => self.mutate(|s| {
                s.phase = UpdatePhase::Downloaded;
                s.progress = s.progress.map(|p| DownloadProgress {
                    downloaded: p.total.unwrap_or(p.downloaded),
                    total: p.total,
                    percent: Some(100),
                });
            }),
            Err(e) => self.mutate(|s| {
                s.phase = UpdatePhase::Error;
                s.error = Some(e);
                s.can_retry_download = true;
            }),
        }
        self.snapshot()
    }

    /// 安装并收尾。**先持久化，后安装**；持久化失败直接中止。
    pub async fn install(self: Arc<Self>) -> UpdateSnapshot {
        let Ok(_guard) = self.op_lock.try_lock() else {
            return self.snapshot();
        };
        let snap = self.snapshot();
        if !snap.supported || snap.phase != UpdatePhase::Downloaded {
            return snap;
        }
        if self.backend.is_dev() {
            self.mutate(|s| {
                s.phase = UpdatePhase::Error;
                s.error = Some("开发模式不执行安装，请用正式构建验证更新流程".to_string());
                s.can_retry_download = false;
            });
            return self.snapshot();
        }

        // 1) 安装前持久化检查（失败就**不装**：宁可让用户重试，也不要在
        //    数据没落盘时把应用换掉）。
        //    注意：这一步**不**停任何服务 —— 检查失败时应用必须原样可用。
        //
        // ⚠️ 必须先把 hook 取出来再 await：`if let Some(h) = self.lock().clone() {}`
        // 写法里的 MutexGuard 临时值会活到整个 if-let 结束（Rust 2021），
        // 跨 await 持有非 Send 的 std guard 会让整个 command future 不 Send。
        let hook = self
            .pre_install
            .lock()
            .expect("update hook poisoned")
            .clone();
        if let Some(hook) = hook {
            if let Err(e) = hook().await {
                self.mutate(|s| {
                    s.phase = UpdatePhase::Error;
                    s.error = Some(format!("安装前数据持久化失败，已取消更新：{e}"));
                    s.can_retry_download = false;
                });
                return self.snapshot();
            }
        }

        // 2) 停后台服务（HTTP / mDNS）。停失败同样不装。
        //    🚨 从这里开始，任何失败路径都必须走 `restore_services`：
        //    应用还活着而手机端连不上，比「更新失败」严重得多。
        let suspend = self.suspend.lock().expect("suspend hook poisoned").clone();
        let services_stopped = suspend.is_some();
        if let Some(suspend) = suspend {
            if let Err(e) = suspend().await {
                self.mutate(|s| {
                    s.phase = UpdatePhase::Error;
                    s.error = Some(format!("安装前停止后台服务失败，已取消更新：{e}"));
                    s.can_retry_download = false;
                });
                return self.snapshot();
            }
        }

        // 3) 安装
        self.mutate(|s| {
            s.phase = UpdatePhase::Installing;
            s.progress = None;
            s.error = None;
        });
        if let Err(e) = self.backend.install().await {
            if services_stopped {
                self.restore_services().await;
            }
            self.mutate(|s| {
                s.phase = UpdatePhase::Error;
                s.error = Some(format!("安装失败：{e}"));
                s.can_retry_download = true;
            });
            return self.snapshot();
        }

        // 4) 收尾（macOS 重启不会返回；Windows 退出进程）。
        //    只有「收尾失败且进程还活着」才需要恢复服务。
        if let Err(e) = self.backend.after_install().await {
            if services_stopped {
                self.restore_services().await;
            }
            self.mutate(|s| {
                s.phase = UpdatePhase::Error;
                s.error = Some(format!("更新已安装，但重启失败：{e}。请手动重启应用。"));
                s.can_retry_download = false;
            });
        }
        self.snapshot()
    }

    /// 安装失败后的服务恢复（幂等钩子，见 `lifecycle.rs` 的实现）。
    ///
    /// 恢复失败**不**覆盖原始错误（那是用户更需要知道的事），只追加日志。
    async fn restore_services(&self) {
        let resume = self.resume.lock().expect("resume hook poisoned").clone();
        if let Some(resume) = resume {
            resume().await;
        }
    }

    /// 明确放弃当前更新：清掉 pending 与已下载字节，回到 Idle。
    ///
    /// 这是「下载完成后想重新检查」的**唯一**合法出口之一
    /// （另外两个：安装成功、安装失败后的重置）。`dismissed_version` 保留 ——
    /// 「稍后提醒」的语义不应被取消更新顺带清掉。
    pub async fn reset(self: Arc<Self>) -> UpdateSnapshot {
        let Ok(_guard) = self.op_lock.try_lock() else {
            return self.snapshot();
        };
        self.backend.clear();
        self.mutate(|s| {
            s.phase = if s.supported {
                UpdatePhase::Idle
            } else {
                UpdatePhase::Unsupported
            };
            s.available = None;
            s.progress = None;
            s.error = None;
            s.can_retry_download = false;
        });
        self.snapshot()
    }

    /// 记住「稍后提醒」的版本号：后续更高版本仍会提醒。
    pub fn dismiss(&self, version: &str) -> UpdateSnapshot {
        let version = version.trim().to_string();
        if version.is_empty() {
            return self.snapshot();
        }
        self.mutate(|s| s.dismissed_version = Some(version));
        self.persist();
        self.snapshot()
    }

    fn on_progress(&self, downloaded: u64, total: Option<u64>) {
        let now = Instant::now();
        let due = {
            let mut last = self
                .last_progress_emit
                .lock()
                .expect("progress clock poisoned");
            match *last {
                Some(t) if now.duration_since(t) < PROGRESS_THROTTLE => false,
                _ => {
                    *last = Some(now);
                    true
                }
            }
        };
        if !due {
            return;
        }
        self.mutate(|s| {
            s.phase = UpdatePhase::Downloading;
            s.progress = Some(DownloadProgress {
                downloaded,
                total,
                percent: percent_of(downloaded, total),
            });
        });
    }

    fn should_skip_auto_check(&self) -> bool {
        // 本次进程内刚检查过（成功）
        if let Some(t) = *self.last_check.lock().expect("check clock poisoned") {
            if t.elapsed() < CHECK_CACHE {
                return true;
            }
        }
        // 刚失败过：短退避，避免启动后对着断网环境连打请求
        if let Some(t) = *self.last_failure.lock().expect("failure clock poisoned") {
            if t.elapsed() < FAILURE_BACKOFF {
                return true;
            }
        }
        // 上次进程也检查过（落盘的 lastCheckedAt 仍在 24h 内）
        let stored = load_store(&self.store_path);
        let Some(ts) = stored.and_then(|s| s.last_checked_at) else {
            return false;
        };
        match chrono::DateTime::parse_from_rfc3339(&ts) {
            Ok(dt) => {
                let age = chrono::Utc::now().signed_duration_since(dt.with_timezone(&chrono::Utc));
                age < chrono::Duration::seconds(CHECK_CACHE.as_secs() as i64)
            }
            Err(_) => false,
        }
    }

    fn mark_checked(&self) {
        *self.last_check.lock().expect("check clock poisoned") = Some(Instant::now());
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        self.mutate(|s| s.last_checked_at = Some(at.clone()));
        self.persist_with_last_checked(Some(at));
    }

    fn persist(&self) {
        let last = self
            .state
            .lock()
            .expect("update state poisoned")
            .last_checked_at
            .clone();
        self.persist_with_last_checked(last);
    }

    fn persist_with_last_checked(&self, last_checked_at: Option<String>) {
        let dismissed = self
            .state
            .lock()
            .expect("update state poisoned")
            .dismissed_version
            .clone();
        let data = StoredUpdateState {
            dismissed_version: dismissed,
            last_checked_at,
        };
        if let Ok(json) = serde_json::to_string_pretty(&data) {
            if let Some(parent) = self.store_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // 极小的配置文件，直接原子替换即可
            let tmp = self.store_path.with_extension("json.tmp");
            if std::fs::write(&tmp, json).is_ok()
                && std::fs::rename(&tmp, &self.store_path).is_err()
            {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

fn load_store(path: &PathBuf) -> Option<StoredUpdateState> {
    let data = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&data).ok()
}

// ─── 真实后端：tauri-plugin-updater ─────────────────────────────────────────

/// 官方 updater 插件的适配层。
///
/// 这里**只做转发**：签名校验、更新包解压、Windows 安装器调用全部由插件完成。
/// 我们额外持有的只有两样东西：`check` 得到的 `Update`（下载/安装都要它）与
/// 已下载的字节（`install` 需要）。
pub struct TauriUpdaterBackend {
    app: tauri::AppHandle,
    pending: Mutex<Option<tauri_plugin_updater::Update>>,
    downloaded: Mutex<Option<Vec<u8>>>,
}

impl TauriUpdaterBackend {
    pub fn new(app: tauri::AppHandle) -> Self {
        Self {
            app,
            pending: Mutex::new(None),
            downloaded: Mutex::new(None),
        }
    }

    /// 检查 `plugins.updater` 是否具备可用配置。
    ///
    /// 空 `pubkey` = 没法验证签名 = 装了也不可信 → 整个功能进 `unsupported`。
    /// 这一条是**故意**做成显式状态而不是悄悄失败：维护者忘了配密钥时，
    /// 界面会直接告诉他「更新未配置」，而不是让用户以为「已经是最新版本」。
    fn config_problem(app: &tauri::AppHandle) -> Option<String> {
        let plugins = &app.config().plugins.0;
        let Some(cfg) = plugins.get("updater") else {
            return Some("未配置更新插件（plugins.updater）".to_string());
        };
        let pubkey = cfg
            .get("pubkey")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if pubkey.is_empty() {
            return Some(
                "未配置更新公钥（plugins.updater.pubkey）：无法校验更新包签名，应用内更新已禁用"
                    .to_string(),
            );
        }
        let endpoints = cfg
            .get("endpoints")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter(|v| v.is_string()).count())
            .unwrap_or(0);
        if endpoints == 0 {
            return Some("未配置更新地址（plugins.updater.endpoints）".to_string());
        }
        None
    }

    fn updater(&self) -> Result<tauri_plugin_updater::Updater, String> {
        use tauri_plugin_updater::UpdaterExt;
        self.app
            .updater()
            .map_err(|e| format!("初始化更新器失败：{e}"))
    }
}

impl UpdateBackend for TauriUpdaterBackend {
    fn current_version(&self) -> String {
        self.app.package_info().version.to_string()
    }

    fn is_dev(&self) -> bool {
        cfg!(debug_assertions)
    }

    fn availability(&self) -> Result<(), String> {
        Self::config_problem(&self.app).map_or(Ok(()), Err)
    }

    fn check<'a>(&'a self) -> BoxFuture<'a, Result<Option<AvailableUpdate>, String>> {
        Box::pin(async move {
            let updater = self.updater()?;
            let found = updater
                .check()
                .await
                .map_err(|e| format!("检查更新失败：{e}"))?;
            match found {
                None => {
                    *self.pending.lock().expect("pending update poisoned") = None;
                    Ok(None)
                }
                Some(update) => {
                    let info = AvailableUpdate {
                        version: update.version.clone(),
                        current_version: update.current_version.clone(),
                        notes: update.body.clone(),
                        date: update.date.map(|d| d.to_string()),
                    };
                    *self.pending.lock().expect("pending update poisoned") = Some(update);
                    Ok(Some(info))
                }
            }
        })
    }

    fn download<'a>(&'a self, progress: ProgressFn) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let update = self
                .pending
                .lock()
                .expect("pending update poisoned")
                .clone()
                .ok_or_else(|| "没有待下载的更新，请先检查更新".to_string())?;
            // 插件在 download 内部做签验：校验失败会直接返回 Err（不会落到 install）。
            //
            // 🚨 回调参数是**当前块长度**不是累计量（官方 Rust 示例都要自己累加），
            // 这里用 DownloadAccumulator 累加后上报 —— 直接把 chunk 当累计量
            // 会让进度条永远停在 1% 附近抖动。
            let mut acc = DownloadAccumulator::default();
            let bytes = update
                .download(
                    move |chunk: usize, total: Option<u64>| {
                        let (downloaded, total) = acc.on_chunk(chunk, total);
                        progress(downloaded, total);
                    },
                    || {},
                )
                .await
                .map_err(|e| format!("下载或验签失败：{e}"))?;
            *self.downloaded.lock().expect("downloaded bytes poisoned") = Some(bytes);
            Ok(())
        })
    }

    fn install<'a>(&'a self) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let update = self
                .pending
                .lock()
                .expect("pending update poisoned")
                .clone()
                .ok_or_else(|| "没有待安装的更新".to_string())?;
            let bytes = self
                .downloaded
                .lock()
                .expect("downloaded bytes poisoned")
                .take()
                .ok_or_else(|| "更新包不存在，请重新下载".to_string())?;
            // install 是阻塞的（macOS 替换 app bundle / Windows 拉起安装器）
            tauri::async_runtime::spawn_blocking(move || update.install(bytes))
                .await
                .map_err(|e| format!("安装任务异常：{e}"))?
                .map_err(|e| format!("安装失败：{e}"))
        })
    }

    fn clear(&self) {
        *self.pending.lock().expect("pending update poisoned") = None;
        *self.downloaded.lock().expect("downloaded bytes poisoned") = None;
    }

    fn after_install<'a>(&'a self) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
            {
                // macOS：更新包是 .app.tar.gz，插件已替换 bundle；必须重新拉起进程。
                // `app.restart()` 会 re-exec 当前 .app 并退出旧进程（永不返回）。
                let app = self.app.clone();
                let _ = tauri::async_runtime::spawn_blocking(move || app.restart()).await;
                Ok(())
            }
            #[cfg(not(target_os = "macos"))]
            {
                // Windows：NSIS 安装器自己会重启应用。这里只退出，
                // **不能**再调一次 relaunch，否则会和安装器抢启动（官方文档明确提醒）。
                self.app.exit(0);
                Ok(())
            }
        })
    }
}

// ─── 测试：脚本化后端 ────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Scripted {
        dev: std::sync::atomic::AtomicBool,
        unconfigured: Mutex<Option<String>>,
        check_result: Mutex<Result<Option<AvailableUpdate>, String>>,
        download_results: Mutex<Vec<Result<(), String>>>,
        install_result: Mutex<Result<(), String>>,
        after_install_result: Mutex<Result<(), String>>,
        progress_total: Mutex<Option<u64>>,
        checks: AtomicUsize,
        downloads: AtomicUsize,
        installs: AtomicUsize,
        after_installs: AtomicUsize,
        clears: AtomicUsize,
    }

    impl Scripted {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                dev: std::sync::atomic::AtomicBool::new(false),
                unconfigured: Mutex::new(None),
                check_result: Mutex::new(Ok(None)),
                download_results: Mutex::new(Vec::new()),
                install_result: Mutex::new(Ok(())),
                after_install_result: Mutex::new(Ok(())),
                progress_total: Mutex::new(None),
                checks: AtomicUsize::new(0),
                downloads: AtomicUsize::new(0),
                installs: AtomicUsize::new(0),
                after_installs: AtomicUsize::new(0),
                clears: AtomicUsize::new(0),
            })
        }
        fn set_total(&self, total: Option<u64>) {
            *self.progress_total.lock().unwrap() = total;
        }
    }

    fn available(version: &str) -> AvailableUpdate {
        AvailableUpdate {
            version: version.to_string(),
            current_version: "0.1.0".to_string(),
            notes: Some("fixes".to_string()),
            date: Some("2026-12-05T00:00:00Z".to_string()),
        }
    }

    impl UpdateBackend for Scripted {
        fn current_version(&self) -> String {
            "0.1.0".to_string()
        }
        fn is_dev(&self) -> bool {
            self.dev.load(Ordering::SeqCst)
        }
        fn availability(&self) -> Result<(), String> {
            match self.unconfigured.lock().unwrap().as_ref() {
                Some(r) => Err(r.clone()),
                None => Ok(()),
            }
        }
        fn check<'a>(&'a self) -> BoxFuture<'a, Result<Option<AvailableUpdate>, String>> {
            Box::pin(async move {
                self.checks.fetch_add(1, Ordering::SeqCst);
                self.check_result.lock().unwrap().clone()
            })
        }
        fn download<'a>(&'a self, progress: ProgressFn) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                self.downloads.fetch_add(1, Ordering::SeqCst);
                let total = *self.progress_total.lock().unwrap();
                // 模拟两块进度（总长已知时按比例；未知时按字节数）
                progress(0, total);
                progress(total.unwrap_or(50) / 2, total);
                progress(total.unwrap_or(50), total);
                let next = {
                    let mut queue = self.download_results.lock().unwrap();
                    if queue.is_empty() {
                        Ok(())
                    } else {
                        queue.remove(0)
                    }
                };
                next
            })
        }
        fn install<'a>(&'a self) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                self.installs.fetch_add(1, Ordering::SeqCst);
                self.install_result.lock().unwrap().clone()
            })
        }
        fn after_install<'a>(&'a self) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                self.after_installs.fetch_add(1, Ordering::SeqCst);
                self.after_install_result.lock().unwrap().clone()
            })
        }
        fn clear(&self) {
            self.clears.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// 把「上次失败」时刻往前拨（模拟退避窗口到期，避免测试睡 10 分钟）。
    fn age_failure(m: &UpdateManager, age: Duration) {
        *m.last_failure.lock().unwrap() = Instant::now().checked_sub(age);
    }

    fn manager(backend: Arc<Scripted>) -> (Arc<UpdateManager>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "brewping-upd-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("update.json");
        (UpdateManager::new(backend, path.clone()), path)
    }

    fn set_available(b: &Scripted, v: &str) {
        *b.check_result.lock().unwrap() = Ok(Some(available(v)));
    }

    // TC-UP-01  已是最新 → up-to-date，且不带 available
    #[tokio::test]
    async fn up_to_date_when_no_release() {
        let b = Scripted::new();
        let (m, _p) = manager(b.clone());
        let snap = m.clone().check(true).await;
        assert_eq!(snap.phase, UpdatePhase::UpToDate);
        assert!(snap.available.is_none());
        assert_eq!(b.checks.load(Ordering::SeqCst), 1);
        assert!(snap.can_check, "检查完应允许再查");
        assert!(!snap.can_download);
    }

    // TC-UP-02  存在新版本 → available，带版本/说明/日期，可下载不可安装
    #[tokio::test]
    async fn available_when_release_exists() {
        let b = Scripted::new();
        set_available(&b, "0.2.0");
        let (m, _p) = manager(b);
        let snap = m.clone().check(true).await;
        assert_eq!(snap.phase, UpdatePhase::Available);
        let a = snap.available.as_ref().unwrap();
        assert_eq!(a.version, "0.2.0");
        assert_eq!(a.notes.as_deref(), Some("fixes"));
        assert!(snap.can_download);
        assert!(!snap.can_install, "没下载前不能安装");
    }

    // TC-UP-03  检查网络失败 → error（可再检查，不可直接下载）
    #[tokio::test]
    async fn check_network_error() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Err("network unreachable".to_string());
        let (m, _p) = manager(b);
        let snap = m.clone().check(true).await;
        assert_eq!(snap.phase, UpdatePhase::Error);
        assert_eq!(snap.error.as_deref(), Some("network unreachable"));
        assert!(snap.can_check, "网络失败后必须能重试检查");
        assert!(!snap.can_download);
        assert!(!snap.can_retry_download);
    }

    // TC-UP-04  「稍后提醒」记住版本；更高版本仍要提醒
    #[tokio::test]
    async fn dismiss_is_per_version() {
        let b = Scripted::new();
        set_available(&b, "0.2.0");
        let (m, path) = manager(b.clone());
        let snap = m.clone().check(true).await;
        assert!(!snap.suppressed);

        let snap = m.dismiss("0.2.0");
        assert_eq!(snap.dismissed_version.as_deref(), Some("0.2.0"));
        assert!(snap.suppressed, "被忽略的版本不应再显示横幅");

        // 更高版本 → 重新提醒
        set_available(&b, "0.3.0");
        let snap = m.clone().check(true).await;
        assert_eq!(snap.available.as_ref().unwrap().version, "0.3.0");
        assert!(!snap.suppressed, "更高版本必须重新提醒");

        // 忽略记录要能跨进程（落盘）
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("\"dismissedVersion\""),
            "落盘字段名应为 camelCase: {raw}"
        );
        let _ = std::fs::remove_file(path);
    }

    // TC-UP-05  下载：阶段流转 downloading → downloaded，进度百分比正确
    #[tokio::test]
    async fn download_progress_and_completion() {
        let b = Scripted::new();
        b.set_total(Some(200));
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;

        let snap = m.clone().download().await;
        assert_eq!(snap.phase, UpdatePhase::Downloaded);
        let p = snap.progress.unwrap();
        assert_eq!(p.total, Some(200));
        assert_eq!(p.percent, Some(100));
        assert!(snap.can_install);
        assert!(!snap.can_download, "下载完不该再显示下载按钮");
    }

    // TC-UP-06  下载失败 → error + canRetryDownload；重试成功后进入 downloaded
    #[tokio::test]
    async fn download_failure_then_retry() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        *b.download_results.lock().unwrap() = vec![Err("signature mismatch".to_string()), Ok(())];
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;

        let snap = m.clone().download().await;
        assert_eq!(snap.phase, UpdatePhase::Error);
        assert!(snap.can_retry_download);
        assert!(!snap.can_install, "失败的下载不能安装");

        let snap = m.clone().download().await;
        assert_eq!(snap.phase, UpdatePhase::Downloaded);
        assert!(snap.can_install);
        assert_eq!(b.downloads.load(Ordering::SeqCst), 2);
    }

    // TC-UP-07  ★ 签名校验失败（作为下载错误的一种）不得进入可安装态
    #[tokio::test]
    async fn signature_failure_never_reaches_installable() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        *b.download_results.lock().unwrap() =
            vec![Err("signature verification failed".to_string())];
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;
        let snap = m.clone().download().await;
        assert_eq!(snap.phase, UpdatePhase::Error);
        assert!(!snap.can_install);
        let snap = m.clone().install().await;
        assert_eq!(
            snap.phase,
            UpdatePhase::Error,
            "未下载成功时 install 必须是空操作"
        );
        assert_eq!(b.installs.load(Ordering::SeqCst), 0);
    }

    // TC-UP-08  ★ 安装前持久化失败 → 取消安装，绝不调用后端 install
    #[tokio::test]
    async fn pre_install_failure_aborts_install() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;
        m.clone().download().await;

        let called = Arc::new(AtomicUsize::new(0));
        let flag = called.clone();
        m.set_pre_install_hook(Arc::new(move || {
            let flag = flag.clone();
            Box::pin(async move {
                flag.fetch_add(1, Ordering::SeqCst);
                Err("disk full".to_string())
            })
        }));
        let snap = m.clone().install().await;
        assert_eq!(snap.phase, UpdatePhase::Error);
        assert!(snap.error.as_deref().unwrap().contains("持久化失败"));
        assert_eq!(
            b.installs.load(Ordering::SeqCst),
            0,
            "持久化失败必须中止安装"
        );
        assert_eq!(called.load(Ordering::SeqCst), 1);
    }

    // TC-UP-09  安装成功 → installing，随后调用收尾（macOS relaunch / Windows exit）
    #[tokio::test]
    async fn install_reaches_after_install_hook() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;
        m.clone().download().await;
        let snap = m.clone().install().await;
        assert_eq!(snap.phase, UpdatePhase::Installing);
        assert_eq!(b.installs.load(Ordering::SeqCst), 1);
        assert_eq!(b.after_installs.load(Ordering::SeqCst), 1);
    }

    // TC-UP-10  开发模式：能检查能下载，但 install 必须被拒绝且不调用后端
    #[tokio::test]
    async fn dev_mode_blocks_install() {
        let backend = Scripted::new();
        backend.dev.store(true, Ordering::SeqCst);
        *backend.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        let (m, _p) = manager(backend.clone());
        let snap = m.clone().check(true).await;
        assert!(snap.dev_mode);
        m.clone().download().await;
        let snap = m.clone().install().await;
        assert_eq!(snap.phase, UpdatePhase::Error);
        assert!(snap.error.as_deref().unwrap().contains("开发模式"));
        assert_eq!(backend.installs.load(Ordering::SeqCst), 0);
    }

    // TC-UP-11  并发保护：下载中再点下载/检查都不会真的发起第二次调用
    #[tokio::test]
    async fn concurrent_operations_are_serialized() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;
        // 先占住操作锁，模拟「下载进行中」
        let guard = m.op_lock.lock().await;
        let snap_download = m.clone().download().await;
        let snap_check = m.clone().check(true).await;
        assert_eq!(
            snap_download.phase,
            UpdatePhase::Available,
            "忙时 download 应为空操作"
        );
        assert_eq!(
            snap_check.phase,
            UpdatePhase::Available,
            "忙时 check 应为空操作"
        );
        assert_eq!(b.downloads.load(Ordering::SeqCst), 0);
        drop(guard);
        // 解锁后可以正常下载
        let snap = m.clone().download().await;
        assert_eq!(snap.phase, UpdatePhase::Downloaded);
    }

    // TC-UP-12  未配置 pubkey / endpoints → unsupported（不请求、不下载、不安装）
    #[tokio::test]
    async fn unconfigured_updater_is_unsupported() {
        let backend = Scripted::new();
        *backend.unconfigured.lock().unwrap() =
            Some("未配置更新公钥（plugins.updater.pubkey）".to_string());
        let (m, _p) = manager(backend.clone());
        let snap = m.snapshot();
        assert_eq!(snap.phase, UpdatePhase::Unsupported);
        assert!(!snap.supported);
        assert!(snap.unsupported_reason.unwrap().contains("pubkey"));
        assert!(!snap.can_check);

        let snap = m.clone().check(true).await;
        assert_eq!(
            snap.phase,
            UpdatePhase::Unsupported,
            "unsupported 时检查是空操作"
        );
        assert_eq!(backend.checks.load(Ordering::SeqCst), 0);
    }

    // TC-UP-13  自动检查 24h 缓存：刚检查过时自动检查被跳过，手动检查照常
    #[tokio::test]
    async fn auto_check_respects_cache_manual_bypasses() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        let (m, path) = manager(b.clone());
        m.clone().check(true).await;
        assert_eq!(b.checks.load(Ordering::SeqCst), 1);

        let _ = m.clone().check(false).await;
        assert_eq!(b.checks.load(Ordering::SeqCst), 1, "24h 内自动检查应跳过");

        let _ = m.clone().check(true).await;
        assert_eq!(b.checks.load(Ordering::SeqCst), 2, "手动检查必须绕过缓存");
        let _ = std::fs::remove_file(path);
    }

    // TC-UP-14  安装失败 → error，并允许重新下载（而不是卡在 installing）
    #[tokio::test]
    async fn install_failure_is_recoverable() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        *b.install_result.lock().unwrap() = Err("installer crashed".to_string());
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;
        m.clone().download().await;
        let snap = m.clone().install().await;
        assert_eq!(snap.phase, UpdatePhase::Error);
        assert!(snap.can_retry_download, "安装失败后可重新下载再试");
    }

    // TC-UP-15  没有「可下载」前提时，download 是空操作（防止未检查就下载）
    #[tokio::test]
    async fn download_without_available_is_noop() {
        let b = Scripted::new();
        let (m, _p) = manager(b.clone());
        let snap = m.clone().download().await;
        assert_eq!(snap.phase, UpdatePhase::Idle);
        assert_eq!(b.downloads.load(Ordering::SeqCst), 0);
    }

    // TC-UP-16  「稍后提醒」落盘后重开进程仍然生效（客户端重启不解封）
    #[tokio::test]
    async fn dismissed_version_survives_restart() {
        let b = Scripted::new();
        set_available(&b, "0.2.0");
        let (m, path) = manager(b.clone());
        m.clone().check(true).await;
        m.dismiss("0.2.0");

        // 用同一路径重建 manager（模拟重启）
        let backend: Arc<dyn UpdateBackend> = b.clone();
        let m2 = UpdateManager::new(backend, path.clone());
        let snap = m2.snapshot();
        assert_eq!(
            snap.dismissed_version.as_deref(),
            Some("0.2.0"),
            "忽略记录必须跨进程保留"
        );
        let _ = std::fs::remove_file(path);
    }
    // ─── 下载进度累计（P1：chunk 不是累计量）─────────────────────────────────

    // TC-UP-17  ★ 多个 chunk 累加：官方回调给的是块长度，累计值必须逐块叠加
    #[test]
    fn accumulator_sums_chunk_lengths() {
        let mut acc = DownloadAccumulator::default();
        assert_eq!(acc.on_chunk(100, Some(1000)), (100, Some(1000)));
        assert_eq!(acc.on_chunk(250, Some(1000)), (350, Some(1000)));
        assert_eq!(acc.on_chunk(650, Some(1000)), (1000, Some(1000)));
        assert_eq!(acc.downloaded(), 1000);
    }

    // TC-UP-18  累计量单调不减，百分比单调不减且不超过 100
    #[test]
    fn accumulator_and_percent_are_monotonic() {
        let total = 10_000u64;
        let mut acc = DownloadAccumulator::default();
        let mut last_percent = 0u8;
        let mut last_downloaded = 0u64;
        for chunk in [1usize, 3, 96, 1000, 4000, 4899, 1] {
            let (downloaded, t) = acc.on_chunk(chunk, Some(total));
            assert!(downloaded >= last_downloaded, "累计量不能回退");
            last_downloaded = downloaded;
            let p = percent_of(downloaded, t).unwrap();
            assert!(p >= last_percent, "百分比不能回退");
            assert!(p <= 100, "百分比不能超过 100");
            last_percent = p;
        }
        assert_eq!(percent_of(last_downloaded, Some(total)), Some(100));
    }

    // TC-UP-19  total 未知 → 不确定进度（None），不猜测百分比
    #[test]
    fn unknown_total_yields_indeterminate_progress() {
        let mut acc = DownloadAccumulator::default();
        assert_eq!(acc.on_chunk(512, None), (512, None));
        assert_eq!(percent_of(acc.downloaded(), None), None);
    }

    // TC-UP-20  total = 0 不除零（服务器给 0 也不能 panic / 出现 NaN 语义）
    #[test]
    fn zero_total_does_not_divide_by_zero() {
        assert_eq!(percent_of(0, Some(0)), None);
        assert_eq!(percent_of(123, Some(0)), None);
    }

    // TC-UP-21  溢出保护：异常大的 chunk 只饱和，不回绕
    #[test]
    fn accumulator_saturates_on_overflow() {
        let mut acc = DownloadAccumulator::default();
        let (d, _) = acc.on_chunk(usize::MAX, Some(u64::MAX));
        let (d2, _) = acc.on_chunk(usize::MAX, Some(u64::MAX));
        assert!(d2 >= d, "饱和后不能变小");
        assert_eq!(percent_of(d2, Some(u64::MAX)), Some(100));
    }

    // TC-UP-22  ★ 下载结束必须是 100%（即使服务器没给 total）
    #[tokio::test]
    async fn finished_download_reports_hundred_percent() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        b.set_total(None); // 模拟 total 缺失
        let (m, _p) = manager(b);
        m.clone().check(true).await;
        let snap = m.clone().download().await;
        assert_eq!(snap.phase, UpdatePhase::Downloaded);
        assert_eq!(
            snap.progress.unwrap().percent,
            Some(100),
            "结束态必须显示 100%（前端据此收起不确定进度条）"
        );
    }

    // ─── 检查失败不缓存（P2）──────────────────────────────────────────────────

    // TC-UP-23  成功检查后，24h 内自动检查被跳过
    #[tokio::test]
    async fn success_is_cached_for_a_day() {
        let b = Scripted::new();
        let (m, path) = manager(b.clone());
        m.clone().check(true).await;
        assert_eq!(b.checks.load(Ordering::SeqCst), 1);
        let _ = m.clone().check(false).await;
        assert_eq!(b.checks.load(Ordering::SeqCst), 1, "24h 内不应重复请求");
        let _ = std::fs::remove_file(path);
    }

    // TC-UP-24  ★ 检查失败**不**进 24h 缓存：不落盘、退避后自动检查照常重试
    #[tokio::test]
    async fn failure_is_not_cached_as_success() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Err("network down".to_string());
        let (m, path) = manager(b.clone());

        let snap = m.clone().check(true).await;
        assert_eq!(snap.phase, UpdatePhase::Error);
        // 失败不写 lastCheckedAt（否则重启后会「一整天不再尝试」）
        let stored = load_store(&path);
        assert!(
            stored.and_then(|s| s.last_checked_at).is_none(),
            "失败不得写入成功检查时间"
        );

        // 退避窗口内：自动检查被挡（避免启动后对着断网环境连打请求）
        let _ = m.clone().check(false).await;
        assert_eq!(b.checks.load(Ordering::SeqCst), 1);

        // 退避到期：自动检查恢复
        age_failure(&m, FAILURE_BACKOFF + Duration::from_secs(1));
        let _ = m.clone().check(false).await;
        assert_eq!(b.checks.load(Ordering::SeqCst), 2, "退避后应重新尝试");
        let _ = std::fs::remove_file(path);
    }

    // TC-UP-25  ★ 失败后重启进程：没有成功缓存，启动后的自动检查立刻重试
    #[tokio::test]
    async fn failure_does_not_survive_restart_as_cache() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Err("network down".to_string());
        let (m, path) = manager(b.clone());
        m.clone().check(true).await;

        // 同一路径重建（模拟重启）：没有落盘的 lastCheckedAt → 自动检查可跑
        let backend: Arc<dyn UpdateBackend> = b.clone();
        let m2 = UpdateManager::new(backend, path.clone());
        let _ = m2.clone().check(false).await;
        assert_eq!(
            b.checks.load(Ordering::SeqCst),
            2,
            "重启后不应被上次失败挡住"
        );
        let _ = std::fs::remove_file(path);
    }

    // TC-UP-26  手动检查永远绕过缓存（无论成功缓存还是失败退避）
    #[tokio::test]
    async fn manual_check_always_bypasses_cache() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Err("network down".to_string());
        let (m, path) = manager(b.clone());
        m.clone().check(true).await;
        m.clone().check(true).await;
        assert_eq!(b.checks.load(Ordering::SeqCst), 2, "失败后手动检查仍应请求");
        let _ = std::fs::remove_file(path);
    }

    // ─── Downloaded 冻结（P2）─────────────────────────────────────────────────

    // TC-UP-27  ★ 下载完成后重新检查不得清空待安装更新
    #[tokio::test]
    async fn downloaded_state_blocks_recheck() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        let (m, path) = manager(b.clone());
        m.clone().check(true).await;
        m.clone().download().await;
        let before = m.snapshot();
        assert_eq!(before.phase, UpdatePhase::Downloaded);
        assert_eq!(b.checks.load(Ordering::SeqCst), 1);

        // 手动、自动都不得重新检查
        let after = m.clone().check(true).await;
        assert_eq!(after.phase, UpdatePhase::Downloaded, "不得被重新检查覆盖");
        assert_eq!(after.available.as_ref().unwrap().version, "0.2.0");
        assert_eq!(b.checks.load(Ordering::SeqCst), 1, "不应发起第二次检查");
        assert!(!after.can_check, "待安装期间 canCheck 必须是 false");
        let _ = std::fs::remove_file(path);
    }

    // TC-UP-28  ★ 明确取消（reset）后才允许进入下一轮检查，且 dismissed 保留
    #[tokio::test]
    async fn reset_unlocks_next_check() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        let (m, path) = manager(b.clone());
        m.clone().check(true).await;
        m.dismiss("0.2.0");
        m.clone().download().await;

        let snap = m.clone().reset().await;
        assert_eq!(snap.phase, UpdatePhase::Idle);
        assert!(snap.available.is_none() && snap.progress.is_none());
        assert_eq!(
            b.clears.load(Ordering::SeqCst),
            1,
            "必须清后端 pending/bytes"
        );
        assert_eq!(
            snap.dismissed_version.as_deref(),
            Some("0.2.0"),
            "取消更新不应顺带清掉「稍后提醒」"
        );

        // 解锁后可以重新检查
        let snap = m.clone().check(true).await;
        assert_eq!(snap.phase, UpdatePhase::Available);
        assert_eq!(b.checks.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_file(path);
    }

    // ─── 安装失败恢复服务（P1）────────────────────────────────────────────────

    struct Hooks {
        suspend: Arc<AtomicUsize>,
        resume: Arc<AtomicUsize>,
    }

    fn install_hooks(m: &Arc<UpdateManager>) -> Hooks {
        let suspend = Arc::new(AtomicUsize::new(0));
        let resume = Arc::new(AtomicUsize::new(0));
        {
            let flag = suspend.clone();
            m.set_suspend_hook(Arc::new(move || {
                let flag = flag.clone();
                Box::pin(async move {
                    flag.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }));
        }
        {
            let flag = resume.clone();
            m.set_resume_hook(Arc::new(move || {
                let flag = flag.clone();
                Box::pin(async move {
                    flag.fetch_add(1, Ordering::SeqCst);
                })
            }));
        }
        Hooks { suspend, resume }
    }

    // TC-UP-29  ★ 安装前**数据检查**失败：服务根本没被停（不调 suspend）
    #[tokio::test]
    async fn pre_install_failure_keeps_services_running() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;
        m.clone().download().await;
        let hooks = install_hooks(&m);
        m.set_pre_install_hook(Arc::new(|| {
            Box::pin(async { Err("disk full".to_string()) })
        }));

        let snap = m.clone().install().await;
        assert_eq!(snap.phase, UpdatePhase::Error);
        assert_eq!(
            hooks.suspend.load(Ordering::SeqCst),
            0,
            "检查失败时不该停服务"
        );
        assert_eq!(hooks.resume.load(Ordering::SeqCst), 0, "没停过就不该恢复");
        assert_eq!(b.installs.load(Ordering::SeqCst), 0);
    }

    // TC-UP-30  ★ 安装器失败：服务必须恢复，且状态可重试
    #[tokio::test]
    async fn install_failure_restores_services() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        *b.install_result.lock().unwrap() = Err("installer crashed".to_string());
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;
        m.clone().download().await;
        let hooks = install_hooks(&m);

        let snap = m.clone().install().await;
        assert_eq!(snap.phase, UpdatePhase::Error);
        assert!(snap.error.as_deref().unwrap().contains("安装失败"));
        assert_eq!(hooks.suspend.load(Ordering::SeqCst), 1);
        assert_eq!(
            hooks.resume.load(Ordering::SeqCst),
            1,
            "安装失败必须恢复服务"
        );
        assert!(snap.can_retry_download);
    }

    // TC-UP-31  ★ 更新成功：不再恢复旧服务（macOS 重启用新进程/Windows 安装器接管）
    #[tokio::test]
    async fn successful_install_does_not_resume_services() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;
        m.clone().download().await;
        let hooks = install_hooks(&m);

        let snap = m.clone().install().await;
        assert_eq!(snap.phase, UpdatePhase::Installing);
        assert_eq!(hooks.suspend.load(Ordering::SeqCst), 1);
        assert_eq!(
            hooks.resume.load(Ordering::SeqCst),
            0,
            "成功后不得恢复旧服务"
        );
    }

    // TC-UP-32  ★ 恢复失败/重启失败（应用还活着）：同样恢复服务
    #[tokio::test]
    async fn after_install_failure_restores_services() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        *b.after_install_result.lock().unwrap() = Err("relaunch failed".to_string());
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;
        m.clone().download().await;
        let hooks = install_hooks(&m);

        let snap = m.clone().install().await;
        assert_eq!(snap.phase, UpdatePhase::Error);
        assert_eq!(hooks.resume.load(Ordering::SeqCst), 1);
    }

    // TC-UP-33  ★ 重复恢复不产生第二套服务（钩子实现必须幂等）
    //
    // 状态机会在「安装失败」和「重启失败」两条路径上分别调一次 resume；
    // 用带闸门的假实现模拟 lifecycle 的幂等：第二次调用只做空转。
    #[tokio::test]
    async fn resume_is_idempotent() {
        let b = Scripted::new();
        *b.check_result.lock().unwrap() = Ok(Some(available("0.2.0")));
        let (m, _p) = manager(b.clone());
        m.clone().check(true).await;
        m.clone().download().await;

        let starts = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(AtomicUsize::new(0));
        {
            let starts = starts.clone();
            let started = started.clone();
            m.set_resume_hook(Arc::new(move || {
                let starts = starts.clone();
                let started = started.clone();
                Box::pin(async move {
                    // 模拟 start_services 的幂等闸门：已启动就什么都不做
                    if started.fetch_add(1, Ordering::SeqCst) > 0 {
                        return;
                    }
                    starts.fetch_add(1, Ordering::SeqCst);
                })
            }));
        }
        m.set_suspend_hook(Arc::new(|| Box::pin(async { Ok(()) })));

        // 人为让安装失败 → 触发一次 resume
        *b.install_result.lock().unwrap() = Err("boom".to_string());
        let _ = m.clone().install().await;
        assert_eq!(starts.load(Ordering::SeqCst), 1);

        // 再触发一次恢复（模拟重复调用）：不得起第二套
        m.clone().install().await; // Downloaded 已被消耗 → 空转
        assert_eq!(starts.load(Ordering::SeqCst), 1, "恢复必须幂等");
    }
}
