//! 传输层：两种连接长同一个样子，上层（[`super::client`]）不用知道底下是什么。
//!
//! ## 为什么 `request` 自己等响应
//!
//! 两种传输的请求-响应配对方式完全不同（stdio 靠 id 在同一个管道里分流，HTTP 靠
//! 一次请求一个响应流），但「发一条请求、拿回它的 result」这件事是一样的。把配对
//! 关在各自的实现里，client 那一层就只剩 MCP 语义（初始化、列工具、调工具）。
//!
//! ## 超时和取消
//!
//! `request` 收取消令牌：用户按 Esc 时正在等的那条请求要立刻放手，否则界面上的
//! 停止按钮会一直转到服务器的超时。等太久也按失败收场（[`REQUEST_TIMEOUT`]）——
//! 一条永远不回的 MCP 请求会把整轮对话挂死，而用户没有任何办法把它弄回来。

use serde_json::Value;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// 一条请求最多等多久。
///
/// 两分钟和跑命令的默认上限是同一个量级：MCP 工具可能就是一次网络搜索、一次
/// 数据库查询。再长就不该在这一轮里同步等了（那是「后台跑 + 回头取结果」的事）。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    /// 发一条请求，等它自己的响应。
    async fn request(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<Value, String>;

    /// 发一条通知（不要响应）。
    async fn notify(&self, method: &str, params: Value) -> std::result::Result<(), String>;

    /// 收工。之后这个连接不该再被使用。
    async fn close(&self);
}

/// 把一条请求的三种失败说清楚：服务器回了错、用户中断了、等太久了。
pub fn wait_error(method: &str, why: &str) -> String {
    format!("MCP 请求 {method} {why}")
}
