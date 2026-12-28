//! 打真实服务的测试。**默认全部 `#[ignore]`**，所以 `cargo test` 在没起服务的机器上照样是绿的。
//!
//! 为什么要写这些：类型检查过了不等于协议对了。Ollama 的 `/api/chat` 返回的是 NDJSON
//! 而不是 SSE，这个分歧只有真的连上去才会暴露；小模型能不能吐出可解析的 JSON 数组，
//! 也只有真的问一次才知道。这几条覆盖的是「猜不出来、只能实测」的部分。
//!
//! 跑法（先起本地服务）：
//! ```text
//! set KIVAI_TEST_BASE=http://127.0.0.1:11434
//! set KIVAI_TEST_MODEL=qwen35-4b
//! cargo test --lib live_tests -- --ignored --nocapture --test-threads=1
//! ```
//! 没设 `KIVAI_TEST_BASE` 时用默认的本地 Ollama 地址；连不上就跳过（不算失败）。
//!
//! 另外有一条要**云端**的（`cloud_tool_call_round_trip`），三个环境变量全设了才跑：
//! ```text
//! set KIVAI_TEST_CLOUD_BASE=https://api.deepseek.com
//! set KIVAI_TEST_CLOUD_KEY=sk-...
//! set KIVAI_TEST_CLOUD_MODEL=deepseek-chat
//! ```
//! 密钥走环境变量而**不是**库里的那份：库里存的是用户配好的真实凭据，那是
//! 「说一声才动」的东西，测试没有理由去解密它。

use std::sync::{Arc, Mutex};

use tauri::ipc::{Channel, InvokeResponseBody};

use crate::domain::{ChatMessage, Protocol, StreamEvent, ThinkingLevel};
use crate::provider::{self, ChatRequest};

fn base() -> String {
    std::env::var("KIVAI_TEST_BASE").unwrap_or_else(|_| "http://127.0.0.1:11434".into())
}

fn model() -> String {
    std::env::var("KIVAI_TEST_MODEL").unwrap_or_else(|_| "qwen35-4b".into())
}

/// 服务没起来就跳过。返回 true 表示「可以往下测」。
async fn server_up(client: &reqwest::Client, b: &str) -> bool {
    match client.get(format!("{}/api/tags", provider::normalize_base(b))).send().await {
        Ok(r) if r.status().is_success() => true,
        _ => {
            eprintln!("⏭  跳过：{b} 上没有服务。请先在本机启动兼容服务。");
            false
        }
    }
}

/// 收集流式事件用的假 channel。
///
/// `Channel::new` 不经过前端，正好可以在测试里当收集器用——这也顺带证明了
/// 流式回调和 webview 之间没有编译期耦合。
fn collector() -> (Channel<StreamEvent>, Arc<Mutex<Vec<StreamEvent>>>) {
    let seen: Arc<Mutex<Vec<StreamEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let ch = Channel::new(move |body: InvokeResponseBody| {
        let InvokeResponseBody::Json(json) = body else {
            panic!("StreamEvent 应该序列化成 JSON 文本");
        };
        let ev: StreamEvent = serde_json::from_str(&json)
            .unwrap_or_else(|e| panic!("事件解析失败：{e}\n原文：{json}"));
        sink.lock().unwrap().push(ev);
        Ok(())
    });
    (ch, seen)
}

fn text_of(events: &[StreamEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn thinking_of(events: &[StreamEvent]) -> String {
    events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::ThinkingDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

// ─────────────────────────── 探测 ───────────────────────────

/// 填一个 Ollama 地址就该自动认出协议、列出模型——用户在界面上不用自己选协议。
#[tokio::test]
#[ignore = "需要真实服务"]
async fn probe_detects_ollama_and_lists_models() {
    let client = provider::probe_client();
    let b = base();
    if !server_up(&client, &b).await {
        return;
    }

    let r = provider::probe(&client, &b, None).await.expect("探测应该成功");
    eprintln!(
        "协议={:?}（{}） 模型数={} 建议名字={}",
        r.protocol,
        r.protocol_label,
        r.models.len(),
        r.suggested_label
    );

    assert_eq!(r.protocol, Protocol::Ollama);
    assert!(!r.models.is_empty(), "Ollama 至少该返回一个模型");
    assert!(r.suggested_label.contains("127.0.0.1") || r.suggested_label.contains("localhost"));

    // 测试用的模型必须真的在列表里，否则后面的对话测试没意义
    let want = model();
    assert!(
        r.models.iter().any(|m| m.id == want || m.id.starts_with(&format!("{want}:"))),
        "模型列表里没有 {want}：{:?}",
        r.models.iter().map(|m| &m.id).collect::<Vec<_>>()
    );
}

/// 地址上没服务时要给一句人话，而不是 reqwest 的原始错误。
#[tokio::test]
#[ignore = "需要真实服务"]
async fn probe_dead_port_gives_readable_error() {
    let client = provider::probe_client();
    let err = provider::probe(&client, "http://127.0.0.1:59321", None)
        .await
        .expect_err("这个端口上不该有东西");
    let msg = err.to_string();
    eprintln!("错误文案：{msg}");
    assert!(!msg.is_empty());
    assert!(
        !msg.contains("hyper") && !msg.contains("Os {"),
        "不该把底层错误直接抛给用户：{msg}"
    );
}

// ─────────────────────────── 流式对话 ───────────────────────────

/// 核心路径：真的发一句话，确认增量是分批到的、文本能拼起来、统计数字不离谱。
///
/// 注意这里用的是 `chat_client()` 而不是 `probe_client()`。第一版图省事复用了探测
/// 用的短超时 client，结果流读到一半就被掐断，报「解码响应体失败」——查下去才发现
/// `reqwest` 的 `.timeout()` 是**整个请求**的超时（含读 body），本地模型跑得慢就会踩中。
/// 测试必须用和应用一样的 client，否则验的是另一套配置。
#[tokio::test]
#[ignore = "需要真实服务"]
async fn chat_stream_delivers_deltas_and_stats() {
    let client = provider::chat_client();
    let b = base();
    if !server_up(&client, &b).await {
        return;
    }

    let (ch, seen) = collector();
    let msgs = vec![
        ChatMessage::system("你是一个简洁的助手。"),
        ChatMessage::user("用一句话说明 Rust 的所有权是什么。"),
    ];

    let out = provider::chat_stream(
        &client,
        Protocol::Ollama,
        ChatRequest {
            base_url: &b,
            api_key: None,
            model: &model(),
            messages: &msgs,
            // 不干涉：让模型按自己的默认决定要不要思考
            thinking: ThinkingLevel::Auto,
            tools: None,
            context_window: None,
            max_tokens: None,
        },
        &ch,
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect("对话应该成功");

    let events = seen.lock().unwrap().clone();
    let deltas = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::TextDelta { .. }))
        .count();

    eprintln!(
        "增量 {deltas} 次 · 回答 {} 字 · 思考 {} 字 · {:?}",
        out.text.chars().count(),
        out.thinking_text().chars().count(),
        out.stats
    );
    eprintln!("回答：{}", out.text.trim());

    // 事件契约（这里踩过两次坑，写清楚）：
    //   - `Started` / `Done` / `Failed` **不归 provider 管**，它们由命令层在首尾
    //     各发一次；provider 只负责 9 类内容事件（思考/正文/工具各自的 start、
    //     delta、end）。
    //   - 所以这里只能断言内容事件，不能断言首尾。
    assert!(deltas > 1, "真流式应该有多次增量，实际 {deltas} 次");
    assert!(
        events.iter().all(|e| matches!(
            e,
            StreamEvent::TextStart { .. }
                | StreamEvent::TextDelta { .. }
                | StreamEvent::TextEnd { .. }
                | StreamEvent::ThinkingStart { .. }
                | StreamEvent::ThinkingDelta { .. }
                | StreamEvent::ThinkingEnd { .. }
                | StreamEvent::ToolCallStart { .. }
                | StreamEvent::ToolCallDelta { .. }
                | StreamEvent::ToolCallEnd { .. }
        )),
        "provider 只该发内容事件，实际：{events:?}"
    );
    assert!(
        !events.iter().any(|e| matches!(e, StreamEvent::Failed { .. })),
        "不该有 Failed"
    );

    // 拼起来的文本必须和返回值一致，否则界面上看到的和存进库的会是两样东西
    assert_eq!(
        text_of(&events),
        out.text,
        "增量拼接结果与 ChatOutcome.text 不一致"
    );
    assert!(!out.text.trim().is_empty(), "不应该返回空回答");
    assert!(out.stats.duration_ms > 0);
    let tps = out.stats.tokens_per_sec.unwrap_or(0.0);
    assert!(tps > 0.0 && tps < 500.0, "tok/s 不合理：{tps}");
}

/// 中断：翻令牌之后应该很快停下来，而且已经生成的那半截要保住。
///
/// 需求原文是「生成中按 Esc，后端停止且保留已生成部分」——注意是**保留**，
/// 所以这里断言的是「返回 Ok + 文本前后一致」，而不是「返回错误」。
/// 中断不是故障，把它变成 Err 会让前端弹一个红色的错误框，用户只是想停下而已。
#[tokio::test]
#[ignore = "需要真实服务"]
async fn cancellation_stops_generation_and_keeps_partial() {
    let client = provider::chat_client();
    let b = base();
    if !server_up(&client, &b).await {
        return;
    }

    // 先把模型热起来。第一次跑这条测试时没预热，取消发生在冷加载期间，
    // 一个字都没吐出来——断言因此被跳过，测试「绿」得毫无意义。
    provider::complete_with(
        &client,
        Protocol::Ollama,
        &b,
        None,
        &model(),
        &[ChatMessage::user("说「好」")],
        provider::CompleteOptions::default(),
        None,
    )
    .await
    .expect("预热失败，后面的中断测试没法测");
    eprintln!("模型已预热，开始计时");

    let (ch, seen) = collector();
    let msgs = vec![ChatMessage::user("写一篇 2000 字的长文，主题是秋天的山。")];
    let cancel = tokio_util::sync::CancellationToken::new();

    // 预热过之后再等这么久取消，一定已经有字吐出来了
    const DELAY: std::time::Duration = std::time::Duration::from_secs(4);
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(DELAY).await;
        c2.cancel();
    });

    let t0 = std::time::Instant::now();
    let r = provider::chat_stream(
        &client,
        Protocol::Ollama,
        ChatRequest {
            base_url: &b,
            api_key: None,
            model: &model(),
            messages: &msgs,
            // 不干涉：让模型按自己的默认决定要不要思考
            thinking: ThinkingLevel::Auto,
            tools: None,
            context_window: None,
            max_tokens: None,
        },
        &ch,
        cancel,
    )
    .await;
    let elapsed = t0.elapsed();

    let events = seen.lock().unwrap().clone();
    let got = text_of(&events);
    eprintln!(
        "取消于 {DELAY:?}，实际 {elapsed:?} 返回，收到 {} 字：{:?}…",
        got.chars().count(),
        got.chars().take(30).collect::<String>()
    );

    // 2000 字在 CPU 上要跑好几分钟；能在取消后几秒内返回就说明真的停了
    assert!(
        elapsed < DELAY + std::time::Duration::from_secs(10),
        "取消后拖了 {elapsed:?}，说明取消没生效"
    );

    // 中断时不该发 Done —— provider 只在正常读完流时才发
    assert!(
        !matches!(events.last(), Some(StreamEvent::Done { .. })),
        "被中断时不该发 Done，否则前端会把半截回答当成完整回答"
    );

    let out = r.expect("中断应该返回 Ok（带着已生成的部分），而不是报错");
    assert_eq!(out.text, got, "返回的文本必须和已经推给前端的增量一致");

    // 预热过了，到这里必然已经吐过字。要是还是空的，说明「保留已生成部分」没生效，
    // 或者取消太早——两种情况都得让人看见，不能悄悄跳过。
    assert!(
        !out.text.trim().is_empty(),
        "预热之后仍然一个字都没有，这条测试就没验到「保留已生成部分」"
    );
    assert!(
        out.text.chars().count() < 200,
        "不该生成完（{} 字），说明取消根本没拦住",
        out.text.chars().count()
    );
}

// ─────────────────────────── 推理过程 ───────────────────────────

/// 带思考的模型：推理过程必须**分开**送出来，而且不能混进回答里。
///
/// 这条是实测逼出来的。qwen35-4b 回答「说明 Rust 的所有权」时，`content` 前 114 秒
/// 一直是空字符串，真正的文本全在 `message.thinking` 里（1741 个 token）。
/// 我们原来只读 `content`，界面于是整整两分钟一片空白——看着就是卡死。
///
/// 两个断言分别管两件事：
///   1. 思考过程要送到界面（不然又变回空白）
///   2. 它**不能**混进 `text`（那会污染落库的回答和下一轮的上下文）
#[tokio::test]
#[ignore = "需要真实服务"]
async fn thinking_is_streamed_separately_from_answer() {
    let client = provider::chat_client();
    let b = base();
    if !server_up(&client, &b).await {
        return;
    }

    let (ch, seen) = collector();
    let msgs = vec![ChatMessage::user(
        "一个笼子里有鸡和兔共 35 只，脚共 94 只。鸡兔各几只？只给答案。",
    )];

    let out = provider::chat_stream(
        &client,
        Protocol::Ollama,
        ChatRequest {
            base_url: &b,
            api_key: None,
            model: &model(),
            messages: &msgs,
            // 不干涉：让模型按自己的默认决定要不要思考
            thinking: ThinkingLevel::Auto,
            tools: None,
            context_window: None,
            max_tokens: None,
        },
        &ch,
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect("对话应该成功");

    let events = seen.lock().unwrap().clone();
    let think_events = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::ThinkingDelta { .. }))
        .count();

    eprintln!(
        "思考增量 {think_events} 次 · 思考 {} 字 · 回答 {} 字",
        out.thinking_text().chars().count(),
        out.text.chars().count()
    );
    eprintln!("回答：{}", out.text.trim());

    assert_eq!(out.thinking_text(), thinking_of(&events), "思考文本与事件流不一致");

    if out.thinking_text().is_empty() {
        // 换成了不带思考的模型，这条就没得测了——但不能静默通过，得让人看见
        eprintln!(
            "⏭  {} 这次没有输出推理过程，跳过（换 qwen35-4b 可测）",
            model()
        );
        return;
    }

    // 这就是原来漏掉的那部分：推理过程真的送到界面了
    assert!(think_events > 1, "思考过程应该分多次流出来，实际 {think_events} 次");

    // 反过来，回答里绝不能混着推理。鸡兔同笼的答案是 23/12，
    // 思考过程里会出现「35 - x」这类算式，混进来就说明分流失效了。
    for leak in ["35 - x", "设鸡", "方程", "方程是", "让我", "首先"] {
        assert!(
            !out.text.contains(leak),
            "推理过程漏进回答里了（出现「{leak}」）：{}",
            out.text
        );
    }

    // 落库的那份得是个真答案。这里刻意**不**断言算出来的数字对不对——
    // 那是模型的水平，不是这条管道的事；万一哪天模型算错，红在这上面只会误导人。
    assert!(!out.text.trim().is_empty(), "回答不该是空的");
}

/// 「深度思考」关掉时，模型不许再吐推理过程——而且回答本身必须还在。
///
/// **断言的只有「关掉」这一半，对照只打印不断言。** 原因是实测出来的：
/// 这台机器上的 qwen35-4b「开着思考」的表现是**慢且不确定**——同一道题
/// 「用一句话说明 Rust 的所有权是什么」跑出过 14516 字推理 / 281 秒，
/// 也跑出过 0 字 / 1.2 秒；而 `think: true` 和不发这个字段完全一样
/// （15818 字 / 281 秒），根本没法拿来当「强制思考」的对照组。
/// 拿一个随机的东西去断言，这条测试就会时红时绿，那种红比不测还糟。
///
/// 所以：`think: false` 的结果是确定的（不推理、正常给答案），这一半必须断言；
/// 「不发这个字段时会思考」只打印出来给人看，不作断言。
///
/// 注意对照那一跑可能要几分钟——开着思考的模型就是这么慢，这不是卡住了。
#[tokio::test]
#[ignore = "需要真实服务"]
async fn think_false_silences_reasoning_but_keeps_answer() {
    let client = provider::chat_client();
    let b = base();
    if !server_up(&client, &b).await {
        return;
    }

    let msgs = vec![ChatMessage::user("用一句话说明 Rust 的所有权是什么。")];

    // ── 正式：关掉思考。这一半是确定的，断言全在这里 ──
    let (ch, seen) = collector();
    let t0 = std::time::Instant::now();
    let out = provider::chat_stream(
        &client,
        Protocol::Ollama,
        ChatRequest {
            base_url: &b,
            api_key: None,
            model: &model(),
            messages: &msgs,
            thinking: ThinkingLevel::Off,
            tools: None,
            context_window: None,
            max_tokens: None,
        },
        &ch,
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect("关掉思考之后对话照样应该成功");

    let events = seen.lock().unwrap().clone();
    let elapsed = t0.elapsed();
    eprintln!(
        "关掉思考：{} 字推理 · {} 字回答 · {elapsed:?}",
        out.thinking_text().chars().count(),
        out.text.chars().count(),
    );
    eprintln!("回答：{}", out.text.trim());

    assert!(
        out.thinking_text().is_empty(),
        "think: false 之后不该再有推理过程，实际 {} 字",
        out.thinking_text().chars().count()
    );
    assert!(
        !events.iter().any(|e| matches!(e, StreamEvent::ThinkingDelta { .. })),
        "think: false 之后不该再推 Thinking 事件"
    );
    // 这一条是防「请求写坏了」的：真的关掉思考，回答还得照常出来。
    // 少了它，把请求写崩（什么都不返回）也能让上面两条轻松通过。
    assert!(!out.text.trim().is_empty(), "回答不该是空的——空的话就不是「不思考」而是「没生成」");
    assert!(
        out.text.chars().count() > 5,
        "回答太短，看着不像真的答了：{:?}",
        out.text
    );

    // ── 对照：不发这个字段，看模型自己会不会思考。只打印 ──
    let (ch2, seen2) = collector();
    let t1 = std::time::Instant::now();
    let dflt = provider::chat_stream(
        &client,
        Protocol::Ollama,
        ChatRequest {
            base_url: &b,
            api_key: None,
            model: &model(),
            messages: &msgs,
            thinking: ThinkingLevel::Auto,
            tools: None,
            context_window: None,
            max_tokens: None,
        },
        &ch2,
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect("不干涉思考时对话也应该成功");

    eprintln!(
        "不干涉（默认）：{} 字推理 · {} 字回答 · {:?}",
        dflt.thinking_text().chars().count(),
        dflt.text.chars().count(),
        t1.elapsed()
    );
    if dflt.thinking_text().is_empty() {
        eprintln!("   ↳ 这一跑模型没思考，所以「关掉」和「不干涉」这次看不出差别（正常的，模型逐次决定）");
    } else {
        eprintln!("   ↳ 这就是这个开关省下来的东西：它本来要推理这么多字");
    }
    // 对照里唯一能断言的是「流是通的」——上面已经断言过正文非空，这里只确认有事件到达
    assert!(!seen2.lock().unwrap().is_empty(), "对照组一个字都没收到，说明流没通");
}

// ─────────────────────────── 工具调用 ───────────────────────────

/// **Ollama 的工具调用到底长什么样——只能实测，猜不出来。**
///
/// 这条测试的主要产物是 `--nocapture` 打印出来的那几行**原始 NDJSON**：
/// 把它抄回下面那段注释里，就是以后的人唯一的线索。
///
/// 为什么必须实测：`stream: true` 下 `tool_calls` 是**一次给全还是分片**、
/// `arguments` 是**对象还是字符串**、**有没有 `id`**，全都随 Ollama 版本变。
/// 我们这边的解析器写宽容（三种形状都收），所以不会崩；但「宽容」不等于「知道
/// 它在干什么」——哪天真出问题了，得先有这份原始记录才能判。
///
/// 同 `ollama.rs::chat_body` 上那段 `think` 的实测记录是同一个套路。
///
/// 注意：跑这条要求 `KIVAI_TEST_MODEL` 指的模型**支持工具调用**。
/// 本地那个 qwen35-4b（4B）不承担这个责任（用户已确认），所以它多半是
/// 「模型不调工具、就正常回答一句」——那也算一种结果，照样有价值（说明不崩）。
///
/// 实测记录（**跑完请把原始行抄到这里**）：
/// ```text
/// （尚未实测。跑法：
///   set KIVAI_TEST_BASE=http://127.0.0.1:11434
///   set KIVAI_TEST_MODEL=<一个支持工具调用的模型>
///   cargo test --lib live_tests::ollama_tool_call_shape -- --ignored --nocapture)
/// ```
#[tokio::test]
#[ignore = "需要真实服务"]
async fn ollama_tool_call_shape() {
    let client = provider::chat_client();
    let b = base();
    if !server_up(&client, &b).await {
        return;
    }

    let (ch, seen) = collector();
    let msgs = vec![ChatMessage::user("列出 E:\\ 根目录下有哪些文件。必须调用工具，不要自己猜。")];
    let tools = vec![crate::domain::ToolSpec {
        name: "kivai_list_dir".into(),
        description: "列出一个目录里的文件和子目录".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "要列出的目录的绝对路径" }
            },
            "required": ["path"]
        }),
    }];

    let out = provider::chat_stream(
        &client,
        Protocol::Ollama,
        ChatRequest {
            base_url: &b,
            api_key: None,
            model: &model(),
            messages: &msgs,
            thinking: ThinkingLevel::Auto,
            tools: Some(&tools),
            context_window: None,
            max_tokens: None,
        },
        &ch,
        tokio_util::sync::CancellationToken::new(),
    )
    .await;

    let out = match out {
        Ok(o) => o,
        Err(e) => {
            // 「模型不认 tools 字段」也是一种结果，而且是最可能的一种（4B 模型）。
            // 报出来而不是断言失败——这条测试是来收集形状的，不是来判对错的。
            eprintln!("⏭  这一轮没成功（多半是模型不支持工具调用）：{e}");
            return;
        }
    };

    eprintln!("── 原始结果 ──");
    eprintln!("正文：{:?}", out.text);
    eprintln!("工具调用 {} 个：", out.tool_calls.len());
    for c in &out.tool_calls {
        eprintln!("  id={:?} name={:?} arguments={:?}", c.id, c.name, c.arguments);
    }
    eprintln!(
        "增量事件 {} 个，有没有 Thinking：{}",
        seen.lock().unwrap().len(),
        seen.lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, StreamEvent::ThinkingDelta { .. }))
    );

    // 唯一能断言的是：**只要模型给了工具调用，参数就必须是能解析的 JSON**。
    // 这条不是废话——`arguments` 是对象还是字符串两种形状，我们这边拼错了
    // 就会得到一个不能解析的字符串。
    for c in &out.tool_calls {
        let parsed: std::result::Result<serde_json::Value, _> =
            serde_json::from_str(&c.arguments);
        assert!(
            parsed.is_ok(),
            "收下来的参数必须是能解析的 JSON 文本，实际：{:?}",
            c.arguments
        );
        assert!(!c.name.is_empty(), "调用必须有名字");
        assert!(!c.id.is_empty(), "缺 id 要补一个，不能是空的");
    }

    if out.tool_calls.is_empty() {
        eprintln!("   ↳ 这个模型这轮没调工具（正常，尤其本地小模型）。形状记录请换个支持工具的模型再跑一次。");
    }
}

/// 云端接入点（OpenAI 兼容）的工具调用：**跑整条 agent 循环**，两轮都真发出去。
///
/// 和上面那条 Ollama 的形状记录不一样，这条是**判对错**的，而且判的是最容易错的一步：
/// 第二轮要把助手那轮的 `tool_calls` 和一个 `role="tool"` + `tool_call_id` 的结果发回去。
/// 两家协议对这两个字段的要求不同（OpenAI 要 `id` + `type: "function"`，Ollama 都不要），
/// 而这里写错的症状**不是报错**——是「它读了文件，然后答非所问」，甚至答得头头是道。
/// 只跑第一轮 `chat_stream` 的话，这个错误永远暴露不出来（第一轮发的东西两家一样）。
///
/// 所以这条走 `deep::agent::run`：它能一次验完「云端解析出工具调用 → 本地真的执行了
/// 只读工具 → 结果回灌 → 模型基于真实文件内容作答」。中间任何一环断掉，最后那句断言
/// 都过不去。
///
/// ⚠️ 密钥从**环境变量**读，不碰应用库里的那份——库里存的是用户配好的真实凭据，
/// 那是「说一声才动」的东西，测试没有理由去解密它。没设就跳过，不算失败。
///
/// 跑法（拿一个支持 function calling 的模型）：
/// ```text
/// set KIVAI_TEST_CLOUD_BASE=https://api.deepseek.com
/// set KIVAI_TEST_CLOUD_KEY=sk-...
/// set KIVAI_TEST_CLOUD_MODEL=deepseek-chat
/// cargo test --lib live_tests::cloud_tool_call_round_trip -- --ignored --nocapture
/// ```
/// 注意硅基流动零余额会 402（`provider::http_failure` 已经会把人话写清楚），
/// 那不是代码问题，先充值。
#[tokio::test]
#[ignore = "需要真实云端接入点 + 环境变量里的密钥"]
async fn cloud_tool_call_round_trip() {
    let (Ok(b), Ok(key), Ok(m)) = (
        std::env::var("KIVAI_TEST_CLOUD_BASE"),
        std::env::var("KIVAI_TEST_CLOUD_KEY"),
        std::env::var("KIVAI_TEST_CLOUD_MODEL"),
    ) else {
        eprintln!(
            "⏭  跳过：没设全 KIVAI_TEST_CLOUD_BASE / _KEY / _MODEL。\n\
             \x20   这条要真的发一次带工具的请求到服务商那边，所以密钥得你来给。"
        );
        return;
    };

    // ── 造一个真的能看的目录。文件名故意用一串不常见的东西：模型只能靠**读**才知道，
    //    猜不出来。这才能把「它真的执行了工具」和「它顺着上下文编了个像样的答案」分开。
    const MARKER: &str = "kivai-live-7f3a9c.txt";
    let dir = std::env::temp_dir().join("kivai-live-tools");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("⏭  跳过：建不出测试目录 {}：{e}", dir.display());
        return;
    }
    if let Err(e) = std::fs::write(dir.join(MARKER), "这是 live 测试放进来的一行字。\n") {
        eprintln!("⏭  跳过：写不进测试文件：{e}");
        return;
    }
    let ws = crate::deep::paths::Workspace::new(&dir).expect("刚建好的目录必须能当工作目录");
    eprintln!("工作目录：{}", crate::deep::paths::display(ws.root()));

    // ── 跑循环。`prepare` 那条路要落库、要读用户的接入点，这里都不需要——
    //    `agent::run` 只收一个 TurnContext，正好可以手搓一份。
    let ctx = crate::turn::TurnContext {
        protocol: Protocol::OpenAi,
        base_url: b.clone(),
        api_key: key,
        messages: vec![
            ChatMessage::system("你是一个会用工具的助手。需要看文件时就用工具，不要靠猜。"),
            ChatMessage::user(format!(
                "用工具看一下我这个工作目录里有哪些文件，然后告诉我那个 .txt 文件叫什么名字。\
                 只回答文件名本身。"
            )),
        ],
        origins: vec![
            crate::turn::MessageOrigin::System,
            crate::turn::MessageOrigin::Synthetic,
        ],
        anchor_message_id: String::new(),
        prompt: crate::prompt_layout::SystemPrompt::default(),
        summary: None,
        history_note: None,
        // 手搓的上下文没有记忆召回，尾部没有要补的段。
        tail_note: None,
        // 手搓的上下文没有上一轮，缓存统计从这一轮内部起算。
        prev_request: None,
        // 手搓的消息里没有历史回放，不存在改写。
        replay_rewrote: false,
        context_window: crate::context_budget::effective_context_window(0),
        thinking: ThinkingLevel::Auto,
        max_tokens: None,
        roster_tokens: 0,
        injected_deep: Vec::new(),
        plan_choice: None,
        refresh_prompt: None,
    };

    let client = provider::chat_client();
    let (ch, seen) = collector();
    let t0 = std::time::Instant::now();
    let out = crate::deep::agent::run(
        &client,
        ctx,
        &m,
        // 真跑工具的那一档：有工作目录，本地工具能执行（见 `deep::gate`）。
        // 循环本身不拼提示词；这条测试自带一条 system message，够用。
        Some(&ws),
        // 这条测试**没有用户**（没人坐在终端前点确认框），所以只能给一个
        // 「谁问都拒」的环境。它本来只让模型读文件，正常情况下永远轮不到这一档；
        // 真轮到了（模型想写点什么），那一次写入会被拒——而**这正是该发生的事**：
        // 一条自动跑的测试不该往磁盘上写东西。
        &crate::deep::agent::AgentEnv::deny_all(),
        &ch,
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
    let elapsed = t0.elapsed();

    // ── 全部原始信息打出来。这条测试跑一次要花钱，所以能打的都打出来，别只报一句红。
    eprintln!("── 原始结果（{elapsed:?}）──");
    eprintln!("正文：{:?}", out.text);
    eprintln!("思考：{} 字", out.thinking.chars().count());
    eprintln!("结束原因：error={:?}", out.error);
    eprintln!("工具轨迹 {} 次：", out.traces.len());
    for t in &out.traces {
        eprintln!(
            "  {} {:?} → {:?}（{}ms）{}",
            t.name, t.arguments, t.outcome, t.duration_ms, t.summary
        );
    }

    if let Some(e) = &out.error {
        // 「不支持工具调用」是最可能的一种失败，而且是**配置问题不是 bug**，
        // 所以单独认出来说清楚——不然下次还得从头查一遍。
        if provider::tools_unsupported(e) {
            eprintln!("⏭  这个模型不支持工具调用（服务商原话见上）。换一个支持 function calling 的再跑。");
            return;
        }
        panic!("这一轮失败了：{e}");
    }

    // 模型完全可能不肯调工具、直接凭上下文答一句。那样这条测试什么都没验到，
    // 必须红——绿着回去等于假装验过了。
    assert!(
        !out.traces.is_empty(),
        "模型一个工具都没调，这条测试没验到东西（换成明确支持 function calling 的模型）：{}",
        out.text
    );

    // 第二轮真的把结果回灌成功了才会有正文。这一条是整条测试的落点：
    // 回灌的形状写错（`tool_call_id` 对不上、`tool_calls` 缺 `type`）时，
    // 服务商多半直接 400，少数会「装作没看见」然后编一个答案。
    assert!(
        out.text.contains(MARKER),
        "回答里没有那个只有读了目录才知道的文件名 {MARKER:?}，\
         说明「执行工具 → 回灌结果 → 模型据此作答」这条链断在某一环上。回答：{:?}",
        out.text
    );

    // 事件流也要是通的：界面靠这几个事件显示轨迹，没有它们用户看到的就是一段静默
    let events = seen.lock().unwrap().clone();
    let calls = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::ToolCall { .. }))
        .count();
    let results = events
        .iter()
        .filter(|e| matches!(e, StreamEvent::ToolResult { ok: true, .. }))
        .count();
    eprintln!("事件：ToolCall {calls} 次 · ToolResult(ok) {results} 次");
    assert_eq!(calls, out.traces.len(), "每个工具调用都该在执行前发一次 ToolCall 事件");
    assert_eq!(results, out.traces.len(), "每次成功的工具调用都该发一次 ToolResult 事件");
}

// ─────────────────────────── 记忆抽取 ───────────────────────────


/// 这条是整个记忆功能里最不确定的地方：4B 模型能不能老老实实只输出那个 JSON 对象。
/// 顺带验一次 `parse_candidates` 对真实输出的容错。
#[tokio::test]
#[ignore = "需要真实服务"]
async fn memory_extraction_returns_parseable_json() {
    let client = provider::chat_client();
    let b = base();
    if !server_up(&client, &b).await {
        return;
    }

    let transcript = "【用户】我叫小杰，平时主要写 Rust 和 TypeScript。\n\
                      【助手】好的，记下了。\n\
                      【用户】我在做一个叫 Kivai 的桌面客户端，用 Tauri。\n\
                      【助手】明白了。\n\
                      【用户】今天天气不错。";

    let got = crate::memory::extract_candidates(
        &client,
        Protocol::Ollama,
        &b,
        None,
        &model(),
        transcript,
        "",   // 没有游标（从开头整理），也就没有上文
        &[], // 库里还没有任何记忆
        &[], // 这一轮没有注入深度条目
        false, // 只验普通日常 + 更正，深度操作在别处测
    )
    .await
    .expect("抽取不该报错");

    let got = got.candidates;

    eprintln!("提炼出 {} 条：{got:?}", got.len());

    assert!(got.len() <= 5, "上限是 5 条，实际 {} 条", got.len());
    for c in &got {
        assert!(!c.trim().is_empty(), "不该有空条目");
        // 提示词要求每条不超过 40 字，宽一点到 80 只要能拦住「整段吐回来」就行
        assert!(c.chars().count() <= 80, "这条太长了，像是没遵守格式：{c}");
    }
    assert!(
        got.iter().any(|c| c.contains("Rust") || c.contains("小杰") || c.contains("Kivai")),
        "应该至少提炼出「语言/称呼/项目」里的一个：{got:?}"
    );
}

/// 用户当场纠正时，模型得按新格式吐 `correct`，而且 `old` 要**逐字**对上给它的那句。
///
/// 验的是提示词里那条「逐字照抄」的要求能不能被 4B 做到。做不到的后果不是报错，
/// 是更正**静默失效**（`old` 对不上库里任何一条 → 不落地），界面上只留一句
/// 「有 N 条更正没能用上」。这条 live 测试是唯一能提前看出「小模型抄不准」的地方。
#[tokio::test]
#[ignore = "需要真实服务"]
async fn memory_correction_quotes_the_existing_entry_verbatim() {
    use crate::domain::{Memory, Tier};

    let client = provider::chat_client();
    let b = base();
    if !server_up(&client, &b).await {
        return;
    }

    let known = vec![Memory {
        id: "m1".into(),
        content: "用户主力语言是 Rust 和 TypeScript".into(),
        source_session_id: None,
        source_message_id: None,
        created_at: 0,
        updated_at: 0,
        tier: Tier::Daily,
        kind: crate::domain::MemoryKind::Chunk,
        status: crate::domain::MemoryStatus::Active,
        promoted_at: None,
        last_recalled_at: None,
        last_evidence_at: None,
        recall_count: 0,
        support_count: 1,
        superseded_by: None,
        embedding_stale: false,
        from_summary: false,
        correction_pending: false,
        hits: 0,
        source_sessions: 0,
        corrected: false,
        from_tools: false,
    }];

    let transcript = "【用户】我之前说我写 TypeScript，那是我记岔了，现在只用 Rust。";

    let got = crate::memory::extract_candidates(
        &client,
        Protocol::Ollama,
        &b,
        None,
        &model(),
        transcript,
        "",
        &known,
        &[],
        false,
    )
    .await
    .expect("抽取不该报错");

    eprintln!(
        "候选 {:?} · 更正 {:?} · 没落地 {}",
        got.candidates, got.corrections, got.dropped_corrections
    );

    assert_eq!(got.corrections.len(), 1, "这一轮该且只该产出一条更正：{got:?}");
    let (old, new) = &got.corrections[0];
    assert_eq!(
        crate::memory::find_exact(old, &known).map(|m| m.id.as_str()),
        Some("m1"),
        "`old` 没逐字对上原文，落地时匹配不到，更正会白给：{old:?}"
    );
    assert!(new.contains("Rust"), "更正后该说的是只用 Rust：{new:?}");
}

/// 注入 system prompt 的上限必须真的生效——不然聊久了上下文会被记忆吃满。
#[test]
fn system_prompt_respects_budget() {
    use crate::domain::Memory;

    let many: Vec<Memory> = (0..200)
        .map(|i| Memory {
            id: format!("m{i}"),
            content: format!("第 {i} 条：用户的一个相当长的偏好描述，用来把字符数撑起来。"),
            source_session_id: None,
        source_message_id: None,
            created_at: i,
            updated_at: i,
            tier: crate::domain::Tier::Daily,
            kind: crate::domain::MemoryKind::Chunk,
            status: crate::domain::MemoryStatus::Active,
            promoted_at: None,
            last_recalled_at: None,
            last_evidence_at: None,
            recall_count: 0,
            support_count: 1,
            superseded_by: None,
            embedding_stale: false,
            from_summary: false,
            correction_pending: false,
            hits: 0,
            source_sessions: 0,
            corrected: false,
            from_tools: false,
        })
        .collect();

    let prompt = crate::memory::build_system_prompt(&many, true);
    let items = prompt.matches("第 ").count();

    eprintln!("200 条输入 → 注入 {items} 条 · {} 字符", prompt.chars().count());

    assert!(items <= 50, "条数上限没生效：{items}");
    assert!(
        prompt.chars().count() <= 2600,
        "字符数超了：{}",
        prompt.chars().count()
    );
    assert!(prompt.contains("第 199 条"), "应该按更新时间倒序，优先保留新的");
}
