//! 音频文件解封装：只认 **WAV（未压缩 PCM / 浮点）**。
//!
//! Kivai 不做解码、转码、从视频抽音轨——那些是用户拿外部工具（例如
//! OpenMontage / ffmpeg）做的事。这里只把 WAV 的采样数据读成单声道 f32，
//! 并把「为什么这个文件不行」说清楚，方便模型或用户自己去转格式。
//!
//! 上限：文件 200 MB、时长 10 分钟（[`MAX_AUDIO_SECONDS`]）。WAV 头里声明的
//! data 长度不可信时以文件实际长度为准（被截断的 WAV 也能读）。

use std::path::Path;

/// 单个音频文件的大小上限。
pub const MAX_AUDIO_BYTES: u64 = 200 * 1024 * 1024;
/// 单段音频的时长上限（秒）。
pub const MAX_AUDIO_SECONDS: u32 = 600;
/// 读 WAV 头时最多看这么多前缀字节（fmt 块 + 可能夹在前面的 LIST 等）。
const HEADER_PREFIX_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WavEncoding {
    Pcm,
    Float,
}

impl WavEncoding {
    pub fn label(self) -> &'static str {
        match self {
            WavEncoding::Pcm => "PCM",
            WavEncoding::Float => "浮点",
        }
    }
}

/// WAV 的基本参数。`duration_ms` 按头里的采样帧数算。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WavInfo {
    pub encoding: WavEncoding,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits: u16,
    pub duration_ms: u64,
}

impl WavInfo {
    /// 给报告看的一行，例如 `WAV PCM 16 位`、`WAV 浮点 32 位`。
    pub fn format_label(&self) -> String {
        format!("WAV {} {} 位", self.encoding.label(), self.bits)
    }
}

/// 解码后的单声道采样（原始采样率，还没重采样）。
#[derive(Debug)]
pub struct DecodedWav {
    pub info: WavInfo,
    pub samples: Vec<f32>,
}

/// 文件头是不是 RIFF/WAVE。
pub fn looks_like_wav(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
}

/// 认得出的音频/视频容器格式名。只看文件头，不看扩展名。
pub fn sniff_audio_format(bytes: &[u8]) -> Option<&'static str> {
    if looks_like_wav(bytes) {
        return Some("WAV");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"AVI " {
        return Some("AVI");
    }
    if bytes.len() >= 3 && &bytes[0..3] == b"ID3" {
        return Some("MP3");
    }
    if bytes.starts_with(b"fLaC") {
        return Some("FLAC");
    }
    if bytes.starts_with(b"OggS") {
        return Some("Ogg（Opus/Vorbis）");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return Some("M4A/MP4");
    }
    if bytes.len() >= 4 && bytes[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Some("WebM/MKV");
    }
    if bytes.starts_with(b"FORM") {
        return Some("AIFF");
    }
    if bytes.starts_with(b"MThd") {
        return Some("MIDI");
    }
    None
}

/// 扩展名看起来是音频/视频（MP3 等没有固定文件头的格式靠它兜底）。
fn audio_like_extension(name: &str) -> bool {
    let lower = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "mp3"
            | "wav"
            | "m4a"
            | "aac"
            | "flac"
            | "ogg"
            | "oga"
            | "opus"
            | "wma"
            | "amr"
            | "aiff"
            | "aif"
            | "mid"
            | "midi"
            | "mp4"
            | "m4v"
            | "mov"
            | "mkv"
            | "webm"
            | "avi"
            | "wmv"
            | "3gp"
    )
}

/// 这个文件是不是「音频/视频、但不是 WAV」——是的话给一句怎么处理的提示。
///
/// `prefix` 只需文件前几十字节；`name` 用来兜底 MP3 这种没 ID3 头的情况。
pub fn non_wav_audio_hint(name: &str, prefix: &[u8]) -> Option<String> {
    let detected = sniff_audio_format(prefix);
    if detected == Some("WAV") {
        return None;
    }
    let is_mp3_magic =
        prefix.len() >= 2 && prefix[0] == 0xFF && (prefix[1] & 0xE0) == 0xE0;
    match detected {
        Some(format) => Some(format!(
            "「{name}」是 {format} 格式，Kivai 只识别未压缩 WAV（PCM 或浮点）。\
             先用外部工具把它转成 WAV 再试；视频里的音轨也一样，先抽出音频并转成 WAV。"
        )),
        None if is_mp3_magic && audio_like_extension(name) => Some(format!(
            "「{name}」看起来是 MP3，Kivai 只识别未压缩 WAV（PCM 或浮点）。\
             先用外部工具把它转成 WAV 再试。"
        )),
        None if audio_like_extension(name) => Some(format!(
            "「{name}」是音频/视频文件，Kivai 只识别未压缩 WAV（PCM 或浮点）。\
             先用外部工具把它转成 WAV 再试；视频里的音轨要先抽出来。"
        )),
        None => None,
    }
}

struct WavFormat {
    encoding: WavEncoding,
    channels: u16,
    sample_rate: u32,
    bits: u16,
    block_align: u16,
}

struct ParsedHeader {
    format: WavFormat,
    data_start: usize,
    data_len: u64,
}

fn parse_fmt(chunk: &[u8]) -> Result<WavFormat, String> {
    if chunk.len() < 16 {
        return Err("WAV 的 fmt 块不完整。".into());
    }
    let tag = u16::from_le_bytes([chunk[0], chunk[1]]);
    let channels = u16::from_le_bytes([chunk[2], chunk[3]]);
    let sample_rate = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
    let block_align = u16::from_le_bytes([chunk[12], chunk[13]]);
    let bits = u16::from_le_bytes([chunk[14], chunk[15]]);

    // 0xFFFE = WAVE_FORMAT_EXTENSIBLE：真实格式在 SubFormat GUID 的头两个字节。
    let effective_tag = if tag == 0xFFFE {
        if chunk.len() < 40 {
            return Err("WAV 的扩展格式块（fmt 扩展部分）不完整。".into());
        }
        u16::from_le_bytes([chunk[24], chunk[25]])
    } else {
        tag
    };
    let encoding = match effective_tag {
        1 => WavEncoding::Pcm,
        3 => WavEncoding::Float,
        other => {
            return Err(format!(
                "WAV 里的编码格式是 0x{other:04X}，还不支持；只支持未压缩 PCM 和浮点 WAV。\
                 用外部工具转成 16 位 PCM WAV 再试。"
            ));
        }
    };

    if channels == 0 || channels > 16 {
        return Err(format!("WAV 声道数 {channels} 不合理（支持 1–16 声道）。"));
    }
    if sample_rate == 0 || sample_rate > 384_000 {
        return Err(format!(
            "WAV 采样率 {sample_rate} Hz 不合理（支持到 384000 Hz）。"
        ));
    }
    match (encoding, bits) {
        (WavEncoding::Pcm, 8 | 16 | 24 | 32) => {}
        (WavEncoding::Float, 32 | 64) => {}
        _ => {
            return Err(format!(
                "WAV 的位深 {bits} 位（{}）还不支持；PCM 支持 8/16/24/32 位，浮点支持 32/64 位。\
                 用外部工具转成 16 位 PCM WAV 再试。",
                encoding.label()
            ));
        }
    }
    let expected_align = (u32::from(channels) * u32::from(bits) + 7) / 8;
    if expected_align == 0 || expected_align > u16::MAX as u32 {
        return Err("WAV 的块对齐参数算不出来。".into());
    }
    let block_align = if block_align == 0 {
        expected_align as u16
    } else {
        block_align
    };
    if u32::from(block_align) != expected_align {
        return Err(format!(
            "WAV 的块对齐参数（{block_align}）和声道数/位深对不上（应为 {expected_align}）。"
        ));
    }
    Ok(WavFormat {
        encoding,
        channels,
        sample_rate,
        bits,
        block_align,
    })
}

fn finish_header(header: ParsedHeader, total_len: u64) -> Result<(WavInfo, usize, u64), String> {
    let block = u64::from(header.format.block_align);
    if block == 0 {
        return Err("WAV 的块对齐参数为 0。".into());
    }
    let frames = header.data_len / block;
    if frames == 0 {
        return Err("音频是空的（没有采样数据）。".into());
    }
    let rate = u64::from(header.format.sample_rate);
    let duration_ms = frames.saturating_mul(1000) / rate;
    if frames as f64 / rate as f64 > f64::from(MAX_AUDIO_SECONDS) + 0.001 {
        return Err(format!(
            "音频时长 {}，超过上限 {} 分钟。先截短，或者用外部工具切成几段再转。",
            format_seconds(frames as f64 / rate as f64),
            MAX_AUDIO_SECONDS / 60
        ));
    }
    let data_end = (header.data_start as u64)
        .saturating_add(header.data_len)
        .min(total_len);
    let bytes_available = data_end.saturating_sub(header.data_start as u64);
    let usable_len = (bytes_available / block) * block;
    if usable_len == 0 {
        return Err("音频是空的（data 块没有有效采样）。".into());
    }
    let info = WavInfo {
        encoding: header.format.encoding,
        channels: header.format.channels,
        sample_rate: header.format.sample_rate,
        bits: header.format.bits,
        duration_ms,
    };
    Ok((info, header.data_start, usable_len))
}

fn parse_header(prefix: &[u8], total_len: u64) -> Result<ParsedHeader, String> {
    let mut pos = 12usize;
    let mut fmt: Option<WavFormat> = None;
    let mut data: Option<(usize, u64)> = None;
    while pos + 8 <= prefix.len() {
        let id = &prefix[pos..pos + 4];
        let declared = u32::from_le_bytes([
            prefix[pos + 4],
            prefix[pos + 5],
            prefix[pos + 6],
            prefix[pos + 7],
        ]) as u64;
        let body = pos + 8;
        if id == b"fmt " {
            if declared < 16 {
                return Err("WAV 的 fmt 块太短。".into());
            }
            let end = (body as u64 + declared).min(prefix.len() as u64) as usize;
            if end < body + 16 {
                return Err("WAV 的 fmt 块不完整。".into());
            }
            fmt = Some(parse_fmt(&prefix[body..end])?);
        } else if id == b"data" {
            let remaining = total_len.saturating_sub(body as u64);
            let len = if declared == 0 || declared == 0xFFFF_FFFF || declared > remaining {
                remaining
            } else {
                declared
            };
            data = Some((body, len));
        }
        if fmt.is_some() && data.is_some() {
            break;
        }
        let next = body as u64 + declared + (declared & 1);
        if next >= total_len || next as usize >= prefix.len() {
            break;
        }
        pos = next as usize;
    }
    let Some(format) = fmt else {
        return Err("WAV 头里缺少 fmt 块。".into());
    };
    let Some((data_start, data_len)) = data else {
        return Err("WAV 头里缺少 data 块（或者文件被截断了）。".into());
    };
    Ok(ParsedHeader {
        format,
        data_start,
        data_len,
    })
}

/// 从文件前缀（不要求包含 data 块正文）和文件真实总长度里读 WAV 头。
/// `name` 只出现在错误文案里。
pub fn inspect_wav_prefix(name: &str, prefix: &[u8], total_len: u64) -> Result<WavInfo, String> {
    if looks_like_wav(prefix) && prefix.len() >= 12 {
        let header = parse_header(prefix, total_len)?;
        return finish_header(header, total_len).map(|(info, _, _)| info);
    }
    Err(non_wav_audio_hint(name, prefix)
        .unwrap_or_else(|| format!("「{name}」不是 WAV 文件（文件头不是 RIFF/WAVE）。")))
}

/// 读文件的 WAV 头（只看文件前 64 KiB）。`total_len` 是文件实际大小。
pub fn read_wav_info(path: &Path, total_len: u64) -> Result<WavInfo, String> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("打开音频文件失败（{}）：{error}", path.display()))?;
    let mut prefix = vec![0u8; HEADER_PREFIX_BYTES];
    let read = read_prefix(&mut file, &mut prefix)
        .map_err(|error| format!("读取音频文件头失败（{}）：{error}", path.display()))?;
    prefix.truncate(read);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    inspect_wav_prefix(&name, &prefix, total_len)
}

fn read_prefix(file: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    use std::io::Read;
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// 把整个 WAV 字节解码成单声道 f32（原始采样率）。多声道取平均。
pub fn decode_wav(bytes: &[u8]) -> Result<DecodedWav, String> {
    if !looks_like_wav(bytes) {
        return Err(non_wav_audio_hint("音频", bytes)
            .unwrap_or_else(|| "不是 WAV 文件（文件头不是 RIFF/WAVE）。".to_string()));
    }
    let header = parse_header(bytes, bytes.len() as u64)?;
    let (info, data_start, usable_len) = finish_header(header, bytes.len() as u64)?;
    let block = block_align(&info);
    let data_end = data_start + usable_len as usize;
    let data = decode_pcm_samples(&bytes[data_start..data_end], &info, block)?;
    Ok(DecodedWav { info, samples: data })
}

fn block_align(info: &WavInfo) -> usize {
    (usize::from(info.channels) * usize::from(info.bits) + 7) / 8
}

fn decode_pcm_samples(
    data: &[u8],
    info: &WavInfo,
    block: usize,
) -> Result<Vec<f32>, String> {
    if block == 0 || data.len() < block {
        return Err("音频是空的（没有采样数据）。".into());
    }
    let channels = usize::from(info.channels);
    let frames = data.len() / block;
    let mut out = Vec::with_capacity(frames);
    let sample_bytes = usize::from(info.bits) / 8;
    let read_one = |frame: &[u8], channel: usize| -> f64 {
        let at = channel * sample_bytes;
        let slice = &frame[at..at + sample_bytes];
        match (info.encoding, info.bits) {
            (WavEncoding::Pcm, 8) => (f64::from(slice[0]) - 128.0) / 128.0,
            (WavEncoding::Pcm, 16) => {
                f64::from(i16::from_le_bytes([slice[0], slice[1]])) / 32768.0
            }
            (WavEncoding::Pcm, 24) => {
                let raw = i32::from_le_bytes([0, slice[0], slice[1], slice[2]]) >> 8;
                f64::from(raw) / 8_388_608.0
            }
            (WavEncoding::Pcm, 32) => {
                f64::from(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
                    / 2_147_483_648.0
            }
            (WavEncoding::Float, 32) => {
                f64::from(f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
            }
            (WavEncoding::Float, 64) => f64::from_le_bytes([
                slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
            ]),
            _ => 0.0,
        }
    };
    for frame in data.chunks_exact(block) {
        let mut sum = 0.0f64;
        for channel in 0..channels {
            sum += read_one(frame, channel);
        }
        let value = sum / channels as f64;
        out.push(if value.is_finite() {
            value.clamp(-1.0, 1.0) as f32
        } else {
            0.0
        });
    }
    Ok(out)
}

/// 把秒数写成「x 分 y 秒 / x.x 秒」。
pub fn format_seconds(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "0.0 秒".into();
    }
    if seconds >= 60.0 {
        let minutes = (seconds / 60.0).floor() as u64;
        let rest = seconds - minutes as f64 * 60.0;
        format!("{minutes} 分 {rest:.1} 秒")
    } else {
        format!("{seconds:.1} 秒")
    }
}

/// 把毫秒时长写成 `mm:ss.s`（报告头用）。
pub fn format_clock(ms: u64) -> String {
    let total_tenths = ms / 100;
    let minutes = total_tenths / 600;
    let seconds = (total_tenths % 600) as f64 / 10.0;
    format!("{minutes:02}:{seconds:04.1}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav_bytes(
        tag: u16,
        channels: u16,
        sample_rate: u32,
        bits: u16,
        data: &[u8],
    ) -> Vec<u8> {
        let block = channels * bits / 8;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36u32 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * u32::from(block)).to_le_bytes());
        out.extend_from_slice(&block.to_le_bytes());
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn decodes_pcm16_mono() {
        let mut data = Vec::new();
        for value in [0i16, i16::MAX, i16::MIN] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        let bytes = wav_bytes(1, 1, 16000, 16, &data);
        let decoded = decode_wav(&bytes).expect("decode");
        assert_eq!(decoded.info.channels, 1);
        assert_eq!(decoded.info.sample_rate, 16000);
        assert_eq!(decoded.info.bits, 16);
        assert_eq!(decoded.info.encoding, WavEncoding::Pcm);
        assert_eq!(decoded.info.duration_ms, 0);
        assert_eq!(decoded.samples.len(), 3);
        assert!((decoded.samples[1] - 1.0).abs() < 1e-4);
        assert!((decoded.samples[2] + 1.0).abs() < 1e-4);
    }

    #[test]
    fn decodes_pcm8_24_32_and_float() {
        let pcm8 = wav_bytes(1, 1, 8000, 8, &[128, 255, 0]);
        let d8 = decode_wav(&pcm8).expect("8-bit");
        assert_eq!(d8.samples.len(), 3);
        assert!(d8.samples[0].abs() < 1e-6);
        assert!((d8.samples[1] - 127.0 / 128.0).abs() < 1e-4);
        assert!((d8.samples[2] + 1.0).abs() < 1e-4);

        let mut pcm24 = Vec::new();
        pcm24.extend_from_slice(&[0x00, 0x00, 0x40]); // +0.5
        pcm24.extend_from_slice(&[0x00, 0x00, 0xC0]); // -0.5
        let d24 = decode_wav(&wav_bytes(1, 1, 8000, 24, &pcm24)).expect("24-bit");
        assert!((d24.samples[0] - 0.5).abs() < 1e-4);
        assert!((d24.samples[1] + 0.5).abs() < 1e-4);

        let mut pcm32 = Vec::new();
        pcm32.extend_from_slice(&1_073_741_824i32.to_le_bytes()); // +0.5
        let d32 = decode_wav(&wav_bytes(1, 1, 8000, 32, &pcm32)).expect("32-bit");
        assert!((d32.samples[0] - 0.5).abs() < 1e-4);

        let mut f32data = Vec::new();
        f32data.extend_from_slice(&0.25f32.to_le_bytes());
        f32data.extend_from_slice(&(-0.75f32).to_le_bytes());
        let df = decode_wav(&wav_bytes(3, 1, 8000, 32, &f32data)).expect("float32");
        assert_eq!(df.info.encoding, WavEncoding::Float);
        assert!((df.samples[0] - 0.25).abs() < 1e-6);
        assert!((df.samples[1] + 0.75).abs() < 1e-6);
    }

    #[test]
    fn stereo_is_averaged_to_mono() {
        let mut data = Vec::new();
        // 左 +0.5，右 -0.5 → 平均 0；第二帧 左 +1.0，右 +1.0 → +1.0
        data.extend_from_slice(&16384i16.to_le_bytes());
        data.extend_from_slice(&(-16384i16).to_le_bytes());
        data.extend_from_slice(&i16::MAX.to_le_bytes());
        data.extend_from_slice(&i16::MAX.to_le_bytes());
        let bytes = wav_bytes(1, 2, 16000, 16, &data);
        let decoded = decode_wav(&bytes).expect("decode");
        assert_eq!(decoded.info.channels, 2);
        assert_eq!(decoded.samples.len(), 2);
        assert!(decoded.samples[0].abs() < 1e-3);
        assert!((decoded.samples[1] - 1.0).abs() < 1e-3);
    }

    #[test]
    fn extensible_format_reads_subformat() {
        let mut fmt = Vec::new();
        fmt.extend_from_slice(&0xFFFEu16.to_le_bytes());
        fmt.extend_from_slice(&1u16.to_le_bytes()); // channels
        fmt.extend_from_slice(&16000u32.to_le_bytes());
        fmt.extend_from_slice(&32000u32.to_le_bytes());
        fmt.extend_from_slice(&2u16.to_le_bytes()); // block align
        fmt.extend_from_slice(&16u16.to_le_bytes()); // bits
        fmt.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        fmt.extend_from_slice(&16u16.to_le_bytes()); // valid bits
        fmt.extend_from_slice(&4u32.to_le_bytes()); // channel mask
        fmt.extend_from_slice(&1u16.to_le_bytes()); // subformat PCM
        fmt.extend_from_slice(&[0u8; 14]);
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(4u32 + 8 + fmt.len() as u32 + 8 + 2).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        out.extend_from_slice(&fmt);
        out.extend_from_slice(b"data");
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&1000i16.to_le_bytes());
        let info = inspect_wav_prefix("test.wav", &out, out.len() as u64).expect("extensible");
        assert_eq!(info.encoding, WavEncoding::Pcm);
        assert_eq!(info.bits, 16);
    }

    #[test]
    fn rejects_non_wav_and_names_detected_format() {
        let flac = b"fLaC\0\0\0\x22xxxx";
        let err = decode_wav(flac).unwrap_err();
        assert!(err.contains("FLAC"), "{err}");
        assert!(sniff_audio_format(flac) == Some("FLAC"));
        assert!(non_wav_audio_hint("song.mp3", b"plain text").is_some());
        assert!(non_wav_audio_hint("notes.txt", b"plain text").is_none());
        assert!(non_wav_audio_hint("a.wav", b"RIFF\0\0\0\0WAVE").is_none());
    }

    #[test]
    fn detects_corrupt_and_empty_and_unsupported_codec() {
        // 压缩编码（ADPCM = 2）明确说不支持。
        let bytes = wav_bytes(2, 1, 8000, 16, &[0, 0, 0, 0]);
        let err = decode_wav(&bytes).unwrap_err();
        assert!(err.contains("编码格式"), "{err}");
        // 空 audio
        let empty = wav_bytes(1, 1, 8000, 16, &[]);
        assert!(decode_wav(&empty).is_err());
        // 乱码
        assert!(decode_wav(b"not audio at all").is_err());
    }

    #[test]
    fn duration_over_limit_is_rejected() {
        // 头部声明 601 秒的 16 位单声道 8k：不需要真的放这么多字节。
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&8000u32.to_le_bytes());
        out.extend_from_slice(&16000u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(8000u32 * 2 * 601).to_le_bytes());
        out.extend_from_slice(&[0u8; 200]);
        let err = inspect_wav_prefix("long.wav", &out, 8000 * 2 * 601).unwrap_err();
        assert!(err.contains("超过上限"), "{err}");
    }

    #[test]
    fn handles_chunks_before_data_and_odd_padding() {
        // fmt 后面垫一个奇数大小（+1 填充字节）的 LIST 块，再接 data。
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&16000u32.to_le_bytes());
        out.extend_from_slice(&32000u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"LIST");
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(b"abc");
        out.push(0); // padding
        out.extend_from_slice(b"data");
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&100i16.to_le_bytes());
        out.extend_from_slice(&(-100i16).to_le_bytes());
        let decoded = decode_wav(&out).expect("decode");
        assert_eq!(decoded.samples.len(), 2);
        assert!(decoded.samples[0] > 0.0);
        assert!(decoded.samples[1] < 0.0);
    }

    #[test]
    fn clock_and_seconds_formatting() {
        assert_eq!(format_clock(65_400), "01:05.4");
        assert_eq!(format_clock(0), "00:00.0");
        assert_eq!(format_seconds(30.0), "30.0 秒");
        assert!(format_seconds(90.0).contains("1 分"));
    }
}
