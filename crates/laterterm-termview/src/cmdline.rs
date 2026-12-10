//! 命令行采集引擎：记录用户在终端里键入并按回车提交的命令行。
//!
//! # 命令文本的唯一来源是回显
//!
//! 命令文本取自**用户按回车那一刻，屏幕上从提示符末列起、到光标列与光标行
//! 回显末尾（最后一个非空白字符列 + 1）较大者之间的回显**。不止于光标列：
//! 光标移到命令中间（vi 普通模式 / 方向键移位）或 zsh-autosuggestions 的
//! 灰色建议未逐字确认时直接回车，光标之后已回显的字符实际会被 shell 执行，
//! 止于光标列会记下截断命令；代价是右侧提示符（zsh RPROMPT 等）非空白，
//! 会被一并计入，属声明过的边界。键入字节只用来区分回车 / 中断 / 其它键，
//! 并在一行的第一个键按下时记下起点（提示符末列 + 提示符原文）。不用键入
//! 字节重建命令：Tab 补全、↑ 召回、Ctrl+R 搜索、粘贴都会让「按键 → 最终
//! 命令」的映射失效；无回显的密码提示下光标不动，回车时取到的文本为空，
//! 密码连缓冲区都不进。
//!
//! # 锚点：光标相对行 + 提示符原文
//!
//! 行一律以光标为参照（[`GridProbe::row_above`]，0 = 光标行本身），不做任何
//! 绝对行号换算——alacritty 的回滚是带 zero 偏移的环形缓冲，打满后同一内容
//! 行的绝对行号每滚一次减 1，而淘汰计数不经公开 API 外泄。回车时从光标行
//! 向上成链，只有自身软换行（WRAPLINE）进入下一行的行才与下方相连；提示符
//! 原文逐格比对，Ctrl+L 重绘、异步输出把提示符挪行、上一条命令恰占满整行
//! 这些情况都能找回真正的提示符行，对不上即丢弃。
//!
//! 本模块只有纯逻辑，不依赖 GPUI；真实网格的读取由视图层的探针适配。

/// 一条命令最多跨多少网格行（软换行链的行数上限）。
pub const CMDLINE_MAX_ROWS: usize = 16;
/// 命令文本的字符数上限，超出不入史（与存储侧上限同值）。
pub const CMDLINE_MAX_CHARS: usize = 8_192;

/// 以光标为参照的一行网格内容，[`GridProbe::row_above`] 的返回值。
///
/// `cells` 按列升序，已跳过宽字符的占位列；带零宽字符（组合符号等）的格
/// 会以同一列号出现多次。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CmdlineRow {
    /// 实际字符及其所在列 `(列, 字符)`。
    pub cells: Vec<(usize, char)>,
    /// 网格总列数。
    pub columns: usize,
    /// 末列带 WRAPLINE：本行软换行进入下一行，下一行是它的续行。
    pub wrapped: bool,
}

/// 回车时采到的一条命令行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedCommand {
    /// 命令文本：提示符末列起、到光标列与光标行回显末尾较大者之间的回显，
    /// 已去除首尾空白。
    pub text: String,
    /// 起点所在位置左侧的提示符原文（一行的第一个键按下时读取）。
    pub prompt: String,
    /// 回车时是否处于备用屏。
    pub alt_screen: bool,
}

/// 采集引擎读取网格的契约。一律以光标为参照，不提供任何绝对行号。
pub trait GridProbe {
    /// 光标列与是否处于备用屏。
    fn cursor(&self) -> (usize, bool);
    /// 光标上方第 `up` 行（0 = 光标行本身）；越过历史顶返回 `None`。
    fn row_above(&self, up: usize) -> Option<CmdlineRow>;
    /// 是否有命令在运行中（宿主可选的附加抑制信号；无集成时恒为 false）。
    fn command_running(&self) -> bool;
}

/// 命令行采集状态机，每个终端视图各持一个。
///
/// 命令文本在回车那一刻从网格回显读取；布局变化（resize、滚动上限变化、
/// 终端重置）后经 [`invalidate`](Self::invalidate) 作废进行中的那一行。
#[derive(Debug, Default)]
pub struct CmdlineTracker {
    /// 进行中那一行的起点；`None` = 当前行不采。
    start: Option<LineStart>,
    /// 进行中的行在布局变化后不再采，直到回车或中断才恢复。
    tainted: bool,
}

/// 一行输入的起点：一行的第一个键按下时光标所在位置与其左侧原文。
#[derive(Debug, Clone, PartialEq, Eq)]
struct LineStart {
    /// 光标列（提示符末列）。
    col: usize,
    /// 光标左侧 `[0, col)` 的原文，逐格 `(列, 字符)`。
    prefix: Vec<(usize, char)>,
    /// 标起点时是否处于备用屏。
    alt_screen: bool,
}

/// 键入字节的三种形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputKind {
    /// 回车：整段就是 CR 或 LF。
    Submit,
    /// 中断：0x03（legacy Ctrl+C）或 `ESC[99;5u`（kitty 协商模式下的 Ctrl+C）。
    Interrupt,
    /// 其它任何键：普通文本、输入法整段提交、方向键、Tab、退格……一律不解释。
    Other,
}

/// kitty 协商模式（DISAMBIGUATE_ESC_CODES）下 Ctrl+C 的编码。
const KITTY_CTRL_C: &[u8] = b"\x1b[99;5u";

fn classify(bytes: &[u8]) -> InputKind {
    if bytes == b"\r" || bytes == b"\n" {
        InputKind::Submit
    } else if bytes == b"\x03" || bytes == KITTY_CTRL_C {
        InputKind::Interrupt
    } else {
        InputKind::Other
    }
}

impl CmdlineTracker {
    /// 布局变化（resize、滚动上限变化、终端重置）：行内容被重排，进行中的
    /// 那一行不再采，直到回车或 Ctrl+C 才恢复。
    ///
    /// 作废而不是「清掉起点后让下一个键重标」：折行命令的光标本来就可能在
    /// 另一个续行上，在那里重标会把命令片段记成提示符，产出残缺记录。
    pub fn invalidate(&mut self) {
        if self.start.take().is_some() {
            self.tainted = true;
        }
    }

    /// 宿主程序下发了整行（命令面板、工作流动作）：当前输入行视作已提交，
    /// 下一条键入重新标起点。
    pub fn note_external_submit(&mut self) {
        self.reset();
    }

    /// 粘贴或历史「填入」写入了一串文本（两者共用入口）。
    ///
    /// 不带换行：等同按下「其它键」——空行上即把起点标在提示符末列，随后
    /// 追加键入再回车能采到完整命令。含 CR/LF：会立即执行或进入续行，当前
    /// 输入行不再可靠，清状态（v1 不记多行粘贴）。
    pub fn note_pasted(&mut self, bytes: &[u8], probe: &dyn GridProbe) {
        if bytes.iter().any(|&byte| byte == b'\r' || byte == b'\n') {
            self.reset();
            return;
        }
        self.note_other_key(probe);
    }

    /// 用户键入已成功写入会话。回车时返回采到的命令行，其余键返回 `None`。
    ///
    /// 必须在写入成功后、且早于该输入的回显上屏之前调用：此刻的网格就是
    /// 「按键那一帧的屏幕」。注意这只保证无数据竞争（主线程持锁读）：先前
    /// 键入的回显可能仍在读线程到主线程的路上，此刻读网格会截断命令尾部——
    /// 该窗口由调用方（TerminalView）按回显在途计数先行放弃回车提交（宁漏
    /// 勿错），本引擎不感知批次。
    pub fn note_input(&mut self, bytes: &[u8], probe: &dyn GridProbe) -> Option<CapturedCommand> {
        match classify(bytes) {
            InputKind::Submit => self.submit(probe),
            InputKind::Interrupt => {
                self.reset();
                None
            }
            InputKind::Other => {
                self.note_other_key(probe);
                None
            }
        }
    }

    fn reset(&mut self) {
        self.start = None;
        self.tainted = false;
    }

    /// 回车：取走起点，按「光标相对行 + 提示符原文」拼出命令文本。
    fn submit(&mut self, probe: &dyn GridProbe) -> Option<CapturedCommand> {
        // 没有起点 = 空行回车，不记；无论有无起点，这一行都已结束，tainted 复位。
        let start = self.start.take();
        self.tainted = false;
        let start = start?;

        let (cursor_col, alt_screen) = probe.cursor();
        if probe.command_running() || alt_screen != start.alt_screen {
            return None;
        }
        assemble(probe, cursor_col, &start)
    }

    /// 回车与中断之外的任何键：必要时标记起点。
    fn note_other_key(&mut self, probe: &dyn GridProbe) {
        let (col, alt_screen) = probe.cursor();
        // 行中途切屏（主屏 ↔ 备用屏）：起点的行列与原文都换了参照系，作废。
        if self
            .start
            .as_ref()
            .is_some_and(|start| start.alt_screen != alt_screen)
        {
            self.start = None;
        }
        // 布局变化后作废的那一行不再采，直到回车或中断。
        if self.tainted {
            return;
        }
        // 只在一行的第一个键标起点；命令运行中（附加抑制）不标。
        if self.start.is_none() && !probe.command_running() {
            self.start = read_start(probe, col, alt_screen);
        }
    }
}

/// 读光标行 `[0, col)` 作为提示符原文；读不到光标行则不标起点。
fn read_start(probe: &dyn GridProbe, col: usize, alt_screen: bool) -> Option<LineStart> {
    let row = probe.row_above(0)?;
    Some(LineStart {
        col,
        prefix: row
            .cells
            .into_iter()
            .filter(|&(column, _)| column < col)
            .collect(),
        alt_screen,
    })
}

/// 以光标行为基准向上成链，找出提示符行并拼出命令文本。
fn assemble(
    probe: &dyn GridProbe,
    cursor_col: usize,
    start: &LineStart,
) -> Option<CapturedCommand> {
    if start.prefix.is_empty() {
        // 起点在行首、前面什么都没有：没有原文可用来辨认上一行，只认光标行；
        // 且它必须是逻辑行的开头——上方一行若软换行进来，光标行只是续行，丢弃。
        let cursor_row = probe.row_above(0)?;
        if probe.row_above(1).is_some_and(|above| above.wrapped) {
            return None;
        }
        return finish(
            cells_in(&cursor_row, 0, echo_end(&cursor_row, 0, cursor_col)),
            start,
        );
    }

    // 自光标行向上成链：下标 0 恒为光标行；其上只有自身软换行进入下一行
    // （wrapped）的行才与下方相连，碰到断行或历史顶即停，至多 CMDLINE_MAX_ROWS 行。
    let mut chain: Vec<CmdlineRow> = Vec::with_capacity(CMDLINE_MAX_ROWS);
    for up in 0..CMDLINE_MAX_ROWS {
        let row = probe.row_above(up)?;
        if up > 0 && !row.wrapped {
            break;
        }
        if has_prefix(&row, start) {
            // 取到离光标最近的候选（链下标最小）。
            if up == 0 {
                // 候选就是光标行：提示符与命令同行，取 [起点列, 光标列/回显末尾
                // 较大者)。光标列小于起点列 = 光标退回了提示符里，丢弃。
                if cursor_col < start.col {
                    return None;
                }
                return finish(
                    cells_in(&row, start.col, echo_end(&row, start.col, cursor_col)),
                    start,
                );
            }
            // 候选行 [起点列, 行尾) + 中间各行整行（自上而下）+ 光标行
            // [0, 光标列/回显末尾较大者)。
            let text = cells_in(&row, start.col, usize::MAX)
                .chain(chain[1..].iter().rev().flat_map(full_row))
                .chain(cells_in(&chain[0], 0, echo_end(&chain[0], 0, cursor_col)));
            return finish(text, start);
        }
        chain.push(row);
    }
    // 链上没有与提示符原文逐格相同的行：提示符已被改写，丢弃。
    None
}

/// 行内列号落在 `[from, to)` 内的字符；`to` 取 [`usize::MAX`] 即到行尾。
fn cells_in(row: &CmdlineRow, from: usize, to: usize) -> impl Iterator<Item = char> {
    row.cells
        .iter()
        .filter_map(move |&(column, ch)| (from..to).contains(&column).then_some(ch))
}

/// 光标行的取文终点：回显末尾（最后一个非空白字符列 + 1）与 `cursor_col`
/// 的较大者，且不早于段首 `from`。
///
/// 止于光标列会把两类「已回显且实际会执行」的字符丢掉：光标移到命令中间
/// （vi 普通模式 / 方向键移位）后直接回车，shell 执行整行；zsh-autosuggestions
/// 的灰色建议在回车时默认整行接受。取到回显末尾才与实际执行一致。已知代价：
/// 右侧提示符（zsh RPROMPT、fish right prompt）非空白，会被一并计入——
/// 属声明过的边界，宿主文档如实声明。段内全是空白时终点即
/// `from.max(cursor_col)`，光标之前的行尾空白由 [`finish`] 的 trim 收掉。
fn echo_end(row: &CmdlineRow, from: usize, cursor_col: usize) -> usize {
    let mut end = from.max(cursor_col);
    // cells 按列升序（零宽字符同列重复），自尾向前找最后一个非空白格即可；
    // 段首之前的格属于提示符，不参与。
    for &(column, ch) in row.cells.iter().rev() {
        if column < from {
            break;
        }
        if ch != ' ' {
            end = end.max(column + 1);
            break;
        }
    }
    end
}

fn full_row(row: &CmdlineRow) -> impl Iterator<Item = char> {
    row.cells.iter().map(|&(_, ch)| ch)
}

/// 行的 `[0, 起点列)` 是否与提示符原文逐格相同。
fn has_prefix(row: &CmdlineRow, start: &LineStart) -> bool {
    row.cells
        .iter()
        .filter(|&&(column, _)| column < start.col)
        .eq(start.prefix.iter())
}

/// 去首尾空白后判空、限长，产出 [`CapturedCommand`]。
fn finish(text: impl IntoIterator<Item = char>, start: &LineStart) -> Option<CapturedCommand> {
    let text: String = text.into_iter().collect();
    let text = text.trim();
    if text.is_empty() || text.chars().count() > CMDLINE_MAX_CHARS {
        return None;
    }
    Some(CapturedCommand {
        text: text.to_owned(),
        prompt: start.prefix.iter().map(|&(_, ch)| ch).collect(),
        alt_screen: start.alt_screen,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        CMDLINE_MAX_CHARS, CMDLINE_MAX_ROWS, CapturedCommand, CmdlineRow, CmdlineTracker, GridProbe,
    };

    /// 测试替身网格：`rows[0]` 是光标行，下标越大越靠上（与 `row_above(up)`
    /// 同向）。`(行文本, 是否软换行)`。
    struct FakeGrid {
        rows: Vec<(String, bool)>,
        columns: usize,
        cursor_col: usize,
        alt: bool,
        running: bool,
        /// 缓冲容量（屏幕 + 回滚）；`scroll` 超出即淘汰最老的一行。
        capacity: usize,
        /// 被淘汰的行数（用来钉死「确实发生过淘汰」）。
        evicted: usize,
    }

    /// 若干不折行的文本行（下标 0 = 光标行，越大越靠上）。
    fn lines(texts: &[&str]) -> Vec<(String, bool)> {
        texts.iter().map(|&text| (text.to_owned(), false)).collect()
    }

    impl FakeGrid {
        /// 容量等于初始行数：缓冲已满，之后每次滚动都淘汰最老一行。
        fn new(columns: usize, rows: Vec<(String, bool)>) -> Self {
            let cursor_col = rows[0].0.chars().count();
            let capacity = rows.len();
            Self {
                rows,
                columns,
                cursor_col,
                alt: false,
                running: false,
                capacity,
                evicted: 0,
            }
        }

        /// 抬高缓冲容量：回滚未满，滚动只追加不淘汰。
        fn with_capacity(mut self, capacity: usize) -> Self {
            self.capacity = capacity;
            self
        }

        /// 模拟终端在光标处回显文本：写满一行即软换行（写满的那行标 wrapped、
        /// 底部追加新行并把光标移过去），与真实网格的滚动语义一致。
        fn echo(&mut self, text: &str) {
            for ch in text.chars() {
                if self.cursor_col >= self.columns {
                    let cursor_row = &mut self.rows[0];
                    let width = cursor_row.0.chars().count();
                    cursor_row
                        .0
                        .extend(std::iter::repeat_n(' ', self.columns - width));
                    cursor_row.1 = true;
                    self.scroll();
                }
                let row = &mut self.rows[0];
                let width = row.0.chars().count();
                row.0.extend(std::iter::repeat_n(
                    ' ',
                    self.cursor_col.saturating_sub(width),
                ));
                row.0.push(ch);
                self.cursor_col += 1;
            }
        }

        /// 底部追加新行并挤掉顶部行（容量未满时只追加）；光标移到新行行首。
        fn scroll(&mut self) {
            self.rows.insert(0, (String::new(), false));
            if self.rows.len() > self.capacity {
                self.rows.pop();
                self.evicted += 1;
            }
            self.cursor_col = 0;
        }

        /// 新提示符出现在新的一行（上一条命令已回车）。
        fn new_prompt(&mut self, prompt: &str) {
            self.rows.insert(0, (prompt.to_owned(), false));
            if self.rows.len() > self.capacity {
                self.rows.pop();
            }
            self.cursor_col = prompt.chars().count();
        }

        /// 按新列宽重排：先把软换行的续行拼回逻辑行，再按新列宽重新折行，
        /// wrapped 全部重置；光标落在最后一行的行尾。
        fn resize(&mut self, columns: usize) {
            let mut logical: Vec<String> = Vec::new();
            // 自顶向下（下标大 → 小）：上一行 wrapped 才与它下方的行相接。
            let mut joins_below = false;
            for (text, wrapped) in self.rows.iter().rev() {
                if joins_below && let Some(last) = logical.last_mut() {
                    last.push_str(text);
                } else {
                    logical.push(text.clone());
                }
                joins_below = *wrapped;
            }
            let mut rewrapped: Vec<(String, bool)> = Vec::new();
            for line in &logical {
                let chunks: Vec<String> = line
                    .chars()
                    .collect::<Vec<char>>()
                    .chunks(columns)
                    .map(|chunk| chunk.iter().collect())
                    .collect();
                let last = chunks.len().saturating_sub(1);
                for (index, mut chunk) in chunks.into_iter().enumerate() {
                    let wrapped = index < last;
                    if wrapped {
                        chunk.extend(std::iter::repeat_n(' ', columns - chunk.chars().count()));
                    }
                    rewrapped.push((chunk, wrapped));
                }
            }
            // 上面按自顶向下收集，翻转成下标 0 = 最底行。
            rewrapped.reverse();
            self.cursor_col = rewrapped[0].0.chars().count();
            self.rows = rewrapped;
            self.columns = columns;
        }
    }

    impl GridProbe for FakeGrid {
        fn cursor(&self) -> (usize, bool) {
            (self.cursor_col, self.alt)
        }

        fn row_above(&self, up: usize) -> Option<CmdlineRow> {
            let (text, wrapped) = self.rows.get(up)?;
            Some(CmdlineRow {
                cells: text.chars().enumerate().collect(),
                columns: self.columns,
                wrapped: *wrapped,
            })
        }

        fn command_running(&self) -> bool {
            self.running
        }
    }

    const ENTER: &[u8] = b"\r";
    const LEGACY_CTRL_C: &[u8] = b"\x03";
    const KITTY_CTRL_C: &[u8] = b"\x1b[99;5u";

    fn captured(text: &str, prompt: &str, alt_screen: bool) -> CapturedCommand {
        CapturedCommand {
            text: text.to_owned(),
            prompt: prompt.to_owned(),
            alt_screen,
        }
    }

    fn repeat_a(count: usize) -> String {
        std::iter::repeat_n('a', count).collect()
    }

    #[test]
    fn scrollback_full_prompt_on_bottom_row_wraps_and_evicts() {
        // 20 列 ×（4 行屏幕 + 8 行回滚），缓冲已被上一条命令的输出填满。
        let mut rows = lines(&["$ "]);
        rows.extend((0..11).map(|index| (format!("output-{index:02}"), false)));
        let mut grid = FakeGrid::new(20, rows);
        let mut tracker = CmdlineTracker::default();

        assert_eq!(
            tracker.note_input(b"a", &grid),
            None,
            "首键落在底行的提示符上"
        );
        grid.echo(&repeat_a(100));
        assert_eq!(
            grid.evicted, 5,
            "提示符在底行：100 字符折 6 行，每次软换行都滚动并淘汰"
        );
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured(&repeat_a(100), "$ ", false)),
            "回滚已满时绝对行号会漂移，光标相对锚点不受影响"
        );
    }

    #[test]
    fn scrollback_not_full_prompt_wraps_without_eviction() {
        let mut grid = FakeGrid::new(20, lines(&["$ "])).with_capacity(64);
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"a", &grid), None);
        grid.echo(&repeat_a(100));
        assert_eq!(grid.evicted, 0, "回滚未满：滚动不淘汰");
        assert_eq!(grid.rows.len(), 6, "100 字符折成 6 行");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured(&repeat_a(100), "$ ", false))
        );
    }

    #[test]
    fn single_line_command_uses_echo_not_typed_bytes() {
        let mut grid = FakeGrid::new(40, lines(&["$ "]));
        let mut tracker = CmdlineTracker::default();
        // Tab 补全：键入的是 `l` + Tab，回显是补全后的完整命令。
        assert_eq!(tracker.note_input(b"l", &grid), None);
        assert_eq!(tracker.note_input(b"\t", &grid), None);
        grid.echo("ls -la");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("ls -la", "$ ", false))
        );
    }

    #[test]
    fn input_method_commit_is_captured_verbatim() {
        let mut grid = FakeGrid::new(40, lines(&["$ "]));
        let mut tracker = CmdlineTracker::default();
        // 输入法整段提交：首键即整段 UTF-8 文本。
        assert_eq!(tracker.note_input("echo 你好".as_bytes(), &grid), None);
        grid.echo("echo 你好");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("echo 你好", "$ ", false))
        );
    }

    #[test]
    fn prompt_redrawn_to_another_row_then_wraps() {
        // Ctrl+L：起点标下之后 shell 清屏重绘，提示符挪到新的一行，随后长命令折行。
        let mut grid = FakeGrid::new(20, lines(&["$ "])).with_capacity(6);
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"a", &grid), None);
        // 重绘：提示符连同已键入的字符出现在新行，上方只剩回滚里的旧行。
        grid.rows = vec![("$ a".to_owned(), false), ("old-1".to_owned(), false)];
        grid.cursor_col = 3;
        grid.echo(&repeat_a(99));
        assert_eq!(grid.evicted, 1, "折行期间发生滚动，最老的行被淘汰");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured(&repeat_a(100), "$ ", false)),
            "提示符挪行后仍按原文找回"
        );
    }

    #[test]
    fn rewritten_prompt_is_dropped() {
        let mut grid = FakeGrid::new(40, lines(&["$ "]));
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"l", &grid), None);
        // 提示符原文被改写（如主题切换后重绘成 `% `）：起点对不上。
        grid.rows[0] = ("% ls -la".to_owned(), false);
        grid.cursor_col = 8;
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            None,
            "提示符被改写时宁可不记，也不能把提示符记进命令"
        );
    }

    #[test]
    fn previous_output_filled_the_row_exactly_takes_only_cursor_row() {
        // 上一条命令的输出恰占满整行（末列软换行），提示符落在紧接的下一行。
        let mut grid = FakeGrid::new(
            8,
            vec![("$ ".to_owned(), false), ("12345678".to_owned(), true)],
        );
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"l", &grid), None);
        grid.echo("ls -la");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("ls -la", "$ ", false)),
            "最近的候选是光标行，不向上并入上一条命令的输出"
        );
    }

    #[test]
    fn unwrapped_row_above_is_never_taken() {
        let mut grid = FakeGrid::new(20, lines(&["$ ", "$ echo hi"]));
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"l", &grid), None);
        // 起点所在的行被改写（光标行不再是候选）；上方一行虽以提示符原文开头，
        // 但没有软换行进光标行，不成链。
        grid.rows[0] = ("garbage!".to_owned(), false);
        grid.cursor_col = 8;
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            None,
            "上方一行未软换行进光标行，不得向上取"
        );
    }

    #[test]
    fn nearest_candidate_wins() {
        // 折行命令的续行恰好也以提示符原文开头：取离光标最近的候选（已知边界）。
        let mut grid = FakeGrid::new(6, lines(&["$ "])).with_capacity(16);
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"a", &grid), None);
        // 回显后自上而下：提示符行 `$ abcd`（软换行）、续行 `$ xyzw`（同样以
        // 提示符原文开头，且软换行）、光标行 `vu`。
        grid.echo("abcd$ xyzwvu");
        assert_eq!(grid.rows.len(), 3);
        assert_eq!(grid.rows[2].0, "$ abcd");
        assert_eq!(grid.rows[1].0, "$ xyzw");
        assert!(grid.rows[1].1);
        assert_eq!(grid.rows[0].0, "vu");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("xyzwvu", "$ ", false)),
            "两个候选并存时取离光标最近的一个（链下标最小）"
        );
    }

    #[test]
    fn empty_line_enter_is_skipped_and_start_cleared() {
        let mut grid = FakeGrid::new(20, lines(&["$ "]));
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(ENTER, &grid), None, "空行回车不记");
        assert_eq!(tracker.note_input(b"l", &grid), None);
        grid.echo("ls");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("ls", "$ ", false))
        );
        // 起点已被上一次回车取走：紧接着再回车不重复记。
        assert_eq!(tracker.note_input(ENTER, &grid), None, "回车后起点清空");
    }

    #[test]
    fn hidden_echo_input_is_never_captured() {
        // sudo / ssh 的密码提示：键入期间光标不动，屏幕上没有任何回显。
        let grid = FakeGrid::new(40, lines(&["[sudo] password for user: "]));
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"s", &grid), None);
        for byte in b"3cr3t!" {
            assert_eq!(tracker.note_input(&[*byte], &grid), None);
        }
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            None,
            "提示符末列到光标之间为空：密码连缓冲区都不进"
        );
    }

    #[test]
    fn ctrl_c_clears_start_in_both_encodings() {
        for interrupt in [LEGACY_CTRL_C, KITTY_CTRL_C] {
            let mut grid = FakeGrid::new(20, lines(&["$ "])).with_capacity(8);
            let mut tracker = CmdlineTracker::default();
            assert_eq!(tracker.note_input(b"l", &grid), None);
            assert_eq!(tracker.note_input(interrupt, &grid), None);
            grid.echo("s");
            assert_eq!(tracker.note_input(ENTER, &grid), None, "中断后起点已清");
            // 中断同样复位 tainted：下一行照常入史。
            assert_eq!(tracker.note_input(b"c", &grid), None);
            tracker.invalidate();
            assert_eq!(tracker.note_input(interrupt, &grid), None);
            grid.new_prompt("$ ");
            assert_eq!(tracker.note_input(b"ls", &grid), None);
            grid.echo("ls");
            assert_eq!(
                tracker.note_input(ENTER, &grid),
                Some(captured("ls", "$ ", false)),
                "中断后恢复采集"
            );
        }
    }

    #[test]
    fn running_command_suppresses_marking_and_capture() {
        let mut grid = FakeGrid::new(20, lines(&["$ "])).with_capacity(8);
        let mut tracker = CmdlineTracker::default();
        grid.running = true;
        assert_eq!(tracker.note_input(b"l", &grid), None, "命令运行中不标起点");
        grid.running = false;
        grid.echo("ls");
        assert_eq!(tracker.note_input(ENTER, &grid), None, "没有起点即不记");

        // 已标起点后进入运行态，回车也不记。
        grid.new_prompt("$ ");
        assert_eq!(tracker.note_input(b"p", &grid), None);
        grid.running = true;
        grid.echo("wd");
        assert_eq!(tracker.note_input(ENTER, &grid), None, "命令运行中回车不记");
    }

    #[test]
    fn switching_to_alt_screen_mid_line_drops_then_collects_there() {
        let mut grid = FakeGrid::new(20, lines(&["$ "])).with_capacity(8);
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"v", &grid), None);
        // 行中途进入备用屏（如前台程序接管屏幕）后直接回车：起点参照系已换，不记。
        grid.alt = true;
        assert_eq!(tracker.note_input(ENTER, &grid), None, "切屏后的回车不记");

        // 备用屏内照常采集：切屏后的第一个键在备用屏重新标起点，并带上 alt_screen。
        grid.new_prompt("$ ");
        assert_eq!(tracker.note_input(b":", &grid), None);
        grid.echo(":q");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured(":q", "$ ", true)),
            "备用屏内入史并交由宿主按 alt_screen 追加门控"
        );
    }

    #[test]
    fn oversized_command_is_dropped_at_both_limits() {
        // 折成 17 行（提示符行 + 16 行续行）：候选在链长上限之外。
        let mut grid = FakeGrid::new(20, lines(&["$ "])).with_capacity(64);
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"a", &grid), None);
        grid.echo(&repeat_a(18 + 16 * 20));
        assert_eq!(grid.rows.len(), 17);
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            None,
            "超过 {CMDLINE_MAX_ROWS} 行不记"
        );
        // 恰好 16 行（提示符行 + 15 行续行）可记。
        grid.new_prompt("$ ");
        assert_eq!(tracker.note_input(b"a", &grid), None);
        let fits = repeat_a(18 + 15 * 20);
        grid.echo(&fits);
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured(&fits, "$ ", false)),
            "恰好 {CMDLINE_MAX_ROWS} 行可记"
        );

        // 单行超过字符上限：不记；恰好 8192 字符：可记。
        let mut wide = FakeGrid::new(CMDLINE_MAX_CHARS + 40, lines(&["$ "]));
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"a", &wide), None);
        wide.echo(&repeat_a(CMDLINE_MAX_CHARS + 1));
        assert_eq!(
            tracker.note_input(ENTER, &wide),
            None,
            "超过 {CMDLINE_MAX_CHARS} 字符不记"
        );
        wide.new_prompt("$ ");
        assert_eq!(tracker.note_input(b"a", &wide), None);
        let fits = repeat_a(CMDLINE_MAX_CHARS);
        wide.echo(&fits);
        assert_eq!(
            tracker.note_input(ENTER, &wide),
            Some(captured(&fits, "$ ", false)),
            "恰好 {CMDLINE_MAX_CHARS} 字符可记"
        );
    }

    #[test]
    fn invalidated_line_is_skipped_and_next_line_recovers() {
        let mut grid = FakeGrid::new(20, lines(&["$ "])).with_capacity(16);
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"e", &grid), None);
        grid.echo("echo hello world foo");
        // 行中途 resize：折行被重排，视图层随后 invalidate。
        grid.resize(12);
        tracker.invalidate();
        assert_eq!(grid.rows.len(), 2, "按新列宽重新折行");
        assert_eq!(
            tracker.note_input(b"!", &grid),
            None,
            "作废的行上继续键入不重标"
        );
        grid.echo("!");
        assert_eq!(tracker.note_input(ENTER, &grid), None, "布局变化后回车不记");
        // 下一行：起点重新标在提示符末列，正常入史。
        grid.new_prompt("$ ");
        assert_eq!(tracker.note_input(b"p", &grid), None);
        grid.echo("pwd");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("pwd", "$ ", false))
        );
    }

    #[test]
    fn paste_with_newline_clears_state() {
        let mut grid = FakeGrid::new(20, lines(&["$ "])).with_capacity(8);
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"l", &grid), None);
        grid.echo("l");
        // 「一行命令 + 尾回车」的粘贴会立即执行：引擎先于写入得知，当前输入行
        // 已不可靠，起点清空。
        tracker.note_pasted(b"s -la\n", &grid);
        grid.echo("s -la");
        assert_eq!(tracker.note_input(ENTER, &grid), None, "带换行粘贴 v1 不记");
        // 清状态同时复位 tainted：下一行照常入史。
        grid.new_prompt("$ ");
        assert_eq!(tracker.note_input(b"c", &grid), None);
        tracker.invalidate();
        tracker.note_pasted(b"echo done\n", &grid);
        grid.new_prompt("$ ");
        assert_eq!(tracker.note_input(b"cd", &grid), None);
        grid.echo("cd /tmp");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("cd /tmp", "$ ", false))
        );
    }

    #[test]
    fn empty_prefix_on_continuation_row_is_dropped() {
        // 起点在行首（prefix 为空）而光标行是上一行的软换行续行：只认光标行，
        // 且上方一行带 wrapped 即丢弃。
        let mut grid = FakeGrid::new(
            20,
            vec![
                (String::new(), false),
                ("$ xxxxxxxxxxxxxxxx".to_owned(), true),
            ],
        );
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"l", &grid), None);
        grid.echo("ls");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            None,
            "光标行是续行，起点不在逻辑行开头"
        );

        // 上方一行不折行进来：光标行就是逻辑行的开头，可记（提示符为空，交宿主门控）。
        let mut grid = FakeGrid::new(
            20,
            vec![(String::new(), false), ("previous line".to_owned(), false)],
        );
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"l", &grid), None);
        grid.echo("ls");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("ls", "", false))
        );
    }

    #[test]
    fn paste_without_newline_then_typing_captures_full_text() {
        // 历史「填入」与粘贴共用入口：不带换行 → 空行上把起点标在提示符末列。
        let mut grid = FakeGrid::new(20, lines(&["$ "]));
        let mut tracker = CmdlineTracker::default();
        tracker.note_pasted(b"ls -la", &grid);
        grid.echo("ls -la");
        assert_eq!(tracker.note_input(b" | wc", &grid), None);
        grid.echo(" | wc");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("ls -la | wc", "$ ", false)),
            "填入后追加键入再回车 = 完整命令"
        );
    }

    #[test]
    fn cursor_retreated_into_prompt_is_dropped() {
        // Ctrl+A / Home 把光标退回提示符里再回车：取不到 [起点列, 光标列)。
        let mut grid = FakeGrid::new(20, lines(&["$ "]));
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"l", &grid), None);
        grid.echo("ls");
        grid.cursor_col = 0;
        assert_eq!(tracker.note_input(ENTER, &grid), None);
    }

    #[test]
    fn cursor_mid_line_enter_captures_full_echo() {
        // 方向键把光标移到命令中间再回车：bash/zsh/fish 都执行整行，
        // 光标之后的已回显字符必须照记，否则历史记下截断命令。
        let mut grid = FakeGrid::new(40, lines(&["$ "]));
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"e", &grid), None);
        grid.echo("echo hello world");
        // ← 把光标移到「world」之前（列 12）再回车。
        grid.cursor_col = 12;
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("echo hello world", "$ ", false)),
            "光标中位回车 = 执行整行，取到回显末尾而不是光标列"
        );
    }

    #[test]
    fn cursor_mid_line_on_wrapped_tail_captures_full_tail() {
        // 折行命令的续行上光标中位回车：光标行（链首）段同样取到回显末尾。
        // 8 列下首行 `$ a bbcc`（软换行）+ 续行 `cc`，逻辑命令 `a bbcccc`。
        let mut grid = FakeGrid::new(8, lines(&["$ "])).with_capacity(16);
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"a", &grid), None);
        grid.echo("a bbcccc");
        assert_eq!(grid.rows[1].0, "$ a bbcc", "提示符行写满后软换行");
        assert_eq!(grid.rows[0].0, "cc", "光标行是续行");
        // 光标移到续行中间（列 1）再回车。
        grid.cursor_col = 1;
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("a bbcccc", "$ ", false)),
            "续行上的光标中位回车也取到回显末尾"
        );
    }

    #[test]
    fn autosuggestion_tail_enter_captures_accepted_full_line() {
        // zsh-autosuggestions：灰色建议画在光标之后，回车默认整行接受执行，
        // 止于光标列会记下 `git st` 这类截断命令。
        let mut grid = FakeGrid::new(40, lines(&["$ "]));
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"g", &grid), None);
        // 键入 `git st`（回显 `$ git st`，光标停列 8），插件把建议尾巴
        // `us` 画在光标之后，光标不动。
        grid.echo("it st");
        grid.rows[0].0 = "$ git status".to_owned();
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("git status", "$ ", false)),
        );
    }

    #[test]
    fn right_prompt_tail_is_included_declared_boundary() {
        // 已知边界：右侧提示符（zsh RPROMPT / fish right prompt）非空白，
        // 会被一并计入该条命令——按回显末尾取文的既定代价，文档已声明。
        let mut grid = FakeGrid::new(40, lines(&["$ "]));
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"l", &grid), None);
        grid.echo("s");
        // RPROMPT 画在行尾右对齐，光标不动（仍停在命令末尾列 4）。
        let row = format!("$ ls{}git", " ".repeat(25));
        grid.rows[0].0 = row.clone();
        grid.cursor_col = 4;
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured(&row[2..], "$ ", false)),
            "右侧提示符按边界声明一并计入"
        );
    }

    #[test]
    fn external_submit_clears_start_and_resets_taint() {
        let mut grid = FakeGrid::new(20, lines(&["$ "])).with_capacity(8);
        let mut tracker = CmdlineTracker::default();
        assert_eq!(tracker.note_input(b"e", &grid), None);
        tracker.invalidate();
        // 命令面板下发整行：当前输入行视作已提交。
        tracker.note_external_submit();
        // 换了提示符（如目录变化）的新行：若起点未清，会因原文对不上而漏记。
        grid.new_prompt("/tmp $ ");
        assert_eq!(tracker.note_input(b"l", &grid), None);
        grid.echo("ls");
        assert_eq!(
            tracker.note_input(ENTER, &grid),
            Some(captured("ls", "/tmp $ ", false)),
            "外部整行提交后起点与 tainted 均已复位"
        );
    }
}
