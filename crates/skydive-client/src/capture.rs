use anyhow::{anyhow, Result};
use bytes::Bytes;
use image::RgbImage;
use openh264::encoder::{Encoder, EncoderConfig};
use openh264::formats::YUVBuffer;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// 生成动态测试 RGB 画面并编码为 Annex-B H.264 帧（零外部进程，适合 E2E 确定性验证）
pub struct SyntheticH264Encoder {
    encoder: Encoder,
    pub width: usize,
    pub height: usize,
}

impl SyntheticH264Encoder {
    pub fn new(width: usize, height: usize) -> Result<Self> {
        let cfg = EncoderConfig::new().max_frame_rate(15.0);
        let encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg)
            .map_err(|e| anyhow!("init openh264 encoder failed: {e}"))?;
        Ok(Self {
            encoder,
            width,
            height,
        })
    }

    pub fn encode_rgb(&mut self, img: &RgbImage) -> Result<Bytes> {
        let yuv = YUVBuffer::from_rgb_source(RgbSliceSource {
            w: img.width() as usize,
            h: img.height() as usize,
            data: img.as_raw(),
        });
        let bitstream = self
            .encoder
            .encode(&yuv)
            .map_err(|e| anyhow!("openh264 encode failed: {e}"))?;
        Ok(Bytes::from(bitstream.to_vec()))
    }

    /// 构造带明显 UI 色块与可选局部突变区域的测试帧（用于验证静止跳帧与脏矩形 ROI）
    pub fn make_test_frame(&self, variant: u8) -> RgbImage {
        let mut img = RgbImage::new(self.width as u32, self.height as u32);
        // 统一浅灰桌面背景 + 顶部菜单栏
        for y in 0..self.height as u32 {
            for x in 0..self.width as u32 {
                let px = if y < 28 {
                    [226, 232, 240]
                } else {
                    [248, 250, 252]
                };
                img.put_pixel(x, y, image::Rgb(px));
            }
        }
        // 中央主窗口卡片
        fill_rect(&mut img, 80, 60, 480, 280, [255, 255, 255]);
        // 根据 variant 在不同局部绘制高亮按钮/弹窗变化（触发局部 ROI 检测）
        match variant {
            0 => {
                fill_rect(&mut img, 240, 160, 120, 48, [37, 99, 235]);
            }
            1 => {
                // 右下角弹出新按钮（触发像素突变 + 脏矩形 ROI）
                fill_rect(&mut img, 240, 160, 120, 48, [37, 99, 235]);
                fill_rect(&mut img, 390, 230, 140, 64, [220, 38, 38]);
            }
            _ => {
                // 左上角切换新色块
                fill_rect(&mut img, 100, 90, 150, 70, [16, 185, 129]);
            }
        }
        img
    }
}

struct RgbSliceSource<'a> {
    w: usize,
    h: usize,
    data: &'a [u8],
}

impl<'a> openh264::formats::RGBSource for RgbSliceSource<'a> {
    fn dimensions(&self) -> (usize, usize) {
        (self.w, self.h)
    }
    fn pixel_f32(&self, x: usize, y: usize) -> (f32, f32, f32) {
        let idx = (y * self.w + x) * 3;
        (
            self.data[idx] as f32,
            self.data[idx + 1] as f32,
            self.data[idx + 2] as f32,
        )
    }
}

fn fill_rect(img: &mut RgbImage, x0: u32, y0: u32, w: u32, h: u32, color: [u8; 3]) {
    let max_x = (x0 + w).min(img.width());
    let max_y = (y0 + h).min(img.height());
    for y in y0..max_y {
        for x in x0..max_x {
            img.put_pixel(x, y, image::Rgb(color));
        }
    }
}

/// 自动解析 `ffmpeg -f avfoundation -list_devices true -i ""` 输出，定位 `Capture screen 0` 的真实索引
pub fn detect_macos_screen_index() -> Result<u32> {
    let out = std::process::Command::new("ffmpeg")
        .args(["-f", "avfoundation", "-list_devices", "true", "-i", ""])
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    parse_capture_screen_index(&stderr)
        .ok_or_else(|| anyhow!("no `Capture screen` device found in ffmpeg avfoundation list"))
}

pub fn parse_capture_screen_index(ffmpeg_stderr: &str) -> Option<u32> {
    let mut in_video = false;
    for line in ffmpeg_stderr.lines() {
        if line.contains("AVFoundation video devices:") {
            in_video = true;
            continue;
        }
        if line.contains("AVFoundation audio devices:") {
            break;
        }
        if in_video && line.contains("Capture screen") {
            // 匹配类似 `[AVFoundation indev @ ...] [3] Capture screen 0`
            if let Some(pos) = line.rfind("] Capture screen") {
                let prefix = &line[..pos];
                if let Some(open) = prefix.rfind('[') {
                    if let Ok(idx) = prefix[open + 1..].trim().parse::<u32>() {
                        return Some(idx);
                    }
                }
            }
        }
    }
    None
}

/// 启动 macOS 真实屏幕采集（通过本机 ffmpeg avfoundation + nv12 零 B 帧编码输出 Annex-B H.264 帧）
pub fn spawn_macos_screen_capture(
    fps: u32,
    screen_index: u32,
    scale_width: u32,
) -> Result<mpsc::Receiver<Bytes>> {
    let (tx, rx) = mpsc::channel::<Bytes>(4);
    let mut child = Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-f",
            "avfoundation",
            "-pixel_format",
            "nv12",
            "-framerate",
            &fps.to_string(),
            "-capture_cursor",
            "0",
            "-i",
            &format!("{screen_index}:none"),
            "-vf",
            &format!("scale={scale_width}:-2"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-bf",
            "0",
            "-g",
            &(fps * 2).to_string(),
            "-pix_fmt",
            "yuv420p",
            "-f",
            "h264",
            "pipe:1",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("failed to open ffmpeg stdout"))?;

    info!(
        "Started macOS ffmpeg screen capture (fps={fps}, screen_index={screen_index}, width={scale_width}, pixel_format=nv12)"
    );

    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        let mut acc = Vec::<u8>::with_capacity(256 * 1024);
        let mut got_first_frame = false;
        loop {
            let read_fut = stdout.read(&mut buf);
            let read_res = if !got_first_frame {
                // 首帧 5 秒硬超时，避免无屏幕录制权限时静默挂死
                match tokio::time::timeout(std::time::Duration::from_secs(5), read_fut).await {
                    Ok(r) => r,
                    Err(_) => {
                        warn!(
                            "ffmpeg screen capture timed out waiting for first frame (5s) - check macOS Screen Recording permission!"
                        );
                        break;
                    }
                }
            } else {
                read_fut.await
            };
            match read_res {
                Ok(0) => {
                    debug!("ffmpeg screen capture EOF");
                    break;
                }
                Ok(n) => {
                    got_first_frame = true;
                    acc.extend_from_slice(&buf[..n]);
                    while let Some(frame) = pop_annexb_unit(&mut acc) {
                        if tx.try_send(frame).is_err() {
                            // Drop-Oldest 背压保护
                        }
                    }
                }
                Err(e) => {
                    warn!("ffmpeg stdout read error: {e}");
                    break;
                }
            }
        }
        let _ = child.kill().await;
    });

    Ok(rx)
}

fn pop_annexb_unit(acc: &mut Vec<u8>) -> Option<Bytes> {
    let start = find_start_code(acc, 0)?;
    let next = find_start_code(acc, start + 4)?;
    let unit = acc.drain(..next).collect::<Vec<u8>>();
    Some(Bytes::from(unit))
}

fn find_start_code(data: &[u8], from: usize) -> Option<usize> {
    if data.len() < from + 4 {
        return None;
    }
    for i in from..=(data.len() - 4) {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_h264_encodes_non_empty_annexb() {
        let mut enc = SyntheticH264Encoder::new(320, 180).unwrap();
        let img = enc.make_test_frame(0);
        let bytes = enc.encode_rgb(&img).unwrap();
        assert!(bytes.len() > 32);
        assert!(bytes.starts_with(&[0, 0, 0, 1]));
    }

    #[test]
    fn pop_annexb_unit_splits_multiple_nalus() {
        let mut buf = vec![0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xCE, 0, 0, 0, 1, 0x65];
        let u1 = pop_annexb_unit(&mut buf).unwrap();
        assert_eq!(&u1[..], &[0, 0, 0, 1, 0x67, 0x42]);
        let u2 = pop_annexb_unit(&mut buf).unwrap();
        assert_eq!(&u2[..], &[0, 0, 0, 1, 0x68, 0xCE]);
        assert!(pop_annexb_unit(&mut buf).is_none());
    }

    #[test]
    fn parses_capture_screen_index_from_avfoundation_list() {
        let sample = "\
[AVFoundation indev @ 0x14cf05160] AVFoundation video devices:
[AVFoundation indev @ 0x14cf05160] [0] FaceTime HD Camera
[AVFoundation indev @ 0x14cf05160] [1] iPhone Camera
[AVFoundation indev @ 0x14cf05160] [3] Capture screen 0
[AVFoundation indev @ 0x14cf05160] AVFoundation audio devices:
[AVFoundation indev @ 0x14cf05160] [0] MacBook Pro Mic";
        assert_eq!(parse_capture_screen_index(sample), Some(3));
    }
}
