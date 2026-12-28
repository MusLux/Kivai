//! stdio 传输：一个长驻子进程，**一行一条 JSON-RPC**。
//!
//! ## 为什么不是 Content-Length
//!
//! MCP 的 stdio 规范是 newline-delimited JSON（每行一条完整消息），不是 LSP 那种
//! `Content-Length` 头。照 LSP 写的话，服务器会一直等一条它永远拼不出来的消息，
//! 而症状是「初始化超时」——完全看不出是格式错了。
//!
//! ## stderr 必须有人读
//!
//! 子进程的 stderr 写满管道之后会**阻塞自己**（npx、Python 的日志都很能写）。
//! 不读的话，服务器会在跑了一会儿之后莫名其妙卡死。所以这里开一个任务把它读干，
//! 同时留最后几十行：连不上时那句「服务器退出了」光秃秃的没有信息量，而原因
//! 通常就写在它最后几行 stderr 里。
//!
//! ## 关的时候要杀树
//!
//! `npx` / `uvx` 启动的 MCP 服务器自己也是父进程，真正干活的是它的子进程。
//! 只杀父进程会留下孤儿——在 Windows 上表现为「任务管理器里多了一堆 node.exe」。
//! 所以关连接时用 `taskkill /T /F`（先杀树，再等父进程）。

use super::protocol;
use super::transport::{Transport, REQUEST_TIMEOUT, wait_error};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, oneshot};
use tokio_util::sync::CancellationToken;

/// stderr 只留最后这么多行。
const STDERR_TAIL_LINES: usize = 30;

/// 一个正在跑的 stdio MCP 服务器。
pub struct StdioTransport {
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    /// 服务器整棵树所属的 job。关连接时先关它，`KILL_ON_JOB_CLOSE` 一并收走
    /// `npx` / `uvx` 底下那些孩子；`taskkill /T` 仍然留着兜底。
    job: StdMutex<Option<crate::process_job::Job>>,
    /// 发出去的请求里，还等着响应的那些。
    ///
    /// 用 std 的锁：读写都只是 HashMap 的一进一出，**不跨 await**。换 tokio 的锁
    /// 反而会让「发响应」那个 reader 任务和「发请求」互相排队。
    pending: Arc<StdMutex<HashMap<u64, oneshot::Sender<std::result::Result<Value, String>>>>>,
    next_id: AtomicU64,
    stderr_tail: Arc<StdMutex<VecDeque<String>>>,
    closed: AtomicBool,
}

impl StdioTransport {
    #[cfg(test)]
    pub async fn connect(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> std::result::Result<Self, String> {
        Self::connect_with(command, args, env, None, false).await
    }

    /// `quiet = true`：stderr 照读（不然管道会堵），但**不写进后端日志**。
    /// 「测试连接」走这一条：草稿里可能带着用户刚输入的密钥，服务器也常在
    /// stderr 里回显请求头。
    ///
    /// `cwd`：本地 MCP 插件传包根，命令里的相对路径（脚本、依赖）在那里解析；
    /// 文件里的服务器传 `None`，沿用 Kivai 自己的当前目录。
    pub async fn connect_with(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: Option<&std::path::Path>,
        quiet: bool,
    ) -> std::result::Result<Self, String> {
        let env = env.clone();

        let mut cmd = Command::new(command);
        cmd.args(args);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        cmd
            // 继承当前进程的环境变量（PATH 是找 `npx` 等命令的前提），
            // 再盖上用户配的那几个。
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // 父进程意外退出时别留一个还在跑的服务器
            .kill_on_drop(true);

        // 不弹黑框，并且把整棵树放进 job：`npx` / `uvx` 自己还会再生孩子，
        // 只杀父进程会在任务管理器里留一堆 node.exe。
        let mut spawned = crate::process_job::spawn_hidden_plain(&mut cmd)
            .map_err(|e| format!("启动「{command}」失败：{e}"))?;
        let Some(stdout) = spawned.stdout.take() else {
            return Err("启动成功，但拿不到它的 stdout。".into());
        };
        let Some(stdin) = spawned.stdin.take() else {
            return Err("启动成功，但拿不到它的 stdin。".into());
        };
        let stderr = spawned.stderr.take();
        let (child, job) = spawned.into_parts();

        let pending: Arc<StdMutex<HashMap<u64, oneshot::Sender<_>>>> = Arc::default();
        let stderr_tail: Arc<StdMutex<VecDeque<String>>> = Arc::default();

        // 读 stderr：读干，留最后一段。
        if let Some(stderr) = stderr {
            let tail = stderr_tail.clone();
            let cmd_name = command.to_string();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if !quiet {
                        eprintln!("[mcp:{cmd_name}] {line}");
                    }
                    if let Ok(mut t) = tail.lock() {
                        t.push_back(line);
                        while t.len() > STDERR_TAIL_LINES {
                            t.pop_front();
                        }
                    }
                }
            });
        }

        // 读 stdout：按 id 把响应送回等着的那条请求。
        {
            let pending = pending.clone();
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let Ok(v) = serde_json::from_str::<Value>(line) else {
                        // 服务器往 stdout 里写了非 JSON 的东西（有些库会打日志）。
                        // 不能因此断开——真正的协议消息还在后面。
                        continue;
                    };
                    let Some(id) = v.get("id").and_then(Value::as_u64) else {
                        // 通知（比如 notifications/tools/list_changed）。本版每一轮
                        // 都重新连、重新列工具，所以不需要在这里刷新。
                        continue;
                    };
                    let tx = pending.lock().ok().and_then(|mut p| p.remove(&id));
                    if let Some(tx) = tx {
                        let _ = tx.send(protocol::take_response(&v, id).unwrap_or(Ok(Value::Null)));
                    }
                }

                // EOF：服务器退出（或者被杀了）。把所有还在等的请求都叫醒，
                // 否则它们会一直等到 120 秒超时。
                let reason = {
                    let tail = tail.lock().ok();
                    let last: Vec<String> = tail
                        .map(|t| t.iter().cloned().collect())
                        .unwrap_or_default();
                    if last.is_empty() {
                        "MCP 服务器退出了（没有留下任何 stderr 输出）。".to_string()
                    } else {
                        format!("MCP 服务器退出了。它最后几行输出是：\n{}", last.join("\n"))
                    }
                };
                if let Ok(mut p) = pending.lock() {
                    for (_, tx) in p.drain() {
                        let _ = tx.send(Err(reason.clone()));
                    }
                }
            });
        }

        Ok(Self {
            stdin: Mutex::new(Some(stdin)),
            child: Mutex::new(Some(child)),
            job: StdMutex::new(Some(job)),
            pending,
            next_id: AtomicU64::new(1),
            stderr_tail,
            closed: AtomicBool::new(false),
        })
    }

    /// 写一行。写失败基本等于「服务器已经没了」，所以顺带给出 stderr 尾巴。
    async fn write_line(&self, v: &Value) -> std::result::Result<(), String> {
        if self.closed.load(Ordering::SeqCst) {
            return Err("MCP 连接已经关了。".into());
        }
        let mut line = serde_json::to_string(v).map_err(|e| e.to_string())?;
        line.push('\n');
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err("MCP 服务器的 stdin 已经关了。".into());
        };
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("往 MCP 服务器写请求失败：{e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("往 MCP 服务器写请求失败（flush）：{e}"))?;
        Ok(())
    }

    fn stderr_hint(&self) -> String {
        let tail = self
            .stderr_tail
            .lock()
            .map(|t| t.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        if tail.is_empty() {
            String::new()
        } else {
            format!("\n它最后几行输出是：\n{}", tail.join("\n"))
        }
    }
}

#[async_trait::async_trait]
impl Transport for StdioTransport {
    async fn request(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> std::result::Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        if let Ok(mut p) = self.pending.lock() {
            p.insert(id, tx);
        }

        if let Err(e) = self.write_line(&protocol::request(id, method, params)).await {
            if let Ok(mut p) = self.pending.lock() {
                p.remove(&id);
            }
            return Err(format!("{e}{}", self.stderr_hint()));
        }

        let got = tokio::select! {
            // `rx` 那一头给的已经是 `Result<Value, String>`（读到 `"error"` 时由
            // 读线程填），外面还套着一层 oneshot 的 `RecvError`——两层都要摊平，
            // 不然它和下面两个 `Err` 分支不是同一个类型。
            got = rx => got
                .map_err(|_| "MCP 连接在等响应时断了。".to_string())
                .and_then(|r| r),
            _ = cancel.cancelled() => Err("被用户中断了。".to_string()),
            _ = tokio::time::sleep(REQUEST_TIMEOUT) => {
                Err(format!("等了 {} 秒没有响应。", REQUEST_TIMEOUT.as_secs()))
            }
        };

        if got.is_err()
            && let Ok(mut p) = self.pending.lock()
        {
            p.remove(&id);
        }
        got.map_err(|why| {
            if why.contains("被用户中断") {
                wait_error(method, "被中断了，没有等到结果。")
            } else {
                format!("{}：{}{}", method, why, self.stderr_hint())
            }
        })
    }

    async fn notify(&self, method: &str, params: Value) -> std::result::Result<(), String> {
        self.write_line(&protocol::notification(method, params))
            .await
            .map_err(|e| format!("{e}{}", self.stderr_hint()))
    }

    async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        // 关 stdin：规矩的服务器看到 EOF 会自己退。
        {
            let mut guard = self.stdin.lock().await;
            guard.take();
        }

        let child = {
            let mut guard = self.child.lock().await;
            guard.take()
        };
        let Some(mut child) = child else {
            return;
        };

        // 关 job：连被重新认爹的孙子一起收走。taskkill 留着兜底（job 没建起来时）。
        if let Ok(mut job) = self.job.lock() {
            let _ = job.take();
        }

        // 先杀树（Windows），再等父进程。顺序反过来也行，但任务管理器里会多几个
        // 活着的孙进程——它们不再是我们的子进程，连 taskkill /T 都找不到。
        #[cfg(windows)]
        if let Some(pid) = child.id() {
            use std::os::windows::process::CommandExt as _;
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .creation_flags(0x0800_0000)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = child.start_kill();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await;

        // 还在等响应的那些请求：连接已经没了，立刻叫醒它们。
        if let Ok(mut p) = self.pending.lock() {
            for (_, tx) in p.drain() {
                let _ = tx.send(Err("MCP 连接已经关了。".to_string()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个假的 MCP 服务器：**它就是这个测试二进制自己**。
    ///
    /// 为什么不用 node / python 写一个假的：那会把「跑测试」变成「这台机器上还得有
    /// 那个运行时」。用当前 exe 加一个环境变量，就没有任何额外依赖——测试进程被
    /// 重新拉起来时，走到这个函数、认出身分、开始按行说话。
    ///
    /// libtest 会往 stdout 打几行自己的话（`running 1 test` 之类），所以真正的
    /// transport 必须**忽略非 JSON 行**（上面那个 reader 就是这么做的）。
    #[test]
    fn fixture_worker() {
        if std::env::var("KIVAI_MCP_FIXTURE").as_deref() != Ok("1") {
            return;
        }
        let prompts_only =
            std::env::var("KIVAI_MCP_FIXTURE_PROMPTS_ONLY").as_deref() == Ok("1");
        use std::io::{BufRead, Write};
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout();
        for line in stdin.lock().lines() {
            let Ok(line) = line else { break };
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let Some(id) = v.get("id").cloned() else {
                continue;
            };
            let method = v.get("method").and_then(Value::as_str).unwrap_or("");

            // 只提供提示词的服务器：不声明 tools，且 tools/list 明确报错，用来
            // 证明提示词那条路不依赖列工具成功。
            if prompts_only && method == "tools/list" {
                let _ = writeln!(
                    stdout,
                    "{}",
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": { "code": -32601, "message": "这个服务器没有工具" }
                    })
                );
                let _ = stdout.flush();
                continue;
            }

            let result = match method {
                "initialize" => {
                    let capabilities = if prompts_only {
                        serde_json::json!({ "prompts": {} })
                    } else {
                        serde_json::json!({ "tools": {}, "prompts": {} })
                    };
                    serde_json::json!({
                        "protocolVersion": "2024-11-05",
                        "capabilities": capabilities,
                        "serverInfo": { "name": "fixture", "version": "0" }
                    })
                }
                "tools/list" => serde_json::json!({
                    "tools": [{
                        "name": "echo",
                        "description": "把 text 原样送回",
                        "inputSchema": {
                            "type": "object",
                            "properties": { "text": { "type": "string" } }
                        }
                    }]
                }),
                "tools/call" => {
                    let text = v["params"]["arguments"]["text"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    serde_json::json!({ "content": [{ "type": "text", "text": text }] })
                }
                "prompts/list" => {
                    if v["params"].get("cursor").and_then(Value::as_str) == Some("p2") {
                        serde_json::json!({
                            "prompts": [{ "name": "second", "description": "第二条" }]
                        })
                    } else {
                        serde_json::json!({
                            "prompts": [{
                                "name": "echo_prompt",
                                "title": "回显提示词",
                                "description": "把 name 填进去",
                                "arguments": [{
                                    "name": "name",
                                    "description": "名字",
                                    "required": true
                                }]
                            }],
                            "nextCursor": "p2"
                        })
                    }
                }
                "prompts/get" => {
                    let name = v["params"]["arguments"]["name"]
                        .as_str()
                        .unwrap_or("");
                    serde_json::json!({
                        "description": "回显",
                        "messages": [
                            { "role": "user", "content": { "type": "text", "text": format!("你好，{name}") } },
                            { "role": "assistant", "content": { "type": "text", "text": "收到" } }
                        ]
                    })
                }
                _ => serde_json::json!({}),
            };
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result })
            );
            let _ = stdout.flush();
        }
    }

    fn fixture_command() -> (String, Vec<String>) {
        let exe = std::env::current_exe().expect("拿不到测试进程的路径");
        (
            exe.to_string_lossy().to_string(),
            vec![
                "--exact".into(),
                "deep::mcp::stdio::tests::fixture_worker".into(),
                "--nocapture".into(),
            ],
        )
    }

    /// 这个环境变量是子进程认身份的开关。**由测试显式传过去**，而不是要求跑测试的人
    /// 自己 `KIVAI_MCP_FIXTURE=1 cargo test`：那样忘了设的时候，这个测试会拉起一个
    /// 「什么都没做就退出」的子进程，报一句很难往环境变量上想的错。
    fn fixture_env() -> BTreeMap<String, String> {
        BTreeMap::from([("KIVAI_MCP_FIXTURE".to_string(), "1".to_string())])
    }

    #[tokio::test]
    async fn round_trips_against_a_real_subprocess() {
        let (cmd, args) = fixture_command();
        let t = StdioTransport::connect(&cmd, &args, &fixture_env())
            .await
            .expect("起不来假服务器");
        let cancel = CancellationToken::new();

        let init = t
            .request("initialize", protocol::initialize_params(), &cancel)
            .await
            .expect("initialize 失败");
        assert_eq!(init["serverInfo"]["name"], "fixture");

        let list = t
            .request("tools/list", serde_json::json!({}), &cancel)
            .await
            .unwrap();
        let (tools, _) = protocol::parse_tool_list(&list).unwrap();
        assert_eq!(tools[0].name, "echo");

        let called = t
            .request(
                "tools/call",
                serde_json::json!({ "name": "echo", "arguments": { "text": "你好" } }),
                &cancel,
            )
            .await
            .unwrap();
        assert_eq!(protocol::call_result_text(&called).unwrap(), "你好");

        t.close().await;
    }

    #[tokio::test]
    async fn prompts_only_server_connects_without_listing_tools() {
        use crate::deep::mcp::client::McpClient;
        use crate::deep::mcp::config::{McpServerConfig, Transport};

        let (cmd, args) = fixture_command();
        let mut env = fixture_env();
        env.insert("KIVAI_MCP_FIXTURE_PROMPTS_ONLY".into(), "1".into());
        let cfg = McpServerConfig {
            name: "prompts-only".into(),
            display_name: None,
            transport: Transport::Stdio,
            command: Some(cmd),
            args,
            env,
            url: None,
            headers: BTreeMap::new(),
            cwd: None,
        };
        let http = reqwest::Client::new();
        let cancel = CancellationToken::new();

        // 正常工具链路仍然要求 `tools/list` 成功。
        assert!(
            McpClient::connect(&cfg, &http, &cancel).await.is_err(),
            "工具链路不该因为服务器只提供提示词就放行"
        );

        let client = McpClient::connect_for_prompts(&cfg, &http, &cancel)
            .await
            .expect("提示词连接不该依赖 tools/list");

        let prompts = client.list_prompts(&cancel).await.unwrap();
        assert_eq!(prompts.len(), 2, "两页都要收");
        assert_eq!(prompts[0].name, "echo_prompt");
        assert_eq!(prompts[0].arguments.len(), 1);
        assert_eq!(prompts[1].name, "second");

        let args = BTreeMap::from([("name".to_string(), "小明".to_string())]);
        let text = client
            .get_prompt("echo_prompt", &args, &cancel)
            .await
            .unwrap();
        assert!(text.contains("你好，小明"), "{text}");
        assert!(text.contains("助手：收到"), "{text}");

        client.close().await;
    }

    #[tokio::test]
    async fn cancelling_a_request_returns_promptly() {
        let (cmd, args) = fixture_command();
        let t = StdioTransport::connect(&cmd, &args, &fixture_env())
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let started = std::time::Instant::now();
        let err = t
            .request("tools/list", serde_json::json!({}), &cancel)
            .await
            .unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(err.contains("中断"), "{err}");
        t.close().await;
    }
}
