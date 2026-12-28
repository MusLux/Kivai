//! Streamable HTTP 传输：POST 一条 JSON-RPC，响应可能是 JSON，也可能是一段 SSE。
//!
//! ## 形状
//!
//! 官方规范（Streamable HTTP）里：
//!
//! - 每条客户端消息是一次 `POST`，`Accept` 同时写 `application/json` 和
//!   `text/event-stream`；
//! - 服务器可以回一个 JSON body，也可以回 `text/event-stream`，把响应作为 SSE 的
//!   `data:` 发回来（还可能夹着它自己的通知）；
//! - `initialize` 的响应头里可能带 `Mcp-Session-Id`，之后的每一次请求都要带回去。
//!
//! 本版**不做 GET 长连接**（那是服务器主动推 `tools/list_changed` 用的）。理由：
//! 每一轮对话都会重新连、重新列工具，`list_changed` 在下一条消息里自然会生效。
//! 少一条常驻连接，就少一处「窗口关了它还活着」的麻烦。
//!
//! ## SSE 里不只有我们要的那条
//!
//! 服务器完全可以在同一条事件流里先发一条通知、再发响应。所以这里**按 id 认**，
//! 认到就返回；流断了还没认到就是失败，不能拿空结果顶上。

use super::protocol;
use super::transport::{Transport, REQUEST_TIMEOUT, wait_error};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio_util::sync::CancellationToken;

pub struct HttpTransport {
    client: reqwest::Client,
    url: String,
    headers: HeaderMap,
    /// `initialize` 之后服务器给的会话 id。
    session: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl HttpTransport {
    pub fn new(
        client: reqwest::Client,
        url: &str,
        headers: &BTreeMap<String, String>,
    ) -> std::result::Result<Self, String> {
        let mut map = HeaderMap::new();
        for (k, v) in headers {
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|_| format!("请求头名字「{k}」不合法。"))?;
            let value =
                HeaderValue::from_str(v).map_err(|_| format!("请求头「{k}」的值不合法。"))?;
            map.insert(name, value);
        }
        Ok(Self {
            client,
            url: url.to_string(),
            headers: map,
            session: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    fn build(&self, body: &Value) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .post(&self.url)
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .headers(self.headers.clone())
            .json(body);
        if let Ok(session) = self.session.lock()
            && let Some(id) = session.as_deref()
        {
            req = req.header("Mcp-Session-Id", id);
        }
        req
    }

    fn remember_session(&self, resp: &reqwest::Response) {
        if let Some(v) = resp.headers().get("Mcp-Session-Id")
            && let Ok(s) = v.to_str()
            && !s.is_empty()
            && let Ok(mut guard) = self.session.lock()
        {
            *guard = Some(s.to_string());
        }
    }

    async fn post(&self, body: &Value) -> std::result::Result<reqwest::Response, String> {
        let resp = self
            .build(body)
            .send()
            .await
            .map_err(|e| format!("连不上 MCP 服务器 `{}`：{e}", self.url))?;
        self.remember_session(&resp);
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let body = body.chars().take(500).collect::<String>();
            return Err(format!(
                "MCP 服务器 `{}` 返回 HTTP {status}{}",
                self.url,
                if body.trim().is_empty() {
                    "。".to_string()
                } else {
                    format!("：{body}")
                }
            ));
        }
        Ok(resp)
    }
}

#[async_trait::async_trait]
impl Transport for HttpTransport {
    async fn request(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = protocol::request(id, method, params);

        let work = async {
            let resp = self.post(&body).await?;
            let is_sse = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.contains("text/event-stream"))
                .unwrap_or(false);

            if !is_sse {
                let v: Value = resp
                    .json()
                    .await
                    .map_err(|e| format!("MCP 服务器回了看不懂的响应：{e}"))?;
                return match v.as_array() {
                    // JSON-RPC 批量响应（规范允许）
                    Some(items) => items
                        .iter()
                        .find_map(|item| protocol::take_response(item, id))
                        .unwrap_or_else(|| {
                            Err("MCP 服务器的批量响应里没有这条请求的结果。".into())
                        }),
                    None => protocol::take_response(&v, id)
                        .unwrap_or_else(|| Err("MCP 服务器回的 id 对不上。".into())),
                };
            }

            let mut stream = resp.bytes_stream().eventsource();
            while let Some(event) = stream.next().await {
                let event = event.map_err(|e| format!("读 MCP 服务器的事件流失败：{e}"))?;
                if event.data.trim().is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(&event.data) else {
                    continue;
                };
                if let Some(res) = protocol::take_response(&v, id) {
                    return res;
                }
            }
            Err("MCP 服务器把事件流关了，但没给出这条请求的结果。".into())
        };

        tokio::select! {
            got = work => got.map_err(|e| format!("{method}：{e}")),
            _ = cancel.cancelled() => Err(wait_error(method, "被中断了，没有等到结果。")),
            _ = tokio::time::sleep(REQUEST_TIMEOUT) => {
                Err(wait_error(method, &format!("等了 {} 秒没有响应。", REQUEST_TIMEOUT.as_secs())))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> std::result::Result<(), String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = protocol::notification(method, params);
        let _ = id;
        self.post(&body)
            .await
            .map(|_| ())
            .map_err(|e| format!("{method}：{e}"))
    }

    async fn close(&self) {
        // 规范允许 DELETE 结束会话。不是所有服务器都实现，失败就算了——
        // 它是一句「我先走了」，不是关连接的前提。
        let session = self.session.lock().ok().and_then(|s| s.clone());
        if let Some(session) = session {
            let _ = self
                .client
                .delete(&self.url)
                .header("Mcp-Session-Id", session)
                .timeout(std::time::Duration::from_secs(3))
                .send()
                .await;
        }
    }
}
