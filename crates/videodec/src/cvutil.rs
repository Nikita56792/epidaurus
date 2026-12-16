//! CoreVideo helpers: colour attachments and pixel buffer pools.

use core_foundation::base::TCFType;
use core_foundation::data::CFData;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use std::ffi::c_void;
use std::ptr;

pub type CFStringRef = *const c_void;
pub type PixelBuf = *mut c_void;

/// kCVAttachmentMode_ShouldPropagate: only propagatable attachments end up in
/// the CMFormatDescription that the display layer reads colour info from.
const PROPAGATE: u32 = 1;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub fn CFRetain(cf: *const c_void) -> *const c_void;
    pub fn CFRelease(cf: *const c_void);
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVImageBufferColorPrimariesKey: CFStringRef;
    static kCVImageBufferTransferFunctionKey: CFStringRef;
    static kCVImageBufferYCbCrMatrixKey: CFStringRef;
    static kCVImageBufferChromaLocationTopFieldKey: CFStringRef;
    static kCVImageBufferChromaLocationBottomFieldKey: CFStringRef;
    static kCVImageBufferMasteringDisplayColorVolumeKey: CFStringRef;
    static kCVImageBufferContentLightLevelInfoKey: CFStringRef;
    static kCVImageBufferPixelAspectRatioKey: CFStringRef;
    static kCVImageBufferPixelAspectRatioHorizontalSpacingKey: CFStringRef;
    static kCVImageBufferPixelAspectRatioVerticalSpacingKey: CFStringRef;

    static kCVImageBufferColorPrimaries_ITU_R_709_2: CFStringRef;
    static kCVImageBufferColorPrimaries_EBU_3213: CFStringRef;
    static kCVImageBufferColorPrimaries_SMPTE_C: CFStringRef;
    static kCVImageBufferColorPrimaries_ITU_R_2020: CFStringRef;
    static kCVImageBufferColorPrimaries_P3_D65: CFStringRef;
    static kCVImageBufferColorPrimaries_DCI_P3: CFStringRef;

    static kCVImageBufferTransferFunction_ITU_R_709_2: CFStringRef;
    static kCVImageBufferTransferFunction_ITU_R_2020: CFStringRef;
    static kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ: CFStringRef;
    static kCVImageBufferTransferFunction_ITU_R_2100_HLG: CFStringRef;
    static kCVImageBufferTransferFunction_sRGB: CFStringRef;
    static kCVImageBufferTransferFunction_Linear: CFStringRef;
    static kCVImageBufferTransferFunction_SMPTE_240M_1995: CFStringRef;

    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_601_4: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_2020: CFStringRef;
    static kCVImageBufferYCbCrMatrix_SMPTE_240M_1995: CFStringRef;

    static kCVImageBufferChromaLocation_Left: CFStringRef;
    static kCVImageBufferChromaLocation_Center: CFStringRef;
    static kCVImageBufferChromaLocation_TopLeft: CFStringRef;

    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVPixelBufferWidthKey: CFStringRef;
    static kCVPixelBufferHeightKey: CFStringRef;
    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    static kCVPixelBufferMetalCompatibilityKey: CFStringRef;

    fn CVBufferSetAttachment(
        buffer: *mut c_void,
        key: CFStringRef,
        value: *const c_void,
        mode: u32,
    );
    fn CVBufferRemoveAttachment(buffer: *mut c_void, key: CFStringRef);
    fn CVPixelBufferPoolCreate(
        allocator: *const c_void,
        pool_attrs: *const c_void,
        pb_attrs: *const c_void,
        out: *mut *mut c_void,
    ) -> i32;
    fn CVPixelBufferPoolCreatePixelBuffer(
        allocator: *const c_void,
        pool: *mut c_void,
        out: *mut PixelBuf,
    ) -> i32;
    fn CVPixelBufferPoolRelease(pool: *mut c_void);
    pub fn CVPixelBufferLockBaseAddress(pb: PixelBuf, flags: u64) -> i32;
    pub fn CVPixelBufferUnlockBaseAddress(pb: PixelBuf, flags: u64) -> i32;
    pub fn CVPixelBufferGetBaseAddressOfPlane(pb: PixelBuf, plane: usize) -> *mut c_void;
    pub fn CVPixelBufferGetBytesPerRowOfPlane(pb: PixelBuf, plane: usize) -> usize;
    pub fn CVPixelBufferGetBaseAddress(pb: PixelBuf) -> *mut c_void;
    pub fn CVPixelBufferGetBytesPerRow(pb: PixelBuf) -> usize;
    pub fn CVPixelBufferGetPixelFormatType(pb: PixelBuf) -> u32;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    fn VTIsHardwareDecodeSupported(codec_type: u32) -> u8;
}

pub const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

pub fn hw_decode_supported(codec_fourcc: u32) -> bool {
    unsafe { VTIsHardwareDecodeSupported(codec_fourcc) != 0 }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Primaries {
    Bt709,
    Bt601_625,
    Bt601_525,
    Bt2020,
    P3D65,
    DciP3,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transfer {
    Bt709,
    Bt2020,
    Pq,
    Hlg,
    Srgb,
    Linear,
    Smpte240,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Matrix {
    Bt709,
    Bt601,
    Bt2020,
    Smpte240,
    Rgb,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChromaLoc {
    Left,
    Center,
    TopLeft,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Mastering {
    /// (x, y) chromaticities for R, G, B.
    pub primaries: [(f64, f64); 3],
    pub white: (f64, f64),
    pub max_lum: f64,
    pub min_lum: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct ColorTags {
    pub primaries: Primaries,
    pub transfer: Transfer,
    pub matrix: Matrix,
    pub chroma: Option<ChromaLoc>,
    pub mastering: Option<Mastering>,
    pub cll: Option<(u32, u32)>,
}

fn s(v: CFStringRef) -> *const c_void {
    v
}

/// Write colour attachments onto a pixel buffer (propagating, so the format
/// description created from it carries them to the renderer).
pub fn apply_color(pb: PixelBuf, c: &ColorTags) {
    unsafe {
        let prim = match c.primaries {
            Primaries::Bt709 => kCVImageBufferColorPrimaries_ITU_R_709_2,
            Primaries::Bt601_625 => kCVImageBufferColorPrimaries_EBU_3213,
            Primaries::Bt601_525 => kCVImageBufferColorPrimaries_SMPTE_C,
            Primaries::Bt2020 => kCVImageBufferColorPrimaries_ITU_R_2020,
            Primaries::P3D65 => kCVImageBufferColorPrimaries_P3_D65,
            Primaries::DciP3 => kCVImageBufferColorPrimaries_DCI_P3,
        };
        let trc = match c.transfer {
            Transfer::Bt709 => kCVImageBufferTransferFunction_ITU_R_709_2,
            Transfer::Bt2020 => kCVImageBufferTransferFunction_ITU_R_2020,
            Transfer::Pq => kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ,
            Transfer::Hlg => kCVImageBufferTransferFunction_ITU_R_2100_HLG,
            Transfer::Srgb => kCVImageBufferTransferFunction_sRGB,
            Transfer::Linear => kCVImageBufferTransferFunction_Linear,
            Transfer::Smpte240 => kCVImageBufferTransferFunction_SMPTE_240M_1995,
        };
        CVBufferSetAttachment(pb, kCVImageBufferColorPrimariesKey, s(prim), PROPAGATE);
        CVBufferSetAttachment(pb, kCVImageBufferTransferFunctionKey, s(trc), PROPAGATE);
        let mat = match c.matrix {
            Matrix::Bt709 => Some(kCVImageBufferYCbCrMatrix_ITU_R_709_2),
            Matrix::Bt601 => Some(kCVImageBufferYCbCrMatrix_ITU_R_601_4),
            Matrix::Bt2020 => Some(kCVImageBufferYCbCrMatrix_ITU_R_2020),
            Matrix::Smpte240 => Some(kCVImageBufferYCbCrMatrix_SMPTE_240M_1995),
            Matrix::Rgb => None,
        };
        match mat {
            Some(m) => CVBufferSetAttachment(pb, kCVImageBufferYCbCrMatrixKey, s(m), PROPAGATE),
            None => CVBufferRemoveAttachment(pb, kCVImageBufferYCbCrMatrixKey),
        }
        if let Some(loc) = c.chroma {
            let v = match loc {
                ChromaLoc::Left => kCVImageBufferChromaLocation_Left,
                ChromaLoc::Center => kCVImageBufferChromaLocation_Center,
                ChromaLoc::TopLeft => kCVImageBufferChromaLocation_TopLeft,
            };
            CVBufferSetAttachment(pb, kCVImageBufferChromaLocationTopFieldKey, s(v), PROPAGATE);
            CVBufferSetAttachment(
                pb,
                kCVImageBufferChromaLocationBottomFieldKey,
                s(v),
                PROPAGATE,
            );
        } else {
            CVBufferRemoveAttachment(pb, kCVImageBufferChromaLocationTopFieldKey);
            CVBufferRemoveAttachment(pb, kCVImageBufferChromaLocationBottomFieldKey);
        }
        if let Some(m) = c.mastering {
            // SMPTE ST 2086 / HEVC SEI layout: G, B, R primaries, white point
            // (units of 0.00002), then max/min luminance (units of 0.0001 cd/m²).
            let mut b = Vec::with_capacity(24);
            let xy = |b: &mut Vec<u8>, (x, y): (f64, f64)| {
                b.extend_from_slice(
                    &((x * 50000.0).round().clamp(0.0, 65535.0) as u16).to_be_bytes(),
                );
                b.extend_from_slice(
                    &((y * 50000.0).round().clamp(0.0, 65535.0) as u16).to_be_bytes(),
                );
            };
            xy(&mut b, m.primaries[1]);
            xy(&mut b, m.primaries[2]);
            xy(&mut b, m.primaries[0]);
            xy(&mut b, m.white);
            b.extend_from_slice(&((m.max_lum * 10000.0).round() as u32).to_be_bytes());
            b.extend_from_slice(&((m.min_lum * 10000.0).round() as u32).to_be_bytes());
            let data = CFData::from_buffer(&b);
            CVBufferSetAttachment(
                pb,
                kCVImageBufferMasteringDisplayColorVolumeKey,
                data.as_CFTypeRef(),
                PROPAGATE,
            );
        } else {
            CVBufferRemoveAttachment(pb, kCVImageBufferMasteringDisplayColorVolumeKey);
        }
        if let Some((cll, fall)) = c.cll {
            let mut b = Vec::with_capacity(4);
            b.extend_from_slice(&(cll.min(65535) as u16).to_be_bytes());
            b.extend_from_slice(&(fall.min(65535) as u16).to_be_bytes());
            let data = CFData::from_buffer(&b);
            CVBufferSetAttachment(
                pb,
                kCVImageBufferContentLightLevelInfoKey,
                data.as_CFTypeRef(),
                PROPAGATE,
            );
        } else {
            CVBufferRemoveAttachment(pb, kCVImageBufferContentLightLevelInfoKey);
        }
    }
}

/// Attach non-square pixel aspect ratio so AVPictureInPictureController and
/// CoreVideo format descriptions size anamorphic videos accurately.
pub fn apply_sar(pb: PixelBuf, num: i32, den: i32) {
    unsafe {
        if num > 0 && den > 0 && num != den {
            let k_h = CFString::wrap_under_get_rule(kCVImageBufferPixelAspectRatioHorizontalSpacingKey as _);
            let k_v = CFString::wrap_under_get_rule(kCVImageBufferPixelAspectRatioVerticalSpacingKey as _);
            let dict = CFDictionary::from_CFType_pairs(&[
                (k_h, CFNumber::from(num)),
                (k_v, CFNumber::from(den)),
            ]);
            CVBufferSetAttachment(pb, kCVImageBufferPixelAspectRatioKey, dict.as_CFTypeRef(), PROPAGATE);
        } else {
            CVBufferRemoveAttachment(pb, kCVImageBufferPixelAspectRatioKey);
        }
    }
}

/// IOSurface-backed pixel buffer pool for software-decoded frames.
pub struct Pool {
    pool: *mut c_void,
    pub format: u32,
    pub width: usize,
    pub height: usize,
}

unsafe impl Send for Pool {}

impl Pool {
    pub fn new(format: u32, width: usize, height: usize) -> Option<Pool> {
        unsafe {
            let key = |k: CFStringRef| CFString::wrap_under_get_rule(k as *const _);
            let empty: CFDictionary<CFString, CFNumber> = CFDictionary::from_CFType_pairs(&[]);
            let attrs = CFDictionary::from_CFType_pairs(&[
                (
                    key(kCVPixelBufferPixelFormatTypeKey),
                    CFNumber::from(format as i64).as_CFType(),
                ),
                (
                    key(kCVPixelBufferWidthKey),
                    CFNumber::from(width as i64).as_CFType(),
                ),
                (
                    key(kCVPixelBufferHeightKey),
                    CFNumber::from(height as i64).as_CFType(),
                ),
                (key(kCVPixelBufferIOSurfacePropertiesKey), empty.as_CFType()),
                (
                    key(kCVPixelBufferMetalCompatibilityKey),
                    core_foundation::boolean::CFBoolean::true_value().as_CFType(),
                ),
            ]);
            let mut pool = ptr::null_mut();
            let st =
                CVPixelBufferPoolCreate(ptr::null(), ptr::null(), attrs.as_CFTypeRef(), &mut pool);
            if st != 0 || pool.is_null() {
                return None;
            }
            Some(Pool {
                pool,
                format,
                width,
                height,
            })
        }
    }

    pub fn create(&self) -> Option<PixelBuf> {
        let mut pb = ptr::null_mut();
        let st = unsafe { CVPixelBufferPoolCreatePixelBuffer(ptr::null(), self.pool, &mut pb) };
        (st == 0 && !pb.is_null()).then_some(pb)
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        unsafe { CVPixelBufferPoolRelease(self.pool) }
    }
}
