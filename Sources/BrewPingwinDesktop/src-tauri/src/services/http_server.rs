use axum::{
    extract::{Path, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::RwLock;

use super::agent_config;
use super::agent_discovery::{AgentEntry, AgentEntryApi};
use super::approval_gate::{
    ApprovalGate, ApprovalMode, ApprovalSnapshot, Decision, PendingApproval,
};
use super::command_runner;
use super::conversation_store::ConversationStore;
use super::device_identity::DeviceIdentity;
use super::model_prefs::ModelPrefs;
use super::pairing_store::{AuthDecision, ExchangeOutcome, PairingStore};
use super::terminal_state::{OutputType, TerminalManager};
use super::workdir_prefs::WorkdirPrefs;

/// 事件广播回调：由 lib.rs 注入 tauri 的 emit 实现，HTTP/命令层通过它广播事件。
/// 抽象成回调是为了让 http_server / command_runner 不依赖 tauri 类型——
/// 否则 `cargo test` 的测试二进制会把整个 GUI 窗口栈链进来（无应用 manifest
/// 时加载失败：STATUS_ENTRYPOINT_NOT_FOUND，实测踩坑）。
pub type EventSink = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

/// Shared application state for the HTTP server.
#[derive(Clone)]
pub struct AppState {
    pub identity: DeviceIdentity,
    pub lan_ip: String,
    pub port: u16,
    pub agents: Arc<RwLock<Vec<AgentEntry>>>,
    pub default_agent: Arc<RwLock<String>>,
    /// 多对话仓库（方案 §4：单例 session 的替代，元数据/转录两层）。
    pub conversations: Arc<ConversationStore>,
    /// 当前激活的对话 ID（切 Agent 不再杀会话——对话各自绑定 agent_id）。
    pub active_conversation_id: Arc<RwLock<Option<String>>>,
    pub terminal: TerminalManager,
    pub command_store: CommandStore,
    /// 配对与鉴权（与 macOS `PairingStore.shared` 对应）。
    pub pairing: Arc<PairingStore>,
    /// 授权网关（与 macOS `ApprovalGate.shared` 对应）。
    pub approval: Arc<ApprovalGate>,
    /// 用户通过 App 选定的默认模型（与 macOS `AgentManager._defaultModels` 对应）。
    pub model_prefs: Arc<ModelPrefs>,
    /// 用户通过 App 选定的工作目录（agentId → 绝对路径，`None` = 跟随进程 cwd）。
    pub workdir_prefs: Arc<WorkdirPrefs>,
    /// 事件广播（测试环境为 None）。
    pub app_events: Option<EventSink>,
    /// 命令执行串行锁（对齐 macOS `CommandRunner.headlessQueue` 串行队列）：
    /// 同一时刻只跑一条命令，回复按**提交顺序**落转录，不因完成先后乱序。
    pub exec_lock: Arc<tokio::sync::Mutex<()>>,
    /// Headless 运行进程注册表（P1-03）：commandId → pid + 取消标记。
    /// 取消入口（HTTP / Tauri / 应用退出）据此做**真实**进程树终止。
    pub headless_procs: crate::services::proc_control::HeadlessProcRegistry,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub agent: String,
    #[serde(rename = "agentName")]
    pub agent_name: String,
    pub status: String,
}

// ─── Command Store (tracks in-flight command results) ────────────────────────

#[derive(Clone)]
pub struct CommandStore {
    commands: Arc<RwLock<HashMap<String, CommandEntry>>>,
}

#[derive(Debug, Clone)]
struct CommandEntry {
    status: String,
    response: Option<String>,
    error: Option<String>,
    failure_reason: Option<String>,
    model_id: Option<String>,
    duration: Option<f64>,
    /// 命令归属的对话（方案 §4.2：轮询响应据此回填真 sessionId）。
    conversation_id: Option<String>,
    /// 命令创建时刻（epoch ms）—— run 阶段的 startedAt。
    created_ms: u64,
    /// 最后一次收到输出的时刻（epoch ms）；尚无输出为 None —— run 阶段据此
    /// 区分 thinking / streaming / stalled。由 command_runner 在输出块到达时更新。
    last_output_ms: Option<u64>,
}

/// `stalled` 判定阈值：与 macOS `Sources/App/ConversationRun.swift` 的
/// `RunTiming.stallSeconds`（30s）一致 —— 两端同一权威数值。
const RUN_STALL_MS: u64 = 30_000;

/// 当前 unix 毫秒（run 快照时间戳用）。
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 服务端**权威**执行阶段推导（任务 §13）：
/// 只使用命令的真实状态 + 输出活跃时刻，绝不由客户端猜。
/// 阶段词表与 macOS `ConversationRun.RunPhase` 对齐，不发明新状态：
/// `submitting` / `stopping` 是纯客户端阶段，服务端不产生。
fn run_phase(status: &str, last_output_ms: Option<u64>, now_ms: u64) -> &'static str {
    match status {
        "queued" | "sent" => "queued",
        "working" => match last_output_ms {
            None => "thinking",
            Some(t) if now_ms.saturating_sub(t) >= RUN_STALL_MS => "stalled",
            Some(_) => "streaming",
        },
        "completed" | "completed_with_raw" => "completed",
        "failed" => "failed",
        _ => "idle",
    }
}

impl CommandStore {
    pub fn new() -> Self {
        Self {
            commands: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn insert_pending(&self, command_id: &str, conversation_id: Option<&str>) {
        let mut map = self.commands.write().await;
        map.insert(
            command_id.to_string(),
            CommandEntry {
                status: "queued".to_string(),
                response: None,
                error: None,
                failure_reason: None,
                model_id: None,
                duration: None,
                conversation_id: conversation_id.map(|c| c.to_string()),
                created_ms: now_ms(),
                last_output_ms: None,
            },
        );
    }

    /// 输出块到达：刷新该命令的「最后输出时刻」（run 阶段的 streaming / stalled 依据）。
    pub async fn mark_output(&self, command_id: &str) {
        let mut map = self.commands.write().await;
        if let Some(entry) = map.get_mut(command_id) {
            entry.last_output_ms = Some(now_ms());
        }
    }

    /// 命令是否仍在飞行中（queued / working）——归档前置检查用。
    pub async fn is_in_flight(&self, command_id: &str) -> bool {
        matches!(
            self.commands
                .read()
                .await
                .get(command_id)
                .map(|e| e.status.as_str()),
            Some("queued") | Some("working")
        )
    }

    pub async fn set_working(&self, command_id: &str) {
        let mut map = self.commands.write().await;
        if let Some(entry) = map.get_mut(command_id) {
            entry.status = "working".to_string();
        }
    }

    pub async fn set_completed(&self, command_id: &str, response: String, duration: Option<f64>) {
        let mut map = self.commands.write().await;
        if let Some(entry) = map.get_mut(command_id) {
            entry.status = "completed".to_string();
            entry.response = Some(response);
            entry.duration = duration;
        }
    }

    pub async fn set_failed(
        &self,
        command_id: &str,
        error: String,
        failure_reason: Option<String>,
        duration: Option<f64>,
    ) {
        let mut map = self.commands.write().await;
        if let Some(entry) = map.get_mut(command_id) {
            entry.status = "failed".to_string();
            entry.error = Some(error);
            entry.failure_reason = failure_reason;
            entry.duration = duration;
        }
    }

    async fn get(&self, command_id: &str) -> Option<CommandEntry> {
        let map = self.commands.read().await;
        map.get(command_id).cloned()
    }

    /// 该命令当前状态字符串（取消路径用；None = 未知命令）。
    pub async fn status_of(&self, command_id: &str) -> Option<String> {
        let map = self.commands.read().await;
        map.get(command_id).map(|e| e.status.clone())
    }

    /// 该命令归属的对话（取消终态写入用）。
    pub async fn conversation_of(&self, command_id: &str) -> Option<String> {
        let map = self.commands.read().await;
        map.get(command_id).and_then(|e| e.conversation_id.clone())
    }
}

#[derive(Debug, Deserialize)]
struct SetAgentBody {
    agent: String,
}

#[derive(Debug, Deserialize)]
struct MessageBody {
    text: String,
    /// 显式指定目标对话（方案 §6.2 三层回落的第一层）。
    #[serde(rename = "conversationId", default)]
    conversation_id: Option<String>,
    /// 显式指定 agent：路由到当前 active 对话（不改变对话绑定的 agent）。
    #[serde(rename = "agentId", default)]
    agent_id: Option<String>,
    /// 客户端**幂等键**（Wear v1 起使用；任务 §14）：超时重试带同一个值时，
    /// 若桌面端已有该命令则直接返回其状态，绝不重复执行。
    /// 与传输层的 `X-BrewPing-Nonce`（每次都变、防重放）语义无关。
    /// 老客户端不传 → None，行为与从前完全一致。
    #[serde(rename = "commandId", default)]
    command_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PairBody {
    #[serde(default)]
    code: String,
    #[serde(default, rename = "deviceName")]
    #[allow(dead_code)]
    device_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApprovalModeBody {
    mode: String,
}

#[derive(Debug, Deserialize)]
struct ApprovalDecisionBody {
    action: String,
}

/// `POST /api/agents/models/default` 的请求体。
/// `modelId` 缺省 / 为空 = 清除该 Agent 的模型偏好（回到配置文件里的值）。
#[derive(Debug, Deserialize)]
struct SetModelBody {
    #[serde(rename = "agentId")]
    agent_id: String,
    #[serde(rename = "modelId", default)]
    model_id: Option<String>,
    /// 可选：模型所属 providerId。不同 provider 会暴露相同 modelId，
    /// 带上才能区分同名模型（旧客户端不传 = None，行为不变）。
    #[serde(rename = "providerId", default)]
    provider_id: Option<String>,
}

/// `POST /api/message` 命中危险模式时的响应（与 macOS `pendingApprovalResponse` 一致）。
#[derive(Serialize)]
struct PendingApprovalResponse {
    success: bool,
    status: &'static str,
    approval: PendingApproval,
}

/// 统一构造 JSON 响应（含自定义状态码）。
pub fn json_response<T: Serialize>(status: u16, body: T) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(body)).into_response()
}

// --- Response types ---

#[derive(Serialize)]
struct StatusResponse {
    status: &'static str,
    host: String,
    #[serde(rename = "defaultAgent")]
    default_agent: String,
    session: Option<SessionInfo>,
}

#[derive(Serialize)]
struct AgentsResponse {
    agents: Vec<AgentEntryApi>,
    #[serde(rename = "defaultAgent")]
    default_agent: String,
}

#[derive(Serialize)]
pub struct SuccessResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "defaultAgent")]
    pub default_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "sessionId")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "commandId")]
    pub command_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 鉴权中间件：与 macOS `HTTPAPI.handle` 顶部的判定等价。
///
/// 公开端点（不需要 token）：
///  1. `POST /api/pair` —— 本身就是用来换取 token 的入口；
///  2. `GET /api/status` —— 只读健康检查，桌面端自己也用它判活，
///     不泄露命令内容，因此保持公开。
/// 其余全部要求 `Authorization: Bearer <token>`，写操作还要 timestamp + nonce。
async fn auth_middleware(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let method = req.method().as_str().to_string();
    let path = req.uri().path().to_string();
    let is_public =
        (method == "POST" && path == "/api/pair") || (method == "GET" && path == "/api/status");

    if !is_public {
        if let AuthDecision::Denied { status, error } =
            state.pairing.authorize(&method, req.headers())
        {
            return json_response(
                status,
                serde_json::json!({ "success": false, "error": error }),
            );
        }
    }
    next.run(req).await
}

/// Build the axum router with all API routes.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/api/status", get(handle_status))
        .route("/api/agents", get(handle_agents))
        .route("/api/agents/default", post(handle_set_default_agent))
        // 手表端切 Agent（`ios/BrewPing/WatchConnectivityManager.swift` 会 POST 这个路径）。
        // SwiftUI 正式版有、Windows 版缺失 → 手表切 Agent 会 404。语义与
        // `POST /api/agents/default` 相同：只换「新对话的默认 Agent」。
        .route("/api/agents/{agent_id}/switch", post(handle_switch_agent))
        .route("/api/agents/{agent_id}/models", get(handle_agent_models))
        .route("/api/agents/models/default", post(handle_set_default_model))
        .route(
            "/api/agents/workdir",
            post(super::folder_api::handle_set_agent_workdir),
        )
        .route(
            "/api/folders/roots",
            get(super::folder_api::handle_folder_roots),
        )
        .route("/api/folders", get(super::folder_api::handle_browse_folder))
        .route("/api/pair", post(handle_pair))
        .route("/api/message", post(handle_send_message))
        .route("/api/message/{id}", get(handle_get_message))
        .route("/api/message/{id}/cancel", post(handle_cancel_message))
        .route(
            "/api/approvals/mode",
            get(handle_get_approval_mode).post(handle_set_approval_mode),
        )
        .route("/api/approvals", get(handle_list_approvals))
        .route(
            "/api/approvals/{id}",
            get(handle_get_approval).post(handle_decide_approval),
        )
        .route("/api/session/start", post(handle_start_session))
        .route("/api/session/stop", post(handle_stop_session))
        .route(
            "/api/conversations",
            get(super::conversation_api::handle_list_conversations)
                .post(super::conversation_api::handle_create_conversation),
        )
        .route(
            "/api/conversations/{id}",
            get(super::conversation_api::handle_get_conversation)
                .patch(super::conversation_api::handle_patch_conversation)
                .delete(super::conversation_api::handle_delete_conversation),
        )
        .route(
            "/api/conversations/{id}/activate",
            post(super::conversation_api::handle_activate_conversation),
        )
        .route("/api/discovery/refresh", post(handle_discovery_refresh))
        .fallback(handle_not_found)
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state)
}

/// 未知路由统一返回 JSON。
///
/// axum 默认的 404 是**空 body**：客户端把它们当 JSON 解析时会得到
/// "The data couldn't be read because it isn't in the correct format."
/// —— 明明只是"这台主机没有这个接口"，却报成"返回数据格式不正确"，非常误导。
/// 统一回一个带 `error` 字段的 JSON，客户端就能给出准确提示。
async fn handle_not_found(method: axum::http::Method, uri: axum::http::Uri) -> Response {
    json_response(
        404,
        serde_json::json!({
            "success": false,
            "error": format!("no such endpoint: {} {}", method, uri.path()),
        }),
    )
}

/// 绑定监听 socket —— **平台语义刻意不同**。
///
/// - Unix（macOS / Linux）：打开 `SO_REUSEADDR`。上一轮连接留下的 TIME_WAIT
///   不能挡住「原端口」恢复（否则手机端记住的 `ip:port` 失效）。
/// - Windows：**绝不**设置 `SO_REUSEADDR`。Winsock 的 `SO_REUSEADDR` 允许第二个
///   socket 强制抢占已占用端口、连接分发不确定（与 BSD 语义不同）。改用
///   `SO_EXCLUSIVEADDRUSE` 保证端口独占；TIME_WAIT 用「等任务退出 + 有限重试」解决。
/// - 任何平台都不用 `SO_REUSEPORT`：端口真被别的监听进程占用时应当明确回落，
///   而不是悄悄共享流量。
fn bind_listener(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    let socket = configure_socket(addr)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    tokio::net::TcpListener::from_std(socket.into())
}

/// 创建并配置监听 socket（**不 bind**）。
///
/// 抽出来是为了让平台测试能直接查询真实 socket option（而不是只读代码注释）：
/// Unix 应看到 `SO_REUSEADDR=true`；Windows 应看到 `SO_REUSEADDR=false` 且
/// `SO_EXCLUSIVEADDRUSE=true`。
fn configure_socket(addr: SocketAddr) -> std::io::Result<socket2::Socket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;

    #[cfg(windows)]
    {
        // 显式关掉 reuse（默认就是关的，写出来防止将来有人"统一"打开）
        socket.set_reuse_address(false)?;
        set_exclusive_address_use(&socket)?;
    }
    #[cfg(not(windows))]
    {
        socket.set_reuse_address(true)?;
    }

    Ok(socket)
}

/// Windows 专属：`SO_EXCLUSIVEADDRUSE`（= -5），必须在 bind **之前**设置。
///
/// 用原生 `setsockopt` 而不是引入 `windows-sys` 依赖：socket2 0.5.x 没有暴露
/// 这个选项。`SOCKET` 在 Win64 上是 `UINT_PTR`（usize）。
#[cfg(windows)]
fn set_exclusive_address_use(socket: &socket2::Socket) -> std::io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    const SOL_SOCKET: i32 = 0xffff;
    // Winsock2.h: #define SO_EXCLUSIVEADDRUSE ((int)(~((int)(SO_REUSEADDR)))) == -5
    const SO_EXCLUSIVEADDRUSE: i32 = -5;
    unsafe extern "system" {
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
    }
    let enabled: i32 = 1;
    let rc = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            &enabled as *const i32 as *const u8,
            std::mem::size_of::<i32>() as i32,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Start the HTTP server on the given port (with fallback to +1..+3).
pub async fn start_server(
    state: AppState,
    preferred_port: u16,
    lan_ip: Option<&str>,
) -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    start_server_with_fallback(state, preferred_port, lan_ip, true).await
}

/// 只绑首选端口（**无回落**）：用于「安装失败恢复」，手机端记住的就是这个端口。
pub async fn start_server_strict(
    state: AppState,
    preferred_port: u16,
    lan_ip: Option<&str>,
) -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    start_server_with_fallback(state, preferred_port, lan_ip, false).await
}

async fn start_server_with_fallback(
    state: AppState,
    preferred_port: u16,
    lan_ip: Option<&str>,
    allow_fallback: bool,
) -> Result<(u16, tokio::task::JoinHandle<()>), String> {
    let ports_to_try: Vec<u16> = if allow_fallback {
        vec![
            preferred_port,
            preferred_port + 1,
            preferred_port + 2,
            preferred_port + 3,
        ]
    } else {
        vec![preferred_port]
    };

    for port in &ports_to_try {
        let addr: SocketAddr = format!("0.0.0.0:{}", port).parse().unwrap();
        let router = build_router(state.clone());
        let listener = match bind_listener(addr) {
            Ok(l) => l,
            Err(_) => continue,
        };
        let bound_port = listener.local_addr().map(|a| a.port()).unwrap_or(*port);
        log::info!("HTTP server bound to {} (port {})", addr, bound_port);

        let handle = tokio::spawn(async move {
            // `into_make_service_with_connect_info` 让 handler 能拿到**内核给的**
            // 对端地址（`ConnectInfo<SocketAddr>`）—— 配对限速按来源分桶必须用它，
            // 绝不能信任请求头里的任何自报地址（可伪造）。
            if let Err(e) = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            {
                log::error!("HTTP server error: {}", e);
            }
        });

        return Ok((bound_port, handle));
    }

    Err(format!(
        "Failed to bind HTTP server on ports {}-{}",
        preferred_port,
        preferred_port + 3
    ))
}

// --- Route handlers ---

async fn handle_status(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Json<StatusResponse> {
    let default_agent = state.default_agent.read().await.clone();
    // 多对话语义（方案 §7.3）：session = active 对话渲染出的 SessionInfo（无 active → null）。
    let session = active_session_info(&state).await;
    Json(StatusResponse {
        status: "online",
        host: super::device_identity::get_device_name(),
        default_agent,
        session,
    })
}

/// 把 active 对话渲染成 iOS 兼容的 SessionInfo（`/api/status.session` 契约不变）。
async fn active_session_info(state: &AppState) -> Option<SessionInfo> {
    let conv_id = state.active_conversation_id.read().await.clone()?;
    let conv = state.conversations.get(&conv_id)?;
    let agent_name = state
        .agents
        .read()
        .await
        .iter()
        .find(|a| a.id == conv.agent_id)
        .map(|a| a.name.clone())
        .unwrap_or_else(|| conv.agent_id.clone());
    Some(SessionInfo {
        id: conv.id,
        agent: conv.agent_id,
        agent_name,
        status: "running".to_string(),
    })
}

async fn handle_agents(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Json<AgentsResponse> {
    let agents = state.agents.read().await.clone();
    let default_agent = state.default_agent.read().await.clone();

    // Convert to API format with correct active flag
    let api_agents: Vec<AgentEntryApi> = agents
        .iter()
        .map(|a| {
            let mut api = AgentEntryApi::from(a);
            api.active = api.installed && a.id == default_agent;
            api.workdir = state.workdir_prefs.get(&a.id);
            api
        })
        .collect();

    Json(AgentsResponse {
        agents: api_agents,
        default_agent,
    })
}

// ─── Models (模型列表 / 切换) ─────────────────────────────────────────────────

/// `GET /api/agents/{agent_id}/models` —— 列出某个 Agent 真实配置里的 Provider / Model。
///
/// 响应结构与 macOS `HTTPAPI.agentModelsResponse` **逐字段对齐**（iOS `ModelsResponse` 依赖它）：
/// ```json
/// { "agentId": "opencode",
///   "providers": [ { "id","name","baseURL"?,"models":[{"id","name","available","isActive","isDefault"}] } ],
///   "activeModelId": "...", "preferredModelId": "..." }
/// ```
/// `activeModelId` = 配置文件里正在用的；`preferredModelId` = 用户通过 App 选过的（权威）。
async fn handle_agent_models(
    Path(agent_id): Path<String>,
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Response {
    // 与 macOS 一致：目录之外的 agent id 直接 404，不返回空列表
    // （空列表的语义是"这个 Agent 没有可选模型"，两者不能混）。
    if !agent_config::is_known_agent(&agent_id) {
        return json_response(
            404,
            serde_json::json!({ "success": false, "error": "unknown agent" }),
        );
    }

    let config = agent_config::discover(&agent_id);
    let preferred = state.model_prefs.get(&agent_id);
    let preferred_provider = state.model_prefs.get_provider(&agent_id);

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

    json_response(
        200,
        serde_json::json!({
            "agentId": agent_id,
            "providers": providers,
            "activeModelId": config.active_model_id,
            "preferredModelId": preferred,
            "preferredProviderId": preferred_provider,
            // 配置指纹：移动端把它并进缓存键，Mac 配置一变就自动重拉。
            "configVersion": config.config_version,
        }),
    )
}

/// `POST /api/agents/models/default` —— 记住用户选定的默认模型。
///
/// 与 macOS 行为一致：**不改写 Agent 自己的配置文件**（那些文件只读），
/// 只记"用户偏好"，在启动该 Agent 时以 `--model <id>` 传下去（见 `submit_command`）。
async fn handle_set_default_model(
    axum::extract::State(state): axum::extract::State<AppState>,
    Json(body): Json<SetModelBody>,
) -> Response {
    if body.agent_id.trim().is_empty() {
        return json_response(
            400,
            serde_json::json!({
                "success": false,
                "error": "expected JSON body {\"agentId\": \"...\", \"modelId\": \"...\"}"
            }),
        );
    }
    state.model_prefs.set(
        &body.agent_id,
        body.model_id.as_deref(),
        body.provider_id.as_deref(),
    );
    log::info!(
        "Default model for '{}' set to {:?} (provider {:?})",
        body.agent_id,
        body.model_id,
        body.provider_id
    );
    json_response(
        200,
        serde_json::json!({
            "success": true,
            "agentId": body.agent_id,
            "modelId": body.model_id,
        }),
    )
}

async fn handle_set_default_agent(
    axum::extract::State(state): axum::extract::State<AppState>,
    Json(body): Json<SetAgentBody>,
) -> Json<SuccessResponse> {
    // 多对话语义（方案 §6.2）：切换 Agent 只是换默认，已有对话各自绑定
    // agent_id，**不再杀会话**（原 TC-HT-07 行为已废弃）。
    let mut default = state.default_agent.write().await;
    *default = body.agent.clone();
    log::info!("Default agent set to: {}", body.agent);
    Json(SuccessResponse {
        success: true,
        default_agent: Some(body.agent),
        session_id: None,
        status: None,
        command_id: None,
        error: None,
    })
}

/// POST /api/agents/{id}/switch —— 手表端切 Agent（iOS `POST /api/agents/<id>/switch`）。
///
/// 语义与 SwiftUI 正式版 `agentSwitchResponse` 一致：
/// - 未知 Agent → 404 `{"success":false,"error":"unknown agent: …"}`；
/// - 成功 → 200 `{"success":true,"activeAgent":"<id>"}`。
///
/// 只改「新对话的默认 Agent」，已存在的对话各自绑定的 agent 不变
/// （多对话语义，与 `POST /api/agents/default` 同源）。
async fn handle_switch_agent(
    axum::extract::State(state): axum::extract::State<AppState>,
    Path(agent_id): Path<String>,
) -> Response {
    if agent_id.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"success": false, "error": "agentId is required"})),
        )
            .into_response();
    }
    let known = state.agents.read().await.iter().any(|a| a.id == agent_id);
    // Agent 列表在后台探测完成前是空的：用目录兜底，避免「刚启动就切 Agent」被误判 404。
    let known = known || crate::services::agent_discovery::catalog_definition(&agent_id).is_some();
    if !known {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "success": false,
                "error": format!("unknown agent: {agent_id}")
            })),
        )
            .into_response();
    }

    {
        let mut default = state.default_agent.write().await;
        *default = agent_id.clone();
    }
    log::info!("Active agent switched to: {agent_id} (via /api/agents/{agent_id}/switch)");
    (
        StatusCode::OK,
        Json(serde_json::json!({"success": true, "activeAgent": agent_id})),
    )
        .into_response()
}

/// POST /api/session/start —— 等价于「创建新对话并激活」（方案 §7.3 声明的
/// 语义变更：旧对话保留，只是不再 active）。
async fn handle_start_session(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Json<SuccessResponse> {
    let default_agent = state.default_agent.read().await.clone();
    let conv = state.conversations.create(&default_agent);
    {
        let mut active = state.active_conversation_id.write().await;
        *active = Some(conv.id.clone());
    }
    command_runner::emit(
        &state,
        "conversations-changed",
        serde_json::json!({ "id": conv.id }),
    );
    command_runner::emit(
        &state,
        "active-conversation-changed",
        serde_json::json!(conv.id),
    );

    log::info!("Session started (conversation: {})", conv.id);
    Json(SuccessResponse {
        success: true,
        default_agent: None,
        session_id: Some(conv.id),
        status: Some("running".to_string()),
        command_id: None,
        error: None,
    })
}

/// POST /api/session/stop —— 清除 active 指针（对话保留，不删除）。
async fn handle_stop_session(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Json<SuccessResponse> {
    let mut active = state.active_conversation_id.write().await;
    let sid = active.take();
    drop(active);

    log::info!("Session stopped: {:?}", sid);
    command_runner::emit(
        &state,
        "active-conversation-changed",
        serde_json::json!(null),
    );
    Json(SuccessResponse {
        success: true,
        default_agent: None,
        session_id: sid,
        status: Some("stopped".to_string()),
        command_id: None,
        error: None,
    })
}

/// POST /api/message —— 提交命令并交由 TerminalManager 执行。
///
/// 授权门卫：safe 模式命中危险模式 / askAll 模式下挂起，返回 `pending_approval`
/// 让手机端弹确认；未命中则放行。auto 模式永远放行。
/// 判定点必须在「写进 TerminalState 之前」，与 macOS `HTTPAPI.messageResponse` 一致。
async fn handle_send_message(
    State(state): State<AppState>,
    Json(body): Json<MessageBody>,
) -> Response {
    if body.text.trim().is_empty() {
        return json_response(
            400,
            serde_json::json!({ "success": false, "error": "text is empty" }),
        );
    }

    // ── 幂等（任务 §14）────────────────────────────────────────────────────
    // Wear / 手机网络超时后重试时带同一个客户端 commandId：若桌面端已注册过该
    // 命令（含执行中 / 已完成），直接返回其当前状态，**绝不重复执行**。
    // 注意：挂在授权门卫上的命令（pending_approval）不在 CommandStore 里，
    // 重试会重新走授权判定 —— 与首次行为一致，语义正确。
    if let Some(client_id) = body.command_id.as_deref() {
        if !client_id.trim().is_empty() {
            if let Some(existing) = state.command_store.get(client_id.trim()).await {
                log::info!(
                    "Idempotent replay for command {client_id} (status: {})",
                    existing.status
                );
                return Json(SuccessResponse {
                    success: true,
                    default_agent: None,
                    session_id: Some(
                        existing
                            .conversation_id
                            .clone()
                            .unwrap_or_else(|| "unknown".to_string()),
                    ),
                    status: Some(existing.status.clone()),
                    command_id: Some(client_id.trim().to_string()),
                    error: None,
                })
                .into_response();
            }
        }
    }

    // 授权档位是**对话级**设置：取该对话固化的档位，未设置才回落全局默认
    //（旧对话 / iOS 创建的对话没有显式档位）。
    let target_conv = body
        .conversation_id
        .as_deref()
        .and_then(|id| state.conversations.get(id));
    let effective_mode = target_conv
        .as_ref()
        .and_then(|conv| conv.approval_mode.as_deref().and_then(ApprovalMode::parse))
        .unwrap_or_else(|| state.approval.mode());

    match state.approval.check_with(
        &body.text,
        effective_mode,
        target_conv.as_ref().map(|c| c.id.as_str()),
    ) {
        Decision::Pending(approval) => pending_approval_response(approval),
        Decision::Allow => match submit_command(
            &state,
            &body.text,
            body.conversation_id.as_deref(),
            body.agent_id.as_deref(),
            None,
            body.command_id.as_deref(),
        )
        .await
        {
            Ok(response) => Json(response).into_response(),
            Err(StatusCode::NOT_FOUND) => json_response(
                404,
                serde_json::json!({
                    "success": false,
                    "error": "conversation not found"
                }),
            ),
            Err(StatusCode::CONFLICT) => json_response(
                409,
                serde_json::json!({
                    "success": false,
                    "error": "conversation is archived — restore it first"
                }),
            ),
            // 兜底（当前 resolve 已不返回 Err；留作防御，真实原因打进 error）
            Err(_) => json_response(
                400,
                serde_json::json!({
                    "success": false,
                    "error": "failed to resolve command target"
                }),
            ),
        },
    }
}

/// 命中危险模式时的响应体（`status` 为 `pending_approval`，携带领取确认的命令）。
fn pending_approval_response(approval: PendingApproval) -> Response {
    json_response(
        200,
        PendingApprovalResponse {
            success: true,
            status: "pending_approval",
            approval,
        },
    )
}

/// 三层回落（方案 §6.2，对齐 macOS `ConversationCommandService.resolveConversation`）：
/// 显式 conversationId → 该对话；都没有 → active 对话；无 active（或 active 已归档）
/// → 用当前默认 Agent 新建一条对话。显式对话不存在 / 已归档仍按 404 / 409 拒绝。
async fn resolve_command_target(
    state: &AppState,
    conversation_id: Option<&str>,
    _agent_id: Option<&str>,
) -> Result<(String, String), StatusCode> {
    if let Some(cid) = conversation_id {
        let Some(conv) = state.conversations.get(cid) else {
            return Err(StatusCode::NOT_FOUND);
        };
        if conv.archived {
            return Err(StatusCode::CONFLICT);
        }
        return Ok((conv.id, conv.agent_id));
    }
    let active = state.active_conversation_id.read().await.clone();
    if let Some(cid) = active {
        if let Some(conv) = state.conversations.get(&cid) {
            if !conv.archived {
                return Ok((conv.id, conv.agent_id));
            }
        }
    }
    // 无 active（或已归档）：自动新建（macOS 同款「直接发」语义），
    // 不再要求手机端先调 /api/session/start。
    let agent_id = state.default_agent.read().await.clone();
    let conv = state.conversations.create(&agent_id);
    {
        let mut active = state.active_conversation_id.write().await;
        *active = Some(conv.id.clone());
    }
    command_runner::emit(
        state,
        "conversations-changed",
        serde_json::json!({ "id": conv.id }),
    );
    command_runner::emit(
        state,
        "active-conversation-changed",
        serde_json::json!(conv.id),
    );
    Ok((conv.id, agent_id))
}

/// 公共执行入口：授权放行后的命令提交（`handle_send_message`、批准后的
/// `handle_decide_approval`、桌面 Tauri 命令共用同一条路径）。
///
/// 用户消息由这里唯一写入对话转录（方案 §6.3 写路径单一出口），
/// 执行交给 `command_runner::execute_agent_command`（命令状态唯一写入点）。
///
/// `client_command_id`：客户端幂等键（仅 HTTP 直发路径传入；见任务 §14）。
pub async fn submit_command(
    state: &AppState,
    text: &str,
    conversation_id: Option<&str>,
    agent_id: Option<&str>,
    source: Option<&str>,
    client_command_id: Option<&str>,
) -> Result<SuccessResponse, StatusCode> {
    let (conv_id, agent_id) = resolve_command_target(state, conversation_id, agent_id).await?;

    // Ensure terminal entry exists（桌面路径原有行为，HTTP 路径此前缺失，统一补上）
    command_runner::ensure_terminal_entry(state, &agent_id).await;

    // 幂等键：客户端提供时原样采用（handle_send_message 已做过重放检查）；
    // 未提供（老客户端 / 桌面端 / 批准路径）→ 服务端生成，行为与从前一致。
    let command_id = match client_command_id {
        Some(id) if !id.trim().is_empty() => id.trim().to_string(),
        _ => format!("cmd_{}", &uuid::Uuid::new_v4().to_string()[..8]),
    };
    log::info!(
        "Message received: '{}' -> {} (command: {}, agent: {})",
        text,
        conv_id,
        command_id,
        agent_id
    );

    // Register command as pending（挂上对话归属，轮询响应据此回填 sessionId）
    state
        .command_store
        .insert_pending(&command_id, Some(&conv_id))
        .await;

    // 用户消息：转录 + 终端回显 + 调度指针（单一写出口，方案 §6.3）
    command_runner::append_to_conversation(
        state,
        &conv_id,
        "user",
        text,
        source,
        Some(&command_id),
    )
    .await;
    {
        let mut map = state.terminal.agents.write().await;
        if let Some(term) = map.get_mut(&agent_id) {
            term.append_line(&format!("> {}", text), OutputType::System);
        }
    }
    state
        .conversations
        .set_latest_command(&conv_id, Some(&command_id));
    command_runner::emit(state, "terminal-updated", serde_json::json!({}));

    // Spawn async execution（headless 一次性执行；opencode 不再走假回显）
    let state_clone = state.clone();
    let cmd_id = command_id.clone();
    let cid = conv_id.clone();
    let aid = agent_id.clone();
    let text_owned = text.to_string();
    tokio::spawn(async move {
        command_runner::execute_agent_command(&state_clone, cmd_id, cid, aid, text_owned).await;
    });

    Ok(SuccessResponse {
        success: true,
        default_agent: None,
        session_id: Some(conv_id),
        status: Some("queued".to_string()),
        command_id: Some(command_id),
        error: None,
    })
}

#[derive(Serialize)]
struct CommandStatusResponse {
    #[serde(rename = "commandId")]
    command_id: String,
    #[serde(rename = "sessionId")]
    session_id: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    response: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "rawOutput")]
    raw_output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "failureReason")]
    failure_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "modelId")]
    model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration: Option<f64>,
    /// 服务端权威执行阶段快照（任务 §13；老客户端可忽略）。
    #[serde(skip_serializing_if = "Option::is_none")]
    run: Option<serde_json::Value>,
}

/// GET /api/message/{id} — poll command status from CommandStore.
async fn handle_get_message(
    Path(id): Path<String>,
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Response {
    let entry = state.command_store.get(&id).await;

    match entry {
        Some(e) => {
            // run 快照：由桌面端从真实状态 + 输出活跃时刻权威推导（stalled 在这里判，
            // 客户端绝不自己按时间猜 —— 任务 §13）。
            let ts = now_ms();
            let phase = run_phase(&e.status, e.last_output_ms, ts);
            let run = serde_json::json!({
                "commandId": id,
                "phase": phase,
                "startedAtMs": e.created_ms,
                "lastOutputAtMs": e.last_output_ms,
                "updatedAtMs": ts,
            });
            Json(CommandStatusResponse {
                command_id: id.clone(),
                // 真实的对话归属（TC-CA-04）；未知命令回落 "unknown"（与旧契约一致）。
                session_id: e
                    .conversation_id
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string()),
                status: e.status,
                response: e.response,
                raw_output: None,
                error: e.error,
                failure_reason: e.failure_reason,
                model_id: e.model_id,
                duration: e.duration,
                run: Some(run),
            })
            .into_response()
        }
        // 未知 commandId（桌面端重启清空内存队列 / id 打错）→ 404 终态，
        // 与 macOS HTTPAPI.commandResponse 一致。客户端把 404 视为
        // "这条命令查不到了" 而不是网络抖动，避免无限轮询。
        None => json_response(
            404,
            serde_json::json!({
                "success": false,
                "error": "unknown commandId"
            }),
        ),
    }
}

/// 取消流程的处置（HTTP 与桌面 Tauri 命令共用同一条逻辑）。
pub enum CancelFlow {
    /// 已发起终止：终止信号已成功送达（Unix TERM 已发；Windows taskkill 已
    /// 成功）。前端保持「正在停止」，终态由执行链写入。
    Cancelling,
    /// 排队期取消：命令尚未 spawn，终态已直接写入（`failed` / reason=cancelled）。
    Cancelled,
    /// 命令已结束（completed / failed）——自然完成已确立，无可终止进程。
    AlreadyFinished(String),
    /// 终止失败（权限不足 / taskkill 启动失败 / 其他）——命令仍在运行，
    /// 绝不伪装成取消成功，允许重试。
    CancelFailed(String),
    /// 未知 commandId。
    Unknown,
}

/// 取消一条命令（P1-03 / P1-03.1 共享实现）。
///
/// 分支：
/// 1. **运行中** → 注册表在条目锁内判定 + 发初始信号（线性化，无陈旧 PID）；
///    - `Cancelling` → 终止已发起；
///    - `AlreadyExited` → 进程已退出（自然完成已确立）→ 等终态落库后 409，
///      绝不报告为成功取消；
///    - `Failed(reason)` → 终止失败 → 500，不伪装成功；
/// 2. **排队中**（尚未 spawn）→ 标记 + 直接写 cancelled 终态；
/// 3. **working 但未注册**（spawn 与注册之间的启动窗口）→ 标记 +
///    有界重试；闭包「先注册后查标记」保证标记一定会被兑现。
pub async fn cancel_command_flow(state: &AppState, command_id: &str) -> CancelFlow {
    use crate::services::proc_control::CancelOutcome;
    match state.headless_procs.cancel(command_id) {
        CancelOutcome::Cancelling | CancelOutcome::AlreadyCancelling => {
            return CancelFlow::Cancelling;
        }
        CancelOutcome::AlreadyExited => {
            return wait_terminal_flow(state, command_id).await;
        }
        CancelOutcome::Failed(e) => return CancelFlow::CancelFailed(e.describe()),
        CancelOutcome::NotRunning => {}
    }

    let status = state.command_store.status_of(command_id).await;
    match status.as_deref() {
        Some("queued") | Some("sent") => {
            state.headless_procs.mark_cancelled_before_start(command_id);
            write_cancelled_state(state, command_id).await;
            CancelFlow::Cancelled
        }
        Some("working") => {
            // 启动窗口竞态：spawn 成功与注册之间取消会扑空。闭包先注册后查标记，
            // 所以标记必然兑现；这里做有界重试，窗口已过且注册成功则走真实终止。
            state.headless_procs.mark_cancelled_before_start(command_id);
            for _ in 0..5 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                match state.headless_procs.cancel(command_id) {
                    CancelOutcome::Cancelling | CancelOutcome::AlreadyCancelling => {
                        return CancelFlow::Cancelling;
                    }
                    CancelOutcome::AlreadyExited => {
                        return wait_terminal_flow(state, command_id).await;
                    }
                    CancelOutcome::Failed(e) => {
                        return CancelFlow::CancelFailed(e.describe());
                    }
                    CancelOutcome::NotRunning => {}
                }
                // 命令已离开 working（自然完成 / spawn 失败）→ 不再等。
                if state.command_store.status_of(command_id).await.as_deref() != Some("working") {
                    break;
                }
            }
            // 仍未注册（spawn 仍在进行或将失败）：标记已在，闭包注册后会自己
            // 兑现取消 —— 如实回答「正在取消」。
            CancelFlow::Cancelling
        }
        Some(terminal) => CancelFlow::AlreadyFinished(terminal.to_string()),
        None => CancelFlow::Unknown,
    }
}

/// 进程已退出但终态尚未落库（毫秒级窗口）：有界等待终态写库后按「已结束」
/// 回答 —— 既不改写终态，也不把它报告成「取消成功」。
async fn wait_terminal_flow(state: &AppState, command_id: &str) -> CancelFlow {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match state.command_store.status_of(command_id).await {
            Some(st) if st != "working" && st != "queued" && st != "sent" => {
                return CancelFlow::AlreadyFinished(st);
            }
            None => return CancelFlow::Unknown,
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return CancelFlow::AlreadyFinished("working".to_string());
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// 排队期取消的终态写入（与 command_runner 取消终态同一套语义）：
/// failed / reason=cancelled、转录留痕、终端 Stopped、latestCommandId 清空。
async fn write_cancelled_state(state: &AppState, command_id: &str) {
    let conv_id = state.command_store.conversation_of(command_id).await;
    let agent_id = conv_id
        .as_deref()
        .and_then(|cid| state.conversations.get(cid))
        .map(|c| c.agent_id.clone());
    let message = "Command cancelled by user.".to_string();
    state
        .command_store
        .set_failed(
            command_id,
            message.clone(),
            Some("cancelled".to_string()),
            None,
        )
        .await;
    if let Some(conv) = conv_id.as_deref() {
        command_runner::append_to_conversation(
            state,
            conv,
            "error",
            &message,
            None,
            Some(command_id),
        )
        .await;
        state.conversations.set_latest_command(conv, None);
        command_runner::emit(
            state,
            "conversations-changed",
            serde_json::json!({ "id": conv }),
        );
    }
    if let Some(agent) = agent_id {
        let mut map = state.terminal.agents.write().await;
        if let Some(term) = map.get_mut(&agent) {
            term.append_line(&message, OutputType::System);
            term.set_status(crate::services::terminal_state::AgentStatus::Stopped);
        }
        drop(map);
        command_runner::emit(state, "terminal-updated", serde_json::json!({}));
    }
}

/// POST /api/message/{id}/cancel —— 终止一条 headless 命令（真实进程树终止）。
///
/// 响应：
/// - 200 `{"success": true, "status": "cancelling"}` —— 终止已成功发起；
/// - 200 `{"success": true, "status": "cancelled"}` —— 排队期取消，终态已写入；
/// - 409 `{"success": false, "status": <当前态>, "error": "command already finished"}`
///   —— 自然完成已确立 / 已是终态（不报告为成功取消）；
/// - 500 `{"success": false, "status": "failed", "error": "..."}` —— 终止失败
///   （权限不足 / taskkill 启动失败等），命令仍在运行，可重试；
/// - 404 `{"success": false, "error": "unknown commandId"}`。
async fn handle_cancel_message(
    Path(id): Path<String>,
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Response {
    if id.trim().is_empty() {
        return json_response(
            400,
            serde_json::json!({ "success": false, "error": "commandId is empty" }),
        );
    }
    match cancel_command_flow(&state, id.trim()).await {
        CancelFlow::Cancelling => Json(serde_json::json!({
            "success": true,
            "status": "cancelling",
            "commandId": id,
        }))
        .into_response(),
        CancelFlow::Cancelled => Json(serde_json::json!({
            "success": true,
            "status": "cancelled",
            "commandId": id,
        }))
        .into_response(),
        CancelFlow::AlreadyFinished(current) => json_response(
            409,
            serde_json::json!({
                "success": false,
                "status": current,
                "commandId": id,
                "error": "command already finished",
            }),
        ),
        CancelFlow::CancelFailed(reason) => json_response(
            500,
            serde_json::json!({
                "success": false,
                "status": "failed",
                "commandId": id,
                "error": reason,
            }),
        ),
        CancelFlow::Unknown => json_response(
            404,
            serde_json::json!({ "success": false, "error": "unknown commandId" }),
        ),
    }
}

async fn handle_discovery_refresh(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> Json<AgentsResponse> {
    let new_agents = super::agent_discovery::discover();
    {
        let mut agents = state.agents.write().await;
        *agents = new_agents.clone();
    }
    let default_agent = state.default_agent.read().await.clone();

    let api_agents: Vec<AgentEntryApi> = new_agents
        .iter()
        .map(|a| {
            let mut api = AgentEntryApi::from(a);
            api.active = api.installed && a.id == default_agent;
            api.workdir = state.workdir_prefs.get(&a.id);
            api
        })
        .collect();

    log::info!("Agent discovery refreshed: {} agents", new_agents.len());
    Json(AgentsResponse {
        agents: api_agents,
        default_agent,
    })
}

// ─── Pairing (配对) ──────────────────────────────────────────────────────────

/// POST /api/pair —— 用 6 位配对码换取长期 token。
///
/// 请求：`{"code": "123456", "deviceName": "iPhone"}`
/// 响应：`{"success": true, "token": "<64 位 hex>", "deviceId": "...", "deviceName": "..."}`
///
/// 注意：这是**唯一**不需要鉴权头的业务接口（见 `auth_middleware`）。
async fn handle_pair(
    State(state): State<AppState>,
    // 必选提取器：来源地址必须来自内核（见 `start_server` 的
    // `into_make_service_with_connect_info`）。测试全部走真实 TCP，
    // 因此这里没有「本地直调 handler」的调用方。
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    Json(body): Json<PairBody>,
) -> Response {
    if body.code.trim().is_empty() {
        return json_response(
            400,
            serde_json::json!({
                "success": false,
                "error": "expected JSON body {\"code\": \"123456\"}"
            }),
        );
    }

    // 配对码一次性且 10 分钟过期：换不到就说明码错了或已失效，
    // 不区分这两种情况，避免给暴力枚举提供反馈。
    //
    // 来源地址来自内核（ConnectInfo），按来源 + 全局双层限速；被冷却时回 429
    // + Retry-After，且**不透露**是码错还是限速（与 SwiftUI 正式版同契约）。
    let source = peer.ip().to_string();
    match state.pairing.exchange_from(&body.code, Some(&source)) {
        ExchangeOutcome::RateLimited { retry_after_secs } => {
            let mut resp = json_response(
                429,
                serde_json::json!({
                    "success": false,
                    "error": "too many pairing attempts, retry later"
                }),
            );
            if let Ok(value) = axum::http::HeaderValue::from_str(&retry_after_secs.to_string()) {
                resp.headers_mut().insert("retry-after", value);
            }
            resp
        }
        ExchangeOutcome::InvalidCode => json_response(
            401,
            serde_json::json!({
                "success": false,
                "error": "invalid or expired pairing code"
            }),
        ),
        ExchangeOutcome::Token(token) => {
            // 配对码此刻已被消费（一次性）。UI 层靠这条通知得知「有设备配对成功」，
            // 否则 Setup Wizard 终步只会看到 QR 消失（url=nil）而没有任何成功反馈
            //（对齐 macOS 15c9819：NotificationCenter → pairingSuccessCount）。
            command_runner::emit(&state, "device-paired", serde_json::json!({}));

            json_response(
                200,
                serde_json::json!({
                    "success": true,
                    "token": token,
                    "deviceId": state.identity.device_id,
                    "deviceName": super::device_identity::get_device_name(),
                }),
            )
        }
    }
}

// ─── Approval (授权确认) ─────────────────────────────────────────────────────

/// GET /api/approvals/mode —— 读取当前授权模式。
async fn handle_get_approval_mode(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "success": true,
        "mode": state.approval.mode().as_str(),
    }))
}

/// POST /api/approvals/mode —— 切换授权模式。
async fn handle_set_approval_mode(
    State(state): State<AppState>,
    Json(body): Json<ApprovalModeBody>,
) -> Response {
    let Some(mode) = ApprovalMode::parse(&body.mode) else {
        return json_response(
            400,
            serde_json::json!({
                "success": false,
                "error": "expected JSON body {\"mode\": \"safe\"|\"askAll\"|\"auto\"}"
            }),
        );
    };
    state.approval.set_mode(mode);
    log::info!("Approval mode set to: {}", mode.as_str());
    json_response(
        200,
        serde_json::json!({ "success": true, "mode": mode.as_str() }),
    )
}

/// GET /api/approvals —— 列出全部待确认命令。
async fn handle_list_approvals(State(state): State<AppState>) -> Json<serde_json::Value> {
    let approvals = state.approval.pending_approvals();
    Json(serde_json::json!({ "success": true, "approvals": approvals }))
}

/// GET /api/approvals/{id} —— 一条审批现在的处境。
///
/// 与 macOS `HTTPAPI.approvalStatusResponse` 逐字段一致：
/// - `{"status": "pending", "approval": {...}}` —— 还挂着，没结论
/// - `{"status": "approved", "commandId": "cmd_…"}` —— 已批准且已派发
/// - `{"status": "approved"}` —— 已批准、commandId 还没挂上（毫秒级窗口，继续等）
/// - `{"status": "denied" | "expired" | "failed"}`
/// - 404 `unknown or expired approval` —— 服务端不认识（重启过 / 记录已淘汰）
///
/// 为什么要有它：挂起的命令在批准之前**没有 commandId**（真正执行时才生成），
/// 客户端只靠「审批还在不在列表里」分不清批准 / 拒绝 / 超时，旧实现只能拿对话
/// 转录里最新出现的 commandId 去猜 —— 同一对话里别的设备发命令就会认错。
async fn handle_get_approval(Path(id): Path<String>, State(state): State<AppState>) -> Response {
    if id.is_empty() || id.starts_with("mode") {
        return json_response(
            404,
            serde_json::json!({ "success": false, "error": "unknown approval" }),
        );
    }
    // 🚨 状态只能来自**一次** `snapshot`：早期实现先查终态、再查 pending，
    // 两次独立加锁之间存在「已从 pending 移出、终态也已写入」的切换点，
    // 若另一台设备正好在此刻批准/拒绝，两次查询会分别落到写入前后而都得不到结果 → 错误 404。
    match state.approval.snapshot(&id) {
        ApprovalSnapshot::Resolved(outcome) => {
            let mut payload = serde_json::json!({
                "success": true,
                "status": outcome.status.as_str(),
            });
            if let Some(command_id) = outcome.command_id.as_deref() {
                if !command_id.is_empty() {
                    payload["commandId"] = serde_json::json!(command_id);
                }
            }
            if let Some(conv) = outcome.conversation_id.as_deref() {
                if !conv.is_empty() {
                    payload["conversationId"] = serde_json::json!(conv);
                }
            }
            if let Some(error) = outcome.error.as_deref() {
                if !error.is_empty() {
                    payload["error"] = serde_json::json!(error);
                }
            }
            Json(payload).into_response()
        }
        ApprovalSnapshot::Pending(approval) => Json(serde_json::json!({
            "success": true,
            "status": "pending",
            "approval": approval,
        }))
        .into_response(),
        ApprovalSnapshot::Unknown => json_response(
            404,
            serde_json::json!({ "success": false, "error": "unknown or expired approval" }),
        ),
    }
}

/// POST /api/approvals/{id} —— 用户对某条挂起命令做出决定。
///
/// 请求：`{"action": "approve" | "deny" | "always_approve"}`
/// `approve` / `always_approve` 会复用 `submit_command` 立即执行正文。
async fn handle_decide_approval(
    Path(id): Path<String>,
    State(state): State<AppState>,
    Json(body): Json<ApprovalDecisionBody>,
) -> Response {
    if id.is_empty() || id.starts_with("mode") {
        return json_response(
            404,
            serde_json::json!({ "success": false, "error": "unknown approval" }),
        );
    }

    let Some(resolution) = state.approval.decide(&id, &body.action) else {
        return json_response(
            404,
            serde_json::json!({ "success": false, "error": "unknown or expired approval" }),
        );
    };

    match resolution.action.as_str() {
        "deny" => {
            // 拒绝也要留痕（与 macOS ConversationCommandService.decide 一致）：
            // 否则手机端那条消息在转录里彻底消失，用户以为没发出去。
            if let Some(conv_id) = &resolution.conversation_id {
                command_runner::append_to_conversation(
                    &state,
                    conv_id,
                    "system",
                    "Command denied by user.",
                    None,
                    None,
                )
                .await;
            }
            let mut payload = serde_json::json!({ "success": true, "status": "denied" });
            // 拒绝也回传归属：手机端（尤其 Watch 来源）用它把回执对到正确的对话页。
            if let Some(conv) = resolution.conversation_id.as_deref() {
                if !conv.is_empty() {
                    payload["conversationId"] = serde_json::json!(conv);
                }
            }
            json_response(200, payload)
        }
        "approve" | "always_approve" => {
            let Some(text) = resolution.text else {
                // 记录「批准了但没正文」，否则关掉弹窗的客户端只会看到 404。
                state
                    .approval
                    .mark_failed(&id, "approval has no command text");
                return json_response(
                    409,
                    serde_json::json!({
                        "success": false,
                        "error": "approval has no command text"
                    }),
                );
            };
            // 复用与 message 相同的执行路径，保证回显与响应一致。
            // 批准后回**提交时所属的对话**执行（pending 记住了归属，
            // 与 macOS ConversationCommandService.decide 一致）；
            // 缺省（旧 pending / 桌面路径）回落 active 对话。
            match submit_command(
                &state,
                &text,
                resolution.conversation_id.as_deref(),
                None,
                None,
                None,
            )
            .await
            {
                Ok(response) => {
                    // 这条命令实际落入的对话：pending 记住了归属；缺省时用执行层
                    // 解析出来的 sessionId（Windows 上它就是对话 id）。
                    let conversation = resolution
                        .conversation_id
                        .as_deref()
                        .or(response.session_id.as_deref());
                    // 🚨 关联的唯一权威来源：审批 id → 实际执行的 commandId。
                    // 手机端关掉确认弹窗后靠它继续轮询，不再猜"对话里最新的 commandId"。
                    if let Some(command_id) = response.command_id.as_deref() {
                        state.approval.attach_command(&id, command_id, conversation);
                    }
                    // 回传 conversationId：手机端（尤其 Watch 语音路径）可能根本没传，
                    // 缺了它 Watch 的完成回执会对不上对话页。
                    let mut payload = serde_json::to_value(&response)
                        .unwrap_or_else(|_| serde_json::json!({ "success": true }));
                    if let Some(conv) = conversation {
                        if !conv.is_empty() {
                            payload["conversationId"] = serde_json::json!(conv);
                        }
                    }
                    Json(payload).into_response()
                }
                Err(status) => {
                    state
                        .approval
                        .mark_failed(&id, &format!("submit failed (HTTP {})", status.as_u16()));
                    json_response(
                        status.as_u16(),
                        serde_json::json!({
                            "success": false,
                            "error": format!("submit failed (HTTP {})", status.as_u16())
                        }),
                    )
                }
            }
        }
        _ => json_response(
            400,
            serde_json::json!({ "success": false, "error": "unknown action" }),
        ),
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::agent_discovery::AgentEntry;
    use crate::services::terminal_state::TerminalManager;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicU16, Ordering};
    use std::time::Duration;

    static NEXT_PORT: AtomicU16 = AtomicU16::new(19500);

    /// 集成测试使用的固定 token。
    ///
    /// 真实路径下 token 是随机生成并落盘的，测试无法预先得知；
    /// 而裸 TCP 测试体必须自己拼鉴权头，因此这里注入一个可预期的 token。
    const TEST_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    // TC-HS-00（Unix）：监听 socket 必须带 SO_REUSEADDR
    //
    // 这是「更新安装失败后原端口恢复」的前提：上一轮连接会让本端进入 TIME_WAIT，
    // 没有该选项时立即重新 bind 会 EADDRINUSE，端口漂到 +1，手机端记住的地址失效。
    // （CI 上曾被 `lifecycle::stop_then_start_restores_on_same_port` 抓到。）
    //
    // 🚨 仅 Unix：Windows 语义完全不同，生产代码显式关闭 reuse 并设置
    // SO_EXCLUSIVEADDRUSE —— 对应的真实 socket option 检查见 TC-HS-W00。
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_listener_sets_reuse_address() {
        let port = next_port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let listener = bind_listener(addr).expect("bind");
        let std_listener: std::net::TcpListener = listener.into_std().expect("into_std");
        let sock = socket2::SockRef::from(&std_listener);
        assert_eq!(
            sock.reuse_address().expect("query SO_REUSEADDR"),
            true,
            "Unix 监听 socket 必须开启 SO_REUSEADDR，否则 TIME_WAIT 会挡住原端口恢复"
        );
    }

    // Windows 下用原生 getsockopt 查询**真实** socket option，不靠代码注释。
    #[cfg(windows)]
    fn get_bool_sockopt(socket: &socket2::Socket, optname: i32) -> std::io::Result<bool> {
        use std::os::windows::io::AsRawSocket;
        const SOL_SOCKET: i32 = 0xffff;
        unsafe extern "system" {
            fn getsockopt(
                s: usize,
                level: i32,
                optname: i32,
                optval: *mut u8,
                optlen: *mut i32,
            ) -> i32;
        }
        let mut value: i32 = 0;
        let mut len = std::mem::size_of::<i32>() as i32;
        let rc = unsafe {
            getsockopt(
                socket.as_raw_socket() as usize,
                SOL_SOCKET,
                optname,
                &mut value as *mut i32 as *mut u8,
                &mut len,
            )
        };
        if rc == 0 {
            Ok(value != 0)
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    // TC-HS-W00（Windows）：真实 socket option 必须与生产语义一致
    #[cfg(windows)]
    #[test]
    fn windows_socket_options_are_exclusive() {
        const SO_REUSEADDR: i32 = 0x0004;
        const SO_EXCLUSIVEADDRUSE: i32 = -5;
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let socket = configure_socket(addr).expect("configure socket");
        assert_eq!(
            get_bool_sockopt(&socket, SO_REUSEADDR).expect("query SO_REUSEADDR"),
            false,
            "Windows 绝不能用 SO_REUSEADDR（会允许第二个 socket 抢占端口）"
        );
        assert_eq!(
            get_bool_sockopt(&socket, SO_EXCLUSIVEADDRUSE).expect("query SO_EXCLUSIVEADDRUSE"),
            true,
            "Windows 必须用 SO_EXCLUSIVEADDRUSE 保证端口独占"
        );
    }

    // TC-HS-01  第二个 listener 不得共享当前监听地址（真 bind，不只看 socket option）
    //
    // Unix 的 SO_REUSEADDR 只放开 TIME_WAIT 复用，不会让两个活着的 listener
    // 抢同一个端口；Windows 的 SO_EXCLUSIVEADDRUSE 更严格。两端都必须成立。
    #[tokio::test]
    async fn second_listener_cannot_share_port() {
        let port = next_port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let first = bind_listener(addr).expect("first bind");
        assert!(
            bind_listener(addr).is_err(),
            "第二个 listener 不得共享同一监听地址"
        );
        drop(first);
        // 原 listener 释放后应能重新绑定（同端口）
        let again = bind_listener(addr).expect("释放后同端口重绑");
        drop(again);
    }

    // ─── Windows 专属：独占语义 / 恢复 / 回落 ────────────────────────────────
    // 这些测试只在 Windows 编译运行（CI 的 windows job 会跑；本机 macOS 无法验证）。

    // TC-HS-W01  Windows：第二个 listener 不能抢占已占用端口
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_exclusive_blocks_second_listener() {
        let port = next_port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let first = bind_listener(addr).expect("first bind");
        // 即使对方也试图"独占"，也不能挤掉第一个监听者
        assert!(
            bind_listener(addr).is_err(),
            "Windows 的 SO_EXCLUSIVEADDRUSE 必须阻止第二个监听者"
        );
        drop(first);
    }

    // TC-HS-W01b（Windows）：**端口劫持攻击模拟** —— 其他本地进程主动打开
    // SO_REUSEADDR 也不能抢走 BrewPing 已独占的 0.0.0.0:port。
    // 这正是 Windows 与 Unix 语义不同的危险点，必须有真实 bind 断言。
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_reuseaddr_attacker_cannot_hijack_port() {
        use socket2::{Domain, Protocol, Socket, Type};
        let port = next_port();
        let addr: SocketAddr = format!("0.0.0.0:{port}").parse().unwrap();
        let production = bind_listener(addr).expect("BrewPing 生产 listener");

        let attacker =
            Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).expect("攻击者 socket");
        attacker
            .set_reuse_address(true)
            .expect("攻击者设置 SO_REUSEADDR");
        assert!(
            attacker.bind(&addr.into()).is_err(),
            "即使攻击者启用 SO_REUSEADDR，也不得抢占 BrewPing 的独占监听"
        );
        drop(production);
    }

    // TC-HS-01b（Unix）：同样验证 0.0.0.0 上的第二个监听者无法共享
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_reuseaddr_cannot_share_wildcard_port() {
        use socket2::{Domain, Protocol, Socket, Type};
        let port = next_port();
        let addr: SocketAddr = format!("0.0.0.0:{port}").parse().unwrap();
        let production = bind_listener(addr).expect("生产 listener");
        let attacker = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        attacker.set_reuse_address(true).unwrap();
        assert!(
            attacker.bind(&addr.into()).is_err(),
            "Unix 的 SO_REUSEADDR 也不允许两个活着的 listener 共享端口"
        );
        drop(production);
    }

    // TC-HS-W02  Windows：正常停止 → 重启后仍在原端口
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_restart_keeps_same_port() {
        let port = next_port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let first = bind_listener(addr).expect("first bind");
        drop(first);
        let restarted = bind_listener(addr).expect("重启绑定");
        assert_eq!(
            restarted.local_addr().unwrap().port(),
            port,
            "Windows 恢复必须使用原端口"
        );
    }

    // TC-HS-W03  Windows：外部进程真占用端口时，回落策略仍生效
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_fallback_when_port_really_taken() {
        let port = next_port();
        let holder = std::net::TcpListener::bind(("127.0.0.1", port)).expect("external holder");
        let (bound, handle) = start_server(test_state(), port, None)
            .await
            .expect("fallback 应成功");
        assert_ne!(bound, port, "端口被真实监听占用时必须回落到备用端口");
        handle.abort();
        let _ = holder;
    }

    // TC-HS-W04  Windows：对端进入 TIME_WAIT 时，有限重试后恢复原端口
    // 🚨 必须 multi_thread：测试体用同步 TcpStream::connect/read_to_end，而服务端
    // 任务跑在同一 tokio runtime 上 —— 单线程 runtime 会被同步 IO 阻塞导致
    // 服务端永不被调度 → 死锁（run #201/#202 该测试挂起 3 小时直到 job 超时）。
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn windows_timewait_recovery_prefers_original_port() {
        let port = next_port();
        let (initial, handle) = start_server(test_state(), port, None)
            .await
            .expect("初始启动");
        assert_eq!(initial, port);
        {
            use std::io::{Read, Write};
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            stream
                .write_all(
                    b"GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let mut buf = Vec::new();
            let _ = stream.read_to_end(&mut buf); // 服务端主动关闭 → 本端 TIME_WAIT
        }
        handle.abort();
        let _ = handle.await; // 等 listener 真正 drop

        // 与 lifecycle 恢复路径保持同一个有界窗口：40×250ms = 10s
        let mut recovered = None;
        for _ in 0..40 {
            if let Ok(pair) = start_server_strict(test_state(), port, None).await {
                recovered = Some(pair);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        let (bound, h) = recovered.expect("10s 内应恢复原端口");
        assert_eq!(bound, port, "TIME_WAIT 不得导致端口漂移");
        h.abort();
    }

    fn next_port() -> u16 {
        // start_server 会依次尝试 port..port+3，步长 8 保证并行测试互不冲突
        NEXT_PORT.fetch_add(8, Ordering::SeqCst)
    }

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

    /// 每个测试用例独立的授权状态文件，避免污染真实 `~/.brewping/approval.json`。
    fn approval_test_path() -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "brewping-http-approval-{}.json",
            uuid::Uuid::new_v4().simple()
        ));
        path
    }

    /// 同上：模型偏好的测试文件也必须隔离，否则会写到用户真实的 `~/.brewping/models.json`。
    fn model_prefs_test_path() -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "brewping-http-models-{}.json",
            uuid::Uuid::new_v4().simple()
        ));
        path
    }

    /// 同上：工作目录偏好的测试文件也必须隔离。
    fn workdir_prefs_test_path() -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "brewping-http-workdirs-{}.json",
            uuid::Uuid::new_v4().simple()
        ));
        path
    }

    /// 对话仓库的测试目录隔离（禁止写真实 ~/.brewping/conversations）。
    fn conversations_test_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "brewping-http-convs-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_state() -> AppState {
        let agents = vec![
            entry("opencode", "OpenCode", true, Some("opencode")),
            entry("claude-code", "Claude Code", false, None),
        ];
        AppState {
            identity: DeviceIdentity {
                device_id: "bp_win_00000000".to_string(),
                created_at: "2026-01-01T00:00:00+00:00".to_string(),
            },
            lan_ip: "127.0.0.1".to_string(),
            port: 0,
            agents: Arc::new(RwLock::new(agents)),
            default_agent: Arc::new(RwLock::new("opencode".to_string())),
            conversations: Arc::new(ConversationStore::with_dir(conversations_test_dir())),
            active_conversation_id: Arc::new(RwLock::new(None)),
            terminal: TerminalManager::new(),
            command_store: CommandStore::new(),
            pairing: Arc::new(PairingStore::with_fixed_token(TEST_TOKEN)),
            approval: Arc::new(ApprovalGate::with_path(approval_test_path())),
            model_prefs: Arc::new(ModelPrefs::with_path(model_prefs_test_path())),
            workdir_prefs: Arc::new(WorkdirPrefs::with_path(workdir_prefs_test_path())),
            app_events: None,
            exec_lock: Arc::new(tokio::sync::Mutex::new(())),
            headless_procs: crate::services::proc_control::HeadlessProcRegistry::new(),
        }
    }

    struct TestServer {
        port: u16,
        state: AppState,
        _handle: tokio::task::JoinHandle<()>,
    }

    async fn spawn_server() -> TestServer {
        let state = test_state();
        let (port, handle) = start_server(state.clone(), next_port(), None)
            .await
            .expect("HTTP 服务应能成功绑定端口");
        TestServer {
            port,
            state,
            _handle: handle,
        }
    }

    /// 写一个「桩 CLI」脚本：Windows 写成 `.cmd`，macOS/Linux 写成可执行 `sh`。
    ///
    /// 两套 body 都传进来，各平台只用自己那份 —— 这样同一条执行链（spawn →
    /// 流式增量 → 终态落库）在两个平台上都能被真实覆盖，而不是把测试整体
    /// 用 `cfg(windows)` 关掉（那样 macOS 上「消息能不能发出去」就没人验了）。
    fn write_stub(tag: &str, sh_body: &str, cmd_body: &str) -> std::path::PathBuf {
        #[cfg(windows)]
        {
            let path =
                std::env::temp_dir().join(format!("brewping-{tag}-{}.cmd", uuid::Uuid::new_v4()));
            std::fs::write(&path, cmd_body.as_bytes()).unwrap();
            path
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let path =
                std::env::temp_dir().join(format!("brewping-{tag}-{}.sh", uuid::Uuid::new_v4()));
            std::fs::write(&path, format!("#!/bin/sh\n{sh_body}")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }
    }

    /// 最小化 HTTP/1.1 客户端：直接使用裸 TCP，避免引入额外测试依赖。
    /// 默认携带合法鉴权头（绝大多数接口都需要）。
    fn request(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
        request_authorized(port, method, path, body, true)
    }

    /// 不携带鉴权头的请求，用于验证 401。
    fn request_anonymous(port: u16, method: &str, path: &str, body: Option<&str>) -> (u16, String) {
        request_authorized(port, method, path, body, false)
    }

    fn request_authorized(
        port: u16,
        method: &str,
        path: &str,
        body: Option<&str>,
        authorized: bool,
    ) -> (u16, String) {
        let payload = body.unwrap_or("");
        // 🚨 整套测试并发跑时，Windows 上偶发 connect 超时（WSAETIMEDOUT 10060）——
        //    单个用例隔离跑 5/5 稳定，说明是 socket 资源竞争，不是产品缺陷。
        //    这里重试几次把它压掉，免得把环境抖动误报成回归（CI 上也更稳）。
        let mut stream = None;
        for attempt in 0..5 {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) if attempt == 4 => {
                    panic!("连接 HTTP 服务失败（重试 5 次）: {e}");
                }
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
        let mut stream = stream.expect("stream must be set by the retry loop");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();

        let auth_headers = if authorized {
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("系统时间早于 UNIX 纪元")
                .as_secs();
            format!(
                "Authorization: Bearer {TEST_TOKEN}\r\nX-BrewPing-Timestamp: {timestamp}\r\nX-BrewPing-Nonce: {}\r\n",
                uuid::Uuid::new_v4()
            )
        } else {
            String::new()
        };

        let raw_req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n{auth_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.as_bytes().len()
        );
        stream.write_all(raw_req.as_bytes()).unwrap();
        stream.flush().unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).to_string();
        let status: u16 = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap_or_else(|| panic!("无法解析响应状态行: {:?}", text.lines().next()));
        let body = match text.find("\r\n\r\n") {
            Some(i) => text[i + 4..].to_string(),
            None => String::new(),
        };
        (status, body)
    }

    fn json(body: &str) -> serde_json::Value {
        serde_json::from_str(body).unwrap_or_else(|e| panic!("响应不是合法 JSON: {e} —— {body}"))
    }

    fn post(port: u16, path: &str, body: &str) -> (u16, serde_json::Value) {
        let (code, raw) = request(port, "POST", path, Some(body));
        (code, json(&raw))
    }

    fn get(port: u16, path: &str) -> (u16, serde_json::Value) {
        let (code, raw) = request(port, "GET", path, None);
        (code, json(&raw))
    }

    fn patch(port: u16, path: &str, body: &str) -> (u16, serde_json::Value) {
        let (code, raw) = request(port, "PATCH", path, Some(body));
        (code, json(&raw))
    }

    // ─── CommandStore 状态机 ─────────────────────────────────────────────────

    // TC-CS-01  正常状态迁移 queued → working → completed
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn command_store_happy_path() {
        let store = CommandStore::new();
        store.insert_pending("cmd_1", Some("conv_1")).await;
        assert_eq!(store.get("cmd_1").await.unwrap().status, "queued");

        store.set_working("cmd_1").await;
        assert_eq!(store.get("cmd_1").await.unwrap().status, "working");

        store
            .set_completed("cmd_1", "done".into(), Some(1.25))
            .await;
        let e = store.get("cmd_1").await.unwrap();
        assert_eq!(e.status, "completed");
        assert_eq!(e.response.as_deref(), Some("done"));
        assert_eq!(e.duration, Some(1.25));
        assert!(e.error.is_none());
    }

    // TC-CS-02  失败迁移携带 error / failureReason
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn command_store_failure_path() {
        let store = CommandStore::new();
        store.insert_pending("cmd_2", Some("conv_2")).await;
        store.set_working("cmd_2").await;
        store
            .set_failed(
                "cmd_2",
                "boom".into(),
                Some("process_exited".into()),
                Some(0.5),
            )
            .await;
        let e = store.get("cmd_2").await.unwrap();
        assert_eq!(e.status, "failed");
        assert_eq!(e.error.as_deref(), Some("boom"));
        assert_eq!(e.failure_reason.as_deref(), Some("process_exited"));
    }

    // TC-CS-03  run 阶段推导：只映射真实状态，stalled 阈值与 macOS RunTiming 一致（30s）
    #[test]
    fn run_phase_matches_conversation_run_vocabulary() {
        let now = 1_000_000u64;
        assert_eq!(run_phase("queued", None, now), "queued");
        assert_eq!(run_phase("sent", None, now), "queued");
        assert_eq!(run_phase("working", None, now), "thinking");
        assert_eq!(run_phase("working", Some(now - 1_000), now), "streaming");
        assert_eq!(run_phase("working", Some(now - 29_999), now), "streaming");
        assert_eq!(
            run_phase("working", Some(now - RUN_STALL_MS), now),
            "stalled"
        );
        assert_eq!(
            run_phase("completed", Some(now - 999_999), now),
            "completed"
        );
        assert_eq!(run_phase("completed_with_raw", None, now), "completed");
        assert_eq!(run_phase("failed", None, now), "failed");
        assert_eq!(run_phase("unknown_status", None, now), "idle");
    }

    // TC-CS-04  mark_output 记录最后输出时刻（thinking → streaming / stalled 的依据）
    // NOTE: 多线程运行时（同 TC-CS-01）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn command_store_mark_output() {
        let store = CommandStore::new();
        store.insert_pending("cmd_out", Some("conv_out")).await;
        assert!(store.get("cmd_out").await.unwrap().last_output_ms.is_none());
        store.mark_output("cmd_out").await;
        assert!(store.get("cmd_out").await.unwrap().last_output_ms.is_some());
    }

    // TC-HT-IDEM  幂等重放：同 commandId 二次 POST 返回原命令，不重复执行（任务 §14）
    // NOTE: 多线程运行时（同 TC-CS-01）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn message_idempotent_replay_same_command_id() {
        let srv = spawn_server().await;
        let body = r#"{"text":"hello","commandId":"cmd_client_idem_1"}"#;
        let (_, first) = post(srv.port, "/api/message", body);
        assert_eq!(first["success"], true);
        assert_eq!(first["commandId"], "cmd_client_idem_1");

        let (_, second) = post(srv.port, "/api/message", body);
        assert_eq!(
            second["commandId"], "cmd_client_idem_1",
            "重试必须返回同一命令"
        );

        // 转录里该用户消息只有一条（没有重复执行）
        let conv_id = first["sessionId"].as_str().unwrap().to_string();
        let (_, detail) = get(srv.port, &format!("/api/conversations/{conv_id}"));
        let user_entries: Vec<&serde_json::Value> = detail["conversation"]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user" && m["text"] == "hello")
            .collect();
        assert_eq!(user_entries.len(), 1, "同 commandId 不得产生第二条用户消息");
    }

    // TC-HT-RUN  GET /api/message/{id} 携带服务端权威 run 快照（任务 §13）
    // NOTE: 多线程运行时（同 TC-CS-01）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn message_status_carries_authoritative_run() {
        let srv = spawn_server().await;
        let (_, v) = post(
            srv.port,
            "/api/message",
            r#"{"text":"hello","commandId":"cmd_run_1"}"#,
        );
        let cmd = v["commandId"].as_str().unwrap().to_string();
        let (_, status) = get(srv.port, &format!("/api/message/{cmd}"));
        let run = &status["run"];
        assert!(run.is_object(), "响应必须携带 run 快照");
        assert_eq!(run["commandId"], cmd.as_str());
        let phase = run["phase"].as_str().unwrap();
        assert!(
            [
                "queued",
                "thinking",
                "streaming",
                "stalled",
                "completed",
                "failed"
            ]
            .contains(&phase),
            "phase 必须来自 ConversationRun 词表：{phase}"
        );
        assert!(run["startedAtMs"].is_u64());
        assert!(run["updatedAtMs"].is_u64());
    }

    // TC-CS-03  边界：对不存在的 commandId 做状态迁移不得 panic、不得凭空创建记录
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn command_store_unknown_id_is_noop() {
        let store = CommandStore::new();
        store.set_working("ghost").await;
        store.set_completed("ghost", "x".into(), None).await;
        store.set_failed("ghost", "y".into(), None, None).await;
        assert!(store.get("ghost").await.is_none());
    }

    // TC-CS-04  边界：重复注册同一 commandId 会覆盖为 queued
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn command_store_reinsert_resets_state() {
        let store = CommandStore::new();
        store.insert_pending("cmd_3", Some("conv_3")).await;
        store.set_completed("cmd_3", "old".into(), Some(9.0)).await;
        store.insert_pending("cmd_3", Some("conv_3")).await;
        let e = store.get("cmd_3").await.unwrap();
        assert_eq!(e.status, "queued");
        assert!(e.response.is_none(), "重新入队应清空旧结果");
    }

    // ─── HTTP 契约（集成层） ─────────────────────────────────────────────────

    // TC-HT-01  GET /api/status 满足协议必填字段，且初始无会话
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn status_endpoint_contract() {
        let srv = spawn_server().await;
        let (code, v) = get(srv.port, "/api/status");
        assert_eq!(code, 200);
        assert_eq!(v["status"], "online");
        assert!(!v["host"].as_str().unwrap().is_empty());
        assert_eq!(v["defaultAgent"], "opencode");
        assert!(v["session"].is_null(), "初始状态不应有会话");
    }

    // TC-HT-02  GET /api/agents 返回布尔 executable 且 active 唯一
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn agents_endpoint_contract() {
        let srv = spawn_server().await;
        let (code, v) = get(srv.port, "/api/agents");
        assert_eq!(code, 200);
        let agents = v["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 2);
        assert_eq!(v["defaultAgent"], "opencode");

        for a in agents {
            assert!(a["executable"].is_boolean(), "executable 必须是布尔值");
            // active 只在 installed 且等于 defaultAgent 时为 true
            let expect_active = a["installed"].as_bool().unwrap() && a["id"] == "opencode";
            assert_eq!(a["active"].as_bool().unwrap(), expect_active);
        }
        let active_count = agents.iter().filter(|a| a["active"] == true).count();
        assert_eq!(active_count, 1, "同一时刻只能有一个活动代理");
    }

    // TC-HT-03  边界：未启动会话时投递消息自动物化新对话（对齐 macOS
    //           三层回落：无 active → 以默认 Agent 新建并激活），不再 400。
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn message_before_session_is_rejected() {
        let srv = spawn_server().await;
        let (code, v) = post(srv.port, "/api/message", r#"{"text":"hello"}"#);
        assert_eq!(code, 200, "无会话时 POST /api/message 应自动新建对话");
        assert_eq!(v["success"], true);
        assert!(
            v["sessionId"].as_str().unwrap_or("").starts_with("conv_"),
            "自动物化的会话 id 应为 conv_ 前缀"
        );
    }

    // TC-HT-04  会话生命周期：start → running → stop → 无会话
    //           （多对话新语义：start = 创建新对话并激活，sessionId 为 conv_ 前缀）
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn session_start_status_stop_flow() {
        let srv = spawn_server().await;

        let (code, v) = post(srv.port, "/api/session/start", "");
        assert_eq!(code, 200);
        assert_eq!(v["success"], true);
        assert_eq!(v["status"], "running");
        let sid = v["sessionId"].as_str().unwrap().to_string();
        assert!(sid.starts_with("conv_"), "多对话后会话 ID 前缀应为 conv_");

        let (_, status) = get(srv.port, "/api/status");
        assert_eq!(status["session"]["id"], sid.as_str());
        assert_eq!(status["session"]["status"], "running");
        assert_eq!(status["session"]["agent"], "opencode");
        assert_eq!(status["session"]["agentName"], "OpenCode");

        let (code, v) = post(srv.port, "/api/session/stop", "");
        assert_eq!(code, 200);
        assert_eq!(v["status"], "stopped");
        assert_eq!(v["sessionId"], sid.as_str());

        let (_, status) = get(srv.port, "/api/status");
        assert!(status["session"].is_null(), "停止后不应有 active 对话");
        // 对话本身保留（stop ≠ 删除）
        assert!(srv.state.conversations.get(&sid).is_some());
    }

    // TC-HT-05  边界：重复 start 会创建新对话并激活（旧对话保留，方案 §7.3）
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn session_restart_replaces_previous() {
        let srv = spawn_server().await;
        let (_, first) = post(srv.port, "/api/session/start", "");
        let (_, second) = post(srv.port, "/api/session/start", "");
        assert_ne!(first["sessionId"], second["sessionId"]);
        let (_, status) = get(srv.port, "/api/status");
        assert_eq!(status["session"]["id"], second["sessionId"]);
        // 旧对话仍在仓库里（只是不再 active）
        let first_id = first["sessionId"].as_str().unwrap().to_string();
        assert!(srv.state.conversations.get(&first_id).is_some());
    }

    // TC-HT-06  边界：无会话时 stop 仍应成功返回
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stop_without_session_is_safe() {
        let srv = spawn_server().await;
        let (code, v) = post(srv.port, "/api/session/stop", "");
        assert_eq!(code, 200);
        assert_eq!(v["success"], true);
        assert_eq!(v["status"], "stopped");
    }

    // TC-HT-07  切换默认代理不再终止会话（多对话新语义，方案 §6.2：
    //           已有对话各自绑定 agent_id，切换只是换默认）
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn switching_default_agent_keeps_active_conversation() {
        let srv = spawn_server().await;
        post(srv.port, "/api/session/start", "");

        let (code, v) = post(
            srv.port,
            "/api/agents/default",
            r#"{"agent":"claude-code"}"#,
        );
        assert_eq!(code, 200);
        assert_eq!(v["success"], true);
        assert_eq!(v["defaultAgent"], "claude-code");

        let (_, status) = get(srv.port, "/api/status");
        assert_eq!(status["defaultAgent"], "claude-code");
        // 关键差异：active 对话不受切换影响
        assert!(!status["session"].is_null(), "切换代理不得终止 active 对话");
        assert_eq!(status["session"]["agent"], "opencode", "对话仍绑定原 agent");
    }

    // TC-HT-08  端到端：会话内投递消息 → 轮询至 completed。
    //           多对话后 opencode 也走真实 headless 执行（假回显已删除），
    //           测试里把 opencode 指向一个回声 bat 充当 CLI。
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn message_roundtrip_completes() {
        let srv = spawn_server().await;
        // 回声桩：忽略参数，输出固定标记（.cmd 会经 cmd.exe 启动，参数不可靠是既知坑）
        let bat = write_stub(
            "ht08-echo",
            "echo ECHOED-RESPONSE\n",
            "@echo ECHOED-RESPONSE\r\n",
        );
        srv.state.agents.write().await[0] = crate::services::agent_discovery::AgentEntry {
            id: "opencode".to_string(),
            name: "OpenCode".to_string(),
            installed: true,
            active: true,
            executable: Some(bat.to_string_lossy().to_string()),
            version: Some("1.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        };

        post(srv.port, "/api/session/start", "");

        let (code, v) = post(srv.port, "/api/message", r#"{"text":"ping"}"#);
        assert_eq!(code, 200);
        assert_eq!(v["success"], true);
        let cmd = v["commandId"].as_str().unwrap().to_string();
        assert!(cmd.starts_with("cmd_"), "命令 ID 前缀应为 cmd_");
        assert_eq!(v["status"], "queued");

        let mut final_status = String::new();
        let mut body = serde_json::Value::Null;
        for _ in 0..30 {
            let (code, v) = get(srv.port, &format!("/api/message/{cmd}"));
            assert_eq!(code, 200);
            final_status = v["status"].as_str().unwrap_or("").to_string();
            body = v;
            if final_status == "completed" || final_status == "failed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(final_status, "completed", "命令应在超时前完成: {body}");
        assert!(
            body["response"]
                .as_str()
                .unwrap()
                .contains("ECHOED-RESPONSE"),
            "响应应来自真实 CLI 输出: {body}"
        );
        // TC-CA-04：sessionId 为真值（对话归属），不再是 "unknown"
        assert!(
            body["sessionId"]
                .as_str()
                .unwrap_or("unknown")
                .starts_with("conv_"),
            "轮询响应必须回填真实对话 ID: {body}"
        );
        let _ = std::fs::remove_file(&bat);
    }

    // TC-HT-CXL1  ★ P1-03 端到端：运行中的 headless 命令可以被**真实取消**。
    //           桩 CLI 先打印标记再睡 30s；取消后必须在有界时间内进入
    //           failed（reason=cancelled），转录留痕、调度指针清空、注册表清空。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_running_command_terminates_process() {
        let srv = spawn_server().await;
        let bat = write_stub(
            "cxl1-slow",
            "echo STARTED-MARKER\nsleep 30\n",
            "@echo STARTED-MARKER\r\n@ping -n 31 127.0.0.1 >nul\r\n",
        );
        srv.state.agents.write().await[0] = crate::services::agent_discovery::AgentEntry {
            id: "opencode".to_string(),
            name: "OpenCode".to_string(),
            installed: true,
            active: true,
            executable: Some(bat.to_string_lossy().to_string()),
            version: Some("1.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        };

        post(srv.port, "/api/session/start", "");
        let (code, v) = post(srv.port, "/api/message", r#"{"text":"slow job"}"#);
        assert_eq!(code, 200);
        let cmd = v["commandId"].as_str().unwrap().to_string();

        // 等待进入 working（spawn 完成、注册表已有条目）。
        // 🚨 working 在 spawn **之前**置位，注册发生在 spawn_blocking 里毫秒级
        // 之后 —— 断言必须等注册表出现条目，不能一看到 working 就查。
        let mut started = false;
        for _ in 0..50 {
            let (_, v) = get(srv.port, &format!("/api/message/{cmd}"));
            if v["status"] == "working" && srv.state.headless_procs.running_count() == 1 {
                started = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(started, "命令应在 5s 内进入 working 并注册");
        assert_eq!(
            srv.state.headless_procs.running_count(),
            1,
            "运行中的命令必须已注册"
        );

        // 取消：真实进程树终止
        let (code, v) = post(srv.port, &format!("/api/message/{cmd}/cancel"), "");
        assert_eq!(code, 200, "取消运行中的命令应返回 200: {v}");
        assert_eq!(v["success"], true);
        assert_eq!(v["status"], "cancelling");

        // 等待终态（Unix TERM 立即生效；Windows taskkill 同步强杀）
        let mut final_status = String::new();
        let mut body = serde_json::Value::Null;
        for _ in 0..100 {
            let (_, v) = get(srv.port, &format!("/api/message/{cmd}"));
            final_status = v["status"].as_str().unwrap_or("").to_string();
            body = v;
            if final_status == "failed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            final_status, "failed",
            "取消后必须在超时前进入 failed: {body}"
        );
        assert_eq!(
            body["failureReason"], "cancelled",
            "取消的失败原因必须是 cancelled（绝不是 Exit code: -1）: {body}"
        );
        assert!(
            body["error"].as_str().unwrap_or("").contains("cancelled"),
            "错误文案应说明是用户取消: {body}"
        );
        assert_eq!(
            srv.state.headless_procs.running_count(),
            0,
            "终态写入后注册表必须清空"
        );

        // 转录一致性：调度指针清空 + 留痕条目。
        // 🚨 终态写入是异步收尾（set_failed → 留痕 → 清指针分步执行），
        // 轮询看到 failed 的瞬间清指针可能尚未完成 —— 这里也要有界等待。
        let conv_id = body["sessionId"].as_str().unwrap().to_string();
        let mut conv = None;
        for _ in 0..50 {
            if let Some(c) = srv.state.conversations.get(&conv_id) {
                if c.latest_command_id.is_none() {
                    conv = Some(c);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let conv = conv.expect("取消后 latestCommandId 必须清空（否则前端永远 busy）");
        assert!(
            conv.latest_command_id.is_none(),
            "取消后 latestCommandId 必须清空（否则前端永远 busy）"
        );
        let last = conv.messages.last().expect("转录应有条目");
        assert_eq!(last.role, "error", "取消应留痕为 error 条目");
        assert!(
            last.text.contains("cancelled"),
            "留痕文案应说明是用户取消: {}",
            last.text
        );
        let _ = std::fs::remove_file(&bat);
    }

    // TC-HT-CXL2  ★ P1-03：排队期（尚未 spawn）取消 —— 终态直接写入，且执行器
    //           拿到串行锁后必须跳过，绝不覆盖已取消的终态。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_queued_command_skips_execution() {
        let srv = spawn_server().await;
        let bat = write_stub(
            "cxl2-echo",
            "echo QUEUED-EXECUTED\n",
            "@echo QUEUED-EXECUTED\r\n",
        );
        srv.state.agents.write().await[0] = crate::services::agent_discovery::AgentEntry {
            id: "opencode".to_string(),
            name: "OpenCode".to_string(),
            installed: true,
            active: true,
            executable: Some(bat.to_string_lossy().to_string()),
            version: Some("1.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        };

        post(srv.port, "/api/session/start", "");
        // 占住串行执行锁：命令将停在 queued
        let _exec_guard = srv.state.exec_lock.lock().await;
        let (code, v) = post(srv.port, "/api/message", r#"{"text":"queued job"}"#);
        assert_eq!(code, 200);
        let cmd = v["commandId"].as_str().unwrap().to_string();
        let conv_id = v["sessionId"].as_str().unwrap().to_string();

        // 排队期取消 → 立即 cancelled 终态
        let (code, v) = post(srv.port, &format!("/api/message/{cmd}/cancel"), "");
        assert_eq!(code, 200, "排队期取消应返回 200: {v}");
        assert_eq!(v["status"], "cancelled");
        let (_, v) = get(srv.port, &format!("/api/message/{cmd}"));
        assert_eq!(v["status"], "failed");
        assert_eq!(v["failureReason"], "cancelled");

        // 释放执行锁：执行器必须跳过（状态不得被覆盖为 working/completed）
        drop(_exec_guard);
        for _ in 0..20 {
            let (_, v) = get(srv.port, &format!("/api/message/{cmd}"));
            assert_eq!(
                v["status"], "failed",
                "执行器不得执行已取消的命令（状态被覆盖 = 取消失效）"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let conv = srv.state.conversations.get(&conv_id).expect("对话应存在");
        assert!(conv.latest_command_id.is_none());
        let _ = std::fs::remove_file(&bat);
    }

    // TC-HT-CXL3  边界：已终态命令取消 → 409；未知 commandId → 404
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_rejects_finished_and_unknown_commands() {
        let srv = spawn_server().await;
        // 未知命令 → 404
        let (code, v) = post(srv.port, "/api/message/cmd_nope/cancel", "");
        assert_eq!(code, 404);
        assert_eq!(v["error"], "unknown commandId");

        // 已终态（快速回声桩跑完）→ 409
        let bat = write_stub("cxl3-echo", "echo DONE-FAST\n", "@echo DONE-FAST\r\n");
        srv.state.agents.write().await[0] = crate::services::agent_discovery::AgentEntry {
            id: "opencode".to_string(),
            name: "OpenCode".to_string(),
            installed: true,
            active: true,
            executable: Some(bat.to_string_lossy().to_string()),
            version: Some("1.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        };
        post(srv.port, "/api/session/start", "");
        let (_, v) = post(srv.port, "/api/message", r#"{"text":"fast job"}"#);
        let cmd = v["commandId"].as_str().unwrap().to_string();
        let mut finished = false;
        for _ in 0..50 {
            let (_, v) = get(srv.port, &format!("/api/message/{cmd}"));
            if v["status"] == "completed" {
                finished = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(finished, "回声桩应在 5s 内完成");
        let (code, v) = post(srv.port, &format!("/api/message/{cmd}/cancel"), "");
        assert_eq!(code, 409, "已完成的命令不可取消: {v}");
        assert_eq!(v["status"], "completed");
        let _ = std::fs::remove_file(&bat);
    }

    /// 测试助手：把 opencode 的 executable 指向桩脚本。
    async fn set_opencode_executable(srv: &TestServer, path: &std::path::Path) {
        srv.state.agents.write().await[0] = crate::services::agent_discovery::AgentEntry {
            id: "opencode".to_string(),
            name: "OpenCode".to_string(),
            installed: true,
            active: true,
            executable: Some(path.to_string_lossy().to_string()),
            version: Some("1.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        };
    }

    // TC-HT-CXL4  ★ 竞争：cancel 落在 spawn 与 register 之间（确定性屏障，
    //             不靠线程调度运气）。路径：working 但未注册 → 标记 + 有界重试 →
    //             闭包注册后取走标记走同一套锁内终止 → 终态 failed/cancelled。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancel_during_spawn_register_window_is_honoured() {
        use crate::services::command_runner::test_hooks::{self, HookPoint};
        use std::sync::mpsc;

        let srv = spawn_server().await;
        let bat = write_stub(
            "cxl4-slow",
            "echo STARTED\nsleep 30\n",
            "@echo STARTED\r\n@ping -n 31 127.0.0.1 >nul\r\n",
        );
        set_opencode_executable(&srv, &bat).await;
        post(srv.port, "/api/session/start", "");

        let command_id = format!("cmd_win{}", uuid::Uuid::new_v4().simple());
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        // mpsc 的 Sender/Receiver 不是 Sync → 各自包一层 Mutex 才能作为
        // Fn + Send + Sync 钩子闭包的状态。
        let entered_tx = std::sync::Arc::new(std::sync::Mutex::new(entered_tx));
        let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
        test_hooks::set(&command_id, HookPoint::BeforeRegister, move || {
            let _ = entered_tx.lock().unwrap().send(());
            // 有界等待放行：即便断言失败 panic，也最多阻塞 10s 自解，
            // 不会把测试 runtime 收尾卡死。
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(10));
        });

        let (code, v) = post(
            srv.port,
            "/api/message",
            &format!(r#"{{"text":"window job","commandId":"{command_id}"}}"#),
        );
        assert_eq!(code, 200, "带幂等键提交应成功: {v}");

        // 等执行闭包到达屏障：spawn 已完成，register 尚未发生。
        let entered = tokio::task::spawn_blocking(move || {
            entered_rx.recv_timeout(std::time::Duration::from_secs(5))
        })
        .await
        .unwrap();
        assert!(entered.is_ok(), "执行闭包应到达 BeforeRegister 屏障");
        assert_eq!(
            srv.state.headless_procs.running_count(),
            0,
            "屏障期内尚未注册（真实地处于启动窗口）"
        );

        // 窗口内取消：working 但未注册 → 标记 + 有界重试。
        let (code, v) = post(srv.port, &format!("/api/message/{command_id}/cancel"), "");
        assert_eq!(code, 200, "窗口内取消应被接受: {v}");
        assert_eq!(v["status"], "cancelling");

        // 放行：闭包注册 → 取走标记 → 锁内终止。
        let _ = release_tx.send(());
        test_hooks::clear(&command_id);

        let mut final_status = String::new();
        for _ in 0..100 {
            let (_, v) = get(srv.port, &format!("/api/message/{command_id}"));
            final_status = v["status"].as_str().unwrap_or("").to_string();
            if final_status == "failed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let (_, v) = get(srv.port, &format!("/api/message/{command_id}"));
        assert_eq!(final_status, "failed", "窗口取消必须兑现为 failed: {v}");
        assert_eq!(v["failureReason"], "cancelled");
        assert_eq!(srv.state.headless_procs.running_count(), 0);
        let _ = std::fs::remove_file(&bat);
    }

    // TC-HT-CXL5  重复取消：第一次 200 cancelling；第二次要么幂等 200（仍在
    //             取消中）要么 409（已结束）——绝不 5xx / 绝不覆盖终态。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn double_cancel_is_idempotent_or_already_finished() {
        let srv = spawn_server().await;
        let bat = write_stub(
            "cxl5-slow",
            "echo GO\nsleep 30\n",
            "@echo GO\r\n@ping -n 31 127.0.0.1 >nul\r\n",
        );
        set_opencode_executable(&srv, &bat).await;
        post(srv.port, "/api/session/start", "");
        let (_, v) = post(srv.port, "/api/message", r#"{"text":"double cancel"}"#);
        let cmd = v["commandId"].as_str().unwrap().to_string();
        let mut running = false;
        for _ in 0..50 {
            let (_, v) = get(srv.port, &format!("/api/message/{cmd}"));
            if v["status"] == "working" && srv.state.headless_procs.running_count() == 1 {
                running = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(running, "命令应进入运行并注册");

        let (code1, v1) = post(srv.port, &format!("/api/message/{cmd}/cancel"), "");
        assert_eq!(code1, 200);
        assert_eq!(v1["status"], "cancelling");
        let (code2, v2) = post(srv.port, &format!("/api/message/{cmd}/cancel"), "");
        assert!(
            (code2 == 200 && v2["status"] == "cancelling") || code2 == 409,
            "重复取消必须幂等或已结束（不得 5xx）: {code2} {v2}"
        );

        let mut final_status = String::new();
        for _ in 0..100 {
            let (_, v) = get(srv.port, &format!("/api/message/{cmd}"));
            final_status = v["status"].as_str().unwrap_or("").to_string();
            if final_status == "failed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(final_status, "failed");
        let _ = std::fs::remove_file(&bat);
    }

    // TC-HT-CXL6  ★ 应用退出路径：cancel_all_sync 同步终止运行中命令树，
    //             执行链随后把终态写为 failed/cancelled、清空注册表。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn app_exit_cancel_all_sync_stops_running_headless_command() {
        let srv = spawn_server().await;
        let bat = write_stub(
            "cxl6-slow",
            "echo GO\nsleep 30\n",
            "@echo GO\r\n@ping -n 31 127.0.0.1 >nul\r\n",
        );
        set_opencode_executable(&srv, &bat).await;
        post(srv.port, "/api/session/start", "");
        let (_, v) = post(srv.port, "/api/message", r#"{"text":"exit job"}"#);
        let cmd = v["commandId"].as_str().unwrap().to_string();
        let mut running = false;
        for _ in 0..50 {
            let (_, v) = get(srv.port, &format!("/api/message/{cmd}"));
            if v["status"] == "working" && srv.state.headless_procs.running_count() == 1 {
                running = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(running, "命令应进入运行并注册");

        // 与 shutdown_services_async 同一入口（spawn_blocking 内同步调用）。
        let procs = srv.state.headless_procs.clone();
        let exited = tokio::task::spawn_blocking(move || procs.cancel_all_sync())
            .await
            .unwrap();
        assert_eq!(exited.len(), 1, "应处理唯一运行中的命令: {exited:?}");
        assert!(exited[0].1, "退出路径必须确认进程已退出: {exited:?}");

        let mut final_status = String::new();
        let mut reason = String::new();
        for _ in 0..100 {
            let (_, v) = get(srv.port, &format!("/api/message/{cmd}"));
            final_status = v["status"].as_str().unwrap_or("").to_string();
            reason = v["failureReason"].as_str().unwrap_or("").to_string();
            if final_status == "failed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(final_status, "failed");
        assert_eq!(reason, "cancelled");
        assert_eq!(srv.state.headless_procs.running_count(), 0);
        let _ = std::fs::remove_file(&bat);
    }

    // TC-HT-CXL7  ★ 高输出量端到端：stdout+stderr 各 2100 行 → 终端滚动缓冲
    //             ≤2000 行、转录完整完成（末行正确）。有界背压下的正常收尾。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn high_volume_output_bounds_terminal_and_completes() {
        let srv = spawn_server().await;
        let bat = write_stub(
            "cxl7-flood",
            "i=1\nwhile [ \"$i\" -le 2100 ]; do echo \"o-$i\"; echo \"e-$i\" >&2; i=$((i+1)); done\n",
            "@echo off\r\nfor /L %%i in (1,1,2100) do (\r\necho o-%%i\r\necho e-%%i 1>&2\r\n)\r\n",
        );
        set_opencode_executable(&srv, &bat).await;
        post(srv.port, "/api/session/start", "");
        let (code, v) = post(srv.port, "/api/message", r#"{"text":"flood job"}"#);
        assert_eq!(code, 200);
        let cmd = v["commandId"].as_str().unwrap().to_string();

        let mut final_status = String::new();
        let mut body = serde_json::Value::Null;
        for _ in 0..300 {
            let (_, v) = get(srv.port, &format!("/api/message/{cmd}"));
            final_status = v["status"].as_str().unwrap_or("").to_string();
            body = v;
            if final_status == "completed" || final_status == "failed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            final_status, "completed",
            "高输出量命令必须正常完成: {body}"
        );
        let response = body["response"].as_str().unwrap_or("");
        assert!(response.contains("o-2100"), "转录响应应包含最后一行输出");

        // 终端滚动缓冲 ≤ 2000 行，且保留的是最新行（末行 = o-2100）。
        {
            let map = srv.state.terminal.agents.read().await;
            let term = map.get("opencode").expect("terminal entry");
            assert!(
                term.output_lines.len() <= 2000,
                "终端滚动缓冲必须 ≤ 2000 行，实际 {}",
                term.output_lines.len()
            );
            let last = term.output_lines.last().expect("at least one line");
            assert_eq!(last.text, "o-2100", "末行应为最新输出");
        }
        let _ = std::fs::remove_file(&bat);
    }

    // TC-HT-CXL8  ★ 超过 4 MiB 的巨量**无换行**输出（Unix）：累积在 4 MiB 停止增长
    //             并带截断标记；单行被截断到 64 KiB；终端行数有界。
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn huge_newline_free_output_is_capped() {
        let srv = spawn_server().await;
        let bat = write_stub(
            "cxl8-huge",
            "head -c 5242880 /dev/zero | tr '\\0' a\n",
            "@echo skipped\r\n",
        );
        set_opencode_executable(&srv, &bat).await;
        post(srv.port, "/api/session/start", "");
        let (_, v) = post(srv.port, "/api/message", r#"{"text":"huge job"}"#);
        let cmd = v["commandId"].as_str().unwrap().to_string();

        let mut final_status = String::new();
        let mut body = serde_json::Value::Null;
        for _ in 0..300 {
            let (_, v) = get(srv.port, &format!("/api/message/{cmd}"));
            final_status = v["status"].as_str().unwrap_or("").to_string();
            body = v;
            if final_status == "completed" || final_status == "failed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(final_status, "completed", "巨量输出命令应完成: {body}");
        let response = body["response"].as_str().unwrap_or("");
        assert!(
            response.ends_with("[output truncated: exceeded 4 MiB]"),
            "响应末尾必须带截断标记（实际尾部: {:?}）",
            &response[response.len().saturating_sub(64)..]
        );
        assert!(
            response.len() <= 4 * 1024 * 1024 + 64,
            "累积必须在 4 MiB 上界停止增长，实际 {}",
            response.len()
        );
        {
            let map = srv.state.terminal.agents.read().await;
            let term = map.get("opencode").expect("terminal entry");
            assert!(term.output_lines.len() <= 2000);
            let limit = crate::services::terminal_state::TERMINAL_LINE_MAX_BYTES
                + "…[line truncated]".len();
            for line in &term.output_lines {
                assert!(
                    line.text.len() <= limit,
                    "单行必须被截断到 64 KiB 上界，实际 {}",
                    line.text.len()
                );
            }
        }
        let _ = std::fs::remove_file(&bat);
    }

    // TC-HT-09  边界：查询不存在的 commandId → 404 终态（对齐 macOS
    //           HTTPAPI.commandResponse）。客户端把 404 视为「这条命令查不到了」
    //           而不是网络抖动，立即停止轮询，避免无限重试。
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unknown_command_reports_failure() {
        let srv = spawn_server().await;
        let (code, v) = get(srv.port, "/api/message/cmd_not_exist");
        assert_eq!(code, 404, "未知 commandId 应返回 404 终态而非伪 200");
        assert_eq!(v["success"], false);
        assert_eq!(v["error"], "unknown commandId");
    }

    // TC-HT-10  POST /api/discovery/refresh 重新扫描并回写代理表
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn discovery_refresh_rewrites_agent_table() {
        let srv = spawn_server().await;
        let (code, v) = post(srv.port, "/api/discovery/refresh", "");
        assert_eq!(code, 200);
        let agents = v["agents"].as_array().unwrap();
        assert!(!agents.is_empty(), "真实环境扫描应至少返回目录内条目");
        assert_eq!(v["defaultAgent"], "opencode");
    }

    // TC-HT-11  边界：未知路由 → 404
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unknown_route_returns_404() {
        let srv = spawn_server().await;
        let (code, _) = request(srv.port, "GET", "/api/does-not-exist", None);
        assert_eq!(code, 404);
    }

    // TC-HT-12  边界：请求体字段缺失 / JSON 非法 → 4xx 且不得 200
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn malformed_request_body_is_rejected() {
        let srv = spawn_server().await;

        // 缺少 agent 字段
        let (code, _) = request(srv.port, "POST", "/api/agents/default", Some("{}"));
        assert!((400..500).contains(&code), "缺字段应返回 4xx，实际 {code}");

        // 非法 JSON
        let (code, _) = request(srv.port, "POST", "/api/agents/default", Some("{"));
        assert!(
            (400..500).contains(&code),
            "非法 JSON 应返回 4xx，实际 {code}"
        );

        // 缺少 text 字段
        let (code, _) = request(srv.port, "POST", "/api/message", Some("{}"));
        assert!(
            (400..500).contains(&code),
            "缺 text 应返回 4xx，实际 {code}"
        );
    }

    // TC-HT-13  端口回退：首选端口被占用时应自动顺延
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn port_fallback_when_preferred_is_taken() {
        let port = next_port();
        // 先占用首选端口
        let blocker = tokio::net::TcpListener::bind(("0.0.0.0", port))
            .await
            .unwrap();
        let (bound, handle) = start_server(test_state(), port, None)
            .await
            .expect("应回退到其他端口");
        assert_ne!(bound, port, "首选端口被占用时应使用其它端口");
        assert!(
            ((port + 1)..=(port + 3)).contains(&bound),
            "回退端口应在 {}-{} 之间，实际 {bound}",
            port + 1,
            port + 3
        );

        // 新端口应真实可用
        let (code, _) = request(bound, "GET", "/api/status", None);
        assert_eq!(code, 200);

        drop(blocker);
        handle.abort();
    }

    // TC-HT-14  并发投递：多个命令 ID 相互隔离
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_commands_are_isolated() {
        let srv = spawn_server().await;
        post(srv.port, "/api/session/start", "");

        let mut ids = Vec::new();
        for i in 0..3 {
            let (code, v) = post(srv.port, "/api/message", &format!(r#"{{"text":"msg{i}"}}"#));
            assert_eq!(code, 200);
            ids.push(v["commandId"].as_str().unwrap().to_string());
        }
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 3, "并发命令 ID 不应重复");
    }

    // ─── 鉴权（对齐 macOS PairingStore） ──────────────────────────────────────

    // TC-HT-15  受保护接口无 token → 401；公开接口无需 token
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn protected_endpoints_require_token() {
        let srv = spawn_server().await;

        // 公开：GET /api/status
        let (code, raw) = request_anonymous(srv.port, "GET", "/api/status", None);
        assert_eq!(code, 200, "健康检查必须保持公开");
        assert_eq!(json(&raw)["status"], "online");

        // 受保护：读接口
        let (code, raw) = request_anonymous(srv.port, "GET", "/api/agents", None);
        assert_eq!(code, 401);
        assert_eq!(json(&raw)["success"], false);

        // 受保护：写接口
        let (code, _) = request_anonymous(srv.port, "POST", "/api/session/start", None);
        assert_eq!(code, 401, "写操作无 token 必须拒绝");

        // 授权接口同样受保护
        let (code, _) = request_anonymous(srv.port, "GET", "/api/approvals", None);
        assert_eq!(code, 401);

        // 带上 token 后一切正常
        let (code, _) = get(srv.port, "/api/agents");
        assert_eq!(code, 200);
    }

    // TC-HT-16  配对端点：无鉴权可访问，配对码一次性
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn pair_endpoint_exchanges_code_for_token() {
        let log: EventLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let srv = spawn_server_with_events(log.clone()).await;

        // 尚未生成配对码：任何码都换不到 token
        let (code, raw) =
            request_anonymous(srv.port, "POST", "/api/pair", Some(r#"{"code":"000000"}"#));
        assert_eq!(code, 401);
        assert_eq!(json(&raw)["success"], false);

        // 生成配对码后正常兑换（注意：本接口不需要鉴权头）
        let pairing_code = srv.state.pairing.issue_pairing_code();
        let body = format!(r#"{{"code":"{pairing_code}","deviceName":"iPhone"}}"#);
        let (code, raw) = request_anonymous(srv.port, "POST", "/api/pair", Some(&body));
        assert_eq!(code, 200);
        let v = json(&raw);
        assert_eq!(v["success"], true);
        assert_eq!(v["token"], TEST_TOKEN);
        assert_eq!(v["deviceId"], "bp_win_00000000");
        assert!(
            !v["deviceName"].as_str().unwrap().is_empty(),
            "响应必须带设备名"
        );

        // 兑换成功必须广播 device-paired（对齐 macOS 15c9819：向导终步靠它
        // 显示「配对成功」并自动进入主界面），且失败尝试不得广播。
        {
            let log_guard = log.lock().expect("event log poisoned");
            assert!(
                log_guard.iter().any(|(event, _)| event == "device-paired"),
                "成功兑换后必须广播 device-paired 事件"
            );
            assert_eq!(
                log_guard
                    .iter()
                    .filter(|(e, _)| e == "device-paired")
                    .count(),
                1,
                "device-paired 只广播一次"
            );
        }

        // 一次性：同一个码不能重复兑换
        let (code, _) = request_anonymous(srv.port, "POST", "/api/pair", Some(&body));
        assert_eq!(code, 401, "配对码必须一次性");
    }

    // ─── 授权模式 / 待确认队列（对齐 macOS ApprovalGate） ─────────────────────

    // TC-HT-17  授权模式默认 safe，可读写，非法值拒绝
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn approval_mode_read_write() {
        let srv = spawn_server().await;

        let (code, v) = get(srv.port, "/api/approvals/mode");
        assert_eq!(code, 200);
        assert_eq!(v["mode"], "safe", "默认档位必须是 safe");

        let (code, v) = post(srv.port, "/api/approvals/mode", r#"{"mode":"askAll"}"#);
        assert_eq!(code, 200);
        assert_eq!(v["success"], true);
        assert_eq!(v["mode"], "askAll");

        let (_, v) = get(srv.port, "/api/approvals/mode");
        assert_eq!(v["mode"], "askAll", "模式必须真正落库");

        let (code, v) = post(srv.port, "/api/approvals/mode", r#"{"mode":"yolo"}"#);
        assert_eq!(code, 400, "非法档位必须 400");
        assert_eq!(v["success"], false);
    }

    // TC-HT-18  危险命令挂起 → approve 后复用同一执行路径
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn dangerous_message_is_pended_then_executed_on_approve() {
        let srv = spawn_server().await;
        post(srv.port, "/api/session/start", "");

        let (code, v) = post(srv.port, "/api/message", r#"{"text":"rm -rf /"}"#);
        assert_eq!(code, 200);
        assert_eq!(v["success"], true);
        assert_eq!(v["status"], "pending_approval");
        assert_eq!(v["approval"]["text"], "rm -rf /");
        assert_eq!(v["approval"]["reasons"][0]["code"], "rm_root");
        assert!(v["approval"]["createdAt"].is_string());
        let id = v["approval"]["id"].as_str().unwrap().to_string();
        assert!(id.starts_with("apv_"), "审批 ID 前缀应为 apv_");

        // 挂起期间在列表中可见
        let (_, list) = get(srv.port, "/api/approvals");
        assert_eq!(list["approvals"].as_array().unwrap().len(), 1);

        // 批准后立即执行，响应结构与 /api/message 完全一致
        let (code, v) = post(
            srv.port,
            &format!("/api/approvals/{id}"),
            r#"{"action":"approve"}"#,
        );
        assert_eq!(code, 200);
        assert_eq!(v["success"], true);
        let cmd = v["commandId"].as_str().unwrap().to_string();
        assert!(cmd.starts_with("cmd_"), "命令 ID 前缀应为 cmd_");

        // 处理后 pending 被消费
        let (_, list) = get(srv.port, "/api/approvals");
        assert_eq!(list["approvals"].as_array().unwrap().len(), 0);
    }

    // TC-HT-19  deny 只回 status，不产生任何命令
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn deny_does_not_execute_command() {
        let srv = spawn_server().await;
        post(srv.port, "/api/session/start", "");

        let (_, v) = post(
            srv.port,
            "/api/message",
            r#"{"text":"git push --force origin main"}"#,
        );
        assert_eq!(v["status"], "pending_approval");
        assert_eq!(v["approval"]["reasons"][0]["code"], "force_push");
        let id = v["approval"]["id"].as_str().unwrap().to_string();

        let (code, v) = post(
            srv.port,
            &format!("/api/approvals/{id}"),
            r#"{"action":"deny"}"#,
        );
        assert_eq!(code, 200);
        assert_eq!(v["status"], "denied");
        assert!(v["commandId"].is_null(), "拒绝后不得返回 commandId");

        let (_, list) = get(srv.port, "/api/approvals");
        assert_eq!(list["approvals"].as_array().unwrap().len(), 0);
    }

    // ─── GET /api/approvals/{id}：审批 → 命令的确定性关联（TC-HT-40..41） ─────

    /// 执行体换成不存在的命令：断言只关心 HTTP 响应，别真的去跑 CLI。
    async fn use_fake_agent(srv: &TestServer) {
        let mut agents = srv.state.agents.write().await;
        if let Some(agent) = agents.iter_mut().find(|a| a.id == "opencode") {
            agent.executable = Some("brewping-fake-cli-not-exist".to_string());
        }
    }

    // TC-HT-40  挂起 → pending；批准 → approved + 与 POST 返回一致的 commandId；
    //           拒绝 → denied；未知 → 404；`/api/approvals/mode` 不被 {id} 抢走。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn approval_status_endpoint_tracks_outcome() {
        let srv = spawn_server().await;
        use_fake_agent(&srv).await;

        let (_, v) = post(srv.port, "/api/message", r#"{"text":"rm -rf /"}"#);
        assert_eq!(v["status"], "pending_approval");
        let id = v["approval"]["id"].as_str().unwrap().to_string();

        // 1) 还挂着：明确回 pending（而不是 404）
        let (code, v) = get(srv.port, &format!("/api/approvals/{id}"));
        assert_eq!(code, 200);
        assert_eq!(v["status"], "pending");
        assert_eq!(v["approval"]["id"], id.as_str());

        // 2) 批准后：同一 approvalID 给出实际执行产生的 commandId
        let (_, decided) = post(
            srv.port,
            &format!("/api/approvals/{id}"),
            r#"{"action":"approve"}"#,
        );
        let executed = decided["commandId"].as_str().unwrap().to_string();
        let (code, v) = get(srv.port, &format!("/api/approvals/{id}"));
        assert_eq!(code, 200);
        assert_eq!(v["status"], "approved");
        assert_eq!(
            v["commandId"].as_str(),
            Some(executed.as_str()),
            "终态里的 commandId 必须就是这条审批真实执行的那条"
        );

        // 3) 幂等：重复查询答案不变、不复活 pending
        let (_, again) = get(srv.port, &format!("/api/approvals/{id}"));
        assert_eq!(again["status"], "approved");
        assert_eq!(again["commandId"].as_str(), Some(executed.as_str()));
        let (_, list) = get(srv.port, "/api/approvals");
        assert_eq!(list["approvals"].as_array().unwrap().len(), 0);

        // 4) 拒绝：明确的 denied，且不带 commandId
        let (_, v) = post(srv.port, "/api/message", r#"{"text":"git push --force"}"#);
        let denied_id = v["approval"]["id"].as_str().unwrap().to_string();
        let (_, _) = post(
            srv.port,
            &format!("/api/approvals/{denied_id}"),
            r#"{"action":"deny"}"#,
        );
        let (code, v) = get(srv.port, &format!("/api/approvals/{denied_id}"));
        assert_eq!(code, 200);
        assert_eq!(v["status"], "denied");
        assert!(v["commandId"].is_null(), "拒绝的审批不得带上 commandId");

        // 5) 未知 id → 404（客户端据此判定「结果不可用」）
        let (code, v) = get(srv.port, "/api/approvals/apv_ghost");
        assert_eq!(code, 404);
        assert_eq!(v["success"], false);

        // 6) 路由优先级：静态段 /mode 不能被 /{id} 抢走
        let (code, v) = get(srv.port, "/api/approvals/mode");
        assert_eq!(code, 200, "GET /api/approvals/mode 必须仍然可用");
        assert!(v["mode"].is_string());
    }

    // TC-HT-41  同一对话里另一台设备的命令先执行，不得污染本审批的 commandId
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn another_devices_command_does_not_leak_into_approval_result() {
        let srv = spawn_server().await;
        use_fake_agent(&srv).await;
        let conv = srv
            .state
            .conversations
            .create_with_options("opencode", None, None);

        // 同一对话里两条挂起命令（模拟两台设备各自提交）
        let (_, a) = post(
            srv.port,
            "/api/message",
            &format!(
                r#"{{"text":"rm -rf /tmp/a","conversationId":"{}"}}"#,
                conv.id
            ),
        );
        let (_, b) = post(
            srv.port,
            "/api/message",
            &format!(
                r#"{{"text":"rm -rf /tmp/b","conversationId":"{}"}}"#,
                conv.id
            ),
        );
        let approval_a = a["approval"]["id"].as_str().unwrap().to_string();
        let approval_b = b["approval"]["id"].as_str().unwrap().to_string();
        assert_ne!(approval_a, approval_b);

        // 对方先获批执行
        let (_, other) = post(
            srv.port,
            &format!("/api/approvals/{approval_b}"),
            r#"{"action":"approve"}"#,
        );
        let other_cmd = other["commandId"].as_str().unwrap().to_string();

        // 我这条还没结论：不能被"同一对话里新出现的 commandId"认领
        let (_, mine) = get(srv.port, &format!("/api/approvals/{approval_a}"));
        assert_eq!(mine["status"], "pending", "自己的审批还在挂起");
        assert!(mine["commandId"].is_null());

        let (_, decided) = post(
            srv.port,
            &format!("/api/approvals/{approval_a}"),
            r#"{"action":"approve"}"#,
        );
        let my_cmd = decided["commandId"].as_str().unwrap().to_string();
        assert_ne!(my_cmd, other_cmd, "两条命令必须各有各的 id");

        let (_, mine) = get(srv.port, &format!("/api/approvals/{approval_a}"));
        assert_eq!(mine["commandId"].as_str(), Some(my_cmd.as_str()));
        let (_, theirs) = get(srv.port, &format!("/api/approvals/{approval_b}"));
        assert_eq!(theirs["commandId"].as_str(), Some(other_cmd.as_str()));
    }

    // TC-HT-42  批准/拒绝的响应都回传真实 conversationId；客户端没传也要回填
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn decision_response_carries_conversation_id() {
        let srv = spawn_server().await;
        use_fake_agent(&srv).await;

        // ① 客户端显式指定对话：回传的就是这条
        let conv = srv
            .state
            .conversations
            .create_with_options("opencode", None, None);
        let (_, v) = post(
            srv.port,
            "/api/message",
            &format!(
                r#"{{"text":"rm -rf /tmp/a","conversationId":"{}"}}"#,
                conv.id
            ),
        );
        assert_eq!(v["status"], "pending_approval");
        let id = v["approval"]["id"].as_str().unwrap().to_string();
        let (code, v) = post(
            srv.port,
            &format!("/api/approvals/{id}"),
            r#"{"action":"approve"}"#,
        );
        assert_eq!(code, 200);
        assert_eq!(
            v["conversationId"].as_str(),
            Some(conv.id.as_str()),
            "批准响应必须带审批所属的对话"
        );
        let cmd = v["commandId"].as_str().unwrap().to_string();

        // 终态查询给出同一份归属与同一个 commandId（重复查询不重新执行）
        for _ in 0..3 {
            let (_, s) = get(srv.port, &format!("/api/approvals/{id}"));
            assert_eq!(s["status"], "approved");
            assert_eq!(s["commandId"].as_str(), Some(cmd.as_str()));
            assert_eq!(s["conversationId"].as_str(), Some(conv.id.as_str()));
        }

        // ② 客户端**没有**传 conversationId（Watch 语音路径）→ 由桌面端解析并回传
        let (_, v) = post(srv.port, "/api/message", r#"{"text":"rm -rf /tmp/b"}"#);
        assert_eq!(v["status"], "pending_approval");
        let id2 = v["approval"]["id"].as_str().unwrap().to_string();
        let (_, v) = post(
            srv.port,
            &format!("/api/approvals/{id2}"),
            r#"{"action":"approve"}"#,
        );
        let conv2 = v["conversationId"]
            .as_str()
            .expect("没传对话时也必须回传真实归属");
        assert!(!conv2.is_empty());
        let (_, s) = get(srv.port, &format!("/api/approvals/{id2}"));
        assert_eq!(s["conversationId"].as_str(), Some(conv2));

        // ③ 拒绝同样要带归属（否则 Watch 的失败回执对不上对话页）。
        //    注意：只有 pending 本身记住了对话时才有归属 —— 拒绝不执行任何东西，
        //    不会为此凭空创建一条对话（客户端没传就仍然没有，这是既有语义）。
        let (_, v) = post(
            srv.port,
            "/api/message",
            &format!(
                r#"{{"text":"git push --force","conversationId":"{}"}}"#,
                conv.id
            ),
        );
        assert_eq!(v["status"], "pending_approval");
        let id3 = v["approval"]["id"].as_str().unwrap().to_string();
        let (_, v) = post(
            srv.port,
            &format!("/api/approvals/{id3}"),
            r#"{"action":"deny"}"#,
        );
        assert_eq!(v["status"], "denied");
        assert_eq!(
            v["conversationId"].as_str(),
            Some(conv.id.as_str()),
            "拒绝回执也要带审批所属的对话"
        );
    }

    // TC-HT-21  授权档位按对话生效：固化 auto 的对话放行危险命令；
    // 未设置档位的对话回落全局 safe 照常挂起 —— 两个对话互不影响。
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn approval_mode_is_resolved_per_conversation() {
        let srv = spawn_server().await;

        // 执行体换成不存在的命令：断言只关心 HTTP 响应，别真的去跑 CLI。
        {
            let mut agents = srv.state.agents.write().await;
            if let Some(agent) = agents.iter_mut().find(|a| a.id == "opencode") {
                agent.executable = Some("brewping-fake-cli-not-exist".to_string());
            }
        }

        // 对话 A 固化 auto；对话 B 不设置（回落全局默认 safe）
        let conv_a = srv
            .state
            .conversations
            .create_with_options("opencode", None, Some("auto"));
        let conv_b = srv
            .state
            .conversations
            .create_with_options("opencode", None, None);

        let (code, v) = post(
            srv.port,
            "/api/message",
            &format!(r#"{{"text":"rm -rf /","conversationId":"{}"}}"#, conv_a.id),
        );
        assert_eq!(code, 200);
        assert_eq!(
            v["status"], "queued",
            "对话固化为 auto → 危险命令直接进入执行"
        );

        let (code, v) = post(
            srv.port,
            "/api/message",
            &format!(r#"{{"text":"rm -rf /","conversationId":"{}"}}"#, conv_b.id),
        );
        assert_eq!(code, 200);
        assert_eq!(
            v["status"], "pending_approval",
            "未设置档位的对话回落全局 safe → 照常挂起"
        );
    }

    // TC-HT-22  PATCH /api/conversations/{id}：Agent / 授权 / 模型按对话生效
    //（iOS 端对话设置的写入口；与桌面 Tauri 命令同一套存储语义）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn patch_conversation_updates_agent_model_and_approval() {
        let srv = spawn_server().await;
        let conv = srv
            .state
            .conversations
            .create_with_options("opencode", None, None);

        // 切 Agent（必须真实存在）+ 固化授权 + 设置模型覆盖
        let (code, v) = patch(
            srv.port,
            &format!("/api/conversations/{}", conv.id),
            r#"{"agentId":"claude-code","approvalMode":"askAll","modelId":"claude-sonnet-4-5","modelProviderId":"anthropic"}"#,
        );
        assert_eq!(code, 200);
        assert_eq!(v["success"], true);

        let (_, detail) = get(srv.port, &format!("/api/conversations/{}", conv.id));
        let conv_json = &detail["conversation"];
        assert_eq!(conv_json["agentId"], "claude-code");
        assert_eq!(conv_json["approvalMode"], "askAll");
        assert_eq!(conv_json["modelOverride"], "claude-sonnet-4-5");
        assert_eq!(conv_json["modelProviderOverride"], "anthropic");

        // 换 Agent 自动清除模型覆盖（旧 Agent 的模型对新 Agent 无意义）：
        // 先切回 opencode，再用空 modelId 显式清除，两条路径都验证。
        let (code, _) = patch(
            srv.port,
            &format!("/api/conversations/{}", conv.id),
            r#"{"modelId":""}"#,
        );
        assert_eq!(code, 200);
        let (_, detail) = get(srv.port, &format!("/api/conversations/{}", conv.id));
        assert!(
            detail["conversation"]["modelOverride"].is_null(),
            "空 modelId 必须清除覆盖"
        );

        // 未知 Agent 必须被拒（防止把对话绑到不存在的执行体上）
        let (code, _) = patch(
            srv.port,
            &format!("/api/conversations/{}", conv.id),
            r#"{"agentId":"no-such-agent"}"#,
        );
        assert_eq!(code, 400);
    }

    // TC-HT-20  always_approve 生效于后续命令；auto 模式全量放行
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn always_approve_and_auto_mode() {
        let srv = spawn_server().await;
        post(srv.port, "/api/session/start", "");

        // safe 下 sudo 挂起 → always_approve 把 sudo 写入白名单并立即执行
        let (_, v) = post(srv.port, "/api/message", r#"{"text":"sudo ls"}"#);
        assert_eq!(v["status"], "pending_approval");
        let id = v["approval"]["id"].as_str().unwrap().to_string();
        let (code, v) = post(
            srv.port,
            &format!("/api/approvals/{id}"),
            r#"{"action":"always_approve"}"#,
        );
        assert_eq!(code, 200);
        assert!(v["commandId"].is_string(), "always_approve 也应立即执行");

        // 同样命中的命令再来一次 → 直接放行
        let (code, v) = post(srv.port, "/api/message", r#"{"text":"sudo ls"}"#);
        assert_eq!(code, 200);
        assert_eq!(v["status"], "queued", "白名单内的 code 不应再挂起");

        // auto 模式下即使是最危险的命令也直接放行
        let (code, v) = post(srv.port, "/api/approvals/mode", r#"{"mode":"auto"}"#);
        assert_eq!(code, 200);
        let (code, v) = post(srv.port, "/api/message", r#"{"text":"rm -rf /"}"#);
        assert_eq!(code, 200);
        assert_eq!(v["status"], "queued", "auto 模式必须放行");
    }

    // TC-HT-21  边界：未知 approval id → 404
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unknown_approval_id_returns_404() {
        let srv = spawn_server().await;
        let (code, v) = post(
            srv.port,
            "/api/approvals/apv_ghost",
            r#"{"action":"approve"}"#,
        );
        assert_eq!(code, 404);
        assert_eq!(v["success"], false);
    }

    // TC-HT-22  交互：授权模式与 /api/message 的联动（对齐 macOS「直接发」语义：
    //           无会话不再拒绝，批准后自动物化对话执行，全程不得 panic）
    // NOTE: 必须使用多线程运行时 —— 测试体使用同步 TcpStream 收发，
    // 单线程运行时会被阻塞导致服务端任务无法被调度（表现为读取超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn approval_and_session_interaction() {
        let srv = spawn_server().await;

        // 无会话 + 危险命令：先过门卫（与 macOS 判定点一致），返回 pending
        let (code, v) = post(srv.port, "/api/message", r#"{"text":"rm -rf /"}"#);
        assert_eq!(code, 200);
        assert_eq!(v["status"], "pending_approval");

        // 批准 → 回归属对话（缺省回落 active；无 active 则自动新建）执行，
        // 200 且给出 commandId（旧契约的 4xx 已随「无会话自动建对话」移除）
        let id = v["approval"]["id"].as_str().unwrap().to_string();
        let (code, v) = post(
            srv.port,
            &format!("/api/approvals/{id}"),
            r#"{"action":"approve"}"#,
        );
        assert_eq!(code, 200, "批准后自动建对话执行，实际 {code}");
        assert!(v["commandId"].is_string(), "批准后应立即执行: {v}");

        // 后续普通消息落进刚才自动物化的 active 对话 → 200
        let (code, v) = post(srv.port, "/api/message", r#"{"text":"hello"}"#);
        assert_eq!(code, 200);
        assert_eq!(v["status"], "queued", "普通消息应直接进入执行队列");
    }

    // TC-HT-23  模型列表：响应结构与 iOS `ModelsResponse` 逐字段对齐
    // NOTE: 必须使用多线程运行时（理由同上）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn agent_models_response_matches_ios_contract() {
        let srv = spawn_server().await;
        let (code, v) = get(srv.port, "/api/agents/opencode/models");
        assert_eq!(code, 200);
        assert_eq!(v["agentId"], "opencode");
        assert!(v["providers"].is_array(), "providers 必须是数组");
        // 两个可空字段必须存在（可为 null），否则 iOS 解不出 preferredModelId
        assert!(v.get("activeModelId").is_some(), "缺少 activeModelId");
        assert!(v.get("preferredModelId").is_some(), "缺少 preferredModelId");
    }

    // TC-HT-24  目录外的 agent id：404 且带 error（不能返回空列表冒充"没有模型"）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unknown_agent_models_returns_404() {
        let srv = spawn_server().await;
        let (code, v) = get(srv.port, "/api/agents/no-such-agent/models");
        assert_eq!(code, 404);
        assert_eq!(v["success"], false);
        assert!(v["error"].is_string());
    }

    // TC-HT-25  切换默认模型：POST 后 GET 必须回读得到 preferredModelId（与设备无关，稳定可验）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn set_default_model_is_persisted_and_read_back() {
        let srv = spawn_server().await;
        let (code, v) = post(
            srv.port,
            "/api/agents/models/default",
            r#"{"agentId":"opencode","modelId":"glm-5.2"}"#,
        );
        assert_eq!(code, 200);
        assert_eq!(v["success"], true);
        assert_eq!(v["modelId"], "glm-5.2");

        let (code, v) = get(srv.port, "/api/agents/opencode/models");
        assert_eq!(code, 200);
        assert_eq!(v["preferredModelId"], "glm-5.2", "偏好必须能被回读");

        // 其它 Agent 不受影响
        let (_, other) = get(srv.port, "/api/agents/codex/models");
        assert!(other["preferredModelId"].is_null(), "不应串到别的 Agent");
    }

    // TC-HT-26  未知路由必须返回 JSON 而不是空 body。
    // 这是"iPhone 提示无法加载模型列表：格式不正确"的直接病根 ——
    // 空 body 让客户端的 JSON 解析失败，把"没有这个接口"报成了"数据格式错误"。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn unknown_route_returns_json_not_empty_body() {
        let srv = spawn_server().await;
        let (code, raw) = request_anonymous(srv.port, "GET", "/api/definitely-not-here", None);
        assert_eq!(code, 404);
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).expect("404 响应体必须是可解析的 JSON");
        assert_eq!(parsed["success"], false);
        assert!(parsed["error"].is_string());
    }

    // TC-HT-27  模型接口同样受鉴权保护（未配对时 401，而不是泄露本机配置）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn agent_models_requires_auth() {
        let srv = spawn_server().await;
        let (code, _) = request_anonymous(srv.port, "GET", "/api/agents/opencode/models", None);
        assert_eq!(code, 401);
    }

    // ─── 「获取文件夹」HTTP 契约（方案 §10.1，TC-HT-28..39） ─────────────────

    // TC-HT-28 + TC-HT-29  roots 契约 + platform 取值锁定为 "windows"
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn folder_roots_contract() {
        let srv = spawn_server().await;
        let (code, v) = get(srv.port, "/api/folders/roots");
        assert_eq!(code, 200);
        if cfg!(windows) {
            assert_eq!(
                v["platform"], "windows",
                "platform 必须是 windows（不是 win32）"
            );
            assert_eq!(v["pathSeparator"], "\\");
            assert!(v["drives"].as_array().unwrap().len() >= 1, "至少应有 C:");
        } else {
            assert_eq!(
                v["platform"], "macos",
                "platform 必须是 macos（iOS 据此选文案）"
            );
            assert_eq!(v["pathSeparator"], "/");
            let drives = v["drives"].as_array().expect("drives 必须是数组");
            assert!(drives.iter().any(|d| d == "/"), "macOS 必须提供 / 作根");
        }
        assert!(v["homeDir"].is_string() && !v["homeDir"].as_str().unwrap().is_empty());
    }

    // TC-HT-30  /api/folders 缺省回退 home
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn browse_defaults_to_home() {
        let srv = spawn_server().await;
        let (code, v) = get(srv.port, "/api/folders");
        assert_eq!(code, 200);
        let roots = get(srv.port, "/api/folders/roots").1;
        assert_eq!(
            v["path"].as_str().unwrap().to_ascii_lowercase(),
            roots["homeDir"].as_str().unwrap().to_ascii_lowercase(),
            "缺省应浏览 home"
        );
        assert!(v["entries"].is_array());
        assert_eq!(v["truncated"], false);
    }

    // TC-HT-31  非法 limit / hidden 必须降级为缺省值，不得返回 400 纯文本（护住 TC-HT-26）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn browse_tolerates_garbage_query() {
        let srv = spawn_server().await;
        let (code, raw) = request(srv.port, "GET", "/api/folders?limit=abc&hidden=yes", None);
        assert_eq!(code, 200);
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).expect("非法 query 仍必须是可解析 JSON，不能是 400 纯文本");
        assert_eq!(parsed["truncated"], false);
    }

    // TC-HT-32  UNC 路径拒绝（在 realpath 之前，绝不触发 SMB 流量）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn browse_rejects_unc() {
        let srv = spawn_server().await;
        let (code, raw) = request(
            srv.port,
            "GET",
            "/api/folders?path=%5C%5Cserver%5Cshare",
            None,
        );
        assert_eq!(code, 400);
        let v = json(&raw);
        // Windows 报更精确的 unc-not-allowed；macOS 与 Swift FolderBrowser 一致报 path-invalid
        let expected = if cfg!(windows) {
            "unc-not-allowed"
        } else {
            "path-invalid"
        };
        assert_eq!(v["error"], expected);
    }

    // TC-HT-35  opencode 明确拒绝 workdir（stub 不 spawn，设了也不生效，不能沉默接受）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn workdir_rejects_opencode() {
        let srv = spawn_server().await;
        let dir = std::env::temp_dir().to_string_lossy().replace('\\', "\\\\");
        let (code, v) = post(
            srv.port,
            "/api/agents/workdir",
            &format!(r#"{{"agentId":"opencode","path":"{dir}"}}"#),
        );
        assert_eq!(code, 400);
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .contains("does not support workdir"),
            "错误信息必须明确说明不支持，实际: {}",
            v["error"]
        );
    }

    // TC-HT-34 + TC-HT-36  未知 agent → 404 JSON；合法 agent 设置成功且可回读
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn workdir_set_and_roundtrip() {
        let srv = spawn_server().await;

        let (code, v) = post(
            srv.port,
            "/api/agents/workdir",
            r#"{"agentId":"no-such-agent","path":"C:\\"}"#,
        );
        assert_eq!(code, 404);
        assert_eq!(v["success"], false);
        assert!(v["error"].is_string(), "未知 agent 必须返回 JSON 错误");

        let dir = std::env::temp_dir();
        let dir_json = dir.to_string_lossy().replace('\\', "\\\\");
        let (code, v) = post(
            srv.port,
            "/api/agents/workdir",
            &format!(r#"{{"agentId":"claude-code","path":"{dir_json}"}}"#),
        );
        assert_eq!(code, 200);
        assert_eq!(v["success"], true);
        let stored = v["workdir"].as_str().unwrap().to_string();
        assert!(
            !stored.starts_with("\\\\?\\"),
            "存盘路径必须已剥 \\\\?\\ 前缀"
        );

        // 回读：/api/agents 里该 agent 的 workdir 应一致
        let (_, agents) = get(srv.port, "/api/agents");
        let entry = agents["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == "claude-code")
            .expect("claude-code 应在列表中");
        assert_eq!(
            entry["workdir"].as_str().unwrap().to_ascii_lowercase(),
            stored.to_ascii_lowercase(),
            "workdir 必须能从 /api/agents 回读"
        );

        // 清除：path=null → 200 且 workdir 变 null
        let (code, v) = post(
            srv.port,
            "/api/agents/workdir",
            r#"{"agentId":"claude-code","path":null}"#,
        );
        assert_eq!(code, 200);
        assert!(v["workdir"].is_null());

        // 幂等：重复清除也是成功
        let (code, _) = post(
            srv.port,
            "/api/agents/workdir",
            r#"{"agentId":"claude-code","path":null}"#,
        );
        assert_eq!(code, 200);
    }

    // TC-HT-37  新端点受鉴权保护
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn folder_endpoints_require_auth() {
        let srv = spawn_server().await;
        for (method, path) in [("GET", "/api/folders/roots"), ("GET", "/api/folders")] {
            let (code, raw) = request_anonymous(srv.port, method, path, None);
            assert_eq!(code, 401, "{} {} 匿名必须 401", method, path);
            let parsed: serde_json::Value =
                serde_json::from_str(&raw).expect("401 响应体必须是 JSON");
            assert_eq!(parsed["success"], false);
        }
        let (code, raw) = request_anonymous(
            srv.port,
            "POST",
            "/api/agents/workdir",
            Some(r#"{"agentId":"claude-code","path":"C:\\"}"#),
        );
        assert_eq!(code, 401);
        let _: serde_json::Value = serde_json::from_str(&raw).expect("401 响应体必须是 JSON");
    }

    // TC-HT-39  目录浏览不泄露文件内容：entries 只有目录项，没有 content / size 之类字段
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn browse_does_not_leak_file_content() {
        let srv = spawn_server().await;
        let root =
            std::env::temp_dir().join(format!("brewping-ht39-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(root.join("subdir")).unwrap();
        std::fs::write(root.join("secret.txt"), b"TOP SECRET CONTENT").unwrap();

        let (code, raw) = request(
            srv.port,
            "GET",
            &format!("/api/folders?path={}", urlencode(root.to_str().unwrap())),
            None,
        );
        assert_eq!(code, 200);
        assert!(!raw.contains("TOP SECRET"), "绝不能返回文件正文");
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let names: Vec<&str> = v["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"subdir"), "目录应列出");
        assert!(!names.contains(&"secret.txt"), "文件必须被过滤");
        let _ = std::fs::remove_dir_all(root);
    }

    /// 把 Windows 路径编码成 query 值（测试辅助：反斜杠、冒号都要转义）。
    fn urlencode(path: &str) -> String {
        let mut out = String::new();
        for b in path.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char)
                }
                _ => out.push_str(&format!("%{:02X}", b)),
            }
        }
        out
    }

    // ─── cwd 注入（方案 §10.2） ──────────────────────────────────────────────

    // TC-WD-02  机制层：Command::current_dir 在 Windows 上确实切目录
    #[test]
    fn current_dir_switches_subprocess_cwd() {
        let dir = std::env::temp_dir().join(format!("brewping-cwd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let mut cmd;
        #[cfg(windows)]
        {
            cmd = std::process::Command::new("cmd");
            cmd.args(["/c", "cd"]);
        }
        // macOS：`pwd` 直接打印子进程 cwd（与 `cmd /c cd` 同义）
        #[cfg(not(windows))]
        {
            cmd = std::process::Command::new("/bin/pwd");
        }
        cmd.current_dir(&dir);
        crate::services::proc::hide_console(&mut cmd);
        let out = cmd.output().expect("cd/pwd 应能启动");

        let stdout = String::from_utf8_lossy(&out.stdout);
        // macOS：`/var` 是指向 `/private/var` 的符号链接，`pwd` 报物理路径而
        // `temp_dir()` 报逻辑路径 —— 两侧都 realpath 之后再比（与 Windows 上
        // 8.3 短名 / 长名同一类问题）。
        let normalize = |p: &str| -> String {
            std::fs::canonicalize(p)
                .map(|c| c.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_else(|_| p.trim().to_ascii_lowercase())
        };
        assert_eq!(
            normalize(stdout.trim()),
            normalize(&dir.to_string_lossy()),
            "子进程 cwd 未切到指定目录"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // TC-WD-04  接线层：workdir 指向已删除的目录 → failureReason == "invalid_workdir"
    //           （不是 process_exited）。同时证明偏好被读到、预检生效、错误分类正确。
    //           注意 workdir 白名单包含 temp 盘符（固定盘在 allowlist 内）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn message_with_missing_workdir_fails_as_invalid_workdir() {
        let srv = spawn_server().await;
        // 让 claude-code 可用并指向 cmd，便于走真实 spawn 路径
        srv.state.agents.write().await[1] = crate::services::agent_discovery::AgentEntry {
            id: "claude-code".to_string(),
            name: "Claude Code".to_string(),
            installed: true,
            active: true,
            executable: Some("cmd".to_string()),
            version: Some("1.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        };

        // 设一个"当前存在"的 workdir，然后删掉它
        let dir = std::env::temp_dir().join(format!("brewping-wd-gone-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_str = dir.to_string_lossy().to_string();
        srv.state.workdir_prefs.set(
            "claude-code",
            Some(
                crate::services::folder_browser::validate_workdir(&dir_str)
                    .unwrap()
                    .as_str(),
            ),
        );
        std::fs::remove_dir_all(&dir).unwrap();

        // 切默认 agent 并开会话（POST /api/agents/default 会停掉已有会话）
        post(
            srv.port,
            "/api/agents/default",
            r#"{"agent":"claude-code"}"#,
        );
        let (code, _) = post(srv.port, "/api/session/start", "{}");
        assert_eq!(code, 200);

        let (code, v) = post(srv.port, "/api/message", r#"{"text":"hello"}"#);
        assert_eq!(code, 200);
        let cmd_id = v["commandId"].as_str().expect("应有 commandId").to_string();

        // 轮询直到终态
        let mut status = String::new();
        let mut failure_reason: Option<String> = None;
        for _ in 0..50 {
            let (_, v) = get(srv.port, &format!("/api/message/{}", cmd_id));
            status = v["status"].as_str().unwrap_or("").to_string();
            if status == "completed" || status == "failed" {
                failure_reason = v["failureReason"].as_str().map(|s| s.to_string());
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert_eq!(status, "failed");
        assert_eq!(
            failure_reason.as_deref(),
            Some("invalid_workdir"),
            "目录没了必须报 invalid_workdir，实际 {:?}",
            failure_reason
        );
    }

    // TC-WD-02b  接线层（正向）：workdir 存在时，子进程 cwd 真的切过去了。
    //            用一个 `@echo %CD%` 批处理文件作可执行文件，stdout 即为子进程 cwd。
    //            （不直接用 `cmd /c cd`：text 是单个 arg，会被 Rust 引号成 "/c cd"，
    //             cmd.exe 对这种引号的解析规则不可靠。Rust std 对 .cmd 会经 cmd.exe 启动。）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn message_with_valid_workdir_runs_in_it() {
        let srv = spawn_server().await;

        let dir = std::env::temp_dir().join(format!("brewping-wd-here-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // `pwd` / `%CD%` 都输出子进程的当前目录（cwd 是否真的切过去）
        let bat = write_stub("wd-printcwd", "pwd\n", "@echo %CD%\r\n");

        srv.state.agents.write().await[1] = crate::services::agent_discovery::AgentEntry {
            id: "claude-code".to_string(),
            name: "Claude Code".to_string(),
            installed: true,
            active: true,
            executable: Some(bat.to_string_lossy().to_string()),
            version: Some("1.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        };
        // submit_command 的回显与 response 拼接都发生在 terminal entry 存在时
        // （`map.get_mut(&aid)`），不 init 的话 response 会是空串。
        srv.state
            .terminal
            .init_from_agents(&srv.state.agents.read().await.clone())
            .await;
        let dir_str = dir.to_string_lossy().to_string();
        srv.state.workdir_prefs.set(
            "claude-code",
            Some(
                crate::services::folder_browser::validate_workdir(&dir_str)
                    .unwrap()
                    .as_str(),
            ),
        );

        post(
            srv.port,
            "/api/agents/default",
            r#"{"agent":"claude-code"}"#,
        );
        post(srv.port, "/api/session/start", "{}");

        let (code, v) = post(srv.port, "/api/message", r#"{"text":"ignored"}"#);
        assert_eq!(code, 200);
        let cmd_id = v["commandId"].as_str().expect("应有 commandId").to_string();

        let mut response: Option<String> = None;
        for _ in 0..50 {
            let (_, v) = get(srv.port, &format!("/api/message/{}", cmd_id));
            if v["status"] == "completed" {
                response = v["response"].as_str().map(|s| s.to_string());
                break;
            }
            assert_ne!(v["status"], "failed", "不应失败: {}", v["error"]);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let response = response.expect("命令应在超时前完成");
        // 🚨 不能直接拿原始字符串对撞：Windows 上同一个目录可以有多种合法字面形式。
        // GitHub runner 的 %TEMP% 报的是 8.3 短名（C:\Users\RUNNER~1\AppData\Local\Temp），
        // 而 cmd 的 %CD% 报长名（C:\Users\runneradmin\...）—— 指向同一目录却字面不等，
        // 于是本用例只在 runner 上失败（run #16 实测 left=runneradmin / right=RUNNER~1）。
        // 用 App 自己的规范化函数（realpath + 剥 \\?\ 前缀）把两侧统一后再比，
        // 断言强度不变（仍是「完整路径必须一致」），只是不再受字面形式干扰。
        let actual = crate::services::folder_browser::validate_workdir(response.trim())
            .expect("响应应是可解析的目录路径");
        let expected = crate::services::folder_browser::validate_workdir(&dir_str)
            .expect("设定的 workdir 应可解析");
        assert_eq!(
            actual.to_ascii_lowercase(),
            expected.to_ascii_lowercase(),
            "子进程应跑在设定的 workdir 里（实际响应 = {:?}）",
            response
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_file(&bat);
    }

    // ─── 多对话 HTTP 契约（方案 §10，TC-CA-01..08 / TC-CL-01） ──────────────

    /// 把 opencode 指向回声桩（真实 spawn 路径测试的公共辅助）。
    async fn install_echo_opencode(srv: &TestServer) -> std::path::PathBuf {
        let bat = write_stub(
            "echo",
            "echo ECHOED-RESPONSE\n",
            "@echo ECHOED-RESPONSE\r\n",
        );
        srv.state.agents.write().await[0] = crate::services::agent_discovery::AgentEntry {
            id: "opencode".to_string(),
            name: "OpenCode".to_string(),
            installed: true,
            active: true,
            executable: Some(bat.to_string_lossy().to_string()),
            version: Some("1.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        };
        bat
    }

    // TC-CA-01  旧客户端（无新字段）POST /api/message → 落入 active 对话
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn legacy_message_falls_into_active_conversation() {
        let srv = spawn_server().await;
        let bat = install_echo_opencode(&srv).await;
        post(srv.port, "/api/session/start", "");

        let (code, v) = post(srv.port, "/api/message", r#"{"text":"hello"}"#);
        assert_eq!(code, 200);
        let conv_id = v["sessionId"].as_str().unwrap().to_string();
        assert!(conv_id.starts_with("conv_"));

        // active 对话里应有 user 条目（标题自动生成）
        let conv = srv.state.conversations.get(&conv_id).unwrap();
        assert_eq!(conv.messages.last().unwrap().role, "user");
        assert_eq!(conv.messages.last().unwrap().text, "hello");
        assert_eq!(conv.title_source.as_deref(), Some("auto"));
        let _ = std::fs::remove_file(&bat);
    }

    // TC-CA-02  POST /api/message 带 conversationId → 落入指定对话（即使非 active）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn message_with_conversation_id_routes_explicitly() {
        let srv = spawn_server().await;
        let bat = install_echo_opencode(&srv).await;
        // 用两次 start 的直接返回值拿 id，不要依赖 list(true)[1] 的排序：
        // CI 上列表顺序变化会把 first 指到 active 对话，导致偶发失败。
        let (_, first_resp) = post(srv.port, "/api/session/start", "");
        let first = first_resp["sessionId"].as_str().unwrap().to_string();
        let (_, v) = post(srv.port, "/api/session/start", "");
        let other = v["sessionId"].as_str().unwrap().to_string(); // 新 active
        assert_ne!(first, other, "两次 start 必须产生不同对话");

        let (code, v) = post(
            srv.port,
            "/api/message",
            &format!(r#"{{"text":"定向","conversationId":"{first}"}}"#),
        );
        assert_eq!(code, 200);
        assert_eq!(v["sessionId"].as_str().unwrap(), first.as_str());

        // 消息进了指定对话，而不是 active 对话
        let conv = srv.state.conversations.get(&first).unwrap();
        assert!(conv.messages.iter().any(|m| m.text == "定向"));
        let active_conv = srv.state.conversations.get(&other).unwrap();
        assert!(!active_conv.messages.iter().any(|m| m.text == "定向"));
        let _ = std::fs::remove_file(&bat);
    }

    // TC-CA-06  未知 conversationId → 404 JSON；归档对话 → 409
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn message_to_unknown_or_archived_conversation_rejected() {
        let srv = spawn_server().await;

        let (code, v) = post(
            srv.port,
            "/api/message",
            r#"{"text":"hi","conversationId":"conv_ghost"}"#,
        );
        assert_eq!(code, 404);
        assert_eq!(v["success"], false);

        // 归档对话拒收
        post(srv.port, "/api/session/start", "");
        let (_, list) = get(srv.port, "/api/conversations");
        let conv_id = list["conversations"][0]["id"].as_str().unwrap().to_string();
        let (code, _) = request(
            srv.port,
            "PATCH",
            &format!("/api/conversations/{conv_id}"),
            Some(r#"{"archived":true}"#),
        );
        assert_eq!(code, 200);
        let (code, v) = post(
            srv.port,
            "/api/message",
            &format!(r#"{{"text":"hi","conversationId":"{conv_id}"}}"#),
        );
        assert_eq!(code, 409);
        assert!(v["error"].as_str().unwrap().contains("archived"));
    }

    // TC-CA-08  两段式删除：未归档 DELETE → 409；归档后 DELETE → 200
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn delete_requires_archived_state() {
        let srv = spawn_server().await;
        post(srv.port, "/api/session/start", "");
        let (_, list) = get(srv.port, "/api/conversations");
        let conv_id = list["conversations"][0]["id"].as_str().unwrap().to_string();

        // 删 active 对话前先归档 → 归档同时清除 active（不自动跳转）
        let (code, _) = request(
            srv.port,
            "PATCH",
            &format!("/api/conversations/{conv_id}"),
            Some(r#"{"archived":true}"#),
        );
        assert_eq!(code, 200);
        let (_, status) = get(srv.port, "/api/status");
        assert!(
            status["session"].is_null(),
            "归档 active 对话后 active 应为空"
        );

        // 未归档删除已被上面覆盖；归档态删除成功
        let (code, raw) = request(
            srv.port,
            "DELETE",
            &format!("/api/conversations/{conv_id}"),
            Some(""),
        );
        assert_eq!(code, 200);
        let v = json(&raw);
        assert_eq!(v["success"], true);
        // 删除后列表（含归档）不再有该对话
        let (_, list) = get(srv.port, "/api/conversations?includeArchived=true");
        let ids: Vec<&str> = list["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert!(!ids.contains(&conv_id.as_str()));
    }

    // TC-CL-01  GET /api/conversations 排序：置顶优先 + 最新活动降序
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn conversation_list_pinned_first_sorting() {
        let srv = spawn_server().await;
        let (_, a) = post(srv.port, "/api/session/start", "");
        let (_, b) = post(srv.port, "/api/session/start", "");
        let a_id = a["sessionId"].as_str().unwrap().to_string();
        let b_id = b["sessionId"].as_str().unwrap().to_string();

        // 置顶较早创建的 a（updated_at 较小）
        let (code, _) = request(
            srv.port,
            "PATCH",
            &format!("/api/conversations/{a_id}"),
            Some(r#"{"pinned":true}"#),
        );
        assert_eq!(code, 200);

        let (_, list) = get(srv.port, "/api/conversations");
        let ids: Vec<String> = list["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids.first(), Some(&a_id), "置顶必须排最前");
        assert!(ids.contains(&b_id));
        // 摘要里不应有 messages 字段（元数据层/转录层分离）
        for c in list["conversations"].as_array().unwrap() {
            assert!(c.get("messages").is_none(), "列表不得携带转录");
            assert!(c.get("messageCount").is_some(), "列表必须带 messageCount");
        }
        let _ = b_id;
    }

    // ─── 流式增量（回归：回复必须"边接收边推"，而不是进程结束才整段出现）────

    /// 广播事件录制器（替代 tauri 的 emit，测试里直接收集事件）。
    type EventLog = Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>;

    async fn spawn_server_with_events(log: EventLog) -> TestServer {
        let mut state = test_state();
        let sink = log.clone();
        state.app_events = Some(Arc::new(move |event, payload| {
            sink.lock()
                .expect("event log poisoned")
                .push((event.to_string(), payload));
        }));
        let (port, handle) = start_server(state.clone(), next_port(), None)
            .await
            .expect("HTTP 服务应能成功绑定端口");
        TestServer {
            port,
            state,
            _handle: handle,
        }
    }

    /// 分三批、每批间隔约 1s 输出的回声脚本（模拟 CLI 慢慢吐字）。
    async fn install_slow_echo_opencode(srv: &TestServer) -> std::path::PathBuf {
        let bat = write_stub(
            "slow",
            "echo PART-ONE\nsleep 1\necho PART-TWO\nsleep 1\necho PART-THREE\n",
            "@echo off\r\necho PART-ONE\r\nping -n 2 127.0.0.1 >nul\r\necho PART-TWO\r\nping -n 2 127.0.0.1 >nul\r\necho PART-THREE\r\n",
        );
        srv.state.agents.write().await[0] = AgentEntry {
            id: "opencode".to_string(),
            name: "OpenCode".to_string(),
            installed: true,
            active: true,
            executable: Some(bat.to_string_lossy().to_string()),
            version: Some("1.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        };
        bat
    }

    /// 等命令落终态（assistant 或 error 条目出现），返回最新快照。
    ///
    /// 必须等到 `latest_command_id` 被清空才算收尾完成：错误条目入库与
    /// 指针清理之间隔着一个 await（command_runner 三条收尾路径同构），
    /// 高负载下轮询可能恰好撞进这个间隙（TC-CR-02 偶发假阳性的根因）。
    /// 指针若永远不清，循环超时后 panic —— 不变量仍然被强制。
    async fn wait_for_reply(
        srv: &TestServer,
        conv_id: &str,
    ) -> crate::services::conversation_store::Conversation {
        for _ in 0..200 {
            if let Some(c) = srv.state.conversations.get(conv_id) {
                let has_reply = c
                    .messages
                    .iter()
                    .any(|m| m.role == "assistant" || m.role == "error");
                if has_reply && c.latest_command_id.is_none() {
                    return c;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("命令结束后应落一条 assistant / error 转录，且调度指针被清空");
    }

    // TC-CR-01  执行期间必须持续推送 conversation-delta，且文本单调增长
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn stdout_is_streamed_as_deltas_before_completion() {
        let log: EventLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let srv = spawn_server_with_events(log.clone()).await;
        let bat = install_slow_echo_opencode(&srv).await;
        post(srv.port, "/api/session/start", "");

        let (code, v) = post(srv.port, "/api/message", r#"{"text":"stream me"}"#);
        assert_eq!(code, 200);
        let conv_id = v["sessionId"].as_str().unwrap().to_string();
        let cmd_id = v["commandId"].as_str().unwrap().to_string();
        let conv = wait_for_reply(&srv, &conv_id).await;

        let events = log.lock().unwrap().clone();
        let deltas: Vec<(String, String, bool)> = events
            .iter()
            .filter(|(name, _)| name == "conversation-delta")
            .map(|(_, p)| {
                (
                    p["text"].as_str().unwrap_or_default().to_string(),
                    p["conversationId"].as_str().unwrap_or_default().to_string(),
                    p["done"].as_bool().unwrap_or(false),
                )
            })
            .collect();

        // 1) 增量必须写进"当前会话"，不能串台
        assert!(
            deltas.iter().all(|(_, cid, _)| cid == &conv_id),
            "增量的 conversationId 必须都是当前对话: {deltas:?}"
        );
        assert!(
            events
                .iter()
                .filter(|(n, _)| n == "conversation-delta")
                .all(|(_, p)| p["commandId"].as_str() == Some(cmd_id.as_str())),
            "增量必须绑定到本次命令"
        );

        // 2) 必须在进程退出前就推过多次（流式，而非一次性整段）
        assert!(
            deltas.len() >= 2,
            "慢速回声脚本应产生多个增量分片，实际 {deltas:?}"
        );
        assert!(
            deltas.first().unwrap().0.contains("PART-ONE"),
            "第一帧就该带上已收到的内容: {deltas:?}"
        );
        assert!(
            deltas.last().unwrap().0.contains("PART-THREE"),
            "末帧必须包含最后一批输出: {deltas:?}"
        );
        // 3) text 是累积全文 → 单调增长（丢帧也能自愈）
        for w in deltas.windows(2) {
            assert!(
                w[1].0.starts_with(&w[0].0) || w[1].0.len() >= w[0].0.len(),
                "增量文本必须单调增长: {:?} -> {:?}",
                w[0].0,
                w[1].0
            );
        }
        // 4) 末帧带 done，且之后还要补一次 conversations-changed（解除 busy）
        assert!(deltas.last().unwrap().2, "最后一个增量必须标记 done");
        let last_delta_idx = events
            .iter()
            .rposition(|(n, _)| n == "conversation-delta")
            .unwrap();
        assert!(
            events
                .iter()
                .skip(last_delta_idx + 1)
                .any(|(n, _)| n == "conversations-changed"),
            "done 之后必须补一次 conversations-changed，否则前端会卡在 busy"
        );
        // 5) 增量不落盘：转录里仍然只有一条 assistant 条目
        assert_eq!(
            conv.messages
                .iter()
                .filter(|m| m.role == "assistant")
                .count(),
            1,
            "流式增量不得污染转录"
        );
        assert!(conv
            .messages
            .iter()
            .any(|m| m.role == "assistant" && m.text.contains("PART-THREE")));
        let _ = std::fs::remove_file(&bat);
    }

    // TC-CR-02  非零退出：stderr 走 error 条目，且收尾必须清掉调度指针
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn failing_command_streams_and_settles() {
        let log: EventLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let srv = spawn_server_with_events(log.clone()).await;
        let bat = write_stub(
            "fail",
            "echo boom 1>&2\nexit 3\n",
            "@echo off\r\necho boom 1>&2\r\nexit /b 3\r\n",
        );
        srv.state.agents.write().await[0] = AgentEntry {
            id: "opencode".to_string(),
            name: "OpenCode".to_string(),
            installed: true,
            active: true,
            executable: Some(bat.to_string_lossy().to_string()),
            version: Some("1.0.0".into()),
            runtime_available: None,
            diagnostic: None,
        };
        post(srv.port, "/api/session/start", "");
        let (code, v) = post(srv.port, "/api/message", r#"{"text":"will fail"}"#);
        assert_eq!(code, 200);
        let conv_id = v["sessionId"].as_str().unwrap().to_string();
        let conv = wait_for_reply(&srv, &conv_id).await;

        assert!(conv
            .messages
            .iter()
            .any(|m| m.role == "error" && m.text.contains("boom")));
        assert_eq!(
            conv.latest_command_id, None,
            "收尾必须清掉调度指针，否则前端一直 busy"
        );
        let _ = std::fs::remove_file(&bat);
    }

    // TC-CA-05  新端点鉴权：GET 免 nonce、写操作需 nonce（与鉴权矩阵一致）
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn conversation_endpoints_require_auth() {
        let srv = spawn_server().await;
        let (code, raw) = request_anonymous(srv.port, "GET", "/api/conversations", None);
        assert_eq!(code, 401);
        let _: serde_json::Value = serde_json::from_str(&raw).expect("401 必须是 JSON");
        let (code, _) = request_anonymous(
            srv.port,
            "POST",
            "/api/conversations",
            Some(r#"{"agentId":"opencode"}"#),
        );
        assert_eq!(code, 401);
    }
}
