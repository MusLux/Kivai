//! 云端实时语音：录音期间一路 WebSocket 把 PCM 推上去，服务端边收边回
//! 临时文字（`voice:partial`），停止时收尾拿最终结果（`voice:transcript`）。
//!
//! ## 协议
//!
//! 百炼的 `qwen3-asr-flash-realtime` 只提供 WebSocket 实时接口：
//! `wss://{host}/api-ws/v1/realtime?model=…`，Bearer 鉴权。手动模式
//! （`turn_detection: null`）下由我们自己 commit + finish。
//!
//! - 中间结果：`conversation.item.input_audio_transcription.text`，
//!   已定稿的前缀在 `text`、还没定稿的尾巴在 `stash`，界面显示两者拼接；
//! - 最终结果：`conversation.item.input_audio_transcription.completed` 的
//!   `transcript`，一个会话可能分多句，按到达顺序拼起来。
//!
//! 音频要求 16 kHz 单声道 PCM16、不带 WAV 头；每块 base64 后放进 `audio`。
//! 采集是设备采样率，所以这里带一个跨块续接的线性重采样器：块与块之间不
//! 重新起头，避免每 100 ms 在接缝处把音量压下去一次。
//!
//! 实时会话在「点话筒开始录音」时就建立；连不上会直接让开始录音失败并给出
//! 原因，而不是等用户说完才报错。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::state::AppState;

use super::audio::TARGET_RATE;
use super::cloud::{self, CloudConfig};
use super::{Phase, VoicePartial, VOICE_PARTIAL_EVENT};

type Ws = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// 每 100 ms 看一次有没有新采样。也是音频推送的节奏。
const PUMP_INTERVAL: Duration = Duration::from_millis(100);
/// 连接（含 TLS 握手）的上限。超了就别让用户干等。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// 停止后等服务端收尾的上限。正常情况下几百毫秒内就 `session.finished`。
const FINISH_TIMEOUT: Duration = Duration::from_secs(20);
/// 每块 base64 前的 PCM16 字节数：100 ms @ 16 kHz 单声道。
const APPEND_BYTES: usize = 3200;

/// 一次实时会话的句柄。
pub struct StreamSession {
    stop: Arc<AtomicBool>,
    abort: Arc<AtomicBool>,
    result: mpsc::Receiver<Result<String, String>>,
    /// 句柄只用来占着线程；丢弃即分离（和本地预览线程一样，不 join）。
    _thread: Option<std::thread::JoinHandle<()>>,
}

impl StreamSession {
    /// 正常收尾：发完剩下的音频、commit、finish，等服务端给最终文字。
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// 取消：不 commit、不等结果，连接直接丢掉。
    pub fn abort(&self) {
        self.abort.store(true, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
    }

    /// 等最终文字。调用前 `take_capture` 已经置过 stop；这里再置一次是兜底。
    pub fn wait(self, timeout: Duration) -> Result<String, String> {
        self.request_stop();
        match self.result.recv_timeout(timeout) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err("实时语音没有在限定时间内返回结果，网络可能太慢。".into())
            }
            // 线程已经退出却没发结果：只会是线程起不来这种硬错误。
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("实时语音连接已经断开，这一段没有识别。".into())
            }
        }
    }
}

/// 建立实时会话。**阻塞到连接就绪或失败**：连不上要让「开始录音」当场失败。
pub fn spawn(
    app: AppHandle,
    config: &CloudConfig,
    recording_id: u64,
) -> std::result::Result<StreamSession, String> {
    let url = ws_url(&config.base_url, &config.model)?;
    let stop = Arc::new(AtomicBool::new(false));
    let abort = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let (result_tx, result_rx) = mpsc::channel::<Result<String, String>>();

    let thread = {
        let stop = Arc::clone(&stop);
        let abort = Arc::clone(&abort);
        let api_key = config.api_key.clone();
        std::thread::Builder::new()
            .name("kivai-voice-realtime".into())
            .spawn(move || {
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let ready = ready_tx.clone();
                        match tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                        {
                            Ok(runtime) => runtime.block_on(run(
                                app,
                                url,
                                api_key,
                                stop,
                                abort,
                                ready_tx,
                                recording_id,
                            )),
                            Err(error) => {
                                let message =
                                    format!("启动实时语音运行时失败：{error}");
                                let _ = ready.send(Err(message.clone()));
                                Err(message)
                            }
                        }
                    }))
                    .unwrap_or_else(|_| Err("实时语音线程异常退出。".into()));
                let _ = result_tx.send(outcome);
            })
            .map_err(|error| format!("启动实时语音线程失败：{error}"))?
    };

    match ready_rx.recv_timeout(CONNECT_TIMEOUT + Duration::from_secs(2)) {
        Ok(Ok(())) => Ok(StreamSession {
            stop,
            abort,
            result: result_rx,
            _thread: Some(thread),
        }),
        // 失败时线程也已经把同样的原因塞进结果通道了；这里直接返回，
        // 让 `voice_start` 当场报错，别让用户对着一个没反应的录音界面说话。
        Ok(Err(error)) => {
            abort.store(true, Ordering::SeqCst);
            Err(error)
        }
        Err(_) => {
            abort.store(true, Ordering::SeqCst);
            Err("连接实时语音服务超时。".into())
        }
    }
}

/// 「测试」按钮：连一次实时接口、推 1 秒静音、正常收尾。只验证地址 / Key /
/// 模型 / 协议通不通，不验证识别质量。
pub async fn probe(config: &CloudConfig) -> Result<u64, String> {
    let started = Instant::now();
    let url = ws_url(&config.base_url, &config.model)?;
    let mut ws = connect(&url, &config.api_key).await?;

    let silence = vec![0.0f32; TARGET_RATE as usize];
    send_audio(&mut ws, &silence).await?;
    send_json(
        &mut ws,
        json!({ "type": "input_audio_buffer.commit", "event_id": event_id() }),
    )
    .await?;
    send_json(
        &mut ws,
        json!({ "type": "session.finish", "event_id": event_id() }),
    )
    .await?;

    let deadline = Instant::now() + FINISH_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                match value["type"].as_str().unwrap_or("") {
                    "session.finished" => break,
                    // 1 秒静音没有词时服务端会报这个码；测试要算通过。
                    "error" if no_words_error(&value) => break,
                    "error" => {
                        return Err(format!(
                            "实时语音服务返回错误：{}",
                            error_message(&value)
                        ))
                    }
                    _ => {}
                }
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => break,
            Ok(Some(Err(error))) => {
                return Err(format!("实时语音连接中断：{error}"))
            }
            Ok(Some(Ok(_))) => {}
            Err(_) => break,
        }
    }
    Ok(started.elapsed().as_millis() as u64)
}

/// 会话主循环：推音频、收临时文字、停止时收尾。
async fn run(
    app: AppHandle,
    url: String,
    api_key: String,
    stop: Arc<AtomicBool>,
    abort: Arc<AtomicBool>,
    ready: mpsc::Sender<Result<(), String>>,
    recording_id: u64,
) -> Result<String, String> {
    let mut ws = match connect(&url, &api_key).await {
        Ok(ws) => {
            let _ = ready.send(Ok(()));
            ws
        }
        Err(error) => {
            let _ = ready.send(Err(error.clone()));
            return Err(error);
        }
    };

    let mut ticker = tokio::time::interval(PUMP_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sent = 0usize;
    let mut resampler = StreamResampler::default();
    let mut last_partial = String::new();
    let mut completed = String::new();
    let mut ended = false;
    // 服务端明确说过「这段里没有词」：收尾时按空结果处理，不当故障。
    let mut no_words = false;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if abort.load(Ordering::SeqCst) {
                    return Err("已取消".into());
                }
                // 把这一拍新到的采样推上去；停止时也把最后一段冲干净。
                if let Some((tail, total, rate)) = snapshot(&app, recording_id, sent) {
                    if !tail.is_empty() {
                        let mut pcm = Vec::new();
                        resampler.push(&tail, rate, &mut pcm);
                        send_audio(&mut ws, &pcm).await?;
                        sent = total;
                    }
                }
                if stop.load(Ordering::SeqCst) {
                    break;
                }
            }
            incoming = ws.next() => {
                match handle_incoming(
                    incoming,
                    &app,
                    recording_id,
                    &mut last_partial,
                    &mut completed,
                    &mut no_words,
                )? {
                    Flow::Continue => {}
                    Flow::Finished | Flow::Closed => {
                        ended = true;
                        break;
                    }
                }
            }
        }
    }

    // 手动模式：提交剩余音频并结束会话。连接已经断掉时发送失败，忽略即可，
    // 后面从已经收到的结果里挑。
    if !abort.load(Ordering::SeqCst) {
        let _ = send_json(
            &mut ws,
            json!({ "type": "input_audio_buffer.commit", "event_id": event_id() }),
        )
        .await;
        let _ = send_json(
            &mut ws,
            json!({ "type": "session.finish", "event_id": event_id() }),
        )
        .await;
    }

    let deadline = Instant::now() + FINISH_TIMEOUT;
    while !ended && !abort.load(Ordering::SeqCst) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(incoming) => match handle_incoming(
                incoming,
                &app,
                recording_id,
                &mut last_partial,
                &mut completed,
                &mut no_words,
            )? {
                Flow::Continue => {}
                Flow::Finished | Flow::Closed => break,
            },
            Err(_) => break,
        }
    }

    if abort.load(Ordering::SeqCst) {
        return Err("已取消".into());
    }
    // 没说话：给空串，让前端走「没识别出文字」的轻提示，而不是报错。
    if no_words {
        return Ok(String::new());
    }

    let text = completed.trim().to_string();
    if !text.is_empty() {
        return Ok(text);
    }
    // 没等到 completed 但已经有临时文字：用它兜底，总比丢掉好。
    let fallback = last_partial.trim().to_string();
    if !fallback.is_empty() {
        return Ok(fallback);
    }
    Err("实时语音没有返回文字，可能是没说话或网络中断。".into())
}

enum Flow {
    Continue,
    /// 服务端说会话结束了。
    Finished,
    /// 对端关了连接。
    Closed,
}

fn handle_incoming(
    incoming: Option<
        Result<Message, tokio_tungstenite::tungstenite::Error>,
    >,
    app: &AppHandle,
    recording_id: u64,
    last_partial: &mut String,
    completed: &mut String,
    no_words: &mut bool,
) -> Result<Flow, String> {
    let message = match incoming {
        None => return Ok(Flow::Closed),
        Some(Err(error)) => return Err(format!("实时语音连接中断：{error}")),
        Some(Ok(message)) => message,
    };
    let text = match message {
        Message::Text(text) => text,
        Message::Close(_) => return Ok(Flow::Closed),
        _ => return Ok(Flow::Continue),
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Ok(Flow::Continue);
    };
    match value["type"].as_str().unwrap_or("") {
        "conversation.item.input_audio_transcription.text" => {
            // 已定稿的前缀 + 还没定稿的尾巴。个别版本只给 transcript。
            let mut text = value["text"].as_str().unwrap_or("").to_string();
            text.push_str(value["stash"].as_str().unwrap_or(""));
            if text.is_empty() {
                text = value["transcript"].as_str().unwrap_or("").to_string();
            }
            let text = text.trim().to_string();
            if !text.is_empty() && text != *last_partial {
                *last_partial = text.clone();
                emit_partial(app, recording_id, &text);
            }
        }
        "conversation.item.input_audio_transcription.completed" => {
            if let Some(text) = value["transcript"].as_str() {
                let text = text.trim();
                if !text.is_empty() {
                    completed.push_str(text);
                }
            }
        }
        "session.finished" => return Ok(Flow::Finished),
        "error" => {
            // 静音 / 没说话不是故障：记下来，收尾时当空结果。
            if no_words_error(&value) {
                *no_words = true;
                return Ok(Flow::Finished);
            }
            return Err(format!(
                "实时语音服务返回错误：{}",
                error_message(&value)
            ))
        }
        _ => {}
    }
    Ok(Flow::Continue)
}

fn error_message(value: &Value) -> String {
    value["message"]
        .as_str()
        .or_else(|| value["error"]["message"].as_str())
        .unwrap_or("服务端没有给出原因")
        .to_string()
}

/// 服务端明确说「这段音频里没有词」。静音、没说话会走到这里，批量接口
/// 也一样（`ASR_RESPONSE_HAVE_NO_WORDS`），不是连接或配置问题。
fn no_words_error(value: &Value) -> bool {
    [
        value["message"].as_str(),
        value["code"].as_str(),
        value["error"]["message"].as_str(),
        value["error"]["code"].as_str(),
    ]
    .into_iter()
    .flatten()
    .any(|text| text.to_ascii_uppercase().contains("ASR_RESPONSE_HAVE_NO_WORDS"))
}

/// 临时文字只在**这一轮录音还在进行**时发；停止之后的迟到结果不再碰输入框
/// （最终结果走 `voice:transcript`）。
fn emit_partial(app: &AppHandle, recording_id: u64, text: &str) {
    let state = app.state::<AppState>();
    let (phase, started, _, _) = state.voice.phase();
    if phase != Phase::Recording || state.voice.recording_id() != recording_id {
        return;
    }
    let recording_ms = started
        .map(|at| at.elapsed().as_millis() as u64)
        .unwrap_or_default();
    let _ = app.emit(
        VOICE_PARTIAL_EVENT,
        VoicePartial {
            text: text.to_string(),
            recording_id,
            recording_ms,
        },
    );
}

/// 取「上次之后」的新采样。阶段或录音号对不上就当没有（迟到的线程）。
fn snapshot(
    app: &AppHandle,
    recording_id: u64,
    offset: usize,
) -> Option<(Vec<f32>, usize, u32)> {
    let state = app.state::<AppState>();
    let (phase, _, _, _) = state.voice.phase();
    if phase != Phase::Recording || state.voice.recording_id() != recording_id {
        return None;
    }
    state.voice.snapshot_since(offset)
}

async fn connect(url: &str, api_key: &str) -> Result<Ws, String> {
    let mut request = url
        .into_client_request()
        .map_err(|error| format!("实时语音地址无效：{error}"))?;
    let key = api_key.trim();
    if !key.is_empty() {
        let value = format!("Bearer {key}")
            .parse()
            .map_err(|_| "API Key 里有不能放进请求头的字符。".to_string())?;
        request.headers_mut().insert("Authorization", value);
    }

    // 连接被瞬时限流 / 重置（10054）时重试一次；超时不重试，否则开始录音
    // 要干等两个 CONNECT_TIMEOUT。`spawn` 那边的就绪等待比它多留了 2 秒。
    let mut attempt = 0;
    let (mut ws, _) = loop {
        match tokio::time::timeout(
            CONNECT_TIMEOUT,
            tokio_tungstenite::connect_async(request.clone()),
        )
        .await
        {
            Ok(Ok(pair)) => break pair,
            Ok(Err(error)) if attempt == 0 => {
                eprintln!("Kivai 语音：实时连接失败，重试一次：{error}");
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            Ok(Err(error)) => {
                return Err(format!("连接实时语音服务失败：{error}"))
            }
            Err(_) => return Err("连接实时语音服务超时。".to_string()),
        }
    };

    // 等服务端把会话建起来再配置；个别实现不发 `session.created`，超时就往下走。
    let _ = tokio::time::timeout(Duration::from_secs(2), ws.next()).await;

    send_json(
        &mut ws,
        json!({
            "type": "session.update",
            "event_id": event_id(),
            "session": {
                "input_audio_format": "pcm",
                "sample_rate": TARGET_RATE,
                "input_audio_transcription": {},
                // 手动提交：停止录音才 commit，不靠服务端 VAD 断句。
                "turn_detection": null
            }
        }),
    )
    .await?;
    // 等 `session.updated`；等不到也不影响后面的 append（顺序由连接保证）。
    let _ = tokio::time::timeout(Duration::from_secs(2), ws.next()).await;
    Ok(ws)
}

async fn send_audio(ws: &mut Ws, pcm: &[f32]) -> Result<(), String> {
    if pcm.is_empty() {
        return Ok(());
    }
    for chunk in pcm16(pcm).chunks(APPEND_BYTES) {
        send_json(
            ws,
            json!({
                "type": "input_audio_buffer.append",
                "event_id": event_id(),
                "audio": cloud::base64(chunk)
            }),
        )
        .await?;
    }
    Ok(())
}

async fn send_json(ws: &mut Ws, value: Value) -> Result<(), String> {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .map_err(|error| format!("实时语音发送失败：{error}"))
}

/// 16 kHz 单声道 f32 → PCM16 小端字节。
fn pcm16(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// 实时接口的地址：保留接入点主机，换成 `/api-ws/v1/realtime`。
fn ws_url(base_url: &str, model: &str) -> Result<String, String> {
    let (scheme, _) = base_url.split_once("://").ok_or_else(|| {
        format!("语音接入点地址看不懂（缺少 http:// 或 https://）：{base_url}")
    })?;
    let authority = cloud::authority(base_url)
        .ok_or_else(|| format!("语音接入点地址里没有主机名：{base_url}"))?;
    let scheme = if scheme.eq_ignore_ascii_case("http") {
        "ws"
    } else {
        "wss"
    };
    Ok(format!(
        "{scheme}://{authority}/api-ws/v1/realtime?model={model}"
    ))
}

fn event_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// 跨块续接的线性重采样器。
///
/// 每块单独用 `audio::to_target_rate` 会在块边界处重新起头，短块边缘的
/// 加权会被窗函数削掉——100 ms 一块，等于每 100 ms 掉一次音量。这里把
/// 小数位置和上一块最后一个样本带过来，相位保持连续。
#[derive(Default)]
struct StreamResampler {
    rate: u32,
    step: f64,
    pos: f64,
    prev: f32,
    primed: bool,
}

impl StreamResampler {
    fn push(&mut self, input: &[f32], rate: u32, out: &mut Vec<f32>) {
        if input.is_empty() || rate == 0 {
            return;
        }
        if rate != self.rate {
            self.rate = rate;
            self.step = rate as f64 / TARGET_RATE as f64;
            self.pos = 0.0;
            self.primed = false;
        }
        if !self.primed {
            self.prev = input[0];
            self.primed = true;
        }
        if rate == TARGET_RATE {
            out.extend_from_slice(input);
            self.prev = *input.last().expect("非空在上面的判断里");
            return;
        }
        if self.step <= 0.0 {
            return;
        }

        let len = input.len() as f64;
        while self.pos < len {
            let index = self.pos.floor();
            let fraction = self.pos - index;
            let at = index as isize;
            let first = if at < 0 {
                self.prev
            } else {
                input[at as usize]
            };
            let second = input.get(at as usize + 1).copied().unwrap_or(first);
            out.push(
                (first as f64 + (second as f64 - first as f64) * fraction)
                    as f32,
            );
            self.pos += self.step;
        }
        self.pos -= len;
        self.prev = *input.last().expect("非空在上面的判断里");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_url_keeps_the_access_point_host() {
        assert_eq!(
            ws_url(
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "qwen3-asr-flash-realtime"
            )
            .unwrap(),
            "wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=qwen3-asr-flash-realtime"
        );
        assert_eq!(
            ws_url(
                "https://ws-1.cn-beijing.maas.aliyuncs.com/v1",
                "m"
            )
            .unwrap(),
            "wss://ws-1.cn-beijing.maas.aliyuncs.com/api-ws/v1/realtime?model=m"
        );
        assert!(ws_url("dashscope.aliyuncs.com/v1", "m").is_err());
    }

    #[test]
    fn resampler_continues_across_chunks() {
        let mut resampler = StreamResampler::default();
        let mut out = Vec::new();
        // 48 kHz → 16 kHz：三块 480 个样本，合计约 480 个输出。
        for _ in 0..3 {
            resampler.push(&vec![0.5f32; 480], 48_000, &mut out);
        }
        assert!(out.len().abs_diff(480) <= 2, "got {}", out.len());
        assert!(out.iter().all(|sample| (*sample - 0.5).abs() < 1e-3));
    }

    #[test]
    fn input_at_target_rate_passes_through() {
        let mut resampler = StreamResampler::default();
        let mut out = Vec::new();
        resampler.push(&[0.1, 0.2, 0.3], TARGET_RATE, &mut out);
        assert_eq!(out, vec![0.1, 0.2, 0.3]);
    }
}
