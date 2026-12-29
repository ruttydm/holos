//! One-Euro filter and 21-landmark hand geometry / kinematics estimator.
//!
//! Normalizes motion by palm width (`wrist #0 -> middle_mcp #9`) so leaning closer to or
//! farther from the webcam produces consistent gesture velocity and pinch thresholds.

use crate::hands::{Handedness, RawHand, TrackedHand};

/// Single-channel Casiez et al. (2012) One-Euro adaptive low-pass filter.
#[derive(Debug, Clone)]
pub struct OneEuroFilter {
    min_cutoff: f32,
    beta: f32,
    d_cutoff: f32,
    x_prev: Option<f32>,
    dx_prev: f32,
}

impl OneEuroFilter {
    pub fn new(min_cutoff: f32, beta: f32, d_cutoff: f32) -> Self {
        Self {
            min_cutoff,
            beta,
            d_cutoff,
            x_prev: None,
            dx_prev: 0.0,
        }
    }

    pub fn reset(&mut self) {
        self.x_prev = None;
        self.dx_prev = 0.0;
    }

    pub fn filter(&mut self, x: f32, dt: f32) -> f32 {
        if !x.is_finite() {
            return self.x_prev.unwrap_or(0.0);
        }
        if !dt.is_finite() || dt <= 0.0 {
            return self.x_prev.unwrap_or(x);
        }
        if dt > 0.45 {
            self.reset();
        }
        let dt = dt.clamp(1e-4, 0.45);
        let Some(prev) = self.x_prev else {
            self.x_prev = Some(x);
            self.dx_prev = 0.0;
            return x;
        };

        let dx = (x - prev) / dt;
        let a_d = smoothing_factor(dt, self.d_cutoff);
        let dx_hat = lerp(self.dx_prev, dx, a_d);
        if !dx_hat.is_finite() {
            return prev;
        }
        let cutoff = self.min_cutoff + self.beta * dx_hat.abs();
        let a = smoothing_factor(dt, cutoff);
        let x_hat = lerp(prev, x, a);

        self.x_prev = Some(x_hat);
        self.dx_prev = dx_hat;
        x_hat
    }
}

fn smoothing_factor(dt: f32, cutoff_hz: f32) -> f32 {
    let hz = if cutoff_hz.is_finite() {
        cutoff_hz.clamp(0.01, 1000.)
    } else {
        1.0
    };
    let r = std::f32::consts::TAU * hz * dt;
    r / (r + 1.0)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[derive(Debug, Clone)]
struct HandSlot {
    id: u32,
    filters: [[OneEuroFilter; 3]; 21],
    prev_palm_center: Option<[f32; 3]>,
    raw_center: [f32; 3],
    side: Handedness,
    prev_roll_deg: Option<f32>,
    last_seen_ms: u64,
}

impl HandSlot {
    fn new(id: u32, min_cutoff: f32, beta: f32) -> Self {
        let filters = std::array::from_fn(|_| {
            std::array::from_fn(|_| OneEuroFilter::new(min_cutoff, beta, 1.0))
        });
        Self {
            id,
            filters,
            prev_palm_center: None,
            raw_center: [0.; 3],
            side: Handedness::Unknown,
            prev_roll_deg: None,
            last_seen_ms: 0,
        }
    }
}

/// Multi-hand tracker smoother supporting up to 2 simultaneous hands with stable IDs.
pub struct HandSmoother {
    min_cutoff: f32,
    beta: f32,
    slots: Vec<HandSlot>,
    next_id: u32,
}

impl HandSmoother {
    pub fn new(min_cutoff: f32, beta: f32) -> Self {
        Self {
            min_cutoff,
            beta,
            slots: Vec::new(),
            next_id: 1,
        }
    }

    pub fn update_params(&mut self, min_cutoff: f32, beta: f32) {
        self.min_cutoff = min_cutoff;
        self.beta = beta;
        for s in &mut self.slots {
            for axis in &mut s.filters {
                for f in axis {
                    f.min_cutoff = min_cutoff;
                    f.beta = beta;
                }
            }
        }
    }

    pub fn reset(&mut self) {
        self.slots.clear();
    }

    /// Filter a batch of raw detected hands into smoothed `TrackedHand` snapshots.
    pub fn process(&mut self, raw_hands: &[RawHand], ts_ms: u64) -> Vec<TrackedHand> {
        self.process_scaled(raw_hands, ts_ms, 1.)
    }

    /// Keep the public landmarks normalized, but measure geometry in units of
    /// image width, including Y (height / width) and MediaPipe Z.
    pub fn process_scaled(
        &mut self,
        raw_hands: &[RawHand],
        ts_ms: u64,
        y_scale: f32,
    ) -> Vec<TrackedHand> {
        self.slots.retain(|s| {
            ts_ms
                .checked_sub(s.last_seen_ms)
                .is_some_and(|dt| dt <= 450)
        });
        let raw: Vec<_> = raw_hands
            .iter()
            .filter(|h| {
                h.confidence.is_finite()
                    && h.landmarks
                        .iter()
                        .flatten()
                        .all(|v| v.is_finite() && v.abs() < 1e4)
            })
            .take(2)
            .map(|h| (h, palm_center_of(&h.landmarks)))
            .collect();
        let mut out = Vec::with_capacity(raw.len());

        // Joint assignment avoids the first (higher scoring) detection stealing
        // the only plausible slot of the second. Use raw centers to avoid filter lag.
        let n = self.slots.len();
        let cost = |i: usize, j: usize| {
            let Some((hand, center)) = raw.get(i) else {
                return if j == n { 0. } else { f32::INFINITY };
            };
            let Some(slot) = self.slots.get(j) else {
                return 1.0;
            };
            let distance = dist2d(slot.raw_center, *center);
            if distance > 0.35 {
                return f32::INFINITY;
            }
            let conflict = slot.side != Handedness::Unknown
                && hand.handedness != Handedness::Unknown
                && slot.side != hand.handedness;
            distance + if conflict { 0.18 } else { 0. }
        };
        let mut assignment = [n, n];
        let mut best = f32::INFINITY;
        for a in 0..=n {
            for b in 0..=n {
                if a == b && a != n {
                    continue;
                }
                let score = cost(0, a) + cost(1, b);
                if score < best {
                    assignment = [a, b];
                    best = score;
                }
            }
        }
        for ((raw, raw_center), idx) in raw.into_iter().zip(assignment) {
            let slot_idx = match (idx < n).then_some(idx) {
                Some(i) => i,
                None => {
                    let id = self.next_id;
                    self.next_id = self.next_id.wrapping_add(1).max(1);
                    self.slots
                        .push(HandSlot::new(id, self.min_cutoff, self.beta));

                    self.slots.len() - 1
                }
            };

            let slot = &mut self.slots[slot_idx];
            slot.raw_center = raw_center;
            if raw.handedness != Handedness::Unknown {
                slot.side = raw.handedness;
            }
            let dt = if slot.prev_palm_center.is_none() {
                1.0 / 30.0
            } else {
                ts_ms.saturating_sub(slot.last_seen_ms) as f32 / 1000.0
            };
            slot.last_seen_ms = ts_ms;

            let mut landmarks = [[0.0f32; 3]; 21];
            for (i, pt) in raw.landmarks.iter().enumerate() {
                for axis in 0..3 {
                    landmarks[i][axis] = slot.filters[i][axis].filter(pt[axis], dt);
                }
            }

            let palm_center = palm_center_of(&landmarks);
            let metric = landmarks.map(|[x, y, z]| [x, y * y_scale, z]);
            let palm_width = dist2d(metric[0], metric[9]).max(0.02);
            let palm_normal = palm_normal_of(&metric);

            // Wrist roll from index MCP (#5) to pinky MCP (#17)
            let raw_roll = (metric[5][1] - metric[17][1])
                .atan2(landmarks[5][0] - landmarks[17][0])
                .to_degrees();
            let wrist_roll_deg = match slot.prev_roll_deg {
                Some(prev) => prev + wrap_deg(raw_roll - prev),
                None => raw_roll,
            };
            slot.prev_roll_deg = Some(wrist_roll_deg);

            // Palm-normalized velocity (palm widths / sec)
            let velocity = match slot.prev_palm_center {
                Some(prev) if dt > 0.0 => [
                    (palm_center[0] - prev[0]) / (palm_width * dt),
                    (palm_center[1] - prev[1]) * y_scale / (palm_width * dt),
                    (palm_center[2] - prev[2]) / (palm_width * dt),
                ],
                _ => [0.0, 0.0, 0.0],
            };
            slot.prev_palm_center = Some(palm_center);

            let pinch_ratio = dist2d(metric[4], metric[8]) / palm_width;
            let open_palm = is_open_palm(&metric, palm_width);
            let pointing = is_pointing(&metric, palm_width);

            out.push(TrackedHand {
                id: slot.id,
                handedness: slot.side,
                confidence: raw.confidence,
                landmarks,
                palm_center,
                palm_width,
                palm_normal,
                wrist_roll_deg,
                pinch_ratio,
                pinched: false, // hysteresis clutch applied in GestureEngine
                open_palm,
                pointing,
                velocity,
            });
        }

        // Keep room for a temporarily occluded hand without accumulating stale slots.
        self.slots.sort_by_key(|s| {
            (
                !out.iter().any(|h| h.id == s.id),
                std::cmp::Reverse(s.last_seen_ms),
            )
        });
        self.slots.truncate(2);
        // Deterministic ordering: Left hand first, then Right, then ID.
        out.sort_by_key(|h| {
            let side = match h.handedness {
                Handedness::Left => 0u8,
                Handedness::Right => 1u8,
                Handedness::Unknown => 2u8,
            };
            (side, h.id)
        });
        out
    }
}

pub fn palm_center_of(lm: &[[f32; 3]; 21]) -> [f32; 3] {
    const IDXS: [usize; 5] = [0, 5, 9, 13, 17];
    let mut c = [0.0f32; 3];
    for i in IDXS {
        c[0] += lm[i][0];
        c[1] += lm[i][1];
        c[2] += lm[i][2];
    }
    [c[0] / 5.0, c[1] / 5.0, c[2] / 5.0]
}

pub fn palm_normal_of(lm: &[[f32; 3]; 21]) -> [f32; 3] {
    let a = [
        lm[5][0] - lm[0][0],
        lm[5][1] - lm[0][1],
        lm[5][2] - lm[0][2],
    ];
    let b = [
        lm[17][0] - lm[0][0],
        lm[17][1] - lm[0][1],
        lm[17][2] - lm[0][2],
    ];
    let n = [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ];
    let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
    if len > 1e-6 {
        [n[0] / len, n[1] / len, n[2] / len]
    } else {
        [0.0, 0.0, 1.0]
    }
}

pub fn dist2d(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    (dx * dx + dy * dy).sqrt()
}

fn finger_extended(lm: &[[f32; 3]; 21], tip: usize, pip: usize, palm_w: f32) -> bool {
    let d_tip = dist2d(lm[0], lm[tip]);
    let d_pip = dist2d(lm[0], lm[pip]);
    d_tip > d_pip + 0.18 * palm_w
}

fn finger_curled(lm: &[[f32; 3]; 21], tip: usize, pip: usize, palm_w: f32) -> bool {
    let d_tip = dist2d(lm[0], lm[tip]);
    let d_pip = dist2d(lm[0], lm[pip]);
    d_tip < d_pip + 0.05 * palm_w
}

pub fn is_open_palm(lm: &[[f32; 3]; 21], palm_w: f32) -> bool {
    let idx = finger_extended(lm, 8, 6, palm_w);
    let mid = finger_extended(lm, 12, 10, palm_w);
    let ring = finger_extended(lm, 16, 14, palm_w);
    let pinky = finger_extended(lm, 20, 18, palm_w);
    let thumb_away = dist2d(lm[4], lm[5]) > 0.35 * palm_w;
    idx && mid && ring && pinky && thumb_away
}

pub fn is_pointing(lm: &[[f32; 3]; 21], palm_w: f32) -> bool {
    let idx = finger_extended(lm, 8, 6, palm_w);
    let mid = finger_curled(lm, 12, 10, palm_w);
    let ring = finger_curled(lm, 16, 14, palm_w);
    let pinky = finger_curled(lm, 20, 18, palm_w);
    idx && mid && ring && pinky
}

pub(super) fn wrap_deg(d: f32) -> f32 {
    (d + 180.).rem_euclid(360.) - 180.
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn synthetic_open_hand(cx: f32, cy: f32, scale: f32) -> [[f32; 3]; 21] {
        let mut lm = [[cx, cy, 0.0]; 21];
        lm[0] = [cx, cy + 0.6 * scale, 0.0]; // wrist
        // Thumb
        lm[1] = [cx - 0.3 * scale, cy + 0.4 * scale, 0.0];
        lm[2] = [cx - 0.5 * scale, cy + 0.2 * scale, 0.0];
        lm[3] = [cx - 0.7 * scale, cy, 0.0];
        lm[4] = [cx - 0.85 * scale, cy - 0.15 * scale, 0.0];
        // Index, Middle, Ring, Pinky
        let xs = [-0.35, -0.1, 0.15, 0.38];
        let bases = [5usize, 9, 13, 17];
        for (fi, &b) in bases.iter().enumerate() {
            let x = cx + xs[fi] * scale;
            lm[b] = [x, cy - 0.4 * scale, 0.0];
            lm[b + 1] = [x, cy - 0.75 * scale, 0.0];
            lm[b + 2] = [x, cy - 1.0 * scale, 0.0];
            lm[b + 3] = [x, cy - 1.25 * scale, 0.0];
        }
        lm
    }

    #[test]
    fn one_euro_filter_smooths_jitter_and_tracks_fast_moves() {
        let mut f = OneEuroFilter::new(1.2, 0.04, 1.0);
        let mut out = 0.0;
        for i in 0..30 {
            let jitter = if i % 2 == 0 { 0.004 } else { -0.004 };
            out = f.filter(0.5 + jitter, 1.0 / 30.0);
        }
        assert!((out - 0.5).abs() < 0.003);

        // Step jump should track quickly without massive lag
        for _ in 0..10 {
            out = f.filter(0.9, 1.0 / 30.0);
        }
        assert!(out > 0.80);
    }

    #[test]
    fn detects_open_palm_and_pointing_shapes() {
        let open = synthetic_open_hand(0.5, 0.5, 0.15);
        let pw = dist2d(open[0], open[9]);
        assert!(is_open_palm(&open, pw));
        assert!(!is_pointing(&open, pw));

        let mut point = open;
        // Curl middle, ring, pinky tips back toward wrist
        for tip in [12, 16, 20] {
            point[tip][1] = point[0][1] - 0.25 * pw;
        }
        assert!(is_pointing(&point, pw));
        assert!(!is_open_palm(&point, pw));
    }

    #[test]
    fn stable_across_confidence_reorder_and_brief_occlusion() {
        let mut smoother = HandSmoother::new(1.2, 0.04);
        let raw = |x, handedness| RawHand {
            handedness,
            confidence: 0.9,
            landmarks: synthetic_open_hand(x, 0.5, 0.1),
        };
        let left = |x| raw(x, Handedness::Left);
        let right = |x| raw(x, Handedness::Right);
        let a = smoother.process(&[left(0.3), right(0.6)], 0);
        smoother.process(&[], 40);
        let b = smoother.process(&[right(0.44), left(0.31)], 80);
        assert_eq!([a[0].id, a[1].id], [b[0].id, b[1].id]);
        let c = smoother.process(&[right(0.32), left(0.45)], 120);
        assert_eq!([a[0].id, a[1].id], [c[0].id, c[1].id]);
        assert_ne!(smoother.process(&[right(0.32)], 600)[0].id, c[1].id);
    }

    #[test]
    fn aspect_invariant_geometry_and_zero_time_velocity() {
        let mut raw = RawHand {
            handedness: Handedness::Right,
            confidence: 0.9,
            landmarks: synthetic_open_hand(0.4, 0.4, 0.1),
        };
        let mut s = HandSmoother::new(1.2, 0.04);
        let a = s.process(&[raw.clone()], 0).remove(0);
        for pt in &mut raw.landmarks {
            pt[1] *= 16. / 9.;
        }
        s.reset();
        let b = s.process_scaled(&[raw.clone()], 0, 9. / 16.).remove(0);
        assert!(b.open_palm && (a.pinch_ratio - b.pinch_ratio).abs() < 1e-5);
        assert!((a.palm_width - b.palm_width).abs() < 1e-5);
        raw.landmarks[0][1] += 0.01;
        assert_eq!(s.process_scaled(&[raw], 0, 9. / 16.)[0].velocity, [0.; 3]);
    }

    #[test]
    fn invalid_samples_do_not_poison_filter() {
        let mut f = OneEuroFilter::new(f32::NAN, 0.1, 1.);
        assert_eq!(f.filter(0.4, 0.03), 0.4);
        for (x, dt) in [(0.8, 0.), (f32::NAN, 0.1), (0.5, f32::NAN)] {
            assert_eq!(f.filter(x, dt), 0.4);
        }
        assert_eq!(f.filter(0.9, 100.), 0.9);
        assert!(f.filter(0.6, 0.04).is_finite());
    }
}
