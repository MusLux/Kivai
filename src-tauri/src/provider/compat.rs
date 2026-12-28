//! 服务商兼容参数表。
//!
//! 同一个线上协议（这里是 OpenAI 兼容）下，各家仍有一小撮私有约定：要不要回传
//! `reasoning_content`、关思考时写哪个字段、流式响应认不认 `stream_options`。
//! 这些差异跟着**服务商**走，不跟模型走——同一个模型挂在两个服务商上，字段可能
//! 完全不一样。
//!
//! 放在一张表里而不是散在适配器里判断，有两个好处：
//!
//! 1. 加一个服务商只改这张表，不动翻译层的流程；
//! 2. 以后要按接入点覆盖（用户自己的兼容实现），有地方挂。
//!
//! **只放已经实测过的差异**。没见过的服务商一律走默认值，不按模型名猜。

use crate::domain::Protocol;
use serde_json::{json, Value};

/// 关思考时请求体里要写的字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThinkingOff {
    /// 千问云（DashScope 兼容模式）/ 硅基流动：`"enable_thinking": false`
    EnableThinkingFalse,
    /// DeepSeek / 智谱：`"thinking": {"type": "disabled"}`
    ThinkingTypeDisabled,
}

impl ThinkingOff {
    /// 转成请求体里的「键 + 值」。值每次现构造，调用方直接塞进 body。
    pub fn body_field(self) -> (&'static str, Value) {
        match self {
            Self::EnableThinkingFalse => ("enable_thinking", json!(false)),
            Self::ThinkingTypeDisabled => ("thinking", json!({ "type": "disabled" })),
        }
    }
}

/// 一个接入点的兼容参数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compat {
    /// 历史消息里的 assistant 轮是否必须回传 `reasoning_content`。
    ///
    /// 目前只有 DeepSeek 系有硬校验：缺键、空串都可能 400（见
    /// [`crate::provider::openai`] 里的占位串）。
    pub reasoning_echo: bool,
    /// 关思考时写哪个扩展字段；`None` = 不认识的域名，原样不写。
    ///
    /// **不能一律塞**：多数兼容实现会把不认识的键直接 400 掉，宁可让它多想几秒。
    pub thinking_off: Option<ThinkingOff>,
    /// 流式请求是否带 `stream_options.include_usage`（状态栏的 tok/s 靠它）。
    ///
    /// 默认带；已知不认的服务商在这里关掉，省掉一次必然失败的请求。
    /// 未知服务商带错时，翻译层会看 400 的响应体决定要不要去掉重试一次。
    pub stream_usage: bool,
}

impl Default for Compat {
    fn default() -> Self {
        Self {
            reasoning_echo: false,
            thinking_off: None,
            stream_usage: true,
        }
    }
}

/// 按「协议 + 接入点地址」解析兼容参数。
///
/// 只看域名，不看模型名：同一个模型可能挂在两个服务商上，字段跟着服务商走。
pub fn resolve(protocol: Protocol, base_url: &str) -> Compat {
    let mut compat = Compat::default();
    // 这些私有字段都属于 OpenAI 兼容协议；Ollama 原生有自己的请求形状。
    if !matches!(protocol, Protocol::OpenAi) {
        return compat;
    }

    let lower = base_url.trim().to_ascii_lowercase();
    let host = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);

    // 用 starts_with 而不是相等：地址可能带端口、路径或查询串。
    if host.starts_with("dashscope.aliyuncs.com")
        || host.starts_with("dashscope-intl.aliyuncs.com")
        || host.starts_with("api.siliconflow.cn")
        // 千问 Token Plan 国内端点（新域名，以及仍在用的旧域名）。
        || host.starts_with("token-plan.maas.qianwenaiapi.com")
        || host.starts_with("token-plan.cn-beijing.maas.aliyuncs.com")
    {
        compat.thinking_off = Some(ThinkingOff::EnableThinkingFalse);
    }
    if host.starts_with("api.deepseek.com") || host.starts_with("open.bigmodel.cn") {
        compat.thinking_off = Some(ThinkingOff::ThinkingTypeDisabled);
    }

    compat.reasoning_echo = host.starts_with("api.deepseek.com");
    compat
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deepseek_echoes_reasoning_and_disables_thinking_with_type_field() {
        let c = resolve(Protocol::OpenAi, "https://api.deepseek.com/v1");
        assert!(c.reasoning_echo);
        assert_eq!(c.thinking_off, Some(ThinkingOff::ThinkingTypeDisabled));
        assert!(c.stream_usage);
    }

    #[test]
    fn dashscope_and_siliconflow_use_enable_thinking() {
        for url in [
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
            "https://api.siliconflow.cn/v1",
            "https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1",
            "https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1",
        ] {
            let c = resolve(Protocol::OpenAi, url);
            assert!(!c.reasoning_echo, "{url}");
            assert_eq!(
                c.thinking_off,
                Some(ThinkingOff::EnableThinkingFalse),
                "{url}"
            );
        }
    }

    #[test]
    fn zhipu_uses_thinking_type_but_does_not_echo_reasoning() {
        let c = resolve(Protocol::OpenAi, "https://open.bigmodel.cn/api/paas/v4");
        assert!(!c.reasoning_echo);
        assert_eq!(c.thinking_off, Some(ThinkingOff::ThinkingTypeDisabled));
    }

    #[test]
    fn unknown_host_and_ollama_keep_defaults() {
        for (protocol, url) in [
            (Protocol::OpenAi, "https://example.com/v1"),
            (Protocol::Ollama, "https://api.deepseek.com"),
        ] {
            let c = resolve(protocol, url);
            assert!(!c.reasoning_echo, "{url}");
            assert_eq!(c.thinking_off, None, "{url}");
            assert!(c.stream_usage, "{url}");
        }
    }

    #[test]
    fn scheme_and_case_do_not_matter() {
        let c = resolve(Protocol::OpenAi, "HTTPS://API.DEEPSEEK.COM/v1");
        assert!(c.reasoning_echo);
        let c = resolve(Protocol::OpenAi, "http://api.siliconflow.cn");
        assert_eq!(c.thinking_off, Some(ThinkingOff::EnableThinkingFalse));
    }

    #[test]
    fn body_fields_have_the_expected_shape() {
        assert_eq!(
            ThinkingOff::EnableThinkingFalse.body_field(),
            ("enable_thinking", json!(false))
        );
        assert_eq!(
            ThinkingOff::ThinkingTypeDisabled.body_field(),
            ("thinking", json!({ "type": "disabled" }))
        );
    }
}
