//! Queues between the demux thread, decoder threads and the app.
//!
//! Every item carries the seek serial it belongs to. A seek bumps the global
//! serial and clears the queues synchronously, so readers never see stale data
//! even while worker threads are still finishing old work.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use realgame_demux::{Packet, StreamInfo};
use std::sync::Arc;

use realgame_types::{AudioChunk, SourcePos, VideoFrame};

pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------- packets

pub struct Flush {
    /// Drop decoded output before this media time (accurate seek).
    pub floor: Option<f64>,
    /// Recreate the decoder for this stream (track switch), `Some(None)` = disable.
    pub reconfigure: Option<Option<StreamInfo>>,
}

pub enum PktItem {
    Pkt(Packet),
    Flush(Flush),
    Eof,
}

#[derive(Default)]
struct PqState {
    items: VecDeque<(PktItem, u64)>,
    bytes: usize,
    first_ts: Option<f64>,
    last_ts: Option<f64>,
}

#[derive(Default)]
pub struct PacketQueue {
    st: Mutex<PqState>,
    cv: Condvar,
}

impl PacketQueue {
    pub fn push(&self, item: PktItem, serial: u64) {
        let mut st = lock(&self.st);
        if let PktItem::Pkt(p) = &item {
            st.bytes += p.size();
            if let Some(t) = p.dts() {
                if st.first_ts.is_none() {
                    st.first_ts = Some(t);
                }
                st.last_ts = Some(t);
            }
        }
        st.items.push_back((item, serial));
        drop(st);
        self.cv.notify_all();
    }

    /// Blocking pop; returns None when `stop` becomes true.
    pub fn pop(&self, stop: &dyn Fn() -> bool) -> Option<(PktItem, u64)> {
        let mut st = lock(&self.st);
        loop {
            if stop() {
                return None;
            }
            if let Some((item, s)) = st.items.pop_front() {
                if let PktItem::Pkt(p) = &item {
                    st.bytes = st.bytes.saturating_sub(p.size());
                    if let Some(t) = p.dts() {
                        st.first_ts = Some(t);
                    }
                }
                if st.items.is_empty() {
                    st.first_ts = None;
                    st.last_ts = None;
                }
                return Some((item, s));
            }
            st = self.cv.wait_timeout(st, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    pub fn clear(&self) {
        let mut st = lock(&self.st);
        *st = PqState::default();
        drop(st);
        self.cv.notify_all();
    }

    pub fn wake(&self) {
        self.cv.notify_all();
    }

    /// (seconds buffered, bytes, packet count)
    pub fn level(&self) -> (f64, usize, usize) {
        let st = lock(&self.st);
        let dur = match (st.first_ts, st.last_ts) {
            (Some(a), Some(b)) if b >= a => b - a,
            _ => 0.0,
        };
        (dur, st.bytes, st.items.len())
    }
}

// ---------------------------------------------------------------- decoded video

#[derive(Default)]
struct FqState {
    items: VecDeque<(VideoFrame, u64)>,
    eos: Option<u64>,
}

pub struct FrameQueue {
    st: Mutex<FqState>,
    cv: Condvar,
    pub cap: usize,
}

impl FrameQueue {
    pub fn new(cap: usize) -> Self {
        FrameQueue { st: Mutex::default(), cv: Condvar::new(), cap }
    }

    /// Blocks while full. Returns false (dropping the frame) if `valid` fails.
    pub fn push(&self, f: VideoFrame, serial: u64, valid: &dyn Fn(u64) -> bool) -> bool {
        let mut st = lock(&self.st);
        loop {
            if !valid(serial) {
                return false;
            }
            if st.items.len() < self.cap {
                st.items.push_back((f, serial));
                return true;
            }
            st = self.cv.wait_timeout(st, Duration::from_millis(20)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    pub fn pop(&self, serial: u64) -> Option<VideoFrame> {
        let mut st = lock(&self.st);
        while let Some((f, s)) = st.items.pop_front() {
            if s == serial {
                drop(st);
                self.cv.notify_all();
                return Some(f);
            }
        }
        None
    }

    pub fn peek_pts(&self, serial: u64) -> Option<f64> {
        let st = lock(&self.st);
        st.items.iter().find(|(_, s)| *s == serial).map(|(f, _)| f.pts)
    }

    pub fn set_eos(&self, serial: u64) {
        lock(&self.st).eos = Some(serial);
    }

    pub fn is_eos(&self, serial: u64) -> bool {
        let st = lock(&self.st);
        st.eos == Some(serial) && st.items.iter().all(|(_, s)| *s != serial)
    }

    pub fn clear(&self) {
        let mut st = lock(&self.st);
        st.items.clear();
        st.eos = None;
        drop(st);
        self.cv.notify_all();
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        lock(&self.st).items.len()
    }

    pub fn span(&self) -> f64 {
        let st = lock(&self.st);
        match (st.items.front(), st.items.back()) {
            (Some(a), Some(b)) => (b.0.pts - a.0.pts).max(0.0),
            _ => 0.0,
        }
    }
}

// ---------------------------------------------------------------- decoded audio

#[derive(Default)]
pub struct AqState {
    chunks: VecDeque<(AudioChunk, u64)>,
    offset: usize,
    frames: usize,
    rate: u32,
    eos: Option<u64>,
    /// Object positions of the chunk most recently read.
    sources: Option<Arc<Vec<SourcePos>>>,
}

#[derive(Default)]
pub struct AudioQueue {
    pub st: Mutex<AqState>,
}

impl AudioQueue {
    pub fn buffered(&self) -> f64 {
        let st = lock(&self.st);
        st.frames as f64 / st.rate.max(1) as f64
    }

    pub fn push(&self, c: AudioChunk, serial: u64) {
        let mut st = lock(&self.st);
        if st.sources.is_none() && c.sources.is_some() {
            st.sources = c.sources.clone();
        }
        st.frames += c.frames;
        st.rate = c.sample_rate;
        st.chunks.push_back((c, serial));
    }

    pub fn set_sources(&self, src: Option<Arc<Vec<SourcePos>>>) {
        if src.is_some() {
            lock(&self.st).sources = src;
        }
    }

    pub fn set_eos(&self, serial: u64) {
        lock(&self.st).eos = Some(serial);
    }

    pub fn clear(&self) {
        let mut st = lock(&self.st);
        st.chunks.clear();
        st.offset = 0;
        st.frames = 0;
        st.eos = None;
        st.sources = None;
    }

    pub fn sources(&self) -> Option<Arc<Vec<SourcePos>>> {
        let st = lock(&self.st);
        st.sources.clone().or_else(|| st.chunks.front().and_then(|(c, _)| c.sources.clone()))
    }

    /// Copy up to `frames` samples into `planes`. Returns (copied, pts of the
    /// first copied sample, end of stream reached).
    pub fn read(&self, planes: &[*mut f32], frames: usize, serial: u64) -> (usize, f64, bool) {
        let mut guard = lock(&self.st);
        let st = &mut *guard;
        let mut copied = 0;
        let mut pts = f64::NAN;
        while copied < frames {
            let Some((chunk, s)) = st.chunks.front() else { break };
            if *s != serial {
                let n = chunk.frames - st.offset;
                st.frames = st.frames.saturating_sub(n);
                st.chunks.pop_front();
                st.offset = 0;
                continue;
            }
            let off = st.offset;
            let n = (chunk.frames - off).min(frames - copied);
            if pts.is_nan() {
                pts = chunk.pts + off as f64 / chunk.sample_rate.max(1) as f64;
                if chunk.sources.is_some() {
                    st.sources = chunk.sources.clone();
                }
            }
            for (ci, dst) in planes.iter().enumerate() {
                if dst.is_null() {
                    continue;
                }
                unsafe {
                    let d = dst.add(copied);
                    match chunk.planes.get(ci) {
                        Some(src) => std::ptr::copy_nonoverlapping(src.as_ptr().add(off), d, n),
                        None => std::ptr::write_bytes(d, 0, n),
                    }
                }
            }
            let done = off + n >= chunk.frames;
            copied += n;
            st.offset += n;
            st.frames = st.frames.saturating_sub(n);
            if done {
                st.chunks.pop_front();
                st.offset = 0;
            }
        }
        let eos = st.eos == Some(serial) && st.chunks.iter().all(|(_, s)| *s != serial);
        (copied, pts, eos)
    }
}
