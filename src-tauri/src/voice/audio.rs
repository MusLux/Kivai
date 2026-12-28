//! 麦克风采集与重采样。
//!
//! 录音只进内存：cpal 的回调把每一帧降混成单声道 f32 追加到一个 `Vec`，
//! 30 秒封顶；停止时整个缓冲区交给识别器，**任何时刻都不写磁盘**。
//!
//! cpal 的 `Stream` 在 Windows 上不是 `Send`（WASAPI 的 COM 对象绑定线程），
//! 所以它只活在这条专门的采集线程里；外面拿到的是一组通道和一个共享缓冲区。
//! 停止 = 给线程发一条消息，线程丢掉 `Stream`（回调随之结束）再回一条「已停」。

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// 识别器固定吃 16 kHz 单声道。
pub const TARGET_RATE: u32 = 16_000;
/// 单次录音上限（秒）。和产品约定一致，UI 上的倒计时也读这个数。
pub const MAX_SECONDS: u32 = 30;

/// 一段正在进行的录音。
pub struct Capture {
    pub sample_rate: u32,
    buffer: Arc<Mutex<Vec<f32>>>,
    truncated: Arc<AtomicBool>,
    stop_tx: mpsc::Sender<()>,
    done_rx: mpsc::Receiver<()>,
}

impl Drop for Capture {
    /// 没走 `finish()` 就被丢掉时也别把采集线程和麦克风晾在那儿。
    /// 正常路径已经停过了，重复发一条 stop 是无害的。
    fn drop(&mut self) {
        let _ = self.stop_tx.send(());
    }
}

impl Capture {
    /// 抄一份当前已经录到的采样。实时预览用：不动采集线程，也不清空缓冲区。
    pub fn snapshot(&self) -> Vec<f32> {
        self.buffer.lock().map(|buffer| buffer.clone()).unwrap_or_default()
    }

    /// 只抄 `offset` 之后的新采样，返回（新增采样，新总数）。
    /// 云端实时推送每 100 ms 要一次，整段复制在 30 秒 48 kHz 时是 5.8 MB/次，
    /// 没必要。
    pub fn snapshot_since(&self, offset: usize) -> (Vec<f32>, usize) {
        let buffer = self
            .buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let total = buffer.len();
        if offset >= total {
            return (Vec::new(), total);
        }
        (buffer[offset..].to_vec(), total)
    }

    /// 停止采集并取回原始采样（设备采样率、单声道、[-1, 1]）。
    pub fn finish(self) -> (Vec<f32>, bool) {
        let _ = self.stop_tx.send(());
        // 采集线程收到消息后先 drop Stream 再回 done；正常应在几十毫秒内完成。
        // 超时也继续往下走：缓冲区里已有的样本仍然可用。
        let _ = self.done_rx.recv_timeout(Duration::from_secs(2));
        let truncated = self.truncated.load(Ordering::Relaxed);
        let samples = self
            .buffer
            .lock()
            .map(|mut buffer| std::mem::take(&mut *buffer))
            .unwrap_or_default();
        (samples, truncated)
    }
}

/// 打开默认麦克风并开始采集。返回时采集线程已经在跑。
pub fn start() -> Result<Capture, String> {
    let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let buffer = Arc::new(Mutex::new(Vec::<f32>::new()));
    let truncated = Arc::new(AtomicBool::new(false));

    let thread_buffer = Arc::clone(&buffer);
    let thread_truncated = Arc::clone(&truncated);
    std::thread::Builder::new()
        .name("kivai-voice-capture".into())
        .spawn(move || {
            match build_stream(&thread_buffer, &thread_truncated) {
                Ok((stream, rate)) => {
                    let _ = ready_tx.send(Ok(rate));
                    // 一直等到用户点停止（或界面取消）。
                    let _ = stop_rx.recv();
                    // 丢掉 Stream，回调立刻停止；然后再报「已停」。
                    drop(stream);
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                }
            }
            let _ = done_tx.send(());
        })
        .map_err(|e| format!("启动录音线程失败：{e}"))?;

    let sample_rate = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "打开麦克风超时。".to_string())??;

    Ok(Capture {
        sample_rate,
        buffer,
        truncated,
        stop_tx,
        done_rx,
    })
}

fn build_stream(
    buffer: &Arc<Mutex<Vec<f32>>>,
    truncated: &Arc<AtomicBool>,
) -> Result<(cpal::Stream, u32), String> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| "没有找到可用的麦克风。".to_string())?;
    let supported = device
        .default_input_config()
        .map_err(|e| format!("读取麦克风默认格式失败：{e}"))?;
    let sample_format = supported.sample_format();
    let config: cpal::StreamConfig = supported.config();
    let sample_rate = config.sample_rate.0;
    let channels = config.channels as usize;
    let cap = MAX_SECONDS as usize * sample_rate as usize;

    let err_fn = |error| eprintln!("Kivai 语音：麦克风采集出错：{error}");

    let stream = match sample_format {
        cpal::SampleFormat::F32 => {
            let buffer = Arc::clone(buffer);
            let truncated = Arc::clone(truncated);
            device.build_input_stream(
                &config,
                move |data: &[f32], _| push(&buffer, &truncated, data, channels, cap, 1.0, 0.0),
                err_fn,
                None,
            )
        }
        cpal::SampleFormat::I16 => {
            let buffer = Arc::clone(buffer);
            let truncated = Arc::clone(truncated);
            device.build_input_stream(
                &config,
                move |data: &[i16], _| {
                    push(
                        &buffer,
                        &truncated,
                        data,
                        channels,
                        cap,
                        1.0 / 32768.0,
                        0.0,
                    )
                },
                err_fn,
                None,
            )
        }
        cpal::SampleFormat::U16 => {
            let buffer = Arc::clone(buffer);
            let truncated = Arc::clone(truncated);
            device.build_input_stream(
                &config,
                move |data: &[u16], _| {
                    push(
                        &buffer,
                        &truncated,
                        data,
                        channels,
                        cap,
                        1.0 / 32768.0,
                        -1.0,
                    )
                },
                err_fn,
                None,
            )
        }
        // 直接返回，不参与下面那个 `map_err`：这里已经是 `String`，而其余分支
        // 是 cpal 的 `BuildStreamError`，塞进同一个 `Result` 会类型对不上。
        other => return Err(format!("麦克风的采样格式 {other:?} 暂不支持。")),
    }
    .map_err(|e| format!("打开麦克风失败：{e}"))?;

    stream
        .play()
        .map_err(|e| format!("开始录音失败：{e}"))?;
    Ok((stream, sample_rate))
}

/// 三种采样格式的统一读取口。`f32` 没有 `Into<f64>`，只能自己定义。
trait ToSample {
    fn to_sample(self) -> f64;
}

impl ToSample for f32 {
    fn to_sample(self) -> f64 {
        self as f64
    }
}

impl ToSample for i16 {
    fn to_sample(self) -> f64 {
        self as f64
    }
}

impl ToSample for u16 {
    fn to_sample(self) -> f64 {
        self as f64
    }
}

/// 把交错的多声道样本降混成单声道并追加到缓冲区。
///
/// `scale` / `offset` 负责把整数样本映射到 [-1, 1]；f32 用 1.0 / 0.0。
fn push<T: Copy + ToSample>(
    buffer: &Arc<Mutex<Vec<f32>>>,
    truncated: &Arc<AtomicBool>,
    data: &[T],
    channels: usize,
    cap: usize,
    scale: f64,
    offset: f64,
) {
    if channels == 0 || data.is_empty() {
        return;
    }
    let Ok(mut out) = buffer.lock() else {
        return;
    };
    if out.len() >= cap {
        truncated.store(true, Ordering::Relaxed);
        return;
    }
    let frames = data.len() / channels;
    let room = (cap - out.len()).min(frames);
    if room < frames {
        truncated.store(true, Ordering::Relaxed);
    }
    out.reserve(room);
    for frame in 0..room {
        let mut sum = 0.0f64;
        for channel in 0..channels {
            sum += data[frame * channels + channel].to_sample();
        }
        out.push(((sum / channels as f64) * scale.max(0.0) + offset) as f32);
    }
}

/// 任意采样率 → 16 kHz 单声道。
///
/// 用 32 抽头的加窗 sinc 自己算，不引重采样库：这段只在用户松开话筒时跑一次，
/// 30 秒音频大约几十毫秒，质量对语音识别绰绰有余；少一个原生依赖就少一处
/// 打包风险。降采样时先按 `16k / 原采样率` 收窄带宽，避免高频折叠。
pub fn to_target_rate(samples: &[f32], sample_rate: u32) -> Vec<f32> {
    // sample_rate = 0 只可能来自坏掉的设备配置；不挡的话 ratio 会是无穷大。
    if samples.is_empty() || sample_rate == 0 {
        return Vec::new();
    }
    if sample_rate == TARGET_RATE {
        return samples.to_vec();
    }
    let ratio = TARGET_RATE as f64 / sample_rate as f64;
    let out_len = (samples.len() as f64 * ratio).round() as usize;
    let cutoff = ratio.min(1.0) * 0.95;
    const HALF: isize = 16;
    let mut out = Vec::with_capacity(out_len);
    for index in 0..out_len {
        let position = index as f64 / ratio;
        let center = position.floor() as isize;
        let mut sum = 0.0f64;
        let mut weight_sum = 0.0f64;
        for tap in (-HALF + 1)..=HALF {
            let source = center + tap;
            if source < 0 || source as usize >= samples.len() {
                continue;
            }
            let x = position - source as f64;
            if x.abs() > HALF as f64 {
                continue;
            }
            let sinc = if x.abs() < 1e-9 {
                1.0
            } else {
                let p = std::f64::consts::PI * cutoff * x;
                p.sin() / p
            };
            // Blackman 窗：|x| = HALF 时归零，两端不截断出台阶。
            let window = 0.42
                + 0.5 * (std::f64::consts::PI * x / HALF as f64).cos()
                + 0.08 * (2.0 * std::f64::consts::PI * x / HALF as f64).cos();
            let weight = cutoff * sinc * window;
            sum += samples[source as usize] as f64 * weight;
            weight_sum += weight;
        }
        out.push(if weight_sum.abs() > 1e-12 {
            (sum / weight_sum) as f32
        } else {
            0.0
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_rate_is_a_no_op() {
        let samples = vec![0.1, -0.2, 0.3];
        assert_eq!(to_target_rate(&samples, TARGET_RATE), samples);
    }

    #[test]
    fn downsampling_preserves_length_and_dc_roughly() {
        let input: Vec<f32> = (0..48_000).map(|_| 0.5).collect();
        let out = to_target_rate(&input, 48_000);
        assert!((out.len() as i64 - 16_000).abs() <= 1);
        // 两端被窗函数削弱，中间的直流电平应基本保留。
        let middle = &out[100..out.len() - 100];
        let mean: f32 = middle.iter().sum::<f32>() / middle.len() as f32;
        assert!((mean - 0.5).abs() < 0.01, "mean = {mean}");
    }
}
