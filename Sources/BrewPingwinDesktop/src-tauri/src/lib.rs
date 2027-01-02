#![allow(dead_code, unused_variables)]

// services 模块公开：供 Phase 4 集成测试（tests/interactive_session_e2e.rs）调用真实后端逻辑。
pub mod services;

use services::agent_discovery::{AgentEntry, AgentEntryApi};
use services::approval_gate::{ApprovalGate, ApprovalMode};
use services::cli_takeover::{CliTakeover, CliTakeoverInfo, CliKind};
use services::conversation_store::ConversationStore;
use services::http_server::{AppState, CommandStore};
use services::model_prefs::ModelPrefs;
use services::model_provider_store::{
    ModelProviderConfig, ModelProviderStore, ProviderView, StoredSnapshot,
};
use services::model_proxy::ModelProxyManager;
use services::pairing_store::PairingStore;
use services::terminal_state::{AgentTerminalState, TerminalManager};
use services::workdir_prefs::WorkdirPrefs;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tauri::{Emitter, Manager};
use tokio::sync::RwLock;

/// 默认 HTTP 端口。与 SwiftUI 正式版一致（8787）；可用 `BREWPING_PORT` 覆盖（测试隔离）。
/// 真实取值一律走 [`services::paths::port`]。
const DEFAULT_PORT: u16 = services::paths::DEFAULT_PORT;

/// 三段式运行时状态。UI / 托盘用它来判断指示灯颜色与文案。
///
/// - `Idle`：从未启动（默认）。
/// - `Starting`：进程已起来，但 HTTP 服务还没 listen 完。
///   这一段是启动最慢的环节（端口绑定 + mDNS 广播），可能持续数秒。
///   UI 在此期间显示灰点 + "Starting…"，避免被误判为离线。
/// - `Online`：HTTP 服务已开始 accept，可以接受手机端的命令。
/// - `Offline`：启动失败（端口全部被占用等）。
///
/// 与 macOS `DesktopCore.RuntimeState` 语义一致。
/// NOTE: macOS 端靠轮询 `/api/status` 感知状态；Windows 端 HTTP 服务就长在本进程里，
/// 因此直接在服务就绪 / 失败时改写状态，行为等价但不需要轮询。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeState {
    Idle,
    Starting,
    Online,
    Offline,
}

/// 更新系统的句柄（Tauri `State`）。
///
/// 只暴露一个 `Arc<UpdateManager>`：状态机、下载、安装全在它内部，
/// 前端拿到的只是快照。
pub struct UpdateHandle {
    pub manager: Arc<services::update_service::UpdateManager>,
}

/// Desktop core state accessible from Tauri commands.
pub struct DesktopCore {
    pub state: AppState,
    pub http_port: Arc<RwLock<u16>>,
    pub mdns_running: Arc<RwLock<bool>>,
    pub server_handle: Arc<RwLock<Option<tokio::task::JoinHandle<()>>>>,
    /// mDNS 广播实例。**不再 `mem::forget`**：退出时要能真正停掉（否则菜单栏
    /// 退出后 Dock/Bonjour 侧的记录会残留一段时间）。
    pub mdns: Arc<tokio::sync::Mutex<Option<services::mdns_broadcast::MdnsBroadcaster>>>,
    pub lan_ip: Arc<RwLock<String>>,
    pub terminal: TerminalManager,
    /// 三段式运行时状态。
    /// 用 `std::sync::RwLock`：托盘菜单事件是同步上下文，不能 await。
    pub runtime_state: Arc<std::sync::RwLock<RuntimeState>>,
    /// 环境安装会话状态（设置页「环境与 AI CLI」区块：本会话经 NVM 装好的 Node 版本）。
    pub env_setup: Arc<services::env_setup::EnvSetupState>,
    /// 模型供应商配置（多厂商接入，内置 cc-switch 能力）。
    pub model_providers: Arc<ModelProviderStore>,
    /// 模型转发代理管理器（按 model_providers 的开关/端口启停）。
    pub model_proxy: Arc<ModelProxyManager>,
    /// 交互式 PTY 会话注册表（默认关闭的实验功能；headless 路径不受影响）。
    pub interactive: Arc<services::interactive_session::session_registry::SessionRegistry>,
}

// ─── Pairing payload ─────────────────────────────────────────────────────────

/// 配对信息（供桌面 UI 展示配对码 + 二维码）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingInfo {
    /// 当前仍有效的配对码；未揭示 / 已过期 / 已被消费时为 null。
    pub code: Option<String>,
    /// 配对码过期时刻（ISO8601）。
    pub expires_at: Option<String>,
    /// `brewping://pair?...` 深链，iPhone 扫码后可直接配对。
    pub url: Option<String>,
    pub device_id: String,
    pub device_name: String,
    pub host: String,
    pub port: u16,
}

/// 构造 `brewping://pair?host=&port=&deviceId=&name=&osType=&code=` 深链。
///
/// host 取自局域网 IP，端口取自 HTTP 端口。
/// `code` 可选：iPhone 端打开链接时如果带 code 会直接发起配对；不带则弹 pair sheet。
/// 与 macOS `DesktopCore.pairingURL(code:)` 的字段与顺序保持一致。
///
/// `osType` 按平台给出：macOS 发 `mac`、Windows 发 `windows`
/// （iPhone 端据此把设备标成正确的类型，而不是回落成默认的 Mac；见
/// `ios/BrewPing/PairingURLHandler.swift` 与 `DeviceOSType.parse`）。
fn pairing_os_type() -> &'static str {
    if cfg!(target_os = "macos") {
        "mac"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

fn pairing_url(
    lan_ip: &str,
    port: u16,
    device_id: &str,
    device_name: &str,
    code: Option<&str>,
) -> Option<String> {
    if lan_ip.is_empty() || lan_ip == "0.0.0.0" || port == 0 {
        return None;
    }
    let encode = services::pairing_store::percent_encode;
    let mut url = format!(
        "brewping://pair?host={}&port={}&deviceId={}&name={}&osType={}",
        encode(lan_ip),
        port,
        encode(device_id),
        encode(device_name),
        pairing_os_type()
    );
    if let Some(code) = code {
        if !code.is_empty() {
            url.push_str(&format!("&code={}", encode(code)));
        }
    }
    Some(url)
}

async fn build_pairing_info(core: &DesktopCore) -> PairingInfo {
    let port = *core.http_port.read().await;
    // 🚨 每次生成配对信息都重新探测 LAN IP（对齐 macOS 8839809）：启动时缓存的
    // lan_ip 在网络/网段切换后会过期（实测 Mac 从 192.168.0.x 切到 192.168.5.x 后，
    // QR 里仍是旧 IP → iPhone 配对请求根本到不了这台电脑，表现为扫码后一直转圈）。
    // 探测失败回落缓存值（离线/无网段时仍能展示信息，不 panic）。
    let lan_ip = match services::lan_address::detect_primary_lan() {
        Some(info) if !info.ip.is_unspecified() && !info.ip.is_loopback() => {
            let fresh = info.ip.to_string();
            {
                let mut cached = core.lan_ip.write().await;
                if fresh != *cached {
                    *cached = fresh.clone();
                }
            }
            fresh
        }
        _ => core.lan_ip.read().await.clone(),
    };
    let device_name = services::device_identity::get_device_name();
    let device_id = core.state.identity.device_id.clone();

    // 只有仍有效的码才会被展示（不点开就不该存在）。
    let code = core.state.pairing.current_code();
    let expires_at = if code.is_some() {
        core.state
            .pairing
            .pairing_code_expiry()
            .map(|expiry| expiry.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
    } else {
        None
    };
    let url = pairing_url(&lan_ip, port, &device_id, &device_name, code.as_deref());

    PairingInfo {
        code,
        expires_at,
        url,
        device_id,
        device_name,
        host: lan_ip,
        port,
    }
}

// ─── Tauri Commands ──────────────────────────────────────────────────────────

#[tauri::command]
async fn get_status(core: tauri::State<'_, DesktopCore>) -> Result<serde_json::Value, String> {
    let host = services::device_identity::get_device_name();
    let default_agent = core.state.default_agent.read().await.clone();
    // 多对话语义：session = active 对话渲染（与 HTTP /api/status 契约一致）
    let session = {
        let conv_id = core.state.active_conversation_id.read().await.clone();
        match conv_id.and_then(|id| core.state.conversations.get(&id)) {
            Some(conv) => {
                let agents = core.state.agents.read().await;
                let agent_name = agents
                    .iter()
                    .find(|a| a.id == conv.agent_id)
                    .map(|a| a.name.clone())
                    .unwrap_or_else(|| conv.agent_id.clone());
                Some(serde_json::json!({
                    "id": conv.id,
                    "agent": conv.agent_id,
                    "agentName": agent_name,
                    "status": "running",
                }))
            }
            None => None,
        }
    };
    let active_conversation_id = core.state.active_conversation_id.read().await.clone();
    let agents = core.state.agents.read().await.clone();
    let port = *core.http_port.read().await;
    let lan_ip = core.lan_ip.read().await.clone();
    let mdns = *core.mdns_running.read().await;
    let active_agent_id = core.terminal.active_agent_id.read().await.clone();
    let device_id = core.state.identity.device_id.clone();

    // 同步锁在独立作用域内释放，避免跨 await 持有（std guard 不是 Send）。
    let runtime_state = {
        core.runtime_state
            .read()
            .map(|s| *s)
            .unwrap_or(RuntimeState::Idle)
    };

    let api_agents: Vec<AgentEntryApi> = agents
        .iter()
        .map(|a| {
            let mut api = AgentEntryApi::from(a);
            api.active = api.installed && a.id == default_agent;
            api.workdir = core.state.workdir_prefs.get(&a.id);
            api
        })
        .collect();

    Ok(serde_json::json!({
        "host": host,
        "defaultAgent": default_agent,
        "session": session,
        "activeConversationId": active_conversation_id,
        "agents": api_agents,
        "port": port,
        "lanIp": lan_ip,
        "mdnsRunning": mdns,
        "platform": std::env::consts::OS,
        "version": "0.1.0",
        "deviceId": device_id,
        "activeAgentId": active_agent_id,
        "runtimeState": runtime_state,
    }))
}

#[tauri::command]
async fn get_agents(core: tauri::State<'_, DesktopCore>) -> Result<Vec<AgentEntryApi>, String> {
    let agents = core.state.agents.read().await.clone();
    let default_agent = core.state.default_agent.read().await.clone();
    let api_agents: Vec<AgentEntryApi> = agents
        .iter()
        .map(|a| {
            let mut api = AgentEntryApi::from(a);
            api.active = api.installed && a.id == default_agent;
            api
        })
        .collect();
    Ok(api_agents)
}

#[tauri::command]
async fn set_default_agent(
    core: tauri::State<'_, DesktopCore>,
    agent: String,
) -> Result<String, String> {
    let mut default = core.state.default_agent.write().await;
    *default = agent.clone();
    Ok(agent)
}

#[tauri::command]
async fn get_lan_ip(core: tauri::State<'_, DesktopCore>) -> Result<String, String> {
    let ip = core.lan_ip.read().await.clone();
    Ok(ip)
}

#[tauri::command]
async fn get_port(core: tauri::State<'_, DesktopCore>) -> Result<u16, String> {
    let port = *core.http_port.read().await;
    Ok(port)
}

// ─── Pairing commands (对齐 macOS MenuBarView 的配对区块) ─────────────────────

/// 读取当前配对信息（**不会**生成新码，用于界面初始化）。
#[tauri::command]
async fn get_pairing_info(core: tauri::State<'_, DesktopCore>) -> Result<PairingInfo, String> {
    Ok(build_pairing_info(&core).await)
}

/// 显示配对码：生成（或复用未过期的）配对码，并同步到托盘。
#[tauri::command]
async fn reveal_pairing_code(
    app: tauri::AppHandle,
    core: tauri::State<'_, DesktopCore>,
) -> Result<PairingInfo, String> {
    let code = core.state.pairing.issue_pairing_code();
    services::tray::update_tray_pairing(&app, Some(&code));
    Ok(build_pairing_info(&core).await)
}

/// 强制轮换配对码（旧的立即作废，已换过 token 的设备不受影响）。
#[tauri::command]
async fn regenerate_pairing_code(
    app: tauri::AppHandle,
    core: tauri::State<'_, DesktopCore>,
) -> Result<PairingInfo, String> {
    let code = core.state.pairing.regenerate_pairing_code();
    services::tray::update_tray_pairing(&app, Some(&code));
    Ok(build_pairing_info(&core).await)
}

// ─── Approval commands (对齐 macOS ApprovalGate) ─────────────────────────────

#[tauri::command]
async fn get_approval_mode(core: tauri::State<'_, DesktopCore>) -> Result<String, String> {
    Ok(core.state.approval.mode().as_str().to_string())
}

#[tauri::command]
async fn set_approval_mode(
    core: tauri::State<'_, DesktopCore>,
    mode: String,
) -> Result<String, String> {
    let parsed = ApprovalMode::parse(&mode)
        .ok_or_else(|| format!("unknown approval mode: {mode}"))?;
    core.state.approval.set_mode(parsed);
    log::info!("Approval mode changed to: {}", parsed.as_str());
    Ok(parsed.as_str().to_string())
}

/// Get the terminal state for all agents.
#[tauri::command]
async fn get_terminal_state(
    core: tauri::State<'_, DesktopCore>,
) -> Result<Vec<AgentTerminalState>, String> {
    let map = core.terminal.agents.read().await;
    let mut states: Vec<AgentTerminalState> = map.values().cloned().collect();
    // Sort by agent ID for stable order
    states.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
    Ok(states)
}

/// Get the currently active agent ID.
#[tauri::command]
async fn get_active_agent_id(core: tauri::State<'_, DesktopCore>) -> Result<String, String> {
    let id = core.terminal.active_agent_id.read().await.clone();
    Ok(id)
}

/// Switch the active terminal agent (matches macOS switchToAgent).
#[tauri::command]
async fn switch_active_agent(
    core: tauri::State<'_, DesktopCore>,
    agent_id: String,
    app: tauri::AppHandle,
) -> Result<(), String> {
    {
        let mut active = core.terminal.active_agent_id.write().await;
        if *active == agent_id {
            return Ok(());
        }
        *active = agent_id.clone();
    }

    // Also update the HTTP server's default agent
    {
        let mut default = core.state.default_agent.write().await;
        *default = agent_id.clone();
    }

    log::info!("Active agent switched to: {}", agent_id);
    let _ = app.emit("active-agent-changed", &agent_id);
    Ok(())
}

// ── 交互式 PTY 会话 IPC（默认关闭的实验功能，Phase 4）────────────────────────
// 安全约束：前端不能指定可执行文件 / shell 命令 / 任意字节；会话 ID 后端生成；
// 启动命令由后端从 agent_discovery 的已验证路径构建（见 opencode_adapter）。

use services::interactive_session::controller::TerminalInput as IpcTerminalInput;
use services::interactive_session::process_supervisor::TerminateOutcome as IpcTerminateOutcome;
use services::interactive_session::session_registry::SessionRegistryError;

/// 前端传入的结构化输入（不接受任意字节数组，防止注入控制序列）。
#[derive(Debug, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum InteractiveInputDto {
    Text { text: String },
    Paste { text: String },
    Enter,
    CtrlC,
    Escape,
    ArrowUp,
    ArrowDown,
}

impl From<InteractiveInputDto> for IpcTerminalInput {
    fn from(d: InteractiveInputDto) -> Self {
        match d {
            InteractiveInputDto::Text { text } => IpcTerminalInput::Text(text),
            InteractiveInputDto::Paste { text } => IpcTerminalInput::Paste(text),
            InteractiveInputDto::Enter => IpcTerminalInput::Enter,
            InteractiveInputDto::CtrlC => IpcTerminalInput::CtrlC,
            InteractiveInputDto::Escape => IpcTerminalInput::Escape,
            InteractiveInputDto::ArrowUp => IpcTerminalInput::ArrowUp,
            InteractiveInputDto::ArrowDown => IpcTerminalInput::ArrowDown,
        }
    }
}

fn registry_err(e: &SessionRegistryError) -> String { e.message() }

/// 启动 OpenCode 交互式会话。默认前端不调用（实验功能，默认关闭）。
/// 可执行文件由后端从已发现的 OpenCode 配置解析；前端零输入路径/命令。
#[tauri::command]
async fn start_opencode_interactive(
    core: tauri::State<'_, DesktopCore>,
    rows: Option<u16>,
    cols: Option<u16>,
) -> Result<String, String> {
    // 显式实验开关：默认关闭。未设置环境变量时拒绝启动交互模式。
    if std::env::var("BREWPING_INTERACTIVE_PTY_EXPERIMENTAL").ok().as_deref() != Some("1") {
        return Err("interactive PTY is disabled (experimental feature)".into());
    }
    let opencode_path = core.state.agents.read().await.iter()
        .find(|a| a.id == "opencode")
        .and_then(|a| a.executable.clone());
    let rows = rows.unwrap_or(40).clamp(10, 100);
    let cols = cols.unwrap_or(120).clamp(20, 300);
    core.interactive.start_opencode(opencode_path.as_deref(), rows, cols)
        .map_err(|e| registry_err(&e))
}

#[tauri::command]
async fn write_opencode_input(
    core: tauri::State<'_, DesktopCore>,
    session_id: String,
    input: InteractiveInputDto,
) -> Result<(), String> {
    core.interactive.write_input(&session_id, input.into()).map_err(|e| registry_err(&e))
}

#[tauri::command]
async fn resize_opencode_terminal(
    core: tauri::State<'_, DesktopCore>,
    session_id: String,
    rows: u16,
    cols: u16,
) -> Result<(), String> {
    if !(10..=100).contains(&rows) || !(20..=300).contains(&cols) {
        return Err("terminal size out of range (rows 10-100, cols 20-300)".into());
    }
    core.interactive.resize(&session_id, rows, cols).map_err(|e| registry_err(&e))
}

/// 取消会话（幂等）。前端据 outcome 显示取消成功/失败，不提前显示成功。
#[tauri::command]
async fn cancel_opencode_interactive(
    core: tauri::State<'_, DesktopCore>,
    session_id: String,
) -> Result<IpcTerminateOutcome, String> {
    core.interactive.cancel(&session_id).map_err(|e| registry_err(&e))
}

/// 取消一条 headless 命令（P1-03）：真实终止其进程树。
///
/// 与 HTTP `POST /api/message/{id}/cancel` 共用 `cancel_command_flow` 同一条逻辑：
/// - `cancelling` —— 终止已成功发起（前端保持"正在停止"，终态由执行链写入）；
/// - `cancelled` —— 排队期取消，终态已直接写入；
/// - `already_finished`（success=false）—— 命令已终态 / 自然完成已确立；
/// - `failed`（success=false）—— 终止失败（权限不足 / taskkill 启动失败等），
///   命令仍在运行，可重试（绝不伪装成取消成功）。
#[tauri::command]
async fn cancel_headless_command(
    core: tauri::State<'_, DesktopCore>,
    command_id: String,
) -> Result<serde_json::Value, String> {
    let id = command_id.trim().to_string();
    if id.is_empty() {
        return Err("commandId is empty".into());
    }
    let outcome = match services::http_server::cancel_command_flow(&core.state, &id).await {
        services::http_server::CancelFlow::Cancelling => {
            serde_json::json!({ "success": true, "status": "cancelling", "commandId": id })
        }
        services::http_server::CancelFlow::Cancelled => {
            serde_json::json!({ "success": true, "status": "cancelled", "commandId": id })
        }
        services::http_server::CancelFlow::AlreadyFinished(current) => serde_json::json!({
            "success": false,
            "status": current,
            "commandId": id,
            "error": "command already finished",
        }),
        services::http_server::CancelFlow::CancelFailed(reason) => serde_json::json!({
            "success": false,
            "status": "failed",
            "commandId": id,
            "error": reason,
        }),
        services::http_server::CancelFlow::Unknown => {
            return Err("unknown commandId".into());
        }
    };
    Ok(outcome)
}

#[tauri::command]
async fn get_interactive_session_status(
    core: tauri::State<'_, DesktopCore>,
    session_id: String,
) -> Result<services::interactive_session::controller::SessionSnapshot, String> {
    core.interactive.status(&session_id).map_err(|e| registry_err(&e))
}

/// 查询可恢复的活动交互会话（Phase 5）。
///
/// 前端重新打开面板 / WebView reload 后先调用本命令：
/// - `Some(snapshot)` → 恢复 sessionId 与屏幕快照，不重复启动会话；
/// - `None` → 没有活动会话，可以安全启动新的。
#[tauri::command]
async fn get_active_interactive_session(
    core: tauri::State<'_, DesktopCore>,
) -> Result<Option<services::interactive_session::controller::SessionSnapshot>, String> {
    Ok(core.interactive.active_snapshot())
}

/// Send a command to a conversation (matches macOS sendInput).
///
/// 多对话路由（方案 §6.2）：`conversation_id` 缺省（前端草稿态）时创建新对话
/// 并激活；否则发进指定对话。执行复用 HTTP 层 `submit_command` 同一条路径
/// （写路径单一出口 + command_runner 唯一状态写入点）。返回对话 ID 供前端切换。
#[tauri::command]
async fn send_command(
    core: tauri::State<'_, DesktopCore>,
    text: String,
    conversation_id: Option<String>,
    // 草稿物化时绑定的目录（`conversation_id` 为 None 时生效；
    // 空串 = 明确不绑定）。已有对话的改绑走 `set_conversation_workdir`。
    workdir: Option<String>,
    // 草稿物化时固化的授权档位（`conversation_id` 为 None 时生效）。
    // 授权是对话级设置：不传 / 非法值 = 未设置（回落全局默认）。
    // 已有对话的改档位走 `set_conversation_approval_mode`。
    approval_mode: Option<String>,
    app: tauri::AppHandle,
) -> Result<String, String> {
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err("text is empty".to_string());
    }

    // 解析目标对话：显式指定 → 校验存在且未归档；缺省 → 新建并激活。
    let conv_id = match conversation_id.as_deref() {
        Some(cid) => {
            let conv = core
                .state
                .conversations
                .get(cid)
                .ok_or_else(|| format!("conversation not found: {cid}"))?;
            if conv.archived {
                return Err("conversation is archived — restore it first".to_string());
            }
            // 桌面发消息 = 把该对话设为当前对话（与 UI 视图一致）
            {
                let mut active = core.state.active_conversation_id.write().await;
                if active.as_deref() != Some(cid) {
                    *active = Some(conv.id.clone());
                    let _ = app.emit("active-conversation-changed", conv.id.clone());
                }
            }
            conv.id
        }
        None => {
            let agent_id = core.terminal.active_agent_id.read().await.clone();
            let conv = core.state.conversations.create_with_options(
                &agent_id,
                workdir.as_deref(),
                approval_mode.as_deref(),
            );
            {
                let mut active = core.state.active_conversation_id.write().await;
                *active = Some(conv.id.clone());
            }
            log::info!("Draft materialized as conversation {}", conv.id);
            let _ = app.emit("conversations-changed", serde_json::json!({ "id": conv.id }));
            let _ = app.emit("active-conversation-changed", conv.id.clone());
            conv.id
        }
    };

    match services::http_server::submit_command(
        &core.state,
        &text,
        Some(&conv_id),
        None,
        Some("desktop"),
        None,
    )
    .await
    {
        Ok(_) => Ok(conv_id),
        Err(status) => Err(format!("submit failed (HTTP {})", status.as_u16())),
    }
}

/// Clear the terminal output for an agent.
#[tauri::command]
async fn clear_terminal(
    core: tauri::State<'_, DesktopCore>,
    agent_id: String,
) -> Result<(), String> {
    let mut map = core.terminal.agents.write().await;
    if let Some(state) = map.get_mut(&agent_id) {
        state.clear_output();
    }
    Ok(())
}

/// List the models of an agent (desktop composer entry point).
///
/// Mirrors `http_server::handle_agent_models`: reads the real config files,
/// and includes the user's preferred model (if any). Unknown agents return Err.
#[tauri::command]
async fn get_agent_models(
    core: tauri::State<'_, DesktopCore>,
    agent_id: String,
) -> Result<serde_json::Value, String> {
    if !services::agent_config::is_known_agent(&agent_id) {
        return Err("unknown agent".to_string());
    }
    let config = services::agent_config::discover(&agent_id);
    let preferred = core.state.model_prefs.get(&agent_id);
    let preferred_provider = core.state.model_prefs.get_provider(&agent_id);

    let providers: Vec<serde_json::Value> = config
        .providers
        .iter()
        .map(|provider| {
            let models: Vec<serde_json::Value> = provider
                .models
                .iter()
                .map(|model| {
                    serde_json::json!({
                        "id": model.id,
                        "name": model.name,
                        "available": model.available,
                        "isActive": model.is_active,
                        "isDefault": preferred.as_deref() == Some(model.id.as_str()),
                    })
                })
                .collect();
            let mut value = serde_json::json!({
                "id": provider.id,
                "name": provider.name,
                "models": models,
            });
            if let Some(base) = &provider.base_url {
                value["baseURL"] = serde_json::Value::String(base.clone());
            }
            value
        })
        .collect();

    // 绑定有效性（G6）：preferredModelId 是否仍属于某个已发现 provider
    // （若设了 preferredProviderId 还需 provider 匹配）。换厂商后旧绑定悬空时，
    // 前端据此显示警示。
    let preferred_still_valid = preferred
        .as_deref()
        .map(|pid| {
            config.providers.iter().any(|p| {
                p.models.iter().any(|m| m.id == pid)
                    && preferred_provider
                        .as_deref()
                        .map_or(true, |pp| pp == p.id)
            })
        })
        .unwrap_or(false);

    Ok(serde_json::json!({
        "agentId": agent_id,
        "providers": providers,
        "activeModelId": config.active_model_id,
        "preferredModelId": preferred,
        "preferredProviderId": preferred_provider,
        "preferredStillValid": preferred_still_valid,
        // 配置指纹：前端把它并进"要不要重拉"的依赖里，配置一变就自动刷新
        // （否则用户在设置里加完厂商回到主界面，模型列表还是旧的）。
        "configVersion": config.config_version,
    }))
}

/// Set the user's preferred model for an agent (persisted in ~/.brewping).
///
/// Mirrors `handle_set_default_model`: does NOT rewrite the agent's config file,
/// only records the preference, which is passed as `--model <id>` when spawning.
#[tauri::command]
async fn set_default_model(
    core: tauri::State<'_, DesktopCore>,
    agent_id: String,
    model_id: Option<String>,
    provider_id: Option<String>,
) -> Result<(), String> {
    if agent_id.trim().is_empty() {
        return Err("agentId is empty".to_string());
    }
    core.state
        .model_prefs
        .set(&agent_id, model_id.as_deref(), provider_id.as_deref());
    log::info!(
        "Default model for '{}' set to {:?} (provider {:?})",
        agent_id,
        model_id,
        provider_id
    );
    Ok(())
}

// ─── Workdir 命令（composer 目录条；复用 folder_browser 的白名单与校验）───────

/// 某个 Agent 当前生效的工作目录（用户偏好；未设置时 None = CLI 默认 cwd）。
#[tauri::command]
async fn get_agent_workdir(
    core: tauri::State<'_, DesktopCore>,
    agent_id: String,
) -> Result<Option<String>, String> {
    Ok(core.state.workdir_prefs.get(&agent_id))
}

/// 设置 / 清除某个 Agent 的工作目录（经 `validate_workdir` 白名单校验）。
#[tauri::command]
async fn set_agent_workdir(
    core: tauri::State<'_, DesktopCore>,
    agent_id: String,
    path: Option<String>,
) -> Result<Option<String>, String> {
    match path.as_deref().map(str::trim) {
        None | Some("") => {
            core.state.workdir_prefs.set(&agent_id, None);
            Ok(None)
        }
        Some(p) => match services::folder_browser::validate_workdir(p) {
            Ok(dir) => {
                core.state.workdir_prefs.set(&agent_id, Some(&dir));
                log::info!("Workdir for '{}' set to {}", agent_id, dir);
                Ok(Some(dir))
            }
            Err(e) => Err(format!("invalid workdir ({})", e.code())),
        },
    }
}

/// 目录浏览根列表（主目录 + 各盘符，仅固定盘/可移动盘/网络盘）。
#[tauri::command]
async fn browse_roots() -> Result<services::folder_browser::BrowseRoots, String> {
    Ok(services::folder_browser::list_roots())
}

/// 浏览某个目录（None = 主目录；受 allowlist 约束，UNC 拒绝）。
#[tauri::command]
async fn browse_folder(
    path: Option<String>,
) -> Result<services::folder_browser::BrowseResult, String> {
    services::folder_browser::browse_directory(path.as_deref(), false, None, None)
        .map_err(|e| format!("browse failed ({})", e.code()))
}

// ─── Conversation commands（多对话管理，方案 §5.2）────────────────────────────

/// 列出对话（列表页数据源；pinned 优先 + updated_at 降序已由 store 排好）。
#[tauri::command]
async fn list_conversations(
    core: tauri::State<'_, DesktopCore>,
    include_archived: Option<bool>,
) -> Result<Vec<services::conversation_store::ConversationSummary>, String> {
    Ok(core
        .state
        .conversations
        .list(include_archived.unwrap_or(false)))
}

/// 读取单个对话的完整转录。
#[tauri::command]
async fn get_conversation(
    core: tauri::State<'_, DesktopCore>,
    conversation_id: String,
) -> Result<services::conversation_store::Conversation, String> {
    core.state
        .conversations
        .get(&conversation_id)
        .ok_or_else(|| "conversation not found".to_string())
}

/// 改名（title_source = "manual"，此后永不被自动命名覆盖）。
#[tauri::command]
async fn rename_conversation(
    core: tauri::State<'_, DesktopCore>,
    conversation_id: String,
    title: String,
) -> Result<(), String> {
    core.state
        .conversations
        .patch(&conversation_id, Some(&title), None, None)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// 归档 / 恢复。恢复前校验 workdir_override 目录仍存在（方案 §2-A8）。
/// 归档 active 对话时清除 active 指针（landing 态，不自动跳转）。
#[tauri::command]
async fn set_conversation_archived(
    core: tauri::State<'_, DesktopCore>,
    conversation_id: String,
    archived: bool,
    app: tauri::AppHandle,
) -> Result<(), String> {
    if archived {
        if let Some(conv) = core.state.conversations.get(&conversation_id) {
            if let Some(cmd) = &conv.latest_command_id {
                if core.state.command_store.is_in_flight(cmd).await {
                    return Err("conversation has a command in flight".to_string());
                }
            }
        }
    } else if let Some(conv) = core.state.conversations.get(&conversation_id) {
        if let Some(dir) = ConversationStore::workdir_missing(&conv) {
            return Err(format!(
                "workdir no longer exists: {dir} — change the working folder before restoring"
            ));
        }
    }

    core.state
        .conversations
        .patch(&conversation_id, None, Some(archived), None)
        .map_err(|e| e.to_string())?;

    if archived {
        let mut active = core.state.active_conversation_id.write().await;
        if active.as_deref() == Some(conversation_id.as_str()) {
            *active = None;
            let _ = app.emit("active-conversation-changed", serde_json::json!(null));
        }
    }
    let _ = app.emit("conversations-changed", serde_json::json!({ "id": conversation_id }));
    Ok(())
}

/// 删除（两段式：仅归档态可删）。
#[tauri::command]
async fn delete_conversation(
    core: tauri::State<'_, DesktopCore>,
    conversation_id: String,
    app: tauri::AppHandle,
) -> Result<(), String> {
    core.state
        .conversations
        .delete(&conversation_id)
        .map_err(|e| e.to_string())?;
    let _ = app.emit("conversations-changed", serde_json::json!({ "id": conversation_id }));
    Ok(())
}

/// 切换为当前对话（归档对话必须先恢复）。
#[tauri::command]
async fn activate_conversation(
    core: tauri::State<'_, DesktopCore>,
    conversation_id: String,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let conv = core
        .state
        .conversations
        .get(&conversation_id)
        .ok_or_else(|| "conversation not found".to_string())?;
    if conv.archived {
        return Err("conversation is archived — restore it first".to_string());
    }
    {
        let mut active = core.state.active_conversation_id.write().await;
        *active = Some(conv.id.clone());
    }
    let _ = app.emit("active-conversation-changed", conv.id.clone());
    Ok(())
}

/// 置顶 / 取消置顶（一次 meta patch，无级联）。
#[tauri::command]
async fn toggle_pin_conversation(
    core: tauri::State<'_, DesktopCore>,
    conversation_id: String,
    pinned: bool,
    app: tauri::AppHandle,
) -> Result<(), String> {
    core.state
        .conversations
        .patch(&conversation_id, None, None, Some(pinned))
        .map_err(|e| e.to_string())?;
    let _ = app.emit("conversations-changed", serde_json::json!({ "id": conversation_id }));
    Ok(())
}

/// 更改对话的绑定目录（`None` / 空串 = 解绑，回落 CLI 默认 / agent 偏好）。
/// 目录历史分组与执行 cwd 都以该字段为准；目录不存在时后端拒绝。
#[tauri::command]
async fn set_conversation_workdir(
    core: tauri::State<'_, DesktopCore>,
    conversation_id: String,
    workdir: Option<String>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    core.state
        .conversations
        .set_workdir(&conversation_id, workdir.as_deref())
        .map_err(|e| e.to_string())?;
    let _ = app.emit("conversations-changed", serde_json::json!({ "id": conversation_id }));
    Ok(())
}

/// 更改对话的授权档位（`None` / 非法值 = 清除，回落全局默认）。
/// 授权是**对话级**设置：只影响这一个对话，其它对话不受影响。
#[tauri::command]
async fn set_conversation_approval_mode(
    core: tauri::State<'_, DesktopCore>,
    conversation_id: String,
    mode: Option<String>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    core.state
        .conversations
        .set_approval_mode(&conversation_id, mode.as_deref())
        .map_err(|e| e.to_string())?;
    let _ = app.emit("conversations-changed", serde_json::json!({ "id": conversation_id }));
    Ok(())
}

/// 更改对话的模型覆盖（`model_id` 为空 = 清除覆盖，回落该 Agent 的默认模型）。
/// `provider_id` 与 `model_id` 成对写入 —— 同名模型可能来自多个厂商。
/// 同样是**对话级**设置：只影响这一个对话。
#[tauri::command]
async fn set_conversation_model(
    core: tauri::State<'_, DesktopCore>,
    conversation_id: String,
    model_id: Option<String>,
    provider_id: Option<String>,
) -> Result<(), String> {
    core.state
        .conversations
        .set_model(&conversation_id, model_id.as_deref(), provider_id.as_deref())
        .map_err(|e| e.to_string())?;
    log::info!(
        "Conversation {} model override set to {:?} (provider {:?})",
        conversation_id,
        model_id,
        provider_id
    );
    Ok(())
}

// ─── 环境与 CLI 安装命令（设置页「环境与 AI CLI」区块，env_setup.rs）──────────

// 注意：Tauri 命令的参数上不能写 `///` 文档注释（error: only allowed built-in
// attributes in function parameters），函数体注释用 `//`。

/// 全量环境检测：Node / npm / NVM / Python / 各 CLI 的安装状态与版本。
/// 探测要 spawn 若干进程，放 spawn_blocking（返回结构与前端 types.ts 对齐）。
#[tauri::command]
async fn check_environment() -> Result<services::env_setup::EnvironmentStatus, String> {
    Ok(
        tokio::task::spawn_blocking(services::env_setup::check_environment)
            .await
            .map_err(|e| format!("join error: {e}"))?,
    )
}

/// 可安装的 Node 版本清单（nodejs.org dist index 按大版本聚合；离线回落 latest/lts 别名）。
#[tauri::command]
async fn get_node_versions() -> Result<Vec<services::env_setup::NodeVersionOption>, String> {
    Ok(
        tokio::task::spawn_blocking(services::env_setup::fetch_node_versions)
            .await
            .map_err(|e| format!("join error: {e}"))?,
    )
}

/// 安装 NVM（winget 优先，官方静默安装包兜底；可能弹 UAC）。
/// 进度经 `env-setup-log` / `env-setup-done` 事件流给前端。
#[tauri::command]
async fn install_nvm(core: tauri::State<'_, DesktopCore>) -> Result<serde_json::Value, String> {
    let sink = core.state.app_events.clone();
    Ok(
        tokio::task::spawn_blocking(move || services::env_setup::install_nvm(sink.as_ref()))
            .await
            .map_err(|e| format!("join error: {e}"))??,
    )
}

/// 经 NVM 安装指定版本的 Node（install → use → 验证），返回实际安装的版本号。
/// 成功后记入会话状态，CLI 安装即可用（无需重启等 PATH 刷新）。
#[tauri::command]
async fn install_node(
    core: tauri::State<'_, DesktopCore>,
    version: String,
) -> Result<String, String> {
    let sink = core.state.app_events.clone();
    let session = core.env_setup.clone();
    let normalized = services::env_setup::validate_version_input(&version)?;
    let normalized_for_session = normalized.clone();
    tokio::task::spawn_blocking(move || {
        services::env_setup::install_node(&normalized, sink.as_ref())
    })
    .await
    .map_err(|e| format!("join error: {e}"))??;
    if let Ok(mut slot) = session.session_node_version.lock() {
        *slot = Some(normalized_for_session.clone());
    }
    Ok(normalized_for_session)
}

/// 安装某个 Agent 的官方 CLI（methodId 见检测结果的 methods[].id）。
/// 成功后重新检测并返回最新状态；进度经事件流给前端。
#[tauri::command]
async fn install_agent_cli(
    core: tauri::State<'_, DesktopCore>,
    agent_id: String,
    method_id: String,
) -> Result<services::env_setup::AgentCliStatus, String> {
    let sink = core.state.app_events.clone();
    Ok(
        tokio::task::spawn_blocking(move || {
            services::env_setup::install_agent_cli(&agent_id, &method_id, sink.as_ref())
        })
        .await
        .map_err(|e| format!("join error: {e}"))??,
    )
}

/// 更新某个已安装的 Agent CLI 到最新版（官方更新通道），返回更新后的状态。
#[tauri::command]
async fn update_agent_cli(
    core: tauri::State<'_, DesktopCore>,
    agent_id: String,
) -> Result<services::env_setup::AgentCliStatus, String> {
    let sink = core.state.app_events.clone();
    Ok(
        tokio::task::spawn_blocking(move || {
            services::env_setup::update_agent_cli(&agent_id, sink.as_ref())
        })
        .await
        .map_err(|e| format!("join error: {e}"))??,
    )
}

/// 本机已安装的全部 Node 版本（nvm 管理 + 独立安装），含 default/active/compatible
/// 标记（对齐 macOS `installedNodeVersions`；default = NVM_SYMLINK 当前指向的版本）。
#[tauri::command]
async fn installed_node_versions(
    active_node_path: Option<String>,
) -> Result<Vec<services::env_setup::NodeInstallOption>, String> {
    Ok(
        tokio::task::spawn_blocking(move || {
            services::env_setup::installed_node_versions(active_node_path.as_deref())
        })
        .await
        .map_err(|e| format!("join error: {e}"))?,
    )
}

/// 切换 nvm 启用的 Node 版本（等价 `nvm use <v>`；用户主动触发，可能弹 UAC）。
/// 日志经 `env-setup-log` / `env-setup-done` 事件流给前端。
#[tauri::command]
async fn switch_node_default(
    core: tauri::State<'_, DesktopCore>,
    version: String,
) -> Result<(), String> {
    let sink = core.state.app_events.clone();
    tokio::task::spawn_blocking(move || services::env_setup::switch_node(&version, sink.as_ref()))
        .await
        .map_err(|e| format!("join error: {e}"))?
}

// ─── Model providers（设置页「模型配置」；内置 cc-switch 供应商接入 + 转发代理）──

/// 设置页模型配置区块的完整快照（配置列表 + 当前项 + 代理运行态）。
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProvidersInfo {
    pub providers: Vec<ProviderView>,
    pub current_id: Option<String>,
    /// Agent 专属当前（key = agent id；前端解析顺序：专属 → current_id → None）。
    pub current_by_agent: HashMap<String, String>,
    pub proxy_enabled: bool,
    pub proxy_port: u16,
    pub proxy_running: bool,
    /// 故障转移开关（开 = 上游失败自动按队列换下一家）。
    pub failover_enabled: bool,
    /// 最近一次代理启动失败的原因（运行中为 None）。
    pub proxy_error: Option<String>,
}

async fn model_providers_info(core: &DesktopCore) -> ModelProvidersInfo {
    let snap: StoredSnapshot = core.model_providers.snapshot();
    let proxy = core.model_proxy.status().await;
    ModelProvidersInfo {
        providers: snap.providers,
        current_id: snap.current_id,
        current_by_agent: snap.current_by_agent,
        proxy_enabled: snap.proxy_enabled,
        proxy_port: snap.proxy_port,
        proxy_running: proxy.running,
        failover_enabled: snap.failover_enabled,
        proxy_error: proxy.error,
    }
}

/// 读取模型配置全量快照。
#[tauri::command]
async fn get_model_providers(
    core: tauri::State<'_, DesktopCore>,
) -> Result<ModelProvidersInfo, String> {
    Ok(model_providers_info(&core).await)
}

/// 新增或更新一条模型配置（id 为空 = 新建；返回刷新后的快照）。
#[tauri::command]
async fn save_model_provider(
    core: tauri::State<'_, DesktopCore>,
    provider: ModelProviderConfig,
) -> Result<ModelProvidersInfo, String> {
    core.model_providers.upsert(provider)?;
    Ok(model_providers_info(&core).await)
}

/// 删除一条模型配置（删当前项时 current 一并清空）。
#[tauri::command]
async fn delete_model_provider(
    core: tauri::State<'_, DesktopCore>,
    id: String,
) -> Result<ModelProvidersInfo, String> {
    core.model_providers.delete(&id)?;
    Ok(model_providers_info(&core).await)
}

/// 切换当前生效的模型配置（即时生效：转发代理按请求读当前值，CLI 无感）。
/// `agent_id` 非空 = 写该 Agent 的专属当前（Agent→厂商归属）；
/// 空/缺省 = 通用槽（旧版语义，全 Agent 回落）。
#[tauri::command]
async fn switch_model_provider(
    core: tauri::State<'_, DesktopCore>,
    id: String,
    agent_id: Option<String>,
) -> Result<ModelProvidersInfo, String> {
    core.model_providers
        .switch_current_for(agent_id.as_deref().unwrap_or(""), &id)?;
    Ok(model_providers_info(&core).await)
}

/// 设置转发代理开关与端口（落盘 + 立即启停代理实例）。
#[tauri::command]
async fn set_model_proxy(
    core: tauri::State<'_, DesktopCore>,
    enabled: bool,
    port: u16,
) -> Result<ModelProvidersInfo, String> {
    core.model_providers.set_proxy(enabled, port);
    core.model_proxy.apply(enabled, port).await;
    Ok(model_providers_info(&core).await)
}

/// 设置故障转移开关（开 = 当前供应商失败时按列表顺序自动换下一家）。
#[tauri::command]
async fn set_model_failover(
    core: tauri::State<'_, DesktopCore>,
    enabled: bool,
) -> Result<ModelProvidersInfo, String> {
    core.model_providers.set_failover(enabled);
    Ok(model_providers_info(&core).await)
}

/// 读取 CLI 接入状态（动态列表：Claude Code / Codex / OpenCode / pi …，
/// 含 installed 检测；claude_code / codex / pi 支持配置接管）。
#[tauri::command]
async fn get_cli_takeover(
    core: tauri::State<'_, DesktopCore>,
) -> Result<CliTakeoverInfo, String> {
    let port = core.model_providers.snapshot().proxy_port;
    Ok(CliTakeover::new().status(port))
}

/// 启用/还原 CLI 配置接管（写或还原 ~/.claude/settings.json、~/.codex/config.toml）。
#[tauri::command]
async fn set_cli_takeover(
    core: tauri::State<'_, DesktopCore>,
    cli: String,
    enable: bool,
) -> Result<CliTakeoverInfo, String> {
    let kind = CliKind::parse(&cli).ok_or_else(|| format!("unknown cli: {cli}"))?;
    let snap = core.model_providers.snapshot();
    let takeover = CliTakeover::new();
    if enable {
        takeover.enable(kind, snap.proxy_port)?;
        // 首次接入自动拉起转发代理（否则 CLI 指到 127.0.0.1:port 无人监听）
        let running = core.model_proxy.status().await.running;
        if !running || !snap.proxy_enabled {
            core.model_providers.set_proxy(true, snap.proxy_port);
            core.model_proxy.apply(true, snap.proxy_port).await;
        }
    } else {
        takeover.disable(kind, snap.proxy_port)?;
    }
    Ok(takeover.status(snap.proxy_port))
}

/// 返回内置厂商目录（纯静态预填模板，不含任何密钥）。
#[tauri::command]
async fn get_provider_catalog() -> Result<Vec<services::provider_catalog::CatalogEntry>, String> {
    Ok(services::provider_catalog::CATALOG.to_vec())
}

// ─── OpenCode 厂商（写 opencode.json）────────────────────────────────────────
// 对标 cc-switch：「添加厂商」表单保存后直接写本机 opencode 的配置文件，
// 用户免手改。数据归属 = opencode.json 唯一真相（不做二次存储）。

/// 列出本机 opencode 已配置的厂商（含配置文件路径与可选 npm 接口包）。
#[tauri::command]
async fn get_opencode_providers() -> Result<services::opencode_config::OpenCodeProvidersInfo, String>
{
    Ok(services::opencode_config::list_providers())
}

/// 新增 / 更新一个 opencode 厂商（写 `provider.<id>`，保留用户其他配置）。
#[tauri::command]
async fn save_opencode_provider(
    entry: services::opencode_config::OpenCodeProviderEntry,
) -> Result<services::opencode_config::OpenCodeProvidersInfo, String> {
    services::opencode_config::save_provider(&entry)
}

/// 删除一个 opencode 厂商（按 id；幂等）。
#[tauri::command]
async fn delete_opencode_provider(
    id: String,
) -> Result<services::opencode_config::OpenCodeProvidersInfo, String> {
    services::opencode_config::delete_provider(&id)
}

// ─── Claude Code 厂商（写 ~/.claude/settings.json）──────────────────────────
// 对标 cc-switch 的 Claude 分支：**整体覆盖** settings.json，厂商信息落在
// env.ANTHROPIC_BASE_URL / env.ANTHROPIC_AUTH_TOKEN，写前剥离内部元字段。

/// 读取本机 Claude Code 的厂商配置（env 段）。
#[tauri::command]
async fn get_claude_provider() -> Result<services::claude_config::ClaudeProvidersInfo, String> {
    Ok(services::claude_config::get_provider())
}

/// 写入 Claude Code 厂商配置（整体覆盖 settings.json，用户其他键保留）。
#[tauri::command]
async fn save_claude_provider(
    entry: services::claude_config::ClaudeProviderEntry,
) -> Result<services::claude_config::ClaudeProvidersInfo, String> {
    services::claude_config::save_provider(&entry)
}

/// 清除 Claude Code 厂商配置（摘掉 env 里的 ANTHROPIC_* 键，其余保留）。
#[tauri::command]
async fn delete_claude_provider() -> Result<services::claude_config::ClaudeProvidersInfo, String> {
    services::claude_config::delete_provider()
}

// ─── Codex 厂商（写 ~/.codex/config.toml）──────────────────────────────────
// 对标 cc-switch 的 Codex 分支：写 [model_providers.<key>] + 顶层 model_provider，
// Key 走 provider 作用域的 experimental_bearer_token。**绝不触碰 auth.json**
// （那是用户 ChatGPT 登录缓存）。

/// 列出本机 Codex 已配置的全部厂商（读 config.toml）。
#[tauri::command]
async fn get_codex_providers() -> Result<services::codex_provider_config::CodexProvidersInfo, String>
{
    Ok(services::codex_provider_config::list_providers())
}

/// 新增 / 更新一个 Codex 厂商（写 [model_providers.<key>]，保留注释与其他表）。
#[tauri::command]
async fn save_codex_provider(
    entry: services::codex_provider_config::CodexProviderEntry,
) -> Result<services::codex_provider_config::CodexProvidersInfo, String> {
    services::codex_provider_config::save_provider(&entry)
}

/// 删除一个 Codex 厂商（按 key；幂等；若是当前生效则一并清 model_provider）。
#[tauri::command]
async fn delete_codex_provider(
    id: String,
) -> Result<services::codex_provider_config::CodexProvidersInfo, String> {
    services::codex_provider_config::delete_provider(&id)
}

/// 切换当前生效的 Codex 厂商（只改顶层 model_provider）。
#[tauri::command]
async fn activate_codex_provider(
    id: String,
) -> Result<services::codex_provider_config::CodexProvidersInfo, String> {
    services::codex_provider_config::activate_provider(&id)
}

// ─── pi 厂商（写 ~/.pi/agent/models.json）──────────────────────────────────
// 对标 cc-switch 的 pi 分支：**增量模式**，只动 providers.<key>，其余键保留。
// Key 不可改名；Key 走 provider 节点内的 apiKey。**绝不触碰 auth.json**
// （那是 pi 自己的 /login 凭据）。

/// 列出本机 pi 已配置的全部厂商（含默认 provider / model）。
#[tauri::command]
async fn get_pi_providers() -> Result<services::pi_config::PiProvidersInfo, String> {
    Ok(services::pi_config::list_providers())
}

/// 新增 / 更新一个 pi 厂商（写 providers.<key>，保留用户其他配置）。
#[tauri::command]
async fn save_pi_provider(
    entry: services::pi_config::PiProviderEntry,
) -> Result<services::pi_config::PiProvidersInfo, String> {
    services::pi_config::save_provider(&entry)
}

/// 删除一个 pi 厂商（按 key；幂等；若为默认则默认项一并清）。
#[tauri::command]
async fn delete_pi_provider(id: String) -> Result<services::pi_config::PiProvidersInfo, String> {
    services::pi_config::delete_provider(&id)
}

/// 把某家 pi 厂商设为默认（settings.defaultProvider + defaultModel 成对写）。
#[tauri::command]
async fn activate_pi_provider(
    id: String,
    model: Option<String>,
) -> Result<services::pi_config::PiProvidersInfo, String> {
    services::pi_config::activate_provider(&id, model.as_deref())
}

/// 拉取某厂商的真实可用模型清单（走目录里的 OpenAI 端点 `models_url`；
/// 转发用的 Anthropic 端点没有 GET /models，二者地址不同）。
///
/// Key 解析：优先用前端刚填的明文（尚未保存场景）；为空 / 掩码（•）时
/// 回落已存配置里同 base_url 的真实 Key —— 明文 Key 绝不写日志、
/// 绝不回显到错误信息（错误只带状态码）。任何失败前端都回落静态候选。
#[tauri::command]
async fn fetch_provider_models(
    core: tauri::State<'_, DesktopCore>,
    provider_id: String,
    api_key: Option<String>,
) -> Result<Vec<String>, String> {
    let entry = services::provider_catalog::find(&provider_id)
        .ok_or_else(|| format!("unknown provider: {provider_id}"))?;
    if entry.models_url.is_empty() {
        return Err("no models endpoint for this provider".into());
    }

    // 解析 Key：掩码（•）视为未提供，避免把掩码串当真实 Key 发出去
    let provided = api_key.unwrap_or_default();
    let provided = provided.trim();
    let provided: &str = if provided.contains('•') { "" } else { provided };
    let key: String = if !provided.is_empty() {
        provided.to_string()
    } else {
        // 从已存配置里找同 base_url 且配过 Key 的条目（route_chain 内部携带真实 Key）
        let (chain, _) = core.model_providers.route_chain();
        let base = entry.base_url.trim_end_matches('/');
        chain
            .iter()
            .find(|p| !p.api_key.is_empty() && p.base_url.trim_end_matches('/') == base)
            .map(|p| p.api_key.clone())
            .ok_or_else(|| "missing api key: fill it in the form first".to_string())?
    };

    let resp = services::model_proxy::http_client()
        .get(entry.models_url)
        .header("Authorization", format!("Bearer {key}"))
        .send()
        .await
        .map_err(|e| format!("request failed: {e}"))?;
    let code = resp.status().as_u16();
    if code == 401 || code == 403 {
        return Err(format!("upstream {code}: invalid api key"));
    }
    if !(200..300).contains(&code) {
        return Err(format!("upstream returned {code}"));
    }
    let body = resp
        .text()
        .await
        .map_err(|e| format!("read body failed: {e}"))?;
    let list = services::model_list::parse_openai_models(&body);
    if list.is_empty() {
        // 404 类 / 解析失败：报错让前端回落目录静态候选，不 panic 不硬失败
        return Err("no models parsed from upstream response".into());
    }
    Ok(list)
}


// ─── App Entry Point ─────────────────────────────────────────────────────────

#[cfg_attr(mobile, tauri::mobile_entry_point)]
// ─── 应用内更新（命令层只是状态机的入口，不持有任何状态）─────────────────────

/// 读取当前更新快照（前端挂载时先拿一次，之后靠 `update-state-changed` 事件）。
#[tauri::command]
async fn get_update_state(
    update: tauri::State<'_, UpdateHandle>,
) -> Result<services::update_service::UpdateSnapshot, String> {
    Ok(update.manager.snapshot())
}

/// 检查更新。`manual = true` 绕过 24h 缓存（设置页的「检查更新」用它）。
///
/// 检查中 / 下载中 / 安装中调用本命令只会返回当前快照，不会发起第二次请求。
#[tauri::command]
async fn check_for_updates(
    update: tauri::State<'_, UpdateHandle>,
    manual: Option<bool>,
) -> Result<services::update_service::UpdateSnapshot, String> {
    Ok(update.manager.clone().check(manual.unwrap_or(true)).await)
}

/// 下载更新（必须由用户点击触发；重复调用在互斥处被拒）。
#[tauri::command]
async fn download_update(
    update: tauri::State<'_, UpdateHandle>,
) -> Result<services::update_service::UpdateSnapshot, String> {
    Ok(update.manager.clone().download().await)
}

/// 安装更新并收尾（macOS 重启 / Windows 退出交给安装器）。
#[tauri::command]
async fn install_update(
    update: tauri::State<'_, UpdateHandle>,
) -> Result<services::update_service::UpdateSnapshot, String> {
    Ok(update.manager.clone().install().await)
}

/// 明确放弃当前更新（清 pending 与已下载字节），解锁后续检查。
#[tauri::command]
async fn reset_update(
    update: tauri::State<'_, UpdateHandle>,
) -> Result<services::update_service::UpdateSnapshot, String> {
    Ok(update.manager.clone().reset().await)
}

/// 「稍后提醒」：记住该版本，后续更高版本仍会提示。
#[tauri::command]
fn dismiss_update(
    update: tauri::State<'_, UpdateHandle>,
    version: String,
) -> Result<services::update_service::UpdateSnapshot, String> {
    Ok(update.manager.dismiss(&version))
}

/// 兜底重启（仅在「安装成功但自动重启失败」时由界面调用；macOS 重新拉起进程）。
///
/// Windows 不走这里：安装器负责重启，这里的按钮不会出现。
#[tauri::command]
fn relaunch_app(app: tauri::AppHandle) {
    app.restart()
}

pub fn run() {
    env_logger::init();

    // ── 单实例闸门（必须在建窗口 / 起 HTTP 服务之前）─────────────────────────
    // 没有它，重复双击会起第二个进程，8787 被占后它静默回落到别的端口，
    // 于是手机端可能连到旧的实例（历史坑：「8787 被旧进程占」）。
    if !services::single_instance::acquire() {
        log::info!("已有实例在运行，把它的窗口拎到前台后退出本进程");
        services::single_instance::focus_existing();
        return;
    }
    // 端口：默认 8787（与 SwiftUI 正式版一致），`BREWPING_PORT` 可覆盖（测试隔离）。
    // 在 setup 内部读取：闭包必须 'static，不能借用外部的局部变量。
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        // 进程重启（macOS 更新后 relaunch 走 tauri 的 process 能力；插件同时给
        // 前端提供官方 API，权限在 capabilities/default.json 里显式声明）
        .plugin(tauri_plugin_process::init())
        // 应用内更新：签名校验/下载/安装全部由官方插件完成（见 services/update_service.rs）
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let port = services::paths::port();
            if services::paths::is_isolated() {
                log::warn!(
                    "运行在隔离数据目录（{}），端口 {} —— 不会触碰正式版的 ~/.brewping 与 8787",
                    services::paths::brewping_dir().display(),
                    port
                );
            }
            // 启动耗时埋点：dev 模式（npm run tauri dev）stderr 可见。
            // 用途：量化「主线程 setup 阻塞时长」——agent 探测挪后台后，
            // 这一项应从数秒级降到百毫秒级（正是白屏+「无响应」的根因）。
            let setup_started = std::time::Instant::now();
            // Load device identity
            let identity = services::device_identity::load_or_create();
            let device_name = services::device_identity::get_device_name();

            // Detect LAN IP
            let lan_ip = services::lan_address::detect_primary_lan()
                .map(|info| info.ip.to_string())
                .unwrap_or_else(|| "0.0.0.0".to_string());

            log::info!(
                "Device: {} ({}) on {}",
                device_name,
                identity.device_id,
                lan_ip
            );

            // 第二个实例通过本地 socket 请求「显示主窗口」时执行（仅 macOS 路径）。
            {
                let handle = app.handle().clone();
                services::single_instance::set_show_handler(move || {
                    let h = handle.clone();
                    // 窗口操作必须在主线程做（Tauri 的 window API 有线程约束）
                    let _ = h.clone().run_on_main_thread(move || {
                        if let Some(window) = h.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.unminimize();
                            let _ = window.set_focus();
                        }
                    });
                });
            }
            // 🚨 Discover agents —— **绝不能在主线程同步跑**。
            //
            // Tauri 2 的窗口在本 setup hook **之前**就已创建（tauri 2.11.5
            // app.rs:2524-2526：先按 config 建 WebviewWindow，再跑 setup），
            // 而事件循环要等 setup 返回才开转。agent 探测是启动链路上最重的一步：
            // 4 个 CLI 各 spawn 一次 `--version`（Windows 上 node CLI 冷启动 1~3s），
            // 外加 where 定位 / nvm 注册表 / npm prefix 回落 —— 轻松超过 5 秒。
            // 主线程被堵 → 窗口消息泵不转 → Windows 判定「无响应」+ 白屏，
            // 这正是「装完打开白屏/无响应」的根因。
            //
            // 因此这里先以「空列表 + 回落默认 agent」启动（取值与「什么都没装」时
            // 完全一致），探测挪到 blocking 线程池（见下方 app.manage 之后的 spawn），
            // 完成后回填 agents / default_agent、初始化终端状态，并广播
            // `refresh-agents`（前端已有该事件的监听 → 立即刷新，不等 5s 轮询）。
            let agents: Vec<AgentEntry> = Vec::new();
            let default_agent = "opencode".to_string();

            // Create shared state
            let terminal = TerminalManager::new();
            let command_store = CommandStore::new();
            // 配对与授权是进程内唯一实例：HTTP 层（手机端）与桌面前端共用同一份状态。
            let pairing = Arc::new(PairingStore::new());
            let approval = Arc::new(ApprovalGate::new());
            // 模型偏好同理：手机端写入、执行命令时读取，必须是同一份。
            let model_prefs = Arc::new(ModelPrefs::new());
            // 工作目录偏好同理：手机端选目录、执行命令时注入 cwd，必须是同一份。
            let workdir_prefs = Arc::new(WorkdirPrefs::new());
            // 多对话仓库（方案 §4）：启动时做中断恢复 + 空对话清理。
            let conversations = Arc::new(ConversationStore::new());
            // 环境安装会话状态（设置页：刚经 NVM 装好的 Node 版本，供 CLI 安装补 PATH）
            let env_setup = Arc::new(services::env_setup::EnvSetupState::new());
            // 模型供应商配置 + 转发代理（内置 cc-switch 能力；默认关闭 = 行为零差异）
            let model_providers = Arc::new(ModelProviderStore::new());
            let model_proxy = Arc::new(ModelProxyManager::new(model_providers.clone()));
            // 故障转移切到备用供应商时向前端广播（model-provider-switched 事件）
            let proxy_app = app.handle().clone();
            model_proxy.set_event_sink(Arc::new(move |event, payload| {
                let _ = proxy_app.emit(event, payload);
            }));

            // 事件广播回调：把 tauri emit 包成通用 sink 注入 HTTP 层
            // （http_server / command_runner 不依赖 tauri 类型，见 EventSink 注释）。
            let event_app = app.handle().clone();
            let event_sink: services::http_server::EventSink = Arc::new(move |event, payload| {
                use tauri::Emitter;
                let _ = event_app.emit(event, payload);
            });

            let app_state = AppState {
                identity: identity.clone(),
                lan_ip: lan_ip.clone(),
                port,
                agents: Arc::new(RwLock::new(agents.clone())),
                default_agent: Arc::new(RwLock::new(default_agent.clone())),
                conversations: conversations.clone(),
                active_conversation_id: Arc::new(RwLock::new(None)),
                terminal: terminal.clone(),
                command_store: command_store.clone(),
                pairing: pairing.clone(),
                approval: approval.clone(),
                model_prefs: model_prefs.clone(),
                workdir_prefs: workdir_prefs.clone(),
                app_events: Some(event_sink),
                exec_lock: Arc::new(tokio::sync::Mutex::new(())),
                headless_procs: services::proc_control::HeadlessProcRegistry::new(),
            };

            let core = DesktopCore {
                state: app_state.clone(),
                http_port: Arc::new(RwLock::new(port)),
                mdns_running: Arc::new(RwLock::new(false)),
                mdns: Arc::new(tokio::sync::Mutex::new(None)),
                server_handle: Arc::new(RwLock::new(None)),
                lan_ip: Arc::new(RwLock::new(lan_ip.clone())),
                terminal: terminal.clone(),
                // 立刻置 starting：让 UI 在服务 listen 完之前显示灰点 + "Starting…"，
                // 而不是停在 idle（会被渲染成红色 Offline，让用户以为没启起来）。
                runtime_state: Arc::new(std::sync::RwLock::new(RuntimeState::Starting)),
                env_setup,
                model_providers: model_providers.clone(),
                model_proxy: model_proxy.clone(),
                interactive: Arc::new(services::interactive_session::session_registry::SessionRegistry::new()),
            };

            // 句柄不再在 setup 里手工克隆：服务启停统一走
            // `start_services_with_ui` / `shutdown_services_async`（内部从 State 取）
            // 交互式会话注册表要在 manage 前取出 Arc，供后台事件桥接任务使用。
            let interactive_registry = Arc::clone(&core.interactive);
            app.manage(core);

            // 交互式 PTY 事件桥接：后台任务周期 pump 所有会话，合并后发 Tauri Event。
            // 不在 UI 线程阻塞；终态事件不丢失，屏幕快照合并防无界事件洪流。
            {
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        let batches: Vec<(String, Vec<services::interactive_session::controller::SessionEvent>)> = {
                            // pump 是同步的（PTY reader 已在独立线程），放到 blocking 池避免阻塞 runtime。
                            let reg = Arc::clone(&interactive_registry);
                            tokio::task::spawn_blocking(move || reg.pump_all())
                                .await
                                .unwrap_or_else(|_| Vec::new())
                        };
                        for (sid, events) in batches {
                            use services::interactive_session::events::{coalesce, to_tauri_event, EVENT_PREFIX};
                            for ev in coalesce(&events) {
                                let (name, payload) = to_tauri_event(&sid, ev);
                                let _ = app_handle.emit(&format!("{EVENT_PREFIX}{name}"), payload);
                            }
                        }
                        // 清理已终止且 reader 结束的会话（释放资源）。
                        let reg = Arc::clone(&interactive_registry);
                        let _ = tokio::task::spawn_blocking(move || reg.reap_finished()).await;
                    }
                });
            }

            // 主窗口底色：decorations=false，WebView2 首帧渲染前是纯白，
            // 设成应用自身的奶白（Latte background #FBF8F4），消除「白屏感」。
            if let Some(window) = app.get_webview_window("main") {
                use tauri::window::Color;
                let _ = window.set_background_color(Some(Color(0xFB, 0xF8, 0xF4, 0xFF)));
            }

            // macOS：与 SwiftUI 正式版一致（`LSUIElement=true`）—— 菜单栏常驻、
            // 不进 Dock、不参与 ⌘Tab。窗口在启动时主动 show + focus 一次，
            // 因为 Accessory 进程不会被 AppKit 自动拉到最前。
            #[cfg(target_os = "macos")]
            {
                app.set_activation_policy(tauri::ActivationPolicy::Accessory);
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }

            // 🚨 agent 探测挪到后台（原因见上方 setup 开头的长注释）：
            // discover() 是阻塞的（spawn 子进程并等待），丢进 blocking 线程池，
            // 既不占 tokio worker，更不碰主线程。完成后：
            //   回填 AppState.agents / default_agent → 初始化终端状态 →
            //   广播 `refresh-agents`（前端已有该事件的监听，会立即
            //   refreshStatus / refreshTerminal，不等 5s 轮询）。
            let state_for_discovery = app_state.clone();
            let terminal_for_discovery = terminal.clone();
            let handle_for_discovery = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let started = std::time::Instant::now();
                let discovered =
                    tauri::async_runtime::spawn_blocking(services::agent_discovery::discover)
                        .await
                        .unwrap_or_default();
                log::info!(
                    "Discovered {} installed agent(s) in {:?}",
                    discovered.iter().filter(|a| a.installed).count(),
                    started.elapsed()
                );

                let default_agent = discovered
                    .iter()
                    .find(|a| a.installed && a.id == "opencode")
                    .or_else(|| discovered.iter().find(|a| a.installed))
                    .map(|a| a.id.clone())
                    .unwrap_or_else(|| "opencode".to_string());

                {
                    let mut w = state_for_discovery.agents.write().await;
                    *w = discovered.clone();
                }
                {
                    let mut w = state_for_discovery.default_agent.write().await;
                    *w = default_agent;
                }

                let term = terminal_for_discovery.clone();
                let ags = discovered.clone();
                tauri::async_runtime::spawn(async move {
                    term.init_from_agents(&ags).await;
                });

                use tauri::Emitter;
                let _ = handle_for_discovery.emit("refresh-agents", ());
            });

            // 按落盘配置自启动转发代理（端口被占用等失败只记日志 + 状态可查，
            // 不影响主服务 —— 设置页会显示启动失败原因）
            let proxy_manager = model_proxy.clone();
            let proxy_snapshot = model_providers.snapshot();
            tauri::async_runtime::spawn(async move {
                let st = proxy_manager
                    .apply(proxy_snapshot.proxy_enabled, proxy_snapshot.proxy_port)
                    .await;
                if let Some(e) = st.error {
                    log::warn!("[ModelProxy] auto-start issue: {e}");
                }
            });

            // Setup system tray FIRST so TrayHandles are registered before async task
            // ── 应用内更新：状态机 + 官方 updater 适配 ──────────────────────
            // 状态的唯一来源在 `UpdateManager`；前端只读快照。
            let update_backend: Arc<dyn services::update_service::UpdateBackend> = Arc::new(
                services::update_service::TauriUpdaterBackend::new(app.handle().clone()),
            );
            let update_manager = services::update_service::UpdateManager::new(
                update_backend,
                services::paths::file("update.json"),
            );
            {
                // 每次状态变化 → 前端整体替换（不做增量拼接，避免两套状态打架）
                let handle = app.handle().clone();
                update_manager.set_sink(Arc::new(move |snapshot| {
                    use tauri::Emitter;
                    let _ = handle.emit("update-state-changed", snapshot.clone());
                }));
            }
            {
                // 安装前：数据检查（不停服务，失败即取消且应用照常可用）
                let handle = app.handle().clone();
                update_manager.set_pre_install_hook(Arc::new(move || {
                    let handle = handle.clone();
                    Box::pin(async move { prepare_for_update(&handle).await })
                }));
            }
            {
                // 检查通过后、安装前：停 HTTP + mDNS
                let handle = app.handle().clone();
                update_manager.set_suspend_hook(Arc::new(move || {
                    let handle = handle.clone();
                    Box::pin(async move { suspend_services_for_update(&handle).await })
                }));
            }
            {
                // 安装失败（应用还活着）→ 恢复服务；幂等，不会起第二套
                let handle = app.handle().clone();
                update_manager.set_resume_hook(Arc::new(move || {
                    let handle = handle.clone();
                    Box::pin(async move { resume_services_after_failed_update(&handle).await })
                }));
            }
            app.manage(UpdateHandle {
                manager: update_manager.clone(),
            });
            // 启动时把「能否接收更新」讲清楚：维护者排查时第一眼就能看到原因
            {
                let initial = update_manager.snapshot();
                if initial.supported {
                    log::info!(
                        "[update] 应用内更新已启用（当前版本 {}，开发模式={}）",
                        initial.current_version,
                        initial.dev_mode
                    );
                } else {
                    log::warn!(
                        "[update] 应用内更新不可用：{}",
                        initial.unsupported_reason.unwrap_or_default()
                    );
                }
            }

            // 自动检查：启动 8 秒后一次，此后每 24h。
            // 开发模式**不跑**（否则每次 `npm run tauri dev` 都去请求线上 manifest），
            // 设置页的手动检查在开发模式下仍然可用（便于验证网络/错误分支）。
            if !cfg!(debug_assertions) {
                let periodic = update_manager.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(services::update_service::AUTO_CHECK_DELAY).await;
                    loop {
                        let _ = periodic.clone().check(false).await;
                        tokio::time::sleep(services::update_service::AUTO_CHECK_INTERVAL).await;
                    }
                });
            }

            services::tray::setup_system_tray(app.handle())?;
            services::tray::update_tray_status(app.handle(), "正在启动…", port, &device_name, &lan_ip);
            // 若上次会话留下了未过期的配对码，保持托盘同步（不主动生成新码）。
            services::tray::update_tray_pairing(app.handle(), app_state.pairing.current_code().as_deref());

            // Start HTTP server + mDNS in background（与「安装失败恢复」同一条路径）
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = start_services_with_ui(&handle).await {
                        log::error!("后台服务启动失败：{e}");
                    }
                });
            }

            // 启动耗时埋点（见 setup 开头）：setup 现在应当是亚秒级；
            // agent 探测的耗时单独由后台任务里的
            // 「Discovered N installed agent(s) in …」一条日志给出。
            log::info!(
                "setup completed in {:?} (agent discovery runs in background)",
                setup_started.elapsed()
            );

            Ok(())
        })
        .on_window_event(|window, event| {
            // Hide to tray instead of closing
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            get_agents,
            set_default_agent,
            get_lan_ip,
            get_port,
            get_pairing_info,
            reveal_pairing_code,
            regenerate_pairing_code,
            get_approval_mode,
            set_approval_mode,
            get_terminal_state,
            get_active_agent_id,
            switch_active_agent,
            send_command,
            clear_terminal,
            start_opencode_interactive,
            write_opencode_input,
            resize_opencode_terminal,
            cancel_opencode_interactive,
            cancel_headless_command,
            get_interactive_session_status,
            get_active_interactive_session,
            get_agent_models,
            set_default_model,
            get_agent_workdir,
            set_agent_workdir,
            browse_roots,
            browse_folder,
            list_conversations,
            get_conversation,
            rename_conversation,
            set_conversation_archived,
            delete_conversation,
            activate_conversation,
            toggle_pin_conversation,
            set_conversation_workdir,
            set_conversation_approval_mode,
            set_conversation_model,
            check_environment,
            get_node_versions,
            install_nvm,
            install_node,
            installed_node_versions,
            switch_node_default,
            install_agent_cli,
            update_agent_cli,
            get_model_providers,
            save_model_provider,
            delete_model_provider,
            switch_model_provider,
            set_model_proxy,
            set_model_failover,
            get_cli_takeover,
            set_cli_takeover,
            get_provider_catalog,
            fetch_provider_models,
            get_opencode_providers,
            save_opencode_provider,
            delete_opencode_provider,
            get_claude_provider,
            save_claude_provider,
            delete_claude_provider,
            get_codex_providers,
            save_codex_provider,
            delete_codex_provider,
            activate_codex_provider,
            get_pi_providers,
            save_pi_provider,
            delete_pi_provider,
            activate_pi_provider,
            get_update_state,
            check_for_updates,
            download_update,
            install_update,
            dismiss_update,
            reset_update,
            relaunch_app,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // 退出路径（Cmd+Q / 托盘「退出」/ app.exit）统一停一次后台服务：
            // HTTP accept 循环与 mDNS 广播都要显式收尾，不能靠进程被回收。
            if let tauri::RunEvent::ExitRequested { .. } = event {
                shutdown_services(app);
            }
        });
}

/// 优雅停止后台服务：HTTP accept 循环 + mDNS 广播。
///
/// 退出路径共用（托盘「退出」、`Cmd+Q`、`app.exit`、**安装更新前**）。
/// HTTP 任务与 mDNS daemon 都是后台线程/任务：不显式停止的话，进程被回收前
/// 它们仍会占着端口与 Bonjour 记录（重启用时可能连到"还没散场"的旧记录）。
pub async fn shutdown_services_async(app: &tauri::AppHandle) {
    let Some(core) = app.try_state::<DesktopCore>() else {
        return;
    };
    // 退出前取消所有交互式 PTY 会话（阻塞终止在 blocking 池，避免阻塞 async runtime）。
    let registry = Arc::clone(&core.interactive);
    let _ = tokio::task::spawn_blocking(move || registry.cancel_all()).await;
    // ★ P1-03：退出前同步终止 headless 命令的进程树（不留孤儿进程）。
    // 必须同步：升级线程随进程死亡，异步布置的 SIGKILL 可能永远没机会执行。
    {
        let procs = core.state.headless_procs.clone();
        let _ = tokio::task::spawn_blocking(move || procs.cancel_all_sync()).await;
    }
    services::lifecycle::stop_services(&services::lifecycle::ServiceHandles::from_core(&core))
        .await;
}

/// 启动 / 恢复后台服务（HTTP + mDNS），并同步托盘与前端状态。
///
/// 幂等：服务已在运行时直接返回 Ok（见 `lifecycle::start_services` 的两道闸门）。
/// 更新安装失败后的恢复走的就是这里 —— 与开机启动同一条路径，不会出现
/// 「恢复出来的服务少注册了 mDNS」这类分叉。
pub async fn start_services_with_ui(app: &tauri::AppHandle) -> Result<(), String> {
    let Some(core) = app.try_state::<DesktopCore>() else {
        return Err("DesktopCore 尚未初始化".to_string());
    };
    let handles = services::lifecycle::ServiceHandles::from_core(&core);
    let device_name = handles.device_name.clone();
    let lan_ip = handles.lan_ip.read().await.clone();
    let port_before = *handles.http_port.read().await;
    services::tray::update_tray_status(app, "正在启动…", port_before, &device_name, &lan_ip);

    match services::lifecycle::start_services(&handles).await {
        Ok(()) => {
            let port = *handles.http_port.read().await;
            let mdns_ok = *handles.mdns_running.read().await;
            services::tray::update_tray_status(
                app,
                if mdns_ok { "在线" } else { "在线（mDNS 失败）" },
                port,
                &device_name,
                &lan_ip,
            );
            use tauri::Emitter;
            let _ = app.emit("runtime-state-changed", "online");
            Ok(())
        }
        Err(e) => {
            log::error!("HTTP server failed: {e}");
            services::tray::update_tray_status(app, "启动失败", 0, &device_name, "0.0.0.0");
            use tauri::Emitter;
            let _ = app.emit("runtime-state-changed", "offline");
            Err(e)
        }
    }
}

/// 同步版本：供托盘菜单 / RunEvent 这类**同步**回调调用。
///
/// 🚨 不要在 async 上下文里调用它（`block_on` 会 panic）。安装更新前的清理
/// 走 [`shutdown_services_async`]。
pub fn shutdown_services(app: &tauri::AppHandle) {
    tauri::async_runtime::block_on(shutdown_services_async(app));
}

/// 更新安装前的**数据**检查（不碰服务！）。
///
/// 1. 数据目录可写（原子落盘探测）—— 更新后第一次启动会直接写 `~/.brewping`；
/// 2. 关键文件可读（`device.json` / `pairing.json`：手机端配对靠它们）。
///
/// 🚨 这里**不停** HTTP/mDNS：检查失败时更新会被取消，应用必须原样可用。
/// 停服务在「检查通过之后、安装之前」由 [`suspend_services_for_update`] 完成，
/// 失败时由 resume 钩子恢复。
async fn prepare_for_update(_app: &tauri::AppHandle) -> Result<(), String> {
    let dir = services::paths::brewping_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("数据目录不可写：{e}"))?;
    let probe = dir.join(".update-write-probe");
    std::fs::write(&probe, b"ok").map_err(|e| format!("数据目录不可写：{e}"))?;
    let _ = std::fs::remove_file(&probe);
    for name in ["device.json", "pairing.json"] {
        let path = dir.join(name);
        if path.exists() {
            std::fs::read(&path).map_err(|e| format!("{name} 不可读：{e}"))?;
        }
    }
    Ok(())
}

/// 安装前停后台服务（让安装器独占文件/端口）。
async fn suspend_services_for_update(app: &tauri::AppHandle) -> Result<(), String> {
    shutdown_services_async(app).await;
    Ok(())
}

/// 安装失败后的服务恢复（幂等；失败只记日志，不覆盖原始错误）。
async fn resume_services_after_failed_update(app: &tauri::AppHandle) {
    if let Err(e) = start_services_with_ui(app).await {
        log::error!("[update] 安装失败后恢复后台服务失败：{e}");
    } else {
        log::info!("[update] 安装失败，后台服务已恢复");
    }
}

#[cfg(test)]
mod tests {
    use super::{pairing_os_type, pairing_url};

    // TC-LB-01  配对深链必须带上 osType，且与当前平台一致
    //
    // 不带的话 iPhone 只能猜，会把 Windows 主机在设备列表里标成 Mac
    // （iOS 侧回落到 `DeviceOSType.parse(nil) == .mac`）。
    // macOS 版必须发 `mac`，否则 Mac 会被标成 "Win"。
    #[test]
    fn pairing_url_declares_platform_os_type() {
        let url = pairing_url("192.168.3.93", 8787, "bp_mac_8e0c3402", "MacBook-Pro", Some("881989"))
            .expect("lan_ip/port 合法时必须给出 URL");
        assert!(url.starts_with("brewping://pair?"), "URL 前缀不对: {url}");
        assert!(
            url.contains(&format!("osType={}", pairing_os_type())),
            "必须声明主机类型（当前平台 {}）: {url}",
            pairing_os_type()
        );
        if cfg!(target_os = "macos") {
            assert!(url.contains("osType=mac"), "macOS 必须发 mac: {url}");
        }
        if cfg!(windows) {
            assert!(url.contains("osType=windows"), "Windows 必须发 windows: {url}");
        }
        assert!(url.contains("host=192.168.3.93"));
        assert!(url.contains("deviceId=bp_mac_8e0c3402"));
        assert!(url.ends_with("&code=881989"), "code 排最后: {url}");
    }

    // TC-LB-02  设备名含空格/中文时必须百分号编码，且不带 code 时不出现空参数
    #[test]
    fn pairing_url_encodes_name_and_omits_empty_code() {
        let url = pairing_url("100.96.193.117", 8787, "bp_win_1", "我的 电脑", None)
            .expect("应当生成 URL");
        assert!(!url.contains(" 电脑"), "名字必须编码: {url}");
        assert!(url.contains("name=%E6%88%91%E7%9A%84%20%E7%94%B5%E8%84%91"), "编码结果不对: {url}");
        assert!(!url.contains("code="), "无 code 时不应出现该参数: {url}");
    }

    // TC-LB-03  边界：无局域网 IP / 端口为 0 时不给链接（宁可不显示二维码）
    #[test]
    fn pairing_url_requires_routable_target() {
        assert!(pairing_url("", 8787, "id", "name", None).is_none());
        assert!(pairing_url("0.0.0.0", 8787, "id", "name", None).is_none());
        assert!(pairing_url("192.168.3.93", 0, "id", "name", None).is_none());
    }
}
