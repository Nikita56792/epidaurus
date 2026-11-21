//! Custom byte sources for FFmpeg (AVIOContext callbacks), used for files
//! that are still downloading (torrents): reads block until data arrives
//! but can be aborted by shutdown or by a pending seek.

use std::os::raw::{c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use realgame_ffmpeg::*;

use crate::AVERROR_EOF;

const AVERROR_EXIT: c_int = -0x5449_5845; // FFERRTAG('E','X','I','T')
const AVERROR_EIO: c_int = -5;
const BUF_SIZE: usize = 1 << 20;

/// Random-access byte source. `read` may block; it must return
/// `ErrorKind::Interrupted` promptly once `abort()` is true.
pub trait MediaSource: Send {
    fn read(&mut self, buf: &mut [u8], abort: &dyn Fn() -> bool) -> std::io::Result<usize>;
    fn seek(&mut self, pos: u64) -> std::io::Result<u64>;
    fn size(&self) -> u64;
}

pub(crate) struct IoCtx {
    src: Box<dyn MediaSource>,
    /// Shutdown flag (shared with the format interrupt callback).
    pub(crate) stop: Arc<AtomicBool>,
    /// Set while a seek is waiting: give up the current blocking read.
    pub(crate) skip: Arc<AtomicBool>,
    pos: u64,
    pub(crate) aborted: bool,
}

impl IoCtx {
    pub(crate) fn new(src: Box<dyn MediaSource>, stop: Arc<AtomicBool>, skip: Arc<AtomicBool>) -> Box<IoCtx> {
        Box::new(IoCtx { src, stop, skip, pos: 0, aborted: false })
    }

    /// Allocate the AVIOContext reading from `self` (address must stay fixed).
    pub(crate) unsafe fn alloc(&mut self) -> *mut AVIOContext {
        let buf = av_malloc(BUF_SIZE) as *mut u8;
        if buf.is_null() {
            return std::ptr::null_mut();
        }
        let pb = avio_alloc_context(
            buf,
            BUF_SIZE as c_int,
            0,
            self as *mut IoCtx as *mut c_void,
            Some(read_cb),
            None,
            Some(seek_cb),
        );
        if pb.is_null() {
            av_free(buf as *mut c_void);
        }
        pb
    }
}

/// Free an AVIOContext made by `IoCtx::alloc` (after the format context is closed).
pub(crate) unsafe fn free(mut pb: *mut AVIOContext) {
    if pb.is_null() {
        return;
    }
    av_freep(&mut (*pb).buffer as *mut *mut u8 as *mut c_void);
    avio_context_free(&mut pb);
}

unsafe extern "C" fn read_cb(opaque: *mut c_void, buf: *mut u8, size: c_int) -> c_int {
    let io = &mut *(opaque as *mut IoCtx);
    if size <= 0 {
        return 0;
    }
    let out = std::slice::from_raw_parts_mut(buf, size as usize);
    let (stop, skip) = (io.stop.clone(), io.skip.clone());
    let abort = move || stop.load(Ordering::Relaxed) || skip.load(Ordering::Relaxed);
    match io.src.read(out, &abort) {
        Ok(0) => AVERROR_EOF,
        Ok(n) => {
            io.pos += n as u64;
            n as c_int
        }
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
            io.aborted = true;
            AVERROR_EXIT
        }
        Err(_) => AVERROR_EIO,
    }
}

unsafe extern "C" fn seek_cb(opaque: *mut c_void, offset: i64, whence: c_int) -> i64 {
    let io = &mut *(opaque as *mut IoCtx);
    let size = io.src.size() as i64;
    let whence = whence & !(AVSEEK_FORCE as c_int);
    if whence == AVSEEK_SIZE as c_int {
        return size;
    }
    let target = match whence {
        0 => offset,                  // SEEK_SET
        1 => io.pos as i64 + offset,  // SEEK_CUR
        2 => size + offset,           // SEEK_END
        _ => return AVERROR_EIO as i64,
    };
    if target < 0 || target > size {
        return AVERROR_EIO as i64;
    }
    match io.src.seek(target as u64) {
        Ok(p) => {
            io.pos = p;
            p as i64
        }
        Err(_) => AVERROR_EIO as i64,
    }
}
