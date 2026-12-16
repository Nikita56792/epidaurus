//! Dolby Vision Profile 5 (IPTPQc2) RPU reshaping & colour conversion via Metal.
//!
//! Parses FFmpeg's per-frame `AVDOVIMetadata` (polynomial/MMR reshaping curves,
//! `ycc_to_rgb_matrix`, `ycc_to_rgb_offset`, `rgb_to_lms_matrix`, and L6/source
//! luminance metadata), pre-multiplies the pure Hunt-Pointer-Estevez LMS →
//! BT.2020 linear RGB matrix with `rgb_to_lms_matrix`, and dispatches the Metal
//! compute shader in `metal/dovi_metal.mm` to produce a native 10-bit BT.2020
//! PQ (`x420`) `CVPixelBuffer`.

use std::ffi::c_void;

use realgame_ffmpeg::*;

use crate::cvutil::{ChromaLoc, Mastering, PixelBuf};

/// Pure Hunt-Pointer-Estevez LMS → BT.2020 linear RGB matrix (no crosstalk),
/// derived from ITU-R BT.2020 primaries (D65) and HPE D65-normalized XYZ→LMS.
/// Per `libavutil/dovi_meta.h`, `rgb_to_lms_matrix` removes IPTPQc2 crosstalk
/// and feeds directly into this matrix.
const HPE_LMS_TO_BT2020: [[f64; 3]; 3] = [
    [3.064_537_14, -2.166_088_04, 0.101_550_90],
    [-0.656_151_83, 1.785_588_77, -0.129_436_94],
    [0.017_361_19, -0.047_244_85, 1.029_883_66],
];

const PQ_M1: f64 = 2610.0 / 16384.0;
const PQ_M2: f64 = (2523.0 / 4096.0) * 128.0;
const PQ_C1: f64 = 3424.0 / 4096.0;
const PQ_C2: f64 = (2413.0 / 4096.0) * 32.0;
const PQ_C3: f64 = (2392.0 / 4096.0) * 32.0;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RpDoviCurve {
    pub num_pivots: u32,
    pub _pad0: [u32; 3],
    pub pivots: [f32; 12],
    pub method: [u32; 8],
    pub poly_coeffs: [[f32; 4]; 8],
    pub mmr_order: [u32; 8],
    pub mmr_constant: [f32; 8],
    pub mmr_coeffs: [[[f32; 8]; 3]; 8],
}

const _: () = assert!(std::mem::size_of::<RpDoviCurve>() == 1056);

impl Default for RpDoviCurve {
    fn default() -> Self {
        Self {
            num_pivots: 2,
            _pad0: [0; 3],
            pivots: [0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            method: [0; 8],
            poly_coeffs: [[0.0, 1.0, 0.0, 0.0]; 8],
            mmr_order: [1; 8],
            mmr_constant: [0.0; 8],
            mmr_coeffs: [[[0.0; 8]; 3]; 8],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RpDoviParams {
    pub width: u32,
    pub height: u32,
    pub chroma_width: u32,
    pub chroma_height: u32,
    pub in_scale: f32,
    pub chroma_loc: u32,
    pub _pad0: [u32; 2],
    pub nonlinear_offset: [f32; 4],
    pub nonlinear_mat: [f32; 12],
    pub lms_to_rgb_mat: [f32; 12],
    pub comp: [RpDoviCurve; 3],
}

const _: () = assert!(std::mem::size_of::<RpDoviParams>() == 3312);

impl Default for RpDoviParams {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            chroma_width: 0,
            chroma_height: 0,
            in_scale: 1.0,
            chroma_loc: 0,
            _pad0: [0; 2],
            nonlinear_offset: [0.0; 4],
            nonlinear_mat: [0.0; 12],
            lms_to_rgb_mat: [0.0; 12],
            comp: [RpDoviCurve::default(); 3],
        }
    }
}

extern "C" {
    fn rp_dovi_mtl_new() -> *mut c_void;
    fn rp_dovi_mtl_free(ctx: *mut c_void);
    fn rp_dovi_mtl_process(
        ctx: *mut c_void,
        src: PixelBuf,
        params: *const RpDoviParams,
    ) -> PixelBuf;
}

pub struct DoviProcessor {
    raw: *mut c_void,
}

unsafe impl Send for DoviProcessor {}

impl DoviProcessor {
    pub fn new() -> Option<Self> {
        let raw = unsafe { rp_dovi_mtl_new() };
        (!raw.is_null()).then_some(Self { raw })
    }

    pub fn process(&mut self, src: PixelBuf, params: &RpDoviParams) -> Option<PixelBuf> {
        let out = unsafe { rp_dovi_mtl_process(self.raw, src, params) };
        (!out.is_null()).then_some(out)
    }
}

impl Drop for DoviProcessor {
    fn drop(&mut self) {
        unsafe { rp_dovi_mtl_free(self.raw) };
    }
}

/// Convert a 12-bit Dolby Vision PQ value (`0..=4095`) to absolute luminance in cd/m².
pub fn pq12_to_nits(pq12: u16) -> f64 {
    let v = (pq12 as f64 / 4095.0).clamp(0.0, 1.0);
    let p = v.powf(1.0 / PQ_M2);
    let num = (p - PQ_C1).max(0.0);
    let den = (PQ_C2 - PQ_C3 * p).max(1e-9);
    (num / den).powf(1.0 / PQ_M1) * 10000.0
}

fn q2d(r: AVRational) -> f64 {
    if r.den == 0 {
        0.0
    } else {
        r.num as f64 / r.den as f64
    }
}

fn mat3_mul(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

/// Extracted HDR metadata from a Dolby Vision RPU for tagging the BT.2020 PQ output.
pub struct DoviHdrMeta {
    pub mastering: Option<Mastering>,
    pub cll: Option<(u32, u32)>,
}

/// Validate that `AVDOVIMetadata` sub-struct offsets lie within `size` bytes.
pub unsafe fn validate_meta(data: *const u8, size: usize) -> Option<&'static AVDOVIMetadata> {
    if data.is_null() || size < std::mem::size_of::<AVDOVIMetadata>() {
        return None;
    }
    let meta = &*(data as *const AVDOVIMetadata);
    let ok_h = meta.header_offset.checked_add(std::mem::size_of::<AVDOVIRpuDataHeader>())
        .is_some_and(|e| e <= size);
    let ok_m = meta.mapping_offset.checked_add(std::mem::size_of::<AVDOVIDataMapping>())
        .is_some_and(|e| e <= size);
    let ok_c = meta.color_offset.checked_add(std::mem::size_of::<AVDOVIColorMetadata>())
        .is_some_and(|e| e <= size);
    if ok_h && ok_m && ok_c {
        Some(meta)
    } else {
        None
    }
}

/// True when the frame's Dolby Vision RPU encodes an IPTPQc2 base layer
/// (Profile 5) that has no compatible HDR10/SDR/HLG base layer and must be
/// reshaped + converted to BT.2020 PQ.
pub unsafe fn needs_ipt_reshape(meta: &AVDOVIMetadata) -> bool {
    let base = meta as *const AVDOVIMetadata as *const u8;
    let header = &*(base.add(meta.header_offset) as *const AVDOVIRpuDataHeader);
    let mapping = &*(base.add(meta.mapping_offset) as *const AVDOVIDataMapping);
    let color = &*(base.add(meta.color_offset) as *const AVDOVIColorMetadata);
    // Profile 5 (IPTPQc2): disable_residual_flag == 1, mapping_color_space == 0,
    // signal_color_space == 2 (IPT), and non-zero ycc_to_rgb_matrix.
    // Profile 8.1 (HDR10), 8.2 (SDR), 8.4 (HLG) use signal_color_space == 0 (YCbCr)
    // and must NOT be routed through the IPTPQc2 shader.
    let has_matrix = color.ycc_to_rgb_matrix.iter().any(|r| r.num != 0 && r.den != 0);
    header.disable_residual_flag != 0
        && mapping.mapping_color_space == 0
        && color.signal_color_space == 2
        && has_matrix
}

/// Build Metal shader parameters and fallback HDR mastering/CLL tags from `AVDOVIMetadata`.
pub unsafe fn extract_params(
    meta: &AVDOVIMetadata,
    chroma: Option<ChromaLoc>,
) -> (RpDoviParams, DoviHdrMeta) {
    let base = meta as *const AVDOVIMetadata as *const u8;
    let header = &*(base.add(meta.header_offset) as *const AVDOVIRpuDataHeader);
    let mapping = &*(base.add(meta.mapping_offset) as *const AVDOVIDataMapping);
    let color = &*(base.add(meta.color_offset) as *const AVDOVIColorMetadata);

    let mut p = RpDoviParams::default();
    p.chroma_loc = match chroma {
        Some(ChromaLoc::Center) => 1,
        Some(ChromaLoc::TopLeft) => 2,
        _ => 0,
    };

    for i in 0..3 {
        p.nonlinear_offset[i] = q2d(color.ycc_to_rgb_offset[i]) as f32;
    }

    let mut rgb2lms = [[0.0f64; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            let idx = r * 3 + c;
            p.nonlinear_mat[r * 4 + c] = q2d(color.ycc_to_rgb_matrix[idx]) as f32;
            rgb2lms[r][c] = q2d(color.rgb_to_lms_matrix[idx]);
        }
    }
    let combined = mat3_mul(HPE_LMS_TO_BT2020, rgb2lms);
    for r in 0..3 {
        for c in 0..3 {
            p.lms_to_rgb_mat[r * 4 + c] = combined[r][c] as f32;
        }
    }

    let bl_depth = header.bl_bit_depth.clamp(8, 16);
    let pivot_scale = 1.0f64 / (((1u32 << bl_depth) - 1) as f64);
    let coef_scale = 1.0f64 / ((1u64 << header.coef_log2_denom.min(30)) as f64);

    for ch in 0..3 {
        let src = &mapping.curves[ch];
        let dst = &mut p.comp[ch];
        let np = (src.num_pivots as usize).clamp(2, 9);
        dst.num_pivots = np as u32;
        for i in 0..np {
            dst.pivots[i] = (src.pivots[i] as f64 * pivot_scale) as f32;
        }
        for i in 0..(np - 1) {
            if src.mapping_idc[i] == AVDOVIMappingMethod_AV_DOVI_MAPPING_MMR {
                dst.method[i] = 1;
                let ord = (src.mmr_order[i] as usize).clamp(1, 3);
                dst.mmr_order[i] = ord as u32;
                dst.mmr_constant[i] = (src.mmr_constant[i] as f64 * coef_scale) as f32;
                for j in 0..ord {
                    for k in 0..7 {
                        dst.mmr_coeffs[i][j][k] = (src.mmr_coef[i][j][k] as f64 * coef_scale) as f32;
                    }
                }
            } else {
                dst.method[i] = 0;
                let ord = src.poly_order[i].min(2) as usize;
                for k in 0..3 {
                    dst.poly_coeffs[i][k] = if k <= ord {
                        (src.poly_coef[i][k] as f64 * coef_scale) as f32
                    } else {
                        0.0
                    };
                }
            }
        }
    }

    // Synthesize mastering display & content light level from RPU L6 / color metadata
    // so macOS EDR tone-mapping knows the mastered peak luminance of Profile 5 streams.
    let mut max_lum = pq12_to_nits(color.source_max_pq);
    let mut min_lum = pq12_to_nits(color.source_min_pq);
    let mut cll = None;

    let l6 = av_dovi_find_level(meta, 6);
    if !l6.is_null() {
        let d = (*l6).__bindgen_anon_1.l6;
        if d.max_luminance > 0 {
            max_lum = d.max_luminance as f64;
        }
        if d.min_luminance > 0 {
            min_lum = d.min_luminance as f64 / 10000.0;
        }
        if d.max_cll > 0 || d.max_fall > 0 {
            cll = Some((d.max_cll as u32, d.max_fall as u32));
        }
    }

    let mastering = if max_lum >= 50.0 {
        // Default P3-D65 mastering display primaries (standard for Dolby Vision streaming)
        Some(Mastering {
            primaries: [(0.680, 0.320), (0.265, 0.690), (0.150, 0.060)],
            white: (0.3127, 0.3290),
            max_lum,
            min_lum: min_lum.min(max_lum * 0.1),
        })
    } else {
        None
    };

    (p, DoviHdrMeta { mastering, cll })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hpe_times_crosstalk_preserves_neutral_white() {
        // Real Dolby Vision Profile 5 rgb_to_lms_matrix (inverse 2% crosstalk)
        let rgb2lms = [
            [17081.0 / 16384.0, -349.0 / 16384.0, -349.0 / 16384.0],
            [-349.0 / 16384.0, 17081.0 / 16384.0, -349.0 / 16384.0],
            [-349.0 / 16384.0, -349.0 / 16384.0, 17081.0 / 16384.0],
        ];
        let m = mat3_mul(HPE_LMS_TO_BT2020, rgb2lms);
        for row in m {
            let sum: f64 = row.iter().sum();
            assert!((sum - 1.0).abs() < 1e-3, "row sum = {sum}");
        }
    }

    #[test]
    fn pq12_maps_standard_mastering_nits() {
        // 3079 / 4095 in PQ ≈ 1000 cd/m² (Netflix Dolby Vision standard mastering peak)
        let peak = pq12_to_nits(3079);
        assert!((peak - 1000.0).abs() < 15.0, "peak = {peak}");
        let black = pq12_to_nits(7);
        assert!(black < 0.01, "black = {black}");
    }
}
