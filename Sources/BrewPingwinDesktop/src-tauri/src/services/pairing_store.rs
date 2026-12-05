//! 配对与请求鉴权。
//!
//! 背景：命令通道原来是**完全无鉴权**的明文 HTTP ——
//! 同一 Wi-Fi 下任何设备都能 POST `/api/message` 在用户电脑上执行命令。
//! 这既是真实安全漏洞，也容易被审核侧读成"可被滥用的远程控制工具"。
//!
//! 与 macOS `Sources/App/PairingStore.swift` 行为一致：
//!  1. **配对**：桌面端生成 6 位配对码（10 分钟有效、一次性），
//!     iPhone 输入后由 `POST /api/pair` 换取长期 token；
//!  2. **鉴权**：除 `/api/pair` 与 `/api/status`（只读健康检查）外，
//!     所有接口都要求 `Authorization: Bearer <token>`；
//!  3. **防重放**：写操作额外要求 `X-BrewPing-Timestamp` + `X-BrewPing-Nonce`，
//!     时间窗 120 秒，nonce 不可重复使用。
//!
//! token 是 32 字节系统随机数（64 位 hex），落在 `~/.brewping/pairing.json`（权限 0600）。
//! 没有引入任何自研加密算法。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 鉴权结论。放在这里而不是抛错，是为了让 HTTP 调用点保持扁平。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthDecision {
    Allowed,
    Denied { status: u16, error: String },
}

impl AuthDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, AuthDecision::Allowed)
    }
}

/// 配对码有效期（秒）。
const CODE_VALIDITY_SECS: i64 = 600;
/// 允许的客户端时钟偏移（同时也就是重放窗口，秒）。
const REPLAY_WINDOW_SECS: i64 = 120;
/// nonce 记忆上限，防止长时间运行后无限增长。
const MAX_NONCES: usize = 2048;

/// 配对尝试限速策略（与 SwiftUI `PairingStore.RateLimitPolicy` **逐项一致**）。
///
/// 数量级校验：6 位码 = 100 万种、有效期 10 分钟。单来源 5 次/5 分钟、全局
/// 30 次/5 分钟，命中概率可以忽略；代价是攻击者能让合法用户在冷却期内
/// 暂时配对不上（见 SECURITY.md 的边界说明）。
///
/// 🚨 迁移时容易漏掉这一层：Swift 版有、Rust 版曾经没有，于是「Tauri 版取代
/// 正式版」会**静默削掉**暴力枚举防护。这里补齐，并有专门测试守住。
#[derive(Debug, Clone, Copy)]
struct RatePolicy {
    /// 失败计数窗口（秒）
    window_secs: i64,
    /// 单来源窗口内允许的失败次数
    max_failures_per_source: usize,
    /// 单来源冷却时长（秒）
    source_cooldown_secs: i64,
    /// 全局窗口内允许的失败次数（所有来源求和）
    max_failures_global: usize,
    /// 全局冷却时长（秒）
    global_cooldown_secs: i64,
    /// 同时在册的来源上限（超出按最久未活动淘汰）
    max_tracked_sources: usize,
}

impl Default for RatePolicy {
    fn default() -> Self {
        Self {
            window_secs: 300,
            max_failures_per_source: 5,
            source_cooldown_secs: 60,
            max_failures_global: 30,
            global_cooldown_secs: 60,
            max_tracked_sources: 256,
        }
    }
}

/// 一次配对兑换的结论。
///
/// 必须把「码错」与「被限速」分开：HTTP 层要分别回 401 / 429
/// （429 只回「稍后再试」，不透露码对不对、也不透露是来源还是全局限速）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExchangeOutcome {
    Token(String),
    InvalidCode,
    RateLimited { retry_after_secs: i64 },
}

/// 单个来源的失败记录。
#[derive(Debug, Clone, Default)]
struct FailureRecord {
    failures: Vec<DateTime<Utc>>,
    blocked_until: Option<DateTime<Utc>>,
    last_seen: Option<DateTime<Utc>>,
}

struct Inner {
    pairing_code: Option<String>,
    pairing_code_issued_at: Option<DateTime<Utc>>,
    seen_nonces: HashMap<String, DateTime<Utc>>,
    failures_by_source: HashMap<String, FailureRecord>,
    global_failures: Vec<DateTime<Utc>>,
    global_blocked_until: Option<DateTime<Utc>>,
}

/// 配对与鉴权状态。进程内单例（`Arc<PairingStore>`）。
pub struct PairingStore {
    token: String,
    inner: Mutex<Inner>,
}

impl PairingStore {
    /// 使用默认路径 `~/.brewping/pairing.json` 构造（token 不存在时生成并落盘）。
    pub fn new() -> Self {
        Self::with_path(default_path())
    }

    /// 指定持久化路径构造。
    pub fn with_path(path: PathBuf) -> Self {
        Self {
            token: load_or_create_token(&path),
            inner: Mutex::new(Inner {
                pairing_code: None,
                pairing_code_issued_at: None,
                seen_nonces: HashMap::new(),
                failures_by_source: HashMap::new(),
                global_failures: Vec::new(),
                global_blocked_until: None,
            }),
        }
    }

    /// 使用调用方给定的 token 构造，**不读写磁盘**。
    ///
    /// 用途：HTTP 层集成测试需要一个可预期的 token，
    /// 而真实路径下 token 是随机生成的，测试无法预先得知。
    pub fn with_fixed_token(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            inner: Mutex::new(Inner {
                pairing_code: None,
                pairing_code_issued_at: None,
                seen_nonces: HashMap::new(),
                failures_by_source: HashMap::new(),
                global_failures: Vec::new(),
                global_blocked_until: None,
            }),
        }
    }

    /// 当前长期 token。
    ///
    /// 配对流程内部使用（`exchange` 返回它），测试也用它拼鉴权头。
    pub fn token(&self) -> &str {
        &self.token
    }

    // ─── Pairing code ────────────────────────────────────────────────────────

    /// 生成（或复用未过期的）配对码，供桌面 UI / 托盘展示。
    pub fn issue_pairing_code(&self) -> String {
        let mut inner = self.inner.lock().expect("pairing store poisoned");
        if let (Some(code), Some(issued)) = (&inner.pairing_code, inner.pairing_code_issued_at) {
            if (Utc::now() - issued).num_seconds() < CODE_VALIDITY_SECS {
                return code.clone();
            }
        }
        let code = random_code();
        inner.pairing_code = Some(code.clone());
        inner.pairing_code_issued_at = Some(Utc::now());
        code
    }

    /// 强制作废当前配对码并立刻生成一个新的。
    ///
    /// 与 `issue_pairing_code()` 的区别：后者会复用未过期的码，前者无脑轮换。
    /// 用于 UI 上的"刷新"按钮 —— 用户想换码（比如怀疑泄露）时一键换。
    /// 已经换过 token 的设备不受影响（token 与码无关）。
    pub fn regenerate_pairing_code(&self) -> String {
        let mut inner = self.inner.lock().expect("pairing store poisoned");
        let code = random_code();
        inner.pairing_code = Some(code.clone());
        inner.pairing_code_issued_at = Some(Utc::now());
        code
    }

    /// 当前仍**有效**的配对码；未生成 / 已过期 / 已被消费时为 `None`。
    ///
    /// 用于界面启动时判断"要不要显示码"——不点开就不该存在，也不该在屏幕上停留。
    pub fn current_code(&self) -> Option<String> {
        let inner = self.inner.lock().expect("pairing store poisoned");
        let code = inner.pairing_code.clone()?;
        let issued = inner.pairing_code_issued_at?;
        if (Utc::now() - issued).num_seconds() < CODE_VALIDITY_SECS {
            Some(code)
        } else {
            None
        }
    }

    /// 当前配对码的过期时刻（序列化为 ISO8601 供前端显示）。
    pub fn pairing_code_expiry(&self) -> Option<DateTime<Utc>> {
        let inner = self.inner.lock().expect("pairing store poisoned");
        inner
            .pairing_code_issued_at
            .map(|issued| issued + Duration::seconds(CODE_VALIDITY_SECS))
    }

    /// 用配对码换 token（无来源信息，所有匿名请求共用一个桶）。
    ///
    /// 保留这个签名是为了测试与内部调用；HTTP 层一律走 [`exchange_from`]，
    /// 带上内核给的来源地址，才能按来源分桶限速。
    pub fn exchange(&self, input: &str) -> Option<String> {
        match self.exchange_from(input, None) {
            ExchangeOutcome::Token(t) => Some(t),
            _ => None,
        }
    }

    /// 用配对码换 token（带来源地址，按来源 + 全局双层限速）。
    ///
    /// 规则与 SwiftUI `PairingStore.exchange(code:source:)` 逐条一致：
    /// 1. **限速判定在比对之前** —— 被冷却的来源连"试"的机会都没有；
    /// 2. 没有可兑换的码（未生成 / 已过期 / 已消费）时直接失败且**不计数**
    ///    （猜一个不存在的目标不可能成功，计次只会帮攻击者锁死合法用户）；
    /// 3. 码错误才计数；命中阈值 → 冷却 60s，并清空窗口（解封即新一轮配额）；
    /// 4. 兑换成功 → 清掉该来源的失败记录（正常用户手滑不该带惩罚）。
    pub fn exchange_from(&self, input: &str, source: Option<&str>) -> ExchangeOutcome {
        let mut inner = self.inner.lock().expect("pairing store poisoned");
        let now = Utc::now();

        if let Some(retry) = cooldown_remaining(&mut inner, source, now) {
            return ExchangeOutcome::RateLimited {
                retry_after_secs: retry,
            };
        }

        let (Some(code), Some(issued)) = (
            inner.pairing_code.clone(),
            inner.pairing_code_issued_at,
        ) else {
            return ExchangeOutcome::InvalidCode;
        };
        if (now - issued).num_seconds() >= CODE_VALIDITY_SECS {
            return ExchangeOutcome::InvalidCode;
        }

        let trimmed = input.trim();
        if !constant_time_equals(trimmed, &code) {
            record_failure(&mut inner, source, now, &RatePolicy::default());
            return ExchangeOutcome::InvalidCode;
        }

        inner.pairing_code = None;
        inner.pairing_code_issued_at = None;
        inner.failures_by_source.remove(&source_key(source));
        ExchangeOutcome::Token(self.token.clone())
    }

    // ─── Authorization ───────────────────────────────────────────────────────

    /// 校验一个请求是否被允许。`method` 为 HTTP 方法，`headers` 为请求头。
    pub fn authorize(&self, method: &str, headers: &HeaderMap) -> AuthDecision {
        let raw_header = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        let lowered = raw_header.to_ascii_lowercase();
        if raw_header.len() <= "Bearer ".len() || !lowered.starts_with("bearer ") {
            return AuthDecision::Denied {
                status: 401,
                error: "missing bearer token".to_string(),
            };
        }
        let presented = raw_header.get("Bearer ".len()..).unwrap_or("").trim();
        if !constant_time_equals(presented, &self.token) {
            return AuthDecision::Denied {
                status: 401,
                error: "invalid token".to_string(),
            };
        }

        // 只读请求不校验时间戳/nonce：GET 不产生副作用，重放无害，
        // 而移动端手表链路会频繁轮询状态，加 nonce 只会徒增开销。
        if method.eq_ignore_ascii_case("GET") {
            return AuthDecision::Allowed;
        }

        let raw_timestamp = headers
            .get("x-brewping-timestamp")
            .and_then(|v| v.to_str().ok());
        let nonce = headers
            .get("x-brewping-nonce")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");

        let Some(raw_timestamp) = raw_timestamp else {
            return AuthDecision::Denied {
                status: 401,
                error: "missing timestamp/nonce".to_string(),
            };
        };
        let Ok(timestamp) = raw_timestamp.parse::<f64>() else {
            return AuthDecision::Denied {
                status: 401,
                error: "missing timestamp/nonce".to_string(),
            };
        };
        if nonce.is_empty() {
            return AuthDecision::Denied {
                status: 401,
                error: "missing timestamp/nonce".to_string(),
            };
        }

        let now = Utc::now().timestamp() as f64;
        if (now - timestamp).abs() > REPLAY_WINDOW_SECS as f64 {
            return AuthDecision::Denied {
                status: 401,
                error: "stale request".to_string(),
            };
        }

        let mut inner = self.inner.lock().expect("pairing store poisoned");
        prune_nonces(&mut inner);
        let replayed = inner.seen_nonces.contains_key(nonce);
        if !replayed {
            inner.seen_nonces.insert(nonce.to_string(), Utc::now());
        }
        drop(inner);

        if replayed {
            AuthDecision::Denied {
                status: 401,
                error: "replayed nonce".to_string(),
            }
        } else {
            AuthDecision::Allowed
        }
    }
}

impl Default for PairingStore {
    fn default() -> Self {
        Self::new()
    }
}

// ─── Internals ───────────────────────────────────────────────────────────────

// ─── Rate limiting ───────────────────────────────────────────────────────────

/// 来源键归一：没有地址的请求（中继隧道 / 测试）共用一个 "unknown" 桶，
/// 避免「没地址就不限速」的缺口。
fn source_key(source: Option<&str>) -> String {
    match source {
        Some(s) if !s.trim().is_empty() => s.to_string(),
        _ => "unknown".to_string(),
    }
}

/// 剩余冷却秒数；无冷却返回 None（顺带清掉已过期的冷却标记）。
fn cooldown_remaining(inner: &mut Inner, source: Option<&str>, now: DateTime<Utc>) -> Option<i64> {
    if let Some(until) = inner.global_blocked_until {
        if until > now {
            return Some((until - now).num_seconds().max(1));
        }
        inner.global_blocked_until = None;
    }
    let key = source_key(source);
    let record = inner.failures_by_source.get_mut(&key)?;
    match record.blocked_until {
        Some(until) if until > now => Some((until - now).num_seconds().max(1)),
        Some(_) => {
            record.blocked_until = None;
            None
        }
        None => None,
    }
}

fn record_failure(
    inner: &mut Inner,
    source: Option<&str>,
    now: DateTime<Utc>,
    policy: &RatePolicy,
) {
    let cutoff = now - Duration::seconds(policy.window_secs);
    let key = source_key(source);

    let record = inner.failures_by_source.entry(key.clone()).or_default();
    record.failures.retain(|t| *t > cutoff);
    record.failures.push(now);
    record.last_seen = Some(now);
    if record.failures.len() >= policy.max_failures_per_source {
        record.blocked_until = Some(now + Duration::seconds(policy.source_cooldown_secs));
        // 触发后清空窗口：冷却结束就是一轮新的配额，不会「一解封立刻再封」
        record.failures.clear();
    }

    inner.global_failures.retain(|t| *t > cutoff);
    inner.global_failures.push(now);
    if inner.global_failures.len() >= policy.max_failures_global {
        inner.global_blocked_until = Some(now + Duration::seconds(policy.global_cooldown_secs));
        inner.global_failures.clear();
    }

    prune_sources(inner, now, policy);
}

/// 限速状态的有界性：清掉「窗口已过且无冷却」的条目，再按上限淘汰最久未活动的。
fn prune_sources(inner: &mut Inner, now: DateTime<Utc>, policy: &RatePolicy) {
    let cutoff = now - Duration::seconds(policy.window_secs);
    inner.failures_by_source.retain(|_, r| {
        let block_expired = r.blocked_until.map(|u| u <= now).unwrap_or(true);
        !(block_expired && r.failures.iter().all(|t| *t <= cutoff))
    });

    if inner.failures_by_source.len() <= policy.max_tracked_sources {
        return;
    }
    let mut ordered: Vec<(String, DateTime<Utc>)> = inner
        .failures_by_source
        .iter()
        .map(|(k, v)| (k.clone(), v.last_seen.unwrap_or(now)))
        .collect();
    ordered.sort_by_key(|(_, seen)| *seen);
    let overflow = inner.failures_by_source.len() - policy.max_tracked_sources;
    for (key, _) in ordered.into_iter().take(overflow) {
        inner.failures_by_source.remove(&key);
    }
}

fn prune_nonces(inner: &mut Inner) {
    // 过期 nonce 直接清掉；若仍超过上限，按时间淘汰最旧的一半。
    let cutoff = Utc::now() - Duration::seconds(REPLAY_WINDOW_SECS);
    inner.seen_nonces.retain(|_, seen| *seen > cutoff);
    if inner.seen_nonces.len() <= MAX_NONCES {
        return;
    }
    let mut ordered: Vec<(String, DateTime<Utc>)> = inner
        .seen_nonces
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    ordered.sort_by_key(|(_, seen)| *seen);
    for (key, _) in ordered.iter().take(ordered.len() / 2) {
        inner.seen_nonces.remove(key);
    }
}

/// 6 位十进制配对码（取自系统 CSPRNG）。
fn random_code() -> String {
    let uuid = Uuid::new_v4();
    let bytes = uuid.as_bytes();
    let value = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    format!("{:06}", value % 1_000_000)
}

/// 32 字节系统随机数（64 位 hex）。
///
/// `Uuid::new_v4()` 的随机位来自操作系统 CSPRNG（getrandom），
/// 两个 UUID 拼起来正好 64 位 hex，与 macOS 端 `UInt8.random` 的强度同量级。
fn random_token() -> String {
    let mut token = String::with_capacity(64);
    while token.len() < 64 {
        token.push_str(&Uuid::new_v4().simple().to_string());
    }
    token.truncate(64);
    token
}

/// 定长比较，避免按字节提前返回泄露 token 前缀。
fn constant_time_equals(lhs: &str, rhs: &str) -> bool {
    let a = lhs.as_bytes();
    let b = rhs.as_bytes();
    if a.is_empty() || a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

// ─── Token persistence ───────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
struct Stored {
    token: String,
    /// ⚠️ 兼容两种历史形态（迁移硬门槛，见 `load_or_create_token`）：
    /// - SwiftUI 正式版写入的是 `Date` 的默认编码 → **数值**（自 2001-01-01 起秒数）；
    /// - Windows Tauri 版迁移前写入的是 RFC3339 **字符串**。
    /// 若这里只收字符串，Swift 版的 `pairing.json` 会解析失败 → 生成新 token
    /// → 所有已配对手机/手表立刻 401。
    #[serde(rename = "createdAt", alias = "created_at", deserialize_with = "de_created_at")]
    created_at: CreatedAt,
}

/// `createdAt` 的两种落盘形态。
#[derive(Debug, Clone)]
enum CreatedAt {
    Text(String),
    /// Swift `Date` 默认编码：自 2001-01-01 起的秒数。
    SwiftEpoch(f64),
}

const SWIFT_REFERENCE_UNIX_SECS: f64 = 978_307_200.0;

impl CreatedAt {
    fn now() -> Self {
        let unix = Utc::now().timestamp() as f64;
        Self::SwiftEpoch(unix - SWIFT_REFERENCE_UNIX_SECS)
    }
}

fn de_created_at<'de, D>(deserializer: D) -> Result<CreatedAt, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{self, Visitor};
    use std::fmt;

    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = CreatedAt;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("时间戳（RFC3339 字符串或 Swift Date 数值）")
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(CreatedAt::Text(v.to_string()))
        }
        fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(CreatedAt::Text(v))
        }
        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Ok(CreatedAt::SwiftEpoch(v))
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(CreatedAt::SwiftEpoch(v as f64))
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(CreatedAt::SwiftEpoch(v as f64))
        }
    }
    deserializer.deserialize_any(V)
}

/// 手写序列化：与 Swift 版保持同一形态（数值 `createdAt`），
/// 这样回退到 SwiftUI 正式版时 token 仍能被读回，不会触发重新生成。
impl Serialize for CreatedAt {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            CreatedAt::Text(t) => serializer.serialize_str(t),
            CreatedAt::SwiftEpoch(secs) => serializer.serialize_f64(*secs),
        }
    }
}

/// 默认落盘位置：`~/.brewping/pairing.json`（与 device.json / approval.json 同目录）。
/// 路径统一由 [`crate::services::paths`] 解析（支持 `BREWPING_HOME` 隔离）。
fn default_path() -> PathBuf {
    super::paths::file("pairing.json")
}

/// 读取既有 token（两种历史格式都认），没有则生成并落盘。
///
/// 🚨 迁移铁律：**已存在且合法的 token 必须原样复用**。重新生成等于吊销
/// 所有已配对设备 —— 用户面前的表现是「手机突然连不上，要求重新扫码」。
fn load_or_create_token(path: &PathBuf) -> String {
    if let Ok(data) = std::fs::read_to_string(path) {
        if let Ok(stored) = serde_json::from_str::<Stored>(&data) {
            if stored.token.len() >= 32 {
                return stored.token;
            }
        }
    }
    let token = random_token();
    let stored = Stored {
        token: token.clone(),
        created_at: CreatedAt::now(),
    };
    if let Ok(data) = serde_json::to_string_pretty(&stored) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // 原子写：先写临时文件再 rename。半截写入会让下次启动判为损坏 → 换 token。
        let tmp = path.with_extension(format!("tmp-{}", Uuid::new_v4().simple()));
        if std::fs::write(&tmp, data).is_ok() {
            if std::fs::rename(&tmp, path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            } else {
                restrict_permissions(path);
            }
        }
    }
    token
}

/// 只有当前用户可读：token 等价于这台电脑的命令执行权限。
#[cfg(unix)]
fn restrict_permissions(path: &PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

/// Windows 上没有 POSIX 权限位，文件默认落在用户 profile 下（仅当前用户可访问）。
#[cfg(not(unix))]
fn restrict_permissions(_path: &PathBuf) {}

/// 为查询串做百分号编码（配对 URL 里的设备名可能含空格 / 中文）。
pub fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char)
            }
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn temp_path(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!("brewping-pairing-test-{}-{}.json", tag, Uuid::new_v4().simple()));
        path
    }

    fn headers(token: &str, method: &str) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert("authorization", HeaderValue::from_str(&format!("Bearer {token}")).unwrap());
        if method != "GET" {
            map.insert(
                "x-brewping-timestamp",
                HeaderValue::from_str(&Utc::now().timestamp().to_string()).unwrap(),
            );
            map.insert(
                "x-brewping-nonce",
                HeaderValue::from_str(&Uuid::new_v4().to_string()).unwrap(),
            );
        }
        map
    }

    // TC-PS-01  token 生成：64 位小写 hex，且落盘后可复用
    #[test]
    fn token_is_persisted_and_stable() {
        let path = temp_path("token");
        let store = PairingStore::with_path(path.clone());
        let token = store.token().to_string();
        assert_eq!(token.len(), 64, "token 必须是 64 位 hex");
        assert!(token.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

        let again = PairingStore::with_path(path.clone());
        assert_eq!(again.token(), token, "重复加载必须复用同一个 token");
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-02  配对码格式：6 位十进制
    #[test]
    fn pairing_code_is_six_digits() {
        let path = temp_path("code");
        let store = PairingStore::with_path(path.clone());
        let code = store.issue_pairing_code();
        assert_eq!(code.len(), 6);
        assert!(code.chars().all(|c| c.is_ascii_digit()), "配对码必须是数字: {code}");
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-03  issue 复用未过期码；regenerate 强制轮换
    #[test]
    fn issue_reuses_regenerate_rotates() {
        let path = temp_path("rotate");
        let store = PairingStore::with_path(path.clone());
        let first = store.issue_pairing_code();
        assert_eq!(store.issue_pairing_code(), first, "未过期时应复用");

        let rotated = store.regenerate_pairing_code();
        assert_ne!(rotated, first, "regenerate 必须轮换");
        assert_eq!(store.issue_pairing_code(), rotated);
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-04  exchange：码正确则返回 token，且一次性
    #[test]
    fn exchange_is_one_shot() {
        let path = temp_path("exchange");
        let store = PairingStore::with_path(path.clone());
        let code = store.issue_pairing_code();
        let token = store.exchange(&code).expect("首次兑换应成功");
        assert_eq!(token, store.token());
        assert!(store.exchange(&code).is_none(), "配对码一次性，不能重复兑换");
        assert!(store.current_code().is_none(), "兑换后不应再有过期码");
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-05  exchange：错误码 / 空码 / 未生成码一律失败
    #[test]
    fn exchange_rejects_wrong_or_missing_code() {
        let path = temp_path("wrongcode");
        let store = PairingStore::with_path(path.clone());
        assert!(store.exchange("000000").is_none(), "尚未生成码时不得兑换");

        let code = store.issue_pairing_code();
        let wrong = if code == "000000" { "111111" } else { "000000" };
        assert!(store.exchange(wrong).is_none());
        assert!(store.exchange("   ").is_none());
        // 错误尝试不应消费掉真码
        assert!(store.exchange(&code).is_some());
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-06  exchange 前后空白容忍（对齐 macOS trimmingCharacters）
    #[test]
    fn exchange_trims_whitespace() {
        let path = temp_path("trim");
        let store = PairingStore::with_path(path.clone());
        let code = store.issue_pairing_code();
        assert!(store.exchange(&format!("  {code} \n")).is_some());
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-07  鉴权：无头 / 非 Bearer / 错 token → 401
    #[test]
    fn authorize_rejects_missing_or_invalid_token() {
        let store = PairingStore::with_fixed_token("a".repeat(64));
        let empty = HeaderMap::new();
        assert_eq!(
            store.authorize("GET", &empty),
            AuthDecision::Denied { status: 401, error: "missing bearer token".into() }
        );

        let mut wrong_scheme = HeaderMap::new();
        wrong_scheme.insert("authorization", HeaderValue::from_static("Basic abcdef"));
        assert!(!store.authorize("GET", &wrong_scheme).is_allowed());

        let mut wrong_token = HeaderMap::new();
        wrong_token.insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {}", "b".repeat(64))).unwrap(),
        );
        assert_eq!(
            store.authorize("GET", &wrong_token),
            AuthDecision::Denied { status: 401, error: "invalid token".into() }
        );
    }

    // TC-PS-08  鉴权：GET 只需 token，不需要时间戳 / nonce
    #[test]
    fn get_requires_only_token() {
        let token = "c".repeat(64);
        let store = PairingStore::with_fixed_token(token.clone());
        let mut map = HeaderMap::new();
        map.insert("authorization", HeaderValue::from_str(&format!("Bearer {token}")).unwrap());
        assert!(store.authorize("GET", &map).is_allowed());
    }

    // TC-PS-09  鉴权：写操作缺时间戳 / nonce → 401
    #[test]
    fn write_requires_timestamp_and_nonce() {
        let token = "d".repeat(64);
        let store = PairingStore::with_fixed_token(token.clone());
        let mut bare = HeaderMap::new();
        bare.insert("authorization", HeaderValue::from_str(&format!("Bearer {token}")).unwrap());
        assert_eq!(
            store.authorize("POST", &bare),
            AuthDecision::Denied { status: 401, error: "missing timestamp/nonce".into() }
        );
    }

    // TC-PS-10  鉴权：时间戳超出 120 秒窗口 → stale
    #[test]
    fn write_rejects_stale_timestamp() {
        let token = "e".repeat(64);
        let store = PairingStore::with_fixed_token(token.clone());
        let mut map = HeaderMap::new();
        map.insert("authorization", HeaderValue::from_str(&format!("Bearer {token}")).unwrap());
        map.insert(
            "x-brewping-timestamp",
            HeaderValue::from_str(&(Utc::now().timestamp() - 600).to_string()).unwrap(),
        );
        map.insert(
            "x-brewping-nonce",
            HeaderValue::from_str(&Uuid::new_v4().to_string()).unwrap(),
        );
        assert_eq!(
            store.authorize("POST", &map),
            AuthDecision::Denied { status: 401, error: "stale request".into() }
        );
    }

    // TC-PS-11  鉴权：nonce 不可重复使用（防重放）
    #[test]
    fn write_rejects_replayed_nonce() {
        let token = "f".repeat(64);
        let store = PairingStore::with_fixed_token(token.clone());
        let nonce = Uuid::new_v4().to_string();
        let build = || {
            let mut map = HeaderMap::new();
            map.insert("authorization", HeaderValue::from_str(&format!("Bearer {token}")).unwrap());
            map.insert(
                "x-brewping-timestamp",
                HeaderValue::from_str(&Utc::now().timestamp().to_string()).unwrap(),
            );
            map.insert("x-brewping-nonce", HeaderValue::from_str(&nonce).unwrap());
            map
        };
        assert!(store.authorize("POST", &build()).is_allowed(), "首次使用应放行");
        assert_eq!(
            store.authorize("POST", &build()),
            AuthDecision::Denied { status: 401, error: "replayed nonce".into() }
        );
    }

    // TC-PS-12  鉴权：合法写请求放行；GET 也用同一 token 正常放行
    #[test]
    fn authorize_allows_valid_writes() {
        let token = "0123456789abcdef".repeat(4);
        let store = PairingStore::with_fixed_token(token.clone());
        assert!(store.authorize("POST", &headers(&token, "POST")).is_allowed());
        assert!(store.authorize("GET", &headers(&token, "GET")).is_allowed());
    }

    // TC-PS-13  边界：定长比较对不同长度 / 空串一律 false
    #[test]
    fn constant_time_equals_edge_cases() {
        assert!(constant_time_equals("abc", "abc"));
        assert!(!constant_time_equals("abc", "abd"));
        assert!(!constant_time_equals("abc", "abcd"));
        assert!(!constant_time_equals("", ""));
        assert!(!constant_time_equals("", "a"));
    }

    // TC-PS-14  配对 URL 查询值编码：中文 / 空格 / & 必须转义
    #[test]
    fn percent_encode_escapes_reserved_chars() {
        assert_eq!(percent_encode("MacBook-Pro"), "MacBook-Pro");
        assert_eq!(percent_encode("a b"), "a%20b");
        assert_eq!(percent_encode("a&b=c"), "a%26b%3Dc");
        assert_eq!(percent_encode("电脑"), "%E7%94%B5%E8%84%91");
    }

    // TC-PS-15  ★ 迁移核心：读取 SwiftUI 正式版写的 pairing.json（createdAt 为数值）
    //   读不懂 → 重新生成 token → 全部已配对设备 401。
    #[test]
    fn reads_swift_ui_pairing_file() {
        let path = temp_path("swift");
        let token = "a1b2c3d4".repeat(8); // 64 位 hex
        // 771234567.891 = Swift Date（自 2001-01-01），≈ 2025-06-10
        std::fs::write(
            &path,
            format!(r#"{{"token":"{token}","createdAt":771234567.891}}"#),
        )
        .unwrap();
        let store = PairingStore::with_path(path.clone());
        assert_eq!(
            store.token(),
            token,
            "必须复用 Swift 版已落盘的 token（否则所有手机/手表要重新配对）"
        );
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-16  ★ 双向兼容：新写出的 pairing.json 必须能被 Swift 的 JSONDecoder 读回
    //   Swift: `struct Stored { var token: String; var createdAt: Date }`（Date 默认 = 数值）
    #[test]
    fn written_pairing_file_is_readable_by_swift_decoder() {
        let path = temp_path("writeback");
        let store = PairingStore::with_path(path.clone());
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["token"].as_str(), Some(store.token()));
        assert!(
            raw.get("createdAt").map(|v| v.is_number()).unwrap_or(false),
            "createdAt 必须是数值（Swift Date 默认编码），实际 {:?}",
            raw.get("createdAt")
        );
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-17  旧 Windows 格式（RFC3339 字符串 createdAt）也能读回，不换 token
    #[test]
    fn reads_windows_legacy_pairing_file() {
        let path = temp_path("winlegacy");
        let token = "f0e1d2c3".repeat(8);
        std::fs::write(
            &path,
            format!(r#"{{"token":"{token}","createdAt":"2026-09-24T02:03:04+00:00"}}"#),
        )
        .unwrap();
        let store = PairingStore::with_path(path.clone());
        assert_eq!(store.token(), token);
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-18  ★ 单来源限速：连续 5 次错码后必须冷却，连**正确码**也换不到
    //           （否则 6 位码可被在线暴力枚举）
    #[test]
    fn wrong_attempts_trigger_source_cooldown() {
        let path = temp_path("ratelimit");
        let store = PairingStore::with_path(path.clone());
        let code = store.issue_pairing_code();
        let wrong = if code == "000000" { "111111" } else { "000000" };

        for i in 0..5 {
            assert_eq!(
                store.exchange_from(wrong, Some("10.0.0.7")),
                ExchangeOutcome::InvalidCode,
                "第 {} 次错码应是 InvalidCode",
                i + 1
            );
        }
        // 第 6 次（即使码正确）必须被冷却挡住
        match store.exchange_from(&code, Some("10.0.0.7")) {
            ExchangeOutcome::RateLimited { retry_after_secs } => {
                assert!(retry_after_secs > 0 && retry_after_secs <= 60, "冷却时长应在 60s 内");
            }
            other => panic!("应被限速，实际 {other:?}"),
        }
        // 冷却期间真码仍在（码本身没被消费）——解封后合法用户还能用
        assert!(store.current_code().is_some(), "限速不应消耗配对码");
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-19  限速按来源分桶：一个来源被冷却，不影响另一个来源
    #[test]
    fn cooldown_is_per_source() {
        let path = temp_path("persource");
        let store = PairingStore::with_path(path.clone());
        let code = store.issue_pairing_code();
        let wrong = if code == "000000" { "111111" } else { "000000" };
        for _ in 0..5 {
            let _ = store.exchange_from(wrong, Some("10.0.0.7"));
        }
        assert!(matches!(
            store.exchange_from(&code, Some("10.0.0.7")),
            ExchangeOutcome::RateLimited { .. }
        ));
        // 另一个来源不受牵连
        assert_eq!(
            store.exchange_from(&code, Some("10.0.0.8")),
            ExchangeOutcome::Token(store.token().to_string()),
            "不同来源不应共享冷却（按 IP 分桶）"
        );
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-20  没有可兑换的码时不计数（猜不存在目标不能帮攻击者锁死合法用户）
    #[test]
    fn attempts_without_active_code_do_not_count() {
        let path = temp_path("nocodetries");
        let store = PairingStore::with_path(path.clone());
        for _ in 0..10 {
            assert_eq!(
                store.exchange_from("123456", Some("10.0.0.9")),
                ExchangeOutcome::InvalidCode
            );
        }
        // 仍然没有冷却：此刻生成码，同一个来源还能正常兑换
        let code = store.issue_pairing_code();
        assert_eq!(
            store.exchange_from(&code, Some("10.0.0.9")),
            ExchangeOutcome::Token(store.token().to_string())
        );
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-21  兑换成功清掉该来源的失败记录（手滑不该带惩罚）
    #[test]
    fn success_clears_source_failures() {
        let path = temp_path("clearonok");
        let store = PairingStore::with_path(path.clone());
        let code = store.issue_pairing_code();
        let wrong = if code == "000000" { "111111" } else { "000000" };
        for _ in 0..4 {
            let _ = store.exchange_from(wrong, Some("10.0.0.10"));
        }
        assert_eq!(
            store.exchange_from(&code, Some("10.0.0.10")),
            ExchangeOutcome::Token(store.token().to_string())
        );
        // 成功后重新生成码，连错 4 次仍不应触发冷却（计数已清零）
        let code2 = store.regenerate_pairing_code();
        for _ in 0..4 {
            let _ = store.exchange_from(wrong, Some("10.0.0.10"));
        }
        assert_eq!(
            store.exchange_from(&code2, Some("10.0.0.10")),
            ExchangeOutcome::Token(store.token().to_string()),
            "成功兑换后计数应清零，不能「攒够 5 次就封」"
        );
        let _ = std::fs::remove_file(path);
    }

    // TC-PS-22  全局限速：多来源轮流猜，累计 30 次后全体冷却（防换源绕过）
    #[test]
    fn global_limit_blocks_after_many_sources() {
        let path = temp_path("global");
        let store = PairingStore::with_path(path.clone());
        let code = store.issue_pairing_code();
        let wrong = if code == "000000" { "111111" } else { "000000" };
        for i in 0..30 {
            let src = format!("10.0.1.{}", i);
            assert_eq!(
                store.exchange_from(wrong, Some(&src)),
                ExchangeOutcome::InvalidCode,
                "第 {i} 个来源的首次错码不应被冷却"
            );
        }
        // 一个全新的来源也必须被全局冷却挡住
        assert!(matches!(
            store.exchange_from(&code, Some("10.0.2.1")),
            ExchangeOutcome::RateLimited { .. }
        ));
        let _ = std::fs::remove_file(path);
    }
}
