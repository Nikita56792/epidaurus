//! FFmpeg avformat demuxing: stream description, packets, seeking, chapters.
#![allow(non_upper_case_globals)]

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use realgame_ffmpeg::*;
use realgame_types::{layout_name, HdrKind, MediaError, MediaResult, Speaker};

pub mod io;
pub mod subtitle;

pub use io::MediaSource;

pub const AVERROR_EOF: i32 = -0x2046_4f45; // FFERRTAG('E','O','F',' ')
pub const AVERROR_EAGAIN: i32 = -35;

pub fn err2str(code: i32) -> String {
    let mut buf = [0u8; 128];
    unsafe {
        av_strerror(code, buf.as_mut_ptr() as *mut c_char, buf.len());
        CStr::from_ptr(buf.as_ptr() as *const c_char)
            .to_string_lossy()
            .into_owned()
    }
}

/// `Demuxer::read` error when a blocked read was abandoned for a seek.
pub const INTERRUPTED: &str = "interrupted";

pub fn av_error(what: &str, code: i32) -> MediaError {
    MediaError::new(format!("{what}: {}", err2str(code)))
}

pub(crate) fn cstr(p: *const c_char) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() }
    }
}

fn dict_get(d: *const AVDictionary, key: &str) -> String {
    if d.is_null() {
        return String::new();
    }
    let Ok(k) = CString::new(key) else { return String::new() };
    unsafe {
        let e = av_dict_get(d, k.as_ptr(), ptr::null(), 0);
        if e.is_null() {
            String::new()
        } else {
            cstr((*e).value)
        }
    }
}

fn q2d(r: AVRational) -> f64 {
    if r.den == 0 {
        0.0
    } else {
        r.num as f64 / r.den as f64
    }
}

// ---------------------------------------------------------------- packets

/// Owned AVPacket (keeps side data such as new extradata or skip samples).
pub struct Packet {
    raw: *mut AVPacket,
    /// Stream time base in seconds per tick.
    pub tb: f64,
}

unsafe impl Send for Packet {}

impl Drop for Packet {
    fn drop(&mut self) {
        unsafe { av_packet_free(&mut self.raw) }
    }
}

impl Packet {
    pub fn as_ptr(&self) -> *const AVPacket {
        self.raw
    }

    pub fn data(&self) -> &[u8] {
        unsafe {
            let p = &*self.raw;
            if p.data.is_null() || p.size <= 0 {
                &[]
            } else {
                std::slice::from_raw_parts(p.data, p.size as usize)
            }
        }
    }

    pub fn stream_index(&self) -> usize {
        unsafe { (*self.raw).stream_index as usize }
    }

    pub fn pts_ts(&self) -> Option<i64> {
        let v = unsafe { (*self.raw).pts };
        (v != AV_NOPTS_VALUE).then_some(v)
    }

    pub fn dts_ts(&self) -> Option<i64> {
        let v = unsafe { (*self.raw).dts };
        (v != AV_NOPTS_VALUE).then_some(v)
    }

    /// Presentation time in seconds (falls back to dts).
    pub fn pts(&self) -> Option<f64> {
        self.pts_ts().or(self.dts_ts()).map(|t| t as f64 * self.tb)
    }

    /// Decode-order time in seconds (falls back to pts).
    pub fn dts(&self) -> Option<f64> {
        self.dts_ts().or(self.pts_ts()).map(|t| t as f64 * self.tb)
    }

    pub fn duration(&self) -> f64 {
        let d = unsafe { (*self.raw).duration };
        if d > 0 {
            d as f64 * self.tb
        } else {
            0.0
        }
    }

    pub fn is_key(&self) -> bool {
        unsafe { ((*self.raw).flags as u32 & AV_PKT_FLAG_KEY) != 0 }
    }

    pub fn size(&self) -> usize {
        unsafe { (*self.raw).size.max(0) as usize }
    }
}

pub const AV_NOPTS_VALUE: i64 = i64::MIN;

// ---------------------------------------------------------------- codec parameters

/// Owned copy of a stream's AVCodecParameters, safe to hand to decoder threads.
pub struct CodecPar(*mut AVCodecParameters);

unsafe impl Send for CodecPar {}
unsafe impl Sync for CodecPar {}

impl CodecPar {
    fn copy_from(src: *const AVCodecParameters) -> MediaResult<Self> {
        unsafe {
            let mut p = avcodec_parameters_alloc();
            if p.is_null() {
                return Err(MediaError::new("avcodec_parameters_alloc failed"));
            }
            if avcodec_parameters_copy(p, src) < 0 {
                avcodec_parameters_free(&mut p);
                return Err(MediaError::new("avcodec_parameters_copy failed"));
            }
            Ok(CodecPar(p))
        }
    }

    pub fn as_ptr(&self) -> *const AVCodecParameters {
        self.0
    }

    pub fn codec_id(&self) -> AVCodecID {
        unsafe { (*self.0).codec_id }
    }

    pub fn profile(&self) -> i32 {
        unsafe { (*self.0).profile }
    }
}

impl Clone for CodecPar {
    fn clone(&self) -> Self {
        CodecPar::copy_from(self.0).expect("codecpar clone")
    }
}

impl Drop for CodecPar {
    fn drop(&mut self) {
        unsafe { avcodec_parameters_free(&mut self.0) }
    }
}

// ---------------------------------------------------------------- stream description

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Audio,
    Subtitle,
    /// Cover art and other attached pictures.
    Picture,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum AtmosKind {
    #[default]
    None = 0,
    /// TrueHD with an object presentation: real object rendering possible.
    TrueHdObjects = 1,
    /// E-AC-3 with JOC: only the channel-based core is decodable.
    Eac3Joc = 2,
}

#[derive(Clone)]
pub struct StreamInfo {
    pub index: usize,
    pub kind: MediaKind,
    pub par: CodecPar,
    /// Seconds per tick.
    pub tb: f64,
    pub codec: String,
    /// Human description, e.g. "Dolby TrueHD + Dolby Atmos" / "HEVC Main 10".
    pub codec_desc: String,
    pub language: String,
    pub title: String,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_hearing_impaired: bool,
    pub bit_rate: i64,
    // video
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub sar: (i32, i32),
    pub rotation: f64,
    pub bit_depth: u32,
    pub hdr: HdrKind,
    pub dovi_profile: i32,
    pub dovi_compat: i32,
    // audio
    pub channels: u32,
    pub sample_rate: u32,
    pub speakers: Vec<Speaker>,
    pub layout: String,
    pub atmos: AtmosKind,
}

pub struct Chapter {
    pub start: f64,
    pub end: f64,
    pub title: String,
}

pub(crate) fn speaker_of(ch: AVChannel) -> Speaker {
    match ch {
        AVChannel_AV_CHAN_FRONT_LEFT => Speaker::L,
        AVChannel_AV_CHAN_FRONT_RIGHT => Speaker::R,
        AVChannel_AV_CHAN_FRONT_CENTER => Speaker::C,
        AVChannel_AV_CHAN_LOW_FREQUENCY => Speaker::Lfe,
        AVChannel_AV_CHAN_LOW_FREQUENCY_2 => Speaker::Lfe2,
        AVChannel_AV_CHAN_BACK_LEFT => Speaker::Lb,
        AVChannel_AV_CHAN_BACK_RIGHT => Speaker::Rb,
        AVChannel_AV_CHAN_BACK_CENTER => Speaker::Cb,
        AVChannel_AV_CHAN_SIDE_LEFT => Speaker::Ls,
        AVChannel_AV_CHAN_SIDE_RIGHT => Speaker::Rs,
        AVChannel_AV_CHAN_FRONT_LEFT_OF_CENTER => Speaker::Lc,
        AVChannel_AV_CHAN_FRONT_RIGHT_OF_CENTER => Speaker::Rc,
        AVChannel_AV_CHAN_WIDE_LEFT => Speaker::Lw,
        AVChannel_AV_CHAN_WIDE_RIGHT => Speaker::Rw,
        AVChannel_AV_CHAN_SURROUND_DIRECT_LEFT => Speaker::Ls,
        AVChannel_AV_CHAN_SURROUND_DIRECT_RIGHT => Speaker::Rs,
        AVChannel_AV_CHAN_TOP_FRONT_LEFT => Speaker::Ltf,
        AVChannel_AV_CHAN_TOP_FRONT_RIGHT => Speaker::Rtf,
        AVChannel_AV_CHAN_TOP_FRONT_CENTER => Speaker::Ctf,
        AVChannel_AV_CHAN_TOP_SIDE_LEFT => Speaker::Ltm,
        AVChannel_AV_CHAN_TOP_SIDE_RIGHT => Speaker::Rtm,
        AVChannel_AV_CHAN_TOP_CENTER => Speaker::Tc,
        AVChannel_AV_CHAN_TOP_BACK_LEFT => Speaker::Ltr,
        AVChannel_AV_CHAN_TOP_BACK_RIGHT => Speaker::Rtr,
        AVChannel_AV_CHAN_TOP_BACK_CENTER => Speaker::Ctr,
        _ => Speaker::Unknown,
    }
}

/// Speaker list for an FFmpeg channel layout. Legacy "5.1(back)" style layouts
/// (back pair, no side pair) are normalised to side surrounds, which is what
/// the content is mixed for.
pub fn speakers_of(cl: *const AVChannelLayout) -> Vec<Speaker> {
    unsafe {
        let n = (*cl).nb_channels.max(0) as usize;
        let mut v: Vec<Speaker> = (0..n)
            .map(|i| {
                if (*cl).order == AVChannelOrder_AV_CHANNEL_ORDER_UNSPEC {
                    Speaker::Unknown
                } else {
                    speaker_of(av_channel_layout_channel_from_index(cl, i as u32))
                }
            })
            .collect();
        if v.iter().all(|s| *s == Speaker::Unknown) {
            v = default_speakers(n);
        }
        let has_side = v.iter().any(|s| matches!(s, Speaker::Ls | Speaker::Rs));
        let has_back = v.iter().any(|s| matches!(s, Speaker::Lb | Speaker::Rb));
        if has_back && !has_side {
            for s in v.iter_mut() {
                *s = match *s {
                    Speaker::Lb => Speaker::Ls,
                    Speaker::Rb => Speaker::Rs,
                    o => o,
                };
            }
        }
        v
    }
}

/// FFmpeg default order for a bare channel count.
pub fn default_speakers(n: usize) -> Vec<Speaker> {
    use Speaker::*;
    match n {
        1 => vec![C],
        2 => vec![L, R],
        3 => vec![L, R, C],
        4 => vec![L, R, Ls, Rs],
        5 => vec![L, R, C, Ls, Rs],
        6 => vec![L, R, C, Lfe, Ls, Rs],
        7 => vec![L, R, C, Lfe, Cb, Ls, Rs],
        8 => vec![L, R, C, Lfe, Lb, Rb, Ls, Rs],
        _ => vec![Unknown; n],
    }
}

fn codec_description(par: *const AVCodecParameters) -> String {
    unsafe {
        let id = (*par).codec_id;
        let desc = avcodec_descriptor_get(id);
        let long = if desc.is_null() { String::new() } else { cstr((*desc).long_name) };
        let profile = cstr(avcodec_profile_name(id, (*par).profile));
        let base = match id {
            AVCodecID_AV_CODEC_ID_H264 => "H.264".to_string(),
            AVCodecID_AV_CODEC_ID_HEVC => "HEVC".to_string(),
            AVCodecID_AV_CODEC_ID_AV1 => "AV1".to_string(),
            AVCodecID_AV_CODEC_ID_VP9 => "VP9".to_string(),
            AVCodecID_AV_CODEC_ID_VP8 => "VP8".to_string(),
            AVCodecID_AV_CODEC_ID_VVC => "VVC".to_string(),
            AVCodecID_AV_CODEC_ID_MPEG2VIDEO => "MPEG-2".to_string(),
            AVCodecID_AV_CODEC_ID_PRORES => "ProRes".to_string(),
            AVCodecID_AV_CODEC_ID_AAC => "AAC".to_string(),
            AVCodecID_AV_CODEC_ID_AC3 => "Dolby Digital".to_string(),
            AVCodecID_AV_CODEC_ID_EAC3 => "Dolby Digital Plus".to_string(),
            AVCodecID_AV_CODEC_ID_TRUEHD => "Dolby TrueHD".to_string(),
            AVCodecID_AV_CODEC_ID_DTS => "DTS".to_string(),
            AVCodecID_AV_CODEC_ID_FLAC => "FLAC".to_string(),
            AVCodecID_AV_CODEC_ID_OPUS => "Opus".to_string(),
            AVCodecID_AV_CODEC_ID_ALAC => "ALAC".to_string(),
            AVCodecID_AV_CODEC_ID_MP3 => "MP3".to_string(),
            _ => {
                if long.is_empty() {
                    cstr(avcodec_get_name(id))
                } else {
                    long
                }
            }
        };
        if profile.is_empty() {
            return base;
        }
        // FFmpeg's Atmos / DTS profile names are already complete descriptions.
        if profile.starts_with("Dolby") || profile.starts_with("DTS") {
            return profile;
        }
        if base.contains(&profile) {
            base
        } else {
            format!("{base} {profile}")
        }
    }
}

unsafe fn coded_side_data(par: *const AVCodecParameters, ty: AVPacketSideDataType) -> Option<&'static [u8]> {
    let n = (*par).nb_coded_side_data.max(0) as usize;
    for i in 0..n {
        let sd = &*(*par).coded_side_data.add(i);
        if sd.type_ == ty && !sd.data.is_null() && sd.size > 0 {
            return Some(std::slice::from_raw_parts(sd.data, sd.size));
        }
    }
    None
}

unsafe fn describe_stream(st: *mut AVStream) -> MediaResult<StreamInfo> {
    let par = (*st).codecpar;
    let disp = (*st).disposition as u32;
    let kind = match (*par).codec_type {
        AVMediaType_AVMEDIA_TYPE_VIDEO if disp & AV_DISPOSITION_ATTACHED_PIC != 0 => MediaKind::Picture,
        AVMediaType_AVMEDIA_TYPE_VIDEO => MediaKind::Video,
        AVMediaType_AVMEDIA_TYPE_AUDIO => MediaKind::Audio,
        AVMediaType_AVMEDIA_TYPE_SUBTITLE => MediaKind::Subtitle,
        _ => MediaKind::Other,
    };
    let tb = q2d((*st).time_base);
    let mut info = StreamInfo {
        index: (*st).index as usize,
        kind,
        par: CodecPar::copy_from(par)?,
        tb: if tb > 0.0 { tb } else { 1.0 / 1000.0 },
        codec: cstr(avcodec_get_name((*par).codec_id)),
        codec_desc: codec_description(par),
        language: dict_get((*st).metadata, "language"),
        title: dict_get((*st).metadata, "title"),
        is_default: disp & AV_DISPOSITION_DEFAULT != 0,
        is_forced: disp & AV_DISPOSITION_FORCED != 0,
        is_hearing_impaired: disp & AV_DISPOSITION_HEARING_IMPAIRED != 0,
        bit_rate: (*par).bit_rate,
        width: (*par).width.max(0) as u32,
        height: (*par).height.max(0) as u32,
        fps: 0.0,
        sar: (1, 1),
        rotation: 0.0,
        bit_depth: 8,
        hdr: HdrKind::Sdr,
        dovi_profile: -1,
        dovi_compat: -1,
        channels: (*par).ch_layout.nb_channels.max(0) as u32,
        sample_rate: (*par).sample_rate.max(0) as u32,
        speakers: Vec::new(),
        layout: String::new(),
        atmos: AtmosKind::None,
    };
    if info.bit_rate <= 0 {
        let br = dict_get((*st).metadata, "BPS");
        info.bit_rate = br.trim().parse().unwrap_or(0);
    }
    match kind {
        MediaKind::Video => {
            let r = (*st).avg_frame_rate;
            let r = if r.num > 0 && r.den > 0 { r } else { (*st).r_frame_rate };
            info.fps = q2d(r);
            let sar = (*par).sample_aspect_ratio;
            if sar.num > 0 && sar.den > 0 {
                info.sar = (sar.num, sar.den);
            }
            let desc = av_pix_fmt_desc_get((*par).format);
            if !desc.is_null() {
                info.bit_depth = (*desc).comp[0].depth as u32;
            }
            if let Some(m) = coded_side_data(par, AVPacketSideDataType_AV_PKT_DATA_DISPLAYMATRIX) {
                if m.len() >= 36 {
                    let rot = av_display_rotation_get(m.as_ptr() as *const i32);
                    if rot.is_finite() {
                        info.rotation = -rot;
                    }
                }
            }
            info.hdr = match (*par).color_trc {
                AVColorTransferCharacteristic_AVCOL_TRC_SMPTE2084 => HdrKind::Hdr10,
                AVColorTransferCharacteristic_AVCOL_TRC_ARIB_STD_B67 => HdrKind::Hlg,
                _ => HdrKind::Sdr,
            };
            if coded_side_data(par, AVPacketSideDataType_AV_PKT_DATA_DYNAMIC_HDR10_PLUS).is_some() {
                info.hdr = HdrKind::Hdr10Plus;
            }
            if let Some(d) = coded_side_data(par, AVPacketSideDataType_AV_PKT_DATA_DOVI_CONF) {
                if d.len() >= std::mem::size_of::<AVDOVIDecoderConfigurationRecord>() {
                    let rec = &*(d.as_ptr() as *const AVDOVIDecoderConfigurationRecord);
                    info.dovi_profile = rec.dv_profile as i32;
                    info.dovi_compat = rec.dv_bl_signal_compatibility_id as i32;
                    info.hdr = HdrKind::DolbyVision;
                }
            }
        }
        MediaKind::Audio => {
            info.speakers = speakers_of(&(*par).ch_layout);
            info.layout = layout_name(&info.speakers);
            let profile = (*par).profile as u32;
            info.atmos = match (*par).codec_id {
                AVCodecID_AV_CODEC_ID_TRUEHD if profile == AV_PROFILE_TRUEHD_ATMOS => AtmosKind::TrueHdObjects,
                AVCodecID_AV_CODEC_ID_EAC3 if profile == AV_PROFILE_EAC3_DDP_ATMOS => AtmosKind::Eac3Joc,
                _ => AtmosKind::None,
            };
        }
        _ => {}
    }
    Ok(info)
}

// ---------------------------------------------------------------- demuxer

pub struct Demuxer {
    ctx: *mut AVFormatContext,
    /// Raw pointer owned via Box::into_raw so FFmpeg's `opaque` pointer never
    /// aliases a moved `Box<T>` (avoids LLVM `noalias` UB).
    interrupt: *mut Arc<AtomicBool>,
    /// Custom byte source (torrents); its AVIOContext and raw IoCtx are ours to free.
    io: Option<(*mut io::IoCtx, *mut AVIOContext)>,
    streams: Vec<StreamInfo>,
    chapters: Vec<Chapter>,
    pub duration: f64,
    pub start_time: f64,
    pub bit_rate: i64,
    pub format_name: String,
    pub title: String,
    pub seekable: bool,
}

unsafe impl Send for Demuxer {}

unsafe extern "C" fn interrupt_cb(opaque: *mut c_void) -> c_int {
    if opaque.is_null() {
        return 0;
    }
    let flag = &*(opaque as *const Arc<AtomicBool>);
    flag.load(Ordering::Relaxed) as c_int
}

impl Drop for Demuxer {
    fn drop(&mut self) {
        unsafe {
            avformat_close_input(&mut self.ctx);
            if let Some((io_ptr, pb)) = self.io.take() {
                io::free(pb);
                drop(Box::from_raw(io_ptr));
            }
            if !self.interrupt.is_null() {
                drop(Box::from_raw(self.interrupt));
                self.interrupt = ptr::null_mut();
            }
        }
    }
}

impl Demuxer {
    /// Open a file path or URL. `interrupt` aborts blocking I/O when set.
    pub fn open(url: &str, interrupt: Arc<AtomicBool>) -> MediaResult<Demuxer> {
        Self::open_with(url, interrupt, None)
    }

    /// Open a custom byte source; `name` is only a format hint (extension).
    /// `skip` makes a blocked read give up so a pending seek runs at once.
    pub fn open_source(
        name: &str,
        src: Box<dyn MediaSource>,
        interrupt: Arc<AtomicBool>,
        skip: Arc<AtomicBool>,
    ) -> MediaResult<Demuxer> {
        let io = io::IoCtx::new(src, interrupt.clone(), skip);
        Self::open_with(name, interrupt, Some(io))
    }

    fn open_with(url: &str, interrupt: Arc<AtomicBool>, mut io: Option<Box<io::IoCtx>>) -> MediaResult<Demuxer> {
        unsafe {
            av_log_set_level(AV_LOG_ERROR as i32);
            let curl = CString::new(url).map_err(|_| MediaError::new("path contains NUL"))?;
            let mut ctx = avformat_alloc_context();
            if ctx.is_null() {
                return Err(MediaError::new("avformat_alloc_context failed"));
            }
            let interrupt_ptr = Box::into_raw(Box::new(interrupt));
            (*ctx).interrupt_callback.callback = Some(interrupt_cb);
            (*ctx).interrupt_callback.opaque = interrupt_ptr as *mut c_void;

            let mut io_ptr: *mut io::IoCtx = ptr::null_mut();
            let mut pb: *mut AVIOContext = ptr::null_mut();
            if let Some(io_box) = io.take() {
                io_ptr = Box::into_raw(io_box);
                pb = (*io_ptr).alloc();
                if pb.is_null() {
                    avformat_free_context(ctx);
                    drop(Box::from_raw(io_ptr));
                    drop(Box::from_raw(interrupt_ptr));
                    return Err(MediaError::new("avio_alloc_context failed"));
                }
                (*ctx).pb = pb;
            }

            let mut opts: *mut AVDictionary = ptr::null_mut();
            let is_net = io_ptr.is_null() && url.contains("://") && !url.starts_with("file://");
            if is_net {
                let set = |o: &mut *mut AVDictionary, k: &str, v: &str| {
                    let k = CString::new(k).unwrap();
                    let v = CString::new(v).unwrap();
                    av_dict_set(o, k.as_ptr(), v.as_ptr(), 0);
                };
                set(&mut opts, "reconnect", "1");
                set(&mut opts, "reconnect_streamed", "1");
                set(&mut opts, "rw_timeout", "15000000");
                set(&mut opts, "user_agent", "Epidaurus/0.2");
            }
            let ret = avformat_open_input(&mut ctx, curl.as_ptr(), ptr::null(), &mut opts);
            av_dict_free(&mut opts);
            if ret < 0 {
                io::free(pb);
                if !io_ptr.is_null() {
                    drop(Box::from_raw(io_ptr));
                }
                drop(Box::from_raw(interrupt_ptr));
                return Err(av_error("cannot open", ret));
            }
            let ret = avformat_find_stream_info(ctx, ptr::null_mut());
            if ret < 0 {
                avformat_close_input(&mut ctx);
                io::free(pb);
                if !io_ptr.is_null() {
                    drop(Box::from_raw(io_ptr));
                }
                drop(Box::from_raw(interrupt_ptr));
                return Err(av_error("cannot read stream info", ret));
            }

            let mut streams = Vec::new();
            for i in 0..(*ctx).nb_streams as usize {
                let st = *(*ctx).streams.add(i);
                if st.is_null() || (*st).codecpar.is_null() {
                    continue;
                }
                match describe_stream(st) {
                    Ok(info) => streams.push(info),
                    Err(e) => {
                        avformat_close_input(&mut ctx);
                        io::free(pb);
                        if !io_ptr.is_null() {
                            drop(Box::from_raw(io_ptr));
                        }
                        drop(Box::from_raw(interrupt_ptr));
                        return Err(e);
                    }
                }
            }

            let mut chapters = Vec::new();
            for i in 0..(*ctx).nb_chapters as usize {
                let ch = *(*ctx).chapters.add(i);
                if ch.is_null() {
                    continue;
                }
                let tb = q2d((*ch).time_base);
                chapters.push(Chapter {
                    start: (*ch).start as f64 * tb,
                    end: (*ch).end as f64 * tb,
                    title: dict_get((*ch).metadata, "title"),
                });
            }

            let duration = if (*ctx).duration != AV_NOPTS_VALUE && (*ctx).duration > 0 {
                (*ctx).duration as f64 / AV_TIME_BASE as f64
            } else {
                0.0
            };
            let start_time = if (*ctx).start_time != AV_NOPTS_VALUE {
                (*ctx).start_time as f64 / AV_TIME_BASE as f64
            } else {
                0.0
            };
            let pb = (*ctx).pb;
            let seekable = !pb.is_null() && ((*pb).seekable & AVIO_SEEKABLE_NORMAL as i32) != 0 && duration > 0.0;
            Ok(Demuxer {
                format_name: cstr((*(*ctx).iformat).name),
                title: dict_get((*ctx).metadata, "title"),
                bit_rate: (*ctx).bit_rate,
                ctx,
                interrupt: interrupt_ptr,
                io: if io_ptr.is_null() { None } else { Some((io_ptr, pb)) },
                streams,
                chapters,
                duration,
                start_time,
                seekable,
            })
        }
    }

    pub fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }

    pub fn stream(&self, index: usize) -> Option<&StreamInfo> {
        self.streams.iter().find(|s| s.index == index)
    }

    pub fn chapters(&self) -> &[Chapter] {
        &self.chapters
    }

    /// Cover art bytes (JPEG/PNG) if the file has an attached picture.
    pub fn attached_picture(&self) -> Option<Vec<u8>> {
        let s = self.streams.iter().find(|s| s.kind == MediaKind::Picture)?;
        unsafe {
            let st = *(*self.ctx).streams.add(s.index);
            let pkt = &(*st).attached_pic;
            if pkt.data.is_null() || pkt.size <= 0 {
                return None;
            }
            Some(std::slice::from_raw_parts(pkt.data, pkt.size as usize).to_vec())
        }
    }

    /// Only read packets of `wanted` streams (plus every subtitle stream, which
    /// are cheap and make subtitle switching instant).
    pub fn set_active(&mut self, wanted: &[usize]) {
        unsafe {
            for s in &self.streams {
                let st = *(*self.ctx).streams.add(s.index);
                let keep = wanted.contains(&s.index) || s.kind == MediaKind::Subtitle;
                (*st).discard = if keep { AVDiscard_AVDISCARD_DEFAULT } else { AVDiscard_AVDISCARD_ALL };
            }
        }
    }

    /// Next packet, `Ok(None)` at end of stream.
    pub fn read(&mut self) -> MediaResult<Option<Packet>> {
        unsafe {
            let mut pkt = av_packet_alloc();
            if pkt.is_null() {
                return Err(MediaError::new("av_packet_alloc failed"));
            }
            let ret = av_read_frame(self.ctx, pkt);
            if ret < 0 {
                av_packet_free(&mut pkt);
                if let Some((io_ptr, pb)) = self.io {
                    if (*io_ptr).aborted {
                        // A seek is pending: forget the aborted read so the
                        // context is usable again after seeking.
                        (*io_ptr).aborted = false;
                        (*pb).error = 0;
                        (*pb).eof_reached = 0;
                        return Err(MediaError::new(INTERRUPTED));
                    }
                }
                if ret == AVERROR_EOF || (!(*self.ctx).pb.is_null() && avio_feof((*self.ctx).pb) != 0) {
                    return Ok(None);
                }
                return Err(av_error("read error", ret));
            }
            let idx = (*pkt).stream_index as usize;
            let tb = self.stream(idx).map(|s| s.tb).unwrap_or(1.0 / 1000.0);
            Ok(Some(Packet { raw: pkt, tb }))
        }
    }

    /// Seek to the keyframe at or before `seconds` (media time).
    pub fn seek(&mut self, seconds: f64) -> MediaResult<()> {
        unsafe {
            if let Some((io_ptr, pb)) = self.io {
                (*io_ptr).aborted = false;
                (*pb).error = 0;
                (*pb).eof_reached = 0;
            }
            let check_aborted = |io: Option<(*mut io::IoCtx, *mut AVIOContext)>| -> bool {
                if let Some((io_ptr, pb)) = io {
                    if (*io_ptr).aborted {
                        (*io_ptr).aborted = false;
                        (*pb).error = 0;
                        (*pb).eof_reached = 0;
                        return true;
                    }
                }
                false
            };
            // Formats without an index (MPEG-PS/TS, raw streams) seek by
            // bisecting timestamps and can land after the target; back off so
            // the decoder can roll forward to the exact frame.
            let indexed = ((*(*self.ctx).iformat).flags as u32 & AVFMT_GENERIC_INDEX) == 0
                && !matches!(self.format_name.as_str(), "mpeg" | "mpegts" | "mpegvideo" | "h264" | "hevc" | "vvc");
            let margin = if indexed { 0.0 } else { 1.0 };
            let ts = (((seconds - margin).max(0.0) + self.start_time) * AV_TIME_BASE as f64) as i64;
            let mut ret = avformat_seek_file(self.ctx, -1, i64::MIN, ts, ts, 0);
            if ret < 0 {
                if check_aborted(self.io) {
                    return Err(MediaError::new(INTERRUPTED));
                }
                ret = av_seek_frame(self.ctx, -1, ts, AVSEEK_FLAG_BACKWARD as c_int);
            }
            if ret < 0 {
                if check_aborted(self.io) {
                    return Err(MediaError::new(INTERRUPTED));
                }
                ret = av_seek_frame(self.ctx, -1, ts, (AVSEEK_FLAG_BACKWARD | AVSEEK_FLAG_ANY) as c_int);
            }
            if ret < 0 {
                if check_aborted(self.io) {
                    return Err(MediaError::new(INTERRUPTED));
                }
                return Err(av_error("seek failed", ret));
            }
            Ok(())
        }
    }

    pub fn interrupt_flag(&self) -> Arc<AtomicBool> {
        unsafe { (*self.interrupt).clone() }
    }
}
