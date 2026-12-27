use anyhow::Result;
use bytes::Bytes;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 合成 Opus/音频测试帧生成器（用于 E2E 自动化验证 WebRTC 音频轨 + RMS 能量 VAD）
pub struct SyntheticAudioSource {
    sample_rate: u32,
}

impl SyntheticAudioSource {
    pub fn new() -> Self {
        Self { sample_rate: 48000 }
    }

    /// 生成 20ms 的静音或有声测试载荷，并计算模拟 RMS dB 与 VAD 判定
    /// 返回：(模拟 Opus 载荷字节, rms_db, is_speaking)
    pub fn next_frame(&self, speaking: bool) -> (Bytes, f32, bool) {
        // 标准 Opus 静音 TOC (0xF8 0xFF 0xFE) 或模拟有声帧载荷（20ms @ 48kHz）
        if speaking {
            let mut payload = vec![0xFCu8; 64];
            payload[0] = 0xF8; // Opus CELT 20ms stereo TOC byte
            (Bytes::from(payload), -18.5, true)
        } else {
            let payload = vec![0xF8, 0xFF, 0xFE];
            (Bytes::from(payload), -68.0, false)
        }
    }

    pub fn frame_duration(&self) -> Duration {
        let _ = self.sample_rate;
        Duration::from_millis(20)
    }
}

/// 简易能量阈值 VAD（用于真实 PCM 麦克风流判断静音/说话）
pub fn compute_pcm_rms_db(pcm_i16: &[i16]) -> f32 {
    if pcm_i16.is_empty() {
        return -90.0;
    }
    let sum_sq: f64 = pcm_i16
        .iter()
        .map(|&s| {
            let f = s as f64 / 32768.0;
            f * f
        })
        .sum();
    let rms = (sum_sq / pcm_i16.len() as f64).sqrt().max(1e-6);
    (20.0 * rms.log10()) as f32
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn verify_vad_threshold(rms_db: f32, threshold_db: f32) -> Result<bool> {
    Ok(rms_db >= threshold_db)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vad_detects_speech_vs_silence() {
        let silence = vec![0i16; 960];
        let speech = vec![12000i16; 960];
        assert!(compute_pcm_rms_db(&silence) < -45.0);
        assert!(compute_pcm_rms_db(&speech) > -20.0);
    }
}
