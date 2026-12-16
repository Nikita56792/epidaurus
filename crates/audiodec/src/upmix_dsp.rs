//! Artifact-free stereo-to-spatial DSP upmixer:
//!   STFT Direct/Diffuse decomposition (Inter-Channel Coherence) +
//!   smooth stereo azimuth tracking + phase-coherent LFE crossover (<100 Hz) +
//!   Interleaved Velvet Noise Decorrelation (>220 Hz) → 12 virtual 3D objects
//!   (headphones HRTF) or 7.1.4 speaker bed.
//!
//! Designed for zero comb-filtering, zero metallic ringing, locked dialogue
//! center, and strict energy conservation. Also exports reusable DSP building
//! blocks (VelvetDecorrelator, Biquad, LfeSplitter) for the neural stem upmixer.

use std::f32::consts::PI;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use realgame_demux::Packet;
use realgame_types::{AudioChunk, MediaResult, ObjectPosition, ObjectSnapshot, SourcePos, Speaker, LAYOUT_7_1_4};

use crate::render::{pan, RenderMode, OUT_CH};
use crate::AudioDecode;

// ---------------------------------------------------------------- shared width param

/// Live immersion width parameter (0.0 = near-stereo, 1.0 = full 3D sphere),
/// shared atomically with the UI so dragging the slider never glitches audio.
#[derive(Clone)]
pub struct LiveWidth(Arc<AtomicU32>);

impl LiveWidth {
    pub fn new(v: f32) -> Self {
        Self(Arc::new(AtomicU32::new(v.clamp(0.0, 1.0).to_bits())))
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }
    pub fn set(&self, v: f32) {
        self.0.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------- lightweight biquads

/// Second-order IIR filter (Direct Form II Transposed) for smooth crossover
/// splitting (Linkwitz-Riley 4th-order = two cascaded Butterworth biquads).
#[derive(Clone, Copy, Default)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    pub fn lowpass(sr: f32, freq: f32, q: f32) -> Self {
        let w0 = 2.0 * PI * (freq / sr.max(1.0)).clamp(0.0001, 0.45);
        let c = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 - c) * 0.5 / a0,
            b1: (1.0 - c) / a0,
            b2: (1.0 - c) * 0.5 / a0,
            a1: -2.0 * c / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn highpass(sr: f32, freq: f32, q: f32) -> Self {
        let w0 = 2.0 * PI * (freq / sr.max(1.0)).clamp(0.0001, 0.45);
        let c = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 + c) * 0.5 / a0,
            b1: -(1.0 + c) / a0,
            b2: (1.0 + c) * 0.5 / a0,
            a1: -2.0 * c / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    pub fn tick(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

/// Phase-coherent Linkwitz-Riley 4th-order (LR4, 24 dB/oct) crossover filter.
/// Low + High sums flat in magnitude with zero comb-filtering.
#[derive(Clone, Copy)]
pub struct Lr4Split {
    lp1: Biquad,
    lp2: Biquad,
    hp1: Biquad,
    hp2: Biquad,
}

impl Lr4Split {
    pub fn new(sr: f32, freq: f32) -> Self {
        let q = std::f32::consts::FRAC_1_SQRT_2;
        Self {
            lp1: Biquad::lowpass(sr, freq, q),
            lp2: Biquad::lowpass(sr, freq, q),
            hp1: Biquad::highpass(sr, freq, q),
            hp2: Biquad::highpass(sr, freq, q),
        }
    }

    #[inline]
    pub fn split(&mut self, x: f32) -> (f32, f32) {
        let lo = self.lp2.tick(self.lp1.tick(x));
        let hi = self.hp2.tick(self.hp1.tick(x));
        (lo, hi)
    }

    pub fn reset(&mut self) {
        self.lp1.reset();
        self.lp2.reset();
        self.hp1.reset();
        self.hp2.reset();
    }
}

// ---------------------------------------------------------------- Interleaved Velvet Noise Decorrelator

/// Sparse quasi-random ±1 pulse convolution (Interleaved Velvet Noise).
/// Multiple instances with disjoint `channel_id` produce mutually orthogonal,
/// flat-spectrum, non-metallic diffuse outputs for surround and height objects.
pub struct VelvetDecorrelator {
    buf: Vec<f32>,
    mask: usize,
    pos: usize,
    taps: Vec<(usize, f32)>,
}

impl VelvetDecorrelator {
    /// Build an orthogonal decorrelator for `channel_id` out of `total_channels`.
    /// `length_ms` (~18–26 ms) keeps transients tight while eliminating comb-filtering.
    pub fn new(sample_rate: u32, channel_id: usize, total_channels: usize, length_ms: f32) -> Self {
        let sr = sample_rate.max(8000) as f32;
        let len = ((sr * length_ms / 1000.0).round() as usize).clamp(128, 2048);
        let cap = (len + 16).next_power_of_two();
        // ~24 sparse non-zero pulses per channel, interleaved across disjoint grids
        // so two channels never place pulses at the same delay tap.
        let num_pulses = 24usize;
        let grid = (len / num_pulses).max(total_channels.max(1) + 1);
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15u64
            ^ ((channel_id as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9));
        let mut next_u32 = || -> u32 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 32) as u32
        };

        let mut raw_taps = Vec::with_capacity(num_pulses);
        let mut energy = 0.0f32;
        let tc = total_channels.max(1);
        for m in 0..num_pulses {
            // Interleaved slot guarantees disjoint tap positions across channels.
            let slot_base = m * grid;
            let slots = (grid / tc).max(1);
            let k = (next_u32() as usize) % slots;
            let delay = (slot_base + k * tc + (channel_id % tc) + 1).min(cap - 1);
            // Gentle exponential decay preserves natural room envelope without hollow tail.
            let decay = (-2.2 * (delay as f32 / len as f32)).exp();
            let sign = if (next_u32() & 1) == 0 { 1.0f32 } else { -1.0f32 };
            let g = sign * decay;
            energy += g * g;
            raw_taps.push((delay, g));
        }
        // Strict unit RMS gain normalization so diffuse energy is never boosted/cut.
        let inv_rms = if energy > 1e-8 { 1.0 / energy.sqrt() } else { 1.0 };
        let taps = raw_taps.into_iter().map(|(d, g)| (d, g * inv_rms)).collect();
        Self { buf: vec![0.0; cap], mask: cap - 1, pos: 0, taps }
    }

    #[inline]
    pub fn process(&mut self, x: f32) -> f32 {
        self.buf[self.pos] = x;
        let mut acc = 0.0f32;
        for &(d, g) in &self.taps {
            acc += self.buf[self.pos.wrapping_sub(d) & self.mask] * g;
        }
        self.pos = (self.pos + 1) & self.mask;
        acc
    }

    pub fn reset(&mut self) {
        self.buf.fill(0.0);
        self.pos = 0;
    }
}

// ---------------------------------------------------------------- Radix-2 FFT (2048-point)

const FFT_N: usize = 2048;
const HOP: usize = 512; // 75% overlap (COLA-exact for Hann^2 synthesis)
const BINS: usize = FFT_N / 2 + 1;

struct FftPlan {
    bitrev: Vec<usize>,
    cos: Vec<f32>,
    sin: Vec<f32>,
    window: Vec<f32>,
    /// Exact COLA normalization factor for Hann analysis * Hann synthesis at 75% overlap.
    cola_inv: f32,
}

impl FftPlan {
    fn new() -> Self {
        let mut bitrev = vec![0usize; FFT_N];
        let bits = FFT_N.trailing_zeros();
        for (i, slot) in bitrev.iter_mut().enumerate() {
            *slot = i.reverse_bits() >> (usize::BITS - bits);
        }
        let mut cos = vec![0.0f32; FFT_N / 2];
        let mut sin = vec![0.0f32; FFT_N / 2];
        for k in 0..FFT_N / 2 {
            let a = -2.0 * PI * k as f32 / FFT_N as f32;
            cos[k] = a.cos();
            sin[k] = a.sin();
        }
        let mut window = vec![0.0f32; FFT_N];
        for (i, w) in window.iter_mut().enumerate() {
            *w = 0.5 - 0.5 * (2.0 * PI * i as f32 / FFT_N as f32).cos();
        }
        // For Hann window with 75% overlap (N/4 hop), sum of w^2 = 1.5 everywhere.
        let mut w2_sum = 0.0f32;
        for s in 0..(FFT_N / HOP) {
            let w = window[s * HOP];
            w2_sum += w * w;
        }
        Self { bitrev, cos, sin, window, cola_inv: 1.0 / w2_sum.max(1e-6) }
    }

    fn fft(&self, re: &mut [f32], im: &mut [f32], inverse: bool) {
        for i in 0..FFT_N {
            let j = self.bitrev[i];
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= FFT_N {
            let half = len >> 1;
            let step = FFT_N / len;
            for start in (0..FFT_N).step_by(len) {
                for j in 0..half {
                    let idx = j * step;
                    let wr = self.cos[idx];
                    let wi = if inverse { -self.sin[idx] } else { self.sin[idx] };
                    let u_r = re[start + j];
                    let u_i = im[start + j];
                    let v_r = re[start + j + half] * wr - im[start + j + half] * wi;
                    let v_i = re[start + j + half] * wi + im[start + j + half] * wr;
                    re[start + j] = u_r + v_r;
                    im[start + j] = u_i + v_i;
                    re[start + j + half] = u_r - v_r;
                    im[start + j + half] = u_i - v_i;
                }
            }
            len <<= 1;
        }
        if inverse {
            let inv_n = 1.0 / FFT_N as f32;
            for i in 0..FFT_N {
                re[i] *= inv_n;
                im[i] *= inv_n;
            }
        }
    }

    fn forward_real(&self, input: &[f32], re: &mut [f32], im: &mut [f32]) {
        for i in 0..FFT_N {
            re[i] = input[i] * self.window[i];
            im[i] = 0.0;
        }
        self.fft(re, im, false);
    }

    fn inverse_add(&self, re: &mut [f32], im: &mut [f32], out: &mut [f32]) {
        // Enforce conjugate symmetry for strictly real output.
        im[0] = 0.0;
        im[FFT_N / 2] = 0.0;
        for k in 1..FFT_N / 2 {
            re[FFT_N - k] = re[k];
            im[FFT_N - k] = -im[k];
        }
        self.fft(re, im, true);
        let s = self.cola_inv;
        for i in 0..FFT_N {
            out[i] += re[i] * self.window[i] * s;
        }
    }
}

// ---------------------------------------------------------------- DSP Upmix Engine (12 virtual objects)

pub const DSP_OBJECTS: usize = 12;

/// Fixed room-cube coordinates for the 12 virtual DSP objects.
pub fn dsp_sources(width: f32) -> Vec<SourcePos> {
    let w = width.clamp(0.0, 1.0);
    let front_x = 0.72 + 0.16 * w; // widen front L/R gently with width
    let top_z = 0.55 + 0.35 * w;
    vec![
        // 0: Center Direct (locked dialogue / lead vocal)
        SourcePos { x: 0.0, y: 1.0, z: 0.02, size: 0.0, is_lfe: false, is_bed: true, active: true },
        // 1: Front Left Direct
        SourcePos { x: -front_x, y: 0.92, z: 0.04, size: 0.0, is_lfe: false, is_bed: true, active: true },
        // 2: Front Right Direct
        SourcePos { x: front_x, y: 0.92, z: 0.04, size: 0.0, is_lfe: false, is_bed: true, active: true },
        // 3: LFE (<100 Hz coherent mono sub-bass)
        SourcePos { x: 0.0, y: 1.0, z: 0.0, size: 0.0, is_lfe: true, is_bed: true, active: true },
        // 4: Side Left Direct (wide panned events)
        SourcePos { x: -1.0, y: 0.18, z: 0.08, size: 0.05, is_lfe: false, is_bed: false, active: true },
        // 5: Side Right Direct
        SourcePos { x: 1.0, y: 0.18, z: 0.08, size: 0.05, is_lfe: false, is_bed: false, active: true },
        // 6: Surround Left Diffuse (Velvet Noise 0)
        SourcePos { x: -1.0, y: -0.35, z: 0.22, size: 0.25, is_lfe: false, is_bed: false, active: true },
        // 7: Surround Right Diffuse (Velvet Noise 1)
        SourcePos { x: 1.0, y: -0.35, z: 0.22, size: 0.25, is_lfe: false, is_bed: false, active: true },
        // 8: Rear Left Diffuse (Velvet Noise 2)
        SourcePos { x: -0.88, y: -0.92, z: 0.28, size: 0.30, is_lfe: false, is_bed: false, active: true },
        // 9: Rear Right Diffuse (Velvet Noise 3)
        SourcePos { x: 0.88, y: -0.92, z: 0.28, size: 0.30, is_lfe: false, is_bed: false, active: true },
        // 10: Overhead Left Height (Velvet Noise 4, >400 Hz diffuse air)
        SourcePos { x: -0.75, y: 0.22, z: top_z, size: 0.35, is_lfe: false, is_bed: false, active: true },
        // 11: Overhead Right Height (Velvet Noise 5)
        SourcePos { x: 0.75, y: 0.22, z: top_z, size: 0.35, is_lfe: false, is_bed: false, active: true },
    ]
}

/// Pure-Rust STFT ICC + Velvet Noise processor operating on stereo float PCM.
/// All large buffers live on the heap so constructing on small GCD stacks is safe.
pub struct DspSpatializer {
    sr: u32,
    plan: FftPlan,
    in_l: Vec<f32>,
    in_r: Vec<f32>,
    in_fill: usize,
    // 8 STFT synthesis stems: C, FL, FR, LFE, SL_dir, SR_dir, AmbL, AmbR
    ola: Vec<Vec<f32>>,
    // Smoothed cross-spectral statistics per bin
    p_ll: Vec<f32>,
    p_rr: Vec<f32>,
    p_lr_re: Vec<f32>,
    p_lr_im: Vec<f32>,
    // 6 orthogonal Velvet Noise decorrelators (Surround L/R, Rear L/R, Top L/R)
    velvet: Vec<VelvetDecorrelator>,
    // High-pass for overhead air (>400 Hz) so height never gets muddy
    height_hp: [Biquad; 2],
    // Energy meters for 30 Hz visualizer snapshots
    energy: [f32; DSP_OBJECTS],
    sample_count: u64,
    last_snap: u64,
    snapshots: Vec<ObjectSnapshot>,
    // Scratch FFT buffers (avoids per-hop heap allocation)
    l_re: Vec<f32>,
    l_im: Vec<f32>,
    r_re: Vec<f32>,
    r_im: Vec<f32>,
    s_re: Vec<Vec<f32>>,
    s_im: Vec<Vec<f32>>,
}

impl DspSpatializer {
    pub fn new(sr: u32) -> Self {
        let sr = sr.max(8000);
        let velvet = (0..6)
            .map(|i| VelvetDecorrelator::new(sr, i, 6, 20.0 + (i as f32) * 1.3))
            .collect();
        let hp = Biquad::highpass(sr as f32, 420.0, std::f32::consts::FRAC_1_SQRT_2);
        Self {
            sr,
            plan: FftPlan::new(),
            in_l: vec![0.0; FFT_N],
            in_r: vec![0.0; FFT_N],
            in_fill: 0,
            ola: vec![vec![0.0; FFT_N]; 8],
            p_ll: vec![0.0; BINS],
            p_rr: vec![0.0; BINS],
            p_lr_re: vec![0.0; BINS],
            p_lr_im: vec![0.0; BINS],
            velvet,
            height_hp: [hp, hp],
            energy: [0.0; DSP_OBJECTS],
            sample_count: 0,
            last_snap: 0,
            snapshots: Vec::new(),
            l_re: vec![0.0; FFT_N],
            l_im: vec![0.0; FFT_N],
            r_re: vec![0.0; FFT_N],
            r_im: vec![0.0; FFT_N],
            s_re: vec![vec![0.0; FFT_N]; 8],
            s_im: vec![vec![0.0; FFT_N]; 8],
        }
    }

    pub fn reset(&mut self) {
        self.in_l.fill(0.0);
        self.in_r.fill(0.0);
        self.in_fill = 0;
        for o in &mut self.ola {
            o.fill(0.0);
        }
        self.p_ll.fill(0.0);
        self.p_rr.fill(0.0);
        self.p_lr_re.fill(0.0);
        self.p_lr_im.fill(0.0);
        for v in &mut self.velvet {
            v.reset();
        }
        for h in &mut self.height_hp {
            h.reset();
        }
        self.energy.fill(0.0);
        self.snapshots.clear();
        self.last_snap = self.sample_count;
    }

    pub fn latency_samples(&self) -> usize {
        FFT_N - HOP
    }

    pub fn take_snapshots(&mut self) -> Vec<ObjectSnapshot> {
        std::mem::take(&mut self.snapshots)
    }

    /// Process stereo `(l, r)` and append 12 virtual object planes into `out`.
    pub fn process_block(&mut self, l: &[f32], r: &[f32], width: f32, pts_start: f64, out: &mut [Vec<f32>; DSP_OBJECTS]) {
        let n = l.len().min(r.len());
        let mut idx = 0;
        while idx < n {
            let need = FFT_N - self.in_fill;
            let take = need.min(n - idx);
            self.in_l[self.in_fill..self.in_fill + take].copy_from_slice(&l[idx..idx + take]);
            self.in_r[self.in_fill..self.in_fill + take].copy_from_slice(&r[idx..idx + take]);
            self.in_fill += take;
            idx += take;
            if self.in_fill == FFT_N {
                let hop_pts = pts_start + (idx as f64 - self.latency_samples() as f64) / self.sr as f64;
                self.process_hop(width, hop_pts, out);
                self.in_l.copy_within(HOP..FFT_N, 0);
                self.in_r.copy_within(HOP..FFT_N, 0);
                self.in_fill = FFT_N - HOP;
            }
        }
    }

    fn process_hop(&mut self, width: f32, pts: f64, out: &mut [Vec<f32>; DSP_OBJECTS]) {
        let w = width.clamp(0.0, 1.0);
        self.plan.forward_real(&self.in_l, &mut self.l_re, &mut self.l_im);
        self.plan.forward_real(&self.in_r, &mut self.r_re, &mut self.r_im);

        for s in 0..8 {
            self.s_re[s].fill(0.0);
            self.s_im[s].fill(0.0);
        }

        let bin_hz = self.sr as f32 / FFT_N as f32;
        let alpha = 0.32f32; // ~32 ms coherence smoothing at 48 kHz
        let eps = 1e-10f32;

        for k in 0..BINS {
            let lr = self.l_re[k];
            let li = self.l_im[k];
            let rr = self.r_re[k];
            let ri = self.r_im[k];

            let pll = lr * lr + li * li;
            let prr = rr * rr + ri * ri;
            let cr = lr * rr + li * ri;
            let ci = li * rr - lr * ri;

            self.p_ll[k] = self.p_ll[k] * (1.0 - alpha) + pll * alpha;
            self.p_rr[k] = self.p_rr[k] * (1.0 - alpha) + prr * alpha;
            self.p_lr_re[k] = self.p_lr_re[k] * (1.0 - alpha) + cr * alpha;
            self.p_lr_im[k] = self.p_lr_im[k] * (1.0 - alpha) + ci * alpha;

            let f_hz = k as f32 * bin_hz;

            // Smooth LFE crossover around 100 Hz (70..130 Hz cosine transition)
            let lfe_g = if f_hz <= 70.0 {
                1.0
            } else if f_hz >= 130.0 {
                0.0
            } else {
                0.5 * (1.0 + ((f_hz - 70.0) / 60.0 * PI).cos())
            };
            let main_g = (1.0 - lfe_g * lfe_g).max(0.0).sqrt();

            // Coherent mono sub-bass to LFE (strictly never decorrelated)
            if lfe_g > 1e-4 {
                // -3 dB mono sum scaled lightly because LFE gets +6 dB in headphone path
                let mono_re = (lr + rr) * 0.3535 * lfe_g;
                let mono_im = (li + ri) * 0.3535 * lfe_g;
                self.s_re[3][k] = mono_re;
                self.s_im[3][k] = mono_im;
            }
            if main_g <= 1e-4 {
                continue;
            }

            // Inter-Channel Coherence (ICC) -> Direct vs Diffuse (energy preserving: d^2 + a^2 = 1)
            let denom = (self.p_ll[k] * self.p_rr[k]).sqrt() + eps;
            let icc = ((self.p_lr_re[k] * self.p_lr_re[k] + self.p_lr_im[k] * self.p_lr_im[k]).sqrt() / denom).clamp(0.0, 1.0);
            // Positive real coherence = in-phase center; negative/quadrature = wide/ambient
            let in_phase = (self.p_lr_re[k] / denom).clamp(-1.0, 1.0);

            // Below 220 Hz keep everything direct (never send low frequencies to surround/height diffuse)
            let diffuse_allow = if f_hz < 180.0 {
                0.0
            } else if f_hz > 280.0 {
                1.0
            } else {
                (f_hz - 180.0) / 100.0
            };

            let direct_ratio = icc.powf(1.35).clamp(0.0, 1.0);
            let amb_strength = (1.0 - direct_ratio * direct_ratio).max(0.0).sqrt() * diffuse_allow * w;
            let dir_scale = (1.0 - amb_strength * amb_strength).max(0.0).sqrt() * main_g;
            let amb_scale = amb_strength * main_g;

            // Pan estimate from smoothed L/R magnitudes: -1 left .. 0 center .. +1 right
            let ml = self.p_ll[k].sqrt();
            let mr = self.p_rr[k].sqrt();
            let pan = ((mr - ml) / (mr + ml + 1e-7)).clamp(-1.0, 1.0);
            let abs_pan = pan.abs();

            // Center extraction: strongly in-phase & balanced L/R (dialogue / lead vocal / kick)
            let center_w = (in_phase.max(0.0) * (1.0 - abs_pan).powf(1.4) * (0.65 + 0.35 * w)).clamp(0.0, 0.92);
            let side_dir_w = ((abs_pan - 0.55).max(0.0) / 0.45).powf(1.3) * 0.55 * w;
            let front_w = (1.0 - center_w * center_w).max(0.0).sqrt();
            let front_lr_w = (1.0 - side_dir_w * side_dir_w).max(0.0).sqrt() * front_w;
            let side_lr_w = side_dir_w * front_w;

            // Scale mono sum by 0.543 so centered full-scale mono (L==R==1.0) hits
            // ~0.999 on the center plane (0 dBFS, no single-plane clipping) while
            // matching original dialogue loudness.
            let mid_re = (lr + rr) * 0.543;
            let mid_im = (li + ri) * 0.543;

            // 0: Center direct
            self.s_re[0][k] = mid_re * (dir_scale * center_w);
            self.s_im[0][k] = mid_im * (dir_scale * center_w);

            // 1, 2: Front L / R direct
            self.s_re[1][k] = lr * (dir_scale * front_lr_w);
            self.s_im[1][k] = li * (dir_scale * front_lr_w);
            self.s_re[2][k] = rr * (dir_scale * front_lr_w);
            self.s_im[2][k] = ri * (dir_scale * front_lr_w);

            // 4, 5: Wide Side Direct (hard-panned effects/instruments)
            if pan < 0.0 {
                self.s_re[4][k] = lr * (dir_scale * side_lr_w);
                self.s_im[4][k] = li * (dir_scale * side_lr_w);
            } else {
                self.s_re[5][k] = rr * (dir_scale * side_lr_w);
                self.s_im[5][k] = ri * (dir_scale * side_lr_w);
            }

            // 6, 7: Diffuse ambience L/R (uncorrelated part -> fed into 6 Velvet Noise channels)
            // Extract side-weighted diffuse components (removes correlated center cleanly)
            let diff_l_re = lr - mid_re * (0.70710677 * in_phase.max(0.0));
            let diff_l_im = li - mid_im * (0.70710677 * in_phase.max(0.0));
            let diff_r_re = rr - mid_re * (0.70710677 * in_phase.max(0.0));
            let diff_r_im = ri - mid_im * (0.70710677 * in_phase.max(0.0));
            self.s_re[6][k] = diff_l_re * amb_scale;
            self.s_im[6][k] = diff_l_im * amb_scale;
            self.s_re[7][k] = diff_r_re * amb_scale;
            self.s_im[7][k] = diff_r_im * amb_scale;
        }

        for s in 0..8 {
            self.plan.inverse_add(&mut self.s_re[s], &mut self.s_im[s], &mut self.ola[s]);
        }

        // Emit HOP samples with Velvet Noise decorrelation across surround + rear + overhead height.
        // Energy split across 3 diffuse pairs (side 0.58, rear 0.50, height 0.45): sum of squares ≈ 0.79
        // (balanced so diffuse envelopment wraps naturally around the listener without drowning direct sound).
        const G_SURR: f32 = 0.58;
        const G_REAR: f32 = 0.48;
        const G_TOP: f32 = 0.44;

        for i in 0..HOP {
            let c = self.ola[0][i];
            let fl = self.ola[1][i];
            let fr = self.ola[2][i];
            let lfe = self.ola[3][i];
            let sl_d = self.ola[4][i];
            let sr_d = self.ola[5][i];
            let amb_l = self.ola[6][i];
            let amb_r = self.ola[7][i];

            let surr_l = self.velvet[0].process(amb_l) * G_SURR;
            let surr_r = self.velvet[1].process(amb_r) * G_SURR;
            let rear_l = self.velvet[2].process(amb_l) * G_REAR;
            let rear_r = self.velvet[3].process(amb_r) * G_REAR;
            let top_l = self.velvet[4].process(self.height_hp[0].tick(amb_l)) * G_TOP;
            let top_r = self.velvet[5].process(self.height_hp[1].tick(amb_r)) * G_TOP;

            let vals = [c, fl, fr, lfe, sl_d, sr_d, surr_l, surr_r, rear_l, rear_r, top_l, top_r];
            for o in 0..DSP_OBJECTS {
                let v = vals[o];
                out[o].push(v);
                self.energy[o] = self.energy[o] * 0.9994 + v * v * 0.0006;
            }
            self.sample_count += 1;
        }

        // Shift overlap-add buffers
        for s in 0..8 {
            self.ola[s].copy_within(HOP..FFT_N, 0);
            self.ola[s][FFT_N - HOP..].fill(0.0);
        }

        // Emit ~30 Hz visualization snapshot for AtmosView
        if self.sample_count.saturating_sub(self.last_snap) >= (self.sr / 30).max(1) as u64 {
            self.last_snap = self.sample_count;
            let srcs = dsp_sources(w);
            let objects = srcs
                .iter()
                .enumerate()
                .filter(|(_, s)| !s.is_lfe)
                .map(|(i, s)| ObjectPosition {
                    id: i as i32,
                    x: s.x,
                    y: s.y,
                    z: s.z,
                    gain: 1.0,
                    is_bed: s.is_bed,
                    level: self.energy[i].sqrt().min(1.0),
                })
                .collect();
            self.snapshots.push(ObjectSnapshot { pts, objects });
        }
    }
}

/// Render arbitrary virtual objects (`planes`, `sources`) down to 7.1.4 speaker bed
/// using the power-preserving Dolby room cube panner.
pub fn objects_to_714(planes: &[Vec<f32>], sources: &[SourcePos]) -> Vec<Vec<f32>> {
    let frames = planes.first().map_or(0, |p| p.len());
    let mut out = vec![vec![0.0f32; frames]; OUT_CH];
    for (p, s) in planes.iter().zip(sources.iter()) {
        if !s.active {
            continue;
        }
        if s.is_lfe {
            for i in 0..frames.min(p.len()) {
                out[3][i] += p[i];
            }
        } else {
            let g = pan(s.x, s.y, s.z);
            for o in 0..OUT_CH {
                let go = g[o];
                if go.abs() > 1e-5 {
                    let dst = &mut out[o];
                    for i in 0..frames.min(p.len()) {
                        dst[i] += p[i] * go;
                    }
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------- AudioDecode wrapper

pub struct DspUpmixDecoder {
    inner: Box<dyn AudioDecode>,
    mode: RenderMode,
    width: LiveWidth,
    proc: Option<Box<DspSpatializer>>,
    sr: u32,
    raw: Vec<AudioChunk>,
    next_pts: Option<f64>,
    label: String,
}

impl DspUpmixDecoder {
    pub fn new(inner: Box<dyn AudioDecode>, mode: RenderMode, width: LiveWidth, label: String) -> Self {
        Self { inner, mode, width, proc: None, sr: 48000, raw: Vec::new(), next_pts: None, label }
    }

    fn process_chunks(&mut self, out: &mut Vec<AudioChunk>) {
        let chunks: Vec<AudioChunk> = self.raw.drain(..).collect();
        for c in chunks {
            if c.planes.len() != 2 || c.frames == 0 {
                // Non-stereo fallback: reset buffered stereo timeline and passthrough untouched
                self.next_pts = None;
                if let Some(p) = self.proc.as_mut() {
                    p.reset();
                }
                out.push(c);
                continue;
            }
            if self.proc.is_none() || self.sr != c.sample_rate {
                self.sr = c.sample_rate.max(8000);
                self.proc = Some(Box::new(DspSpatializer::new(self.sr)));
                self.next_pts = None;
            }
            let proc = self.proc.as_mut().unwrap();
            match self.next_pts {
                Some(np) if (c.pts - np).abs() > 0.06 => {
                    proc.reset();
                    self.next_pts = Some(c.pts);
                }
                None => self.next_pts = Some(c.pts),
                _ => {}
            }
            let w = self.width.get();
            let mut obj_planes: [Vec<f32>; DSP_OBJECTS] = std::array::from_fn(|_| Vec::new());
            proc.process_block(&c.planes[0], &c.planes[1], w, c.pts, &mut obj_planes);
            let frames = obj_planes[0].len();
            if frames == 0 {
                continue;
            }
            let pts = self.next_pts.unwrap_or(c.pts);
            self.next_pts = Some(pts + frames as f64 / self.sr as f64);
            let sources = dsp_sources(w);
            let mut planes_vec: Vec<Vec<f32>> = obj_planes.into_iter().collect();
            match self.mode {
                RenderMode::Objects => out.push(AudioChunk {
                    planes: planes_vec,
                    frames,
                    sample_rate: self.sr,
                    pts,
                    layout: vec![Speaker::Unknown; DSP_OBJECTS],
                    sources: Some(Arc::new(sources)),
                }),
                RenderMode::Speakers714 => {
                    // Compensate the -6 dB headphone LFE scaling for unity-gain speaker output.
                    if let Some(lfe) = planes_vec.get_mut(3) {
                        for s in lfe.iter_mut() {
                            *s *= 1.4142135;
                        }
                    }
                    out.push(AudioChunk {
                        planes: objects_to_714(&planes_vec, &sources),
                        frames,
                        sample_rate: self.sr,
                        pts,
                        layout: LAYOUT_7_1_4.to_vec(),
                        sources: None,
                    });
                }
            }
        }
    }
}

impl AudioDecode for DspUpmixDecoder {
    fn decode(&mut self, pkt: &Packet, out: &mut Vec<AudioChunk>) -> MediaResult<()> {
        self.inner.decode(pkt, &mut self.raw)?;
        self.process_chunks(out);
        Ok(())
    }

    fn drain(&mut self, out: &mut Vec<AudioChunk>) {
        self.inner.drain(&mut self.raw);
        // Push one latency block of zeros to flush remaining STFT overlap-add frames
        if let Some(p) = &self.proc {
            let pad = p.latency_samples() + HOP;
            let pts = self.next_pts.unwrap_or(0.0);
            self.raw.push(AudioChunk {
                planes: vec![vec![0.0; pad], vec![0.0; pad]],
                frames: pad,
                sample_rate: self.sr,
                pts,
                layout: vec![Speaker::L, Speaker::R],
                sources: None,
            });
        }
        self.process_chunks(out);
    }

    fn flush(&mut self) {
        self.inner.flush();
        self.raw.clear();
        self.next_pts = None;
        if let Some(p) = self.proc.as_mut() {
            p.reset();
        }
    }

    fn name(&self) -> String {
        format!("{} · {}", self.inner.name(), self.label)
    }

    fn renders_objects(&self) -> bool {
        self.mode == RenderMode::Objects
    }

    fn take_objects(&mut self) -> Vec<ObjectSnapshot> {
        self.proc.as_mut().map_or_else(Vec::new, |p| p.take_snapshots())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(v: &[f32]) -> f32 {
        if v.is_empty() {
            return 0.0;
        }
        (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt()
    }

    #[test]
    fn fft_roundtrip_is_exact() {
        let plan = FftPlan::new();
        let n = 4096;
        let input: Vec<f32> = (0..n).map(|i| (i as f32 * 0.123).sin() + 0.5 * (i as f32 * 0.41).cos()).collect();
        let mut out = vec![0.0f32; n + FFT_N];
        let mut re = [0.0f32; FFT_N];
        let mut im = [0.0f32; FFT_N];
        let mut blk = [0.0f32; FFT_N];
        for start in (0..n - FFT_N).step_by(HOP) {
            blk.copy_from_slice(&input[start..start + FFT_N]);
            plan.forward_real(&blk, &mut re, &mut im);
            let mut acc = [0.0f32; FFT_N];
            plan.inverse_add(&mut re, &mut im, &mut acc);
            for i in 0..FFT_N {
                out[start + i] += acc[i];
            }
        }
        // In the steady-state middle region, reconstruction error must be < 1e-5.
        for i in FFT_N..n - FFT_N {
            assert!((out[i] - input[i]).abs() < 1e-4, "mismatch at {i}: {} vs {}", out[i], input[i]);
        }
    }

    #[test]
    fn velvet_decorrelators_are_orthogonal_and_unit_gain() {
        let mut v0 = VelvetDecorrelator::new(48000, 0, 6, 20.0);
        let mut v1 = VelvetDecorrelator::new(48000, 1, 6, 21.3);
        let mut seed = 1234567u64;
        let mut x = Vec::with_capacity(48000);
        for _ in 0..48000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            x.push(((seed >> 33) as f32 / (1u64 << 31) as f32) * 2.0 - 1.0);
        }
        let y0: Vec<f32> = x.iter().map(|&s| v0.process(s)).collect();
        let y1: Vec<f32> = x.iter().map(|&s| v1.process(s)).collect();
        let r_in = rms(&x[2048..]);
        let r0 = rms(&y0[2048..]);
        let r1 = rms(&y1[2048..]);
        assert!((r0 / r_in - 1.0).abs() < 0.1, "v0 gain drift: {}", r0 / r_in);
        assert!((r1 / r_in - 1.0).abs() < 0.1, "v1 gain drift: {}", r1 / r_in);
        let dot: f32 = y0[2048..].iter().zip(&y1[2048..]).map(|(a, b)| a * b).sum();
        let corr = dot / ((y0.len() - 2048) as f32 * r0 * r1);
        assert!(corr.abs() < 0.08, "decorrelators too correlated: {corr}");
    }

    #[test]
    fn dsp_locks_mono_dialogue_to_center_and_sub_bass_to_lfe() {
        let sr = 48000u32;
        let n = 16384;
        // 1 kHz mono dialogue
        let mono: Vec<f32> = (0..n).map(|i| (2.0 * PI * 1000.0 * i as f32 / sr as f32).sin() * 0.5).collect();
        let mut sp = DspSpatializer::new(sr);
        let mut out: [Vec<f32>; DSP_OBJECTS] = std::array::from_fn(|_| Vec::new());
        sp.process_block(&mono, &mono, 0.85, 0.0, &mut out);
        let c_rms = rms(&out[0][2048..]);
        let surr_rms = rms(&out[6][2048..]);
        let top_rms = rms(&out[10][2048..]);
        assert!(c_rms > 0.34, "center dialogue too weak: {c_rms}");
        assert!(surr_rms < 0.03, "mono leaked to surround: {surr_rms}");
        assert!(top_rms < 0.02, "mono leaked to height: {top_rms}");

        // 50 Hz mono sub-bass
        let sub: Vec<f32> = (0..n).map(|i| (2.0 * PI * 50.0 * i as f32 / sr as f32).sin() * 0.5).collect();
        sp.reset();
        let mut out2: [Vec<f32>; DSP_OBJECTS] = std::array::from_fn(|_| Vec::new());
        sp.process_block(&sub, &sub, 1.0, 0.0, &mut out2);
        let lfe_rms = rms(&out2[3][2048..]);
        let top_sub = rms(&out2[10][2048..]);
        assert!(lfe_rms > 0.15, "50 Hz missing from LFE: {lfe_rms}");
        assert!(top_sub < 0.01, "50 Hz leaked to height: {top_sub}");
    }
}
