//! 后台服务（HTTP + mDNS）的生命周期：**唯一的启停实现**。
//!
//! # 为什么抽成模块
//!
//! 三个调用方需要同一套语义，此前只有「启动」内联在 `lib.rs` 的 setup 里、
//! 「停止」散在退出路径，谁也没法单测：
//!
//! 1. **App 启动**（setup）：起服务；
//! 2. **退出**（托盘退出 / Cmd+Q / `app.exit`）：停服务；
//! 3. **安装更新失败后的恢复**（`update_service`）：停了之后要能**原样拉回来**。
//!
//! 第三条是本轮审核修复的核心：`prepare_for_update()` 提前停了 HTTP/mDNS，
//! 一旦安装失败应用还活着，手机端却连不上。恢复必须满足：
//! - **幂等**：重复调用不会起第二个 HTTP Server / 注册第二个 mDNS；
//! - **不变**：端口、设备身份、pairing token 一概不变（AppState 本来就没动）。
//!
//! 实现上用 [`ServiceHandles`]（从 `DesktopCore` 抽出的字段集）而不是直接
//! 依赖 `&DesktopCore`：完整构造 DesktopCore 需要一整套 Tauri 状态，而生命周期
//! 只关心这六个字段 —— 抽出来之后「停了再起」的幂等性可以直接单测。

use crate::services::http_server::AppState;
use crate::services::mdns_broadcast::MdnsBroadcaster;
use crate::RuntimeState;
use std::sync::Arc;
use tokio::sync::RwLock;

/// 生命周期需要的字段集（全部是 `DesktopCore` 里的共享句柄）。
pub struct ServiceHandles {
    pub state: AppState,
    pub http_port: Arc<RwLock<u16>>,
    pub mdns_running: Arc<RwLock<bool>>,
    pub server_handle: Arc<RwLock<Option<tokio::task::JoinHandle<()>>>>,
    pub mdns: Arc<tokio::sync::Mutex<Option<MdnsBroadcaster>>>,
    pub lan_ip: Arc<RwLock<String>>,
    pub runtime_state: Arc<std::sync::RwLock<RuntimeState>>,
    pub device_name: String,
}

impl ServiceHandles {
    /// 从 `DesktopCore` 抽出句柄（共享同一批 Arc，写回即生效）。
    pub fn from_core(core: &crate::DesktopCore) -> Self {
        Self {
            state: core.state.clone(),
            http_port: core.http_port.clone(),
            mdns_running: core.mdns_running.clone(),
            server_handle: core.server_handle.clone(),
            mdns: core.mdns.clone(),
            lan_ip: core.lan_ip.clone(),
            runtime_state: core.runtime_state.clone(),
            device_name: crate::services::device_identity::get_device_name(),
        }
    }
}

/// 启动 HTTP + mDNS。**幂等**：已有运行中的 server 任务时直接返回 Ok。
///
/// 端口沿用 `http_port` 里的当前值（启动失败重试 / 更新失败恢复都走这里，
/// 端口不能漂移 —— 手机端记住的就是这个端口）。
///
/// mDNS 失败**不**算启动失败（对齐 setup 的既有行为：HTTP 可用就上线，
/// 托盘标注「在线（mDNS 失败）」）。
pub async fn start_services(handles: &ServiceHandles) -> Result<(), String> {
    // 幂等闸门 ①：已经有 accept 循环在跑 → 什么都不做
    if handles.server_handle.read().await.is_some() {
        log::info!("[lifecycle] 服务已在运行，跳过重复启动");
        return Ok(());
    }
    let port = *handles.http_port.read().await;
    let lan_ip = handles.lan_ip.read().await.clone();
    let lan_for_http = if lan_ip != "0.0.0.0" {
        Some(lan_ip.as_str())
    } else {
        None
    };

    // 恢复路径（此前跑过、被显式停掉）必须优先用**原端口**：手机端记住的就是它。
    // 先严格重试有限次数（Windows 独占模式下 TIME_WAIT 需要一点时间释放），
    // 只有在原端口确实恢复不了（多半被别的真实监听进程占用）时才回落，并且
    // **显式告警** —— 绝不静默产生手机端不知道的新端口。
    let restoring = *handles
        .runtime_state
        .read()
        .expect("runtime state poisoned")
        == crate::RuntimeState::Offline;
    let (bound, server) = if restoring {
        let mut attempt = 0u32;
        loop {
            match crate::services::http_server::start_server_strict(
                handles.state.clone(),
                port,
                lan_for_http,
            )
            .await
            {
                Ok(pair) => break pair,
                // Windows 的 SO_EXCLUSIVEADDRUSE 下，已接受连接关闭后端口可能
                // 短暂不可复用；有界等 10s（40×250ms），仍失败才回落并告警。
                Err(_) if attempt < 40 => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                Err(_) => {
                    log::warn!(
                        "[lifecycle] 原端口 {port} 在 10s 内无法恢复（可能被其他真实监听进程占用）；回落到备用端口。手机端需要重新获取地址！"
                    );
                    break crate::services::http_server::start_server(
                        handles.state.clone(),
                        port,
                        lan_for_http,
                    )
                    .await?;
                }
            }
        }
    } else {
        crate::services::http_server::start_server(handles.state.clone(), port, lan_for_http)
            .await?
    };
    {
        let mut p = handles.http_port.write().await;
        *p = bound;
    }
    {
        let mut h = handles.server_handle.write().await;
        *h = Some(server);
    }

    // 幂等闸门 ②：mDNS 槽位已占用（上一轮没停干净）→ 不重复注册
    {
        let mut slot = handles.mdns.lock().await;
        if slot.is_none() {
            let mut mdns = MdnsBroadcaster::new();
            let lan_for_mdns = if lan_ip != "0.0.0.0" {
                lan_ip.clone()
            } else {
                "127.0.0.1".to_string()
            };
            let agent = handles.state.default_agent.read().await.clone();
            let device_id = handles.state.identity.device_id.clone();
            match mdns.start(
                bound,
                &device_id,
                &handles.device_name,
                &lan_for_mdns,
                &agent,
            ) {
                Ok(()) => {
                    *slot = Some(mdns);
                    *handles.mdns_running.write().await = true;
                    log::info!("[lifecycle] mDNS broadcasting started on port {bound}");
                }
                Err(e) => {
                    // 广播失败不影响 HTTP 上线（手机端仍可直连 IP:port 配对）
                    log::warn!("[lifecycle] mDNS start failed: {e}");
                }
            }
        }
    }

    // HTTP 已在 accept —— 这才算 online
    {
        let mut state = handles
            .runtime_state
            .write()
            .expect("runtime state poisoned");
        *state = RuntimeState::Online;
    }
    log::info!("[lifecycle] HTTP 服务已启动（端口 {bound}）");
    Ok(())
}

/// 停止 HTTP + mDNS。幂等：已停时是空操作。
pub async fn stop_services(handles: &ServiceHandles) {
    if let Some(handle) = handles.server_handle.write().await.take() {
        handle.abort();
        // 🚨 必须等任务真正结束：`abort()` 只是投递取消信号，listener 的 drop
        // 发生在任务被轮询到取消之后。若不等，"停止 → 立刻恢复" 会遇到
        // 旧 socket 还没关 → bind 失败 → 端口漂到 +1（手机端地址失效）。
        // 本机与 CI 都偶发复现过。
        match tokio::time::timeout(std::time::Duration::from_secs(2), handle).await {
            Ok(_) => {}
            Err(_) => log::warn!("[lifecycle] HTTP 任务 2s 内未退出，继续停止流程"),
        }
    }
    if let Some(mut broadcaster) = handles.mdns.lock().await.take() {
        broadcaster.stop();
    }
    *handles.mdns_running.write().await = false;
    {
        let mut state = handles
            .runtime_state
            .write()
            .expect("runtime state poisoned");
        *state = RuntimeState::Offline;
    }
    log::info!("[lifecycle] HTTP / mDNS 已停止");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent_discovery::AgentEntry;
    use crate::services::approval_gate::ApprovalGate;
    use crate::services::conversation_store::ConversationStore;
    use crate::services::device_identity::DeviceIdentity;
    use crate::services::http_server::CommandStore;
    use crate::services::model_prefs::ModelPrefs;
    use crate::services::pairing_store::PairingStore;
    use crate::services::terminal_state::TerminalManager;
    use crate::services::workdir_prefs::WorkdirPrefs;

    fn entry(id: &str, name: &str, installed: bool, executable: Option<&str>) -> AgentEntry {
        AgentEntry {
            id: id.to_string(),
            name: name.to_string(),
            installed,
            active: installed,
            executable: executable.map(|s| s.to_string()),
            version: if installed {
                Some("1.0.0".into())
            } else {
                None
            },
            runtime_available: None,
            diagnostic: None,
        }
    }

    fn test_handles(port: u16) -> ServiceHandles {
        let agents = vec![
            entry("opencode", "OpenCode", true, Some("opencode")),
            entry("claude-code", "Claude Code", false, None),
        ];
        let dir = std::env::temp_dir().join(format!(
            "brewping-lifecycle-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let state = AppState {
            identity: DeviceIdentity {
                device_id: "bp_mac_lifetest".to_string(),
                created_at: "2026-01-01T00:00:00Z".to_string(),
            },
            lan_ip: "127.0.0.1".to_string(),
            port: 0,
            agents: Arc::new(RwLock::new(agents)),
            default_agent: Arc::new(RwLock::new("opencode".to_string())),
            conversations: Arc::new(ConversationStore::with_dir(dir.join("conversations"))),
            active_conversation_id: Arc::new(RwLock::new(None)),
            terminal: TerminalManager::new(),
            command_store: CommandStore::new(),
            pairing: Arc::new(PairingStore::with_fixed_token(&"ab12cd34".repeat(8))),
            approval: Arc::new(ApprovalGate::with_path(dir.join("approval.json"))),
            model_prefs: Arc::new(ModelPrefs::with_path(dir.join("models.json"))),
            workdir_prefs: Arc::new(WorkdirPrefs::with_path(dir.join("workdirs.json"))),
            app_events: None,
            exec_lock: Arc::new(tokio::sync::Mutex::new(())),
            headless_procs: crate::services::proc_control::HeadlessProcRegistry::new(),
        };
        ServiceHandles {
            state,
            http_port: Arc::new(RwLock::new(port)),
            mdns_running: Arc::new(RwLock::new(false)),
            server_handle: Arc::new(RwLock::new(None)),
            mdns: Arc::new(tokio::sync::Mutex::new(None)),
            lan_ip: Arc::new(RwLock::new("127.0.0.1".to_string())),
            runtime_state: Arc::new(std::sync::RwLock::new(RuntimeState::Starting)),
            device_name: "lifecycle-test".to_string(),
        }
    }

    /// 找一个当前空闲端口（先占后放，测试窗口内被抢占的概率可忽略）。
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind :0")
            .local_addr()
            .expect("local addr")
            .port()
    }

    // TC-LC-01  启动 → 在线；停止 → 离线；句柄被清空
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn start_then_stop_flips_runtime_state() {
        let h = test_handles(free_port());
        start_services(&h).await.expect("启动应成功");
        assert_eq!(*h.runtime_state.read().unwrap(), RuntimeState::Online);
        assert!(h.server_handle.read().await.is_some());
        stop_services(&h).await;
        assert_eq!(*h.runtime_state.read().unwrap(), RuntimeState::Offline);
        assert!(h.server_handle.read().await.is_none());
    }

    // TC-LC-02  ★ 幂等：已在运行时重复 start 不起第二个 server / mDNS
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn repeated_start_is_idempotent() {
        let h = test_handles(free_port());
        start_services(&h).await.expect("第一次启动");
        let first_port = *h.http_port.read().await;
        let first_server = h.server_handle.read().await.is_some();

        start_services(&h).await.expect("重复启动应直接成功");
        assert!(
            first_server && h.server_handle.read().await.is_some(),
            "server 句柄不应被替换"
        );
        assert_eq!(*h.http_port.read().await, first_port, "端口不能漂移");
        // mDNS 至多一个实例（CI 环境注册可能失败，槽位为 None 也算 ≤1）
        assert!(h.mdns.lock().await.is_some() || !*h.mdns_running.read().await);
        stop_services(&h).await;
    }

    // TC-LC-03  ★ 恢复路径：停掉之后能原样拉回来（更新安装失败的补救），
    //           且端口保持不变（手机端记住的地址不能失效）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stop_then_start_restores_on_same_port() {
        let h = test_handles(free_port());
        start_services(&h).await.expect("初始启动");
        let port = *h.http_port.read().await;

        stop_services(&h).await;
        start_services(&h).await.expect("恢复启动");
        assert_eq!(*h.http_port.read().await, port, "恢复必须用原端口");
        assert_eq!(*h.runtime_state.read().unwrap(), RuntimeState::Online);

        // 恢复后的 server 真的在 accept：完整走一次 /api/status（公开端点）。
        //
        // 关键：用 `Connection: close` 并**读到 EOF** —— 服务端会主动关闭这条连接，
        // 于是监听端口上留下 TIME_WAIT。随后再停→起时，如果没有 SO_REUSEADDR
        // 就会 bind 失败、端口漂到 +1（CI 上正是这样暴露出问题的）。
        {
            use std::io::{Read, Write};
            let mut stream =
                std::net::TcpStream::connect(("127.0.0.1", port)).expect("恢复后应可连接");
            stream
                .write_all(
                    b"GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
                )
                .expect("写请求");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).expect("读响应");
            assert!(
                String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200"),
                "恢复后的服务必须能正常响应"
            );
        }
        stop_services(&h).await;

        // 带 TIME_WAIT 再次恢复：端口必须还是同一个（SO_REUSEADDR 的回归点）
        start_services(&h).await.expect("TIME_WAIT 后仍应恢复");
        assert_eq!(*h.http_port.read().await, port, "TIME_WAIT 后端口不得漂移");
        stop_services(&h).await;
    }

    // TC-LC-04  停止是幂等的（重复停不炸、不残留）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn repeated_stop_is_idempotent() {
        let h = test_handles(free_port());
        start_services(&h).await.expect("启动");
        stop_services(&h).await;
        stop_services(&h).await; // 第二次应是空操作
        assert!(h.server_handle.read().await.is_none());
        assert!(h.mdns.lock().await.is_none());
    }
}
