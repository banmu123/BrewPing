//! 命令执行器（方案 §5.1 / §6.3 / §8.1）。
//!
//! 两处 spawn 点（HTTP `submit_command` / 桌面 `send_command`）的**唯一**执行路径，
//! 同时是命令状态 `completed/failed` 与调度指针的唯一写入点（方案 §2-A5：
//! 对齐 Lody "only CLI owns that transition"）。
//!
//! 错误是转录条目（`role:"error"`）而不是对话状态——对话不因一次失败进入失败态
//! （方案 §2-A6）。

use crate::services::http_server::AppState;
use crate::services::terminal_state::{AgentStatus, OutputType};

/// 各 Agent 的 headless 参数约定（对齐 macOS `CLIAgentImplementations.executionArguments`）。
/// 用户选过模型就在提示词之后追加 `--model <id>`。
pub fn headless_args(agent_id: &str, text: &str, model: Option<&str>) -> Vec<String> {
    let mut args = match agent_id {
        "claude-code" => vec![
            "-p".to_string(),
            text.to_string(),
            "--output-format".to_string(),
            "text".to_string(),
        ],
        "codex" => vec![
            "exec".to_string(),
            "--skip-git-repo-check".to_string(),
            "-s".to_string(),
            "workspace-write".to_string(),
            text.to_string(),
        ],
        "pi" => vec![
            // print 模式：响应打印后退出（docs/usage.md CLI Reference）
            "-p".to_string(),
            text.to_string(),
        ],
        // opencode 与其它未知 agent：headless 一次性运行（opencode run <message..>）
        _ => vec!["run".to_string(), text.to_string()],
    };
    if let Some(model) = model {
        args.push("--model".to_string());
        args.push(model.to_string());
    }
    args
}

/// 事件广播（HTTP 路径与桌面路径共用；测试环境 `app_events` 为 None 时静默）。
pub fn emit(state: &AppState, event: &str, payload: serde_json::Value) {
    if let Some(sink) = &state.app_events {
        sink(event, payload);
    }
}

/// 流式增量推送（前端据此"边接收边渲染"）。
///
/// `text` 传的是**累积全文**而不是单个分片：事件丢一帧也能被下一帧自愈，
/// 前端只做整体替换，不需要自己拼接、也不怕乱序。
/// `done` 标记这条命令的输出流已结束（随后会落一条最终转录）。
pub fn emit_stream_delta(
    state: &AppState,
    conv_id: &str,
    command_id: &str,
    text: &str,
    done: bool,
) {
    emit(
        state,
        "conversation-delta",
        serde_json::json!({
            "conversationId": conv_id,
            "commandId": command_id,
            "text": text,
            "done": done,
        }),
    );
}

/// 子进程输出事件（由阻塞读线程投递给异步侧）。
pub enum ProcEvent {
    /// stdout 的一个数据块（不保证在换行处切分）。
    Out(String),
    /// stderr 的一个数据块。
    Err(String),
    /// 进程已退出，携带退出码（0 = 成功）。
    Exited(i32),
    /// spawn / wait 本身失败。
    SpawnFailed(String),
}

/// 把一个子进程管道读到底，逐块投递（在**阻塞线程**里跑，绝不在 async 上下文调用）。
///
/// UTF-8 边界安全：`read` 的块边界可能把多字节字符（中文 emoji 等）切成两半，
/// 直接 `from_utf8_lossy` 会在切点产出 U+FFFD 乱码。这里只投递**完整**的
/// UTF-8 前缀，不完整的尾字节留到下一块；真正的非法字节序列按 lossy 放行。
///
/// ★ P1-03.1：发送走**有界**通道的 `blocking_send`（背压）——队列满时本线程
/// 阻塞（反压到子进程管道），绝不无界增长；接收端已关闭时 `blocking_send`
/// 返回 Err → 本函数立即退出（消费者退出不会让生产线程永久阻塞）。
pub fn pump_pipe<R: std::io::Read>(
    mut pipe: R,
    tx: tokio::sync::mpsc::Sender<ProcEvent>,
    wrap: fn(String) -> ProcEvent,
) {
    let mut buf = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    let send = |bytes: &[u8]| -> bool {
        if bytes.is_empty() {
            return true;
        }
        let text = String::from_utf8_lossy(bytes).to_string();
        if text.is_empty() {
            return true;
        }
        // blocking_send 是同步阻塞发送（队列满则等）；接收端 drop → Err → 退出。
        tx.blocking_send(wrap(text)).is_ok()
    };
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                pending.extend_from_slice(&buf[..n]);
                loop {
                    match std::str::from_utf8(&pending) {
                        // 全部合法 → 整块投递
                        Ok(_) => {
                            if !send(&pending) {
                                return;
                            }
                            pending.clear();
                            break;
                        }
                        Err(e) => match e.error_len() {
                            // 尾部是半个多字节字符：合法前缀先走，尾字节等下一块
                            None => {
                                let valid = e.valid_up_to();
                                if !send(&pending[..valid]) {
                                    return;
                                }
                                pending.drain(..valid);
                                break;
                            }
                            // 真非法字节：连同替换单元一起 lossy 放行，不阻塞后续数据
                            Some(bad) => {
                                let end = e.valid_up_to() + bad;
                                if !send(&pending[..end]) {
                                    return;
                                }
                                pending.drain(..end);
                            }
                        },
                    }
                }
            }
            Err(_) => break,
        }
    }
    // 收尾：把没凑成完整序列的尾字节（流在字符中间被截断）lossy 投出去
    if !send(&pending) {
        return;
    }
}

/// 对话转录写入的唯一出口（方案 §6.3）：store 落盘 + `conversations-changed` 事件。
/// 终端回显由调用方负责（终端仍是 per-agent 原始输出，逐行语义保留）。
pub async fn append_to_conversation(
    state: &AppState,
    conv_id: &str,
    role: &str,
    text: &str,
    source: Option<&str>,
    command_id: Option<&str>,
) {
    let appended = state
        .conversations
        .append(conv_id, role, text, source, command_id);
    if appended.is_some() {
        emit(
            state,
            "conversations-changed",
            serde_json::json!({ "id": conv_id }),
        );
    }
}

/// 终端里确保某 agent 的终端条目存在（两条入口路径共用，原 lib.rs 逻辑）。
pub async fn ensure_terminal_entry(state: &AppState, agent_id: &str) {
    let mut map = state.terminal.agents.write().await;
    if !map.contains_key(agent_id) {
        let name = state
            .agents
            .read()
            .await
            .iter()
            .find(|a| a.id == agent_id)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| agent_id.to_string());
        map.insert(
            agent_id.to_string(),
            crate::services::terminal_state::AgentTerminalState::new(agent_id.to_string(), name),
        );
    }
}

async fn fail_command(
    state: &AppState,
    command_id: &str,
    conv_id: &str,
    agent_id: &str,
    message: &str,
    failure_reason: Option<String>,
    duration: Option<f64>,
) {
    {
        let mut map = state.terminal.agents.write().await;
        if let Some(term) = map.get_mut(agent_id) {
            term.append_line(&format!("Error: {message}"), OutputType::Error);
            term.set_status(AgentStatus::Error);
        }
    }
    state
        .command_store
        .set_failed(command_id, message.to_string(), failure_reason, duration)
        .await;
    append_to_conversation(state, conv_id, "error", message, None, Some(command_id)).await;
    state.conversations.set_latest_command(conv_id, None);
    // 清指针必须再广播一次：否则前端拿到的快照还带着旧 commandId，
    // 界面会一直卡在"正在思考…"（isBusy 恒真）。
    emit(
        state,
        "conversations-changed",
        serde_json::json!({ "id": conv_id }),
    );
    emit(state, "terminal-updated", serde_json::json!({}));
}

/// 流式输出累积上限（单条流）：防止失控 CLI（如日志循环）把内存打爆。
/// 超限后停止累积，末帧与最终转录带截断标记；终端逐行回显不受影响。
const MAX_STREAM_ACCUM_BYTES: usize = 4 * 1024 * 1024;

/// ProcEvent 通道容量（事件**条数**，有界背压）。每条事件来自一次 ≤4 KiB 的
/// 管道读块（+最多 3 字节待补的 UTF-8 尾），因此队列存储上界
/// ≈ 256 × ~4 KiB ≈ 1 MiB —— 与 CLI 输出总量无关，队列满时读线程阻塞。
pub const PROC_EVENT_CHANNEL_CAPACITY: usize = 256;

/// 把字符串截断到 `max` 字节以内（按字符边界回退），返回是否发生了截断。
fn cap_accum(s: &mut String, max: usize) -> bool {
    if s.len() <= max {
        return false;
    }
    let mut idx = max;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    s.truncate(idx);
    true
}

/// 累积到有界缓冲：超限时按字符边界截断并置 `truncated`（一次性；
/// 之后的新数据块不再追加 —— 内存上界 = MAX_STREAM_ACCUM_BYTES）。
fn accumulate_capped(acc: &mut String, truncated: &mut bool, chunk: &str) {
    if *truncated {
        return;
    }
    acc.push_str(chunk);
    if cap_accum(acc, MAX_STREAM_ACCUM_BYTES) {
        *truncated = true;
    }
}

/// 把新到的输出块并入行缓冲，返回已凑齐的完整行（去尾部空白、过滤空行）。
///
/// 单行无界保护：CLI 输出一段没有换行的巨量数据时，行缓冲也必须**有上界** ——
/// 超限即强制切行，使它进入（有界的）终端行管线（每行最终还会被 64 KiB 截断）。
fn take_complete_lines(line_buf: &mut String, chunk: &str) -> Vec<String> {
    line_buf.push_str(chunk);
    if line_buf.len() > crate::services::terminal_state::TERMINAL_LINE_MAX_BYTES {
        line_buf.push('\n');
    }
    let mut lines: Vec<String> = line_buf.split('\n').map(|s| s.to_string()).collect();
    *line_buf = lines.pop().unwrap_or_default();
    lines
        .into_iter()
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// 执行一条已入队的命令：预检 → spawn → 转录写入 → 状态写回。
/// 调用方（submit_command）负责：insert_pending、用户消息转录、`latest_command_id` 设置。
pub async fn execute_agent_command(
    state: &AppState,
    command_id: String,
    conversation_id: String,
    agent_id: String,
    text: String,
) {
    // 串行化（对齐 macOS `CommandRunner.headlessQueue`）：先拿全局执行锁，
    // 再把状态置为 working —— 排队中的命令对轮询端保持 `queued`，
    // 转录里的回复严格按提交顺序落库（tokio Mutex 为 FIFO 公平队列）。
    let _exec_guard = state.exec_lock.lock().await;

    // ── 排队期取消检查（P1-03）───────────────────────────────────────────────
    // 命令在排队（尚未 spawn）时就被用户取消：取消入口已写入 cancelled 终态。
    // 这里必须**取走标记并直接返回**——绝不能把已取消的命令再置 working 执行，
    // 否则取消被执行覆盖，用户会看到"明明停了却又跑起来"。
    if state
        .headless_procs
        .take_cancelled_before_start(&command_id)
    {
        log::info!("[Agent] command {command_id} cancelled while queued — skip execution");
        return;
    }

    let start = std::time::Instant::now();
    state.command_store.set_working(&command_id).await;

    // ── Agent 与可执行文件 ──────────────────────────────────────────────────
    let agent_entry = state
        .agents
        .read()
        .await
        .iter()
        .find(|a| a.id == agent_id)
        .cloned();
    let Some(agent) = agent_entry else {
        let msg = format!("Agent '{agent_id}' not available");
        fail_command(
            state,
            &command_id,
            &conversation_id,
            &agent_id,
            &msg,
            None,
            None,
        )
        .await;
        return;
    };
    let Some(executable) = agent.executable.clone() else {
        let msg = format!("Executable not found for {agent_id}");
        fail_command(
            state,
            &command_id,
            &conversation_id,
            &agent_id,
            &msg,
            Some("process_exited".to_string()),
            None,
        )
        .await;
        return;
    };

    // ── 终端进入 Running ────────────────────────────────────────────────────
    {
        let mut map = state.terminal.agents.write().await;
        if let Some(term) = map.get_mut(&agent_id) {
            term.set_status(AgentStatus::Running);
        }
    }
    emit(state, "terminal-updated", serde_json::json!({}));

    // ── 模型 / 工作目录：对话级覆盖 ?? 全局偏好（方案 §6.6）────────────────
    // 模型必须与 provider **成对**解析：同名模型可来自多个厂商，只取 id 会让
    // opencode 拼出错误的 `provider/model`。对话级覆盖（用户在某个对话里选的
    // 模型）与全局偏好（该 Agent 的默认模型）各取各的 provider，不能混用。
    let conv_snapshot = state.conversations.get(&conversation_id);
    let conv_model = conv_snapshot
        .as_ref()
        .and_then(|c| c.model_override.clone());
    let (model, model_provider) = match conv_model {
        Some(id) => (
            Some(id),
            conv_snapshot
                .as_ref()
                .and_then(|c| c.model_provider_override.clone()),
        ),
        None => (
            state.model_prefs.get(&agent_id),
            state.model_prefs.get_provider(&agent_id),
        ),
    };
    // opencode 的 `--model` 要求 `provider/model` 复合格式；其它 agent
    // （claude/codex/pi）的 --model 只认裸 model id，原样传。
    // 绑定诊断日志（方案 §7.5）：用户报错时能立刻定位是不是模型名不对。
    log::info!("[Agent] {agent_id} model={model:?} (provider={model_provider:?})");
    let model_arg = match (model_provider, model) {
        (Some(provider), Some(id)) if agent_id == "opencode" && !id.contains('/') => {
            Some(format!("{provider}/{id}"))
        }
        (_, id) => id,
    };
    let workdir = conv_snapshot
        .as_ref()
        .and_then(|c| c.workdir_override.clone())
        .or_else(|| state.workdir_prefs.get(&agent_id));

    // ── cwd 预检（与既有 invalid_workdir 语义一致，方案 §5.9）──────────────
    if let Some(dir) = workdir.as_deref() {
        let probe = dir.to_string();
        let dir_ok = tokio::task::spawn_blocking(move || std::path::Path::new(&probe).is_dir())
            .await
            .unwrap_or(false);
        if !dir_ok {
            let msg = format!("Workdir not available: {dir}");
            fail_command(
                state,
                &command_id,
                &conversation_id,
                &agent_id,
                &msg,
                Some("invalid_workdir".to_string()),
                Some(start.elapsed().as_secs_f64()),
            )
            .await;
            return;
        }
    }

    // ── Spawn（headless 一次性执行；stdout / stderr 边读边推增量）───────────
    //
    // 以前用 `Command::output()`：阻塞到进程退出才拿到第一个字节，前端只能
    // "一次性整段出现"。改成 spawn + 分块读 + 有界 mpsc 投递，才有真正的流式
    // 且队列有上界（P1-03.1：不再用 unbounded_channel）。
    let args = headless_args(&agent_id, &text, model_arg.as_deref());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<ProcEvent>(PROC_EVENT_CHANNEL_CAPACITY);
    let tx_blocking = tx.clone();
    let exec_clone = executable.clone();
    let workdir_clone = workdir.clone();
    // 取消注册表句柄 + 命令 ID：注册/回收/升级都在阻塞闭包内同步完成。
    let procs = state.headless_procs.clone();
    let proc_command_id = command_id.clone();

    tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(&exec_clone);
        cmd.args(&args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // ★ 关键：只影响该子进程，绝不用 std::env::set_current_dir（进程级全局状态）。
        if let Some(dir) = workdir_clone.as_deref() {
            cmd.current_dir(dir);
        }
        // ★ 与「版本探测」使用**同一份** PATH（agent_discovery::runtime_path_env）：
        // 探测能跑通的运行时，实际执行也一定能找到；绝不允许两套解析规则。
        // macOS 从 Finder 启动时进程 PATH 只有 /usr/bin:/bin，nvm/Homebrew 的
        // `#!/usr/bin/env node` shim 必须靠这份 PATH 才能解析到 node。
        cmd.env("PATH", crate::services::agent_discovery::runtime_path_env());
        // ★ P1-03：独立进程组（pgid == 子 pid）。取消时 kill(-pgid) 只命中
        // 这条命令的进程树，绝不会误伤 App 自己所在的进程组。
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        // ★ 不留控制台窗口：CLI 多为 .cmd 包装，未加标志时每条命令弹一个黑窗。
        crate::services::proc::hide_console(&mut cmd);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = tx_blocking.blocking_send(ProcEvent::SpawnFailed(format!(
                    "Failed to start process: {e}"
                )));
                return;
            }
        };

        // 测试专用确定性屏障：spawn 与 register 之间（"启动窗口取消"竞态用）。
        #[cfg(test)]
        crate::services::command_runner::test_hooks::invoke(
            &proc_command_id,
            crate::services::command_runner::test_hooks::HookPoint::BeforeRegister,
        );

        // ★ P1-03：spawn 成功即注册（阻塞闭包内同步完成，无异步窗口）。
        // 先注册、后查排队取消标记：取消请求若落在 spawn 与注册之间，
        // 下面的检查会接住 —— 此时本闭包持有**未回收** Child，pid 有效，
        // 走与正常取消同一套锁内终止状态机（不会命中复用 pid）。
        let proc_entry = procs.register(&proc_command_id, child.id());
        if procs.take_cancelled_before_start(&proc_command_id) {
            log::info!(
                "[Agent] command {proc_command_id} cancelled during spawn — terminating now"
            );
            let _ = procs.cancel_entry_now(&proc_entry);
        }

        // ★ P1-03.1 结构：管道读取放两条独立线程（stdout / stderr 各一），
        // 主闭包线程腾出来跑「回收 + 取消升级」轮询（reap_until_exit 是
        // child.try_wait 的唯一调用者，见 proc_control 模块头 I1/I2）。
        // 双读线程共享同一**有界**事件通道：队列满时各自 blocking_send 阻塞
        // （互不依赖：stderr 满不会阻止 stdout 线程继续读，反之亦然）；
        // 消费者退出（通道关闭）→ blocking_send Err → 读线程退出。
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let tx_out = tx_blocking.clone();
        let out_handle = std::thread::Builder::new()
            .name("brewping-headless-stdout".into())
            .spawn(move || {
                if let Some(pipe) = stdout {
                    pump_pipe(pipe, tx_out, ProcEvent::Out);
                }
            })
            .ok();
        let tx_err = tx_blocking.clone();
        let err_handle = std::thread::Builder::new()
            .name("brewping-headless-stderr".into())
            .spawn(move || {
                if let Some(pipe) = stderr {
                    pump_pipe(pipe, tx_err, ProcEvent::Err);
                }
            })
            .ok();

        // 回收 + 取消升级（唯一回收者；持条目锁线性化，见 proc_control）。
        let wait_result = crate::services::proc_control::reap_until_exit(&mut child, &proc_entry);
        // 先等读线程把剩余输出投递完，再发 Exited —— 保证事件顺序：
        // 所有 Out/Err 都排在 Exited 之前（消费者据此得到完整输出后再收尾）。
        if let Some(h) = out_handle {
            let _ = h.join();
        }
        if let Some(h) = err_handle {
            let _ = h.join();
        }

        match wait_result {
            Ok(code) => {
                let _ = tx_blocking.blocking_send(ProcEvent::Exited(code));
            }
            Err(msg) => {
                let _ = tx_blocking.blocking_send(ProcEvent::SpawnFailed(msg));
            }
        }
    });
    // 原始 sender 必须丢弃，否则 rx.recv() 永远不会返回 None。
    drop(tx);

    // ── 增量消费：终端逐行回显 + 推给前端 ────────────────────────────────────
    let mut stdout_text = String::new();
    let mut stderr_text = String::new();
    // 累积超限后停止追加（内存上界 = MAX_STREAM_ACCUM_BYTES），末尾补截断标记。
    let mut stdout_truncated = false;
    let mut stderr_truncated = false;
    let mut exit_code: Option<i32> = None;
    let mut spawn_error: Option<String> = None;
    // 行缓冲：数据块不保证在换行处切分，未凑齐一行的部分留到下一块。
    let mut line_buf = String::new();
    // 节流：CLI 可能一秒吐出几百块，全量广播会把 webview 冲垮；
    // 末帧无论如何都会补发一次，不会丢内容。
    let mut last_emit: Option<std::time::Instant> = None;

    while let Some(ev) = rx.recv().await {
        match ev {
            ProcEvent::Out(chunk) => {
                if !stdout_truncated {
                    accumulate_capped(&mut stdout_text, &mut stdout_truncated, &chunk);
                    if stdout_truncated {
                        log::warn!("[Agent] {agent_id} stdout 超过 {MAX_STREAM_ACCUM_BYTES} 字节，停止累积（终端回显不受影响）");
                    }
                }
                // 行缓冲有界（无换行巨量输出强制切行；每行再由终端截断到 64 KiB）。
                let complete = take_complete_lines(&mut line_buf, &chunk);

                // run 阶段依据（任务 §13）：记录「最后输出时刻」，stalled 由
                // handle_get_message 据此权威判定（客户端绝不自己猜）。
                state.command_store.mark_output(&command_id).await;

                if !complete.is_empty() {
                    let mut map = state.terminal.agents.write().await;
                    if let Some(term) = map.get_mut(&agent_id) {
                        for line in complete {
                            term.append_line(&line, OutputType::Normal);
                        }
                    }
                    emit(state, "terminal-updated", serde_json::json!({}));
                }

                let due = last_emit
                    .map(|t| t.elapsed() >= std::time::Duration::from_millis(50))
                    .unwrap_or(true);
                if due {
                    emit_stream_delta(state, &conversation_id, &command_id, &stdout_text, false);
                    last_emit = Some(std::time::Instant::now());
                }
            }
            ProcEvent::Err(chunk) => {
                if !stderr_truncated {
                    accumulate_capped(&mut stderr_text, &mut stderr_truncated, &chunk);
                }
            }
            ProcEvent::Exited(code) => exit_code = Some(code),
            ProcEvent::SpawnFailed(msg) => spawn_error = Some(msg),
        }
    }

    // 收尾：把最后一行回显补进终端，再补发末帧增量。
    let tail = line_buf.trim_end().to_string();
    if !tail.is_empty() {
        let mut map = state.terminal.agents.write().await;
        if let Some(term) = map.get_mut(&agent_id) {
            term.append_line(&tail, OutputType::Normal);
        }
        emit(state, "terminal-updated", serde_json::json!({}));
    }
    // 末帧必发（可能刚被节流跳过），前端据此收尾。
    emit_stream_delta(state, &conversation_id, &command_id, &stdout_text, true);

    let elapsed = start.elapsed().as_secs_f64();

    // ── 取消与终态（P1-03）──────────────────────────────────────────────────
    // finish() 原子取出「是否被取消过」并移除注册：与 cancel() 互斥，无竞态窗口。
    let was_cancelled = state.headless_procs.finish(&command_id);
    // spawn 失败（从未注册）时排队取消标记的清理（一次性，防泄漏）。
    let _ = state
        .headless_procs
        .take_cancelled_before_start(&command_id);
    // 截断诚实告知：写进最终转录，用户能看到"输出被截断了"而不是静默丢失。
    if stdout_truncated {
        stdout_text.push_str("\n[output truncated: exceeded 4 MiB]");
    }
    if stderr_truncated {
        stderr_text.push_str("\n[stderr truncated: exceeded 4 MiB]");
    }

    // ── 终态落库（转录里仍然只有一条 assistant / error 条目，增量不写盘）────
    match spawn_error {
        Some(msg) => {
            fail_command(
                state,
                &command_id,
                &conversation_id,
                &agent_id,
                &msg,
                Some("process_exited".to_string()),
                Some(elapsed),
            )
            .await;
        }
        None if was_cancelled => {
            // ★ P1-03：用户取消的终态 —— 语义独立于自然失败。被信号终止的进程
            // 退出码是 None/-1，绝不能写成 "Exit code: -1" 误导用户。
            let message = "Command cancelled by user.".to_string();
            {
                let mut map = state.terminal.agents.write().await;
                if let Some(term) = map.get_mut(&agent_id) {
                    term.append_line(&message, OutputType::System);
                    term.set_status(AgentStatus::Stopped);
                }
            }
            state
                .command_store
                .set_failed(
                    &command_id,
                    message.clone(),
                    Some("cancelled".to_string()),
                    Some(elapsed),
                )
                .await;
            append_to_conversation(
                state,
                &conversation_id,
                "error",
                &message,
                None,
                Some(&command_id),
            )
            .await;
            state
                .conversations
                .set_latest_command(&conversation_id, None);
            // 清指针 + 广播：前端立即解除 busy（与 fail_command 同纪律）。
            emit(
                state,
                "conversations-changed",
                serde_json::json!({ "id": conversation_id }),
            );
        }
        None if exit_code == Some(0) => {
            let response_text = if stdout_text.trim().is_empty() {
                "(no output)".to_string()
            } else {
                stdout_text.trim_end().to_string()
            };
            {
                let mut map = state.terminal.agents.write().await;
                if let Some(term) = map.get_mut(&agent_id) {
                    if stdout_text.trim().is_empty() {
                        term.append_line("(no output)", OutputType::System);
                    }
                    term.set_status(AgentStatus::Idle);
                }
            }
            state
                .command_store
                .set_completed(&command_id, response_text.clone(), Some(elapsed))
                .await;
            append_to_conversation(
                state,
                &conversation_id,
                "assistant",
                &response_text,
                None,
                Some(&command_id),
            )
            .await;
            state
                .conversations
                .set_latest_command(&conversation_id, None);
            // 清指针后补广播（同 fail_command）：前端据此解除 busy。
            emit(
                state,
                "conversations-changed",
                serde_json::json!({ "id": conversation_id }),
            );
        }
        None => {
            let err_line = format!("Exit code: {}", exit_code.unwrap_or(-1));
            let message = if stderr_text.trim().is_empty() {
                err_line.clone()
            } else {
                format!("{err_line}\n{}", stderr_text.trim())
            };
            {
                let mut map = state.terminal.agents.write().await;
                if let Some(term) = map.get_mut(&agent_id) {
                    term.append_line(&err_line, OutputType::Error);
                    if !stderr_text.trim().is_empty() {
                        term.append_line(stderr_text.trim(), OutputType::Error);
                    }
                    term.set_status(AgentStatus::Idle);
                }
            }
            state
                .command_store
                .set_failed(
                    &command_id,
                    message.clone(),
                    Some("process_exited".to_string()),
                    Some(elapsed),
                )
                .await;
            append_to_conversation(
                state,
                &conversation_id,
                "error",
                &message,
                None,
                Some(&command_id),
            )
            .await;
            state
                .conversations
                .set_latest_command(&conversation_id, None);
            emit(
                state,
                "conversations-changed",
                serde_json::json!({ "id": conversation_id }),
            );
        }
    }

    emit(state, "terminal-updated", serde_json::json!({}));
}

/// 测试专用确定性屏障（仅 `#[cfg(test)]`）：让「竞态窗口」测试可重复，
/// 不依赖线程调度的运气。生产构建中本模块不存在。
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};

    /// 可在执行闭包里注入的屏障点。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub(crate) enum HookPoint {
        /// spawn 成功之后、register 之前（「spawn 与 register 之间取消」竞态）。
        BeforeRegister,
    }

    type Hook = Arc<dyn Fn() + Send + Sync + 'static>;
    static HOOKS: OnceLock<Mutex<HashMap<(String, u8), Hook>>> = OnceLock::new();

    fn key(command_id: &str, point: HookPoint) -> (String, u8) {
        let p = match point {
            HookPoint::BeforeRegister => 0u8,
        };
        (command_id.to_string(), p)
    }

    fn map() -> &'static Mutex<HashMap<(String, u8), Hook>> {
        HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// 为某条命令的某个屏障点安装钩子（先 unset 语义由覆盖保证）。
    pub(crate) fn set(command_id: &str, point: HookPoint, hook: impl Fn() + Send + Sync + 'static) {
        map()
            .lock()
            .expect("hooks poisoned")
            .insert(key(command_id, point), Arc::new(hook));
    }

    /// 清除该命令的所有钩子（测试清理；防跨用例污染）。
    pub(crate) fn clear(command_id: &str) {
        map()
            .lock()
            .expect("hooks poisoned")
            .retain(|(id, _), _| id != command_id);
    }

    /// 调用挂钩（先克隆再解锁 —— 钩子内部可阻塞等待测试线程放行，不会持有表锁）。
    pub(crate) fn invoke(command_id: &str, point: HookPoint) {
        let hook = {
            map()
                .lock()
                .expect("hooks poisoned")
                .get(&key(command_id, point))
                .cloned()
        };
        if let Some(hook) = hook {
            hook();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::time::{Duration, Instant};

    /// 合成洪水读取器：每次 read 产出至多 `chunk` 字节 'a'，总计 `remaining`。
    struct FloodReader {
        remaining: usize,
        chunk: usize,
    }

    impl Read for FloodReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.remaining == 0 {
                return Ok(0);
            }
            let n = self.remaining.min(self.chunk).min(buf.len());
            for b in &mut buf[..n] {
                *b = b'a';
            }
            self.remaining -= n;
            Ok(n)
        }
    }

    /// 每次 read 至多返回 `step` 字节（用来在 UTF-8 字符中间切块）。
    struct LimitedReader {
        data: Vec<u8>,
        pos: usize,
        step: usize,
    }

    impl Read for LimitedReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            let n = self.step.min(self.data.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    // TC-CR-P1-01  ★ 有界通道：存储容量有**实际**上限（不是只截断最终字符串）。
    //              第 N+1 条必须被拒绝/阻塞 —— 证明队列不是无界的。
    #[test]
    fn proc_event_channel_capacity_is_actually_bounded() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<ProcEvent>(PROC_EVENT_CHANNEL_CAPACITY);
        assert_eq!(
            tx.max_capacity(),
            PROC_EVENT_CHANNEL_CAPACITY,
            "通道容量必须等于配置上界"
        );
        for _ in 0..PROC_EVENT_CHANNEL_CAPACITY {
            tx.try_send(ProcEvent::Out("x".into()))
                .expect("队列未满前应可入队");
        }
        assert_eq!(tx.capacity(), 0, "满了以后剩余容量必须为 0");
        assert!(
            tx.try_send(ProcEvent::Out("overflow".into())).is_err(),
            "第 N+1 条必须被拒绝（满时写线程会阻塞在 blocking_send）"
        );
    }

    // TC-CR-P1-02  ★ stdout 洪水 + 慢消费者：队列填满后生产线程被背压停住，
    //              已产生的字节数被容量上界约束（绝不是无界排队）。
    #[test]
    fn stdout_flood_backpressure_blocks_producer_within_capacity() {
        let (tx, rx) = tokio::sync::mpsc::channel::<ProcEvent>(PROC_EVENT_CHANNEL_CAPACITY);
        let probe = tx.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let reader = FloodReader {
            remaining: 64 * 1024 * 1024, // 远大于通道容量
            chunk: 4096,
        };
        let pump = std::thread::spawn(move || {
            pump_pipe(reader, tx, ProcEvent::Out);
            let _ = done_tx.send(());
        });

        // 等队列被填满：probe.capacity()==0 意味着再有事件必须阻塞。
        let deadline = Instant::now() + Duration::from_secs(5);
        while probe.capacity() != 0 {
            assert!(Instant::now() < deadline, "生产者应在 5s 内填满有界队列");
            std::thread::sleep(Duration::from_millis(1));
        }
        // 队列满、消费者未取时，生产者必须仍在阻塞（不会自行结束/无界堆积）。
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            done_rx.try_recv().is_err(),
            "生产者不应在队列满、消费者未取时自行结束"
        );
        assert_eq!(probe.capacity(), 0, "队列必须保持满（背压生效）");

        // 消费者退出 → 生产线程必须立刻被释放（blocking_send Err → 返回）。
        drop(probe);
        drop(rx);
        done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("消费者退出后生产线程不得永久阻塞");
        pump.join().expect("pump thread");
    }

    // TC-CR-P1-03  ★ stdout 洪水 + 慢消费者：全部字节完整送达（不丢不重），
    //              队列占用始终 ≤ 容量（有界 + 不丢数据）。
    #[test]
    fn stdout_flood_with_slow_consumer_delivers_everything() {
        let (bytes, max_queued) = flood_with_slow_consumer("stdout");
        assert_eq!(bytes, 2 * 1024 * 1024, "慢消费也必须完整收到全部输出");
        assert!(
            max_queued <= PROC_EVENT_CHANNEL_CAPACITY,
            "队列占用不得超过容量: {max_queued}"
        );
        assert!(
            max_queued >= PROC_EVENT_CHANNEL_CAPACITY / 2,
            "慢消费者下应观察到明显排队（证明真的在走有界队列）: {max_queued}"
        );
    }

    // TC-CR-P1-04  ★ stderr 洪水 + 慢消费者：同一有界路径（Err 包装）。
    #[test]
    fn stderr_flood_with_slow_consumer_delivers_everything() {
        let (bytes, max_queued) = flood_with_slow_consumer("stderr");
        assert_eq!(bytes, 2 * 1024 * 1024);
        assert!(max_queued <= PROC_EVENT_CHANNEL_CAPACITY);
    }

    /// 公共：单流洪水 + 慢消费者。返回 (收到字节, 观测到的最大排队条数)。
    fn flood_with_slow_consumer(stream: &str) -> (usize, usize) {
        const TOTAL: usize = 2 * 1024 * 1024;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProcEvent>(PROC_EVENT_CHANNEL_CAPACITY);
        let mut probe = Some(tx.clone());
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let is_err = stream == "stderr";
        let pump = std::thread::spawn(move || {
            let reader = FloodReader {
                remaining: TOTAL,
                chunk: 4096,
            };
            if is_err {
                pump_pipe(reader, tx, ProcEvent::Err);
            } else {
                pump_pipe(reader, tx, ProcEvent::Out);
            }
            let _ = done_tx.send(());
        });

        let mut bytes = 0usize;
        let mut max_queued = 0usize;
        let mut pump_done = false;
        loop {
            if let Some(p) = &probe {
                let q = PROC_EVENT_CHANNEL_CAPACITY.saturating_sub(p.capacity());
                if q > max_queued {
                    max_queued = q;
                }
            }
            match rx.blocking_recv() {
                Some(ev) => {
                    match ev {
                        ProcEvent::Out(s) | ProcEvent::Err(s) => bytes += s.len(),
                        _ => {}
                    }
                    // 慢消费者：每事件睡 200µs（512 块 → 约 0.1s）
                    std::thread::sleep(Duration::from_micros(200));
                }
                None => break,
            }
            if !pump_done && done_rx.try_recv().is_ok() {
                pump_done = true;
                // 生产者已结束 → 丢弃 probe，通道才能在排空后关闭。
                probe = None;
            }
        }
        pump.join().expect("pump thread");
        (bytes, max_queued)
    }

    // TC-CR-P1-05  ★ stdout + stderr 同时高频输出（两条独立读线程共享同一有界
    //              通道，慢消费者）——不阻塞彼此、不死锁、双方数据完整送达。
    #[test]
    fn stdout_and_stderr_concurrently_flood_without_deadlock() {
        const TOTAL: usize = 1024 * 1024;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProcEvent>(PROC_EVENT_CHANNEL_CAPACITY);
        let mut probe = Some(tx.clone());
        let (done_tx, done_rx) = std::sync::mpsc::channel::<&'static str>();
        let tx_out = tx.clone();
        let done_out = done_tx.clone();
        let h_out = std::thread::spawn(move || {
            let r = FloodReader {
                remaining: TOTAL,
                chunk: 4096,
            };
            pump_pipe(r, tx_out, ProcEvent::Out);
            let _ = done_out.send("out");
        });
        let tx_err = tx.clone();
        let done_err = done_tx.clone();
        let h_err = std::thread::spawn(move || {
            let r = FloodReader {
                remaining: TOTAL,
                chunk: 4096,
            };
            pump_pipe(r, tx_err, ProcEvent::Err);
            let _ = done_err.send("err");
        });
        drop(tx);
        drop(done_tx);

        let mut out_bytes = 0usize;
        let mut err_bytes = 0usize;
        let mut done = 0usize;
        loop {
            match rx.blocking_recv() {
                Some(ProcEvent::Out(s)) => {
                    out_bytes += s.len();
                    std::thread::sleep(Duration::from_micros(150));
                }
                Some(ProcEvent::Err(s)) => {
                    err_bytes += s.len();
                    std::thread::sleep(Duration::from_micros(150));
                }
                Some(_) => {}
                None => break,
            }
            while done_rx.try_recv().is_ok() {
                done += 1;
            }
            if done == 2 && probe.is_some() {
                // 两个生产者都结束 → 丢弃 probe，排空后通道关闭。
                probe = None;
            }
        }
        h_out.join().expect("stdout pump");
        h_err.join().expect("stderr pump");
        assert_eq!(out_bytes, TOTAL, "stdout 必须完整送达");
        assert_eq!(err_bytes, TOTAL, "stderr 必须完整送达");
    }

    // TC-CR-P1-06  ★ 累积上限：超过 4 MiB 后停止增长；截断按字符边界（UTF-8 合法）。
    #[test]
    fn accumulator_caps_at_four_mib_and_stops_growing() {
        let mut acc = String::new();
        let mut truncated = false;
        let chunk = "a".repeat(64 * 1024);
        for _ in 0..200 {
            accumulate_capped(&mut acc, &mut truncated, &chunk);
        }
        assert!(truncated);
        assert_eq!(
            acc.len(),
            MAX_STREAM_ACCUM_BYTES,
            "累积必须被精确截到 4 MiB 上界"
        );
        let before = acc.len();
        accumulate_capped(&mut acc, &mut truncated, &"b".repeat(1024));
        assert_eq!(acc.len(), before, "超限后不得继续增长");

        // 多字节字符：截断点必须回退到字符边界（仍是合法 UTF-8）
        let mut acc2 = String::new();
        let mut tr2 = false;
        let cjk = "中".repeat(40_000); // 120 KB
        for _ in 0..80 {
            accumulate_capped(&mut acc2, &mut tr2, &cjk);
        }
        assert!(tr2);
        assert!(acc2.len() <= MAX_STREAM_ACCUM_BYTES);
        assert!(
            std::str::from_utf8(acc2.as_bytes()).is_ok(),
            "截断不得破坏 UTF-8"
        );
    }

    // TC-CR-P1-07  ★ 超长无换行输出：行缓冲必须有界（强制切行，不无界增长）。
    #[test]
    fn line_buffer_stays_bounded_on_newline_free_output() {
        let max_line = crate::services::terminal_state::TERMINAL_LINE_MAX_BYTES;
        let mut buf = String::new();
        let chunk = "c".repeat(4096);
        let mut lines = 0usize;
        let mut max_buf = 0usize;
        for _ in 0..400 {
            // 1.6 MiB 完全无换行
            let out = take_complete_lines(&mut buf, &chunk);
            lines += out.len();
            max_buf = max_buf.max(buf.len());
        }
        assert!(
            max_buf <= max_line + 4096 + 8,
            "line_buf 必须有界（≤ 单行上限 + 一个读块），实际 {max_buf}"
        );
        assert!(lines >= 1, "超长无换行数据应被强制切行交给终端管线");
        // 末尾残留也必须有界
        assert!(buf.len() <= max_line + 4096 + 8);
    }

    // TC-CR-P1-08  UTF-8 字符被读块边界切半：拼接后的输出必须完整（无 U+FFFD）。
    #[test]
    fn utf8_split_across_reads_is_preserved() {
        let original = "中A😀B—end";
        let data = original.as_bytes().to_vec();
        // 每次 read 只给 1 字节 → 每个多字节字符都被切碎
        let reader = LimitedReader {
            data,
            pos: 0,
            step: 1,
        };
        let (tx, mut rx) = tokio::sync::mpsc::channel::<ProcEvent>(PROC_EVENT_CHANNEL_CAPACITY);
        let pump = std::thread::spawn(move || {
            pump_pipe(reader, tx, ProcEvent::Out);
        });
        let mut got = String::new();
        while let Some(ev) = rx.blocking_recv() {
            match ev {
                ProcEvent::Out(s) => got.push_str(&s),
                _ => panic!("unexpected event"),
            }
        }
        pump.join().unwrap();
        assert_eq!(got, original, "UTF-8 边界处理必须保留（不得出现替换字符）");
        assert!(!got.contains('\u{FFFD}'));
    }
}
