//! 交互式 PTY 会话适配层（默认关闭的实验功能，Phase 4）。
//!
//! 边界（严格）：
//! - 本模块**不修改** command_runner 的 headless 执行路径；OpenCode `run <text>` 原样保留。
//! - 交互式通道默认关闭，只有显式启用实验功能才启动 PTY。
//! - 通用控制器只管 PTY / 屏幕快照 / 生命周期；OpenCode 交互语义（Ask anything、
//!   bracketed paste、快捷键）集中在 opencode_adapter，不污染通用层。
//! - 两条取消路径分离：TerminalInput::CtrlC 写 PTY；cancel_session 走进程树终止。
//!
//! 从 Phase 2/3 Spike 移植，产品化调整：serde 输出、背压、Tauri 事件桥接、
//! 可注入就绪策略、错误脱敏。Spike 原码保留在 spikes/portable-pty，不删除。

pub mod controller;
pub mod events;
pub mod harness;
pub mod opencode_adapter;
pub mod process_supervisor;
pub mod ready_detector;
pub mod session_registry;
pub mod terminal_screen;

// 各模块类型通过完整路径引用（lib.rs IPC 层只用少数几个），避免冗余重导出警告。
