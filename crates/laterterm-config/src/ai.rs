//! AI 助手配置（settings.toml `[[ai]]` 节）：多提供商条目元数据。
//!
//! 本模块只存**无凭据元数据**：API Key 由 laterterm-secrets 写入密钥环封装
//! （账户 `ai/{名称}`；生产后端为本机 0600 secrets.json 文件），绝不进
//! settings.toml / WebDAV 同步——与 totp/servers/triggers 同模式。代理地址
//! 属连接元数据，按用户网络环境可各机自改，随整体同步、不做特判。
//!
//! 条目结构照 [`crate::triggers::TriggerRule`]：`#[serde(default)]` +
//! `name` 唯一键（upsert/remove/密钥环账户都按名）+ `validate()` + 限长
//! 常量。加载期不抛错的字段级兜底走 [`sanitize_config`]；UI 保存路径的
//! 严格校验走 [`AiConfig::validate`]。

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

/// 配置名限长（字符）：与 TriggerRule / TOTP 条目名同口径。
pub const MAX_NAME_CHARS: usize = 80;
/// Endpoint 限长（字节）：正常 URL 远小于此，防误粘超长文本（代理地址同用）。
pub const MAX_ENDPOINT_BYTES: usize = 2048;
/// 模型名限长（字符）。
pub const MAX_MODEL_CHARS: usize = 200;
/// 每条配置的自定义请求头上限。
pub const MAX_CUSTOM_HEADERS: usize = 16;
/// 上下文窗口 / 最大输出 token 的统一上限（载入期钳制）：0.2M~2M 已覆盖
/// 现役全部模型，天文数字只会让软告警与截断策略失真。
pub(crate) const MAX_TOKEN_LIMIT: u32 = 2_000_000;

/// 鉴权与传输相关的保留头名（大小写不敏感）。这些头由客户端按 provider
/// 定死或从密钥环 Key 派生，自定义头撞名会在 [`AiConfig::validate`] 拒绝
/// ——防用户头覆盖鉴权头导致请求静默改道（Zed RESERVED_HEADER_NAMES 同思路）。
const RESERVED_HEADER_NAMES: [&str; 7] = [
    "authorization",
    "x-api-key",
    "anthropic-version",
    "anthropic-beta",
    "content-type",
    "host",
    "content-length",
];

/// 头名是否为保留头（大小写不敏感，trim 后比较）。
/// pub 供协议客户端（laterterm-ai）与设置面板复用同一份清单。
pub fn is_reserved_header_name(name: &str) -> bool {
    let name = name.trim();
    RESERVED_HEADER_NAMES
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

/// AI 服务提供商协议形态。
///
/// `Unknown` 兼作未知值兜底（`#[serde(other)]` 物理上必须排末位，同
/// CursorStyle::Block / TriggerAction::Notify 口径）：手改出坏值降级为
/// 「未知提供商」，而不是让整份 settings.toml 解析失败。兜底条目在设置页
/// 渲染为「未知提供商」，可删除、不可启用；请求构造不支持它。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiProvider {
    /// OpenAI 兼容协议（`{endpoint}/chat/completions`；覆盖绝大多数中转站
    /// 与自建网关，端点惯例给到 `/v1` 这一级）。
    #[default]
    #[serde(rename = "openai-compatible")]
    OpenAiCompatible,
    /// Anthropic 官方协议（`{endpoint}/v1/messages`）。
    #[serde(rename = "anthropic")]
    Anthropic,
    /// 未知提供商（手改坏值兜底）。
    #[serde(other)]
    Unknown,
}

impl AiProvider {
    /// 提供商的中文展示（设置页配置行 / 兜底条目）。
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "OpenAI 兼容",
            Self::Anthropic => "Anthropic",
            Self::Unknown => "未知提供商",
        }
    }

    /// 默认端点（配置 endpoint 留空时按 provider 取用；Unknown 无端点语义）。
    pub fn default_endpoint(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Unknown => "",
        }
    }
}

/// 可持久化的 AI 配置条目（settings.toml `[[ai]]`）。
///
/// TOML 形态：`custom_headers` 为二元数组套数组（`[["X-Team-Route", "cn-north"]]`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    /// 配置名（唯一键，upsert/remove/密钥环账户都按名）。
    pub name: String,
    pub provider: AiProvider,
    /// API 基址；空 = 按 [`AiProvider::default_endpoint`] 取默认。
    pub endpoint: String,
    /// 默认模型（聊天请求的 model 字段来源）。
    pub model: String,
    /// 上下文窗口（token）；0 = 未知。仅用于软告警与后续截断策略。
    pub context_window: u32,
    /// 请求体 max_tokens（两协议同名字段）。
    pub max_output_tokens: u32,
    /// HTTP 代理地址；空 = 显式直连（运行期不读环境变量代理，预测性优先）。
    /// 保存期由 app 侧用 `Proxy::new` 试解析，运行期解析失败拒绝请求、
    /// 绝不静默直连——本 crate 只做形态校验。
    pub proxy: String,
    /// 自定义请求头（名, 值）；保留头名在 validate 拒绝（防覆盖鉴权头）。
    pub custom_headers: Vec<(String, String)>,
    /// 停用保留原文（不删配置，开关即改 enabled；同 TriggerRule.enabled）。
    pub enabled: bool,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            provider: AiProvider::OpenAiCompatible,
            // 空 = 按 provider 取默认端点
            endpoint: String::new(),
            model: String::new(),
            // 0 = 未知
            context_window: 0,
            max_output_tokens: 4096,
            // 空 = 直连（显式 .proxy(None)，不读环境变量）
            proxy: String::new(),
            custom_headers: Vec::new(),
            enabled: true,
        }
    }
}

impl AiConfig {
    /// UI 保存前校验（正则/URL 可达性等运行期事项不在此校验）。
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            bail!("配置名称不能为空");
        }
        if self.name.chars().count() > MAX_NAME_CHARS {
            bail!("配置名称过长");
        }
        // 与密钥环账户派生（namespaced_account：拒 / 与控制字符）同规则——
        // 在此早拒，避免「配置合法但 Key 写不进密钥环」的保存期错位。
        if self.name.contains('/') || self.name.chars().any(char::is_control) {
            bail!("配置名称不能包含 / 或控制字符（密钥环账户名按它派生）");
        }
        let endpoint = self.endpoint.trim();
        if !endpoint.is_empty() {
            if endpoint.len() > MAX_ENDPOINT_BYTES {
                bail!("Endpoint 过长（最多 {MAX_ENDPOINT_BYTES} 字节）");
            }
            if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
                bail!("Endpoint 需以 http:// 或 https:// 开头");
            }
        }
        if self.model.trim().is_empty() {
            bail!("默认模型不能为空");
        }
        if self.model.chars().count() > MAX_MODEL_CHARS {
            bail!("模型名过长");
        }
        // context_window 的 0 = 未知是合法值，不校验
        if self.max_output_tokens == 0 {
            bail!("最大输出 token 需大于 0");
        }
        let proxy = self.proxy.trim();
        if !proxy.is_empty() {
            if proxy.len() > MAX_ENDPOINT_BYTES {
                bail!("代理地址过长（最多 {MAX_ENDPOINT_BYTES} 字节）");
            }
            // SOCKS 需另开 ureq socks-proxy feature，v1 不做，保存期即拒
            if !proxy.starts_with("http://") && !proxy.starts_with("https://") {
                bail!("代理地址需以 http:// 或 https:// 开头（SOCKS 暂不支持）");
            }
        }
        if self.custom_headers.len() > MAX_CUSTOM_HEADERS {
            bail!("自定义头超过上限（最多 {MAX_CUSTOM_HEADERS} 条）");
        }
        for (name, value) in &self.custom_headers {
            let name = name.trim();
            if name.is_empty() {
                bail!("自定义头名不能为空");
            }
            if is_reserved_header_name(name) {
                bail!("自定义头不能使用保留头名「{name}」（鉴权头由密钥环 Key 派生，不允许覆盖）");
            }
            // 头值含 CR/LF 等控制字符可注入伪造头，在保存期就拒
            if name.chars().chain(value.chars()).any(char::is_control) {
                bail!("自定义头名/值不能包含控制字符");
            }
        }
        Ok(())
    }
}

/// 值级归一化（幂等；载入路径挂载，同 sanitize_totp / sanitize_workflow
/// 口径）：trim 各字符串字段、钳制 token 上限、丢弃非法自定义头；空名
/// 条目整条丢弃（返回 false）。手改文件里撞保留头名/含控制字符的自定义
/// 头在此静默剔除（不 eprintln）——UI 保存路径由 validate 就地报错，载入
/// 期剔除只是防「带病配置」活到请求期覆盖鉴权头。
pub(crate) fn sanitize_config(entry: &mut AiConfig) -> bool {
    entry.name = entry.name.trim().to_string();
    if entry.name.is_empty() {
        return false;
    }
    entry.endpoint = entry.endpoint.trim().to_string();
    entry.model = entry.model.trim().to_string();
    entry.proxy = entry.proxy.trim().to_string();
    entry.context_window = entry.context_window.clamp(0, MAX_TOKEN_LIMIT);
    // max_output_tokens 的 0 不是合法语义（区别于 context_window 的 0=未知）
    entry.max_output_tokens = entry.max_output_tokens.clamp(1, MAX_TOKEN_LIMIT);
    entry.custom_headers = std::mem::take(&mut entry.custom_headers)
        .into_iter()
        .map(|(name, value)| (name.trim().to_string(), value))
        .filter(|(name, value)| {
            !name.is_empty()
                && !is_reserved_header_name(name)
                && !name.chars().chain(value.chars()).any(char::is_control)
        })
        .take(MAX_CUSTOM_HEADERS)
        .collect();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_config() -> AiConfig {
        AiConfig {
            name: "主力".into(),
            model: "gpt-4o-mini".into(),
            ..Default::default()
        }
    }

    #[test]
    fn provider_serializes_and_unknown_falls_back() {
        // TOML 中枚举序列化为字符串；toml 不支持裸枚举作文档根
        // （UnsupportedType），经包装表往返（TriggerAction 同款）。
        #[derive(Serialize, Deserialize)]
        struct Wrap {
            provider: AiProvider,
        }
        for (provider, text) in [
            (AiProvider::OpenAiCompatible, "openai-compatible"),
            (AiProvider::Anthropic, "anthropic"),
        ] {
            let body = toml::to_string(&Wrap { provider }).unwrap();
            assert!(body.contains(&format!("provider = \"{text}\"")), "{body}");
            let parsed: Wrap = toml::from_str(&body).unwrap();
            assert_eq!(parsed.provider, provider);
        }
        // 手改坏值：serde(other) 兜底为 Unknown，不拖垮整份配置
        let unknown: Wrap = toml::from_str("provider = \"gemini\"").unwrap();
        assert_eq!(unknown.provider, AiProvider::Unknown);
        assert_eq!(unknown.provider.label(), "未知提供商");
        // 默认提供商 = OpenAI 兼容；兜底无端点语义
        assert_eq!(AiProvider::default(), AiProvider::OpenAiCompatible);
        assert_eq!(
            AiProvider::OpenAiCompatible.default_endpoint(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            AiProvider::Anthropic.default_endpoint(),
            "https://api.anthropic.com"
        );
        assert_eq!(AiProvider::Unknown.default_endpoint(), "");
    }

    #[test]
    fn config_defaults_and_validation() {
        // Default 条目（空名/空模型）应被 validate 拒绝（TriggerRule 同款）
        assert!(AiConfig::default().validate().is_err());

        // 最小合法条目：endpoint 空 = 走 provider 默认端点，context_window 0 = 未知
        let config = valid_config();
        assert!(config.validate().is_ok());

        // 空名 / 超长名 / 含 / 或控制字符的名（密钥环账户派生约束）
        for name in [
            "",
            "   ",
            &"名".repeat(MAX_NAME_CHARS + 1),
            "a/b",
            "a\nb",
            "a\0b",
        ] {
            assert!(
                AiConfig {
                    name: name.into(),
                    ..valid_config()
                }
                .validate()
                .is_err(),
                "名称 {name:?} 应拒绝"
            );
        }

        // endpoint：合法 / 超长 / 缺 scheme
        let mut config = valid_config();
        config.endpoint = "https://relay.example.com/v1".into();
        assert!(config.validate().is_ok());
        config.endpoint = format!("https://a{}", "x".repeat(MAX_ENDPOINT_BYTES));
        assert!(config.validate().is_err(), "超长 endpoint 应拒绝");
        config.endpoint = "api.openai.com/v1".into();
        assert!(config.validate().is_err(), "缺 scheme 应拒绝");
        config.endpoint = "  ".into();
        assert!(config.validate().is_ok(), "纯空白 endpoint = 取默认端点");

        // 模型：空 / 超长
        let mut config = valid_config();
        config.model = "  ".into();
        assert!(config.validate().is_err());
        config.model = "m".repeat(MAX_MODEL_CHARS + 1);
        assert!(config.validate().is_err());

        // max_output_tokens = 0 拒绝；context_window = 0（未知）合法
        let mut config = valid_config();
        config.max_output_tokens = 0;
        assert!(config.validate().is_err());
        config.max_output_tokens = 4096;
        config.context_window = 0;
        assert!(config.validate().is_ok());

        // 代理：合法 http / 缺 scheme / socks（v1 不做）
        let mut config = valid_config();
        config.proxy = "http://127.0.0.1:7890".into();
        assert!(config.validate().is_ok());
        config.proxy = "socks5://127.0.0.1:1080".into();
        assert!(config.validate().is_err(), "SOCKS 代理应拒绝");
        config.proxy = "127.0.0.1:7890".into();
        assert!(config.validate().is_err(), "缺 scheme 代理应拒绝");
    }

    #[test]
    fn reserved_header_names_rejected_case_insensitively() {
        for name in [
            "Authorization",
            "AUTHORIZATION",
            "x-api-key",
            "X-Api-Key",
            "anthropic-version",
            "anthropic-beta",
            "content-type",
            "host",
            "content-length",
            " authorization ",
        ] {
            assert!(is_reserved_header_name(name), "{name:?} 应识别为保留头名");
            let mut config = valid_config();
            config.custom_headers = vec![(name.into(), "hijack".into())];
            assert!(config.validate().is_err(), "保留头名 {name:?} 应拒绝");
        }
        assert!(!is_reserved_header_name("X-Team-Route"));

        // 普通自定义头合法
        let mut config = valid_config();
        config.custom_headers = vec![("X-Team-Route".into(), "cn-north".into())];
        assert!(config.validate().is_ok());

        // 空头名 / 控制字符（头注入）/ 超过条数上限
        let mut config = valid_config();
        config.custom_headers = vec![("  ".into(), "v".into())];
        assert!(config.validate().is_err(), "空头名应拒绝");
        config.custom_headers = vec![("X-Ok".into(), "v\r\nX-Evil: 1".into())];
        assert!(config.validate().is_err(), "头值注入换行应拒绝");
        config.custom_headers = (0..=MAX_CUSTOM_HEADERS)
            .map(|index| (format!("X-H{index}"), "v".into()))
            .collect();
        assert!(
            config.validate().is_err(),
            "超过 {MAX_CUSTOM_HEADERS} 条应拒绝"
        );
    }

    #[test]
    fn toml_roundtrip_preserves_all_fields() {
        let config = AiConfig {
            name: "主力".into(),
            provider: AiProvider::Anthropic,
            endpoint: "https://relay.example.com".into(),
            model: "claude-sonnet".into(),
            context_window: 200_000,
            max_output_tokens: 8192,
            proxy: "http://127.0.0.1:7890".into(),
            custom_headers: vec![("X-Team-Route".into(), "cn-north".into())],
            enabled: false,
        };
        let body = toml::to_string_pretty(&config).unwrap();
        assert!(body.contains("provider = \"anthropic\""), "{body}");
        assert!(body.contains("custom_headers"), "{body}");
        let parsed: AiConfig = toml::from_str(&body).unwrap();
        // 二元组经「数组套数组」形态往返不丢字段（pretty 输出会折行，不做字面断言）
        assert_eq!(parsed, config);

        // 旧文件缺字段 → serde(default) 补齐
        let legacy: AiConfig = toml::from_str("name = 'x'\nmodel = 'm'\n").unwrap();
        assert_eq!(legacy.provider, AiProvider::OpenAiCompatible);
        assert_eq!(legacy.max_output_tokens, 4096);
        assert_eq!(legacy.context_window, 0);
        assert!(legacy.enabled);
        assert!(legacy.custom_headers.is_empty());
    }

    #[test]
    fn sanitize_config_trims_clamps_and_drops_bad_parts() {
        // 空名条目整条丢弃
        let mut entry = AiConfig {
            name: "   ".into(),
            model: "m".into(),
            ..Default::default()
        };
        assert!(!sanitize_config(&mut entry));

        // trim 各字段、钳制 token 上限、剔除保留头/空名头/控制字符头、截断超量头
        let mut entry = AiConfig {
            name: "  主力  ".into(),
            endpoint: " https://relay.example.com/ ".into(),
            model: "  m  ".into(),
            proxy: " http://127.0.0.1:7890 ".into(),
            context_window: 99_999_999,
            max_output_tokens: 0,
            custom_headers: vec![
                (" authorization ".into(), "hijack".into()),
                ("  ".into(), "empty-name".into()),
                ("X-Ok".into(), "v\r\nbad".into()),
                ("  X-Trim  ".into(), "kept".into()),
            ],
            ..Default::default()
        };
        assert!(sanitize_config(&mut entry));
        assert_eq!(entry.name, "主力");
        assert_eq!(entry.endpoint, "https://relay.example.com/");
        assert_eq!(entry.model, "m");
        assert_eq!(entry.proxy, "http://127.0.0.1:7890");
        assert_eq!(entry.context_window, MAX_TOKEN_LIMIT);
        assert_eq!(entry.max_output_tokens, 1);
        assert_eq!(entry.custom_headers, vec![("X-Trim".into(), "kept".into())]);
        // 幂等：sanitize 后再跑一次结果不变
        let once = entry.clone();
        assert!(sanitize_config(&mut entry));
        assert_eq!(entry, once);
    }
}
