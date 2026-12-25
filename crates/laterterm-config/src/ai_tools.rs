//! AI 代理模式（工具调用回路）配置（settings.toml `[ai_tools]` 节）。
//!
//! 代理模式让 AI 助手经受控工具（run_command / read_terminal / list_panes）
//! 在终端会话里执行命令。安全基线（设计 ai-tools-design §5 硬要求 4）：
//! - **默认关**（`agent_enabled = false`）：关 = 聊天请求不带 tools，与一期
//!   行为逐字节一致；开启须在面板显式切换（持久化落本节）；
//! - **黑名单恒生效不可关**：内置高危清单在 app 侧硬编码，本节的
//!   `deny_patterns` 只能**追加**而非覆盖——杜绝「清空配置 = 黑名单清空跑」；
//! - 步数上限与单命令超时此处只存旋钮，执行侧强制（读取侧再钳一次范围）。
//!
//! 本 crate 刻意零 regex 依赖（`triggers.rs` 模块头同纪律）：`deny_patterns`
//! 只存模式原文，正则编译与坏正则剔除在 app 侧（编译失败「休眠 +
//! eprintln 告警」先例 `audit.rs compile_rules`），因此加载期不校验正则语法。

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// 每回合工具调用步数上限的允许区间（含端点）。下限 1：0 = 永不执行不是
/// 代理模式的语义（关掉 `agent_enabled` 才是）；上限 50：防手改天文数字
/// 让回路失控空转（默认 15 取 LangChain max_iterations 行业基线）。
pub const MAX_STEPS_MIN: u32 = 1;
pub const MAX_STEPS_LIMIT: u32 = 50;
/// 单命令静默等待秒数允许区间（含端点）。上限 60s：等待环按 500ms 采样，
/// 超长等待只会让活动卡长时间悬在「执行中」；下限 1s：0 会让采样环立即超时。
pub const COMMAND_TIMEOUT_MIN_SECS: u32 = 1;
pub const COMMAND_TIMEOUT_LIMIT_SECS: u32 = 60;
/// `deny_patterns` 条数上限：黑名单按命令串逐条匹配，天文数字条目只会拖慢
/// 每次分类；正常自定义规则远小于此。
pub const MAX_DENY_PATTERNS: usize = 100;
/// 单条 deny pattern 限长（字节）：与 triggers 的 `MAX_PATTERN_LEN` 同口径，
/// 防误粘超长文本。
pub const MAX_DENY_PATTERN_BYTES: usize = 1024;

/// AI 代理模式配置（settings.toml `[ai_tools]`）。
///
/// 旧文件缺整节 → `#[serde(default)]` 补齐（零迁移，ai.rs legacy 同款）；
/// 手改坏值（步数/秒数越界、空白/NUL 模式）在载入期由 [`AiToolsSettings::sanitize`]
/// 钳制/剔除，不拖垮整份 settings.toml。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiToolsSettings {
    /// 代理模式总开关。**默认关**（硬要求 4b：显式开启 + 每回合活动卡可见）。
    /// 关 = 请求不带 tools、工具通路整体不存在；开启后黑名单仍恒强制确认。
    pub agent_enabled: bool,
    /// 每回合工具调用步数上限（一次多工具调用按条数计；1..=50，默认 15）。
    /// 达上限折成可见失败（封板 + 尾注），绝不静默继续。
    pub max_steps: u32,
    /// 单命令静默等待上限秒（1..=60，默认 30）：500ms 采样轮询的墙钟上限，
    /// 超时按失败定态回给模型。执行侧取 `min(本值, 命令参数 timeout_secs)`，
    /// 参数侧再钳 60（双钳防配置与模型入参互相抬杠）。
    pub command_timeout_secs: u32,
    /// 追加黑名单正则（`regex` 语法，按完整命令串匹配；大小写敏感）。**只增
    /// 不减**：内置清单恒生效，本列表是叠加而非替换（硬要求 4c）。语法坏/
    /// 超长的条目在 app 侧编译期剔除，不阻塞其余规则。
    pub deny_patterns: Vec<String>,
    /// 发送消息时自动附带焦点终端可见区（§5.3 附加块的自动版）。**默认开**：
    /// 只回读屏幕可见区、不进 PTY、不执行任何命令（读取无副作用），是
    /// 非代理聊天最常用的上下文入口；关 = 只能手动「+ 终端」附加。本开关
    /// 与写类命令的逐条确认/黑名单无关——那些只护 `run_command` 通路。
    pub auto_read_terminal: bool,
}

impl Default for AiToolsSettings {
    fn default() -> Self {
        Self {
            agent_enabled: false,
            max_steps: 15,
            command_timeout_secs: 30,
            deny_patterns: Vec::new(),
            auto_read_terminal: true,
        }
    }
}

impl AiToolsSettings {
    /// UI 保存前校验（正则语法不在此校验，见模块头注记）。与 sanitize 的
    /// 差别：sanitize 静默钳制兜底，validate 就地报错——两者区间必须一致，
    /// 改动须同步。
    pub fn validate(&self) -> Result<()> {
        if !(MAX_STEPS_MIN..=MAX_STEPS_LIMIT).contains(&self.max_steps) {
            bail!("工具调用步数上限需在 {MAX_STEPS_MIN}..={MAX_STEPS_LIMIT} 之间");
        }
        if !(COMMAND_TIMEOUT_MIN_SECS..=COMMAND_TIMEOUT_LIMIT_SECS)
            .contains(&self.command_timeout_secs)
        {
            bail!(
                "单命令超时需在 {COMMAND_TIMEOUT_MIN_SECS}..={COMMAND_TIMEOUT_LIMIT_SECS} 秒之间"
            );
        }
        if self.deny_patterns.len() > MAX_DENY_PATTERNS {
            bail!("追加黑名单超过上限（最多 {MAX_DENY_PATTERNS} 条）");
        }
        for pattern in &self.deny_patterns {
            if pattern.trim().is_empty() {
                bail!("黑名单模式不能为空");
            }
            if pattern.len() > MAX_DENY_PATTERN_BYTES {
                bail!("黑名单模式过长（最多 {MAX_DENY_PATTERN_BYTES} 字节）");
            }
            if pattern.contains('\0') {
                bail!("黑名单模式不能包含 NUL");
            }
        }
        Ok(())
    }

    /// 载入期钳制（幂等；`Settings::load` 挂载，Appearance::sanitize 同口径）：
    /// 数值拉回区间、模式 trim/剔空、超长与含 NUL 的模式剔除、超量截断。
    pub fn sanitize(&mut self) {
        self.max_steps = self.max_steps.clamp(MAX_STEPS_MIN, MAX_STEPS_LIMIT);
        self.command_timeout_secs = self
            .command_timeout_secs
            .clamp(COMMAND_TIMEOUT_MIN_SECS, COMMAND_TIMEOUT_LIMIT_SECS);
        self.deny_patterns = std::mem::take(&mut self.deny_patterns)
            .into_iter()
            .map(|pattern| pattern.trim().to_string())
            .filter(|pattern| {
                !pattern.is_empty()
                    && pattern.len() <= MAX_DENY_PATTERN_BYTES
                    && !pattern.contains('\0')
            })
            .take(MAX_DENY_PATTERNS)
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_design_and_validate_passes() {
        let settings = AiToolsSettings::default();
        // 设计 §6.1 定死的四字段默认值：代理模式默认关、15 步、30s、空追加清单；
        // 自动附带终端为体验开关，默认开（读取无副作用，手动附加是收窄不是放宽）
        assert!(!settings.agent_enabled);
        assert_eq!(settings.max_steps, 15);
        assert_eq!(settings.command_timeout_secs, 30);
        assert!(settings.deny_patterns.is_empty());
        assert!(settings.auto_read_terminal, "自动附带终端默认开");
        settings.validate().unwrap();
    }

    #[test]
    fn validate_rejects_out_of_range_and_bad_patterns() {
        let mut settings = AiToolsSettings {
            max_steps: 0,
            ..Default::default()
        };
        assert!(settings.validate().is_err(), "步数 0 应拒绝");
        settings.max_steps = MAX_STEPS_LIMIT + 1;
        assert!(settings.validate().is_err(), "步数超上限应拒绝");
        settings.max_steps = 15;

        settings.command_timeout_secs = 0;
        assert!(settings.validate().is_err(), "超时 0 应拒绝");
        settings.command_timeout_secs = COMMAND_TIMEOUT_LIMIT_SECS + 1;
        assert!(settings.validate().is_err(), "超时超上限应拒绝");
        settings.command_timeout_secs = 30;

        settings.deny_patterns = (0..=MAX_DENY_PATTERNS)
            .map(|index| format!("pattern-{index}"))
            .collect();
        assert!(settings.validate().is_err(), "超量模式应拒绝");

        settings.deny_patterns = vec!["  ".into()];
        assert!(settings.validate().is_err(), "空白模式应拒绝");
        settings.deny_patterns = vec!["x".repeat(MAX_DENY_PATTERN_BYTES + 1)];
        assert!(settings.validate().is_err(), "超长模式应拒绝");
        settings.deny_patterns = vec!["rm\0-x".into()];
        assert!(settings.validate().is_err(), "含 NUL 模式应拒绝");
        // 坏正则语法在这里是合法的（语法校验在 app 侧编译期，triggers 同口径）
        settings.deny_patterns = vec!["E(R?".into()];
        assert!(settings.validate().is_ok());
    }

    #[test]
    fn sanitize_clamps_and_drops_bad_patterns() {
        let mut settings = AiToolsSettings {
            max_steps: 999,
            command_timeout_secs: 0,
            deny_patterns: vec![
                "  rm\\s  ".into(),
                "".into(),
                "   ".into(),
                "x".repeat(MAX_DENY_PATTERN_BYTES + 1),
                "bad\0nul".into(),
                "kept".into(),
            ],
            ..Default::default()
        };
        settings.sanitize();
        assert_eq!(settings.max_steps, MAX_STEPS_LIMIT, "越界钳到上限");
        assert_eq!(
            settings.command_timeout_secs, COMMAND_TIMEOUT_MIN_SECS,
            "0 钳到下限"
        );
        // trim 收边、空/超长/NUL 模式剔除，其余保序
        assert_eq!(
            settings.deny_patterns,
            vec!["rm\\s".to_string(), "kept".into()]
        );
        // 幂等：sanitize 后再跑一次结果不变
        let once = settings.clone();
        settings.sanitize();
        assert_eq!(settings, once);
    }

    #[test]
    fn settings_section_defaults_and_roundtrips() {
        // 旧文件缺 [ai_tools] 整节 → 容器级 serde(default) 补齐默认值（零迁移）
        let legacy: crate::Settings = toml::from_str("[appearance]\nfont_size = 14.0\n").unwrap();
        assert_eq!(legacy.ai_tools, AiToolsSettings::default());
        assert!(!legacy.ai_tools.agent_enabled, "代理模式必须默认关");

        // 显式值（含开启态与显式关掉的自动附带）保存/加载相等
        let settings = AiToolsSettings {
            agent_enabled: true,
            max_steps: 7,
            command_timeout_secs: 45,
            deny_patterns: vec!["curl\\b.*\\|\\s*sh".into()],
            auto_read_terminal: false,
        };
        let parsed: crate::Settings =
            toml::from_str("[ai_tools]\nagent_enabled = true\nmax_steps = 7\ncommand_timeout_secs = 45\ndeny_patterns = [\"curl\\\\b.*\\\\|\\\\s*sh\"]\nauto_read_terminal = false\n").unwrap();
        assert_eq!(parsed.ai_tools, settings);
    }
}
