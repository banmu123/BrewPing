//! 设备身份（`~/.brewping/device.json`）。
//!
//! # 为什么这个文件这么小心
//!
//! 设备 ID 是**手机端配对记录的锚点**：iPhone / Apple Watch 在 Keychain 里存的
//! 「这台电脑」= deviceId。一旦 Tauri 版启动时读到读不懂的身份文件、又生成一个新 ID，
//! 用户就必须把**每一台**手机/手表重新配一遍。所以这里的兼容性不是「体验优化」，
//! 而是迁移的硬门槛。
//!
//! # 两端的原始格式（迁移前，互不兼容）
//!
//! SwiftUI 正式版（`Sources/App/DeviceIdentity.swift`）：
//! ```json
//! { "deviceId": "bp_mac_1a2b3c4d", "createdAt": 771234567.891 }
//! ```
//! - 字段名 camelCase；
//! - `createdAt` 是 `Date` 的**默认编码**：自 2001-01-01 起的秒数（Double）。
//!
//! Windows Tauri 版（本文件迁移前）：
//! ```json
//! { "device_id": "bp_win_1a2b3c4d", "created_at": "2026-09-24T02:03:04+00:00" }
//! ```
//! - 字段名 snake_case；
//! - `created_at` 是 RFC3339 字符串。
//!
//! 两者字段名与值类型**同时**不同 —— `serde` 默认反序列化必然失败 → Swift 版
//! 生成的 `device.json` 在 Tauri 版眼里等于「损坏」→ 重新生成 ID → 全部配对失效。
//!
//! # 本文件的规则
//!
//! 1. 读：两种字段名都认，`createdAt` 既接受 RFC3339 字符串也接受 Swift 数值；
//! 2. 写：**沿用 Swift 的格式**（camelCase + 数值时间戳），这样 SwiftUI 正式版
//!    也能读回 Tauri 写出的文件（双向兼容，回退版本不会丢身份）；
//! 3. 已存在的合法设备 ID **原样保留**（不因前缀是 `bp_win_` / `bp_mac_` / 其它而改写）；
//! 4. 新建：macOS 用 `bp_mac_`，Windows 用 `bp_win_`；
//! 5. 落盘原子化：临时文件 + 硬链接（不覆盖），失败才退化为 rename 覆盖。

use serde::{Deserialize, Deserializer, Serialize};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Swift `Date` 的参考纪元：2001-01-01T00:00:00Z 对应的 Unix 秒。
const SWIFT_REFERENCE_UNIX_SECS: f64 = 978_307_200.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceIdentity {
    pub device_id: String,
    /// RFC3339 文本（内存表示）。落盘格式见 [`Stored`]。
    pub created_at: String,
}

/// Load or create device identity from `~/.brewping/device.json`.
pub fn load_or_create() -> DeviceIdentity {
    load_or_create_at(&device_path())
}

/// 与 `load_or_create` 同语义，但身份文件路径可注入。
///
/// 存在的理由：身份文件是**全局状态**。多个测试用例并发调用时，若都读写用户真实的
/// `~/.brewping/device.json`，会形成「都读不到 → 各自生成 → 互相覆盖」的竞态，
/// 让「身份必须稳定」的断言依赖执行顺序（CI 上已实际失败：同一次运行里两次加载拿到
/// bp_win_58b17daf / bp_win_16fc6c3b 两个不同 ID）。测试用临时路径即可完全隔离。
pub fn load_or_create_at(path: &Path) -> DeviceIdentity {
    if let Some(existing) = read_identity(path) {
        return existing;
    }

    let identity = DeviceIdentity {
        device_id: new_device_id(),
        created_at: now_rfc3339(),
    };
    let json = match serde_json::to_string_pretty(&Stored::from(&identity)) {
        Ok(json) => json,
        // 这个结构不可能序列化失败；万一失败，宁可不落盘，也不写一个空文件出去
        // （空文件会被下一次加载当成「损坏」，导致身份每次启动都变）。
        Err(_) => return identity,
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // 🚨 并发首启（多测试线程 / 多进程同时起）必须收敛到同一个身份，不能互相覆盖。
    // 做法：先写临时文件，再用「硬链接」把它原子地落位 —— 链接在目标已存在时会失败
    // （不覆盖），于是后来的写入者会读到先写入者的身份。
    //
    // 这里刻意不用「create_new 创建后直接写内容」：那会留下一个「文件已存在但内容
    // 还没写完」的窗口，并发读者会把它当成损坏文件，反而触发覆盖（自相矛盾）。
    // 也不能直接 write：那是无条件覆盖，并发写入者会互相翻转身份（对手机端的表现
    // 是电脑反复变成一台新设备）。
    let tmp = path.with_extension(format!("tmp-{}", Uuid::new_v4().simple()));
    if std::fs::write(&tmp, &json).is_ok() {
        let linked = std::fs::hard_link(&tmp, path).is_ok();
        let _ = std::fs::remove_file(&tmp);
        if linked {
            return identity;
        }
        // 链接失败：目标已存在（被别人抢先）→ 以既有身份为准。
        if let Some(existing) = read_identity(path) {
            return existing;
        }
    }

    // 走到这里只有两种情形：① 目标存在但解析不了（损坏）② 临时文件写不了 /
    // 文件系统不支持硬链接。都**原子地**覆盖写一次 —— 与改动前行为一致，
    // 但不再用裸 `write`：半截写入会让下一次启动再判一次「损坏」。
    atomic_overwrite(path, json.as_bytes());
    identity
}

/// 设备 ID 前缀按平台区分（新建时）。已有 ID 一律原样保留，不看前缀。
fn new_device_id() -> String {
    let prefix = if cfg!(target_os = "macos") {
        "bp_mac_"
    } else {
        "bp_win_"
    };
    let uuid_part: String = Uuid::new_v4()
        .to_string()
        .chars()
        .take(8)
        .collect::<String>()
        .to_lowercase();
    format!("{prefix}{uuid_part}")
}

/// 读取并解析身份文件；缺失 / 不可读 / 内容损坏时返回 None。
fn read_identity(path: &Path) -> Option<DeviceIdentity> {
    let data = std::fs::read_to_string(path).ok()?;
    let stored = serde_json::from_str::<Stored>(&data).ok()?;
    let device_id = stored.device_id.trim().to_string();
    // 空 ID 视为损坏：留着它会让手机端拿到一个空主键
    if device_id.is_empty() {
        return None;
    }
    Some(DeviceIdentity {
        device_id,
        created_at: stored.created_at.to_rfc3339(),
    })
}

fn device_path() -> PathBuf {
    super::paths::file("device.json")
}

/// 原子覆盖：临时文件 → rename（同目录 rename 在 POSIX 与 NTFS 上都是原子的）。
fn atomic_overwrite(path: &Path, bytes: &[u8]) {
    let tmp = path.with_extension(format!("tmp-{}", Uuid::new_v4().simple()));
    if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Get the host name of this machine.
pub fn get_device_name() -> String {
    hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "BrewPing".to_string())
}

// ─── 落盘表示（兼容两端的原始格式）──────────────────────────────────────────

/// 内存表示的时间戳：**秒级精度 + `Z` 时区**。
///
/// 精度必须与落盘精度一致：落盘走 Swift 的数值编码（丢小数），若内存里带
/// 毫秒，`load → save → load` 之后 `created_at` 会变，破坏「重复加载完全相等」。
fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// `CreatedAtValue` 的两种历史形态。
#[derive(Debug, Clone)]
enum CreatedAtValue {
    /// RFC3339 文本（Windows Tauri 版旧格式）。
    Text(String),
    /// Swift `Date` 默认编码：自 2001-01-01 起的秒数。
    SwiftEpoch(f64),
}

impl CreatedAtValue {
    fn to_rfc3339(&self) -> String {
        match self {
            Self::Text(t) => t.clone(),
            Self::SwiftEpoch(secs) => {
                let unix = SWIFT_REFERENCE_UNIX_SECS + secs;
                chrono::DateTime::from_timestamp(unix as i64, 0)
                    .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                    // 理论上不可能（f64 越界才会），退化成现在，保证不要 panic
                    .unwrap_or_else(now_rfc3339)
            }
        }
    }
}

/// 兼容两种字段名 + 两种值类型。
///
/// 用 `#[serde(alias = "…")]` 而非两个独立字段：alias 让「同一个键的两种拼写」
/// 落到同一个字段上，反序列化失败时也不会因为「多了一个未知键」而拒绝
/// （serde 默认忽略未知键）。
#[derive(Debug, Deserialize)]
struct Stored {
    #[serde(rename = "deviceId", alias = "device_id")]
    device_id: String,
    #[serde(
        rename = "createdAt",
        alias = "created_at",
        default = "default_created_at",
        deserialize_with = "de_created_at"
    )]
    created_at: CreatedAtValue,
}

/// 缺失 `createdAt` 时给一个「现在」：身份本身仍然有效，不该因为少一个时间戳就重置。
fn default_created_at() -> CreatedAtValue {
    CreatedAtValue::Text(now_rfc3339())
}

fn de_created_at<'de, D>(deserializer: D) -> Result<CreatedAtValue, D::Error>
where
    D: Deserializer<'de>,
{
    use serde::de::{self, Visitor};
    use std::fmt;

    struct CreatedAtVisitor;

    impl<'de> Visitor<'de> for CreatedAtVisitor {
        type Value = CreatedAtValue;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("RFC3339 字符串或 Swift Date 数值（2001-01-01 起秒数）")
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(CreatedAtValue::Text(v.to_string()))
        }

        fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(CreatedAtValue::Text(v))
        }

        fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Ok(CreatedAtValue::SwiftEpoch(v))
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(CreatedAtValue::SwiftEpoch(v as f64))
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(CreatedAtValue::SwiftEpoch(v as f64))
        }
    }

    deserializer.deserialize_any(CreatedAtVisitor)
}

/// 序列化时**沿用 Swift 的形态**：camelCase 字段名 + 数值时间戳。
///
/// 这样 SwiftUI 正式版也能读回 Tauri 写出的文件；若写成 RFC3339 字符串，
/// Swift 的 `JSONDecoder`（`Date` 默认策略 = 数值）解码失败 → 重新生成 ID。
impl From<&DeviceIdentity> for Stored {
    fn from(identity: &DeviceIdentity) -> Self {
        let swift_secs = chrono::DateTime::parse_from_rfc3339(&identity.created_at)
            .map(|dt| dt.timestamp() as f64 - SWIFT_REFERENCE_UNIX_SECS)
            .unwrap_or_else(|_| chrono::Utc::now().timestamp() as f64 - SWIFT_REFERENCE_UNIX_SECS);
        Self {
            device_id: identity.device_id.clone(),
            created_at: CreatedAtValue::SwiftEpoch(swift_secs),
        }
    }
}

/// 手写序列化：`Stored` 里的枚举要按「数值 / 字符串」原样落盘。
impl Serialize for Stored {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("deviceId", &self.device_id)?;
        match &self.created_at {
            CreatedAtValue::Text(t) => map.serialize_entry("createdAt", t)?,
            CreatedAtValue::SwiftEpoch(secs) => map.serialize_entry("createdAt", secs)?,
        }
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个用例一个独立临时身份文件。
    fn temp_identity_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("brewping-di-{}-{}", tag, Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("device.json")
    }

    // TC-DI-01  主机名必须非空（用于 /api/status 与 mDNS 广播）
    #[test]
    fn device_name_is_non_empty() {
        let name = get_device_name();
        assert!(!name.trim().is_empty(), "host 名称不能为空");
    }

    // TC-DI-02  新身份格式按平台：macOS = bp_mac_，Windows = bp_win_，后缀 8 位小写 hex
    #[test]
    fn identity_id_format_matches_platform() {
        let id = load_or_create_at(&temp_identity_path("fmt")).device_id;
        let prefix = if cfg!(target_os = "macos") {
            "bp_mac_"
        } else {
            "bp_win_"
        };
        assert!(
            id.starts_with(prefix),
            "设备 ID 前缀必须是 {prefix}，实际 {id}"
        );
        let suffix = &id[prefix.len()..];
        assert_eq!(suffix.len(), 8, "ID 后缀必须是 8 位");
        assert!(
            suffix
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
            "ID 后缀必须是小写十六进制，实际 {suffix}"
        );
    }

    // TC-DI-03  持久化幂等：重复加载必须返回同一身份
    #[test]
    fn identity_is_stable_across_loads() {
        let path = temp_identity_path("stable");
        let a = load_or_create_at(&path);
        // 先确认确实落盘了：否则下面的失败无法区分是「写盘失败」还是「竞态」
        assert!(path.exists(), "首次加载应把身份落盘：{}", path.display());
        let b = load_or_create_at(&path);
        assert_eq!(a.device_id, b.device_id, "设备身份必须持久化且稳定");
        assert_eq!(a.created_at, b.created_at);
    }

    // TC-DI-04  created_at 必须是合法的 RFC3339 时间戳（内存表示）
    #[test]
    fn created_at_is_rfc3339() {
        let identity = load_or_create_at(&temp_identity_path("ts"));
        assert!(
            chrono::DateTime::parse_from_rfc3339(&identity.created_at).is_ok(),
            "created_at 不是合法 RFC3339: {}",
            identity.created_at
        );
    }

    // TC-DI-05  并发首启：多个写入者争抢时身份必须收敛到同一个（先写入者胜）
    #[test]
    fn identity_is_stable_under_concurrent_creation() {
        let path = temp_identity_path("race");
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = path.clone();
                std::thread::spawn(move || load_or_create_at(&p).device_id)
            })
            .collect();
        let ids: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let first = &ids[0];
        assert!(
            ids.iter().all(|id| id == first),
            "并发加载必须收敛到同一身份（先写入者胜），实际拿到 {ids:?}"
        );
        assert_eq!(
            load_or_create_at(&path).device_id,
            *first,
            "并发写入后，重新加载仍应是同一身份"
        );
    }

    // TC-DI-06  损坏的身份文件必须自愈（覆盖成新的合法身份），而不是让身份永久卡死
    #[test]
    fn corrupt_identity_file_is_healed() {
        let path = temp_identity_path("corrupt");
        std::fs::write(&path, b"{ not valid json").unwrap();
        let id = load_or_create_at(&path).device_id;
        assert!(id.starts_with("bp_"), "损坏文件应自愈出新身份，实际 {id}");
        assert_eq!(
            load_or_create_at(&path).device_id,
            id,
            "自愈后的身份应能再次稳定加载"
        );
    }

    // TC-DI-07  ★ 迁移核心：读取 SwiftUI 正式版写的 device.json
    //   形态：{"deviceId":"bp_mac_1a2b3c4d","createdAt":771234567.891}
    #[test]
    fn reads_swift_ui_identity_file() {
        let path = temp_identity_path("swift");
        // 771234567.891 秒（自 2001-01-01）≈ 2025-06-10
        std::fs::write(
            &path,
            r#"{"deviceId":"bp_mac_1a2b3c4d","createdAt":771234567.891}"#,
        )
        .unwrap();
        let identity = load_or_create_at(&path);
        assert_eq!(
            identity.device_id, "bp_mac_1a2b3c4d",
            "必须原样保留 Swift 版生成的设备 ID（否则手机端配对全部失效）"
        );
        let parsed = chrono::DateTime::parse_from_rfc3339(&identity.created_at)
            .expect("Swift 数值时间戳应能转成 RFC3339");
        assert_eq!(parsed.timestamp(), 978_307_200 + 771_234_567);
    }

    // TC-DI-08  读取 Windows 旧格式（snake_case + RFC3339 字符串）
    #[test]
    fn reads_windows_legacy_identity_file() {
        let path = temp_identity_path("winlegacy");
        std::fs::write(
            &path,
            r#"{"device_id":"bp_win_9f8e7d6c","created_at":"2026-09-24T02:03:04+00:00"}"#,
        )
        .unwrap();
        let identity = load_or_create_at(&path);
        assert_eq!(identity.device_id, "bp_win_9f8e7d6c");
        assert_eq!(identity.created_at, "2026-09-24T02:03:04+00:00");
    }

    // TC-DI-09  缺失 createdAt 不应导致身份重置（只有一个键的旧文件）
    #[test]
    fn missing_created_at_keeps_device_id() {
        let path = temp_identity_path("nots");
        std::fs::write(&path, r#"{"deviceId":"bp_mac_0000abcd"}"#).unwrap();
        let identity = load_or_create_at(&path);
        assert_eq!(identity.device_id, "bp_mac_0000abcd");
        assert!(chrono::DateTime::parse_from_rfc3339(&identity.created_at).is_ok());
    }

    // TC-DI-10  ★ 双向兼容：Tauri 写出的文件必须能被「Swift 的解析规则」读回
    //   Swift: JSONDecoder 默认策略 → deviceId 为 String、createdAt 为 Double。
    //   这里用「字段名 + 值的 JSON 类型」双重断言来镜像那条规则。
    #[test]
    fn written_file_is_readable_by_swift_decoder() {
        let path = temp_identity_path("writeback");
        let identity = load_or_create_at(&path);
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();

        assert_eq!(
            raw["deviceId"].as_str(),
            Some(identity.device_id.as_str()),
            "字段名必须是 deviceId（Swift 的 CodingKeys）"
        );
        assert!(
            raw.get("createdAt").map(|v| v.is_number()).unwrap_or(false),
            "createdAt 必须是数值（Swift Date 默认编码），实际 {:?}",
            raw.get("createdAt")
        );
        assert!(
            raw.get("device_id").is_none() && raw.get("created_at").is_none(),
            "不应再写出 snake_case 别名（会造成两份真相）"
        );
    }

    // TC-DI-11  空 deviceId 视为损坏 → 重新生成（不能让手机端拿到空主键）
    #[test]
    fn empty_device_id_is_treated_as_corrupt() {
        let path = temp_identity_path("empty");
        std::fs::write(&path, r#"{"deviceId":"   ","createdAt":0}"#).unwrap();
        let identity = load_or_create_at(&path);
        assert_ne!(identity.device_id.trim(), "");
        assert!(identity.device_id.starts_with("bp_"));
    }

    // TC-DI-12  Swift 纪元换算正确（防 1970/2001 纪元混用）
    #[test]
    fn swift_epoch_offset_is_correct() {
        assert_eq!(
            CreatedAtValue::SwiftEpoch(0.0).to_rfc3339(),
            "2001-01-01T00:00:00Z",
            "Swift 纪元 0 = 2001-01-01（不是 1970）"
        );
        assert_eq!(
            CreatedAtValue::SwiftEpoch(86_400.0).to_rfc3339(),
            "2001-01-02T00:00:00Z"
        );
    }
}
