//! Pure-Rust ONNX 2-stage MediaPipe Hand Landmarker (`tract-onnx`) matching OpenCV Zoo's
//! Apache-2.0 `palm_detection_mediapipe_2023feb.onnx` (192x192) and
//! `handpose_estimation_mediapipe_2023feb.onnx` (224x224) models.

use crate::hands::{Handedness, RawHand};
use std::path::Path;

pub const PALM_MODEL_FILE: &str = "palm_detection_mediapipe_2023feb.onnx";
pub const HANDPOSE_MODEL_FILE: &str = "handpose_estimation_mediapipe_2023feb.onnx";

pub const PALM_MODEL_URL: &str =
    "https://huggingface.co/opencv/palm_detection_mediapipe/resolve/main/palm_detection_mediapipe_2023feb.onnx";
pub const HANDPOSE_MODEL_URL: &str =
    "https://huggingface.co/opencv/handpose_estimation_mediapipe/resolve/main/handpose_estimation_mediapipe_2023feb.onnx";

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
            })
        }

        /// Detect up to 2 hands in an RGB24 camera frame (`width * height * 3`).
        pub fn infer(&self, rgb: &[u8], width: usize, height: usize) -> Result<Vec<RawHand>, String> {
            let palms = self.detect_palms(rgb, width, height)?;
            let mut hands = Vec::new();
            for palm in palms.iter().take(2) {
                if let Some(hand) = self.estimate_landmarks(rgb, width, height, palm)? {
                    hands.push(hand);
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
            let scale = (IN as f32 / width as f32).min(IN as f32 / height as f32);
            let rw = ((width as f32 * scale).round() as usize).clamp(1, IN);
            let rh = ((height as f32 * scale).round() as usize).clamp(1, IN);
            let pad_x = (IN - rw) / 2;
            let pad_y = (IN - rh) / 2;

            let mut blob = vec![0.0f32; IN * IN * 3];
            for dy in 0..rh {
                let sy = ((dy as f32 + 0.5) / scale).min(height as f32 - 1.0) as usize;
                for dx in 0..rw {
                    let sx = ((dx as f32 + 0.5) / scale).min(width as f32 - 1.0) as usize;
                    let si = (sy * width + sx) * 3;
                    let di = ((dy + pad_y) * IN + (dx + pad_x)) * 3;
                    blob[di] = rgb[si] as f32 / 255.0;
                    blob[di + 1] = rgb[si + 1] as f32 / 255.0;
                    blob[di + 2] = rgb[si + 2] as f32 / 255.0;
                }
            }

            let input = Tensor::from_shape(&[1, IN, IN, 3], &blob)
                .map_err(|e| format!("Palm tensor error: {e}"))?;
            let outputs = self
                .palm_model
                .run(tvec!(input.into()))
                .map_err(|e| format!("Palm inference error: {e}"))?;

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

            let max_dim = width.max(height) as f32;
            let pad_bias_x = pad_x as f32 / scale;
            let pad_bias_y = pad_y as f32 / scale;

            let mut candidates = Vec::new();
            for (i, anchor) in self.anchors.iter().enumerate() {
                let logit = cls_slice[i];
                let score = 1.0 / (1.0 + (-logit).exp());
                if score < self.palm_score_thresh {
                    continue;
                }
                let r = &reg_slice[i * 18..(i + 1) * 18];
                let cx = (r[0] / IN as f32 + anchor[0]) * max_dim - pad_bias_x;
                let cy = (r[1] / IN as f32 + anchor[1]) * max_dim - pad_bias_y;
                let bw = (r[2] / IN as f32) * max_dim;
                let bh = (r[3] / IN as f32) * max_dim;
                let x1 = cx - bw * 0.5;
                let y1 = cy - bh * 0.5;
                let x2 = cx + bw * 0.5;
                let y2 = cy + bh * 0.5;

                let mut kps = [[0.0f32; 2]; 7];
                for k in 0..7 {
                    let kx = (r[4 + k * 2] / IN as f32 + anchor[0]) * max_dim - pad_bias_x;
                    let ky = (r[4 + k * 2 + 1] / IN as f32 + anchor[1]) * max_dim - pad_bias_y;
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
            const IN: usize = 224;

            // Compute upright palm rotation from wrist (kp 0) to middle MCP (kp 2),
            // matching OpenCV Zoo `MPHandPose._preprocess` exactly.
            let dx = palm.kps[2][0] - palm.kps[0][0];
            let dy = palm.kps[2][1] - palm.kps[0][1];
            let mut angle = std::f32::consts::FRAC_PI_2 - (-dy).atan2(dx);
            let two_pi = std::f32::consts::TAU;
            angle -= two_pi * ((angle + std::f32::consts::PI) / two_pi).floor();
            let cos_a = angle.cos();
            let sin_a = angle.sin();

            // Rotate all 7 palm keypoints into the upright frame around the palm box center
            // so the crop box tightly encloses the rotated palm before shifting & enlarging.
            let pivot_x = (palm.box_xyxy[0] + palm.box_xyxy[2]) * 0.5;
            let pivot_y = (palm.box_xyxy[1] + palm.box_xyxy[3]) * 0.5;
            let mut min_rx = f32::INFINITY;
            let mut max_rx = f32::NEG_INFINITY;
            let mut min_ry = f32::INFINITY;
            let mut max_ry = f32::NEG_INFINITY;
            for kp in &palm.kps {
                let kx = kp[0] - pivot_x;
                let ky = kp[1] - pivot_y;
                // Forward OpenCV getRotationMatrix2D(+angle): x' = x*cos + y*sin, y' = -x*sin + y*cos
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

            // Shift upward along the rotated palm axis and enlarge by 3.3x so all 5 fingertips
            // stay well inside the 224x224 frame (matches MediaPipe HandLandmarker training crop).
            let rot_cx = (min_rx + max_rx) * 0.5;
            let rot_cy = (min_ry + max_ry) * 0.5 - 0.52 * rot_h;
            let box_size = (rot_w.max(rot_h) * 3.3).max(palm_bw.max(palm_bh) * 3.2);

            // Map rotated crop center back to source image coords via inverse rotation M^T
            let cx = pivot_x + rot_cx * cos_a - rot_cy * sin_a;
            let cy = pivot_y + rot_cx * sin_a + rot_cy * cos_a;

            // Sample rotated 224x224 crop directly via bilinear inverse-affine lookup
            let mut blob = vec![0.0f32; IN * IN * 3];
            let step = box_size / IN as f32;
            let half = IN as f32 * 0.5;
            for py in 0..IN {
                let ly = (py as f32 + 0.5 - half) * step;
                for px in 0..IN {
                    let lx = (px as f32 + 0.5 - half) * step;
                    let sx = cx + lx * cos_a - ly * sin_a;
                    let sy = cy + lx * sin_a + ly * cos_a;
                    let di = (py * IN + px) * 3;
                    if sx >= 0.0 && sy >= 0.0 && sx < (width - 1) as f32 && sy < (height - 1) as f32
                    {
                        let rgb_px = sample_bilinear(rgb, width, sx, sy);
                        blob[di] = rgb_px[0];
                        blob[di + 1] = rgb_px[1];
                        blob[di + 2] = rgb_px[2];
                    }
                }
            }

            let input = Tensor::from_shape(&[1, IN, IN, 3], &blob)
                .map_err(|e| format!("Handpose tensor error: {e}"))?;
            let outputs = self
                .hand_model
                .run(tvec!(input.into()))
                .map_err(|e| format!("Handpose inference error: {e}"))?;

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

            if conf < self.hand_conf_thresh || lm_slice.len() < 63 {
                return Ok(None);
            }

            let mut landmarks = [[0.0f32; 3]; 21];
            let inv_w = 1.0 / width.max(1) as f32;
            let inv_h = 1.0 / height.max(1) as f32;
            for i in 0..21 {
                let lx = (lm_slice[i * 3] - half) * step;
                let ly = (lm_slice[i * 3 + 1] - half) * step;
                let lz = lm_slice[i * 3 + 2] * step;
                let sx = cx + lx * cos_a - ly * sin_a;
                let sy = cy + lx * sin_a + ly * cos_a;
                landmarks[i] = [
                    (sx * inv_w).clamp(0.0, 1.0),
                    (sy * inv_h).clamp(0.0, 1.0),
                    lz * inv_w,
                ];
            }

            // Input image is horizontally mirrored, so MediaPipe's right(1) corresponds to user's right hand.
            let handedness = if handedness_val >= 0.5 {
                Handedness::Right
            } else {
                Handedness::Left
            };

            Ok(Some(RawHand {
                handedness,
                confidence: conf,
                landmarks,
            }))
        }
    }

    fn sample_bilinear(rgb: &[u8], width: usize, x: f32, y: f32) -> [f32; 3] {
        let x0 = x as usize;
        let y0 = y as usize;
        let fx = x - x0 as f32;
        let fy = y - y0 as f32;
        let i00 = (y0 * width + x0) * 3;
        let i10 = i00 + 3;
        let i01 = i00 + width * 3;
        let i11 = i01 + 3;
        let w00 = (1.0 - fx) * (1.0 - fy);
        let w10 = fx * (1.0 - fy);
        let w01 = (1.0 - fx) * fy;
        let w11 = fx * fy;
        let mut out = [0.0f32; 3];
        for c in 0..3 {
            let v = rgb[i00 + c] as f32 * w00
                + rgb[i10 + c] as f32 * w10
                + rgb[i01 + c] as f32 * w01
                + rgb[i11 + c] as f32 * w11;
            out[c] = v / 255.0;
        }
        out
    }

    fn nms_palms(mut dets: Vec<PalmDetection>, iou_thresh: f32) -> Vec<PalmDetection> {
        dets.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut kept: Vec<PalmDetection> = Vec::new();
        for d in dets {
            if kept.iter().all(|k| iou(k.box_xyxy, d.box_xyxy) < iou_thresh) {
                kept.push(d);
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
    pub fn infer(&self, _rgb: &[u8], _width: usize, _height: usize) -> Result<Vec<RawHand>, String> {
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
            let hands = tracker.infer(&black, 320, 240).expect("inference runs cleanly");
            assert!(hands.is_empty());

            if let Ok(rgb) = std::fs::read("/tmp/test_hand_800x391.rgb") {
                if rgb.len() == 800 * 391 * 3 {
                    let detected = tracker.infer(&rgb, 800, 391).expect("real hand inference");
                    assert!(
                        !detected.is_empty(),
                        "must detect the hand in the OpenCV Zoo test frame"
                    );
                    eprintln!(
                        "Real hand detected: conf={:.3}, handedness={:?}, wrist={:?}, index_tip={:?}",
                        detected[0].confidence,
                        detected[0].handedness,
                        detected[0].landmarks[0],
                        detected[0].landmarks[8]
                    );
                }
            }
        }
    }
}
