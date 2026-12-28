//! 本地配音的音频封装：PCM f32 → 16-bit PCM WAV。
//!
//! 语音识别还有一份自己的 `voice::cloud::wav`（16k 单声道），这里单独放一份
//! 支持任意采样率和声道数（Matcha 16k 单声道，MOSS 48k 立体声）。

/// 把 `[-1, 1]` 的 f32 PCM（交错声道）编成 16-bit PCM WAV，返回完整文件字节。
pub fn wav_channels(pcm: &[f32], channels: u16, sample_rate: u32) -> Vec<u8> {
    let channels = channels.max(1);
    let data_len = pcm.len() * 2;
    let block_align = channels * 2;
    let byte_rate = sample_rate * u32::from(block_align);
    let mut out = Vec::with_capacity(44 + data_len);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for &sample in pcm {
        let s = if sample.is_finite() {
            sample.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let v = (s * 32767.0).round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// 把 `[-1, 1]` 的 f32 PCM 编成 16-bit 单声道 WAV，返回完整文件字节。
pub fn wav(pcm: &[f32], sample_rate: u32) -> Vec<u8> {
    wav_channels(pcm, 1, sample_rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_16bit_mono_with_sample_rate() {
        let bytes = wav(&[0.0, 0.5, -0.5], 16000);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(&bytes[40..44], &6u32.to_le_bytes());
        assert_eq!(&bytes[22..24], &1u16.to_le_bytes());
        assert_eq!(&bytes[24..28], &16000u32.to_le_bytes());
        assert_eq!(&bytes[28..32], &32000u32.to_le_bytes());
        assert_eq!(&bytes[32..34], &2u16.to_le_bytes());
        assert_eq!(&bytes[34..36], &16u16.to_le_bytes());
        assert_eq!(bytes.len(), 44 + 6);
    }

    #[test]
    fn wav_stereo_48k_header_and_byte_rate() {
        let bytes = wav_channels(&[0.0, 0.25, -0.25, 0.5], 2, 48000);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[22..24], &2u16.to_le_bytes());
        assert_eq!(&bytes[24..28], &48000u32.to_le_bytes());
        assert_eq!(&bytes[28..32], &192000u32.to_le_bytes());
        assert_eq!(&bytes[32..34], &4u16.to_le_bytes());
        assert_eq!(&bytes[34..36], &16u16.to_le_bytes());
        assert_eq!(&bytes[40..44], &8u32.to_le_bytes());
        assert_eq!(bytes.len(), 44 + 8);
        assert_eq!(&bytes[44..46], &0i16.to_le_bytes());
        // 0.25 * 32767 = 8191.75 → round = 8192
        assert_eq!(&bytes[46..48], &8192i16.to_le_bytes());
    }
}
