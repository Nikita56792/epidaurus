//! BitTorrent streaming on libtorrent-rasterbar — the engine of qBittorrent:
//! protocol encryption (MSE/PE), DHT, PEX, local peer discovery, UPnP/NAT-PMP,
//! uTP, web seeds and WebTorrent (WebRTC) peers.
//!
//! Streaming: the selected file downloads sequentially with everything ahead
//! of the read position at top priority, and a sliding window of pieces right
//! after it is time-critical (`set_piece_deadline`: requested from the fastest
//! peers, re-requested when late). While a file is being opened its tail is
//! time-critical too — containers keep their index there (MP4 moov, AVI idx1,
//! MKV cues). Reads wait for a verified piece and come straight from the file
//! on disk.

use std::collections::HashMap;
use std::ffi::{c_char, CStr, CString};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

#[allow(non_camel_case_types)]
mod ffi {
    use std::ffi::c_char;

    #[repr(C)]
    pub struct rplt {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct rplt_info {
        pub state: i32,
        pub has_metadata: i32,
        pub total: i64,
        pub done: i64,
        pub down: i32,
        pub up: i32,
        pub peers: i32,
        pub seeds: i32,
        pub known_peers: i32,
        pub webseeds: i32,
        pub webseeds_active: i32,
        pub num_files: i32,
        pub piece_length: i32,
        pub num_pieces: i32,
        pub sequential: i32,
        pub name: [c_char; 256],
        pub error: [c_char; 256],
        pub save_path: [c_char; 1024],
    }

    extern "C" {
        pub fn rplt_new(state_file: *const c_char, listen: *const c_char, trackers: *const c_char, err: *mut c_char, errlen: i32) -> *mut rplt;
        pub fn rplt_add_magnet(r: *mut rplt, uri: *const c_char, save: *const c_char, err: *mut c_char, errlen: i32) -> i32;
        pub fn rplt_add_torrent(r: *mut rplt, data: *const c_char, len: i64, save: *const c_char, err: *mut c_char, errlen: i32) -> i32;
        pub fn rplt_status(r: *mut rplt, id: i32, out: *mut rplt_info) -> i32;
        pub fn rplt_file(r: *mut rplt, id: i32, index: i32, size: *mut i64, offset: *mut i64, pad: *mut i32, path: *mut c_char, pathlen: i32) -> i32;
        pub fn rplt_select(r: *mut rplt, id: i32, file: i32) -> i32;
        pub fn rplt_focus(r: *mut rplt, id: i32, file: i32, pos: i64) -> i32;
        pub fn rplt_have(r: *mut rplt, id: i32, piece: i32) -> i32;
        pub fn rplt_deadline(r: *mut rplt, id: i32, piece: i32, ms: i32);
        pub fn rplt_reset_deadline(r: *mut rplt, id: i32, piece: i32);
        pub fn rplt_clear_deadlines(r: *mut rplt, id: i32);
        pub fn rplt_contiguous(r: *mut rplt, id: i32, file: i32, pos: i64) -> i64;
        pub fn rplt_file_map(r: *mut rplt, id: i32, file: i32, out: *mut u8, buckets: i32) -> i32;
        pub fn rplt_remove(r: *mut rplt, id: i32, delete_files: i32);
        pub fn rplt_listen_port(r: *mut rplt) -> i32;
        pub fn rplt_shutdown(r: *mut rplt);
    }
}

/// Extra public trackers (lowest tier): find peers fast even when the
/// torrent's own trackers are dead.
const TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://tracker.openbittorrent.com:6969/announce",
    "udp://explodie.org:6969/announce",
];

const MEDIA_EXT: &[&str] = &[
    "mkv", "mp4", "m4v", "mov", "avi", "webm", "ts", "m2ts", "mts", "mpg", "mpeg", "vob", "wmv", "flv", "ogv", "3gp",
    "rmvb", "divx", "mka", "flac", "mp3", "m4a", "aac", "ac3", "eac3", "dts", "thd", "opus", "ogg", "wav", "266", "vvc",
];

/// Time-critical pieces right after the read position.
const WINDOW_BYTES: u64 = 32 << 20;
/// Container tail fetched while a file is being opened.
const TAIL_BYTES: u64 = 4 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// Fetching metadata (magnet) or the .torrent file.
    Resolving = 0,
    /// Checking pieces already on disk.
    Checking = 1,
    Ready = 2,
    Error = 3,
}

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub name: String,
    pub size: u64,
    pub is_media: bool,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub state: State,
    pub name: String,
    pub files: Vec<FileEntry>,
    pub total: u64,
    pub progress: u64,
    pub down_bps: f64,
    pub up_bps: f64,
    pub peers_live: u32,
    pub peers_seen: u32,
    pub error: String,
    pub folder: String,
    pub webseeds: u32,
    pub webseeds_active: u32,
}

#[derive(Clone)]
struct FileInfo {
    /// Path inside the torrent, including the torrent's root folder.
    path: String,
    size: u64,
    offset: u64,
    pad: bool,
}

struct Entry {
    lt_id: Option<i32>,
    name: String,
    error: String,
    files: Option<Vec<FileInfo>>,
}

#[derive(Clone, Copy)]
struct Lt(*mut ffi::rplt);
unsafe impl Send for Lt {}
unsafe impl Sync for Lt {}

pub struct Engine {
    lt: Lt,
    entries: Arc<Mutex<HashMap<u32, Entry>>>,
    next: AtomicU32,
    pub folder: PathBuf,
}

static FOLDER: Mutex<Option<PathBuf>> = Mutex::new(None);
static ENGINE: OnceLock<std::result::Result<Engine, String>> = OnceLock::new();

/// Where downloads go; call before the first `engine()`.
pub fn configure(folder: &Path) {
    *FOLDER.lock().unwrap() = Some(folder.to_path_buf());
}

pub fn engine() -> std::result::Result<&'static Engine, String> {
    ENGINE
        .get_or_init(|| {
            let folder = FOLDER.lock().unwrap().clone().unwrap_or_else(|| std::env::temp_dir().join("Epidaurus Torrents"));
            Engine::new(folder).map_err(|e| format!("{e:#}"))
        })
        .as_ref()
        .map_err(|e| e.clone())
}

fn debug() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("RP_TORRENT_DEBUG").is_ok())
}

/// At quit: save resume data and close the session properly. Does nothing if
/// no torrent was opened. Later calls into the engine fail harmlessly.
pub fn shutdown() {
    if let Some(Ok(e)) = ENGINE.get() {
        unsafe { ffi::rplt_shutdown(e.lt.0) };
    }
}

fn cache_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("HOME")?).join("Library/Caches/Epidaurus");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// A listen port kept across launches: peers and routers (UPnP) remember it.
fn listen_port() -> u16 {
    let file = cache_dir().map(|d| d.join("port"));
    if let Some(p) = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()).and_then(|s| s.trim().parse().ok()) {
        return p;
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let p = 20000 + ((nanos ^ std::process::id()) % 40000) as u16;
    if let Some(f) = file {
        let _ = std::fs::write(f, p.to_string());
    }
    p
}

fn cstring(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

fn from_c(b: &[c_char]) -> String {
    unsafe { CStr::from_ptr(b.as_ptr()).to_string_lossy().into_owned() }
}

fn is_media(name: &str) -> bool {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    MEDIA_EXT.contains(&ext.as_str()) && !name.to_ascii_lowercase().contains("sample")
}

fn magnet_name(source: &str) -> String {
    url::Url::parse(source)
        .ok()
        .and_then(|u| u.query_pairs().find(|(k, _)| k == "dn").map(|(_, v)| v.into_owned()))
        .or_else(|| Path::new(source).file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "Торрент".into())
}

fn is_remote(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

/// Download a .torrent over HTTP(S) with the system curl.
fn fetch(url: &str) -> Result<Vec<u8>> {
    let out = std::process::Command::new("/usr/bin/curl")
        .args(["-sSfL", "--max-time", "60", "--max-filesize", "33554432", "--", url])
        .output()
        .context("curl")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

/// The torrent's own folder when every file of a multi-file torrent is in it.
fn common_root(files: &[FileInfo]) -> Option<String> {
    let first = files.first()?.path.split('/').next()?.to_string();
    let prefix = format!("{first}/");
    files.iter().all(|f| f.path.starts_with(&prefix)).then_some(first)
}

impl Engine {
    fn new(folder: PathBuf) -> Result<Engine> {
        std::fs::create_dir_all(&folder).with_context(|| format!("cannot create {}", folder.display()))?;
        let state = cache_dir().map(|d| d.join("session.dat")).unwrap_or_default();
        let port = listen_port();
        let listen = cstring(&format!("0.0.0.0:{port},[::]:{port}"));
        let trackers = cstring(&TRACKERS.join("\n"));
        let state_c = cstring(&state.to_string_lossy());
        let mut err = [0 as c_char; 512];
        let lt = unsafe { ffi::rplt_new(state_c.as_ptr(), listen.as_ptr(), trackers.as_ptr(), err.as_mut_ptr(), 512) };
        if lt.is_null() {
            bail!("libtorrent: {}", from_c(&err));
        }
        if debug() {
            eprintln!("[torrent] libtorrent session, port {}", unsafe { ffi::rplt_listen_port(lt) });
        }
        Ok(Engine { lt: Lt(lt), entries: Arc::default(), next: AtomicU32::new(1), folder })
    }

    /// Start adding a magnet link, http(s) .torrent URL or local .torrent
    /// path. Returns immediately; poll `status`.
    pub fn add(&self, source: &str) -> u32 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.entries
            .lock()
            .unwrap()
            .insert(id, Entry { lt_id: None, name: magnet_name(source), error: String::new(), files: None });
        let lt = self.lt;
        let entries = self.entries.clone();
        let save = self.folder.to_string_lossy().into_owned();
        let source = source.to_string();
        let remote = is_remote(&source);
        let work = move || {
            let lt = lt; // capture the Send wrapper, not the raw pointer field
            let res: Result<i32> = (|| {
                let save = cstring(&save);
                let mut err = [0 as c_char; 512];
                let lt_id = if source.starts_with("magnet:") {
                    let uri = cstring(&source);
                    unsafe { ffi::rplt_add_magnet(lt.0, uri.as_ptr(), save.as_ptr(), err.as_mut_ptr(), 512) }
                } else {
                    let bytes = if is_remote(&source) {
                        fetch(&source)?
                    } else {
                        std::fs::read(&source).with_context(|| format!("cannot read {source}"))?
                    };
                    unsafe {
                        ffi::rplt_add_torrent(lt.0, bytes.as_ptr() as *const c_char, bytes.len() as i64, save.as_ptr(), err.as_mut_ptr(), 512)
                    }
                };
                if lt_id < 0 {
                    bail!("{}", from_c(&err));
                }
                Ok(lt_id)
            })();
            let mut map = entries.lock().unwrap();
            match (map.get_mut(&id), res) {
                (Some(e), Ok(lt_id)) => e.lt_id = Some(lt_id),
                (Some(e), Err(err)) => e.error = format!("{err:#}"),
                // closed while the .torrent was downloading
                (None, Ok(lt_id)) => unsafe { ffi::rplt_remove(lt.0, lt_id, 0) },
                (None, Err(_)) => {}
            }
        };
        if remote {
            std::thread::spawn(work);
        } else {
            work();
        }
        id
    }

    fn lt_id(&self, id: u32) -> Result<i32> {
        let map = self.entries.lock().unwrap();
        let e = map.get(&id).context("unknown torrent")?;
        e.lt_id.context("torrent is not ready yet")
    }

    /// File table, cached once the metadata is in.
    fn files(&self, id: u32) -> Option<Vec<FileInfo>> {
        let lt_id = self.lt_id(id).ok()?;
        if let Some(f) = self.entries.lock().unwrap().get(&id).and_then(|e| e.files.clone()) {
            return Some(f);
        }
        let mut st = unsafe { std::mem::zeroed::<ffi::rplt_info>() };
        if unsafe { ffi::rplt_status(self.lt.0, lt_id, &mut st) } != 0 || st.has_metadata == 0 {
            return None;
        }
        let files: Vec<FileInfo> = (0..st.num_files)
            .filter_map(|i| {
                let (mut size, mut offset, mut pad) = (0i64, 0i64, 0i32);
                let mut path = [0 as c_char; 1024];
                let ok = unsafe { ffi::rplt_file(self.lt.0, lt_id, i, &mut size, &mut offset, &mut pad, path.as_mut_ptr(), 1024) };
                (ok == 0).then(|| FileInfo { path: from_c(&path), size: size as u64, offset: offset as u64, pad: pad != 0 })
            })
            .collect();
        if let Some(e) = self.entries.lock().unwrap().get_mut(&id) {
            e.files = Some(files.clone());
        }
        Some(files)
    }

    pub fn status(&self, id: u32) -> Option<Status> {
        let (lt_id, name, error) = {
            let map = self.entries.lock().unwrap();
            let e = map.get(&id)?;
            (e.lt_id, e.name.clone(), e.error.clone())
        };
        let mut s = Status {
            state: if error.is_empty() { State::Resolving } else { State::Error },
            name,
            files: Vec::new(),
            total: 0,
            progress: 0,
            down_bps: 0.0,
            up_bps: 0.0,
            peers_live: 0,
            peers_seen: 0,
            error,
            folder: self.folder.display().to_string(),
            webseeds: 0,
            webseeds_active: 0,
        };
        let Some(lt_id) = lt_id else { return Some(s) };
        let mut st = unsafe { std::mem::zeroed::<ffi::rplt_info>() };
        if unsafe { ffi::rplt_status(self.lt.0, lt_id, &mut st) } != 0 {
            return Some(s);
        }
        s.state = match st.state {
            0 => State::Resolving,
            1 => State::Checking,
            4 => State::Error,
            _ => State::Ready,
        };
        let n = from_c(&st.name);
        if !n.is_empty() {
            s.name = n;
        }
        if s.state == State::Error {
            s.error = from_c(&st.error);
        }
        s.total = st.total.max(0) as u64;
        s.progress = st.done.max(0) as u64;
        s.down_bps = st.down as f64;
        s.up_bps = st.up as f64;
        s.peers_live = st.peers.max(0) as u32;
        s.peers_seen = st.known_peers.max(st.peers).max(0) as u32;
        s.webseeds = st.webseeds.max(0) as u32;
        s.webseeds_active = st.webseeds_active.max(0) as u32;
        let save = from_c(&st.save_path);
        if let Some(files) = self.files(id) {
            // paths relative to the torrent's own folder
            let root = common_root(&files);
            s.folder = match &root {
                Some(r) => Path::new(&save).join(r).display().to_string(),
                None => save,
            };
            s.files = files
                .iter()
                .map(|f| {
                    let name = match &root {
                        Some(r) => f.path[r.len() + 1..].to_string(),
                        None => f.path.clone(),
                    };
                    FileEntry { is_media: is_media(&name) && !f.pad, size: f.size, name }
                })
                .collect();
        }
        if debug() {
            eprintln!(
                "[torrent] {:?} seq {} peers {} (seeds {}) known {} ↓ {:.2} MB/s web {}/{}",
                s.state,
                st.sequential,
                st.peers,
                st.seeds,
                st.known_peers,
                st.down as f64 / 1e6,
                st.webseeds_active,
                st.webseeds
            );
        }
        Some(s)
    }

    /// Cached single file entry without triggering a full libtorrent status RPC.
    pub fn file_entry(&self, id: u32, index: usize) -> Option<FileEntry> {
        let files = self.files(id)?;
        let f = files.get(index)?;
        let root = common_root(&files);
        let name = match &root {
            Some(r) => f.path[r.len() + 1..].to_string(),
            None => f.path.clone(),
        };
        Some(FileEntry { is_media: is_media(&name) && !f.pad, size: f.size, name })
    }

    /// Download only `file`.
    pub fn select(&self, id: u32, file: usize) -> Result<()> {
        let lt_id = self.lt_id(id)?;
        if unsafe { ffi::rplt_select(self.lt.0, lt_id, file as i32) } != 0 {
            bail!("no such file in torrent");
        }
        Ok(())
    }

    pub fn open(&self, id: u32, file: usize) -> Result<TorrentReader> {
        let lt_id = self.lt_id(id)?;
        let files = self.files(id).context("torrent metadata is not ready yet")?;
        let info = files.get(file).context("no such file in torrent")?.clone();
        self.select(id, file)?;
        let mut st = unsafe { std::mem::zeroed::<ffi::rplt_info>() };
        if unsafe { ffi::rplt_status(self.lt.0, lt_id, &mut st) } != 0 || st.piece_length <= 0 {
            bail!("torrent is not ready");
        }
        let mut r = TorrentReader {
            lt: self.lt,
            lt_id,
            file: file as i32,
            path: Path::new(&from_c(&st.save_path)).join(&info.path),
            fh: None,
            offset: info.offset,
            plen: st.piece_length as u64,
            size: info.size,
            pos: 0,
            shared_pos: Arc::default(),
            release_tail: Arc::default(),
            tail: Vec::new(),
            win: None,
            have_piece: -1,
        };
        if r.size > 4 * TAIL_BYTES {
            r.tail = (r.piece_of(r.size - TAIL_BYTES)..=r.last_piece()).collect();
        }
        r.update_window(0);
        Ok(r)
    }

    /// Per-bucket download fraction (0..=255) of a file.
    pub fn file_map(&self, id: u32, file: usize, buckets: usize) -> Vec<u8> {
        let Ok(lt_id) = self.lt_id(id) else { return Vec::new() };
        let mut out = vec![0u8; buckets.max(1)];
        let ok = unsafe { ffi::rplt_file_map(self.lt.0, lt_id, file as i32, out.as_mut_ptr(), out.len() as i32) };
        if ok == 0 {
            out
        } else {
            Vec::new()
        }
    }

    /// Bytes of `file` downloaded contiguously from `pos` on.
    pub fn contiguous_ahead(&self, id: u32, file: usize, pos: u64) -> u64 {
        let Ok(lt_id) = self.lt_id(id) else { return 0 };
        unsafe { ffi::rplt_contiguous(self.lt.0, lt_id, file as i32, pos as i64) }.max(0) as u64
    }

    pub fn remove(&self, id: u32, delete_files: bool) {
        let Some(e) = self.entries.lock().unwrap().remove(&id) else { return };
        if let Some(lt_id) = e.lt_id {
            unsafe { ffi::rplt_remove(self.lt.0, lt_id, delete_files as i32) };
        }
    }
}

/// Error from a blocking read.
#[derive(Debug)]
pub enum ReadError {
    /// `abort` returned true while waiting for data.
    Aborted,
    Io(std::io::Error),
}

/// Blocking reader over a torrent file; waits for missing pieces.
pub struct TorrentReader {
    lt: Lt,
    lt_id: i32,
    file: i32,
    path: PathBuf,
    fh: Option<File>,
    /// File start in the torrent's byte space.
    offset: u64,
    plen: u64,
    pub size: u64,
    pos: u64,
    /// Read position, visible to other threads (download-ahead estimate).
    shared_pos: Arc<AtomicU64>,
    release_tail: Arc<AtomicBool>,
    /// Container tail pieces, time-critical while the file is being opened.
    tail: Vec<i64>,
    /// Pieces [lo, hi) with deadlines ahead of the read position.
    win: Option<(i64, i64)>,
    /// Last piece known to be complete.
    have_piece: i64,
}

impl TorrentReader {
    fn piece_of(&self, pos: u64) -> i64 {
        ((self.offset + pos) / self.plen) as i64
    }

    fn last_piece(&self) -> i64 {
        self.piece_of(self.size.max(1) - 1)
    }

    /// Keep only the immediate front pieces time-critical so libtorrent can
    /// saturate all peers sequentially across the rest of the file instead of
    /// thrashing in time-critical endgame mode across a huge deadline window.
    fn update_window(&mut self, cur: i64) {
        // At most ~16 MB (or 2..=6 pieces) get time-critical deadlines;
        // sequential_download + set_sequential_range(cur) handle the rest at
        // full multi-peer speed.
        let w = ((WINDOW_BYTES / 2) / self.plen).clamp(2, 6) as i64;
        let jumped = match self.win {
            Some((lo, hi)) => cur < lo || cur > hi,
            None => true,
        };
        let (lt, id) = (self.lt.0, self.lt_id);
        let mut hi = if jumped {
            unsafe {
                ffi::rplt_clear_deadlines(lt, id);
                ffi::rplt_focus(lt, id, self.file, self.pos as i64);
            }
            for &p in &self.tail {
                unsafe { ffi::rplt_deadline(lt, id, p as i32, 400) };
            }
            cur
        } else {
            self.win.map(|w| w.1).unwrap_or(cur)
        };
        let end = (cur + w).min(self.last_piece() + 1);
        while hi < end {
            // Skip setting deadlines on pieces we already have so the picker
            // stays in full-speed parallel sequential mode when buffered ahead.
            let have = unsafe { ffi::rplt_have(lt, id, hi as i32) };
            if have == 0 {
                unsafe { ffi::rplt_deadline(lt, id, hi as i32, ((hi - cur) * 500) as i32) };
            }
            hi += 1;
        }
        self.win = Some((cur, hi.max(cur)));
    }

    /// Read into `buf`, waiting for the piece at the read position. `abort`
    /// is polled every 10 ms so seeks and shutdown never hang on a slow piece.
    pub fn read(&mut self, buf: &mut [u8], abort: &dyn Fn() -> bool) -> std::result::Result<usize, ReadError> {
        if self.pos >= self.size || buf.is_empty() {
            return Ok(0);
        }
        if !self.tail.is_empty() && self.release_tail.load(Ordering::Relaxed) {
            for p in std::mem::take(&mut self.tail) {
                unsafe { ffi::rplt_reset_deadline(self.lt.0, self.lt_id, p as i32) };
            }
        }
        let cur = self.piece_of(self.pos);
        self.update_window(cur);
        if cur != self.have_piece {
            let started = Instant::now();
            let mut logged = false;
            loop {
                match unsafe { ffi::rplt_have(self.lt.0, self.lt_id, cur as i32) } {
                    1 => break,
                    0 => {}
                    _ => {
                        if debug() {
                            eprintln!("[torrent] piece {cur}: torrent was removed");
                        }
                        return Err(ReadError::Io(std::io::Error::other("torrent was removed")));
                    }
                }
                if abort() {
                    return Err(ReadError::Aborted);
                }
                if debug() && !logged && started.elapsed() > Duration::from_secs(1) {
                    logged = true;
                    eprintln!("[torrent] read waiting for piece {cur} at {}", self.pos);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            self.have_piece = cur;
        }
        let piece_end = ((cur as u64 + 1) * self.plen).saturating_sub(self.offset);
        let n = (buf.len() as u64).min(piece_end - self.pos).min(self.size - self.pos) as usize;
        let fail = |what: &str, e: std::io::Error| {
            if debug() {
                eprintln!("[torrent] {what} {} at {} (+{n}): {e}", self.path.display(), self.pos);
            }
            ReadError::Io(e)
        };
        if self.fh.is_none() {
            let mut tries = 0;
            loop {
                match File::open(&self.path) {
                    Ok(f) => {
                        self.fh = Some(f);
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound && tries < 25 => {
                        if abort() {
                            return Err(ReadError::Aborted);
                        }
                        tries += 1;
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(e) => {
                        if abort() {
                            return Err(ReadError::Aborted);
                        }
                        return Err(fail("open", e));
                    }
                }
            }
        }
        self.fh.as_ref().unwrap().read_exact_at(&mut buf[..n], self.pos).map_err(|e| fail("read", e))?;
        self.pos += n as u64;
        self.shared_pos.store(self.pos, Ordering::Relaxed);
        Ok(n)
    }

    pub fn seek(&mut self, pos: u64) -> std::io::Result<u64> {
        if pos > self.size {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek past end"));
        }
        if debug() {
            eprintln!("[torrent] seek {} -> {pos}", self.pos);
        }
        self.pos = pos;
        self.shared_pos.store(pos, Ordering::Relaxed);
        Ok(pos)
    }

    pub fn position_handle(&self) -> Arc<AtomicU64> {
        self.shared_pos.clone()
    }

    /// Set once the container is open: the tail no longer needs priority.
    pub fn tail_release_handle(&self) -> Arc<AtomicBool> {
        self.release_tail.clone()
    }
}

impl Drop for TorrentReader {
    fn drop(&mut self) {
        // Reset only the deadlines belonging to this reader's window and tail,
        // never wiping deadlines belonging to a newly opened file in the same torrent.
        if let Some((lo, hi)) = self.win.take() {
            for p in lo..hi {
                unsafe { ffi::rplt_reset_deadline(self.lt.0, self.lt_id, p as i32) };
            }
        }
        for p in std::mem::take(&mut self.tail) {
            unsafe { ffi::rplt_reset_deadline(self.lt.0, self.lt_id, p as i32) };
        }
    }
}

/// Parse "torrent://<id>/<file>[/<name>]".
pub fn parse_url(url: &str) -> Result<(u32, usize)> {
    let rest = url.strip_prefix("torrent://").context("not a torrent url")?;
    let mut it = rest.split('/');
    let id = it.next().context("missing id")?.parse()?;
    let file = it.next().context("missing file index")?.parse()?;
    Ok((id, file))
}
