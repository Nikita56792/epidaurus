//! Playback engine: demux thread → packet queues → decoder threads →
//! decoded queues read by the app. The app owns the clock; the engine only
//! keeps the queues full and handles seeks/track switches.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use realgame_audiodec::{AtmosMode, AudioDecode, AudioOptions, LiveWidth, UpmixMode};
use realgame_demux::subtitle::{load_subtitle_file, SubtitleDecoder};
use realgame_demux::{Demuxer, MediaKind, StreamInfo, INTERRUPTED};
use realgame_types::{AudioChunk, MediaError, MediaResult, ObjectSnapshot, Speaker};
use realgame_videodec::VideoDecoder;

use crate::queues::{lock, AudioQueue, Flush, FrameQueue, PacketQueue, PktItem};
use crate::subs::SubStore;

pub const EV_ERROR: i32 = 1;
pub const EV_SEEK_DONE: i32 = 2;
pub const EV_AUDIO_FORMAT: i32 = 3;
pub const EV_TRACKS: i32 = 4;
pub const EV_VIDEO_DECODER: i32 = 5;

/// Decoded audio kept ahead of the output (expanded when AI chunked upmix runs).
const AUDIO_AHEAD: f64 = 1.0;
const AUDIO_AHEAD_AI: f64 = 8.0;
const MAX_QUEUE_BYTES: usize = 256 << 20;

pub type EventFn = extern "C" fn(*mut std::ffi::c_void, i32, *const std::os::raw::c_char);

#[derive(Clone)]
pub struct Options {
    pub alang: Vec<String>,
    pub slang: Vec<String>,
    pub hwdec: bool,
    pub atmos: AtmosMode,
    pub drc: f32,
    pub upmix: UpmixMode,
    pub upmix_width: f32,
    pub upmix_model: String,
    /// `rp_cancel_token` whose cancel aborts a blocking open.
    pub cancel: u64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            alang: Vec::new(),
            slang: Vec::new(),
            hwdec: true,
            atmos: AtmosMode::Objects,
            drc: 0.0,
            upmix: UpmixMode::Off,
            upmix_width: 0.75,
            upmix_model: String::new(),
            cancel: 0,
        }
    }
}

impl Options {
    pub fn parse(s: &str) -> Options {
        let mut o = Options::default();
        for kv in s.split(';') {
            let Some((k, v)) = kv.split_once('=') else { continue };
            let list = || v.split(',').map(|x| x.trim().to_lowercase()).filter(|x| !x.is_empty()).collect();
            match k.trim() {
                "alang" => o.alang = list(),
                "slang" => o.slang = list(),
                "hwdec" => o.hwdec = v.trim() != "0",
                "atmos" => o.atmos = parse_atmos(v),
                "drc" => o.drc = v.trim().parse().unwrap_or(0.0),
                "upmix" => o.upmix = parse_upmix(v),
                "upmix_width" => o.upmix_width = v.trim().parse::<f32>().unwrap_or(0.75).clamp(0.0, 1.0),
                "upmix_model" => o.upmix_model = v.trim().to_string(),
                "cancel" => o.cancel = v.trim().parse().unwrap_or(0),
                _ => {}
            }
        }
        o
    }
}

pub fn parse_atmos(v: &str) -> AtmosMode {
    match v.trim() {
        "off" | "0" => AtmosMode::Off,
        "speakers" | "1" => AtmosMode::Speakers,
        _ => AtmosMode::Objects,
    }
}

pub fn parse_upmix(v: &str) -> UpmixMode {
    match v.trim().to_lowercase().as_str() {
        "dsp" => UpmixMode::Dsp,
        "cinema" => UpmixMode::Cinema,
        "music" => UpmixMode::Music,
        _ => UpmixMode::Off,
    }
}

#[derive(Clone, Default)]
pub struct AudioFormat {
    pub channels: usize,
    pub rate: u32,
    pub layout: Vec<Speaker>,
    pub objects: bool,
    pub version: u32,
    pub decoder: String,
}

pub struct ExternalSub {
    pub id: i32,
    pub codec: String,
    pub title: String,
}

#[derive(Clone, Copy, Default)]
pub struct Selection {
    pub video: Option<usize>,
    pub audio: Option<usize>,
    pub sub: Option<i32>,
}

struct SeekReq {
    serial: u64,
    target: f64,
    exact: bool,
    video: Option<Option<usize>>,
    audio: Option<Option<usize>>,
}

#[derive(Default)]
pub struct Stats {
    pub frames_decoded: AtomicU64,
    pub frames_dropped: AtomicU64,
}

pub struct Shared {
    pub interrupt: Arc<AtomicBool>,
    pub shutdown: AtomicBool,
    /// Set by a seek request: a read blocked on missing torrent data gives up.
    pub skip: Arc<AtomicBool>,
    /// Demuxer reached the end of the source.
    pub source_eof: AtomicBool,
    /// Source still downloading (torrent): keep a deeper packet buffer.
    pub progressive: bool,
    pub torrent: Option<crate::torrent::TorrentPos>,
    pub serial: AtomicU64,
    pub video_gen: AtomicU64,
    pub audio_gen: AtomicU64,
    events: Mutex<Option<(EventFn, usize)>>,

    pub streams: Vec<StreamInfo>,
    pub chapters: Vec<(f64, String)>,
    pub duration: f64,
    pub start_time: f64,
    pub bit_rate: i64,
    pub format_name: String,
    pub title: String,
    pub seekable: bool,
    pub cover: Option<Vec<u8>>,

    pub sel: Mutex<Selection>,
    pub opts: Mutex<Options>,
    pub upmix_width: LiveWidth,
    pub ext_subs: Mutex<Vec<ExternalSub>>,

    demux: Mutex<Option<Demuxer>>,
    initial_video: Mutex<Option<VideoDecoder>>,
    initial_audio: Mutex<Option<Box<dyn AudioDecode>>>,
    ctl: Mutex<Option<SeekReq>>,
    ctl_cv: Condvar,

    vpq: PacketQueue,
    apq: PacketQueue,
    pub vfq: FrameQueue,
    pub aq: AudioQueue,
    pub subs: Mutex<SubStore>,
    pub objects: Mutex<VecDeque<ObjectSnapshot>>,
    pub audio_fmt: Mutex<AudioFormat>,
    pub video_decoder: Mutex<String>,
    pub video_hw: AtomicBool,
    pub stats: Stats,
}

impl Shared {
    pub fn emit(&self, ev: i32, msg: &str) {
        if self.shutdown.load(Ordering::Acquire) {
            return;
        }
        // Hold `events` mutex across the callback invocation so `rp_set_event_cb`
        // strictly synchronizes with any in-flight `emit` before freeing `ctx`.
        let guard = lock(&self.events);
        if let Some((f, ctx)) = *guard {
            let c = std::ffi::CString::new(msg.replace('\0', " ")).unwrap_or_default();
            f(ctx as *mut _, ev, c.as_ptr());
        }
    }

    /// Seconds of media demuxed but not yet played (packets + decoded).
    pub fn buffered_ahead(&self) -> f64 {
        let sel = *lock(&self.sel);
        let v = sel.video.map(|_| self.vpq.level().0 + self.vfq.span());
        let a = sel.audio.map(|_| self.apq.level().0 + self.aq.buffered());
        match (v, a) {
            (Some(v), Some(a)) => v.min(a),
            (Some(x), None) | (None, Some(x)) => x,
            (None, None) => 0.0,
        }
    }

    fn stopping(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    fn current(&self, serial: u64) -> bool {
        !self.stopping() && self.serial.load(Ordering::Acquire) == serial
    }

    pub fn stream(&self, index: usize) -> Option<&StreamInfo> {
        self.streams.iter().find(|s| s.index == index)
    }

    /// Queue a seek (optionally with track changes) for the demux thread.
    /// Readers stop seeing old data immediately.
    pub fn request(&self, target: f64, exact: bool, video: Option<Option<usize>>, audio: Option<Option<usize>>) -> u64 {
        let mut ctl = lock(&self.ctl);
        let serial = self.serial.fetch_add(1, Ordering::AcqRel) + 1;
        if video.is_some() {
            self.video_gen.fetch_add(1, Ordering::AcqRel);
        }
        if audio.is_some() {
            self.audio_gen.fetch_add(1, Ordering::AcqRel);
        }
        // Merge with a pending request so a track switch is not lost by a
        // quick follow-up seek.
        let (video, audio) = match ctl.take() {
            Some(prev) => (video.or(prev.video), audio.or(prev.audio)),
            None => (video, audio),
        };
        let max = if self.duration > 0.0 { self.duration } else { f64::MAX };
        let keep_audio_sources = audio.is_none();
        *ctl = Some(SeekReq { serial, target: target.clamp(0.0, max), exact, video, audio });
        // Set `skip` WHILE holding `ctl` so `demux_thread` cannot take `req`
        // and then have its own `skip = true` abort `dm.seek(req.target)`.
        self.skip.store(true, Ordering::Release);
        self.source_eof.store(false, Ordering::Release);
        drop(ctl);
        self.vpq.clear();
        self.apq.clear();
        self.vfq.clear();
        self.aq.clear_with(keep_audio_sources);
        lock(&self.objects).clear();
        self.ctl_cv.notify_all();
        self.vpq.wake();
        self.apq.wake();
        serial
    }
}

pub struct Engine {
    pub sh: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// Non-fatal open problems (one of the streams cannot be decoded).
    startup_errors: Vec<String>,
}

fn lang_rank(lang: &str, prefs: &[String]) -> usize {
    let l = lang.to_lowercase();
    let l2: Vec<char> = l.chars().take(2).collect();
    prefs
        .iter()
        .position(|p| {
            l == *p || (l2.len() == 2 && p.chars().take(2).count() == 2 && l2.iter().copied().eq(p.chars().take(2)))
        })
        .unwrap_or(prefs.len())
}

fn pick_audio(streams: &[StreamInfo], o: &Options) -> Option<usize> {
    streams
        .iter()
        .filter(|s| s.kind == MediaKind::Audio)
        .min_by_key(|s| {
            (
                lang_rank(&s.language, &o.alang),
                !s.is_default as u8,
                std::cmp::Reverse((s.atmos != realgame_demux::AtmosKind::None) as u8),
                std::cmp::Reverse(s.channels),
            )
        })
        .map(|s| s.index)
}

fn pick_subtitle(streams: &[StreamInfo], o: &Options, audio_lang: &str) -> Option<i32> {
    let subs: Vec<&StreamInfo> = streams.iter().filter(|s| s.kind == MediaKind::Subtitle).collect();
    let al = audio_lang.to_lowercase();
    if let Some(s) = subs.iter().find(|s| s.is_forced && (s.language.is_empty() || s.language.to_lowercase() == al)) {
        return Some(s.index as i32);
    }
    if let Some(s) = subs.iter().find(|s| s.is_default) {
        return Some(s.index as i32);
    }
    if !o.slang.is_empty() && lang_rank(audio_lang, &o.slang) == o.slang.len() {
        return subs
            .iter()
            .filter(|s| lang_rank(&s.language, &o.slang) < o.slang.len() && !s.is_forced)
            .min_by_key(|s| lang_rank(&s.language, &o.slang))
            .map(|s| s.index as i32);
    }
    None
}

impl Engine {
    pub fn open(url: &str, opts: Options) -> MediaResult<Engine> {
        let interrupt = if opts.cancel != 0 { crate::torrent::cancel_flag(opts.cancel) } else { Arc::default() };
        let skip = Arc::new(AtomicBool::new(false));
        let progressive = url.starts_with("torrent://");
        let mut torrent = None;
        let mut dm = if progressive {
            let (src, pos) = crate::torrent::open_source(url)?;
            torrent = Some(pos);
            Demuxer::open_source(url, src, interrupt.clone(), skip.clone())
        } else {
            Demuxer::open(url, interrupt.clone())
        }
        .map_err(|e| if interrupt.load(Ordering::Acquire) { MediaError::new("cancelled") } else { e })?;
        if let Some(t) = &torrent {
            t.release_tail.store(true, Ordering::Release);
        }
        let streams = dm.streams().to_vec();
        let video = streams
            .iter()
            .filter(|s| s.kind == MediaKind::Video)
            .min_by_key(|s| !s.is_default)
            .map(|s| s.index);
        let audio = pick_audio(&streams, &opts);
        let audio_lang = audio.and_then(|a| streams.iter().find(|s| s.index == a)).map(|s| s.language.clone()).unwrap_or_default();
        let sub = pick_subtitle(&streams, &opts, &audio_lang);
        if video.is_none() && audio.is_none() {
            return Err(MediaError::new("no playable audio or video stream"));
        }
        let video_size = video
            .and_then(|v| streams.iter().find(|s| s.index == v))
            .map(|s| (s.width, s.height))
            .unwrap_or((1920, 1080));

        let mut subs = SubStore::default();
        for s in streams.iter().filter(|s| s.kind == MediaKind::Subtitle) {
            subs.add_embedded(s.index as i32, SubtitleDecoder::new(s.par.as_ptr(), s.tb, video_size, None).ok());
        }

        let mut errors = Vec::new();
        let vdec = match video.and_then(|v| streams.iter().find(|s| s.index == v)) {
            Some(s) => match VideoDecoder::new(&s.par, s.tb, opts.hwdec, s.hdr) {
                Ok(d) => Some(d),
                Err(e) => {
                    errors.push(e.to_string());
                    None
                }
            },
            None => None,
        };
        let upmix_width = LiveWidth::new(opts.upmix_width);
        let mut fmt = AudioFormat::default();
        let adec = match audio.and_then(|a| streams.iter().find(|s| s.index == a)) {
            Some(s) => match realgame_audiodec::create(
                s,
                &AudioOptions {
                    atmos: opts.atmos,
                    drc: opts.drc,
                    upmix: opts.upmix,
                    upmix_width: upmix_width.clone(),
                    upmix_model: opts.upmix_model.clone(),
                },
            ) {
                Ok((d, layout)) => {
                    fmt = AudioFormat {
                        channels: layout.len(),
                        rate: s.sample_rate,
                        layout,
                        objects: d.renders_objects(),
                        version: 0,
                        decoder: d.name(),
                    };
                    Some(d)
                }
                Err(e) => {
                    errors.push(e.to_string());
                    None
                }
            },
            None => None,
        };
        if vdec.is_none() && adec.is_none() {
            return Err(MediaError::new(errors.join("; ")));
        }
        let active: Vec<usize> = [video, audio].into_iter().flatten().collect();
        dm.set_active(&active);

        let big = video_size.0 * video_size.1 > 2560 * 1600;
        let sh = Shared {
            interrupt,
            shutdown: AtomicBool::new(false),
            skip,
            source_eof: AtomicBool::new(false),
            progressive,
            torrent,
            serial: AtomicU64::new(0),
            video_gen: AtomicU64::new(0),
            audio_gen: AtomicU64::new(0),
            events: Mutex::new(None),
            chapters: dm.chapters().iter().map(|c| (c.start - dm.start_time, c.title.clone())).collect(),
            duration: dm.duration,
            start_time: dm.start_time,
            bit_rate: dm.bit_rate,
            format_name: dm.format_name.clone(),
            title: dm.title.clone(),
            seekable: dm.seekable,
            cover: dm.attached_picture(),
            streams,
            sel: Mutex::new(Selection { video: vdec.as_ref().and(video), audio: adec.as_ref().and(audio), sub }),
            opts: Mutex::new(opts),
            upmix_width,
            ext_subs: Mutex::new(Vec::new()),
            video_decoder: Mutex::new(vdec.as_ref().map(|d| d.name.clone()).unwrap_or_default()),
            demux: Mutex::new(Some(dm)),
            initial_video: Mutex::new(vdec),
            initial_audio: Mutex::new(adec),
            ctl: Mutex::new(None),
            ctl_cv: Condvar::new(),
            vpq: PacketQueue::default(),
            apq: PacketQueue::default(),
            vfq: FrameQueue::new(if big { 6 } else { 12 }),
            aq: AudioQueue::default(),
            subs: Mutex::new(subs),
            objects: Mutex::new(VecDeque::new()),
            audio_fmt: Mutex::new(fmt),
            video_hw: AtomicBool::new(false),
            stats: Stats::default(),
        };
        Ok(Engine { sh: Arc::new(sh), threads: Mutex::new(Vec::new()), startup_errors: errors })
    }

    pub fn set_events(&self, f: Option<EventFn>, ctx: usize) {
        *lock(&self.sh.events) = f.map(|f| (f, ctx));
    }

    pub fn start(&self) {
        let mut th = lock(&self.threads);
        if !th.is_empty() {
            return;
        }
        let Some(dm) = lock(&self.sh.demux).take() else { return };
        for e in &self.startup_errors {
            self.sh.emit(EV_ERROR, e);
        }
        let sel = *lock(&self.sh.sel);
        let sh = self.sh.clone();
        th.push(spawn("rp-demux", move || demux_thread(sh, dm)));
        let sh = self.sh.clone();
        let vdec = lock(&self.sh.initial_video).take();
        let vinfo = sel.video.and_then(|v| self.sh.stream(v).cloned());
        th.push(spawn("rp-video", move || video_thread(sh, vdec, vinfo)));
        let sh = self.sh.clone();
        let adec = lock(&self.sh.initial_audio).take();
        let ainfo = sel.audio.and_then(|a| self.sh.stream(a).cloned());
        th.push(spawn("rp-audio", move || audio_thread(sh, adec, ainfo)));
        if sel.video.is_none() {
            self.sh.vfq.set_eos(0);
        }
        if sel.audio.is_none() {
            self.sh.aq.set_eos(0);
        }
    }

    /// Asynchronous seek. Readers stop seeing old data immediately.
    pub fn seek(&self, target: f64, exact: bool) -> u64 {
        self.request(target, exact, None, None)
    }

    fn request(&self, target: f64, exact: bool, video: Option<Option<usize>>, audio: Option<Option<usize>>) -> u64 {
        self.sh.request(target, exact, video, audio)
    }

    pub fn select(&self, kind: MediaKind, id: i32, position: f64) -> bool {
        let sh = &self.sh;
        match kind {
            MediaKind::Subtitle => {
                lock(&sh.sel).sub = (id >= 0).then_some(id);
                true
            }
            MediaKind::Video | MediaKind::Audio => {
                let new = if id < 0 {
                    None
                } else {
                    match sh.stream(id as usize) {
                        Some(s) if s.kind == kind => Some(s.index),
                        _ => return false,
                    }
                };
                let mut sel = lock(&sh.sel);
                let cur = if kind == MediaKind::Video { &mut sel.video } else { &mut sel.audio };
                if *cur == new {
                    return true;
                }
                *cur = new;
                drop(sel);
                if kind == MediaKind::Video {
                    self.request(position, true, Some(new), None);
                } else {
                    self.request(position, true, None, Some(new));
                }
                true
            }
            _ => false,
        }
    }

    /// Rebuild the audio decoder (Atmos mode / DRC changed).
    pub fn reload_audio(&self, position: f64) {
        let a = lock(&self.sh.sel).audio;
        self.request(position, true, None, Some(a));
    }

    pub fn add_subtitle_file(&self, path: &str) -> MediaResult<i32> {
        let size = lock(&self.sh.sel)
            .video
            .and_then(|v| self.sh.stream(v))
            .map(|s| (s.width, s.height))
            .unwrap_or((1920, 1080));
        let (codec, cues) = load_subtitle_file(path, size)?;
        let mut ext = lock(&self.sh.ext_subs);
        let id = 1000 + ext.len() as i32;
        let title = std::path::Path::new(path).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        ext.push(ExternalSub { id, codec, title });
        drop(ext);
        lock(&self.sh.subs).add_external(id, cues);
        self.sh.emit(EV_TRACKS, "");
        Ok(id)
    }

    pub fn close(&self) {
        let sh = &self.sh;
        sh.shutdown.store(true, Ordering::Release);
        sh.interrupt.store(true, Ordering::Release);
        sh.skip.store(true, Ordering::Release);
        sh.ctl_cv.notify_all();
        sh.vpq.wake();
        sh.apq.wake();
        sh.vfq.clear();
        sh.aq.clear();
        for t in lock(&self.threads).drain(..) {
            let _ = t.join();
        }
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> JoinHandle<()> {
    std::thread::Builder::new().name(name.into()).spawn(f).expect("spawn thread")
}

// ---------------------------------------------------------------- demux thread

fn demux_thread(sh: Arc<Shared>, mut dm: Demuxer) {
    let mut serial = 0u64;
    let mut eof = false;
    let mut error_reported = false;
    let buffer_secs: f64 = if sh.progressive {
        12.0
    } else if dm.format_name.contains("hls") || !dm.seekable {
        8.0
    } else {
        3.0
    };
    loop {
        if sh.stopping() {
            return;
        }
        let req = {
            let mut ctl = lock(&sh.ctl);
            // Clear `skip` while holding `ctl` so a concurrent `request()` cannot
            // race between `skip.store(false)` and `ctl.take()`.
            sh.skip.store(false, Ordering::Release);
            ctl.take()
        };
        if let Some(req) = req {
            let sel = *lock(&sh.sel);
            let active: Vec<usize> = [sel.video, sel.audio].into_iter().flatten().collect();
            dm.set_active(&active);
            if let Err(e) = dm.seek(req.target) {
                if e.0 == INTERRUPTED {
                    // Superseded by a newer seek/shutdown: do not emit EV_SEEK_DONE
                    // or flush queues for the aborted request.
                    continue;
                }
                sh.emit(EV_ERROR, &e.to_string());
            }
            sh.source_eof.store(false, Ordering::Release);
            serial = req.serial;
            let floor = req.exact.then_some(req.target);
            let vre = req.video.map(|o| o.and_then(|i| sh.stream(i).cloned()));
            let are = req.audio.map(|o| o.and_then(|i| sh.stream(i).cloned()));
            sh.vpq.push(PktItem::Flush(Flush { floor, reconfigure: vre }), serial);
            sh.apq.push(PktItem::Flush(Flush { floor, reconfigure: are }), serial);
            lock(&sh.subs).after_seek(req.target);
            eof = false;
            error_reported = false;
            sh.emit(EV_SEEK_DONE, "");
            continue;
        }
        if eof {
            let g = lock(&sh.ctl);
            if g.is_none() && !sh.stopping() {
                let _ = sh.ctl_cv.wait_timeout(g, Duration::from_millis(100));
            }
            continue;
        }
        let sel = *lock(&sh.sel);
        let ai_upmix = lock(&sh.opts).upmix.is_ai();
        let buf_target = if ai_upmix { buffer_secs.max(12.0) } else { buffer_secs };
        let (vd, vb, vn) = sh.vpq.level();
        let (ad, ab, an) = sh.apq.level();
        let v_full = sel.video.is_none() || vd >= buf_target || vb >= 96 << 20 || vn >= 3000;
        let a_full = sel.audio.is_none() || ad >= buf_target || an >= 6000;
        if (v_full && a_full) || vb + ab >= MAX_QUEUE_BYTES {
            let g = lock(&sh.ctl);
            if g.is_none() && !sh.stopping() {
                let _ = sh.ctl_cv.wait_timeout(g, Duration::from_millis(10));
            }
            continue;
        }
        match dm.read() {
            Ok(Some(p)) => {
                let idx = p.stream_index();
                if Some(idx) == sel.video {
                    sh.vpq.push(PktItem::Pkt(p), serial);
                } else if Some(idx) == sel.audio {
                    sh.apq.push(PktItem::Pkt(p), serial);
                } else if sh.stream(idx).is_some_and(|s| s.kind == MediaKind::Subtitle) {
                    lock(&sh.subs).decode(idx as i32, &p, sh.start_time);
                }
            }
            Ok(None) => {
                eof = true;
                sh.source_eof.store(true, Ordering::Release);
                sh.vpq.push(PktItem::Eof, serial);
                sh.apq.push(PktItem::Eof, serial);
                lock(&sh.subs).finish();
            }
            Err(e) if e.0 == INTERRUPTED => continue, // a seek is waiting
            Err(e) => {
                if sh.stopping() {
                    return;
                }
                if !error_reported {
                    error_reported = true;
                    sh.emit(EV_ERROR, &e.to_string());
                }
                eof = true;
                sh.source_eof.store(true, Ordering::Release);
                sh.vpq.push(PktItem::Eof, serial);
                sh.apq.push(PktItem::Eof, serial);
            }
        }
    }
}

// ---------------------------------------------------------------- video thread

struct VideoState {
    dec: Option<VideoDecoder>,
    info: Option<StreamInfo>,
    floor: Option<f64>,
    need_key: bool,
    skipped: u32,
    last_pts: f64,
    errors: u32,
    reported: bool,
    checked_hw: bool,
}

fn video_thread(sh: Arc<Shared>, dec: Option<VideoDecoder>, info: Option<StreamInfo>) {
    let mut st = VideoState {
        dec,
        info,
        floor: None,
        need_key: true,
        skipped: 0,
        last_pts: f64::NAN,
        errors: 0,
        reported: false,
        checked_hw: false,
    };
    let mut applied_gen = sh.video_gen.load(Ordering::Acquire);
    let stop = || sh.stopping();
    while let Some((item, serial)) = sh.vpq.pop(&stop) {
        match item {
            PktItem::Flush(f) => {
                let latest_gen = sh.video_gen.load(Ordering::Acquire);
                if f.reconfigure.is_some() || latest_gen != applied_gen {
                    applied_gen = latest_gen;
                    // Always read the latest selected stream from `sh.sel` so a
                    // superseded `f.reconfigure` never builds a stale decoder.
                    st.info = lock(&sh.sel).video.and_then(|i| sh.stream(i).cloned());
                    st.checked_hw = false;
                    let hw = lock(&sh.opts).hwdec;
                    st.dec = st.info.as_ref().and_then(|s| match VideoDecoder::new(&s.par, s.tb, hw, s.hdr) {
                        Ok(d) => {
                            *lock(&sh.video_decoder) = d.name.clone();
                            Some(d)
                        }
                        Err(e) => {
                            sh.emit(EV_ERROR, &e.to_string());
                            None
                        }
                    });
                } else if let Some(d) = st.dec.as_mut() {
                    d.flush();
                }
                if st.dec.is_none() {
                    sh.vfq.set_eos(serial);
                }
                st.floor = f.floor;
                st.need_key = true;
                st.skipped = 0;
                st.last_pts = f64::NAN;
            }
            PktItem::Eof => {
                if !sh.current(serial) {
                    continue;
                }
                if let Some(d) = st.dec.as_mut() {
                    let _ = d.send(None);
                }
                drain_video(&sh, &mut st, serial);
                if let Some(d) = st.dec.as_mut() {
                    d.flush();
                }
                sh.vfq.set_eos(serial);
            }
            PktItem::Pkt(p) => {
                if !sh.current(serial) || st.dec.is_none() {
                    continue;
                }
                if st.need_key && !p.is_key() {
                    st.skipped += 1;
                    if st.skipped < 600 {
                        continue;
                    }
                }
                st.need_key = false;
                let mut retries = 0u32;
                loop {
                    let r = st.dec.as_mut().unwrap().send(Some(&p));
                    match r {
                        Ok(true) => break,
                        Ok(false) => {
                            let drained = drain_video(&sh, &mut st, serial);
                            retries += 1;
                            if drained == 0 && retries > 2 {
                                break;
                            }
                        }
                        Err(e) => {
                            st.errors += 1;
                            if st.errors >= 12 && fallback_video_to_sw(&sh, &mut st) {
                                break;
                            }
                            if st.errors > 100 && !st.reported {
                                st.reported = true;
                                sh.emit(EV_ERROR, &format!("video: {e}"));
                            }
                            break;
                        }
                    }
                    if st.dec.is_none() || !sh.current(serial) {
                        break;
                    }
                }
                drain_video(&sh, &mut st, serial);
            }
        }
    }
}

fn fallback_video_to_sw(sh: &Shared, st: &mut VideoState) -> bool {
    let can_fallback = st.dec.as_ref().is_some_and(|d| d.hardware_requested() || d.is_hardware());
    if !can_fallback {
        return false;
    }
    let Some(info) = st.info.clone() else { return false };
    let Ok(d) = VideoDecoder::new(&info.par, info.tb, false, info.hdr) else { return false };
    st.dec = Some(d);
    st.errors = 0;
    st.checked_hw = true;
    sh.video_hw.store(false, Ordering::Release);
    *lock(&sh.video_decoder) = format!("{} (software)", info.codec);
    if sh.seekable {
        let at = if st.last_pts.is_nan() { 0.0 } else { st.last_pts.max(0.0) };
        sh.request(at, true, None, None);
    }
    sh.emit(EV_VIDEO_DECODER, "software");
    true
}

fn drain_video(sh: &Shared, st: &mut VideoState, serial: u64) -> u32 {
    let mut count = 0u32;
    loop {
        if !sh.current(serial) {
            return count;
        }
        let Some(dec) = st.dec.as_mut() else { return count };
        let frame = match dec.receive() {
            Ok(Some(f)) => f,
            Ok(None) => return count,
            Err(_) => {
                st.errors += 1;
                // Persistent VideoToolbox errors (e.g. invalidated session after
                // sleep/wake, unsupported profile on first frame, or display change):
                // switch to software decoding rather than spinning/failing.
                if st.errors >= 12 {
                    let _ = fallback_video_to_sw(sh, st);
                }
                return count;
            }
        };
        count += 1;
        st.errors = 0;
        if !st.checked_hw {
            st.checked_hw = true;
            let hw = dec.is_hardware();
            sh.video_hw.store(hw, Ordering::Release);
            if dec.hardware_requested() && !hw {
                // VideoToolbox refused this stream (profile/format): switch to
                // the multi-threaded software decoder and restart from here.
                if let Some(info) = st.info.clone() {
                    if let Ok(d) = VideoDecoder::new(&info.par, info.tb, false, info.hdr) {
                        st.dec = Some(d);
                        *lock(&sh.video_decoder) = format!("{} (software)", info.codec);
                        let at = if frame.pts.is_nan() { 0.0 } else { (frame.pts - sh.start_time).max(0.0) };
                        // Request the refresh seek before emitting EV_VIDEO_DECODER
                        // so the app reads the updated serial immediately.
                        sh.request(at, true, None, None);
                        sh.emit(EV_VIDEO_DECODER, "software");
                        return count;
                    }
                }
            }
            sh.emit(EV_VIDEO_DECODER, if hw { "hardware" } else { "software" });
        }
        let mut f = frame;
        let fallback = st.info.as_ref().map(|i| if i.fps > 0.0 { 1.0 / i.fps } else { 0.04 }).unwrap_or(0.04);
        if f.duration <= 0.0 {
            f.duration = fallback;
        }
        if f.pts.is_nan() {
            f.pts = if st.last_pts.is_nan() { 0.0 } else { st.last_pts + f.duration };
        } else {
            f.pts -= sh.start_time;
        }
        st.last_pts = f.pts;
        if let Some(fl) = st.floor {
            if f.pts + f.duration <= fl + 0.001 {
                sh.stats.frames_dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            st.floor = None;
        }
        sh.stats.frames_decoded.fetch_add(1, Ordering::Relaxed);
        let valid = |s: u64| sh.current(s);
        sh.vfq.push(f, serial, &valid);
    }
}

// ---------------------------------------------------------------- audio thread

fn audio_thread(sh: Arc<Shared>, mut dec: Option<Box<dyn AudioDecode>>, mut info: Option<StreamInfo>) {
    let mut floor: Option<f64> = None;
    let mut announced = false;
    let mut errors = 0u32;
    let mut applied_gen = sh.audio_gen.load(Ordering::Acquire);
    let stop = || sh.stopping();
    let mut out: Vec<AudioChunk> = Vec::new();
    while let Some((item, serial)) = sh.apq.pop(&stop) {
        match item {
            PktItem::Flush(f) => {
                let latest_gen = sh.audio_gen.load(Ordering::Acquire);
                if f.reconfigure.is_some() || latest_gen != applied_gen {
                    applied_gen = latest_gen;
                    // Always read the latest selected stream from `sh.sel` so a
                    // superseded `f.reconfigure` never builds a stale decoder.
                    info = lock(&sh.sel).audio.and_then(|i| sh.stream(i).cloned());
                    dec = None;
                }
                if dec.is_none() {
                    if let Some(s) = info.as_ref() {
                        let o = lock(&sh.opts).clone();
                        match realgame_audiodec::create(
                            s,
                            &AudioOptions {
                                atmos: o.atmos,
                                drc: o.drc,
                                upmix: o.upmix,
                                upmix_width: sh.upmix_width.clone(),
                                upmix_model: o.upmix_model,
                            },
                        ) {
                            Ok((d, _)) => dec = Some(d),
                            Err(e) => sh.emit(EV_ERROR, &e.to_string()),
                        }
                    }
                    announced = false;
                    if dec.is_none() {
                        sh.aq.set_eos(serial);
                    }
                } else if let Some(d) = dec.as_mut() {
                    d.flush();
                }
                floor = f.floor;
            }
            PktItem::Eof => {
                if !sh.current(serial) {
                    continue;
                }
                if let Some(d) = dec.as_mut() {
                    d.drain(&mut out);
                }
                deliver(&sh, &mut out, &mut floor, &mut announced, dec.as_mut(), serial);
                sh.aq.set_eos(serial);
            }
            PktItem::Pkt(p) => {
                if !sh.current(serial) {
                    continue;
                }
                let Some(d) = dec.as_mut() else { continue };
                if let Err(e) = d.decode(&p, &mut out) {
                    errors += 1;
                    if errors == 50 {
                        sh.emit(EV_ERROR, &format!("audio: {e}"));
                    }
                } else {
                    errors = 0;
                }
                deliver(&sh, &mut out, &mut floor, &mut announced, dec.as_mut(), serial);
            }
        }
    }
}

fn deliver(
    sh: &Shared,
    out: &mut Vec<AudioChunk>,
    floor: &mut Option<f64>,
    announced: &mut bool,
    mut dec: Option<&mut Box<dyn AudioDecode>>,
    serial: u64,
) {
    if !sh.current(serial) {
        out.clear();
        if let Some(d) = dec.as_deref_mut() {
            let _ = d.take_objects();
        }
        return;
    }
    if let Some(d) = dec.as_deref_mut() {
        let snaps = d.take_objects();
        if !snaps.is_empty() && sh.current(serial) {
            let mut objs = lock(&sh.objects);
            for mut s in snaps {
                s.pts -= sh.start_time;
                objs.push_back(s);
            }
            // Keep enough snapshots to cover AI mode's 8 s + 5.85 s lookahead
            // without evicting the currently playing timestamp.
            while objs.len() > 1024 {
                objs.pop_front();
            }
        }
    }
    let chunks: Vec<AudioChunk> = out.drain(..).collect();
    for mut c in chunks {
        if !sh.current(serial) {
            return;
        }
        c.pts -= sh.start_time;
        if let Some(fl) = *floor {
            if c.pts + c.duration() <= fl {
                continue;
            }
            if c.pts < fl {
                let n = ((fl - c.pts) * c.sample_rate as f64).round() as usize;
                c.trim_front(n);
            }
            *floor = None;
        }
        if c.frames == 0 {
            continue;
        }
        let objects = c.sources.is_some();
        {
            if !sh.current(serial) {
                return;
            }
            let mut f = lock(&sh.audio_fmt);
            if !*announced {
                // decoder (re)created: its name may change without a format change
                if let Some(d) = dec.as_deref() {
                    f.decoder = d.name();
                }
                *announced = true;
            }
            // Announce only real changes: a rebuilt output graph costs a glitch.
            if f.version == 0 || f.channels != c.planes.len() || f.rate != c.sample_rate || f.objects != objects || (!objects && f.layout != c.layout) {
                f.channels = c.planes.len();
                f.rate = c.sample_rate;
                f.layout = c.layout.clone();
                f.objects = objects;
                f.version += 1;
                drop(f);
                // Publish initial object positions (including LFE flag) before
                // the app builds its audio graph in response to EV_AUDIO_FORMAT.
                sh.aq.set_sources(c.sources.clone());
                sh.emit(EV_AUDIO_FORMAT, "");
            }
        }
        let ahead_limit = if lock(&sh.opts).upmix.is_ai() { AUDIO_AHEAD_AI } else { AUDIO_AHEAD };
        while sh.aq.buffered() > ahead_limit && sh.current(serial) {
            std::thread::sleep(Duration::from_millis(5));
        }
        if !sh.current(serial) {
            return;
        }
        sh.aq.push(c, serial);
    }
}
