//! TerminalScreen：维护经 ANSI/VT 解析的当前屏幕状态（独立 Spike，非产品代码）。
//!
//! 设计原则（Phase 2 结论）：业务层（尤其 ReadyDetector）**不得**依赖原始输出字节，
//! 只能依赖本模块产出的 ScreenSnapshot —— 因为 TUI 会清屏/重绘/覆盖，原始流里的
//! "Ask anything" 不代表当前屏幕仍等待输入。

use std::num::NonZero;

/// 当前终端屏幕的不可变快照。ReadyDetector 的唯一输入。
#[derive(Clone, Debug)]
pub struct ScreenSnapshot {
    /// vt100 解析后的可见屏幕文本（行序，行尾已去填充空格的语义由 contents 决定）。
    pub text: String,
    pub rows: u16,
    pub cols: u16,
    /// 光标位置（0-based: row, col）。
    pub cursor_row: u16,
    pub cursor_col: u16,
    /// 是否处于 alternate screen buffer（OpenCode OpenTUI 启动后为 true）。
    pub alternate_screen: bool,
    /// 是否启用 bracketed paste（OpenTUI 输入框为 true）。
    pub bracketed_paste: bool,
    /// 光标是否被隐藏（TUI 重绘瞬间会隐藏）。
    pub hide_cursor: bool,
    /// 累计处理的原始字节数（仅用于诊断，不参与就绪判定）。
    pub raw_bytes: u64,
}

impl ScreenSnapshot {
    /// 屏幕当前是否包含子串（大小写不敏感）。基于当前屏幕，不是历史输出。
    pub fn contains(&self, needle: &str) -> bool {
        self.text.to_lowercase().contains(&needle.to_lowercase())
    }

    /// 光标是否落在屏幕文本中的某一行（用于判断输入框光标可见）。
    pub fn cursor_visible_line_has(&self, needle: &str) -> bool {
        let line = self
            .text
            .lines()
            .nth(self.cursor_row as usize)
            .unwrap_or("");
        line.to_lowercase().contains(&needle.to_lowercase())
    }
}

/// 封装 vt100::Parser，增量消费 PTY 原始输出。
pub struct TerminalScreen {
    parser: vt100::Parser,
    raw_bytes: u64,
}

impl TerminalScreen {
    pub fn new(rows: u16, cols: u16) -> Self {
        let r = NonZero::new(rows).unwrap_or(NonZero::new(24).unwrap());
        let c = NonZero::new(cols).unwrap_or(NonZero::new(80).unwrap());
        Self {
            parser: vt100::Parser::new(r, c, 0),
            raw_bytes: 0,
        }
    }

    /// 增量喂入一个读取分块。不完整控制序列由 vt100 内部缓冲，下一块续上（Phase 2 已验证容忍度）。
    pub fn process(&mut self, bytes: &[u8]) {
        self.raw_bytes += bytes.len() as u64;
        self.parser.process(bytes);
    }

    /// 调整终端尺寸（vt100 会按新尺寸重新布局缓冲区）。
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let r = NonZero::new(rows).unwrap_or(NonZero::new(24).unwrap());
        let c = NonZero::new(cols).unwrap_or(NonZero::new(80).unwrap());
        self.parser.screen_mut().set_size(r, c);
    }

    /// 已处理的原始字节数（供增量泵送）。
    pub fn raw_bytes(&self) -> u64 {
        self.raw_bytes
    }

    /// 生成当前屏幕快照。
    pub fn snapshot(&self) -> ScreenSnapshot {
        let s = self.parser.screen();
        let (rows, cols) = s.size();
        let (cursor_row, cursor_col) = s.cursor_position();
        ScreenSnapshot {
            text: s.contents(),
            rows: rows.get(),
            cols: cols.get(),
            cursor_row,
            cursor_col,
            alternate_screen: s.alternate_screen(),
            bracketed_paste: s.bracketed_paste(),
            hide_cursor: s.hide_cursor(),
            raw_bytes: self.raw_bytes,
        }
    }
}
