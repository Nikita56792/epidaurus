#![allow(non_upper_case_globals)]
//! Generic FFmpeg audio decoding to planar f32.

use std::ffi::CString;
use std::ptr;

use realgame_demux::{av_error, speakers_of, CodecPar, Packet, AVERROR_EAGAIN, AVERROR_EOF, AV_NOPTS_VALUE};
use realgame_ffmpeg::*;
use realgame_types::{AudioChunk, MediaError, MediaResult, Speaker};

use crate::AudioDecode;

pub struct FfAudioDecoder {
    ctx: *mut AVCodecContext,
    frame: *mut AVFrame,
    tb: f64,
    next_pts: Option<f64>,
    name: String,
    layout_hint: Vec<Speaker>,
}

unsafe impl Send for FfAudioDecoder {}

impl Drop for FfAudioDecoder {
    fn drop(&mut self) {
        unsafe {
            av_frame_free(&mut self.frame);
            avcodec_free_context(&mut self.ctx);
        }
    }
}

impl FfAudioDecoder {
    /// `drc` 0..1 scales AC-3/E-AC-3 dynamic range compression (0 = full range).
    pub fn new(par: &CodecPar, tb: f64, drc: f32, layout_hint: Vec<Speaker>) -> MediaResult<Self> {
        unsafe {
            let codec = avcodec_find_decoder(par.codec_id());
            if codec.is_null() {
                return Err(MediaError::new(format!(
                    "no audio decoder for {}",
                    std::ffi::CStr::from_ptr(avcodec_get_name(par.codec_id())).to_string_lossy()
                )));
            }
            let mut ctx = avcodec_alloc_context3(codec);
            if ctx.is_null() || avcodec_parameters_to_context(ctx, par.as_ptr()) < 0 {
                avcodec_free_context(&mut ctx);
                return Err(MediaError::new("audio decoder setup failed"));
            }
            (*ctx).pkt_timebase = av_d2q(tb, 1 << 30);
            (*ctx).thread_count = 1;
            let mut opts: *mut AVDictionary = ptr::null_mut();
            let k = CString::new("drc_scale").unwrap();
            let v = CString::new(format!("{drc}")).unwrap();
            av_dict_set(&mut opts, k.as_ptr(), v.as_ptr(), 0);
            let ret = avcodec_open2(ctx, codec, &mut opts);
            av_dict_free(&mut opts);
            if ret < 0 {
                avcodec_free_context(&mut ctx);
                return Err(av_error("cannot open audio decoder", ret));
            }
            let raw_name = if !(*codec).long_name.is_null() { (*codec).long_name } else { (*codec).name };
            let name = if !raw_name.is_null() {
                std::ffi::CStr::from_ptr(raw_name).to_string_lossy().into_owned()
            } else {
                "audio".into()
            };
            let frame = av_frame_alloc();
            if frame.is_null() {
                avcodec_free_context(&mut ctx);
                return Err(MediaError::new("av_frame_alloc failed"));
            }
            Ok(FfAudioDecoder { ctx, frame, tb, next_pts: None, name, layout_hint })
        }
    }

    unsafe fn receive_all(&mut self, out: &mut Vec<AudioChunk>) -> MediaResult<()> {
        loop {
            let ret = avcodec_receive_frame(self.ctx, self.frame);
            if ret == AVERROR_EAGAIN || ret == AVERROR_EOF {
                return Ok(());
            }
            if ret < 0 {
                return Err(av_error("audio decode", ret));
            }
            if let Some(c) = self.convert() {
                out.push(c);
            }
            av_frame_unref(self.frame);
        }
    }

    unsafe fn convert(&mut self) -> Option<AudioChunk> {
        let f = &*self.frame;
        let n = f.nb_samples.max(0) as usize;
        let ch = f.ch_layout.nb_channels.max(0) as usize;
        if n == 0 || ch == 0 {
            return None;
        }
        let rate = if f.sample_rate > 0 { f.sample_rate as u32 } else { (*self.ctx).sample_rate.max(1) as u32 };
        let ts = if f.best_effort_timestamp != AV_NOPTS_VALUE { f.best_effort_timestamp } else { f.pts };
        let mut pts = if ts != AV_NOPTS_VALUE { ts as f64 * self.tb } else { self.next_pts.unwrap_or(0.0) };
        // Keep the timeline continuous: tiny rounding jitter between container
        // timestamps and sample counts would otherwise wobble the audio clock.
        if let Some(np) = self.next_pts {
            if (pts - np).abs() < 0.015 {
                pts = np;
            }
        }
        self.next_pts = Some(pts + n as f64 / rate as f64);

        let mut layout = speakers_of(&f.ch_layout);
        if layout.len() != ch {
            layout = realgame_demux::default_speakers(ch);
        }
        if layout.iter().all(|s| *s == Speaker::Unknown) && self.layout_hint.len() == ch {
            layout = self.layout_hint.clone();
        }

        let planar = av_sample_fmt_is_planar(f.format) != 0;
        let fmt = av_get_packed_sample_fmt(f.format);
        let mut planes = vec![vec![0f32; n]; ch];
        for (c, plane) in planes.iter_mut().enumerate() {
            let (base, stride) = if planar {
                (*f.extended_data.add(c) as *const u8, 1usize)
            } else {
                (*f.extended_data as *const u8, ch)
            };
            let off = if planar { 0 } else { c };
            match fmt {
                AVSampleFormat_AV_SAMPLE_FMT_FLT => {
                    let s = base as *const f32;
                    for (i, d) in plane.iter_mut().enumerate() {
                        *d = *s.add(i * stride + off);
                    }
                }
                AVSampleFormat_AV_SAMPLE_FMT_S16 => {
                    let s = base as *const i16;
                    for (i, d) in plane.iter_mut().enumerate() {
                        *d = *s.add(i * stride + off) as f32 / 32768.0;
                    }
                }
                AVSampleFormat_AV_SAMPLE_FMT_S32 => {
                    let s = base as *const i32;
                    for (i, d) in plane.iter_mut().enumerate() {
                        *d = *s.add(i * stride + off) as f32 / 2_147_483_648.0;
                    }
                }
                AVSampleFormat_AV_SAMPLE_FMT_DBL => {
                    let s = base as *const f64;
                    for (i, d) in plane.iter_mut().enumerate() {
                        *d = *s.add(i * stride + off) as f32;
                    }
                }
                AVSampleFormat_AV_SAMPLE_FMT_U8 => {
                    let s = base;
                    for (i, d) in plane.iter_mut().enumerate() {
                        *d = (*s.add(i * stride + off) as f32 - 128.0) / 128.0;
                    }
                }
                AVSampleFormat_AV_SAMPLE_FMT_S64 => {
                    let s = base as *const i64;
                    for (i, d) in plane.iter_mut().enumerate() {
                        *d = (*s.add(i * stride + off) as f64 / 9.223_372_036_854_776e18) as f32;
                    }
                }
                _ => {}
            }
        }
        Some(AudioChunk { planes, frames: n, sample_rate: rate, pts, layout, sources: None })
    }
}

impl AudioDecode for FfAudioDecoder {
    fn decode(&mut self, pkt: &Packet, out: &mut Vec<AudioChunk>) -> MediaResult<()> {
        unsafe {
            loop {
                let ret = avcodec_send_packet(self.ctx, pkt.as_ptr());
                if ret == AVERROR_EAGAIN {
                    self.receive_all(out)?;
                    continue;
                }
                if ret < 0 && ret != AVERROR_EOF {
                    // Corrupt or mid-stream packets after a seek are recoverable.
                    let _ = self.receive_all(out);
                    return Ok(());
                }
                break;
            }
            self.receive_all(out)
        }
    }

    fn drain(&mut self, out: &mut Vec<AudioChunk>) {
        unsafe {
            avcodec_send_packet(self.ctx, ptr::null());
            let _ = self.receive_all(out);
            avcodec_flush_buffers(self.ctx);
        }
        self.next_pts = None;
    }

    fn flush(&mut self) {
        unsafe { avcodec_flush_buffers(self.ctx) }
        self.next_pts = None;
    }

    fn name(&self) -> String {
        self.name.clone()
    }
}
