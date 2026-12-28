//! 中转的 HTTP 面：一个最小的、只监听 `127.0.0.1` 的 MCP Server。
//!
//! 没有引 axum：这里只有三条路径、一种编码（JSON）、一个方法（POST），
//! 用 hyper 的 `http1` 直接服务，依赖最少，出问题时也容易看清是哪一层坏了。
//!
//! ## 两个入口、两种令牌
//!
//! - `/agent/mcp`：给 Worker 用，只暴露「领活 / 交卷」两件事；
//! - `/kivai/mcp`：给别的编排方用，能看全部任务、回答、取消；
//! - `/health`：不需要令牌，只回「在不在」。
//!
//! 令牌不对就 401，插件没开就 503——**在碰库之前**就拒绝，插件关着时
//! 对端连「看一眼」都做不到。
//!
//! ## 无状态
//!
//! 不要求 `Mcp-Session-Id`，也不存会话。Worker 的身份每次随工具参数带上，
//! 断线重连不需要恢复会话；这也是为什么 `relay_work_next` 每次都把
//! `claimToken` 再给一遍。

use crate::relay::db::Task;
use crate::relay::{db, RelayManager};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

const MAX_BODY: usize = 8 * 1024 * 1024;
/// 连上来之后迟迟不发完整请求头：断开。回环上不该有这种慢客户端。
const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
/// 读请求体最多等这么久。声明了超长长度的请求在收之前就被拒。
const BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// 中转自己说话的协议版本。只用到 `initialize` / `ping` / `tools/list` /
/// `tools/call`，这几件事在下列版本里语义一致，所以认识的版本原样回报，
/// 不认识的（未来的、或写错的）回报这个最新的，由客户端决定是否继续。
const PROTOCOL_VERSION: &str = "2025-06-18";
const KNOWN_PROTOCOLS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];

/// 不能把客户端报的版本原样回声：那等于假装支持它。MCP 规定服务器只回自己
/// 支持的版本，不同意的一方负责断开。
fn negotiate_protocol(requested: Option<&str>) -> &'static str {
    match requested {
        Some(v) => KNOWN_PROTOCOLS
            .iter()
            .copied()
            .find(|k| *k == v)
            .unwrap_or(PROTOCOL_VERSION),
        None => PROTOCOL_VERSION,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Agent,
    Orchestrator,
}

/// 正在跑的中转。`shutdown` 之后端口立刻不再接受新连接。
pub struct ServerHandle {
    pub port: u16,
    cancel: CancellationToken,
    join: tokio::task::JoinHandle<()>,
}

impl ServerHandle {
    pub async fn shutdown(self) {
        self.cancel.cancel();
        let _ = self.join.await;
    }
}

/// 绑定端口并开跑。首选端口被占用时退回系统分配。
pub async fn bind(manager: RelayManager, preferred: u16) -> Result<ServerHandle, String> {
    let listener = match TcpListener::bind(("127.0.0.1", preferred)).await {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| format!("中转端口都绑不上：{e}"))?,
        Err(e) => return Err(format!("中转端口绑定失败：{e}")),
    };
    let port = listener
        .local_addr()
        .map_err(|e| format!("读不到中转端口：{e}"))?
        .port();
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let join = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let mgr = manager.clone();
                    tokio::spawn(async move {
                        serve_one(stream, mgr).await;
                    });
                }
            }
        }
    });
    Ok(ServerHandle { port, cancel, join })
}

async fn serve_one(stream: TcpStream, manager: RelayManager) {
    let io = TokioIo::new(stream);
    let service = service_fn(move |req| {
        let mgr = manager.clone();
        async move { handle(req, mgr).await }
    });
    // 一个客户端可能长期挂着（keep-alive），但我们不主动升级、不读大文件，
    // 出错直接断开即可。请求头有超时：连上来不说话的连接不用一直占着。
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder.timer(TokioTimer::new());
    builder.header_read_timeout(HEADER_TIMEOUT);
    let _ = builder.serve_connection(io, service).await;
}

type Resp = Response<Full<Bytes>>;

async fn handle(req: Request<hyper::body::Incoming>, manager: RelayManager) -> Result<Resp, Infallible> {
    let path = req.uri().path().to_string();
    let method = req.method().clone();

    // 挡 DNS rebinding：恶意网页可以把一个域名解析到 127.0.0.1 再来打这个端口，
    // 但浏览器的 Host 头仍是那个域名。放在 `/health` 之前，连「在不在」都不告诉它。
    if !host_allowed(&req) {
        return Ok(json_response(
            StatusCode::FORBIDDEN,
            json!({
                "error": "forbidden_host",
                "message": "只接受发往本机回环地址的请求。",
            }),
        ));
    }

    if path == "/health" {
        return Ok(json_response(
            StatusCode::OK,
            json!({
                "ok": true,
                "enabled": manager.is_enabled(),
                "service": "kivai-relay",
            }),
        ));
    }

    let role = match path.as_str() {
        "/agent/mcp" | "/mcp" => Role::Agent,
        "/kivai/mcp" => Role::Orchestrator,
        _ => {
            return Ok(json_response(
                StatusCode::NOT_FOUND,
                json!({ "error": "not_found" }),
            ));
        }
    };

    // 插件关着：任何 MCP 请求都不处理。放在令牌检查前面——对端拿旧配置来问
    // 「关了吗」，得到的应该是「关了」，而不是「令牌错了」。
    if !manager.is_enabled() {
        return Ok(json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "relay_disabled", "message": "中转插件没有开启。" }),
        ));
    }

    if method != Method::POST {
        return Ok(json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "error": "method_not_allowed" }),
        ));
    }

    let expected = match role {
        Role::Agent => manager.config().worker_token,
        Role::Orchestrator => manager.config().orchestrator_token,
    };
    if !authorized(&req, &expected) {
        return Ok(json_response(
            StatusCode::UNAUTHORIZED,
            json!({
                "error": "unauthorized",
                "message": "令牌无效。如果 Kivai 这边重置过中转或重新安装过，\
                            请到「本机 Agent 中转 → 详情」重新导入连接器。",
            }),
        ));
    }

    let body = match read_body(req).await {
        Ok(b) => b,
        Err(msg) => {
            return Ok(json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": "bad_request", "message": msg }),
            ));
        }
    };
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return Ok(json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "invalid_json" }),
        ));
    };

    if let Some(reply) = dispatch(value, role, &manager) {
        return Ok(json_response(StatusCode::OK, reply));
    }
    // 通知没有 id，MCP 规定回 202 即可。
    Ok(Response::builder()
        .status(StatusCode::ACCEPTED)
        .body(Full::new(Bytes::new()))
        .unwrap())
}

fn host_allowed<B>(req: &Request<B>) -> bool {
    req.headers()
        .get(hyper::header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(host_is_loopback)
}

/// 只认 `127.0.0.1[:port]`、`localhost[:port]`、`[::1][:port]`（大小写不敏感）。
/// 缺失或看不懂的 Host 一律不认——回环上的正常客户端都会带 Host。
fn host_is_loopback(host: &str) -> bool {
    let host = host.trim();
    if let Some(rest) = host.strip_prefix('[') {
        let Some((addr, tail)) = rest.split_once(']') else {
            return false;
        };
        let port_ok = tail.is_empty() || tail.strip_prefix(':').is_some_and(is_port);
        return addr.eq_ignore_ascii_case("::1") && port_ok;
    }
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    if port.is_some_and(|p| !is_port(p)) {
        return false;
    }
    name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1"
}

fn is_port(port: &str) -> bool {
    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
}

fn authorized(req: &Request<hyper::body::Incoming>, token: &str) -> bool {
    let Some(value) = req.headers().get(hyper::header::AUTHORIZATION) else {
        return false;
    };
    let Ok(text) = value.to_str() else {
        return false;
    };
    text.strip_prefix("Bearer ")
        .map(|t| constant_time_eq(t.trim().as_bytes(), token.as_bytes()))
        .unwrap_or(false)
}

/// 没引 constant_time_eq 这种小依赖：令牌比较被计时攻击的前提是攻击者能在
/// 本机同进程外反复计时，而这里本来就只监听回环。仍然写成不提前返回的形式，
/// 让「看起来像凭据」的代码保持一致的写法。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn read_body(req: Request<hyper::body::Incoming>) -> Result<Vec<u8>, String> {
    // 先看声明长度：声称超限的请求连收都不收。
    let declared = req
        .headers()
        .get(hyper::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > MAX_BODY as u64) {
        return Err("请求体过大。".into());
    }
    // 没声明长度（chunked）时边收边数，超过上限立刻停；整个读取有时限。
    let body = Limited::new(req.into_body(), MAX_BODY);
    let collected = tokio::time::timeout(BODY_TIMEOUT, body.collect())
        .await
        .map_err(|_| "读请求体超时。".to_string())?
        .map_err(|e| {
            if e.downcast_ref::<http_body_util::LengthLimitError>().is_some() {
                "请求体过大。".to_string()
            } else {
                format!("读请求体失败：{e}")
            }
        })?;
    Ok(collected.to_bytes().to_vec())
}

/// 处理一条 JSON-RPC。返回 `None` 表示这是通知。
fn dispatch(value: Value, role: Role, manager: &RelayManager) -> Option<Value> {
    let id = value.get("id").cloned();
    let method = value.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = value.get("params").cloned().unwrap_or(json!({}));

    // 通知：没有 id。`initialize` 之后客户端一定会发 `notifications/initialized`。
    if id.is_none() {
        return None;
    }
    let id = id.unwrap();

    let result = match method {
        "initialize" => {
            let protocol = negotiate_protocol(params.get("protocolVersion").and_then(|v| v.as_str()));
            Ok(json!({
                "protocolVersion": protocol,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "kivai-relay",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": instructions(role),
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_defs(role) })),
        "tools/call" => call_tool(&params, role, manager),
        other => Err((-32601, format!("不支持的方法：{other}"))),
    };

    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }),
    })
}

fn instructions(role: Role) -> &'static str {
    match role {
        Role::Agent => {
            "这是 Kivai 的外部任务中转。用 relay_work_next 领取任务；\
             领取后把 claimToken 原样保存，交进度/结果都用 relay_submit_result 并带上它。\
             你在这台机器上的权限、工作目录由你自己决定，Kivai 不管控。"
        }
        Role::Orchestrator => {
            "这是 Kivai 的外部任务中转（编排视角）。可以查看、回答、取消任务，\
             派活请直接调用 Kivai 自己的工具。"
        }
    }
}

fn tool_defs(role: Role) -> Vec<Value> {
    match role {
        Role::Agent => vec![
            json!({
                "name": "relay_work_next",
                "description": "领取下一条任务，或者取回你手上还没交卷的那一条。\
                    返回里带 claimToken：之后所有 relay_submit_result 都要带上它。\
                    answer 不为空时，那是 Kivai 对你上一次问题的回答。\
                    如果返回 idle，就说明现在没有活，过一会儿再来问。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "worker": {
                            "type": "string",
                            "description": "你的名字，固定不变，例如 claude-code、cursor。"
                        }
                    },
                    "required": ["worker"]
                }
            }),
            json!({
                "name": "relay_submit_result",
                "description": "交回进度、问题或最终结果。\
                    每交一次都算一次心跳；status=working 时带上 progress 说明当前做到哪。\
                    status=input_required 时用 question 提问；之后重新调用 relay_work_next，\
                    回答在返回的 answer 字段里，不要交 working 去等回答。\
                    status=completed/failed 是终态，之后这条任务不再属于你。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "worker": { "type": "string" },
                        "task_id": { "type": "string" },
                        "claim_token": { "type": "string" },
                        "status": {
                            "type": "string",
                            "enum": ["working", "input_required", "completed", "failed"]
                        },
                        "progress": {
                            "type": "string",
                            "description": "做到哪一步了。working 时至少给这个；只写一两句，上限 4K 字。"
                        },
                        "result": {
                            "type": "string",
                            "description": "最终结果。completed 时必填；可以直接写正文，也可以写产物路径。正文超过 512K 字请落成文件，交路径和摘要。"
                        },
                        "error": {
                            "type": "string",
                            "description": "failed 时说明原因。超过 512K 字请落成文件，交路径和简短原因。"
                        },
                        "question": {
                            "type": "string",
                            "description": "input_required 时必填。写清楚要 Kivai 决定什么；超过 32K 字请只留决定点。"
                        },
                        "eta_minutes": {
                            "type": "integer",
                            "description": "可选：更新预计还要多久（分钟）。"
                        },
                        "artifacts": {
                            "type": "array",
                            "description": "可选：产物清单。只交文件名、路径、大小和类型——不要把文件内容塞进来，Kivai 不读文件，只把路径原样展示给用户。",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "name": {
                                        "type": "string",
                                        "description": "文件名，例如 报告.pdf。"
                                    },
                                    "mime": { "type": "string" },
                                    "path": {
                                        "type": "string",
                                        "description": "文件在本机上的完整路径。"
                                    },
                                    "size": {
                                        "type": "integer",
                                        "description": "字节数。"
                                    }
                                },
                                "required": ["name"]
                            }
                        }
                    },
                    "required": ["worker", "task_id", "claim_token", "status"]
                }
            }),
        ],
        Role::Orchestrator => vec![
            json!({
                "name": "relay_list_tasks",
                "description": "列出中转里的任务，可按状态过滤。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "status": {
                            "type": "string",
                            "enum": ["queued", "working", "input_required", "completed", "failed", "canceled"]
                        }
                    }
                }
            }),
            json!({
                "name": "relay_answer",
                "description": "回答一条 input_required 的任务。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "answer": { "type": "string" }
                    },
                    "required": ["task_id", "answer"]
                }
            }),
            json!({
                "name": "relay_cancel",
                "description": "取消一条还没结束的任务。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string" },
                        "reason": { "type": "string" }
                    },
                    "required": ["task_id"]
                }
            }),
        ],
    }
}

fn call_tool(params: &Value, role: Role, manager: &RelayManager) -> Result<Value, (i64, String)> {
    let name = params
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or((-32602, "缺少工具名。".to_string()))?;
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    let inner = match (role, name) {
        (Role::Agent, "relay_work_next") => agent_work_next(&args, manager),
        (Role::Agent, "relay_submit_result") => agent_submit(&args, manager),
        (Role::Orchestrator, "relay_list_tasks") => orchestrator_list(&args, manager),
        (Role::Orchestrator, "relay_answer") => orchestrator_answer(&args, manager),
        (Role::Orchestrator, "relay_cancel") => orchestrator_cancel(&args, manager),
        _ => Err(format!("这个入口不提供工具 {name}。")),
    };
    // MCP 的约定：工具自身的失败也走 result，`isError` 标出来，让模型能读到
    // 错误并按提示改参数——而不是把它当成传输层故障。
    Ok(match inner {
        Ok(value) => json!({
            "content": [{ "type": "text", "text": value.to_string() }],
            "isError": false,
        }),
        Err(message) => json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true,
        }),
    })
}

fn agent_work_next(args: &Value, manager: &RelayManager) -> Result<Value, String> {
    let worker = worker_name(args)?;
    // 记一笔最近在线，看板显示用。写失败不影响领活。
    let _ = manager.with_db(|c| db::touch_worker(c, &worker));
    // 先看手上还有没有没交卷的：Worker 中途重连、同一个任务问第二次，都走这里。
    if let Some((task, token)) = manager.with_db(|c| db::active_claim(c, &worker))? {
        let check = manager.with_db(|c| db::open_query(c, &task))?;
        let answer = manager.with_db(|c| db::answer_of(c, &task.id))?;
        return Ok(assigned(&task, &token, check, answer.as_deref()));
    }
    let now = crate::db::now_ms();
    let claimed = manager.with_db_mut(|c| db::claim_next(c, &worker, now))?;
    match claimed {
        Some((task, token)) => {
            // 领取把状态从 queued 改成了 working，看板要跟着动。
            let _ = crate::relay::emit_changed_external(manager);
            Ok(assigned(&task, &token, None, None))
        }
        None => Ok(json!({
            "state": "idle",
            "message": "现在没有待领取的任务。过几分钟再调用一次 relay_work_next。",
        })),
    }
}

fn assigned(
    task: &Task,
    token: &str,
    check_in: Option<String>,
    answer: Option<&str>,
) -> Value {
    json!({
        "state": "assigned",
        "claimToken": token,
        "task": {
            "id": task.id,
            "title": task.title,
            "instructions": task.instructions,
            "payload": task.payload,
            "status": task.status,
            "etaAt": task.eta_at,
            "progress": task.progress,
            "question": task.question,
            "attempt": task.attempts,
            "maxAttempts": task.max_attempts,
        },
        "answer": answer,
        "checkIn": check_in,
        "next": "干完用 relay_submit_result 交卷（带 claimToken）。\
                 answer 不为空时先看回答再继续；checkIn 不为空时回一条 status=working 的进度。\
                 提问后不要交 working 等回答，重新调用 relay_work_next 取 answer。",
    })
}

fn agent_submit(args: &Value, manager: &RelayManager) -> Result<Value, String> {
    let worker = worker_name(args)?;
    let task_id = str_arg(args, "task_id")?;
    let token = str_arg(args, "claim_token")?;
    let status = str_arg(args, "status")?;
    let progress = opt_str(args, "progress");
    let result = opt_str(args, "result");
    let error = opt_str(args, "error");
    let question = opt_str(args, "question");
    let eta_at = args
        .get("eta_minutes")
        .and_then(|v| v.as_i64())
        .map(|m| crate::db::now_ms() + m.clamp(1, 24 * 60) * 60_000);
    let artifacts = artifacts_arg(args);

    let task = manager.with_db_msg(|c| {
        db::submit(
            c,
            &worker,
            &task_id,
            &token,
            &status,
            progress.as_deref(),
            result.as_deref(),
            error.as_deref(),
            question.as_deref(),
            eta_at,
            &artifacts,
        )
    })?;
    let _ = crate::relay::emit_changed_external(manager);
    Ok(json!({
        "ok": true,
        "status": task.status,
        "message": match task.status.as_str() {
            db::STATUS_COMPLETED => "结果已交给 Kivai。可以继续调用 relay_work_next 领下一条。",
            db::STATUS_FAILED => "已记录失败。可以继续调用 relay_work_next。",
            db::STATUS_INPUT_REQUIRED => "问题已交给 Kivai。不要交 working 去等回答；过一会儿重新调用 relay_work_next，回答会放在 answer 字段里。",
            _ => "进度已记录。",
        }
    }))
}

fn orchestrator_list(args: &Value, manager: &RelayManager) -> Result<Value, String> {
    let filter = opt_str(args, "status");
    let tasks = manager.with_db(|c| db::all_visible(c))?;
    let list: Vec<Value> = tasks
        .into_iter()
        .filter(|t| filter.as_deref().map(|f| t.status == f).unwrap_or(true))
        .map(|t| task_view(&t))
        .collect();
    Ok(json!({ "tasks": list }))
}

fn orchestrator_answer(args: &Value, manager: &RelayManager) -> Result<Value, String> {
    let task_id = str_arg(args, "task_id")?;
    let answer = str_arg(args, "answer")?;
    let task = manager.with_db_msg(|c| db::answer(c, &task_id, &answer))?;
    let _ = crate::relay::emit_changed_external(manager);
    Ok(task_view(&task))
}

fn orchestrator_cancel(args: &Value, manager: &RelayManager) -> Result<Value, String> {
    let task_id = str_arg(args, "task_id")?;
    let reason = opt_str(args, "reason");
    let task =
        manager.with_db_msg(|c| db::cancel(c, &task_id, reason.as_deref(), "orchestrator"))?;
    let _ = crate::relay::emit_changed_external(manager);
    Ok(task_view(&task))
}

fn task_view(t: &Task) -> Value {
    json!({
        "id": t.id,
        "title": t.title,
        "instructions": t.instructions,
        "peer": t.peer,
        "status": t.status,
        "etaAt": t.eta_at,
        "attempts": t.attempts,
        "progress": t.progress,
        "question": t.question,
        "result": t.result,
        "error": t.error,
        "createdAt": t.created_at,
        "updatedAt": t.updated_at,
        "completedAt": t.completed_at,
    })
}

fn worker_name(args: &Value) -> Result<String, String> {
    let name = str_arg(args, "worker")?
        .trim()
        .to_lowercase();
    if name.is_empty() {
        return Err("worker 不能为空：写上你这个 Agent 应用的名字，例如 claude-code、cursor。".into());
    }
    if name.len() > 64 {
        return Err("worker 名字太长。".into());
    }
    Ok(name)
}

fn str_arg(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("缺少参数 {key}。"))
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn artifacts_arg(args: &Value) -> Vec<(String, Option<String>, Option<String>, Option<i64>)> {
    let Some(list) = args.get("artifacts").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|a| {
            let name = a.get("name").and_then(|v| v.as_str())?.trim().to_string();
            if name.is_empty() {
                return None;
            }
            Some((
                name,
                a.get("mime").and_then(|v| v.as_str()).map(|s| s.to_string()),
                a.get("path").and_then(|v| v.as_str()).map(|s| s.to_string()),
                a.get("size").and_then(|v| v.as_i64()),
            ))
        })
        .take(64)
        .collect()
}

fn json_response(status: StatusCode, value: Value) -> Resp {
    Response::builder()
        .status(status)
        .header(hyper::header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Full::new(Bytes::from(value.to_string())))
        .unwrap()
}

/// 给测试和小工具用：不需要真的监听，直接把一条 JSON-RPC 喂进来。
#[cfg(test)]
pub fn dispatch_for_test(value: Value, role_is_agent: bool, manager: &RelayManager) -> Option<Value> {
    dispatch(
        value,
        if role_is_agent { Role::Agent } else { Role::Orchestrator },
        manager,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::RelayManager;

    fn manager() -> RelayManager {
        let dir = std::env::temp_dir().join(format!(
            "kivai-relay-srv-{}",
            uuid::Uuid::new_v4().simple()
        ));
        RelayManager::open(&dir)
    }

    fn call(manager: &RelayManager, name: &str, args: Value) -> Value {
        dispatch_for_test(
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            }),
            true,
            manager,
        )
        .expect("reply")
    }

    #[test]
    fn initialize_answers_with_protocol() {
        let m = manager();
        let reply = dispatch_for_test(
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "initialize",
                "params": { "protocolVersion": "2025-06-18" }
            }),
            true,
            &m,
        )
        .unwrap();
        assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
    }

    #[test]
    fn initialize_never_echoes_an_unknown_protocol() {
        let m = manager();
        let reply = |version: Value| {
            dispatch_for_test(
                json!({
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": "initialize",
                    "params": { "protocolVersion": version }
                }),
                true,
                &m,
            )
            .unwrap()
        };
        // 认识的老版本：原样回报，老客户端不必升级。
        assert_eq!(reply(json!("2024-11-05"))["result"]["protocolVersion"], "2024-11-05");
        // 不认识：回报我们最新的，而不是假装支持。
        assert_eq!(
            reply(json!("2099-01-01"))["result"]["protocolVersion"],
            "2025-06-18"
        );
        assert_eq!(
            reply(Value::Null)["result"]["protocolVersion"],
            "2025-06-18"
        );
    }

    #[test]
    fn host_check_accepts_loopback_only() {
        for ok in [
            "127.0.0.1:47831",
            "127.0.0.1",
            "localhost:47831",
            "LOCALHOST",
            "[::1]:47831",
            "[::1]",
        ] {
            assert!(host_is_loopback(ok), "应接受 {ok}");
        }
        for bad in [
            "",
            "evil.example:47831",
            "127.0.0.1.evil",
            "localhost.evil",
            "0.0.0.0:47831",
            "::1",
            "[::2]:47831",
            "[::1]x",
            "localhost:abc",
            "localhost:",
        ] {
            assert!(!host_is_loopback(bad), "应拒绝 {bad}");
        }
    }

    #[test]
    fn missing_host_is_rejected() {
        let no_host = Request::builder()
            .uri("http://127.0.0.1/agent/mcp")
            .body(())
            .unwrap();
        assert!(!host_allowed(&no_host));
        let good = Request::builder()
            .uri("http://127.0.0.1/agent/mcp")
            .header(hyper::header::HOST, "127.0.0.1:47831")
            .body(())
            .unwrap();
        assert!(host_allowed(&good));
    }

    #[test]
    fn notification_gets_no_reply() {
        let m = manager();
        assert!(dispatch_for_test(
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            true,
            &m
        )
        .is_none());
    }

    #[test]
    fn idle_then_claim_then_submit() {
        let m = manager();
        // 还没有任务：idle。
        let reply = call(&m, "relay_work_next", json!({ "worker": "workbuddy" }));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["state"], "idle");

        // 放一条进去，再领。
        let task = m
            .with_db(|c| {
                db::create(
                    c,
                    db::NewTask {
                        title: "写摘要".into(),
                        instructions: "三篇合成 300 字".into(),
                        payload: None,
                        peer: Some("workbuddy".into()),
                        priority: 0,
                        eta_at: Some(crate::db::now_ms() + 60_000),
                        max_attempts: 3,
                        parent_session_id: Some("s1".into()),
                        web_enabled: false,
                    },
                )
            })
            .unwrap();
        let reply = call(&m, "relay_work_next", json!({ "worker": "workbuddy" }));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["state"], "assigned");
        let token = parsed["claimToken"].as_str().unwrap().to_string();

        // 同一 worker 再问一次，还是这一条。
        let reply = call(&m, "relay_work_next", json!({ "worker": "workbuddy" }));
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        let again: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(again["task"]["id"], task.id);

        // 交卷。
        let reply = call(
            &m,
            "relay_submit_result",
            json!({
                "worker": "workbuddy",
                "task_id": task.id,
                "claim_token": token,
                "status": "completed",
                "result": "写好了"
            }),
        );
        assert_eq!(reply["result"]["isError"], false);
        let stored = m.with_db(|c| db::get(c, &task.id)).unwrap().unwrap();
        assert_eq!(stored.status, "completed");
    }

    #[test]
    fn work_next_returns_answer_after_question() {
        let m = manager();
        let task = m
            .with_db(|c| {
                db::create(
                    c,
                    db::NewTask {
                        title: "选方案".into(),
                        instructions: "选一个".into(),
                        payload: None,
                        peer: Some("workbuddy".into()),
                        priority: 0,
                        eta_at: Some(crate::db::now_ms() + 60_000),
                        max_attempts: 3,
                        parent_session_id: Some("s1".into()),
                        web_enabled: false,
                    },
                )
            })
            .unwrap();
        let reply = call(&m, "relay_work_next", json!({ "worker": "workbuddy" }));
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let assigned: Value = serde_json::from_str(text).unwrap();
        let token = assigned["claimToken"].as_str().unwrap().to_string();

        let reply = call(
            &m,
            "relay_submit_result",
            json!({
                "worker": "workbuddy",
                "task_id": task.id,
                "claim_token": token,
                "status": "input_required",
                "question": "A 还是 B？"
            }),
        );
        assert_eq!(reply["result"]["isError"], false);

        m.with_db_msg(|c| db::answer(c, &task.id, "选 A"))
            .expect("answer");

        let reply = call(&m, "relay_work_next", json!({ "worker": "workbuddy" }));
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        let again: Value = serde_json::from_str(text).unwrap();
        assert_eq!(again["answer"], "选 A");
        assert_eq!(again["task"]["status"], "working");
    }

    #[test]
    fn wrong_role_does_not_see_worker_tools() {
        let m = manager();
        let reply = dispatch_for_test(
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
            false,
            &m,
        )
        .unwrap();
        let names: Vec<String> = reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert!(!names.contains(&"relay_work_next".to_string()));
        assert!(names.contains(&"relay_list_tasks".to_string()));
    }
}
