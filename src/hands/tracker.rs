//! Pure-Rust ONNX 2-stage MediaPipe Hand Landmarker (`tract-onnx`) matching OpenCV Zoo's
//! Apache-2.0 `palm_detection_mediapipe_2023feb.onnx` (192x192) and
//! `handpose_estimation_mediapipe_2023feb.onnx` (224x224) models.

use crate::hands::{Handedness, RawHand};
use std::path::Path;

pub const PALM_MODEL_FILE: &str = "palm_detection_mediapipe_2023feb.onnx";
pub const HANDPOSE_MODEL_FILE: &str = "handpose_estimation_mediapipe_2023feb.onnx";

pub const PALM_MODEL_URL: &str = "https://huggingface.co/opencv/palm_detection_mediapipe/resolve/main/palm_detection_mediapipe_2023feb.onnx";
pub const HANDPOSE_MODEL_URL: &str = "https://huggingface.co/opencv/handpose_estimation_mediapipe/resolve/main/handpose_estimation_mediapipe_2023feb.onnx";

pub const PALM_MODEL_SHA256: &str =
    "78ff51c38496b7fc8b8ebdb6cc8c1abb02fa6c38427c6848254cdaba57fcce7c";
pub const HANDPOSE_MODEL_SHA256: &str =
    "db0898ae717b76b075d9bf563af315b29562e11f8df5027a1ef07b02bef6d81c";

/// Generate the exact 2,016 MediaPipe SSD anchors for the 192x192 palm detector:
/// - Stride 8 (24x24 grid, 2 anchors per cell = 1,152)
/// - Stride 16 (12x12 grid, 6 anchors per cell = 864)
pub fn generate_palm_anchors() -> Vec<[f32; 2]> {
    let mut anchors = Vec::with_capacity(2016);
    for &(grid, count) in &[(24usize, 2usize), (12usize, 6usize)] {
        let g = grid as f32;
        for y in 0..grid {
            let cy = (y as f32 + 0.5) / g;
            for x in 0..grid {
                let cx = (x as f32 + 0.5) / g;
                for _ in 0..count {
                    anchors.push([cx, cy]);
                }
            }
        }
    }
    anchors
}

#[derive(Debug, Clone)]
pub struct PalmDetection {
    pub score: f32,
    pub box_xyxy: [f32; 4], // pixel coords in source image
    pub kps: [[f32; 2]; 7], // 7 palm keypoints (0 = wrist, 2 = middle MCP)
}

#[cfg(feature = "hand-tracking")]
mod onnx_impl {
    use super::*;
    use tract_onnx::prelude::*;

    type RunnableModel = std::sync::Arc<TypedRunnableModel>;

    pub struct OnnxHandTracker {
        palm_model: RunnableModel,
        hand_model: RunnableModel,
        anchors: Vec<[f32; 2]>,
        palm_score_thresh: f32,
        hand_conf_thresh: f32,
        prev_crops: Vec<Crop>,
        frames_since_palm_scan: u32,
    }

    impl OnnxHandTracker {
        pub fn load(models_dir: &Path) -> Result<Self, String> {
            let palm_path = models_dir.join(PALM_MODEL_FILE);
            let hand_path = models_dir.join(HANDPOSE_MODEL_FILE);
            if !palm_path.exists() || !hand_path.exists() {
                return Err(format!(
                    "Hand tracking ONNX models missing in {}. Run `holos hands setup`.",
                    models_dir.display()
                ));
            }

            let palm_model = tract_onnx::onnx()
                .model_for_path(&palm_path)
                .map_err(|e| format!("Failed loading {}: {e}", palm_path.display()))?
                .with_input_fact(0, f32::fact([1, 192, 192, 3]).into())
                .map_err(|e| format!("Palm input shape mismatch: {e}"))?
                .into_optimized()
                .map_err(|e| format!("Palm model optimize failed: {e}"))?
                .into_runnable()
                .map_err(|e| format!("Palm model runnable failed: {e}"))?;

            let hand_model = tract_onnx::onnx()
                .model_for_path(&hand_path)
                .map_err(|e| format!("Failed loading {}: {e}", hand_path.display()))?
                .with_input_fact(0, f32::fact([1, 224, 224, 3]).into())
                .map_err(|e| format!("Handpose input shape mismatch: {e}"))?
                .into_optimized()
                .map_err(|e| format!("Handpose model optimize failed: {e}"))?
                .into_runnable()
                .map_err(|e| format!("Handpose model runnable failed: {e}"))?;

            Ok(Self {
                palm_model,
                hand_model,
                anchors: generate_palm_anchors(),
                palm_score_thresh: 0.45,
                hand_conf_thresh: 0.55,
                prev_crops: Vec::new(),
                frames_since_palm_scan: 0,
            })
        }

        pub fn reset_tracking(&mut self) {
            self.prev_crops.clear();
            self.frames_since_palm_scan = 0;
        }

        /// Stateful MediaPipe-style landmark-to-ROI tracker: reuses the previous frame's
        /// rotated crop (updating it via 21 landmarks whenever the hand moves beyond a small
        /// deadband), skipping the 192x192 palm detector on tracked frames (~3x lower latency:
        /// ~7 ms vs ~21 ms on Apple M1). Falls back to full palm detection immediately whenever
        /// a hand is lost, and scans periodically when tracking 1 hand to catch a second hand.
        pub fn infer_tracked(
            &mut self,
            rgb: &[u8],
            width: usize,
            height: usize,
        ) -> Result<Vec<RawHand>, String> {
            if width == 0
                || height == 0
                || width.checked_mul(height).and_then(|n| n.checked_mul(3)) != Some(rgb.len())
            {
                return Err("Invalid RGB frame dimensions".into());
            }

            if self.prev_crops.is_empty() {
                let (hands, crops) = self.infer_with_crops(rgb, width, height)?;
                self.prev_crops = crops;
                self.frames_since_palm_scan = 0;
                return Ok(hands);
            }

            let mut tracked: Vec<(RawHand, Crop)> = Vec::with_capacity(2);
            for &prev_crop in &self.prev_crops {
                if let Some(hand) =
                    self.estimate_landmarks_with_crop(rgb, width, height, prev_crop)?
                {
                    let candidate = crop_from_landmarks(&hand.landmarks, width, height);
                    let next_crop = stabilize_crop(prev_crop, candidate);
                    let center = [hand.landmarks[9][0], hand.landmarks[9][1]];
                    if let Some(existing) = tracked.iter_mut().find(|(h, _)| {
                        (h.landmarks[9][0] - center[0]).hypot(h.landmarks[9][1] - center[1]) < 0.06
                    }) {
                        if hand.confidence > existing.0.confidence {
                            *existing = (hand, next_crop);
                        }
                    } else {
                        tracked.push((hand, next_crop));
                    }
                }
            }

            // Immediate fallback if every tracked hand disappeared or jumped outside its ROI.
            if tracked.is_empty() {
                let (hands, crops) = self.infer_with_crops(rgb, width, height)?;
                self.prev_crops = crops;
                self.frames_since_palm_scan = 0;
                return Ok(hands);
            }

            // When tracking 1 hand, periodically scan for a second hand entering the frame.
            const SECOND_HAND_SCAN_INTERVAL: u32 = 15;
            if tracked.len() == 1 {
                self.frames_since_palm_scan += 1;
                if self.frames_since_palm_scan >= SECOND_HAND_SCAN_INTERVAL {
                    self.frames_since_palm_scan = 0;
                    let existing_center =
                        [tracked[0].0.landmarks[9][0], tracked[0].0.landmarks[9][1]];
                    let palms = self.detect_palms(rgb, width, height)?;
                    for palm in &palms {
                        let px = (palm.box_xyxy[0] + palm.box_xyxy[2]) * 0.5 / width as f32;
                        let py = (palm.box_xyxy[1] + palm.box_xyxy[3]) * 0.5 / height as f32;
                        if (px - existing_center[0]).hypot(py - existing_center[1]) < 0.14 {
                            continue;
                        }
                        let crop = crop_from_palm(palm);
                        if let Some(hand) =
                            self.estimate_landmarks_with_crop(rgb, width, height, crop)?
                        {
                            let c = [hand.landmarks[9][0], hand.landmarks[9][1]];
                            if (c[0] - existing_center[0]).hypot(c[1] - existing_center[1]) >= 0.08
                            {
                                tracked.push((hand, crop));
                                break;
                            }
                        }
                    }
                }
            } else {
                self.frames_since_palm_scan = 0;
            }

            self.prev_crops = tracked.iter().map(|(_, c)| *c).collect();
            Ok(tracked.into_iter().map(|(h, _)| h).collect())
        }

        fn infer_with_crops(
            &self,
            rgb: &[u8],
            width: usize,
            height: usize,
        ) -> Result<(Vec<RawHand>, Vec<Crop>), String> {
            let palms = self.detect_palms(rgb, width, height)?;
            let mut hands = Vec::new();
            let mut crops = Vec::new();
            for palm in &palms {
                let crop = crop_from_palm(palm);
                if let Some(hand) = self.estimate_landmarks_with_crop(rgb, width, height, crop)? {
                    hands.push(hand);
                    crops.push(crop);
                    if hands.len() == 2 {
                        break;
                    }
                }
            }
            Ok((hands, crops))
        }

        /// Detect up to 2 hands in an RGB24 camera frame (`width * height * 3`).
        pub fn infer(
            &self,
            rgb: &[u8],
            width: usize,
            height: usize,
        ) -> Result<Vec<RawHand>, String> {
            if width == 0
                || height == 0
                || width.checked_mul(height).and_then(|n| n.checked_mul(3)) != Some(rgb.len())
            {
                return Err("Invalid RGB frame dimensions".into());
            }
            let palms = self.detect_palms(rgb, width, height)?;
            let mut hands = Vec::new();
            for palm in &palms {
                if let Some(hand) = self.estimate_landmarks(rgb, width, height, palm)? {
                    hands.push(hand);
                    if hands.len() == 2 {
                        break;
                    }
                }
            }
            Ok(hands)
        }

        fn detect_palms(
            &self,
            rgb: &[u8],
            width: usize,
            height: usize,
        ) -> Result<Vec<PalmDetection>, String> {
            const IN: usize = 192;
            let ([rw, rh], [pad_x, pad_y], [scale_x, scale_y]) = letterbox(width, height);

            // Fill the runtime allocation directly instead of copying a full float image.
            let mut input =
                Tensor::zero::<f32>(&[1, IN, IN, 3]).map_err(|e| format!("Input tensor: {e}"))?;
            let mut view = input
                .try_as_plain_ram_mut()
                .map_err(|e| format!("Input storage: {e}"))?;
            let blob = view
                .as_slice_mut::<f32>()
                .map_err(|e| format!("Input values: {e}"))?;
            for dy in 0..rh {
                let sy = ((dy as f32 + 0.5) * scale_y - 0.5).clamp(0.0, height as f32 - 1.0);
                for dx in 0..rw {
                    let sx = ((dx as f32 + 0.5) * scale_x - 0.5).clamp(0.0, width as f32 - 1.0);
                    let di = ((dy + pad_y) * IN + (dx + pad_x)) * 3;
                    blob[di..di + 3].copy_from_slice(&sample_bilinear(rgb, width, height, sx, sy));
                }
            }

            let outputs = self
                .palm_model
                .run(tvec!(input.into()))
                .map_err(|e| format!("Palm inference error: {e}"))?;

            if outputs.len() < 2 {
                return Err("Missing palm outputs".into());
            }
            // Identify regressors [1, 2016, 18] and classificators [1, 2016, 1] by shape
            let (reg_tv, cls_tv) = if outputs[0].shape().last() == Some(&18) {
                (&outputs[0], &outputs[1])
            } else {
                (&outputs[1], &outputs[0])
            };
            let reg_view = reg_tv
                .try_as_plain_ram()
                .map_err(|e| format!("Palm reg view: {e}"))?;
            let reg_slice = reg_view
                .as_slice::<f32>()
                .map_err(|e| format!("Palm reg slice: {e}"))?;
            let cls_view = cls_tv
                .try_as_plain_ram()
                .map_err(|e| format!("Palm cls view: {e}"))?;
            let cls_slice = cls_view
                .as_slice::<f32>()
                .map_err(|e| format!("Palm cls slice: {e}"))?;

            if reg_slice.len() != self.anchors.len() * 18 || cls_slice.len() != self.anchors.len() {
                return Err("Unexpected palm output dimensions".into());
            }

            let mut candidates = Vec::new();
            for (i, anchor) in self.anchors.iter().enumerate() {
                let logit = cls_slice[i];
                let score = 1.0 / (1.0 + (-logit).exp());
                if !score.is_finite() || score < self.palm_score_thresh {
                    continue;
                }
                let r = &reg_slice[i * 18..(i + 1) * 18];
                if !r.iter().all(|v| v.is_finite()) || r[2] <= 0.0 || r[3] <= 0.0 {
                    continue;
                }
                let ax = anchor[0] * IN as f32 - pad_x as f32;
                let ay = anchor[1] * IN as f32 - pad_y as f32;
                let cx = (r[0] + ax) * scale_x;
                let cy = (r[1] + ay) * scale_y;
                let bw = r[2] * scale_x;
                let bh = r[3] * scale_y;
                let x1 = cx - bw * 0.5;
                let y1 = cy - bh * 0.5;
                let x2 = cx + bw * 0.5;
                let y2 = cy + bh * 0.5;

                let mut kps = [[0.0f32; 2]; 7];
                for k in 0..7 {
                    let kx = (r[4 + k * 2] + ax) * scale_x;
                    let ky = (r[5 + k * 2] + ay) * scale_y;
                    kps[k] = [kx, ky];
                }
                candidates.push(PalmDetection {
                    score,
                    box_xyxy: [x1, y1, x2, y2],
                    kps,
                });
            }

            Ok(nms_palms(candidates, 0.30))
        }

        fn estimate_landmarks(
            &self,
            rgb: &[u8],
            width: usize,
            height: usize,
            palm: &PalmDetection,
        ) -> Result<Option<RawHand>, String> {
            self.estimate_landmarks_with_crop(rgb, width, height, crop_from_palm(palm))
        }

        fn estimate_landmarks_with_crop(
            &self,
            rgb: &[u8],
            width: usize,
            height: usize,
            crop: Crop,
        ) -> Result<Option<RawHand>, String> {
            const IN: usize = 224;

            // Sample rotated 224x224 crop directly via bilinear inverse-affine lookup
            // Fill the runtime allocation directly instead of copying a full float image.
            let mut input =
                Tensor::zero::<f32>(&[1, IN, IN, 3]).map_err(|e| format!("Input tensor: {e}"))?;
            let mut view = input
                .try_as_plain_ram_mut()
                .map_err(|e| format!("Input storage: {e}"))?;
            let blob = view
                .as_slice_mut::<f32>()
                .map_err(|e| format!("Input values: {e}"))?;
            for py in 0..IN {
                for px in 0..IN {
                    let [sx, sy] = crop.source(px as f32 + 0.5, py as f32 + 0.5);
                    let di = (py * IN + px) * 3;
                    blob[di..di + 3].copy_from_slice(&sample_bilinear(rgb, width, height, sx, sy));
                }
            }

            let outputs = self
                .hand_model
                .run(tvec!(input.into()))
                .map_err(|e| format!("Handpose inference error: {e}"))?;

            if outputs.len() < 3 || outputs[1].len() != 1 || outputs[2].len() != 1 {
                return Err("Unexpected handpose outputs".into());
            }
            let lm_view = outputs[0]
                .try_as_plain_ram()
                .map_err(|e| format!("Handpose lm view: {e}"))?;
            let lm_slice = lm_view
                .as_slice::<f32>()
                .map_err(|e| format!("Handpose lm slice: {e}"))?;
            let conf_view = outputs[1]
                .try_as_plain_ram()
                .map_err(|e| format!("Handpose conf view: {e}"))?;
            let conf = conf_view
                .as_slice::<f32>()
                .map_err(|e| format!("Handpose conf slice: {e}"))?[0];
            let handedness_view = outputs[2]
                .try_as_plain_ram()
                .map_err(|e| format!("Handpose handedness view: {e}"))?;
            let handedness_val = handedness_view
                .as_slice::<f32>()
                .map_err(|e| format!("Handpose handedness slice: {e}"))?[0];

            if lm_slice.len() != 63 {
                return Err("Unexpected landmark count".into());
            }
            if !conf.is_finite()
                || conf < self.hand_conf_thresh
                || !handedness_val.is_finite()
                || !lm_slice.iter().all(|v| v.is_finite())
            {
                return Ok(None);
            }
            let landmarks = crop.project(lm_slice, width, height);
            let handedness = mirrored_side(handedness_val);

            Ok(Some(RawHand {
                handedness,
                confidence: conf,
                landmarks,
            }))
        }
    }

    // Undo the actual rounded resize separately on each axis.
    fn letterbox(w: usize, h: usize) -> ([usize; 2], [usize; 2], [f32; 2]) {
        let scale = 192.0 / w.max(h) as f32;
        let rw = ((w as f32 * scale).round() as usize).clamp(1, 192);
        let rh = ((h as f32 * scale).round() as usize).clamp(1, 192);
        (
            [rw, rh],
            [(192 - rw) / 2, (192 - rh) / 2],
            [w as f32 / rw as f32, h as f32 / rh as f32],
        )
    }

    // MediaPipe assumes selfie input. The V4L2 decoder already mirrored it.
    fn mirrored_side(value: f32) -> Handedness {
        if value >= 0.5 {
            Handedness::Right
        } else {
            Handedness::Left
        }
    }

    #[derive(Clone, Copy)]
    struct Crop {
        cx: f32,
        cy: f32,
        cos_a: f32,
        sin_a: f32,
        step: f32,
    }

    /// Compute the upright 224x224 Handpose crop from a 7-keypoint palm detection,
    /// matching OpenCV Zoo `MPHandPose._preprocess` with 3.3x enlargement so fingertips fit.
    fn crop_from_palm(palm: &PalmDetection) -> Crop {
        const IN: f32 = 224.0;
        let dx = palm.kps[2][0] - palm.kps[0][0];
        let dy = palm.kps[2][1] - palm.kps[0][1];
        let mut angle = std::f32::consts::FRAC_PI_2 - (-dy).atan2(dx);
        let two_pi = std::f32::consts::TAU;
        angle -= two_pi * ((angle + std::f32::consts::PI) / two_pi).floor();
        let cos_a = angle.cos();
        let sin_a = angle.sin();

        let pivot_x = (palm.box_xyxy[0] + palm.box_xyxy[2]) * 0.5;
        let pivot_y = (palm.box_xyxy[1] + palm.box_xyxy[3]) * 0.5;
        let mut min_rx = f32::INFINITY;
        let mut max_rx = f32::NEG_INFINITY;
        let mut min_ry = f32::INFINITY;
        let mut max_ry = f32::NEG_INFINITY;
        for kp in &palm.kps {
            let kx = kp[0] - pivot_x;
            let ky = kp[1] - pivot_y;
            let rx = kx * cos_a + ky * sin_a;
            let ry = -kx * sin_a + ky * cos_a;
            min_rx = min_rx.min(rx);
            max_rx = max_rx.max(rx);
            min_ry = min_ry.min(ry);
            max_ry = max_ry.max(ry);
        }

        let rot_w = (max_rx - min_rx).max(16.0);
        let rot_h = (max_ry - min_ry).max(16.0);
        let palm_bw = (palm.box_xyxy[2] - palm.box_xyxy[0]).max(16.0);
        let palm_bh = (palm.box_xyxy[3] - palm.box_xyxy[1]).max(16.0);

        let rot_cx = (min_rx + max_rx) * 0.5;
        let rot_cy = (min_ry + max_ry) * 0.5 - 0.52 * rot_h;
        let box_size = (rot_w.max(rot_h) * 3.3).max(palm_bw.max(palm_bh) * 3.2);
        let cx = pivot_x + rot_cx * cos_a - rot_cy * sin_a;
        let cy = pivot_y + rot_cx * sin_a + rot_cy * cos_a;

        Crop {
            cx,
            cy,
            cos_a,
            sin_a,
            step: box_size / IN,
        }
    }

    /// Build a rotated 224x224 handpose ROI directly from the previous frame's 21 landmarks.
    /// Uses 1.50x scaling around the rotated 21-landmark bounding box so all 5 fingertips stay
    /// inside the crop while leaving generous motion headroom.
    fn crop_from_landmarks(lm: &[[f32; 3]; 21], width: usize, height: usize) -> Crop {
        const IN: f32 = 224.0;
        let wf = width as f32;
        let hf = height as f32;
        let dx = (lm[9][0] - lm[0][0]) * wf;
        let dy = (lm[9][1] - lm[0][1]) * hf;
        let mut angle = std::f32::consts::FRAC_PI_2 - (-dy).atan2(dx);
        let two_pi = std::f32::consts::TAU;
        angle -= two_pi * ((angle + std::f32::consts::PI) / two_pi).floor();
        let cos_a = angle.cos();
        let sin_a = angle.sin();

        let pivot_x = lm[0][0] * wf;
        let pivot_y = lm[0][1] * hf;
        let mut all_min_rx = f32::INFINITY;
        let mut all_max_rx = f32::NEG_INFINITY;
        let mut all_min_ry = f32::INFINITY;
        let mut all_max_ry = f32::NEG_INFINITY;
        for pt in lm {
            let kx = pt[0] * wf - pivot_x;
            let ky = pt[1] * hf - pivot_y;
            let rx = kx * cos_a + ky * sin_a;
            let ry = -kx * sin_a + ky * cos_a;
            all_min_rx = all_min_rx.min(rx);
            all_max_rx = all_max_rx.max(rx);
            all_min_ry = all_min_ry.min(ry);
            all_max_ry = all_max_ry.max(ry);
        }

        let all_w = (all_max_rx - all_min_rx).max(24.0);
        let all_h = (all_max_ry - all_min_ry).max(24.0);
        let rot_cx = (all_min_rx + all_max_rx) * 0.5;
        let rot_cy = (all_min_ry + all_max_ry) * 0.5;
        let box_size = (all_w.max(all_h) * 1.50).clamp(64.0, wf.max(hf) * 1.5);
        let cx = pivot_x + rot_cx * cos_a - rot_cy * sin_a;
        let cy = pivot_y + rot_cx * sin_a + rot_cy * cos_a;

        Crop {
            cx,
            cy,
            cos_a,
            sin_a,
            step: box_size / IN,
        }
    }

    /// Prevent crop-feedback micro-oscillation on stationary hands by holding the previous
    /// crop until the hand genuinely translates, scales, or rotates past a small deadband.
    fn stabilize_crop(prev: Crop, next: Crop) -> Crop {
        let box_size = (prev.step * 224.0).max(32.0);
        let shift = (next.cx - prev.cx).hypot(next.cy - prev.cy);
        let scale_diff = (next.step / prev.step.max(1e-4) - 1.0).abs();
        let dot = (next.cos_a * prev.cos_a + next.sin_a * prev.sin_a).clamp(-1.0, 1.0);
        let angle_diff = dot.acos();
        if shift < 0.05 * box_size && scale_diff < 0.28 && angle_diff < 0.10 {
            prev
        } else {
            next
        }
    }
    impl Crop {
        // Both sampling and back-projection use the inverse of OpenCV's upright rotation.
        fn source(&self, x: f32, y: f32) -> [f32; 2] {
            let (x, y) = ((x - 112.0) * self.step, (y - 112.0) * self.step);
            [
                self.cx + x * self.cos_a - y * self.sin_a,
                self.cy + x * self.sin_a + y * self.cos_a,
            ]
        }

        fn project(&self, lm: &[f32], w: usize, h: usize) -> [[f32; 3]; 21] {
            std::array::from_fn(|i| {
                let [x, y] = self.source(lm[3 * i], lm[3 * i + 1]);
                [
                    (x / w as f32).clamp(0., 1.),
                    (y / h as f32).clamp(0., 1.),
                    lm[3 * i + 2] * self.step / w as f32,
                ]
            })
        }
    }

    // The full RGB buffer length is validated once at infer() entry.
    #[inline]
    fn sample_bilinear(rgb: &[u8], width: usize, height: usize, x: f32, y: f32) -> [f32; 3] {
        if !(x >= 0. && y >= 0. && x < width as f32 && y < height as f32) {
            return [0.; 3];
        }
        let x0 = x as usize;
        let y0 = y as usize;
        let fx = x - x0 as f32;
        let fy = y - y0 as f32;
        let i00 = (y0 * width + x0) * 3;
        let i10 = i00 + if x0 + 1 < width { 3 } else { 0 };
        let row = if y0 + 1 < height { width * 3 } else { 0 };
        let i01 = i00 + row;
        let i11 = i10 + row;
        let w00 = (1.0 - fx) * (1.0 - fy);
        let w10 = fx * (1.0 - fy);
        let w01 = (1.0 - fx) * fy;
        let w11 = fx * fy;
        [
            (rgb[i00] as f32 * w00
                + rgb[i10] as f32 * w10
                + rgb[i01] as f32 * w01
                + rgb[i11] as f32 * w11)
                / 255.0,
            (rgb[i00 + 1] as f32 * w00
                + rgb[i10 + 1] as f32 * w10
                + rgb[i01 + 1] as f32 * w01
                + rgb[i11 + 1] as f32 * w11)
                / 255.0,
            (rgb[i00 + 2] as f32 * w00
                + rgb[i10 + 2] as f32 * w10
                + rgb[i01 + 2] as f32 * w01
                + rgb[i11 + 2] as f32 * w11)
                / 255.0,
        ]
    }

    fn nms_palms(mut dets: Vec<PalmDetection>, iou_thresh: f32) -> Vec<PalmDetection> {
        dets.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut kept: Vec<PalmDetection> = Vec::new();
        for d in dets {
            if kept
                .iter()
                .all(|k| iou(k.box_xyxy, d.box_xyxy) < iou_thresh)
            {
                kept.push(d);
                // Leave one fallback candidate if the landmark model rejects a palm.
                if kept.len() == 3 {
                    break;
                }
            }
        }
        kept
    }

    fn iou(a: [f32; 4], b: [f32; 4]) -> f32 {
        let x1 = a[0].max(b[0]);
        let y1 = a[1].max(b[1]);
        let x2 = a[2].min(b[2]);
        let y2 = a[3].min(b[3]);
        let inter = (x2 - x1).max(0.0) * (y2 - y1).max(0.0);
        let area_a = (a[2] - a[0]).max(0.0) * (a[3] - a[1]).max(0.0);
        let area_b = (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
        let union = area_a + area_b - inter;
        if union > 1e-6 { inter / union } else { 0.0 }
    }
    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn inverse_rotation_all_joints_and_selfie_sides() {
            for (w, h) in [(640, 480), (1280, 720)] {
                let (_, [px, py], [sx, sy]) = letterbox(w, h);
                assert_eq!(px, 0);
                assert!(((96 - py) as f32 * sy - h as f32 / 2.).abs() < 0.001);
                assert!((96. * sx - w as f32 / 2.).abs() < 0.001);
                for sign in [-1., 1.] {
                    let crop = Crop {
                        cx: w as f32 / 2.,
                        cy: h as f32 / 2.,
                        cos_a: 0.,
                        sin_a: sign,
                        step: 2.,
                    };
                    let lm: [f32; 63] = std::array::from_fn(|i| 80. + i as f32);
                    for (i, [x, y, z]) in crop.project(&lm, w, h).into_iter().enumerate() {
                        assert!(
                            (x * w as f32 - crop.cx + sign * (lm[3 * i + 1] - 112.) * 2.).abs()
                                < 0.001
                        );
                        assert!(
                            (y * h as f32 - crop.cy - sign * (lm[3 * i] - 112.) * 2.).abs() < 0.001
                        );
                        assert!((z * w as f32 - lm[3 * i + 2] * 2.).abs() < 0.001);
                    }
                }
            }
            assert_eq!(mirrored_side(0.9), Handedness::Right);
            assert_eq!(mirrored_side(0.1), Handedness::Left);
        }

        #[test]
        fn sample_edges_and_nms() {
            assert_eq!(sample_bilinear(&[], 0, 1, 0., 0.), [0.; 3]);
            assert_eq!(sample_bilinear(&[255; 3], 1, 1, 0., 0.), [1.; 3]);
            assert_eq!(sample_bilinear(&[255; 12], 2, 2, 1.9, 1.), [1.; 3]);
            let p = |score, x| PalmDetection {
                score,
                box_xyxy: [x, 0., x + 20., 20.],
                kps: [[0.; 2]; 7],
            };
            let kept = nms_palms(vec![p(0.7, 10.), p(0.8, 100.), p(0.9, 12.)], 0.3);
            assert_eq!(kept.iter().map(|p| p.score).collect::<Vec<_>>(), [0.9, 0.8]);
        }
    }
}

#[cfg(feature = "hand-tracking")]
pub use onnx_impl::OnnxHandTracker;

#[cfg(not(feature = "hand-tracking"))]
pub struct OnnxHandTracker;

#[cfg(not(feature = "hand-tracking"))]
impl OnnxHandTracker {
    pub fn load(_models_dir: &Path) -> Result<Self, String> {
        Err("Holos was compiled without the `hand-tracking` feature".into())
    }
    pub fn reset_tracking(&mut self) {}
    pub fn infer(
        &self,
        _rgb: &[u8],
        _width: usize,
        _height: usize,
    ) -> Result<Vec<RawHand>, String> {
        Ok(Vec::new())
    }
    pub fn infer_tracked(
        &mut self,
        _rgb: &[u8],
        _width: usize,
        _height: usize,
    ) -> Result<Vec<RawHand>, String> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_exact_2016_mediapipe_palm_anchors() {
        let anchors = generate_palm_anchors();
        assert_eq!(anchors.len(), 2016);
        assert!((anchors[0][0] - (0.5 / 24.0)).abs() < 1e-6);
        assert!((anchors[0][1] - (0.5 / 24.0)).abs() < 1e-6);
        assert_eq!(anchors[0], anchors[1]);
        assert!((anchors[1152][0] - (0.5 / 12.0)).abs() < 1e-6);
    }

    #[cfg(feature = "hand-tracking")]
    #[test]
    fn loads_installed_onnx_models_if_present() {
        let home = std::env::var("HOME").unwrap_or_default();
        let dir = Path::new(&home).join(".local/share/holos/models");
        if dir.join(PALM_MODEL_FILE).exists() && dir.join(HANDPOSE_MODEL_FILE).exists() {
            let tracker = OnnxHandTracker::load(&dir).expect("ONNX models load cleanly in tract");
            let black = vec![0u8; 320 * 240 * 3];
            let hands = tracker
                .infer(&black, 320, 240)
                .expect("inference runs cleanly");
            assert!(hands.is_empty());

            if let Ok(rgb) = std::fs::read("/tmp/test_hand_800x391.rgb") {
                if rgb.len() == 800 * 391 * 3 {
                    let detected = tracker.infer(&rgb, 800, 391).expect("real hand inference");
                    assert!(
                        !detected.is_empty(),
                        "must detect the hand in the OpenCV Zoo test frame"
                    );
                    // First frame of OpenCV Zoo mphandpose_demo.webp. Reference
                    // computed with cv.warpAffine (same 3.3x Holos crop), OpenCV
                    // DNN and MPHandPose._postprocess. The stock 3x crop clips tips.
                    let reference = [
                        [0.237826, 0.662702],
                        [0.276447, 0.641238],
                        [0.311575, 0.595711],
                        [0.338729, 0.561666],
                        [0.361635, 0.54173],
                        [0.292934, 0.483193],
                        [0.306949, 0.398347],
                        [0.315104, 0.342455],
                        [0.320844, 0.297418],
                        [0.269533, 0.468391],
                        [0.276626, 0.370336],
                        [0.280438, 0.30928],
                        [0.283485, 0.259001],
                        [0.244761, 0.46869],
                        [0.242916, 0.374233],
                        [0.23903, 0.317055],
                        [0.236675, 0.272046],
                        [0.219989, 0.482089],
                        [0.213791, 0.406286],
                        [0.207457, 0.361692],
                        [0.201716, 0.323807],
                    ];
                    assert!(detected[0].confidence > 0.9);
                    let mut max_error = 0.0_f32;
                    for ([x, y, _], [rx, ry]) in detected[0].landmarks.into_iter().zip(reference) {
                        max_error = max_error.max(((x - rx) * 800.).hypot((y - ry) * 391.));
                    }
                    eprintln!("Max difference vs MPHandPose: {max_error:.2}px");
                    assert!(
                        max_error < 2.,
                        "unexpected back-projection {:?}",
                        detected[0]
                    );
                    assert_eq!(detected[0].handedness, Handedness::Right);
                    eprintln!(
                        "Real hand detected: conf={:.3}, handedness={:?}, wrist={:?}, index_tip={:?}",
                        detected[0].confidence,
                        detected[0].handedness,
                        detected[0].landmarks[0],
                        detected[0].landmarks[8]
                    );

                    // Verify stateful landmark-to-ROI tracking skips palm detection, stays accurate,
                    // and converges cleanly with zero multi-frame drift across repeated frames.
                    let mut tracked_engine =
                        OnnxHandTracker::load(&dir).expect("reload tracker for ROI test");
                    let t0 = std::time::Instant::now();
                    let first = tracked_engine
                        .infer_tracked(&rgb, 800, 391)
                        .expect("initial cold frame");
                    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let t1 = std::time::Instant::now();
                    let mut prev = tracked_engine
                        .infer_tracked(&rgb, 800, 391)
                        .expect("warm ROI-tracked frame");
                    let warm_ms = t1.elapsed().as_secs_f64() * 1000.0;
                    assert_eq!(first.len(), 1);
                    assert_eq!(prev.len(), 1);
                    let mut step_drift = 0.0_f32;
                    for _ in 0..4 {
                        let next = tracked_engine
                            .infer_tracked(&rgb, 800, 391)
                            .expect("iterated ROI frame");
                        assert_eq!(next.len(), 1);
                        step_drift = 0.0;
                        for ([x1, y1, _], [x2, y2, _]) in
                            prev[0].landmarks.into_iter().zip(next[0].landmarks)
                        {
                            step_drift =
                                step_drift.max(((x1 - x2) * 800.).hypot((y1 - y2) * 391.));
                        }
                        prev = next;
                    }
                    assert!(
                        prev[0].confidence > 0.93,
                        "ROI-tracked hand confidence dropped: {:.3}",
                        prev[0].confidence
                    );
                    let tip_err = [4usize, 8, 12, 16, 20]
                        .into_iter()
                        .map(|i| {
                            let [x, y, _] = prev[0].landmarks[i];
                            let [rx, ry] = reference[i];
                            ((x - rx) * 800.).hypot((y - ry) * 391.)
                        })
                        .fold(0.0_f32, f32::max);
                    eprintln!(
                        "Timing: full_palm+hand={cold_ms:.1}ms, roi_only={warm_ms:.1}ms, tip_err={tip_err:.2}px, settled_drift={step_drift:.2}px, roi_conf={:.3}",
                        prev[0].confidence
                    );
                    assert!(
                        tip_err < 10.0,
                        "ROI-tracked fingertips drifted too far ({tip_err:.2}px)"
                    );
                    assert!(
                        step_drift < 0.5,
                        "ROI tracking did not settle cleanly ({step_drift:.2}px)"
                    );
                    // Blank frame must cleanly lose the hand and reset tracking.
                    let lost = tracked_engine
                        .infer_tracked(&black, 320, 240)
                        .expect("blank frame fallback");
                    assert!(lost.is_empty());
                }
            }
        }
    }
}
