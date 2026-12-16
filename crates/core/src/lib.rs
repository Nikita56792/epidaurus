//! C ABI of the media core (see ffi/realplayer.h).
#![allow(non_camel_case_types)]
#![allow(clippy::missing_safety_doc)]

mod engine;
mod queues;
mod subs;
pub mod torrent;

use std::ffi::{c_void, CStr, CString};
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

use engine::{parse_atmos, parse_upmix, Engine, EventFn, Options};
use queues::lock;
use realgame_demux::{AtmosKind, MediaKind};
use realgame_demux::subtitle::SubRect;
use realgame_types::Speaker;

pub use engine::{EV_AUDIO_FORMAT, EV_ERROR, EV_SEEK_DONE, EV_TRACKS, EV_VIDEO_DECODER};

pub struct rp_player {
    eng: Engine,
    sub_text: Mutex<CString>,
    sub_rects: Mutex<Vec<SubRect>>,
}

fn guard<T>(default: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(default)
}

pub(crate) fn write_str(dst: &mut [c_char], s: &str) {
    if dst.is_empty() {
        return;
    }
    // never cut a UTF-8 sequence in half
    let mut n = s.len().min(dst.len() - 1);
    while n > 0 && !s.is_char_boundary(n) {
        n -= 1;
    }
    for (d, b) in dst.iter_mut().zip(s.as_bytes()[..n].iter()) {
        *d = *b as c_char;
    }
    dst[n] = 0;
}

unsafe fn write_err(err: *mut c_char, len: i32, msg: &str) {
    if !err.is_null() && len > 0 {
        write_str(std::slice::from_raw_parts_mut(err, len as usize), msg);
    }
}

pub(crate) unsafe fn cstr<'a>(s: *const c_char) -> &'a str {
    if s.is_null() {
        ""
    } else {
        CStr::from_ptr(s).to_str().unwrap_or("")
    }
}

unsafe fn player<'a>(p: *mut rp_player) -> Option<&'a rp_player> {
    p.as_ref()
}

// ---------------------------------------------------------------- lifecycle

#[no_mangle]
pub unsafe extern "C" fn rp_open(url: *const c_char, options: *const c_char, err: *mut c_char, err_len: i32) -> *mut rp_player {
    guard(ptr::null_mut(), || {
        let url = cstr(url);
        if url.is_empty() {
            write_err(err, err_len, "empty path");
            return ptr::null_mut();
        }
        match Engine::open(url, Options::parse(cstr(options))) {
            Ok(eng) => Box::into_raw(Box::new(rp_player {
                eng,
                sub_text: Mutex::new(CString::default()),
                sub_rects: Mutex::new(Vec::new()),
            })),
            Err(e) => {
                write_err(err, err_len, &e.to_string());
                ptr::null_mut()
            }
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn rp_close(p: *mut rp_player) {
    if p.is_null() {
        return;
    }
    let b = Box::from_raw(p);
    let _ = catch_unwind(AssertUnwindSafe(|| b.eng.close()));
    drop(b);
}

#[no_mangle]
pub unsafe extern "C" fn rp_set_event_cb(p: *mut rp_player, cb: Option<EventFn>, ctx: *mut c_void) {
    if let Some(p) = player(p) {
        guard((), || p.eng.set_events(cb, ctx as usize));
    }
}

#[no_mangle]
pub unsafe extern "C" fn rp_start(p: *mut rp_player) {
    if let Some(p) = player(p) {
        guard((), || p.eng.start());
    }
}

// ---------------------------------------------------------------- info

#[repr(C)]
pub struct rp_media_info {
    pub duration: f64,
    pub start_time: f64,
    pub bit_rate: i64,
    pub seekable: i32,
    pub chapter_count: i32,
    pub has_video: i32,
    pub has_audio: i32,
    pub format: [c_char; 48],
    pub title: [c_char; 256],
}

#[no_mangle]
pub unsafe extern "C" fn rp_get_media_info(p: *mut rp_player, out: *mut rp_media_info) -> i32 {
    let (Some(p), Some(o)) = (player(p), out.as_mut()) else { return -1 };
    guard(-1, || {
        let sh = &p.eng.sh;
        let sel = *lock(&sh.sel);
        o.duration = sh.duration;
        o.start_time = sh.start_time;
        o.bit_rate = sh.bit_rate;
        o.seekable = sh.seekable as i32;
        o.chapter_count = sh.chapters.len() as i32;
        o.has_video = sel.video.is_some() as i32;
        o.has_audio = sel.audio.is_some() as i32;
        write_str(&mut o.format, &sh.format_name);
        write_str(&mut o.title, &sh.title);
        0
    })
}

#[no_mangle]
pub unsafe extern "C" fn rp_get_chapter(p: *mut rp_player, index: i32, start: *mut f64, title: *mut c_char, title_len: i32) -> i32 {
    let Some(p) = player(p) else { return -1 };
    if index < 0 {
        return -1;
    }
    guard(-1, || {
        let Some((s, t)) = p.eng.sh.chapters.get(index as usize) else { return -1 };
        if let Some(start) = start.as_mut() {
            *start = *s;
        }
        write_err(title, title_len, t);
        0
    })
}

#[no_mangle]
pub unsafe extern "C" fn rp_get_cover(p: *mut rp_player, data: *mut *const u8, len: *mut i64) -> i32 {
    let Some(p) = player(p) else { return 0 };
    match &p.eng.sh.cover {
        Some(c) if !data.is_null() && !len.is_null() => {
            *data = c.as_ptr();
            *len = c.len() as i64;
            1
        }
        _ => 0,
    }
}

#[repr(C)]
pub struct rp_track {
    pub id: i32,
    pub type_: i32,
    pub selected: i32,
    pub is_default: i32,
    pub is_forced: i32,
    pub is_external: i32,
    pub codec: [c_char; 32],
    pub codec_desc: [c_char; 96],
    pub language: [c_char; 16],
    pub title: [c_char; 192],
    pub bit_rate: i64,
    pub channels: i32,
    pub sample_rate: i32,
    pub atmos: i32,
    pub layout: [c_char; 24],
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    pub hdr: i32,
    pub dovi_profile: i32,
    pub bit_depth: i32,
    pub rotation: f64,
    pub sar_num: i32,
    pub sar_den: i32,
}

fn kind_type(k: MediaKind) -> i32 {
    match k {
        MediaKind::Video => 0,
        MediaKind::Audio => 1,
        MediaKind::Subtitle => 2,
        _ => -1,
    }
}

#[no_mangle]
pub unsafe extern "C" fn rp_track_count(p: *mut rp_player) -> i32 {
    let Some(p) = player(p) else { return 0 };
    let sh = &p.eng.sh;
    (sh.streams.iter().filter(|s| kind_type(s.kind) >= 0).count() + lock(&sh.ext_subs).len()) as i32
}

#[no_mangle]
pub unsafe extern "C" fn rp_get_track(p: *mut rp_player, index: i32, out: *mut rp_track) -> i32 {
    let (Some(p), Some(o)) = (player(p), out.as_mut()) else { return -1 };
    if index < 0 {
        return -1;
    }
    guard(-1, || {
        ptr::write_bytes(o as *mut rp_track, 0, 1);
        let sh = &p.eng.sh;
        let sel = *lock(&sh.sel);
        let embedded: Vec<_> = sh.streams.iter().filter(|s| kind_type(s.kind) >= 0).collect();
        let i = index as usize;
        if let Some(s) = embedded.get(i) {
            o.id = s.index as i32;
            o.type_ = kind_type(s.kind);
            o.selected = match s.kind {
                MediaKind::Video => sel.video == Some(s.index),
                MediaKind::Audio => sel.audio == Some(s.index),
                _ => sel.sub == Some(s.index as i32),
            } as i32;
            o.is_default = s.is_default as i32;
            o.is_forced = s.is_forced as i32;
            write_str(&mut o.codec, &s.codec);
            write_str(&mut o.codec_desc, &s.codec_desc);
            write_str(&mut o.language, &s.language);
            write_str(&mut o.title, &s.title);
            o.bit_rate = s.bit_rate;
            o.channels = s.channels as i32;
            o.sample_rate = s.sample_rate as i32;
            o.atmos = match s.atmos {
                AtmosKind::None => 0,
                AtmosKind::TrueHdObjects => 1,
                AtmosKind::Eac3Joc => 2,
            };
            write_str(&mut o.layout, &s.layout);
            o.width = s.width as i32;
            o.height = s.height as i32;
            o.fps = s.fps;
            o.hdr = s.hdr as i32;
            o.dovi_profile = s.dovi_profile;
            o.bit_depth = s.bit_depth as i32;
            o.rotation = s.rotation;
            o.sar_num = s.sar.0;
            o.sar_den = s.sar.1;
            return 0;
        }
        let ext = lock(&sh.ext_subs);
        let Some(e) = ext.get(i - embedded.len()) else { return -1 };
        o.id = e.id;
        o.type_ = 2;
        o.selected = (sel.sub == Some(e.id)) as i32;
        o.is_external = 1;
        write_str(&mut o.codec, &e.codec);
        write_str(&mut o.codec_desc, &e.codec);
        write_str(&mut o.title, &e.title);
        o.dovi_profile = -1;
        0
    })
}

#[no_mangle]
pub unsafe extern "C" fn rp_select_track(p: *mut rp_player, type_: i32, id: i32, position: f64) -> i32 {
    let Some(p) = player(p) else { return -1 };
    let kind = match type_ {
        0 => MediaKind::Video,
        1 => MediaKind::Audio,
        2 => MediaKind::Subtitle,
        _ => return -1,
    };
    guard(-1, || if p.eng.select(kind, id, position) { 0 } else { -1 })
}

#[no_mangle]
pub unsafe extern "C" fn rp_add_subtitle_file(p: *mut rp_player, path: *const c_char, err: *mut c_char, err_len: i32) -> i32 {
    let Some(p) = player(p) else { return -1 };
    guard(-1, || match p.eng.add_subtitle_file(cstr(path)) {
        Ok(id) => id,
        Err(e) => {
            write_err(err, err_len, &e.to_string());
            -1
        }
    })
}

// ---------------------------------------------------------------- transport

#[no_mangle]
pub unsafe extern "C" fn rp_seek(p: *mut rp_player, seconds: f64, exact: i32) -> u64 {
    let Some(p) = player(p) else { return 0 };
    guard(0, || p.eng.seek(seconds, exact != 0))
}

#[no_mangle]
pub unsafe extern "C" fn rp_serial(p: *mut rp_player) -> u64 {
    player(p).map(|p| p.eng.sh.serial.load(Ordering::Acquire)).unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn rp_set_atmos_mode(p: *mut rp_player, mode: *const c_char, position: f64) {
    let Some(p) = player(p) else { return };
    let m = parse_atmos(cstr(mode));
    let changed = {
        let mut o = lock(&p.eng.sh.opts);
        let c = o.atmos != m;
        o.atmos = m;
        c
    };
    if changed {
        let needs_reload = lock(&p.eng.sh.sel)
            .audio
            .and_then(|id| p.eng.sh.stream(id))
            .is_some_and(|s| {
                s.atmos == AtmosKind::TrueHdObjects
                    || (s.channels == 2 && s.atmos == AtmosKind::None && lock(&p.eng.sh.opts).upmix != realgame_audiodec::UpmixMode::Off)
            });
        if needs_reload {
            guard((), || p.eng.reload_audio(position));
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn rp_set_upmix(
    p: *mut rp_player,
    mode: *const c_char,
    width: f32,
    model_path: *const c_char,
    position: f64,
) {
    let Some(p) = player(p) else { return };
    let m = parse_upmix(cstr(mode));
    let w = width.clamp(0.0, 1.0);
    let mp = cstr(model_path).trim().to_string();
    // Width updates live without rebuilding the decoder or seeking.
    p.eng.sh.upmix_width.set(w);
    let changed = {
        let mut o = lock(&p.eng.sh.opts);
        let c = o.upmix != m || (!mp.is_empty() && o.upmix_model != mp);
        o.upmix = m;
        o.upmix_width = w;
        if !mp.is_empty() {
            o.upmix_model = mp;
        }
        c
    };
    if changed {
        let is_stereo = lock(&p.eng.sh.sel)
            .audio
            .and_then(|id| p.eng.sh.stream(id))
            .is_some_and(|s| s.channels == 2 && s.atmos == AtmosKind::None);
        if is_stereo {
            guard((), || p.eng.reload_audio(position));
        }
    }
}

#[no_mangle]
pub extern "C" fn rp_upmix_ai_available() -> i32 {
    realgame_audiodec::ai_compiled_in() as i32
}

#[no_mangle]
pub unsafe extern "C" fn rp_set_drc(p: *mut rp_player, amount: f32, position: f64) {
    let Some(p) = player(p) else { return };
    guard((), || {
        let clamped = amount.clamp(0.0, 1.0);
        let changed = {
            let mut o = lock(&p.eng.sh.opts);
            let c = (o.drc - clamped).abs() > 1e-3;
            o.drc = clamped;
            c
        };
        if changed {
            p.eng.reload_audio(position);
        }
    });
}

// ---------------------------------------------------------------- video

#[repr(C)]
pub struct rp_video_frame {
    pub pixel_buffer: *mut c_void,
    pub pts: f64,
    pub duration: f64,
    pub width: i32,
    pub height: i32,
    pub sar_num: i32,
    pub sar_den: i32,
    pub hdr: i32,
    pub serial: u64,
}

#[no_mangle]
pub unsafe extern "C" fn rp_read_video(p: *mut rp_player, serial: u64, out: *mut rp_video_frame) -> i32 {
    let (Some(p), Some(o)) = (player(p), out.as_mut()) else { return 0 };
    guard(0, || {
        let sh = &p.eng.sh;
        match sh.vfq.pop(serial) {
            Some(f) => {
                o.pts = f.pts;
                o.duration = f.duration;
                o.width = f.width as i32;
                o.height = f.height as i32;
                o.sar_num = f.sar.0;
                o.sar_den = f.sar.1;
                o.hdr = f.hdr as i32;
                o.serial = serial;
                o.pixel_buffer = f.into_raw();
                1
            }
            None if sh.vfq.is_eos(serial) => -1,
            None => 0,
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn rp_peek_video(p: *mut rp_player, serial: u64, pts: *mut f64) -> i32 {
    let Some(p) = player(p) else { return 0 };
    match p.eng.sh.vfq.peek_pts(serial) {
        Some(t) => {
            if let Some(pts) = pts.as_mut() {
                *pts = t;
            }
            1
        }
        None => 0,
    }
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
}

#[no_mangle]
pub unsafe extern "C" fn rp_video_frame_release(f: *mut rp_video_frame) {
    if let Some(f) = f.as_mut() {
        if !f.pixel_buffer.is_null() {
            CFRelease(f.pixel_buffer);
            f.pixel_buffer = ptr::null_mut();
        }
    }
}

// ---------------------------------------------------------------- audio

#[repr(C)]
pub struct rp_audio_format {
    pub channels: i32,
    pub sample_rate: i32,
    pub objects: i32,
    pub version: u32,
    pub labels: [u32; 32],
    pub layout: [c_char; 24],
    pub decoder: [c_char; 96],
}

#[no_mangle]
pub unsafe extern "C" fn rp_get_audio_format(p: *mut rp_player, out: *mut rp_audio_format) -> i32 {
    let (Some(p), Some(o)) = (player(p), out.as_mut()) else { return -1 };
    guard(-1, || {
        let f = lock(&p.eng.sh.audio_fmt).clone();
        if f.channels == 0 {
            return -1;
        }
        o.channels = f.channels as i32;
        o.sample_rate = f.rate as i32;
        o.objects = f.objects as i32;
        o.version = f.version;
        o.labels = [Speaker::Unknown.coreaudio_label(); 32];
        for (d, s) in o.labels.iter_mut().zip(f.layout.iter()) {
            *d = s.coreaudio_label();
        }
        let name = if f.objects { format!("{} objects", f.channels) } else { realgame_types::layout_name(&f.layout) };
        write_str(&mut o.layout, &name);
        write_str(&mut o.decoder, &f.decoder);
        0
    })
}

#[no_mangle]
pub unsafe extern "C" fn rp_read_audio(
    p: *mut rp_player,
    serial: u64,
    planes: *const *mut f32,
    channels: i32,
    frames: i32,
    pts: *mut f64,
    eos: *mut i32,
) -> i32 {
    let Some(p) = player(p) else { return 0 };
    if planes.is_null() || channels <= 0 || frames <= 0 {
        return 0;
    }
    let planes = std::slice::from_raw_parts(planes, channels as usize);
    let (n, t, end) = p.eng.sh.aq.read(planes, frames as usize, serial);
    if let Some(pts) = pts.as_mut() {
        *pts = t;
    }
    if let Some(eos) = eos.as_mut() {
        *eos = end as i32;
    }
    n as i32
}

#[no_mangle]
pub unsafe extern "C" fn rp_audio_buffered(p: *mut rp_player) -> f64 {
    player(p).map(|p| p.eng.sh.aq.buffered()).unwrap_or(0.0)
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct rp_source {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub size: f32,
    pub is_lfe: i32,
    pub is_bed: i32,
    pub active: i32,
}

#[no_mangle]
pub unsafe extern "C" fn rp_get_sources(p: *mut rp_player, out: *mut rp_source, max: i32) -> i32 {
    let Some(p) = player(p) else { return 0 };
    if out.is_null() || max <= 0 {
        return 0;
    }
    let Some(src) = p.eng.sh.aq.sources() else { return 0 };
    let out = std::slice::from_raw_parts_mut(out, max as usize);
    for (o, s) in out.iter_mut().zip(src.iter()) {
        *o = rp_source {
            x: s.x,
            y: s.y,
            z: s.z,
            size: s.size,
            is_lfe: s.is_lfe as i32,
            is_bed: s.is_bed as i32,
            active: s.active as i32,
        };
    }
    src.len().min(max as usize) as i32
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct rp_object {
    pub id: i32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub gain: f32,
    pub level: f32,
    pub is_bed: i32,
}

#[no_mangle]
pub unsafe extern "C" fn rp_get_objects(p: *mut rp_player, t: f64, out: *mut rp_object, max: i32) -> i32 {
    let Some(p) = player(p) else { return 0 };
    if out.is_null() || max <= 0 {
        return 0;
    }
    guard(0, || {
        let mut objs = lock(&p.eng.sh.objects);
        while objs.len() > 2 && objs[1].pts <= t - 1.0 {
            objs.pop_front();
        }
        let idx = objs.partition_point(|s| s.pts <= t);
        let Some(snap) = (if idx > 0 { objs.get(idx - 1) } else { None }) else { return 0 };
        if t - snap.pts > 0.5 {
            return 0;
        }
        let out = std::slice::from_raw_parts_mut(out, max as usize);
        for (o, s) in out.iter_mut().zip(snap.objects.iter()) {
            *o = rp_object { id: s.id, x: s.x, y: s.y, z: s.z, gain: s.gain, level: s.level, is_bed: s.is_bed as i32 };
        }
        snap.objects.len().min(max as usize) as i32
    })
}

// ---------------------------------------------------------------- subtitles

#[repr(C)]
#[derive(Clone, Copy)]
pub struct rp_sub_rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub bgra: *const u8,
}

#[repr(C)]
pub struct rp_subtitle {
    pub active: i32,
    pub text: *const c_char,
    pub align: i32,
    pub rect_count: i32,
    pub rects: [rp_sub_rect; 16],
    pub canvas_w: i32,
    pub canvas_h: i32,
    pub revision: u64,
}

#[no_mangle]
pub unsafe extern "C" fn rp_get_subtitle(p: *mut rp_player, t: f64, out: *mut rp_subtitle) -> i32 {
    let (Some(p), Some(o)) = (player(p), out.as_mut()) else { return 0 };
    guard(0, || {
        ptr::write_bytes(o as *mut rp_subtitle, 0, 1);
        let sh = &p.eng.sh;
        let Some(id) = lock(&sh.sel).sub else {
            lock(&sh.subs).touch_query(t);
            return 0;
        };
        let cues = lock(&sh.subs).active(id, t);
        if cues.is_empty() {
            return 0;
        }
        o.active = 1;
        // revision identifies the visible set of cues (never 0 while active)
        let mut h: u64 = 1469598103934665603;
        let mut mix = |v: u64| {
            h = (h ^ v).wrapping_mul(1099511628211);
        };
        for c in &cues {
            mix(c.start.to_bits());
            mix(c.end.to_bits());
            mix(c.align as u64);
            mix(c.text.len() as u64);
            for &b in c.text.as_bytes() {
                mix(b as u64);
            }
            mix(c.rects.len() as u64);
            for r in &c.rects {
                mix(((r.x as u64) << 32) ^ (r.y as u64 & 0xffff_ffff));
                mix(((r.w as u64) << 32) ^ (r.h as u64 & 0xffff_ffff));
                mix(r.bgra.len() as u64);
            }
        }
        o.revision = if h == 0 { 1 } else { h };
        let text: Vec<&str> = cues.iter().filter(|c| !c.text.is_empty() && c.rects.is_empty()).map(|c| c.text.as_str()).collect();
        let mut st = lock(&p.sub_text);
        *st = CString::new(text.join("\n").replace('\0', "")).unwrap_or_default();
        o.text = st.as_ptr();
        o.align = cues.iter().rev().find(|c| !c.text.is_empty()).map(|c| c.align).unwrap_or(2);
        let mut rects = lock(&p.sub_rects);
        rects.clear();
        for c in &cues {
            if !c.rects.is_empty() {
                o.canvas_w = c.canvas.0;
                o.canvas_h = c.canvas.1;
                rects.extend(c.rects.iter().cloned());
            }
        }
        rects.truncate(16);
        o.rect_count = rects.len() as i32;
        for (d, r) in o.rects.iter_mut().zip(rects.iter()) {
            *d = rp_sub_rect { x: r.x, y: r.y, w: r.w, h: r.h, bgra: r.bgra.as_ptr() };
        }
        1
    })
}

// ---------------------------------------------------------------- stats

#[repr(C)]
pub struct rp_stats {
    pub video_decoder: [c_char; 48],
    pub video_hw: i32,
    pub frames_decoded: i64,
    pub frames_dropped: i64,
    pub video_queue: f64,
    pub audio_queue: f64,
    pub buffered: f64,
    pub source_eof: i32,
    pub source_size: i64,
    pub download_ahead: i64,
}

#[no_mangle]
pub unsafe extern "C" fn rp_get_stats(p: *mut rp_player, out: *mut rp_stats) -> i32 {
    let (Some(p), Some(o)) = (player(p), out.as_mut()) else { return -1 };
    let sh = &p.eng.sh;
    write_str(&mut o.video_decoder, &lock(&sh.video_decoder));
    o.video_hw = sh.video_hw.load(Ordering::Acquire) as i32;
    o.frames_decoded = sh.stats.frames_decoded.load(Ordering::Relaxed) as i64;
    o.frames_dropped = sh.stats.frames_dropped.load(Ordering::Relaxed) as i64;
    o.video_queue = sh.vfq.span();
    o.audio_queue = sh.aq.buffered();
    o.buffered = sh.buffered_ahead();
    o.source_eof = sh.source_eof.load(Ordering::Acquire) as i32;
    match &sh.torrent {
        Some(t) => {
            o.source_size = t.size as i64;
            o.download_ahead = t.ahead() as i64;
        }
        None => {
            o.source_size = -1;
            o.download_ahead = -1;
        }
    }
    0
}
