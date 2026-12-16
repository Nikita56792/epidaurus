//! H.266/VVC through Fraunhofer VVdeC (NEON, frame/wavefront threading).
//! On an M4 Max it decodes 4K 10-bit ~5× faster than FFmpeg's native VVC
//! decoder with half the CPU time, so 4K120 and 8K60 play in real time
//! without a hardware decoder.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::ffi::CStr;
use std::ptr;

use realgame_demux::{CodecPar, Packet, AV_NOPTS_VALUE};
use realgame_ffmpeg::*;
use realgame_types::{HdrKind, MediaError, MediaResult, VideoFrame};

use crate::cvutil::*;
use crate::{tags_from_codes, ColorCodes, HdrInfo, PIX_420F, PIX_420V, PIX_X420, PIX_XF20};

#[allow(
    non_upper_case_globals,
    non_camel_case_types,
    non_snake_case,
    dead_code,
    clippy::all
)]
mod sys {
    include!(concat!(env!("OUT_DIR"), "/vvdec.rs"));
}

/// Timestamps go through VVdeC as unsigned ticks.
const CTS_BIAS: i64 = 1 << 40;

pub struct VvcDecoder {
    dec: *mut sys::vvdecDecoder,
    au: *mut sys::vvdecAccessUnit,
    /// Length-prefixed (MP4/MKV) → Annex B; null for raw .266 / MPEG-TS.
    bsf: *mut AVBSFContext,
    bsf_pkt: *mut AVPacket,
    tb: f64,
    frame_dur: f64,
    sar: (i32, i32),
    /// Container colour description, used when the stream has no VUI.
    fallback: (i32, i32, i32, i32, bool),
    stream_hdr: HdrKind,
    pool: Option<Pool>,
    ready: VecDeque<VideoFrame>,
    /// Raw streams without pts: number output frames from the first dts.
    synth_base: Option<f64>,
    synth_count: u64,
    /// Input pts, smallest first: the n-th output picture gets the n-th
    /// smallest. Used when a file stores timestamps in decode order
    /// (e.g. an FFmpeg remux of a raw .266), where per-picture pts run backwards.
    pts_heap: BinaryHeap<Reverse<i64>>,
    sorted_pts: bool,
    last_out: Option<i64>,
    backwards: u32,
    any_pts: bool,
    frame_rate_from_stream: bool,
    threads: i32,
    pixels: i64,
}

unsafe impl Send for VvcDecoder {}

impl Drop for VvcDecoder {
    fn drop(&mut self) {
        unsafe {
            self.close();
            if !self.au.is_null() {
                sys::vvdec_accessUnit_free(self.au);
            }
            if !self.bsf.is_null() {
                av_bsf_free(&mut self.bsf);
            }
            if !self.bsf_pkt.is_null() {
                av_packet_free(&mut self.bsf_pkt);
            }
        }
    }
}

pub fn version() -> String {
    unsafe {
        CStr::from_ptr(sys::vvdec_get_version())
            .to_string_lossy()
            .into_owned()
    }
}

impl VvcDecoder {
    /// Only 4:2:0 (what VVdeC outputs and CoreVideo can show without
    /// conversion); other layouts stay on FFmpeg's decoder.
    pub fn supports(par: &CodecPar) -> bool {
        let fmt = unsafe { (*par.as_ptr()).format };
        matches!(
            fmt,
            x if x == AVPixelFormat_AV_PIX_FMT_YUV420P as i32
                || x == AVPixelFormat_AV_PIX_FMT_YUV420P10LE as i32
                || x == AVPixelFormat_AV_PIX_FMT_NONE as i32
        )
    }

    pub fn new(par: &CodecPar, tb: f64, stream_hdr: HdrKind) -> MediaResult<VvcDecoder> {
        unsafe {
            let p = &*par.as_ptr();
            let threads = std::thread::available_parallelism()
                .map(|n| n.get() as i32)
                .unwrap_or(8);
            let fr = if p.framerate.num > 0 && p.framerate.den > 0 {
                p.framerate.den as f64 / p.framerate.num as f64
            } else {
                0.0
            };
            let sar = if p.sample_aspect_ratio.num > 0 && p.sample_aspect_ratio.den > 0 {
                (p.sample_aspect_ratio.num, p.sample_aspect_ratio.den)
            } else {
                (1, 1)
            };
            let mut d = VvcDecoder {
                dec: ptr::null_mut(),
                au: sys::vvdec_accessUnit_alloc(),
                bsf: ptr::null_mut(),
                bsf_pkt: av_packet_alloc(),
                tb,
                frame_dur: fr,
                sar,
                fallback: (
                    p.color_primaries as i32,
                    p.color_trc as i32,
                    p.color_space as i32,
                    p.chroma_location as i32,
                    p.color_range == AVColorRange_AVCOL_RANGE_JPEG,
                ),
                stream_hdr,
                pool: None,
                ready: VecDeque::new(),
                synth_base: None,
                synth_count: 0,
                pts_heap: BinaryHeap::new(),
                sorted_pts: false,
                last_out: None,
                backwards: 0,
                any_pts: false,
                frame_rate_from_stream: false,
                threads,
                pixels: p.width as i64 * p.height as i64,
            };
            if d.au.is_null() || d.bsf_pkt.is_null() {
                return Err(MediaError::new("VVdeC: allocation failed"));
            }
            sys::vvdec_accessUnit_alloc_payload(d.au, 1 << 20);

            // MP4/MKV carry a vvcC record and length-prefixed NAL units.
            let extra = if p.extradata.is_null() || p.extradata_size <= 0 {
                &[]
            } else {
                std::slice::from_raw_parts(p.extradata, p.extradata_size as usize)
            };
            let annexb = extra.is_empty()
                || extra.starts_with(&[0, 0, 1])
                || extra.starts_with(&[0, 0, 0, 1]);
            if !annexb {
                let name = c"vvc_mp4toannexb";
                let f = av_bsf_get_by_name(name.as_ptr());
                if f.is_null() || av_bsf_alloc(f, &mut d.bsf) < 0 {
                    return Err(MediaError::new("VVdeC: vvc_mp4toannexb unavailable"));
                }
                avcodec_parameters_copy((*d.bsf).par_in, par.as_ptr());
                (*d.bsf).time_base_in = av_d2q(tb, 1 << 30);
                if av_bsf_init(d.bsf) < 0 {
                    return Err(MediaError::new(
                        "VVdeC: cannot convert the VVC stream to Annex B",
                    ));
                }
            }
            d.open()?;
            Ok(d)
        }
    }

    unsafe fn open(&mut self) -> MediaResult<()> {
        let mut params: sys::vvdecParams = std::mem::zeroed();
        sys::vvdec_params_default(&mut params);
        params.threads = self.threads;
        // Frames in flight: automatic is fastest up to 4K; at 8K a shallow
        // pipeline is both faster (103 vs 94 fps) and needs half the memory
        // (4.9 vs 10.4 GB — each 10-bit 8K picture is ~100 MB).
        if self.pixels >= 6144 * 3240 {
            params.parseDelay = 4;
        }
        params.logLevel = sys::vvdecLogLevel_VVDEC_ERROR;
        params.errHandlingFlags = sys::vvdecErrHandlingFlags_VVDEC_ERR_HANDLING_TRY_CONTINUE;
        self.dec = sys::vvdec_decoder_open(&mut params);
        if self.dec.is_null() {
            return Err(MediaError::new("VVdeC: decoder open failed"));
        }
        Ok(())
    }

    unsafe fn close(&mut self) {
        if !self.dec.is_null() {
            sys::vvdec_decoder_close(self.dec);
            self.dec = ptr::null_mut();
        }
    }

    pub fn name(&self) -> String {
        format!("vvc (VVdeC {})", version())
    }

    /// Feed a packet (None = drain). Decoded frames queue up for `receive`.
    pub fn send(&mut self, pkt: Option<&Packet>) -> MediaResult<bool> {
        unsafe {
            match pkt {
                Some(p) if !self.bsf.is_null() => {
                    let raw = &*p.as_ptr();
                    // Empty packet signals EOF to av_bsf_send_packet; ignore it.
                    if raw.data.is_null() && raw.size == 0 && raw.side_data_elems == 0 {
                        return Ok(true);
                    }
                    // av_bsf_send_packet takes ownership and resets the passed AVPacket,
                    // so pass a ref-counted copy rather than mutating `&Packet`.
                    let tmp = av_packet_alloc();
                    if tmp.is_null() {
                        return Err(MediaError::new("VVdeC: out of memory allocating packet"));
                    }
                    let ref_r = av_packet_ref(tmp, p.as_ptr());
                    if ref_r < 0 {
                        let mut tp = tmp;
                        av_packet_free(&mut tp);
                        return Ok(true);
                    }
                    let r = av_bsf_send_packet(self.bsf, tmp);
                    let mut tp = tmp;
                    av_packet_free(&mut tp);
                    if r < 0 {
                        return Ok(true); // malformed packet: skip it
                    }
                    // Always drain all BSF output packets so the BSF never wedges on EAGAIN.
                    let mut first_err: Option<MediaError> = None;
                    while av_bsf_receive_packet(self.bsf, self.bsf_pkt) >= 0 {
                        let res = self.decode_au(self.bsf_pkt);
                        av_packet_unref(self.bsf_pkt);
                        if let Err(e) = res {
                            if first_err.is_none() {
                                first_err = Some(e);
                            }
                        }
                    }
                    if let Some(e) = first_err {
                        return Err(e);
                    }
                }
                Some(p) => self.decode_au(p.as_ptr())?,
                None => self.drain()?,
            }
        }
        Ok(true)
    }

    pub fn receive(&mut self) -> MediaResult<Option<VideoFrame>> {
        Ok(self.ready.pop_front())
    }

    /// After a seek: VVdeC has no reset, so start a fresh decoder.
    pub fn flush(&mut self) {
        unsafe {
            self.close();
            self.ready.clear();
            if !self.bsf.is_null() {
                av_bsf_flush(self.bsf);
            }
            self.synth_base = None;
            self.synth_count = 0;
            self.pts_heap.clear();
            self.last_out = None;
            self.backwards = 0;
            let _ = self.open();
        }
    }

    unsafe fn decode_au(&mut self, pkt: *const AVPacket) -> MediaResult<()> {
        if self.dec.is_null() {
            self.open()?;
        }
        let p = &*pkt;
        if p.size <= 0 || p.data.is_null() {
            return Ok(());
        }
        let au = &mut *self.au;
        if au.payloadSize < p.size {
            sys::vvdec_accessUnit_free_payload(self.au);
            let cap = (p.size as usize)
                .checked_next_power_of_two()
                .filter(|&n| n <= i32::MAX as usize)
                .unwrap_or(p.size as usize) as i32;
            sys::vvdec_accessUnit_alloc_payload(self.au, cap);
        }
        let au = &mut *self.au;
        if au.payload.is_null() || au.payloadSize < p.size {
            return Err(MediaError::new("VVdeC: access unit payload allocation failed"));
        }
        ptr::copy_nonoverlapping(p.data, au.payload, p.size as usize);
        au.payloadUsedSize = p.size;
        au.ctsValid = p.pts != AV_NOPTS_VALUE;
        au.cts = if au.ctsValid {
            (p.pts + CTS_BIAS) as u64
        } else {
            0
        };
        if au.ctsValid {
            self.any_pts = true;
            self.pts_heap.push(Reverse(p.pts));
        }
        au.dtsValid = p.dts != AV_NOPTS_VALUE;
        au.dts = if au.dtsValid {
            (p.dts + CTS_BIAS) as u64
        } else {
            0
        };
        au.rap = (p.flags & AV_PKT_FLAG_KEY as i32) != 0;
        if !au.ctsValid && self.synth_base.is_none() && p.dts != AV_NOPTS_VALUE {
            self.synth_base = Some(p.dts as f64 * self.tb);
        }
        let mut frame: *mut sys::vvdecFrame = ptr::null_mut();
        let ret = sys::vvdec_decode(self.dec, self.au, &mut frame);
        self.take(frame)?;
        match ret {
            r if r == sys::vvdecErrorCodes_VVDEC_OK
                || r == sys::vvdecErrorCodes_VVDEC_TRY_AGAIN =>
            {
                Ok(())
            }
            // Broken or missing data (e.g. starting mid-GOP): keep going.
            r if r == sys::vvdecErrorCodes_VVDEC_ERR_DEC_INPUT => Ok(()),
            r if r == sys::vvdecErrorCodes_VVDEC_ERR_RESTART_REQUIRED => {
                self.close();
                self.open()
            }
            r => Err(MediaError::new(format!("VVdeC: {}", self.error(r)))),
        }
    }

    unsafe fn drain(&mut self) -> MediaResult<()> {
        if !self.bsf.is_null() {
            let _ = av_bsf_send_packet(self.bsf, ptr::null_mut());
            while av_bsf_receive_packet(self.bsf, self.bsf_pkt) >= 0 {
                let _ = self.decode_au(self.bsf_pkt);
                av_packet_unref(self.bsf_pkt);
            }
        }
        if self.dec.is_null() {
            return Ok(());
        }
        loop {
            let mut frame: *mut sys::vvdecFrame = ptr::null_mut();
            let ret = sys::vvdec_flush(self.dec, &mut frame);
            self.take(frame)?;
            if ret != sys::vvdecErrorCodes_VVDEC_OK || frame.is_null() {
                return Ok(());
            }
        }
    }

    unsafe fn error(&self, code: i32) -> String {
        let msg = CStr::from_ptr(sys::vvdec_get_error_msg(code))
            .to_string_lossy()
            .into_owned();
        let extra = sys::vvdec_get_last_error(self.dec);
        if extra.is_null() {
            msg
        } else {
            format!("{msg}: {}", CStr::from_ptr(extra).to_string_lossy())
        }
    }

    /// Convert a decoded frame (if any) and hand it back to VVdeC.
    unsafe fn take(&mut self, frame: *mut sys::vvdecFrame) -> MediaResult<()> {
        if frame.is_null() {
            return Ok(());
        }
        let res = self.wrap(&*frame);
        sys::vvdec_frame_unref(self.dec, frame);
        self.ready.push_back(res?);
        Ok(())
    }

    unsafe fn wrap(&mut self, f: &sys::vvdecFrame) -> MediaResult<VideoFrame> {
        if f.colorFormat != sys::vvdecColorFormat_VVDEC_CF_YUV420_PLANAR || f.numPlanes < 3 {
            return Err(MediaError::new("VVdeC: only 4:2:0 output is supported"));
        }
        let (w, h) = (f.width as usize, f.height as usize);
        let vui = if f.picAttributes.is_null() {
            ptr::null()
        } else {
            (*f.picAttributes).vui as *const sys::vvdecVui
        };
        let full = if !vui.is_null() && (*vui).videoSignalTypePresentFlag {
            (*vui).videoFullRangeFlag
        } else {
            self.fallback.4
        };
        let wide = f.planes[0].bytesPerSample > 1;
        let fmt = match (wide, full) {
            (true, false) => PIX_X420,
            (true, true) => PIX_XF20,
            (false, false) => PIX_420V,
            (false, true) => PIX_420F,
        };
        if self.pool.as_ref().map(|p| (p.format, p.width, p.height)) != Some((fmt, w, h)) {
            self.pool = Pool::new(fmt, w, h);
        }
        let pb = self
            .pool
            .as_ref()
            .and_then(|p| p.create())
            .ok_or_else(|| MediaError::new("CVPixelBuffer allocation failed"))?;
        if CVPixelBufferLockBaseAddress(pb, 0) != 0 {
            CFRelease(pb as *const std::ffi::c_void);
            return Err(MediaError::new("CVPixelBufferLockBaseAddress failed"));
        }
        let planes = Planes::of(f, pb);
        if wide {
            planes.to_p010(16 - f.bitDepth.clamp(8, 16));
        } else {
            planes.to_nv12();
        }
        CVPixelBufferUnlockBaseAddress(pb, 0);

        // colour: stream VUI first, container description otherwise
        let (mut pri, mut trc, mut mat, mut loc) = (
            self.fallback.0,
            self.fallback.1,
            self.fallback.2,
            self.fallback.3,
        );
        if !vui.is_null() {
            let v = &*vui;
            if v.colourDescriptionPresentFlag {
                (pri, trc, mat) = (
                    v.colourPrimaries,
                    v.transferCharacteristics,
                    v.matrixCoefficients,
                );
            }
            if v.chromaLocInfoPresentFlag {
                loc = v.chromaSampleLocType + 1;
            }
        }
        let codes = ColorCodes {
            primaries: pri,
            trc,
            matrix: mat,
            chroma: loc,
            height: h as i32,
            rgb: false,
        };
        let (tags, hdr) = tags_from_codes(&codes, self.hdr_info(f), self.stream_hdr);
        apply_color(pb, &tags);

        // Raw streams carry the frame rate only in the HRD timing info.
        if !self.frame_rate_from_stream
            && !f.picAttributes.is_null()
            && !(*f.picAttributes).hrd.is_null()
        {
            let hrd = &*(*f.picAttributes).hrd;
            if hrd.numUnitsInTick > 0 && hrd.timeScale > 0 {
                self.frame_rate_from_stream = true;
                if !self.any_pts || self.frame_dur <= 0.0 {
                    self.frame_dur = hrd.numUnitsInTick as f64 / hrd.timeScale as f64;
                }
            }
        }
        let smallest = self.pts_heap.pop().map(|Reverse(p)| p);
        let pts = if self.any_pts {
            let own = (f.ctsValid).then(|| f.cts as i64 - CTS_BIAS);
            if let (Some(o), Some(last)) = (own, self.last_out) {
                if o < last && !self.sorted_pts {
                    self.backwards += 1;
                    self.sorted_pts = self.backwards >= 2;
                }
            }
            let t = if self.sorted_pts {
                smallest.or(own)
            } else {
                own.or(smallest)
            };
            let t = t.unwrap_or(0);
            self.last_out = Some(t);
            t as f64 * self.tb
        } else {
            let base = self.synth_base.unwrap_or(0.0);
            let t = base + self.synth_count as f64 * self.frame_dur;
            self.synth_count += 1;
            t
        };
        Ok(VideoFrame {
            pixel_buffer: pb,
            pts,
            duration: self.frame_dur,
            width: w as u32,
            height: h as u32,
            sar: self.sar,
            hdr,
        })
    }

    /// Mastering display and content light level from SEI.
    unsafe fn hdr_info(&self, f: &sys::vvdecFrame) -> HdrInfo {
        let frame = f as *const sys::vvdecFrame as *mut sys::vvdecFrame;
        let sei = |ty: sys::vvdecSEIPayloadType| {
            let s = sys::vvdec_find_frame_sei(self.dec, ty, frame);
            if s.is_null() || (*s).payload.is_null() {
                None
            } else {
                Some((*s).payload)
            }
        };
        let mastering =
            sei(sys::vvdecSEIPayloadType_VVDEC_MASTERING_DISPLAY_COLOUR_VOLUME).map(|p| {
                let m = &*(p as *const sys::vvdecSEIMasteringDisplayColourVolume);
                // SEI order is G, B, R in 0.00002 units; luminance in 0.0001 cd/m².
                let c = |i: usize| {
                    (
                        m.primaries[i][0] as f64 * 0.00002,
                        m.primaries[i][1] as f64 * 0.00002,
                    )
                };
                Mastering {
                    primaries: [c(2), c(0), c(1)],
                    white: (
                        m.whitePoint[0] as f64 * 0.00002,
                        m.whitePoint[1] as f64 * 0.00002,
                    ),
                    max_lum: m.maxLuminance as f64 * 0.0001,
                    min_lum: m.minLuminance as f64 * 0.0001,
                }
            });
        let cll = sei(sys::vvdecSEIPayloadType_VVDEC_CONTENT_LIGHT_LEVEL_INFO).and_then(|p| {
            let c = &*(p as *const sys::vvdecSEIContentLightLevelInfo);
            (c.maxContentLightLevel > 0 || c.maxPicAverageLightLevel > 0).then_some((
                c.maxContentLightLevel as u32,
                c.maxPicAverageLightLevel as u32,
            ))
        });
        HdrInfo {
            mastering,
            cll,
            dovi: false,
            hdr10plus: false,
        }
    }
}

/// Source planes of a VVdeC frame and the destination CVPixelBuffer.
struct Planes {
    src: [(usize, usize); 3], // (address, stride in bytes)
    dst: [(usize, usize); 2],
    w: usize,
    h: usize,
}

impl Planes {
    unsafe fn of(f: &sys::vvdecFrame, pb: PixelBuf) -> Planes {
        let p = |i: usize| (f.planes[i].ptr as usize, f.planes[i].stride as usize);
        let d = |i: usize| {
            (
                CVPixelBufferGetBaseAddressOfPlane(pb, i) as usize,
                CVPixelBufferGetBytesPerRowOfPlane(pb, i),
            )
        };
        Planes {
            src: [p(0), p(1), p(2)],
            dst: [d(0), d(1)],
            w: f.width as usize,
            h: f.height as usize,
        }
    }

    /// Split rows across cores: a 4K/8K copy is several MB per frame.
    fn rows(&self, rows: usize, work: impl Fn(usize, usize) + Sync) {
        let parts = if self.w * self.h >= 1920 * 1080 { 4 } else { 1 };
        if parts == 1 {
            work(0, rows);
            return;
        }
        let step = rows.div_ceil(parts);
        std::thread::scope(|s| {
            for i in 1..parts {
                let work = &work;
                s.spawn(move || work((i * step).min(rows), ((i + 1) * step).min(rows)));
            }
            work(0, step.min(rows));
        });
    }

    /// 16-bit planar (10/12-bit samples, LSB-aligned) → MSB-aligned P010.
    unsafe fn to_p010(&self, shift: u32) {
        let (w, h) = (self.w, self.h);
        let [y, u, v] = self.src;
        let [dy, duv] = self.dst;
        self.rows(h, |a, b| {
            for r in a..b {
                let s = std::slice::from_raw_parts((y.0 + r * y.1) as *const u16, w);
                let d = std::slice::from_raw_parts_mut((dy.0 + r * dy.1) as *mut u16, w);
                for (o, &i) in d.iter_mut().zip(s) {
                    *o = i << shift;
                }
            }
        });
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        self.rows(ch, |a, b| {
            for r in a..b {
                let su = std::slice::from_raw_parts((u.0 + r * u.1) as *const u16, cw);
                let sv = std::slice::from_raw_parts((v.0 + r * v.1) as *const u16, cw);
                let d = std::slice::from_raw_parts_mut((duv.0 + r * duv.1) as *mut u16, cw * 2);
                for ((pair, &a), &b) in d.chunks_exact_mut(2).zip(su).zip(sv) {
                    pair[0] = a << shift;
                    pair[1] = b << shift;
                }
            }
        });
    }

    /// 8-bit planar → NV12.
    unsafe fn to_nv12(&self) {
        let (w, h) = (self.w, self.h);
        let [y, u, v] = self.src;
        let [dy, duv] = self.dst;
        self.rows(h, |a, b| {
            for r in a..b {
                ptr::copy_nonoverlapping(
                    (y.0 + r * y.1) as *const u8,
                    (dy.0 + r * dy.1) as *mut u8,
                    w,
                );
            }
        });
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        self.rows(ch, |a, b| {
            for r in a..b {
                let su = std::slice::from_raw_parts((u.0 + r * u.1) as *const u8, cw);
                let sv = std::slice::from_raw_parts((v.0 + r * v.1) as *const u8, cw);
                let d = std::slice::from_raw_parts_mut((duv.0 + r * duv.1) as *mut u8, cw * 2);
                for ((pair, &a), &b) in d.chunks_exact_mut(2).zip(su).zip(sv) {
                    pair[0] = a;
                    pair[1] = b;
                }
            }
        });
    }
}
