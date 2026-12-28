//! 「这个模型能不能聊天」的**本次运行**记忆。
//!
//! 起因是一条真实的路：用户在设置里把图像模型选成了对话模型。服务商回了一条
//! 400，界面把原话显示出来——这没问题，但**每一轮都再撞一次同样的 400** 就没
//! 必要了。所以这里只做一件事：用户真的发过一次请求之后，把结论记在内存里；
//! 下一次直接拿上一次的服务商原话报错，连请求都不发。
//!
//! ## 为什么只活在内存里、十分钟就忘
//!
//! 这里以前是一张 SQLite 表，结论跨重启保留。2026-11-26 它把用户卡了一整晚：
//! 一条 `reasoning_content` 的 400 在代码修好之前被记成「模型不能聊天」，之后
//! 每轮都拿缓存直接挡回去——代码改了、包也重出了，请求却一次都没发出去。
//!
//! 结论是：**这个缓存只该省掉「同一分钟内重复撞墙」，不该拥有跨会话的否决权。**
//! 所以改成：
//!
//! - 进程内、十分钟过期，重启即清；
//! - 键是 `(协议, 地址, 模型)`：地址一改，旧结论自然不再命中，不需要清理钩子；
//! - 只在**结构化错误分类**说「模型不能聊天」时写（见 [`crate::error::FailureKind`]），
//!   不再从错误文案里反解状态码。
//!
//! 成功的结论不记：没有失败记录就是正常对话，记一笔也不会被读。

use crate::domain::Protocol;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// 一条失败结论最多挡十分钟。够躲开「用户连点几次发送」这种重复撞墙，
/// 又不至于让一次误判拖住一整天。
const TTL: Duration = Duration::from_secs(10 * 60);
/// 同时记住的失败最多这么多条，防止长时间运行后无限增长。
const MAX_ENTRIES: usize = 32;

#[derive(Default)]
struct Table {
    entries: HashMap<String, (String, Instant)>,
}

fn table() -> &'static Mutex<Table> {
    static TABLE: OnceLock<Mutex<Table>> = OnceLock::new();
    TABLE.get_or_init(Default::default)
}

/// 缓存键。协议和地址一起进键：同一个模型名挂在不同接入点上，能力结论无关。
fn key(base_url: &str, protocol: Protocol, model: &str) -> String {
    format!(
        "{}|{}|{}",
        protocol.as_str(),
        base_url.trim_end_matches('/').to_ascii_lowercase(),
        model
    )
}

/// 上一次这个「地址 + 模型」聊天失败时服务商给的原话。
///
/// `None` = 没记录过、过期了，或者上一次是成功的。三种都按「正常发请求」处理。
pub fn failure(base_url: &str, protocol: Protocol, model: &str) -> Option<String> {
    let mut t = table().lock().ok()?;
    let k = key(base_url, protocol, model);
    match t.entries.get(&k) {
        Some((msg, at)) if at.elapsed() < TTL => Some(msg.clone()),
        // 过期的顺手扔掉，别让它占着位置。
        Some(_) => {
            t.entries.remove(&k);
            None
        }
        None => None,
    }
}

/// 这个模型聊天成功了：旧结论作废。
pub fn record_success(base_url: &str, protocol: Protocol, model: &str) {
    if let Ok(mut t) = table().lock() {
        t.entries.remove(&key(base_url, protocol, model));
    }
}

/// 记下「这个模型不能聊天」以及服务商的原话。
///
/// **只该在失败分类是 [`crate::error::FailureKind::ModelUnavailable`] 时调用**：
/// Key、余额、限流、网络问题记下来会在用户改好配置之后继续挡着他。
pub fn record_failure(base_url: &str, protocol: Protocol, model: &str, message: &str) {
    let Ok(mut t) = table().lock() else { return };
    let k = key(base_url, protocol, model);
    // 满了先清掉最早的（保留最可能还有效的那些）。
    if t.entries.len() >= MAX_ENTRIES && !t.entries.contains_key(&k)
        && let Some(oldest) = t
            .entries
            .iter()
            .min_by_key(|(_, (_, at))| *at)
            .map(|(k, _)| k.clone())
    {
        t.entries.remove(&oldest);
    }
    t.entries.insert(k, (message.to_string(), Instant::now()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_record_means_no_block() {
        assert_eq!(failure("https://test-empty.example/v1", Protocol::OpenAi, "m1"), None);
    }

    #[test]
    fn a_failure_is_replayed_verbatim() {
        let (base, proto) = ("https://test-replay.example/v1", Protocol::OpenAi);
        let msg = "发起对话失败：https://api.example.com/v1/chat/completions 返回 HTTP 400。\n该模型不支持对话。";
        record_failure(base, proto, "agnes-image-2.1-flash", msg);
        assert_eq!(
            failure(base, proto, "agnes-image-2.1-flash").as_deref(),
            Some(msg)
        );
        // 别的模型、别的地址、别的协议都不受影响
        assert_eq!(failure(base, proto, "chat-model"), None);
        assert_eq!(failure("https://other.example/v1", proto, "agnes-image-2.1-flash"), None);
        assert_eq!(failure(base, Protocol::Ollama, "agnes-image-2.1-flash"), None);
    }

    #[test]
    fn a_later_success_clears_the_failure() {
        let (base, proto) = ("https://test-success.example/v1", Protocol::OpenAi);
        record_failure(base, proto, "m1", "400");
        record_success(base, proto, "m1");
        assert_eq!(failure(base, proto, "m1"), None);
    }

    /// 地址末尾的斜杠不该把同一个接入点分成两条记录。
    #[test]
    fn trailing_slash_does_not_split_the_key() {
        record_failure("https://test-slash.example/v1/", Protocol::OpenAi, "m2", "400");
        assert_eq!(
            failure("https://test-slash.example/v1", Protocol::OpenAi, "m2").as_deref(),
            Some("400")
        );
    }
}
