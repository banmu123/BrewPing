//! 产品化 TerminalScreen：vt100 屏幕状态快照（移植自 Phase 3 Spike，产品化加 serde）。
//!
//! 业务层（尤其 ReadyDetector/OpenCode Adapter）只依赖 ScreenSnapshot，
//! 不直接接触 PTY 原始字节 —— 防止把已清屏/重绘的历史文本误判为当前状态。

use std::num::NonZero;

/// 当前终端屏幕快照（面向前端的只读视图）。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenSnapshot {
    pub text: String,
    pub rows: u16,
    pub cols: u16,
    pub cursor_row: u16,
    pub cursor_col: u16,
    pub alternate_screen: bool,
    pub bracketed_paste: bool,
    pub hide_cursor: bool,
    /// 累计处理字节数（仅诊断，不参与就绪判定）。
    pub raw_bytes: u64,
}

/// 封装 vt100::Parser，增量消费 PTY 输出。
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

    pub fn process(&mut self, bytes: &[u8]) {
        self.raw_bytes = self.raw_bytes.saturating_add(bytes.len() as u64);
        self.parser.process(bytes);
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let r = NonZero::new(rows).unwrap_or(NonZero::new(24).unwrap());
        let c = NonZero::new(cols).unwrap_or(NonZero::new(80).unwrap());
        self.parser.screen_mut().set_size(r, c);
    }

    pub fn raw_bytes(&self) -> u64 {
        self.raw_bytes
    }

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
