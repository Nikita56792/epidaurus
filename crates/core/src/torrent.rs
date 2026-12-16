//! Torrent sources for the demuxer, open-cancel tokens and the `rp_torrent_*`
//! C API (session-wide, independent of any player).

use std::collections::HashMap;
use std::os::raw::c_char;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use realgame_demux::MediaSource;
use realgame_torrent::{ReadError, State, TorrentReader};
use realgame_types::{MediaError, MediaResult};

use crate::{cstr, guard, write_str};

fn lock_m<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------- open cancel tokens

static TOKENS: Mutex<Option<HashMap<u64, Arc<AtomicBool>>>> = Mutex::new(None);
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Interrupt flag registered under `token` (a fresh one if unknown).
pub fn cancel_flag(token: u64) -> Arc<AtomicBool> {
    let mut g = lock_m(&TOKENS);
    g.get_or_insert_with(HashMap::new).get(&token).cloned().unwrap_or_default()
}

/// New cancel token for `rp_open` (option `cancel=<token>`).
#[no_mangle]
pub extern "C" fn rp_cancel_token() -> u64 {
    guard(0, || {
        let t = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        lock_m(&TOKENS).get_or_insert_with(HashMap::new).insert(t, Arc::default());
        t
    })
}

/// Abort a blocking `rp_open` that uses `token`.
#[no_mangle]
pub extern "C" fn rp_cancel(token: u64) {
    guard((), || {
        if let Some(f) = lock_m(&TOKENS).as_ref().and_then(|m| m.get(&token)) {
            f.store(true, Ordering::Release);
        }
    });
}

#[no_mangle]
pub extern "C" fn rp_cancel_release(token: u64) {
    guard((), || {
        if let Some(m) = lock_m(&TOKENS).as_mut() {
            m.remove(&token);
        }
    });
}

// ---------------------------------------------------------------- demuxer source

struct Source(TorrentReader);

impl MediaSource for Source {
    fn read(&mut self, buf: &mut [u8], abort: &dyn Fn() -> bool) -> std::io::Result<usize> {
        self.0.read(buf, abort).map_err(|e| match e {
            ReadError::Aborted => std::io::Error::from(std::io::ErrorKind::Interrupted),
            ReadError::Io(e) => e,
        })
    }

    fn seek(&mut self, pos: u64) -> std::io::Result<u64> {
        self.0.seek(pos)
    }

    fn size(&self) -> u64 {
        self.0.size
    }
}

/// Where the demuxer reads a torrent file, for download-ahead estimates.
pub struct TorrentPos {
    id: u32,
    file: usize,
    pos: Arc<AtomicU64>,
    pub release_tail: Arc<AtomicBool>,
    pub size: u64,
    cache: Mutex<(Option<Instant>, u64)>,
}

impl TorrentPos {
    /// Bytes downloaded contiguously after the read position (refreshed at most 4×/s).
    pub fn ahead(&self) -> u64 {
        let mut c = lock_m(&self.cache);
        if c.0.is_none_or(|t| t.elapsed() > Duration::from_millis(250)) {
            let pos = self.pos.load(Ordering::Relaxed);
            let v = realgame_torrent::engine().map(|e| e.contiguous_ahead(self.id, self.file, pos)).unwrap_or(0);
            *c = (Some(Instant::now()), v);
        }
        c.1
    }
}

/// Byte source for "torrent://<id>/<file>/<name>".
pub fn open_source(url: &str) -> MediaResult<(Box<dyn MediaSource>, TorrentPos)> {
    let err = |e: String| MediaError::new(format!("торрент: {e}"));
    let (id, file) = realgame_torrent::parse_url(url).map_err(|e| err(format!("{e:#}")))?;
    let eng = realgame_torrent::engine().map_err(err)?;
    let reader = eng.open(id, file).map_err(|e| err(format!("{e:#}")))?;
    let pos = TorrentPos {
        id,
        file,
        pos: reader.position_handle(),
        release_tail: reader.tail_release_handle(),
        size: reader.size,
        cache: Mutex::new((None, 0)),
    };
    Ok((Box::new(Source(reader)), pos))
}

// ---------------------------------------------------------------- C API

#[repr(C)]
pub struct rp_torrent_info {
    /// 0 resolving metadata, 1 checking files, 2 ready, 3 error
    pub state: i32,
    pub file_count: i32,
    pub total: i64,
    pub downloaded: i64,
    pub down_speed: f64,
    pub up_speed: f64,
    pub peers: i32,
    pub peers_seen: i32,
    pub webseeds: i32,
    pub webseeds_active: i32,
    pub name: [c_char; 256],
    pub error: [c_char; 256],
    pub folder: [c_char; 1024],
}

#[repr(C)]
pub struct rp_torrent_entry {
    pub size: i64,
    pub is_media: i32,
    pub name: [c_char; 1024],
}

/// Set the download folder. Must be called before the first torrent is added.
#[no_mangle]
pub unsafe extern "C" fn rp_torrent_configure(folder: *const c_char) {
    guard((), || realgame_torrent::configure(std::path::Path::new(cstr(folder))));
}

/// Start adding a magnet link, http(s) URL of a .torrent or a local .torrent
/// path. Returns an id (> 0) or -1 with `err` filled in. Does not block.
#[no_mangle]
pub unsafe extern "C" fn rp_torrent_add(source: *const c_char, err: *mut c_char, err_len: i32) -> i32 {
    guard(-1, || match realgame_torrent::engine() {
        Ok(e) => e.add(cstr(source)) as i32,
        Err(e) => {
            if !err.is_null() && err_len > 0 {
                write_str(std::slice::from_raw_parts_mut(err, err_len as usize), &e);
            }
            -1
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn rp_torrent_status(id: i32, out: *mut rp_torrent_info) -> i32 {
    let Some(o) = out.as_mut() else { return -1 };
    guard(-1, || {
        let Ok(e) = realgame_torrent::engine() else { return -1 };
        let Some(s) = e.status(id as u32) else { return -1 };
        o.state = match s.state {
            State::Resolving => 0,
            State::Checking => 1,
            State::Ready => 2,
            State::Error => 3,
        };
        o.file_count = s.files.len() as i32;
        o.total = s.total as i64;
        o.downloaded = s.progress as i64;
        o.down_speed = s.down_bps;
        o.up_speed = s.up_bps;
        o.peers = s.peers_live as i32;
        o.peers_seen = s.peers_seen as i32;
        o.webseeds = s.webseeds as i32;
        o.webseeds_active = s.webseeds_active as i32;
        write_str(&mut o.name, &s.name);
        write_str(&mut o.error, &s.error);
        write_str(&mut o.folder, &s.folder);
        0
    })
}

#[no_mangle]
pub unsafe extern "C" fn rp_torrent_file(id: i32, index: i32, out: *mut rp_torrent_entry) -> i32 {
    if index < 0 {
        return -1;
    }
    let Some(o) = out.as_mut() else { return -1 };
    guard(-1, || {
        let Ok(e) = realgame_torrent::engine() else { return -1 };
        let Some(f) = e.file_entry(id as u32, index as usize) else { return -1 };
        o.size = f.size as i64;
        o.is_media = f.is_media as i32;
        write_str(&mut o.name, &f.name);
        0
    })
}

/// Download only file `index` (pieces near the playback position first).
#[no_mangle]
pub extern "C" fn rp_torrent_select(id: i32, index: i32) -> i32 {
    if index < 0 {
        return -1;
    }
    guard(-1, || {
        let Ok(e) = realgame_torrent::engine() else { return -1 };
        match e.select(id as u32, index as usize) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    })
}

/// Downloaded fraction (0..255) of file `index` in `buckets` equal parts.
#[no_mangle]
pub unsafe extern "C" fn rp_torrent_file_map(id: i32, index: i32, out: *mut u8, buckets: i32) -> i32 {
    if out.is_null() || buckets <= 0 || index < 0 {
        return -1;
    }
    guard(-1, || {
        let Ok(e) = realgame_torrent::engine() else { return -1 };
        let map = e.file_map(id as u32, index as usize, buckets as usize);
        if map.len() != buckets as usize {
            return -1;
        }
        std::ptr::copy_nonoverlapping(map.as_ptr(), out, map.len());
        0
    })
}

/// Stop and forget a torrent; `delete_files` also removes downloaded data.
#[no_mangle]
pub extern "C" fn rp_torrent_remove(id: i32, delete_files: i32) {
    guard((), || {
        if let Ok(e) = realgame_torrent::engine() {
            e.remove(id as u32, delete_files != 0);
        }
    });
}

#[no_mangle]
pub extern "C" fn rp_torrent_shutdown() {
    guard((), realgame_torrent::shutdown);
}
