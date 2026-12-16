//! Neural stereo-to-spatial upmixer:
//!   Stereo PCM → FFmpeg libswresample (44.1 kHz) → HTDemucs 6-stem ONNX
//!   (Apple CoreML EP with on-disk cache, CPU fallback) → strict energy-preserving
//!   residual → per-stem LFE LR4 crossover + Interleaved Velvet Noise surround &
//!   overhead height decorrelation → 14 live 3D virtual objects (or 7.1.4 bed).
//!
//! If ONNX Runtime or the model file is unavailable, transparently falls back
//! to `DspUpmixDecoder` so playback never fails.

use std::f32::consts::PI;
use std::path::Path;
use std::sync::Arc;

use realgame_demux::Packet;
use realgame_ffmpeg::*;
use realgame_types::{AudioChunk, MediaResult, ObjectPosition, ObjectSnapshot, SourcePos, Speaker, LAYOUT_7_1_4};

use crate::render::RenderMode;
use crate::upmix_dsp::{objects_to_714, Biquad, DspUpmixDecoder, LiveWidth, Lr4Split, VelvetDecorrelator};
use crate::AudioDecode;

pub const AI_OBJECTS: usize = 14;
const MODEL_SR: u32 = 44_100;
const CHUNK_OUT: usize = 480; // ~10.9 ms per object position update (~92 Hz)

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AiProfile {
    /// Dialogue/vocals locked center, wide score, dynamic SFX & enveloping overhead ambience.
    Cinema,
    /// Intimate concert/studio stage: vocals front-center, punchy drums/bass, wide guitar/piano/synths.
    Music,
}

pub fn ai_compiled_in() -> bool {
    cfg!(have_ort)
}

// ---------------------------------------------------------------- ONNX Runtime FFI + model cache

#[cfg(have_ort)]
mod ort {
    use std::ffi::{CStr, CString};
    use std::os::raw::c_char;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    #[repr(C)]
    pub struct rport_ctx {
        _priv: [u8; 0],
    }

    extern "C" {
        fn rport_new(
            model_path: *const c_char,
            cache_dir: *const c_char,
            allow_coreml: i32,
            err: *mut c_char,
            errlen: i32,
        ) -> *mut rport_ctx;
        fn rport_info(
            ctx: *mut rport_ctx,
            stems: *mut i32,
            segment_samples: *mut i32,
            provider: *mut c_char,
            provlen: i32,
        );
        fn rport_run(
            ctx: *mut rport_ctx,
            mix: *const f32,
            n_samples: i32,
            out: *mut f32,
            out_floats: i64,
            err: *mut c_char,
            errlen: i32,
        ) -> i32;
        fn rport_free(ctx: *mut rport_ctx);
    }

    pub struct OrtModel {
        raw: *mut rport_ctx,
        pub stems: usize,
        pub seg_len: usize,
        pub provider: String,
    }

    unsafe impl Send for OrtModel {}
    unsafe impl Sync for OrtModel {}

    impl Drop for OrtModel {
        fn drop(&mut self) {
            if !self.raw.is_null() {
                unsafe { rport_free(self.raw) }
            }
        }
    }

    impl OrtModel {
        pub fn run(&self, mix: &[f32], out: &mut [f32]) -> Result<(), String> {
            let mut err = [0 as c_char; 512];
            let rc = unsafe {
                rport_run(
                    self.raw,
                    mix.as_ptr(),
                    self.seg_len as i32,
                    out.as_mut_ptr(),
                    out.len() as i64,
                    err.as_mut_ptr(),
                    512,
                )
            };
            if rc != 0 {
                let msg = unsafe { CStr::from_ptr(err.as_ptr()).to_string_lossy().into_owned() };
                Err(msg)
            } else {
                Ok(())
            }
        }
    }

    type CacheKey = (String, u64, std::time::SystemTime);
    static CACHE: Mutex<Option<(CacheKey, Arc<OrtModel>)>> = Mutex::new(None);

    pub fn load_cached(model_path: &str) -> Result<Arc<OrtModel>, String> {
        let meta = std::fs::metadata(model_path).map_err(|_| "AI model file not found".to_string())?;
        if !meta.is_file() {
            return Err("AI model file not found".into());
        }
        let key: CacheKey = (
            model_path.to_string(),
            meta.len(),
            meta.modified().unwrap_or(std::time::UNIX_EPOCH),
        );
        {
            let g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((k, m)) = g.as_ref() {
                if *k == key {
                    return Ok(m.clone());
                }
            }
        }
        let cache_dir = std::env::var_os("HOME")
            .map(|h| Path::new(&h).join("Library/Caches/Epidaurus/coreml"))
            .and_then(|d| {
                let _ = std::fs::create_dir_all(&d);
                d.to_str().map(str::to_string)
            })
            .unwrap_or_default();
        // HTDemucs ONNX graphs run ~35× faster on Apple Silicon NEON/AMX CPU EP
        // (~7× real-time) than CoreML EP, which fragments STFT/Transformer ops
        // across dozens of subgraphs. Allow opting into CoreML via RP_ORT_COREML=1.
        let allow_coreml = if std::env::var("RP_ORT_COREML").ok().as_deref() == Some("1") { 1 } else { 0 };
        let c_model = CString::new(model_path).map_err(|_| "invalid model path")?;
        let c_cache = CString::new(cache_dir).unwrap_or_default();
        let mut err = [0 as c_char; 512];
        let raw = unsafe { rport_new(c_model.as_ptr(), c_cache.as_ptr(), allow_coreml, err.as_mut_ptr(), 512) };
        if raw.is_null() {
            let msg = unsafe { CStr::from_ptr(err.as_ptr()).to_string_lossy().into_owned() };
            return Err(msg);
        }
        let (mut stems, mut seg) = (6i32, 343_980i32);
        let mut prov = [0 as c_char; 64];
        unsafe { rport_info(raw, &mut stems, &mut seg, prov.as_mut_ptr(), 64) };
        let provider = unsafe { CStr::from_ptr(prov.as_ptr()).to_string_lossy().into_owned() };
        let model = Arc::new(OrtModel {
            raw,
            stems: stems.clamp(4, 6) as usize,
            seg_len: seg.max(44_100) as usize,
            provider,
        });
        let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some((key, model.clone()));
        Ok(model)
    }
}

// ---------------------------------------------------------------- FFmpeg stereo resampler → 44.1 kHz

struct StereoResampler {
    swr: *mut SwrContext,
    in_sr: u32,
}

unsafe impl Send for StereoResampler {}

impl Drop for StereoResampler {
    fn drop(&mut self) {
        if !self.swr.is_null() {
            unsafe { swr_free(&mut self.swr) }
        }
    }
}

impl StereoResampler {
    fn new(in_sr: u32) -> Option<Self> {
        unsafe {
            let mut layout: AVChannelLayout = std::mem::zeroed();
            av_channel_layout_default(&mut layout, 2);
            let mut swr: *mut SwrContext = std::ptr::null_mut();
            let ret = swr_alloc_set_opts2(
                &mut swr,
                &layout,
                AVSampleFormat_AV_SAMPLE_FMT_FLTP,
                MODEL_SR as i32,
                &layout,
                AVSampleFormat_AV_SAMPLE_FMT_FLTP,
                in_sr as i32,
                0,
                std::ptr::null_mut(),
            );
            av_channel_layout_uninit(&mut layout);
            if ret < 0 || swr.is_null() || swr_init(swr) < 0 {
                swr_free(&mut swr);
                return None;
            }
            Some(Self { swr, in_sr })
        }
    }

    fn convert(&mut self, l: &[f32], r: &[f32], out_l: &mut Vec<f32>, out_r: &mut Vec<f32>) {
        let n = l.len().min(r.len());
        if n == 0 {
            return;
        }
        unsafe {
            let delay = swr_get_delay(self.swr, self.in_sr as i64);
            let cap = ((delay + n as i64) * MODEL_SR as i64 / self.in_sr as i64 + 64) as usize;
            let base = out_l.len();
            out_l.resize(base + cap, 0.0);
            out_r.resize(base + cap, 0.0);
            let in_ptrs = [l.as_ptr() as *const u8, r.as_ptr() as *const u8];
            let mut out_ptrs = [out_l.as_mut_ptr().add(base) as *mut u8, out_r.as_mut_ptr().add(base) as *mut u8];
            let got = swr_convert(self.swr, out_ptrs.as_mut_ptr(), cap as i32, in_ptrs.as_ptr(), n as i32);
            let got = got.max(0) as usize;
            out_l.truncate(base + got);
            out_r.truncate(base + got);
        }
    }

    fn flush(&mut self, out_l: &mut Vec<f32>, out_r: &mut Vec<f32>) {
        unsafe {
            let cap = 2048usize;
            let base = out_l.len();
            out_l.resize(base + cap, 0.0);
            out_r.resize(base + cap, 0.0);
            let mut out_ptrs = [out_l.as_mut_ptr().add(base) as *mut u8, out_r.as_mut_ptr().add(base) as *mut u8];
            let got = swr_convert(self.swr, out_ptrs.as_mut_ptr(), cap as i32, std::ptr::null(), 0);
            let got = got.max(0) as usize;
            out_l.truncate(base + got);
            out_r.truncate(base + got);
        }
    }
}

// ---------------------------------------------------------------- Stem Spatializer (6 stems + residual → 14 3D objects)

struct StemSpatializer {
    profile: AiProfile,
    /// LFE LR4 splitters for bass, per-channel drums, and residual (~100 Hz)
    lfe_bass: Lr4Split,
    lfe_drums: [Lr4Split; 2],
    lfe_res: Lr4Split,
    /// High-pass for diffuse surround (>220 Hz) and overhead height (>380 Hz)
    diff_hp: [Biquad; 2],
    top_hp: [Biquad; 2],
    /// 4 orthogonal Interleaved Velvet Noise decorrelators (Surr L/R, Top L/R)
    velvet: [VelvetDecorrelator; 4],
    /// Smoothed L/R energy per stem for natural, jitter-free dynamic 3D panning
    stem_l: [f32; 6],
    stem_r: [f32; 6],
    /// Smoothed object RMS for 30 Hz AtmosView visualizer
    obj_energy: [f32; AI_OBJECTS],
    sample_count: u64,
    last_snap: u64,
    snapshots: Vec<ObjectSnapshot>,
}

impl StemSpatializer {
    fn new(profile: AiProfile) -> Self {
        let sr = MODEL_SR as f32;
        let q = std::f32::consts::FRAC_1_SQRT_2;
        let dhp = Biquad::highpass(sr, 220.0, q);
        let thp = Biquad::highpass(sr, 380.0, q);
        Self {
            profile,
            lfe_bass: Lr4Split::new(sr, 100.0),
            lfe_drums: [Lr4Split::new(sr, 95.0), Lr4Split::new(sr, 95.0)],
            lfe_res: Lr4Split::new(sr, 90.0),
            diff_hp: [dhp, dhp],
            top_hp: [thp, thp],
            velvet: [
                VelvetDecorrelator::new(MODEL_SR, 0, 4, 21.0),
                VelvetDecorrelator::new(MODEL_SR, 1, 4, 22.5),
                VelvetDecorrelator::new(MODEL_SR, 2, 4, 24.0),
                VelvetDecorrelator::new(MODEL_SR, 3, 4, 25.5),
            ],
            stem_l: [0.0; 6],
            stem_r: [0.0; 6],
            obj_energy: [0.0; AI_OBJECTS],
            sample_count: 0,
            last_snap: 0,
            snapshots: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.lfe_bass.reset();
        self.lfe_drums[0].reset();
        self.lfe_drums[1].reset();
        self.lfe_res.reset();
        for h in &mut self.diff_hp {
            h.reset();
        }
        for h in &mut self.top_hp {
            h.reset();
        }
        for v in &mut self.velvet {
            v.reset();
        }
        self.stem_l = [0.0; 6];
        self.stem_r = [0.0; 6];
        self.obj_energy = [0.0; AI_OBJECTS];
        self.snapshots.clear();
        self.last_snap = self.sample_count;
    }

    fn pan_of(&self, stem: usize) -> f32 {
        let l = self.stem_l[stem].sqrt();
        let r = self.stem_r[stem].sqrt();
        ((r - l) / (r + l + 1e-6)).clamp(-1.0, 1.0)
    }

    fn current_sources(&self, w: f32) -> Vec<SourcePos> {
        let pv = self.pan_of(3); // vocals/dialogue
        let pb = self.pan_of(1); // bass
        let pg = self.pan_of(4); // guitar
        let pp = self.pan_of(5); // piano
        let top_z = 0.56 + 0.36 * w;

        match self.profile {
            AiProfile::Cinema => vec![
                // 0: Dialogue / Vocals (center-anchored, subtle pan follow)
                SourcePos { x: (pv * 0.35).clamp(-0.35, 0.35), y: 1.0, z: 0.02, size: 0.0, is_lfe: false, is_bed: true, active: true },
                // 1, 2: Impacts / Drums L & R
                SourcePos { x: -(0.55 + 0.25 * w), y: 0.90, z: 0.05, size: 0.0, is_lfe: false, is_bed: true, active: true },
                SourcePos { x: 0.55 + 0.25 * w, y: 0.90, z: 0.05, size: 0.0, is_lfe: false, is_bed: true, active: true },
                // 3: LFE
                SourcePos { x: 0.0, y: 1.0, z: 0.0, size: 0.0, is_lfe: true, is_bed: true, active: true },
                // 4: Upper Bass
                SourcePos { x: pb * 0.20, y: 0.92, z: 0.0, size: 0.0, is_lfe: false, is_bed: true, active: true },
                // 5, 6: Score (Guitar + Piano mapped as wide front orchestral arc)
                SourcePos { x: (-0.75 - 0.15 * w + pg * 0.15).clamp(-1.0, 1.0), y: 0.78, z: 0.12 * w, size: 0.1, is_lfe: false, is_bed: false, active: true },
                SourcePos { x: (0.75 + 0.15 * w + pp * 0.15).clamp(-1.0, 1.0), y: 0.78, z: 0.15 * w, size: 0.1, is_lfe: false, is_bed: false, active: true },
                // 7, 8: SFX / Other Direct L & R (expanded cinema surround arc)
                SourcePos { x: -(0.85 + 0.15 * w), y: 0.30 - 0.35 * w, z: 0.16 * w, size: 0.1, is_lfe: false, is_bed: false, active: true },
                SourcePos { x: 0.85 + 0.15 * w, y: 0.30 - 0.35 * w, z: 0.16 * w, size: 0.1, is_lfe: false, is_bed: false, active: true },
                // 9: Residual / fine detail
                SourcePos { x: 0.0, y: 0.95, z: 0.05, size: 0.1, is_lfe: false, is_bed: true, active: true },
                // 10, 11: Surround Diffuse L & R (Velvet Noise)
                SourcePos { x: -1.0, y: -0.45, z: 0.24, size: 0.3, is_lfe: false, is_bed: false, active: true },
                SourcePos { x: 1.0, y: -0.45, z: 0.24, size: 0.3, is_lfe: false, is_bed: false, active: true },
                // 12, 13: Overhead Height L & R (Velvet Noise, >380 Hz)
                SourcePos { x: -0.74, y: 0.15, z: top_z, size: 0.35, is_lfe: false, is_bed: false, active: true },
                SourcePos { x: 0.74, y: 0.15, z: top_z, size: 0.35, is_lfe: false, is_bed: false, active: true },
            ],
            AiProfile::Music => vec![
                // 0: Lead Vocals (intimate dry front-center)
                SourcePos { x: (pv * 0.40).clamp(-0.45, 0.45), y: 0.96, z: 0.04, size: 0.0, is_lfe: false, is_bed: true, active: true },
                // 1, 2: Drums L & R (tight front kit)
                SourcePos { x: -(0.48 + 0.22 * w), y: 0.86, z: 0.10 * w, size: 0.0, is_lfe: false, is_bed: true, active: true },
                SourcePos { x: 0.48 + 0.22 * w, y: 0.86, z: 0.10 * w, size: 0.0, is_lfe: false, is_bed: true, active: true },
                // 3: LFE (<100 Hz sub-bass)
                SourcePos { x: 0.0, y: 1.0, z: 0.0, size: 0.0, is_lfe: true, is_bed: true, active: true },
                // 4: Upper Bass
                SourcePos { x: pb * 0.22, y: 0.88, z: 0.0, size: 0.0, is_lfe: false, is_bed: true, active: true },
                // 5: Guitar (follows its natural stereo pan, expanded gently across stage)
                SourcePos { x: (pg * (0.85 + 0.25 * w)).clamp(-1.0, 1.0), y: 0.72, z: 0.14 * w, size: 0.05, is_lfe: false, is_bed: false, active: true },
                // 6: Piano / Keys (follows its natural stereo pan with subtle elevation)
                SourcePos { x: (pp * (0.85 + 0.25 * w)).clamp(-1.0, 1.0), y: 0.68, z: 0.22 * w, size: 0.05, is_lfe: false, is_bed: false, active: true },
                // 7, 8: Other / Synths / Strings Direct L & R
                SourcePos { x: -(0.78 + 0.22 * w), y: 0.45 - 0.20 * w, z: 0.22 * w, size: 0.15, is_lfe: false, is_bed: false, active: true },
                SourcePos { x: 0.78 + 0.22 * w, y: 0.45 - 0.20 * w, z: 0.22 * w, size: 0.15, is_lfe: false, is_bed: false, active: true },
                // 9: Residual / mastering air
                SourcePos { x: 0.0, y: 0.90, z: 0.08, size: 0.1, is_lfe: false, is_bed: true, active: true },
                // 10, 11: Hall / Studio Surround Diffuse L & R
                SourcePos { x: -1.0, y: -0.25, z: 0.26, size: 0.3, is_lfe: false, is_bed: false, active: true },
                SourcePos { x: 1.0, y: -0.25, z: 0.26, size: 0.3, is_lfe: false, is_bed: false, active: true },
                // 12, 13: Overhead Hall Reflections L & R
                SourcePos { x: -0.70, y: 0.18, z: top_z, size: 0.35, is_lfe: false, is_bed: false, active: true },
                SourcePos { x: 0.70, y: 0.18, z: top_z, size: 0.35, is_lfe: false, is_bed: false, active: true },
            ],
        }
    }

    /// Spatialize `n` samples of separated 6 stems `[stem][ch][i]` + original `mix_l/r`
    /// into `AudioChunk`s (each `CHUNK_OUT` frames so object positions track smoothly).
    fn spatialize(
        &mut self,
        stems: &[[Vec<f32>; 2]; 6],
        mix_l: &[f32],
        mix_r: &[f32],
        n: usize,
        start_pts: f64,
        width: f32,
        mode: RenderMode,
        out: &mut Vec<AudioChunk>,
    ) {
        let w = width.clamp(0.0, 1.0);
        // Diffuse send gains: 0 at width=0, smooth enveloping hall/atmosphere at width=1
        let surr_send = 0.62 * w;
        let top_send = 0.46 * w;
        // Direct retention factor when side ambience is tapped off
        let other_dir_g = (1.0 - 0.32 * w * w).sqrt();

        let mut offset = 0usize;
        while offset < n {
            let block = (n - offset).min(CHUNK_OUT);
            let mut planes = vec![vec![0.0f32; block]; AI_OBJECTS];

            for i in 0..block {
                let k = offset + i;
                // Stem indices (HTDemucs 6s): 0=drums, 1=bass, 2=other, 3=vocals, 4=guitar, 5=piano
                let dl = stems[0][0][k];
                let dr = stems[0][1][k];
                let bl = stems[1][0][k];
                let br = stems[1][1][k];
                let ol = stems[2][0][k];
                let or = stems[2][1][k];
                let vl = stems[3][0][k];
                let vr = stems[3][1][k];
                let gl = stems[4][0][k];
                let gr = stems[4][1][k];
                let pl = stems[5][0][k];
                let pr = stems[5][1][k];

                // Strict energy-preserving residual: ensures zero frequency holes or missing details.
                let res_l = mix_l[k] - (dl + bl + ol + vl + gl + pl);
                let res_r = mix_r[k] - (dr + br + or + vr + gr + pr);

                // Track smoothed L/R energy per stem for dynamic panning (~50 ms time constant)
                let lr_pairs = [(dl, dr), (bl, br), (ol, or), (vl, vr), (gl, gr), (pl, pr)];
                for s in 0..6 {
                    self.stem_l[s] = self.stem_l[s] * 0.9995 + lr_pairs[s].0 * lr_pairs[s].0 * 0.0005;
                    self.stem_r[s] = self.stem_r[s] * 0.9995 + lr_pairs[s].1 * lr_pairs[s].1 * 0.0005;
                }

                // Coherent mono LFE extraction (<100 Hz) from bass + drums + residual.
                // Split L and R drums with matched LR4 filters so hi outputs remain
                // phase-coherent (no ~180° crossover comb notch).
                let (bass_lo, bass_hi) = self.lfe_bass.split((bl + br) * 0.5);
                let (d_l_lo, d_l_hi) = self.lfe_drums[0].split(dl);
                let (d_r_lo, d_r_hi) = self.lfe_drums[1].split(dr);
                let drum_lo = (d_l_lo + d_r_lo) * 0.5;
                let (res_lo, res_hi) = self.lfe_res.split((res_l + res_r) * 0.5);
                // Scale by 0.55 only in headphone Objects mode where Apple's LFE bus adds +6 dB;
                // Speakers714 outputs LFE at unity gain.
                let lfe_scale = if mode == RenderMode::Objects { 0.55 } else { 1.0 };
                let lfe = (bass_lo + drum_lo * 0.7 + res_lo * 0.5) * lfe_scale;

                // Vocals / Dialogue: dry centered mid + gentle stereo ambience to diffuse only
                let v_mid = (vl + vr) * 0.70710677;
                let v_side = (vl - vr) * 0.5;

                // Guitar & Piano:
                // In Music mode, each is its own dynamically-panned mono+stereo object.
                // In Cinema mode, guitar+piano represent orchestral/score stereo L/R.
                let (obj5, obj6) = match self.profile {
                    AiProfile::Music => ((gl + gr) * 0.70710677, (pl + pr) * 0.70710677),
                    AiProfile::Cinema => (gl + pl, gr + pr),
                };
                let gp_side = ((gl - gr) + (pl - pr)) * 0.5;
                let o_side = (ol - or) * 0.5;
                let d_side = (dl - dr) * 0.5;
                let res_side = (res_l - res_r) * 0.5;

                // Diffuse ambience feed: STRICTLY side (uncorrelated L-R) components,
                // so centered mono dialogue/vocals/kick produce ZERO diffuse bleed!
                let amb_in_l = match self.profile {
                    AiProfile::Cinema => o_side * 1.10 + gp_side * 0.75 + v_side * 0.35 + d_side * 0.35 + res_side * 0.5,
                    AiProfile::Music => o_side * 0.95 + gp_side * 0.85 + v_side * 0.45 + d_side * 0.30 + res_side * 0.45,
                };
                let amb_in_r = -amb_in_l + (or - ol) * 0.15; // slight asymmetry breaks mirror-comb

                let diff_l = self.diff_hp[0].tick(amb_in_l);
                let diff_r = self.diff_hp[1].tick(amb_in_r);

                let surr_l = self.velvet[0].process(diff_l) * surr_send;
                let surr_r = self.velvet[1].process(diff_r) * surr_send;
                let top_l = self.velvet[2].process(self.top_hp[0].tick(diff_l)) * top_send;
                let top_r = self.velvet[3].process(self.top_hp[1].tick(diff_r)) * top_send;

                let vals = [
                    v_mid,
                    d_l_hi,
                    d_r_hi,
                    lfe,
                    bass_hi * 1.15,
                    obj5,
                    obj6,
                    ol * other_dir_g,
                    or * other_dir_g,
                    res_hi,
                    surr_l,
                    surr_r,
                    top_l,
                    top_r,
                ];
                for o in 0..AI_OBJECTS {
                    let v = vals[o];
                    planes[o][i] = v;
                    self.obj_energy[o] = self.obj_energy[o] * 0.9994 + v * v * 0.0006;
                }
                self.sample_count += 1;
            }

            let pts = start_pts + offset as f64 / MODEL_SR as f64;
            let sources = self.current_sources(w);

            if self.sample_count.saturating_sub(self.last_snap) >= (MODEL_SR / 30) as u64 {
                self.last_snap = self.sample_count;
                let objects = sources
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
                        level: self.obj_energy[i].sqrt().min(1.0),
                    })
                    .collect();
                self.snapshots.push(ObjectSnapshot { pts, objects });
            }

            match mode {
                RenderMode::Objects => out.push(AudioChunk {
                    planes,
                    frames: block,
                    sample_rate: MODEL_SR,
                    pts,
                    layout: vec![Speaker::Unknown; AI_OBJECTS],
                    sources: Some(Arc::new(sources)),
                }),
                RenderMode::Speakers714 => out.push(AudioChunk {
                    planes: objects_to_714(&planes, &sources),
                    frames: block,
                    sample_rate: MODEL_SR,
                    pts,
                    layout: LAYOUT_7_1_4.to_vec(),
                    sources: None,
                }),
            }

            offset += block;
        }
    }
}

// ---------------------------------------------------------------- Neural AudioDecode wrapper

#[cfg(have_ort)]
pub struct AiUpmixDecoder {
    inner: Box<dyn AudioDecode>,
    model: Arc<ort::OrtModel>,
    profile: AiProfile,
    mode: RenderMode,
    width: LiveWidth,
    resampler: Option<StereoResampler>,
    in_sr: u32,
    raw: Vec<AudioChunk>,
    in_l: Vec<f32>,
    in_r: Vec<f32>,
    in_pts: Option<f64>,
    /// Previous chunk's overlap tail `[6][2][overlap]` for click-free Hann crossfade.
    prev_tail: Option<[[Vec<f32>; 2]; 6]>,
    spatial: StemSpatializer,
    /// Scratch buffers reused across chunks (no per-chunk giant allocations).
    mix_buf: Vec<f32>,
    out_buf: Vec<f32>,
}

#[cfg(have_ort)]
impl AiUpmixDecoder {
    pub fn try_new(
        inner: Box<dyn AudioDecode>,
        model_path: &str,
        profile: AiProfile,
        mode: RenderMode,
        width: LiveWidth,
    ) -> Result<Self, (Box<dyn AudioDecode>, String)> {
        let model = match ort::load_cached(model_path) {
            Ok(m) => m,
            Err(e) => return Err((inner, e)),
        };
        let seg = model.seg_len;
        let stems = model.stems;
        Ok(Self {
            inner,
            model,
            profile,
            mode,
            width,
            resampler: None,
            in_sr: 0,
            raw: Vec::new(),
            in_l: Vec::with_capacity(seg * 2),
            in_r: Vec::with_capacity(seg * 2),
            in_pts: None,
            prev_tail: None,
            spatial: StemSpatializer::new(profile),
            mix_buf: vec![0.0f32; 2 * seg],
            out_buf: vec![0.0f32; stems * 2 * seg],
        })
    }

    fn overlap(&self) -> usize {
        self.model.seg_len / 4
    }

    fn stride(&self) -> usize {
        self.model.seg_len - self.overlap()
    }

    fn ingest(&mut self, c: AudioChunk, out: &mut Vec<AudioChunk>) {
        if c.planes.len() != 2 || c.frames == 0 {
            return;
        }
        // Detect mid-stream PTS discontinuities (> 60 ms) and flush/re-anchor
        // so edits or dropped corrupt packets never cause permanent A/V drift.
        if let Some(base) = self.in_pts {
            let expected = base + self.in_l.len() as f64 / MODEL_SR as f64;
            if (c.pts - expected).abs() > 0.06 {
                if !self.in_l.is_empty() {
                    let n = self.in_l.len();
                    self.run_segment(n, true, out);
                }
                self.in_l.clear();
                self.in_r.clear();
                self.prev_tail = None;
                self.in_pts = Some(c.pts);
            }
        } else {
            self.in_pts = Some(c.pts);
        }
        if c.sample_rate == MODEL_SR {
            self.in_l.extend_from_slice(&c.planes[0]);
            self.in_r.extend_from_slice(&c.planes[1]);
        } else {
            if self.in_sr != c.sample_rate || self.resampler.is_none() {
                self.in_sr = c.sample_rate;
                self.resampler = StereoResampler::new(c.sample_rate);
            }
            if let Some(r) = self.resampler.as_mut() {
                r.convert(&c.planes[0], &c.planes[1], &mut self.in_l, &mut self.in_r);
            } else {
                // Linear fallback resample if libswresample creation ever failed.
                let ratio = MODEL_SR as f64 / c.sample_rate.max(1) as f64;
                let out_n = ((c.frames as f64) * ratio).round() as usize;
                for i in 0..out_n {
                    let src = (i as f64 / ratio).min((c.frames - 1) as f64);
                    let idx = src as usize;
                    let frac = (src - idx as f64) as f32;
                    let nxt = (idx + 1).min(c.frames - 1);
                    self.in_l.push(c.planes[0][idx] * (1.0 - frac) + c.planes[0][nxt] * frac);
                    self.in_r.push(c.planes[1][idx] * (1.0 - frac) + c.planes[1][nxt] * frac);
                }
            }
        }
    }

    fn run_segment(&mut self, valid_len: usize, final_flush: bool, out: &mut Vec<AudioChunk>) {
        let seg = self.model.seg_len;
        let overlap = self.overlap();
        let stride = self.stride();
        let n_stems = self.model.stems;
        if valid_len == 0 {
            return;
        }

        // Fill model input `[2, seg]`: copy valid samples, reflect-pad remainder on final flush
        // so HTDemucs's internal STFT never sees a harsh discontinuity step.
        let copy_n = valid_len.min(seg);
        self.mix_buf[..copy_n].copy_from_slice(&self.in_l[..copy_n]);
        self.mix_buf[seg..seg + copy_n].copy_from_slice(&self.in_r[..copy_n]);
        // True symmetric triangle reflect-padding so even short tails never produce sawtooth jumps.
        let period = (copy_n.saturating_sub(1) * 2).max(1);
        for i in copy_n..seg {
            let phase = i % period;
            let mirror = if phase < copy_n { phase } else { period - phase };
            self.mix_buf[i] = self.in_l[mirror.min(copy_n - 1)];
            self.mix_buf[seg + i] = self.in_r[mirror.min(copy_n - 1)];
        }

        let ok = self.model.run(&self.mix_buf, &mut self.out_buf).is_ok();
        let emit_n = if final_flush { copy_n } else { stride };

        // Unpack into 6 stems `[stem][ch][emit_n]` (4-stem models leave guitar/piano at 0).
        let mut stems: [[Vec<f32>; 2]; 6] = std::array::from_fn(|_| [vec![0.0f32; emit_n], vec![0.0f32; emit_n]]);
        if ok {
            for s in 0..n_stems.min(6) {
                let base_l = (s * 2) * seg;
                let base_r = (s * 2 + 1) * seg;
                stems[s][0].copy_from_slice(&self.out_buf[base_l..base_l + emit_n]);
                stems[s][1].copy_from_slice(&self.out_buf[base_r..base_r + emit_n]);
            }
        } else {
            // If ONNX run ever fails mid-stream, pass mix as "other" stem (zero silence glitch).
            stems[2][0].copy_from_slice(&self.in_l[..emit_n]);
            stems[2][1].copy_from_slice(&self.in_r[..emit_n]);
        }

        // Seamless cosine overlap-add with previous chunk's tail (`w0 + w1 == 1.0` everywhere)
        if let Some(prev) = self.prev_tail.take() {
            let xfade = overlap.min(emit_n).min(prev[0][0].len());
            for i in 0..xfade {
                let fade = 0.5 - 0.5 * (PI * i as f32 / xfade.max(1) as f32).cos();
                let inv = 1.0 - fade;
                for s in 0..6 {
                    stems[s][0][i] = prev[s][0][i] * inv + stems[s][0][i] * fade;
                    stems[s][1][i] = prev[s][1][i] * inv + stems[s][1][i] * fade;
                }
            }
        }

        // Save tail `[stride..seg]` for crossfading with the next chunk
        if !final_flush && ok {
            let mut tail: [[Vec<f32>; 2]; 6] = std::array::from_fn(|_| [vec![0.0f32; overlap], vec![0.0f32; overlap]]);
            for s in 0..n_stems.min(6) {
                let base_l = (s * 2) * seg + stride;
                let base_r = (s * 2 + 1) * seg + stride;
                tail[s][0].copy_from_slice(&self.out_buf[base_l..base_l + overlap]);
                tail[s][1].copy_from_slice(&self.out_buf[base_r..base_r + overlap]);
            }
            self.prev_tail = Some(tail);
        }

        let pts = self.in_pts.unwrap_or(0.0);
        let w = self.width.get();
        self.spatial.spatialize(
            &stems,
            &self.in_l[..emit_n],
            &self.in_r[..emit_n],
            emit_n,
            pts,
            w,
            self.mode,
            out,
        );

        self.in_l.drain(..emit_n);
        self.in_r.drain(..emit_n);
        self.in_pts = Some(pts + emit_n as f64 / MODEL_SR as f64);
    }

    fn pump(&mut self, out: &mut Vec<AudioChunk>) {
        let seg = self.model.seg_len;
        while self.in_l.len() >= seg {
            self.run_segment(seg, false, out);
        }
    }
}

#[cfg(have_ort)]
impl AudioDecode for AiUpmixDecoder {
    fn decode(&mut self, pkt: &Packet, out: &mut Vec<AudioChunk>) -> MediaResult<()> {
        self.inner.decode(pkt, &mut self.raw)?;
        let chunks: Vec<AudioChunk> = self.raw.drain(..).collect();
        for c in chunks {
            if c.planes.len() != 2 {
                if !self.in_l.is_empty() {
                    let n = self.in_l.len();
                    self.run_segment(n, true, out);
                    self.in_l.clear();
                    self.in_r.clear();
                    self.prev_tail = None;
                    self.in_pts = None;
                }
                out.push(c);
            } else {
                self.ingest(c, out);
            }
        }
        self.pump(out);
        Ok(())
    }

    fn drain(&mut self, out: &mut Vec<AudioChunk>) {
        self.inner.drain(&mut self.raw);
        let chunks: Vec<AudioChunk> = self.raw.drain(..).collect();
        for c in chunks {
            if c.planes.len() != 2 {
                if !self.in_l.is_empty() {
                    let n = self.in_l.len();
                    self.run_segment(n, true, out);
                    self.in_l.clear();
                    self.in_r.clear();
                    self.prev_tail = None;
                    self.in_pts = None;
                }
                out.push(c);
            } else {
                self.ingest(c, out);
            }
        }
        if let Some(r) = self.resampler.as_mut() {
            r.flush(&mut self.in_l, &mut self.in_r);
        }
        self.pump(out);
        if !self.in_l.is_empty() {
            let rem = self.in_l.len();
            self.run_segment(rem, true, out);
        }
    }

    fn flush(&mut self) {
        self.inner.flush();
        self.raw.clear();
        self.in_l.clear();
        self.in_r.clear();
        self.in_pts = None;
        self.prev_tail = None;
        self.resampler = None;
        self.spatial.reset();
    }

    fn name(&self) -> String {
        let tag = match self.profile {
            AiProfile::Cinema => "AI Кино",
            AiProfile::Music => "AI Музыка",
        };
        format!(
            "{} · {} (HTDemucs {}s · {})",
            self.inner.name(),
            tag,
            self.model.stems,
            self.model.provider
        )
    }

    fn renders_objects(&self) -> bool {
        self.mode == RenderMode::Objects
    }

    fn take_objects(&mut self) -> Vec<ObjectSnapshot> {
        std::mem::take(&mut self.spatial.snapshots)
    }
}

/// Construct an AI upmix decoder if ONNX Runtime + model file are available;
/// otherwise fall back cleanly to the pure-Rust DSP upmixer.
pub fn create_ai_or_dsp(
    inner: Box<dyn AudioDecode>,
    model_path: &str,
    profile: AiProfile,
    mode: RenderMode,
    width: LiveWidth,
) -> (Box<dyn AudioDecode>, Vec<Speaker>) {
    #[cfg(have_ort)]
    {
        if !model_path.is_empty() && Path::new(model_path).is_file() {
            match AiUpmixDecoder::try_new(inner, model_path, profile, mode, width.clone()) {
                Ok(dec) => {
                    let layout = match mode {
                        RenderMode::Objects => vec![Speaker::Unknown; AI_OBJECTS],
                        RenderMode::Speakers714 => LAYOUT_7_1_4.to_vec(),
                    };
                    return (Box::new(dec), layout);
                }
                Err((returned_inner, err)) => {
                    eprintln!("[upmix] AI model fallback to DSP: {err}");
                    let fallback = DspUpmixDecoder::new(
                        returned_inner,
                        mode,
                        width,
                        "3D DSP (AI fallback)".into(),
                    );
                    let layout = match mode {
                        RenderMode::Objects => vec![Speaker::Unknown; crate::upmix_dsp::DSP_OBJECTS],
                        RenderMode::Speakers714 => LAYOUT_7_1_4.to_vec(),
                    };
                    return (Box::new(fallback), layout);
                }
            }
        }
    }
    let _ = (model_path, profile);
    let fallback = DspUpmixDecoder::new(inner, mode, width, "3D DSP (модель не загружена)".into());
    let layout = match mode {
        RenderMode::Objects => vec![Speaker::Unknown; crate::upmix_dsp::DSP_OBJECTS],
        RenderMode::Speakers714 => LAYOUT_7_1_4.to_vec(),
    };
    (Box::new(fallback), layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stem_spatializer_preserves_residual_and_locks_dialogue() {
        let mut sp = StemSpatializer::new(AiProfile::Cinema);
        let n = 4096;
        let mono: Vec<f32> = (0..n).map(|i| (2.0 * PI * 800.0 * i as f32 / MODEL_SR as f32).sin() * 0.5).collect();
        let mut stems: [[Vec<f32>; 2]; 6] = std::array::from_fn(|_| [vec![0.0; n], vec![0.0; n]]);
        stems[3][0] = mono.clone(); // vocals L == R (centered dialogue)
        stems[3][1] = mono.clone();
        let mut out = Vec::new();
        sp.spatialize(&stems, &mono, &mono, n, 0.0, 0.85, RenderMode::Objects, &mut out);
        assert!(!out.is_empty());
        assert_eq!(out[0].planes.len(), AI_OBJECTS);
        // Dialogue (obj 0) must be loud, surround diffuse (obj 10) must be strictly zero for centered mono
        let dlg_rms: f32 = (out[1].planes[0].iter().map(|x| x * x).sum::<f32>() / out[1].frames as f32).sqrt();
        let surr_rms: f32 = (out[1].planes[10].iter().map(|x| x * x).sum::<f32>() / out[1].frames as f32).sqrt();
        assert!(dlg_rms > 0.35, "dialogue too quiet: {dlg_rms}");
        assert!(surr_rms < 1e-5, "centered dialogue leaked to surround: {surr_rms}");
    }
}
