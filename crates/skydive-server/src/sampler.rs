use base64::{engine::general_purpose::STANDARD as B64, Engine};
use image::{imageops::FilterType, DynamicImage, RgbImage};
use std::io::Cursor;

/// 采样后的双尺度视觉输入（Global 低清 + Local 高清 ROI）
#[derive(Debug, Clone)]
pub struct DualScaleFrame {
    pub frame_id: u64,
    pub diff_score: f32,
    pub global_jpeg_b64: String,
    pub roi_jpeg_b64: Option<String>,
    pub roi_box: Option<(u32, u32, u32, u32)>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct SamplerConfig {
    /// 像素平均绝对差阈值（0..255），低于此值视为静止帧直接跳过
    pub diff_threshold: f32,
    /// 全局缩略图目标宽
    pub global_width: u32,
    /// ROI 高清局部裁剪尺寸
    pub roi_size: u32,
    /// JPEG 压缩质量
    pub jpeg_quality: u8,
    /// 相邻两次 VLM 推理的最小冷却间隔（毫秒），防止游戏战斗动画期疯狂消耗 API 限额
    pub min_turn_interval_ms: u64,
}

impl Default for SamplerConfig {
    fn default() -> Self {
        Self {
            diff_threshold: 3.5,
            global_width: 768,
            roi_size: 512,
            jpeg_quality: 72,
            min_turn_interval_ms: 0,
        }
    }
}

/// 时间维关键帧筛选 + 空间维双尺度（Global + Dirty Rect ROI）编码器
pub struct VisualSampler {
    cfg: SamplerConfig,
    prev_thumb: Option<RgbImage>,
    pub total_frames: u64,
    pub skipped_static_frames: u64,
    pub emitted_keyframes: u64,
}

impl VisualSampler {
    pub fn new(cfg: SamplerConfig) -> Self {
        Self {
            cfg,
            prev_thumb: None,
            total_frames: 0,
            skipped_static_frames: 0,
            emitted_keyframes: 0,
        }
    }

    /// 评估输入 RGB 帧：若为静止帧且非因果强制触发则返回 None（实现时间维跳帧）
    pub fn process_frame(
        &mut self,
        frame_id: u64,
        rgb: &RgbImage,
        force_keyframe: bool,
    ) -> Option<DualScaleFrame> {
        self.total_frames += 1;
        let dyn_img = DynamicImage::ImageRgb8(rgb.clone());
        let thumb_w = 160u32;
        let thumb_h = ((rgb.height() as f32 / rgb.width().max(1) as f32) * thumb_w as f32)
            .round()
            .max(16.0) as u32;
        let thumb = dyn_img
            .resize_exact(thumb_w, thumb_h, FilterType::Triangle)
            .to_rgb8();

        let (diff_score, dirty_norm_box) = match &self.prev_thumb {
            Some(prev) if prev.dimensions() == thumb.dimensions() => compute_diff_and_dirty_box(prev, &thumb),
            _ => (255.0, None),
        };

        if !force_keyframe && diff_score < self.cfg.diff_threshold {
            self.skipped_static_frames += 1;
            return None;
        }

        self.prev_thumb = Some(thumb);
        self.emitted_keyframes += 1;

        // 1. 生成全局低清图
        let global_h = ((rgb.height() as f32 / rgb.width().max(1) as f32) * self.cfg.global_width as f32)
            .round()
            .max(16.0) as u32;
        let global_img = dyn_img.resize_exact(self.cfg.global_width, global_h, FilterType::Triangle);
        let global_jpeg_b64 = encode_jpeg_b64(&global_img, self.cfg.jpeg_quality);

        // 2. 基于变化脏矩形生成局部高清 ROI（若无明显局部变化则取中心区域或略过）
        let (roi_jpeg_b64, roi_box) = if let Some((nx0, ny0, nx1, ny1)) = dirty_norm_box {
            let cx = ((nx0 + nx1) * 0.5 * rgb.width() as f32) as u32;
            let cy = ((ny0 + ny1) * 0.5 * rgb.height() as f32) as u32;
            let rw = self.cfg.roi_size.min(rgb.width());
            let rh = self.cfg.roi_size.min(rgb.height());
            let x0 = cx.saturating_sub(rw / 2).min(rgb.width().saturating_sub(rw));
            let y0 = cy.saturating_sub(rh / 2).min(rgb.height().saturating_sub(rh));
            let crop = dyn_img.crop_imm(x0, y0, rw, rh);
            (
                Some(encode_jpeg_b64(&crop, (self.cfg.jpeg_quality + 12).min(92))),
                Some((x0, y0, rw, rh)),
            )
        } else {
            (None, None)
        };

        Some(DualScaleFrame {
            frame_id,
            diff_score,
            global_jpeg_b64,
            roi_jpeg_b64,
            roi_box,
            width: rgb.width(),
            height: rgb.height(),
        })
    }
}

fn compute_diff_and_dirty_box(
    prev: &RgbImage,
    curr: &RgbImage,
) -> (f32, Option<(f32, f32, f32, f32)>) {
    let (w, h) = curr.dimensions();
    let mut total_diff: u64 = 0;
    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut dirty_pixels = 0u64;

    for y in 0..h {
        for x in 0..w {
            let p = prev.get_pixel(x, y);
            let c = curr.get_pixel(x, y);
            let d = (p[0].abs_diff(c[0]) as u32
                + p[1].abs_diff(c[1]) as u32
                + p[2].abs_diff(c[2]) as u32)
                / 3;
            total_diff += d as u64;
            if d > 16 {
                dirty_pixels += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }

    let pixel_count = (w as u64 * h as u64).max(1);
    let mad = total_diff as f32 / pixel_count as f32;
    let dirty_box = if dirty_pixels > 4 && max_x >= min_x && max_y >= min_y {
        Some((
            min_x as f32 / w as f32,
            min_y as f32 / h as f32,
            (max_x + 1) as f32 / w as f32,
            (max_y + 1) as f32 / h as f32,
        ))
    } else {
        None
    };

    (mad, dirty_box)
}

fn encode_jpeg_b64(img: &DynamicImage, quality: u8) -> String {
    let mut buf = Cursor::new(Vec::new());
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    let _ = enc.encode_image(img);
    B64.encode(buf.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_rgb(w: u32, h: u32, color: [u8; 3]) -> RgbImage {
        let mut img = RgbImage::new(w, h);
        for p in img.pixels_mut() {
            *p = image::Rgb(color);
        }
        img
    }

    #[test]
    fn skips_static_frames_and_emits_roi_on_local_change() {
        let mut sampler = VisualSampler::new(SamplerConfig::default());
        let base = solid_rgb(640, 360, [240, 240, 240]);

        // 首帧必出关键帧
        let f1 = sampler.process_frame(1, &base, false);
        assert!(f1.is_some());

        // 连续 10 帧静止画面应 100% 跳过
        for id in 2..=11 {
            assert!(sampler.process_frame(id, &base, false).is_none());
        }
        assert_eq!(sampler.skipped_static_frames, 10);

        // 因果事件 force_keyframe=true 即使静止也强制采样
        assert!(sampler.process_frame(12, &base, true).is_some());

        // 右下角局部突变应触发关键帧并切出 ROI
        let mut changed = base.clone();
        for y in 200..320 {
            for x in 400..580 {
                changed.put_pixel(x, y, image::Rgb([220, 20, 20]));
            }
        }
        let f13 = sampler.process_frame(13, &changed, false).expect("should emit keyframe");
        assert!(f13.diff_score >= 3.5);
        assert!(f13.roi_jpeg_b64.is_some());
        assert!(f13.roi_box.is_some());
    }
}
