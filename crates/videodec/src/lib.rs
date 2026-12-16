#![allow(non_upper_case_globals)]
//! Video decoding through FFmpeg with the VideoToolbox hwaccel (zero-copy
//! CVPixelBuffers) and a multi-threaded software fallback for everything the
//! hardware cannot do. Every output frame is a +1 CVPixelBuffer tagged with
//! its colour description and HDR metadata.

mod cvutil;
mod dovi;
#[cfg(have_vvdec)]
mod vvdec;

use std::ffi::c_void;
use std::ptr;

use cvutil::*;
use realgame_demux::{av_error, CodecPar, Packet, AVERROR_EAGAIN, AVERROR_EOF, AV_NOPTS_VALUE};
use realgame_ffmpeg::*;
use realgame_types::{HdrKind, MediaError, MediaResult, VideoFrame};

pub use cvutil::hw_decode_supported;

pub(crate) const PIX_420V: u32 = fourcc(b"420v");
pub(crate) const PIX_420F: u32 = fourcc(b"420f");
pub(crate) const PIX_X420: u32 = fourcc(b"x420");
pub(crate) const PIX_XF20: u32 = fourcc(b"xf20");
const PIX_BGRA: u32 = fourcc(b"BGRA");

fn vt_fourcc(id: AVCodecID) -> Option<u32> {
    Some(match id {
        AVCodecID_AV_CODEC_ID_H264 => fourcc(b"avc1"),
        AVCodecID_AV_CODEC_ID_HEVC => fourcc(b"hvc1"),
        AVCodecID_AV_CODEC_ID_AV1 => fourcc(b"av01"),
        AVCodecID_AV_CODEC_ID_VP9 => fourcc(b"vp09"),
        AVCodecID_AV_CODEC_ID_PRORES => fourcc(b"apcn"),
        AVCodecID_AV_CODEC_ID_MPEG2VIDEO => fourcc(b"mp2v"),
        AVCodecID_AV_CODEC_ID_MPEG4 => fourcc(b"mp4v"),
        AVCodecID_AV_CODEC_ID_H263 => fourcc(b"h263"),
        _ => return None,
    })
}

unsafe extern "C" fn get_format(
    ctx: *mut AVCodecContext,
    fmts: *const AVPixelFormat,
) -> AVPixelFormat {
    let want_hw = !(*ctx).opaque.is_null();
    let mut p = fmts;
    let mut first_sw = AVPixelFormat_AV_PIX_FMT_NONE;
    while *p != AVPixelFormat_AV_PIX_FMT_NONE {
        if *p == AVPixelFormat_AV_PIX_FMT_VIDEOTOOLBOX && want_hw {
            return *p;
        }
        let d = av_pix_fmt_desc_get(*p);
        if first_sw == AVPixelFormat_AV_PIX_FMT_NONE
            && !d.is_null()
            && ((*d).flags & AV_PIX_FMT_FLAG_HWACCEL as u64) == 0
        {
            first_sw = *p;
        }
        p = p.add(1);
    }
    first_sw
}

pub struct VideoDecoder {
    ctx: *mut AVCodecContext,
    frame: *mut AVFrame,
    hw_device: *mut AVBufferRef,
    conv: SwConverter,
    pub name: String,
    stream_hdr: HdrKind,
    hw_wanted: bool,
    last_hw: bool,
    /// Lazy Metal GPU Dolby Vision Profile 5 (IPTPQc2) RPU processor.
    dovi: Option<dovi::DoviProcessor>,
    dovi_init_failed: bool,
    /// H.266/VVC: Fraunhofer VVdeC instead of FFmpeg.
    #[cfg(have_vvdec)]
    vv: Option<vvdec::VvcDecoder>,
}

unsafe impl Send for VideoDecoder {}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        unsafe {
            av_frame_free(&mut self.frame);
            avcodec_free_context(&mut self.ctx);
            if !self.hw_device.is_null() {
                av_buffer_unref(&mut self.hw_device);
            }
        }
    }
}

impl VideoDecoder {
    /// `stream_hdr` is the container-level HDR classification (Dolby Vision is
    /// only visible there).
    pub fn new(par: &CodecPar, tb: f64, allow_hw: bool, stream_hdr: HdrKind) -> MediaResult<Self> {
        #[cfg(have_vvdec)]
        if par.codec_id() == AVCodecID_AV_CODEC_ID_VVC
            && vvdec::VvcDecoder::supports(par)
            && std::env::var("RP_VVC_DECODER").as_deref() != Ok("ffmpeg")
        {
            // Should VVdeC refuse the stream, FFmpeg's decoder takes over below.
            if let Ok(vv) = vvdec::VvcDecoder::new(par, tb, stream_hdr) {
                return Ok(VideoDecoder {
                    ctx: ptr::null_mut(),
                    frame: ptr::null_mut(),
                    name: vv.name(),
                    hw_device: ptr::null_mut(),
                    conv: SwConverter::default(),
                    stream_hdr,
                    hw_wanted: false,
                    last_hw: false,
                    dovi: None,
                    dovi_init_failed: false,
                    #[cfg(have_vvdec)]
                    vv: Some(vv),
                });
            }
        }
        unsafe {
            let id = par.codec_id();
            let hw_possible = allow_hw && vt_fourcc(id).map(hw_decode_supported).unwrap_or(false);
            // FFmpeg registers libdav1d ahead of its native AV1 decoder, but only
            // the native one drives VideoToolbox; dav1d is the faster software path.
            let codec = match (id, hw_possible) {
                (AVCodecID_AV_CODEC_ID_AV1, true) => find_by_name("av1"),
                (AVCodecID_AV_CODEC_ID_AV1, false) => find_by_name("libdav1d"),
                _ => ptr::null(),
            };
            let codec = if codec.is_null() {
                avcodec_find_decoder(id)
            } else {
                codec
            };
            if codec.is_null() {
                return Err(MediaError::new(format!(
                    "no decoder for {}",
                    realgame_demux_name(id)
                )));
            }
            let mut ctx = avcodec_alloc_context3(codec);
            if ctx.is_null() || avcodec_parameters_to_context(ctx, par.as_ptr()) < 0 {
                avcodec_free_context(&mut ctx);
                return Err(MediaError::new("video decoder setup failed"));
            }
            (*ctx).pkt_timebase = av_d2q(tb, 1 << 30);
            let hw_wanted = hw_possible
                && !(*codec).name.is_null()
                && std::ffi::CStr::from_ptr((*codec).name).to_bytes() != b"libdav1d";
            let mut hw_device = ptr::null_mut();
            if hw_wanted {
                let r = av_hwdevice_ctx_create(
                    &mut hw_device,
                    AVHWDeviceType_AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                );
                if r >= 0 {
                    (*ctx).hw_device_ctx = av_buffer_ref(hw_device);
                    (*ctx).opaque = 1 as *mut c_void; // "hardware allowed" for get_format
                    (*ctx).thread_count = 1;
                } else {
                    hw_device = ptr::null_mut();
                }
            }
            if hw_device.is_null() {
                (*ctx).thread_count = 0; // auto: one per core
                (*ctx).thread_type = (FF_THREAD_FRAME | FF_THREAD_SLICE) as i32;
            }
            (*ctx).get_format = Some(get_format);
            let ret = avcodec_open2(ctx, codec, ptr::null_mut());
            if ret < 0 {
                avcodec_free_context(&mut ctx);
                if !hw_device.is_null() {
                    av_buffer_unref(&mut hw_device);
                }
                return Err(av_error("cannot open video decoder", ret));
            }
            let frame = av_frame_alloc();
            if frame.is_null() {
                avcodec_free_context(&mut ctx);
                if !hw_device.is_null() {
                    av_buffer_unref(&mut hw_device);
                }
                return Err(MediaError::new("av_frame_alloc failed"));
            }
            Ok(VideoDecoder {
                ctx,
                frame,
                name: realgame_demux_name(id),
                hw_device,
                conv: SwConverter::default(),
                stream_hdr,
                hw_wanted: !hw_device.is_null(),
                last_hw: false,
                dovi: None,
                dovi_init_failed: false,
                #[cfg(have_vvdec)]
                vv: None,
            })
        }
    }

    /// True when the last frame came out of VideoToolbox.
    pub fn is_hardware(&self) -> bool {
        self.last_hw
    }

    /// True when VideoToolbox was requested for this stream.
    pub fn hardware_requested(&self) -> bool {
        self.hw_wanted
    }

    /// Feed a packet (None = drain). Returns false if the decoder wants its
    /// output drained before accepting more input (call `receive` then retry).
    pub fn send(&mut self, pkt: Option<&Packet>) -> MediaResult<bool> {
        #[cfg(have_vvdec)]
        if let Some(v) = self.vv.as_mut() {
            return v.send(pkt);
        }
        let ret = unsafe {
            avcodec_send_packet(self.ctx, pkt.map(|p| p.as_ptr()).unwrap_or(ptr::null()))
        };
        if ret == AVERROR_EAGAIN {
            return Ok(false);
        }
        if ret < 0 && ret != AVERROR_EOF {
            return Err(av_error("video decode", ret));
        }
        Ok(true)
    }

    pub fn receive(&mut self) -> MediaResult<Option<VideoFrame>> {
        #[cfg(have_vvdec)]
        if let Some(v) = self.vv.as_mut() {
            return v.receive();
        }
        unsafe {
            let ret = avcodec_receive_frame(self.ctx, self.frame);
            if ret == AVERROR_EAGAIN || ret == AVERROR_EOF {
                return Ok(None);
            }
            if ret < 0 {
                return Err(av_error("video decode", ret));
            }
            let f = &*self.frame;
            let res = self.wrap(f);
            av_frame_unref(self.frame);
            res.map(Some)
        }
    }

    pub fn flush(&mut self) {
        #[cfg(have_vvdec)]
        if let Some(v) = self.vv.as_mut() {
            v.flush();
            return;
        }
        unsafe { avcodec_flush_buffers(self.ctx) }
    }

    unsafe fn wrap(&mut self, f: &AVFrame) -> MediaResult<VideoFrame> {
        let mut pb: PixelBuf = if f.format == AVPixelFormat_AV_PIX_FMT_VIDEOTOOLBOX {
            let pb = f.data[3] as PixelBuf;
            if pb.is_null() {
                return Err(MediaError::new("VideoToolbox frame without pixel buffer"));
            }
            CFRetain(pb as *const c_void);
            self.last_hw = true;
            pb
        } else {
            self.last_hw = false;
            self.conv.convert(f)?
        };
        let (mut tags, mut hdr) = color_tags(f, self.stream_hdr);
        if let Some(sd) = frame_side(f, AVFrameSideDataType_AV_FRAME_DATA_DOVI_METADATA) {
            if let Some(meta) = dovi::validate_meta(sd.data, sd.size) {
                if dovi::needs_ipt_reshape(meta) {
                    if self.dovi.is_none() && !self.dovi_init_failed {
                        self.dovi = dovi::DoviProcessor::new();
                        if self.dovi.is_none() {
                            self.dovi_init_failed = true;
                        }
                    }
                    if let Some(proc) = self.dovi.as_mut() {
                        let (params, dm) = dovi::extract_params(meta, tags.chroma);
                        if let Some(converted) = proc.process(pb, &params) {
                            CFRelease(pb as *const c_void);
                            pb = converted;
                            tags.primaries = Primaries::Bt2020;
                            tags.transfer = Transfer::Pq;
                            tags.matrix = Matrix::Bt2020;
                            tags.chroma = Some(ChromaLoc::Center);
                            if tags.mastering.is_none() {
                                tags.mastering = dm.mastering;
                            }
                            if tags.cll.is_none() {
                                tags.cll = dm.cll;
                            }
                            hdr = HdrKind::DolbyVision;
                        } else {
                            // Do not display raw unreshaped IPTPQc2 pixels as SDR (purple/green flash).
                            CFRelease(pb as *const c_void);
                            return Err(MediaError::new("Dolby Vision Profile 5 Metal reshape failed"));
                        }
                    }
                }
            }
        }
        let pb_fmt = CVPixelBufferGetPixelFormatType(pb);
        if pb_fmt == PIX_BGRA || pb_fmt == fourcc(b"b64a") {
            tags.matrix = Matrix::Rgb;
            tags.chroma = None;
        }
        apply_color(pb, &tags);
        let sar_num = if f.sample_aspect_ratio.num > 0 && f.sample_aspect_ratio.den > 0 {
            f.sample_aspect_ratio.num
        } else {
            1
        };
        let sar_den = if f.sample_aspect_ratio.num > 0 && f.sample_aspect_ratio.den > 0 {
            f.sample_aspect_ratio.den
        } else {
            1
        };
        apply_sar(pb, sar_num, sar_den);
        let tb = av_q2d((*self.ctx).pkt_timebase);
        let ts = if f.best_effort_timestamp != AV_NOPTS_VALUE {
            f.best_effort_timestamp
        } else {
            f.pts
        };
        let pts = if ts != AV_NOPTS_VALUE {
            ts as f64 * tb
        } else {
            f64::NAN
        };
        let duration = if f.duration > 0 {
            f.duration as f64 * tb
        } else {
            0.0
        };
        let sar = if f.sample_aspect_ratio.num > 0 && f.sample_aspect_ratio.den > 0 {
            (f.sample_aspect_ratio.num, f.sample_aspect_ratio.den)
        } else {
            (1, 1)
        };
        Ok(VideoFrame {
            pixel_buffer: pb,
            pts,
            duration,
            width: f.width as u32,
            height: f.height as u32,
            sar,
            hdr,
        })
    }
}

unsafe fn find_by_name(name: &str) -> *const AVCodec {
    let c = std::ffi::CString::new(name).unwrap();
    avcodec_find_decoder_by_name(c.as_ptr())
}

fn av_q2d(r: AVRational) -> f64 {
    if r.den == 0 {
        0.0
    } else {
        r.num as f64 / r.den as f64
    }
}

fn realgame_demux_name(id: AVCodecID) -> String {
    unsafe {
        std::ffi::CStr::from_ptr(avcodec_get_name(id))
            .to_string_lossy()
            .into_owned()
    }
}

unsafe fn frame_side(f: &AVFrame, ty: AVFrameSideDataType) -> Option<&AVFrameSideData> {
    for i in 0..f.nb_side_data.max(0) as usize {
        let sd = *f.side_data.add(i);
        if !sd.is_null() && (*sd).type_ == ty {
            return Some(&*sd);
        }
    }
    None
}

/// Colour description as ITU-T H.273 code points (FFmpeg's enums use the
/// same values, and so does the VVC/HEVC VUI). `chroma` is FFmpeg's
/// AVChromaLocation (H.273 chroma_sample_loc_type + 1).
pub(crate) struct ColorCodes {
    pub primaries: i32,
    pub trc: i32,
    pub matrix: i32,
    pub chroma: i32,
    pub height: i32,
    pub rgb: bool,
}

/// HDR side information that is not part of the colour description.
#[derive(Default)]
pub(crate) struct HdrInfo {
    pub mastering: Option<Mastering>,
    pub cll: Option<(u32, u32)>,
    pub dovi: bool,
    pub hdr10plus: bool,
}

unsafe fn color_tags(f: &AVFrame, stream_hdr: HdrKind) -> (ColorTags, HdrKind) {
    let is_rgb = {
        let d = av_pix_fmt_desc_get(f.format);
        !d.is_null() && ((*d).flags & AV_PIX_FMT_FLAG_RGB as u64) != 0
    };
    let codes = ColorCodes {
        primaries: f.color_primaries as i32,
        trc: f.color_trc as i32,
        matrix: f.colorspace as i32,
        chroma: f.chroma_location as i32,
        height: f.height,
        rgb: is_rgb,
    };
    let mastering = frame_side(
        f,
        AVFrameSideDataType_AV_FRAME_DATA_MASTERING_DISPLAY_METADATA,
    )
    .and_then(|sd| {
        if sd.size < std::mem::size_of::<AVMasteringDisplayMetadata>() {
            return None;
        }
        let m = &*(sd.data as *const AVMasteringDisplayMetadata);
        if m.has_primaries == 0 || m.has_luminance == 0 {
            return None;
        }
        let q = |r: AVRational| av_q2d(r);
        Some(Mastering {
            primaries: [
                (q(m.display_primaries[0][0]), q(m.display_primaries[0][1])),
                (q(m.display_primaries[1][0]), q(m.display_primaries[1][1])),
                (q(m.display_primaries[2][0]), q(m.display_primaries[2][1])),
            ],
            white: (q(m.white_point[0]), q(m.white_point[1])),
            max_lum: q(m.max_luminance),
            min_lum: q(m.min_luminance),
        })
    });
    let cll = frame_side(f, AVFrameSideDataType_AV_FRAME_DATA_CONTENT_LIGHT_LEVEL).and_then(|sd| {
        if sd.size < std::mem::size_of::<AVContentLightMetadata>() {
            return None;
        }
        let c = &*(sd.data as *const AVContentLightMetadata);
        (c.MaxCLL > 0 || c.MaxFALL > 0).then_some((c.MaxCLL, c.MaxFALL))
    });
    let info = HdrInfo {
        mastering,
        cll,
        dovi: frame_side(f, AVFrameSideDataType_AV_FRAME_DATA_DOVI_METADATA).is_some()
            || frame_side(f, AVFrameSideDataType_AV_FRAME_DATA_DOVI_RPU_BUFFER).is_some(),
        hdr10plus: frame_side(f, AVFrameSideDataType_AV_FRAME_DATA_DYNAMIC_HDR_PLUS).is_some(),
    };
    tags_from_codes(&codes, info, stream_hdr)
}

pub(crate) fn tags_from_codes(
    c: &ColorCodes,
    info: HdrInfo,
    stream_hdr: HdrKind,
) -> (ColorTags, HdrKind) {
    let sd_height = c.height <= 576;
    let primaries = match c.primaries as AVColorPrimaries {
        AVColorPrimaries_AVCOL_PRI_BT709 => Primaries::Bt709,
        AVColorPrimaries_AVCOL_PRI_BT470BG => Primaries::Bt601_625,
        AVColorPrimaries_AVCOL_PRI_SMPTE170M | AVColorPrimaries_AVCOL_PRI_SMPTE240M => {
            Primaries::Bt601_525
        }
        AVColorPrimaries_AVCOL_PRI_BT2020 => Primaries::Bt2020,
        AVColorPrimaries_AVCOL_PRI_SMPTE432 => Primaries::P3D65,
        AVColorPrimaries_AVCOL_PRI_SMPTE431 => Primaries::DciP3,
        _ if sd_height => {
            if c.height == 576 {
                Primaries::Bt601_625
            } else {
                Primaries::Bt601_525
            }
        }
        _ => Primaries::Bt709,
    };
    let transfer = match c.trc as AVColorTransferCharacteristic {
        AVColorTransferCharacteristic_AVCOL_TRC_SMPTE2084 => Transfer::Pq,
        AVColorTransferCharacteristic_AVCOL_TRC_ARIB_STD_B67 => Transfer::Hlg,
        AVColorTransferCharacteristic_AVCOL_TRC_IEC61966_2_1 => Transfer::Srgb,
        AVColorTransferCharacteristic_AVCOL_TRC_LINEAR => Transfer::Linear,
        AVColorTransferCharacteristic_AVCOL_TRC_SMPTE240M => Transfer::Smpte240,
        AVColorTransferCharacteristic_AVCOL_TRC_BT2020_10
        | AVColorTransferCharacteristic_AVCOL_TRC_BT2020_12 => Transfer::Bt2020,
        _ => Transfer::Bt709,
    };
    let matrix = if c.rgb {
        Matrix::Rgb
    } else {
        match c.matrix as AVColorSpace {
            AVColorSpace_AVCOL_SPC_BT709 => Matrix::Bt709,
            AVColorSpace_AVCOL_SPC_BT470BG | AVColorSpace_AVCOL_SPC_SMPTE170M => Matrix::Bt601,
            AVColorSpace_AVCOL_SPC_BT2020_NCL | AVColorSpace_AVCOL_SPC_BT2020_CL => Matrix::Bt2020,
            AVColorSpace_AVCOL_SPC_SMPTE240M => Matrix::Smpte240,
            _ if primaries == Primaries::Bt2020 => Matrix::Bt2020,
            _ if sd_height => Matrix::Bt601,
            _ => Matrix::Bt709,
        }
    };
    let chroma = match c.chroma as AVChromaLocation {
        AVChromaLocation_AVCHROMA_LOC_LEFT => Some(ChromaLoc::Left),
        AVChromaLocation_AVCHROMA_LOC_CENTER => Some(ChromaLoc::Center),
        AVChromaLocation_AVCHROMA_LOC_TOPLEFT => Some(ChromaLoc::TopLeft),
        _ => None,
    };
    let hdr = if stream_hdr == HdrKind::DolbyVision || info.dovi {
        HdrKind::DolbyVision
    } else if transfer == Transfer::Pq {
        if info.hdr10plus || stream_hdr == HdrKind::Hdr10Plus {
            HdrKind::Hdr10Plus
        } else {
            HdrKind::Hdr10
        }
    } else if transfer == Transfer::Hlg {
        HdrKind::Hlg
    } else {
        HdrKind::Sdr
    };
    (
        ColorTags {
            primaries,
            transfer,
            matrix,
            chroma,
            mastering: info.mastering,
            cll: info.cll,
        },
        hdr,
    )
}

// ---------------------------------------------------------------- software frames → CVPixelBuffer

#[derive(Default)]
struct SwConverter {
    pool: Option<Pool>,
    sws: *mut SwsContext,
}

unsafe impl Send for SwConverter {}

impl Drop for SwConverter {
    fn drop(&mut self) {
        unsafe {
            if !self.sws.is_null() {
                sws_freeContext(self.sws);
            }
        }
    }
}

impl SwConverter {
    unsafe fn convert(&mut self, f: &AVFrame) -> MediaResult<PixelBuf> {
        let (w, h) = (f.width.max(0) as usize, f.height.max(0) as usize);
        if w == 0 || h == 0 {
            return Err(MediaError::new("empty video frame"));
        }
        let desc = av_pix_fmt_desc_get(f.format);
        if desc.is_null() {
            return Err(MediaError::new("unknown pixel format"));
        }
        let depth = (*desc).comp[0].depth;
        let rgb = ((*desc).flags & AV_PIX_FMT_FLAG_RGB as u64) != 0;
        let full = f.color_range == AVColorRange_AVCOL_RANGE_JPEG
            || f.format == AVPixelFormat_AV_PIX_FMT_YUVJ420P
            || f.format == AVPixelFormat_AV_PIX_FMT_YUVJ422P
            || f.format == AVPixelFormat_AV_PIX_FMT_YUVJ444P;
        let (out_fmt, sws_fmt) = if rgb
            || (*desc).nb_components < 3 && ((*desc).flags & AV_PIX_FMT_FLAG_PAL as u64) != 0
        {
            (PIX_BGRA, AVPixelFormat_AV_PIX_FMT_BGRA)
        } else if depth > 8 {
            (
                if full { PIX_XF20 } else { PIX_X420 },
                AVPixelFormat_AV_PIX_FMT_P010LE,
            )
        } else {
            (
                if full { PIX_420F } else { PIX_420V },
                AVPixelFormat_AV_PIX_FMT_NV12,
            )
        };
        if self.pool.as_ref().map(|p| (p.format, p.width, p.height)) != Some((out_fmt, w, h)) {
            self.pool = Pool::new(out_fmt, w, h);
        }
        let pool = self
            .pool
            .as_ref()
            .ok_or_else(|| MediaError::new("CVPixelBufferPool creation failed"))?;
        let pb = pool
            .create()
            .ok_or_else(|| MediaError::new("CVPixelBuffer allocation failed"))?;
        if CVPixelBufferLockBaseAddress(pb, 0) != 0 {
            CFRelease(pb as *const c_void);
            return Err(MediaError::new("CVPixelBufferLockBaseAddress failed"));
        }
        let ok = match (f.format, out_fmt) {
            (
                AVPixelFormat_AV_PIX_FMT_YUV420P | AVPixelFormat_AV_PIX_FMT_YUVJ420P,
                PIX_420V | PIX_420F,
            ) => {
                copy_i420_to_nv12(f, pb, w, h);
                true
            }
            (AVPixelFormat_AV_PIX_FMT_NV12, PIX_420V | PIX_420F) => {
                copy_plane(f.data[0], f.linesize[0], pb, 0, w, h);
                copy_plane(f.data[1], f.linesize[1], pb, 1, w.div_ceil(2) * 2, h.div_ceil(2));
                true
            }
            (AVPixelFormat_AV_PIX_FMT_YUV420P10LE, PIX_X420 | PIX_XF20) => {
                copy_i420p10_to_p010(f, pb, w, h);
                true
            }
            (AVPixelFormat_AV_PIX_FMT_P010LE, PIX_X420 | PIX_XF20) => {
                copy_plane(f.data[0], f.linesize[0], pb, 0, w * 2, h);
                copy_plane(f.data[1], f.linesize[1], pb, 1, w.div_ceil(2) * 4, h.div_ceil(2));
                true
            }
            _ => self.sws(f, pb, w, h, sws_fmt, out_fmt == PIX_BGRA, full),
        };
        CVPixelBufferUnlockBaseAddress(pb, 0);
        if !ok {
            CFRelease(pb as *const c_void);
            return Err(MediaError::new("pixel format conversion failed"));
        }
        Ok(pb)
    }

    unsafe fn sws(
        &mut self,
        f: &AVFrame,
        pb: PixelBuf,
        w: usize,
        h: usize,
        dst: AVPixelFormat,
        packed: bool,
        full: bool,
    ) -> bool {
        self.sws = sws_getCachedContext(
            self.sws,
            w as i32,
            h as i32,
            f.format,
            w as i32,
            h as i32,
            dst,
            SwsFlags_SWS_BICUBIC as i32,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null(),
        );
        if self.sws.is_null() {
            return false;
        }
        let cs = match f.colorspace {
            AVColorSpace_AVCOL_SPC_BT2020_NCL | AVColorSpace_AVCOL_SPC_BT2020_CL => SWS_CS_BT2020,
            AVColorSpace_AVCOL_SPC_BT470BG | AVColorSpace_AVCOL_SPC_SMPTE170M => SWS_CS_ITU601,
            AVColorSpace_AVCOL_SPC_SMPTE240M => SWS_CS_SMPTE240M,
            _ => SWS_CS_ITU709,
        } as i32;
        let tbl = sws_getCoefficients(cs);
        let range = if full { 1 } else { 0 };
        let _ = sws_setColorspaceDetails(self.sws, tbl, range, tbl, range, 0, 1 << 16, 1 << 16);
        let mut dd = [ptr::null_mut::<u8>(); 4];
        let mut dl = [0i32; 4];
        if packed {
            dd[0] = CVPixelBufferGetBaseAddress(pb) as *mut u8;
            dl[0] = CVPixelBufferGetBytesPerRow(pb) as i32;
        } else {
            for p in 0..2 {
                dd[p] = CVPixelBufferGetBaseAddressOfPlane(pb, p) as *mut u8;
                dl[p] = CVPixelBufferGetBytesPerRowOfPlane(pb, p) as i32;
            }
        }
        sws_scale(
            self.sws,
            f.data.as_ptr() as *const *const u8,
            f.linesize.as_ptr(),
            0,
            h as i32,
            dd.as_ptr(),
            dl.as_ptr(),
        ) > 0
    }
}

unsafe fn copy_plane(
    src: *const u8,
    src_ls: i32,
    pb: PixelBuf,
    plane: usize,
    row_bytes: usize,
    rows: usize,
) {
    let dst = CVPixelBufferGetBaseAddressOfPlane(pb, plane) as *mut u8;
    let dls = CVPixelBufferGetBytesPerRowOfPlane(pb, plane);
    for y in 0..rows {
        ptr::copy_nonoverlapping(
            src.offset(y as isize * src_ls as isize),
            dst.add(y * dls),
            row_bytes.min(dls),
        );
    }
}

unsafe fn copy_i420_to_nv12(f: &AVFrame, pb: PixelBuf, w: usize, h: usize) {
    copy_plane(f.data[0], f.linesize[0], pb, 0, w, h);
    let dst = CVPixelBufferGetBaseAddressOfPlane(pb, 1) as *mut u8;
    let dls = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    for y in 0..ch {
        let u =
            std::slice::from_raw_parts(f.data[1].offset(y as isize * f.linesize[1] as isize), cw);
        let v =
            std::slice::from_raw_parts(f.data[2].offset(y as isize * f.linesize[2] as isize), cw);
        let d = std::slice::from_raw_parts_mut(dst.add(y * dls), cw * 2);
        for ((pair, &a), &b) in d.chunks_exact_mut(2).zip(u).zip(v) {
            pair[0] = a;
            pair[1] = b;
        }
    }
}

unsafe fn copy_i420p10_to_p010(f: &AVFrame, pb: PixelBuf, w: usize, h: usize) {
    let ydst = CVPixelBufferGetBaseAddressOfPlane(pb, 0) as *mut u8;
    let yls = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
    for y in 0..h {
        let s = std::slice::from_raw_parts(
            f.data[0].offset(y as isize * f.linesize[0] as isize) as *const u16,
            w,
        );
        let d = std::slice::from_raw_parts_mut(ydst.add(y * yls) as *mut u16, w);
        for (o, &i) in d.iter_mut().zip(s) {
            *o = i << 6;
        }
    }
    let dst = CVPixelBufferGetBaseAddressOfPlane(pb, 1) as *mut u8;
    let dls = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    for y in 0..ch {
        let u = std::slice::from_raw_parts(
            f.data[1].offset(y as isize * f.linesize[1] as isize) as *const u16,
            cw,
        );
        let v = std::slice::from_raw_parts(
            f.data[2].offset(y as isize * f.linesize[2] as isize) as *const u16,
            cw,
        );
        let d = std::slice::from_raw_parts_mut(dst.add(y * dls) as *mut u16, cw * 2);
        for ((pair, &a), &b) in d.chunks_exact_mut(2).zip(u).zip(v) {
            pair[0] = a << 6;
            pair[1] = b << 6;
        }
    }
}
