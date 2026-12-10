//! 命令历史存储（纯逻辑）：JSONL 独立文件，不进 settings.toml，也不随 WebDAV 同步。
//!
//! - **位置**：状态目录下的 `history.jsonl`（[`history_path`]）。不进 settings.toml：
//!   它被 WebDAV 整份上传并按「远程胜」合并、每次设置改动整份重写、解析失败还会回
//!   默认值再被下次保存覆盖——本机的命令历史不该搭这趟车。也不放配置目录：那里被
//!   递归监听，每次落盘都会触发一次主线程重读设置与全部主题。
//! - **格式**：每行一个 JSON 对象，文件内旧→新。两种行——清空水位线
//!   `{"cleared_before":N}` 与条目 `{"text":..,"source":..,"ts":..}`。逐行解析，空行 /
//!   非法 JSON / 字段对不上的行丢弃并计数：文件损坏不崩，也不连坐整表。
//! - **去重与上限**：同 (来源, 文本) 只留最新一条；超过 [`MAX_HISTORY_ENTRIES`] 从最旧
//!   一端截掉。
//! - **权限**：Unix 下 0600——历史含用户敲过的命令行，按敏感数据对待。
//! - **写入**：整文件「tmp + rename」原子替换，进程中途被杀不会留下半截文件。
//! - **多实例**：应用无单实例保护，两个进程各持内存表整文件重写会互相吞条目。
//!   app 层落盘前比对文件戳，发现被别的进程写过就重读磁盘并 [`HistoryLog::merge`]
//!   取并集；清空靠水位线跨进程生效；单条删除只在删除它的进程内生效（合并时经
//!   `skip` 跳过墓碑）。
//!
//! 本模块所有 IO 只发生在调用方显式传入的路径上：默认路径只由 [`history_path`] 给出，
//! 何时读、写不写由 app 层决定，测试因此永不触碰用户真实目录。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// 历史条目上限：超出部分从最旧一端截掉。
pub const MAX_HISTORY_ENTRIES: usize = 10_000;
/// 单条命令的字符上限（按 Unicode 标量值计，`chars().count()`）。采集引擎回车拼文本
/// 时按同一上限丢弃，这里是入库前的第二道闸。
pub const MAX_COMMAND_CHARS: usize = 8_192;
/// 历史文件名，位于 [`crate::app_state_dir`]。
pub const HISTORY_FILE_NAME: &str = "history.jsonl";

/// 命令来源的种类。JSON 中为全小写（`local` / `ssh`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HistorySourceKind {
    /// 本地 shell 会话。
    Local,
    /// SSH 会话。
    Ssh,
}

/// 命令来源，同时是去重键的一半。不用 PaneId：它每次启动从 1 重数，跨重启无意义。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HistorySource {
    pub kind: HistorySourceKind,
    /// 本地为空串；SSH 为服务器条目名（`ServerEntry.name`）。
    pub name: String,
}

impl HistorySource {
    /// 本地来源。
    pub fn local() -> Self {
        Self {
            kind: HistorySourceKind::Local,
            name: String::new(),
        }
    }

    /// SSH 来源，`name` 为服务器条目名。
    pub fn ssh(name: impl Into<String>) -> Self {
        Self {
            kind: HistorySourceKind::Ssh,
            name: name.into(),
        }
    }

    /// 面板显示用的来源标签：「本地」或服务器条目名。
    pub fn label(&self) -> String {
        match self.kind {
            HistorySourceKind::Local => "本地".to_string(),
            HistorySourceKind::Ssh => self.name.clone(),
        }
    }
}

/// 一条历史：一次「用户键入并回车提交」的命令行。
///
/// `text` / `source` / `ts` 是落盘的必需字段，缺任一的行按坏行丢弃。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// 运行期句柄，只用于面板选中与删除；不落盘，载入/入库时由 [`HistoryLog`] 分配。
    #[serde(skip)]
    pub id: u64,
    /// 命令行原文（已 trim）。面板打码只影响显示，文件里始终是原文。
    pub text: String,
    pub source: HistorySource,
    /// 提交时刻，Unix 秒。
    pub ts: u64,
}

/// 文件里的一行。`untagged`：依次按水位线、条目尝试，都对不上即坏行。
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum HistoryLine {
    Clear {
        cleared_before: u64,
    },
    Entry {
        text: String,
        source: HistorySource,
        ts: u64,
    },
}

/// 内存中的历史表。`entries` 按 `ts` 降序（最新在前）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryLog {
    entries: Vec<HistoryEntry>,
    /// 下一个运行期 id。只增不减：清空/删除后不复用，面板的选中集不会串号。
    next_id: u64,
    /// 清空水位线：`ts` 不大于它的条目视为已清空，载入与合并时丢弃。
    /// 跨进程生效——别的进程下次合并磁盘时读到水位线，也会丢掉自己内存里的旧条目。
    ///
    /// 秒级精度：清空之后同一秒内新记的条目在下一次载入/合并时同样会被丢掉。
    pub cleared_before: u64,
}

impl HistoryLog {
    /// 全部条目，`ts` 降序。
    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    /// 条目数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否没有条目。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 记一条并返回是否有变化：trim 后为空、超过 [`MAX_COMMAND_CHARS`] 都拒绝。
    ///
    /// 同 (来源, 文本) 的旧条目删掉，再按新时间插入——重复执行的命令浮到最前。
    /// 插入位置 = 第一条 `ts` 不大于本条的条目之前：比本条新的留在上方，同秒的旧
    /// 条目排到本条之后，「最新在前」因此精确到键入次序。
    pub fn push(&mut self, text: &str, source: HistorySource, ts: u64) -> bool {
        let text = text.trim();
        if text.is_empty() || text.chars().count() > MAX_COMMAND_CHARS {
            return false;
        }
        self.entries
            .retain(|entry| !(entry.source == source && entry.text == text));
        let entry = HistoryEntry {
            id: self.next_id,
            text: text.to_string(),
            source,
            ts,
        };
        self.next_id += 1;
        let index = self.entries.partition_point(|entry| entry.ts > ts);
        self.entries.insert(index, entry);
        self.truncate();
        true
    }

    /// 按 id 删除，返回被删条目的 (来源, 文本) 键（按表内顺序），供调用方记墓碑：
    /// 单条删除只在删除它的进程内生效，合并磁盘时靠墓碑跳过，防止别的进程写回。
    /// 不存在的 id 忽略。
    pub fn remove(&mut self, ids: &[u64]) -> Vec<(HistorySource, String)> {
        let targets: HashSet<u64> = ids.iter().copied().collect();
        let mut removed = Vec::new();
        self.entries.retain(|entry| {
            if targets.contains(&entry.id) {
                removed.push((entry.source.clone(), entry.text.clone()));
                false
            } else {
                true
            }
        });
        removed
    }

    /// 清空：表清空，水位线抬到 `max(旧值, now)`（只升不降）。
    pub fn clear(&mut self, now: u64) {
        self.entries.clear();
        self.cleared_before = self.cleared_before.max(now);
    }

    /// 与磁盘上的表取并集，返回并入条数。
    ///
    /// - 水位线取两边最大；本表里 `ts` 不大于新水位线的条目随之丢掉（别的进程清空过）。
    /// - `disk` 里 `ts` 大于水位线、本表没有、且未被 `skip`（墓碑）命中的条目并入。
    ///   两边都有的保留本表那份（id 与时间不变）。
    /// - 排序规则同 [`push`](Self::push)（并入的条目视为后入库）；最后截尾。
    pub fn merge(&mut self, disk: &HistoryLog, skip: impl Fn(&HistoryEntry) -> bool) -> usize {
        self.cleared_before = self.cleared_before.max(disk.cleared_before);
        self.entries.retain(|entry| entry.ts > self.cleared_before);

        let mut seen: HashSet<(HistorySource, String)> = self
            .entries
            .iter()
            .map(|entry| (entry.source.clone(), entry.text.clone()))
            .collect();
        let mut added = Vec::new();
        for entry in &disk.entries {
            if entry.ts <= self.cleared_before || skip(entry) {
                continue;
            }
            if !seen.insert((entry.source.clone(), entry.text.clone())) {
                continue;
            }
            let mut merged = entry.clone();
            merged.id = self.next_id;
            self.next_id += 1;
            added.push(merged);
        }
        let merged = added.len();
        // 并入的条目排在本表同秒条目之前（见 push 的排序规则），稳定排序保持各组内次序。
        added.append(&mut self.entries);
        self.entries = added;
        self.entries.sort_by(|a, b| b.ts.cmp(&a.ts));
        self.truncate();
        merged
    }

    /// 解析 JSONL 文本，返回 (历史表, 丢弃行数)。空行、非法 JSON、两种行都对不上的
    /// 行都计入丢弃数；多条水位线取最大值；`ts` 不大于水位线的条目丢弃；同
    /// (来源, 文本) 重复的行只留最新一条；最后截尾并分配运行期 id。
    ///
    /// 文件内旧→新，同一秒内后写入的即后键入的：先整体反转再稳定排序，读回的次序
    /// 与逐条 [`push`](Self::push) 一致。
    pub fn parse_jsonl(text: &str) -> (Self, usize) {
        let mut cleared_before = 0;
        let mut entries = Vec::new();
        let mut skipped = 0;
        for line in text.lines() {
            match serde_json::from_str::<HistoryLine>(line.trim()) {
                Ok(HistoryLine::Clear {
                    cleared_before: mark,
                }) => cleared_before = cleared_before.max(mark),
                Ok(HistoryLine::Entry { text, source, ts }) => entries.push(HistoryEntry {
                    id: 0,
                    text,
                    source,
                    ts,
                }),
                Err(_) => skipped += 1,
            }
        }
        entries.retain(|entry| entry.ts > cleared_before);
        entries.reverse();
        entries.sort_by(|a, b| b.ts.cmp(&a.ts));

        let mut seen: HashSet<(HistorySource, String)> = HashSet::new();
        entries.retain(|entry| seen.insert((entry.source.clone(), entry.text.clone())));
        entries.truncate(MAX_HISTORY_ENTRIES);
        let next_id = entries.len() as u64;
        for (index, entry) in entries.iter_mut().enumerate() {
            entry.id = index as u64;
        }
        (
            Self {
                entries,
                next_id,
                cleared_before,
            },
            skipped,
        )
    }

    /// 序列化为文件正文：`cleared_before > 0` 时首行是水位线，其后条目旧→新，每行
    /// 一个 JSON 对象并以换行结尾。空表且无水位线时是空串。
    pub fn to_jsonl(&self) -> String {
        let mut out = String::new();
        // 写入目标是内存 String，类型又全是 derive 出来的：序列化失败实际不可达。
        // 真出现也只会在测试里炸出来——落盘路径走 write_jsonl 的 Result，不 panic。
        self.write_jsonl(&mut out)
            .expect("序列化历史失败：写入内存不应出错");
        out
    }

    /// [`to_jsonl`](Self::to_jsonl) 的可失败版本，落盘路径用它：序列化出错时整次
    /// 写入作废，不用半截正文覆盖旧文件。
    fn write_jsonl(&self, out: &mut String) -> Result<()> {
        if self.cleared_before > 0 {
            write_line(
                out,
                &HistoryLine::Clear {
                    cleared_before: self.cleared_before,
                },
            )?;
        }
        for entry in self.entries.iter().rev() {
            write_line(out, entry)?;
        }
        Ok(())
    }

    /// 从指定路径读，返回 (历史表, 丢弃行数)。
    ///
    /// - 文件不存在 = 空表（首次运行）。
    /// - 其它 IO 错误向上抛，由调用方决定——app 层据此「本次运行不写盘」，绝不用只含
    ///   新命令的内存表覆盖读不出来的文件。
    /// - 内容问题不抛错：按字节读入，非法 UTF-8 以 U+FFFD 替换，影响只落在坏字节所在
    ///   的那一行——落在字符串里则该条保留（带替换字符），否则该行按坏行丢弃。
    ///
    /// Unix 下发现主文件权限比 0600 宽（如从别处拷来）则 best-effort 收紧，失败不影响读取。
    pub fn load_from(path: &Path) -> Result<(Self, usize)> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Self::default(), 0));
            }
            Err(error) => {
                return Err(error).with_context(|| format!("读取历史文件失败: {}", path.display()));
            }
        };
        #[cfg(unix)]
        tighten_to_private(path);
        let text = String::from_utf8_lossy(&bytes);
        Ok(Self::parse_jsonl(&text))
    }

    /// 整文件原子写入：先把正文写进 `path` 的临时文件（扩展名换成 `.jsonl.tmp`，
    /// 权限 0600）再 rename 覆盖，父目录不存在时自动创建。任一步失败都不留 tmp。
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建历史文件目录失败: {}", parent.display()))?;
        }
        let tmp = path.with_extension("jsonl.tmp");
        let result = self.replace_with(&tmp, path);
        // 失败时清掉 tmp：不残留半截文件，也不给下次写入留下一个宽权限的旧 tmp。
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn replace_with(&self, tmp: &Path, path: &Path) -> Result<()> {
        let mut body = String::new();
        self.write_jsonl(&mut body).context("序列化历史文件失败")?;
        write_private_file(tmp, &body)
            .with_context(|| format!("写入历史文件失败: {}", tmp.display()))?;
        // 沿用 Settings::save_to 的先例：Windows 上先移除旧文件再改名。
        #[cfg(target_os = "windows")]
        if path.exists() {
            std::fs::remove_file(path)
                .with_context(|| format!("移除旧历史文件失败: {}", path.display()))?;
        }
        std::fs::rename(tmp, path)
            .with_context(|| format!("替换历史文件失败: {}", path.display()))?;
        Ok(())
    }

    fn truncate(&mut self) {
        self.entries.truncate(MAX_HISTORY_ENTRIES);
    }
}

fn write_line(out: &mut String, value: &impl Serialize) -> Result<()> {
    let line = serde_json::to_string(value).context("序列化历史条目失败")?;
    out.push_str(&line);
    out.push('\n');
    Ok(())
}

/// 创建/截断写入并保证 Unix 权限为 0600。
///
/// `mode(0o600)` 只在创建时生效：tmp 若是上次写入中途失败残留的、或被改成宽权限的
/// 既有文件，`truncate` 写入不会收紧权限，所以写完后还要显式 `set_permissions`。
fn write_private_file(path: &Path, body: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // 0600：历史含用户敲过的命令行，不给 umask 0644 机会（Linux 优先口径）
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(body.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// 主文件权限比 0600 宽时收紧。best-effort：拿不到元数据或 chmod 失败都静默。
#[cfg(unix)]
fn tighten_to_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    if metadata.permissions().mode() & 0o077 != 0 {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

/// 历史文件默认路径：`<状态目录>/laterterm/history.jsonl`（Linux `~/.local/state`，
/// macOS `~/Library/Application Support`，Windows `%LOCALAPPDATA%`）。
///
/// macOS 默认回落路径与配置目录相同，文件因此落在配置监听范围内——app 层的监听
/// 回调必须把本文件与其 `.tmp` 的写入排除在热加载之外。
pub fn history_path() -> Option<PathBuf> {
    crate::app_state_dir().map(|dir| dir.join(HISTORY_FILE_NAME))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local() -> HistorySource {
        HistorySource::local()
    }

    fn texts(log: &HistoryLog) -> Vec<&str> {
        log.entries()
            .iter()
            .map(|entry| entry.text.as_str())
            .collect()
    }

    fn ids(log: &HistoryLog) -> Vec<u64> {
        log.entries().iter().map(|entry| entry.id).collect()
    }

    fn entry_line(text: &str, source: &str, ts: u64) -> String {
        format!(r#"{{"text":"{text}","source":{source},"ts":{ts}}}"#)
    }

    const LOCAL_JSON: &str = r#"{"kind":"local","name":""}"#;

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn parse_skips_bad_lines_and_keeps_good_ones() {
        let text = format!(
            concat!(
                "{{\"cleared_before\":5}}\n",
                "\n",
                "   \n",
                "{}\n",
                "not json\n",
                "{{\"text\":\"缺来源\",\"ts\":101}}\n",
                "{{\"text\":\"缺时间\",\"source\":{{\"kind\":\"local\",\"name\":\"\"}}}}\n",
                "{}\n",
                "{{\"text\":\"来源种类未知\",\"source\":{{\"kind\":\"container\",\"name\":\"\"}},\"ts\":102}}\n",
                "{{\"text\":\"时间类型错\",\"source\":{{\"kind\":\"ssh\",\"name\":\"跳板\"}},\"ts\":\"103\"}}\n",
                "{{\"text\":\"截断的末行\",\"source\":{{\"kind\":\"local\",\"name\":\"\"}},\"ts\":10",
            ),
            entry_line("ls -la", LOCAL_JSON, 100),
            entry_line("uname -a", r#"{"kind":"ssh","name":"生产入口"}"#, 101),
        );
        let (log, skipped) = HistoryLog::parse_jsonl(&text);
        // 空行 ×2、非法 JSON、缺来源、缺时间、来源种类未知、时间类型错、截断的末行
        assert_eq!(skipped, 8);
        assert_eq!(log.cleared_before, 5);
        assert_eq!(texts(&log), ["uname -a", "ls -la"]);
        assert_eq!(log.entries()[0].source, HistorySource::ssh("生产入口"));
        assert_eq!(ids(&log), [0, 1]);
        assert_eq!(log.next_id, 2);

        // CRLF 行尾与首尾空白不影响解析
        let crlf = format!("  {}  \r\n", entry_line("pwd", LOCAL_JSON, 7));
        let (log, skipped) = HistoryLog::parse_jsonl(&crlf);
        assert_eq!((texts(&log).as_slice(), skipped), (["pwd"].as_slice(), 0));
    }

    #[test]
    fn watermark_drops_entries_not_after_it_and_keeps_the_max() {
        let text = format!(
            "{}\n{}\n{}\n{}\n{{\"cleared_before\":30}}\n",
            r#"{"cleared_before":50}"#,
            entry_line("older", LOCAL_JSON, 49),
            entry_line("same-second", LOCAL_JSON, 50),
            entry_line("newer", LOCAL_JSON, 51),
        );
        let (log, skipped) = HistoryLog::parse_jsonl(&text);
        assert_eq!(skipped, 0);
        // 多条水位线取最大；ts 不大于水位线的条目（含同一秒）丢弃
        assert_eq!(log.cleared_before, 50);
        assert_eq!(texts(&log), ["newer"]);
    }

    #[test]
    fn push_dedups_by_source_and_text_and_keeps_newest_first() {
        let mut log = HistoryLog::default();
        assert!(log.push("  ls -la  ", local(), 100));
        assert_eq!(texts(&log), ["ls -la"], "入库前 trim");
        assert!(log.push("make", local(), 200));
        assert!(log.push("ls -la", HistorySource::ssh("跳板"), 150));
        // 不同来源的同名命令并存
        assert_eq!(texts(&log), ["make", "ls -la", "ls -la"]);
        assert_eq!(log.entries()[1].source, HistorySource::ssh("跳板"));

        // 同来源重复执行：删旧插新，带着新时间排到最前，id 是新的
        assert!(log.push("ls -la", local(), 300));
        assert_eq!(texts(&log), ["ls -la", "make", "ls -la"]);
        assert_eq!(log.entries()[0].ts, 300);
        assert_eq!(log.entries()[0].source, local());
        assert_eq!(log.entries()[0].id, 3);
        assert_eq!(ids(&log), [3, 1, 2]);
        assert_eq!(log.len(), 3);
    }

    #[test]
    fn same_second_entries_keep_the_latest_typed_on_top() {
        let mut log = HistoryLog::default();
        for text in ["cd src", "ls", "make"] {
            assert!(log.push(text, local(), 100));
        }
        assert_eq!(texts(&log), ["make", "ls", "cd src"]);

        // 落盘再读回次序不变（文件内旧→新，载入还原成最新在前）
        let (back, skipped) = HistoryLog::parse_jsonl(&log.to_jsonl());
        assert_eq!(
            (texts(&back).as_slice(), skipped),
            (texts(&log).as_slice(), 0)
        );

        // 较旧的时间戳排到同秒条目之后，较新的排到最前
        assert!(log.push("pwd", local(), 99));
        assert!(log.push("git status", local(), 101));
        assert_eq!(texts(&log), ["git status", "make", "ls", "cd src", "pwd"]);
        // 重新执行同秒的旧命令：回到该秒这一组的最上面
        assert!(log.push("cd src", local(), 100));
        assert_eq!(texts(&log), ["git status", "cd src", "make", "ls", "pwd"]);
    }

    #[test]
    fn push_rejects_blank_or_oversized_text_without_consuming_ids() {
        let mut log = HistoryLog::default();
        assert!(!log.push("   \n\t", local(), 1));
        assert_eq!(log.next_id, 0);

        let exact = "a".repeat(MAX_COMMAND_CHARS);
        assert!(log.push(&exact, local(), 2));
        assert_eq!(log.entries()[0].text.chars().count(), MAX_COMMAND_CHARS);
        assert!(!log.push(&format!("{exact}b"), local(), 3));

        // 上限按字符而非字节计：8192 个汉字（24576 字节）在限内
        assert!(log.push(&"汉".repeat(MAX_COMMAND_CHARS), local(), 4));
        assert_eq!(log.len(), 2);
        assert_eq!(log.next_id, 2);
        assert!(!log.is_empty());
    }

    #[test]
    fn push_and_parse_truncate_at_limit_keeping_newest() {
        let extra = 5;
        let total = MAX_HISTORY_ENTRIES + extra;
        let mut log = HistoryLog::default();
        for ts in 0..total as u64 {
            assert!(log.push(&format!("cmd-{ts}"), local(), ts));
        }
        assert_eq!(log.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(texts(&log)[0], "cmd-10004");
        // 最旧的 5 条被截掉
        assert_eq!(*texts(&log).last().unwrap(), "cmd-5");
        // id 只增不减，截尾也不复用
        assert_eq!(log.next_id, total as u64);
        let unique: HashSet<u64> = ids(&log).into_iter().collect();
        assert_eq!(unique.len(), MAX_HISTORY_ENTRIES);

        // 文件超限同理：读回与逐条 push 的结果一致
        let mut text = String::new();
        for ts in 0..total as u64 {
            text.push_str(&entry_line(&format!("cmd-{ts}"), LOCAL_JSON, ts));
            text.push('\n');
        }
        let (back, skipped) = HistoryLog::parse_jsonl(&text);
        assert_eq!(skipped, 0);
        assert_eq!(texts(&back), texts(&log));
        assert_eq!(back.next_id, MAX_HISTORY_ENTRIES as u64);
    }

    #[test]
    fn parse_keeps_only_the_newest_of_duplicated_lines() {
        let text = format!(
            "{}\n{}\n{}\n{}\n",
            entry_line("ls", LOCAL_JSON, 10),
            entry_line("ls", LOCAL_JSON, 30),
            entry_line("pwd", LOCAL_JSON, 30),
            entry_line("pwd", LOCAL_JSON, 30),
        );
        let (log, skipped) = HistoryLog::parse_jsonl(&text);
        assert_eq!(
            (texts(&log).as_slice(), skipped),
            (["pwd", "ls"].as_slice(), 0)
        );
        assert_eq!(log.entries()[1].ts, 30, "同键多条保留最新的一条");
        assert_eq!(log.len(), 2);
        assert_eq!(log.next_id, 2);
    }

    #[test]
    fn roundtrip_preserves_tricky_text_and_never_writes_runtime_id() {
        let samples = [
            "echo \"引号\" 与 \\",
            "git commit -m '中文提交：\"引号\"、反斜杠 \\\\ 与制表符\t'",
            "grep -n \"ctrl \u{1}\" file",
            "printf 'emoji 🚀 与回车\r'",
            "  ls | wc -l  ",
        ];
        let mut log = HistoryLog::default();
        assert_eq!(log.to_jsonl(), "", "空表且无水位线 = 空串");
        log.push("cleared-away", local(), 999);
        log.clear(1_000);
        for (index, sample) in samples.iter().enumerate() {
            assert!(log.push(
                sample,
                HistorySource::ssh("生产「入口」"),
                1_700_000_000 + index as u64
            ));
        }

        let jsonl = log.to_jsonl();
        assert!(jsonl.starts_with("{\"cleared_before\":1000}\n"));
        assert!(!jsonl.contains("\"id\""), "运行期 id 不得落盘");
        // 水位线 1 行 + 每条恰好 1 行：命令里的换行/回车被转义，不会撑破行结构
        assert_eq!(jsonl.lines().count(), samples.len() + 1);
        assert!(jsonl.ends_with("}\n") && !jsonl.ends_with("\n\n"));

        let (back, skipped) = HistoryLog::parse_jsonl(&jsonl);
        assert_eq!(skipped, 0);
        assert_eq!(back.cleared_before, 1000);
        let key = |log: &HistoryLog| {
            log.entries()
                .iter()
                .map(|entry| (entry.text.clone(), entry.source.clone(), entry.ts))
                .collect::<Vec<_>>()
        };
        assert_eq!(key(&back), key(&log));
        assert_eq!(texts(&back)[0], "ls | wc -l", "入库时已 trim");
        assert_ne!(ids(&back), ids(&log), "id 由各自的 HistoryLog 分配");
    }

    #[test]
    fn clear_empties_table_and_raises_waterline() {
        let mut log = HistoryLog::default();
        log.push("a", local(), 10);
        log.push("b", local(), 20);
        log.clear(20);
        assert!(log.is_empty());
        assert_eq!(log.len(), 0);
        assert_eq!(log.cleared_before, 20);

        // 水位线只升不降；清空后 id 不复用
        log.clear(5);
        assert_eq!(log.cleared_before, 20);
        assert!(log.push("c", local(), 30));
        assert_eq!(ids(&log), [2]);

        // 落盘只剩水位线行 + 新条目；被清掉的条目不会因读回而复活
        let jsonl = log.to_jsonl();
        assert_eq!(jsonl.lines().count(), 2);
        let (back, skipped) = HistoryLog::parse_jsonl(&jsonl);
        assert_eq!((texts(&back).as_slice(), skipped), (["c"].as_slice(), 0));
        assert_eq!(back.cleared_before, 20);
    }

    #[test]
    fn remove_returns_tombstone_keys_in_table_order_and_ignores_unknown_ids() {
        let mut log = HistoryLog::default();
        log.push("a", HistorySource::ssh("跳板"), 3);
        log.push("b", local(), 2);
        log.push("a", local(), 1);
        assert!(log.remove(&[]).is_empty());
        let removed = log.remove(&[log.entries()[0].id, 9_999, log.entries()[2].id]);
        assert_eq!(
            removed,
            [
                (HistorySource::ssh("跳板"), "a".to_string()),
                (local(), "a".to_string()),
            ]
        );
        assert_eq!(texts(&log), ["b"]);
        assert_eq!(ids(&log), [1]);
    }

    #[test]
    fn merge_unions_tables_skips_tombstones_and_keeps_own_copy() {
        let mut memory = HistoryLog::default();
        memory.push("shared", local(), 100);
        memory.push("only-memory", local(), 90);
        let mut disk = HistoryLog::default();
        disk.push("shared", local(), 100);
        disk.push("only-disk", HistorySource::ssh("跳板"), 95);
        disk.push("deleted-here", HistorySource::ssh("跳板"), 96);

        let is_tombstoned = |entry: &HistoryEntry| entry.text == "deleted-here";
        assert_eq!(memory.merge(&disk, is_tombstoned), 1);
        assert_eq!(texts(&memory), ["shared", "only-disk", "only-memory"]);
        // 两边都有的保留内存那份：id 与时间不变
        assert_eq!(memory.entries()[0].id, 0);
        assert_eq!(memory.entries()[1].source, HistorySource::ssh("跳板"));
        assert_eq!(ids(&memory), [0, 2, 1]);
        // 幂等：再合并一次不新增
        assert_eq!(memory.merge(&disk, is_tombstoned), 0);
        assert_eq!(ids(&memory), [0, 2, 1]);
    }

    #[test]
    fn merge_takes_higher_waterline_and_drops_stale_entries() {
        let mut memory = HistoryLog::default();
        memory.push("before-clear", local(), 100);
        memory.push("after-clear", local(), 300);
        let mut disk = HistoryLog::default();
        disk.clear(200);
        disk.push("stale-on-disk", local(), 200);

        assert_eq!(memory.merge(&disk, |_| false), 0);
        assert_eq!(memory.cleared_before, 200);
        assert_eq!(texts(&memory), ["after-clear"]);
    }

    #[test]
    fn merge_orders_same_second_entries_like_push_and_truncates() {
        let mut memory = HistoryLog::default();
        for ts in 0..6_000u64 {
            assert!(memory.push(&format!("m{ts}"), local(), ts));
        }
        let mut disk = HistoryLog::default();
        for ts in 0..6_000u64 {
            assert!(disk.push(&format!("d{ts}"), local(), ts + 3_000));
        }
        assert_eq!(memory.merge(&disk, |_| false), 6_000);
        assert_eq!(memory.len(), MAX_HISTORY_ENTRIES);
        // 截尾保留最新的 10000 条：并集 12000 条，最旧的 2000 秒只有内存条目，
        // m0..m1999 被挤掉（dN 的时间戳是 N+3000）
        assert_eq!(texts(&memory)[0], "d5999");
        assert_eq!(*texts(&memory).last().unwrap(), "m2000");
        // 同秒条目（dN 与 m(N+3000) 同一时间戳）：并入的在前、本表的在后，
        // 与「后入库在前」一致
        let all = texts(&memory);
        let position = |text: &str| all.iter().position(|row| *row == text).unwrap();
        assert!(position("d0") < position("m3000"));
        assert!(position("d2999") < position("m5999"));
        assert_eq!(position("d2999") + 1, position("m5999"), "同秒两条相邻");
        let unique: HashSet<u64> = ids(&memory).into_iter().collect();
        assert_eq!(unique.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(memory.next_id, 12_000);
    }

    #[test]
    fn load_from_missing_file_returns_empty_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HISTORY_FILE_NAME);
        let (log, skipped) = HistoryLog::load_from(&path).unwrap();
        assert_eq!(log, HistoryLog::default());
        assert_eq!(skipped, 0);
    }

    #[test]
    fn load_from_propagates_io_errors() {
        let dir = tempfile::tempdir().unwrap();
        // 目录不能当文件读：必须是 Err，让上层据此「本次运行不写盘」而不是拿空表覆盖
        assert!(HistoryLog::load_from(dir.path()).is_err());
    }

    #[test]
    fn load_from_tolerates_invalid_utf8_without_losing_other_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HISTORY_FILE_NAME);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(format!("{}\n", entry_line("ls", LOCAL_JSON, 1)).as_bytes());
        // Latin-1 的 é（0xE9）不是合法 UTF-8。落在字符串里：以 U+FFFD 替换，该条保留
        bytes.extend_from_slice(
            b"{\"text\":\"caf\xE9\",\"source\":{\"kind\":\"local\",\"name\":\"\"},\"ts\":2}\n",
        );
        // 落在结构位置：这一行成了坏行，只丢它自己
        bytes.extend_from_slice(
            b"{\"text\":\"pwd\",\"source\":{\"kind\":\"local\",\"name\":\"\"},\xE9\"ts\":3}\n",
        );
        bytes.extend_from_slice(b"{\"text\":\"truncated\",");
        std::fs::write(&path, bytes).unwrap();

        let (log, skipped) = HistoryLog::load_from(&path).unwrap();
        assert_eq!(skipped, 2, "只有结构坏掉的一行与截断的末行被丢弃");
        assert_eq!(texts(&log).len(), 2);
        assert_eq!(texts(&log)[1], "ls");
        assert!(texts(&log)[0].contains('\u{FFFD}'));
    }

    #[test]
    fn save_to_overwrites_existing_file_and_leaves_no_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HISTORY_FILE_NAME);
        let tmp = dir.path().join("history.jsonl.tmp");
        let mut log = HistoryLog::default();
        log.push("first", local(), 1);
        log.push("second", local(), 2);
        log.save_to(&path).unwrap();
        assert!(!tmp.exists());

        // 覆盖写：旧内容整份替换，不残留 tmp
        log.clear(2);
        log.save_to(&path).unwrap();
        assert!(!tmp.exists());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"cleared_before\":2}\n"
        );

        // 父目录不存在时自动创建
        let nested = dir
            .path()
            .join("state")
            .join("laterterm")
            .join(HISTORY_FILE_NAME);
        log.save_to(&nested).unwrap();
        assert!(nested.exists());
        assert!(
            !dir.path()
                .join("state/laterterm/history.jsonl.tmp")
                .exists()
        );
    }

    #[test]
    fn save_to_failure_is_reported_and_keeps_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HISTORY_FILE_NAME);
        let tmp = dir.path().join("history.jsonl.tmp");
        let mut log = HistoryLog::default();
        log.push("first", local(), 1);
        log.save_to(&path).unwrap();

        // tmp 位置被一个目录占住：写入失败必须报错，旧文件原样保留
        std::fs::create_dir(&tmp).unwrap();
        log.push("second", local(), 2);
        let error = log.save_to(&path).unwrap_err();
        assert!(
            format!("{error:#}").contains("写入历史文件失败"),
            "{error:#}"
        );
        let (back, skipped) = HistoryLog::load_from(&path).unwrap();
        assert_eq!(
            (texts(&back).as_slice(), skipped),
            (["first"].as_slice(), 0)
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_private_file_is_0600_whether_fresh_or_preexisting() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh.tmp");
        write_private_file(&fresh, "x").unwrap();
        assert_eq!(mode(&fresh), 0o600);

        // 残留的宽权限旧 tmp：mode 只在创建时生效，必须被显式收紧，且内容被截断重写
        let loose = dir.path().join("loose.tmp");
        std::fs::write(&loose, "old-content").unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o666)).unwrap();
        write_private_file(&loose, "new").unwrap();
        assert_eq!(mode(&loose), 0o600);
        assert_eq!(std::fs::read_to_string(&loose).unwrap(), "new");
    }

    #[cfg(unix)]
    #[test]
    fn save_to_keeps_main_file_0600_and_tightens_leftover_world_readable_tmp() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HISTORY_FILE_NAME);
        let tmp = dir.path().join("history.jsonl.tmp");
        let mut log = HistoryLog::default();
        log.push("ls -la", local(), 1);

        log.save_to(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert!(!tmp.exists(), "落盘后不得残留 tmp");

        // 上次写入中途失败残留的宽权限 tmp：rename 上位的文件必须仍是 0600
        std::fs::write(&tmp, b"stale").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        log.push("pwd", local(), 2);
        log.save_to(&path).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert!(!tmp.exists());
        let (back, skipped) = HistoryLog::load_from(&path).unwrap();
        assert_eq!(
            (texts(&back).as_slice(), skipped),
            (["pwd", "ls -la"].as_slice(), 0)
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_from_tightens_world_readable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HISTORY_FILE_NAME);
        std::fs::write(&path, format!("{}\n", entry_line("ls", LOCAL_JSON, 1))).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let (log, skipped) = HistoryLog::load_from(&path).unwrap();
        assert_eq!((texts(&log).as_slice(), skipped), (["ls"].as_slice(), 0));
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn source_serializes_lowercase_and_labels() {
        assert_eq!(
            serde_json::to_string(&HistorySource::local()).unwrap(),
            r#"{"kind":"local","name":""}"#
        );
        assert_eq!(
            serde_json::to_string(&HistorySource::ssh("跳板")).unwrap(),
            r#"{"kind":"ssh","name":"跳板"}"#
        );
        assert_eq!(HistorySource::local().label(), "本地");
        assert_eq!(HistorySource::ssh("跳板").label(), "跳板");
    }
}
