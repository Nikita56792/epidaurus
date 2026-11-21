//! Headless playback harness: drives the C API like the app does (audio pulled
//! in real time, video pulled by the audio clock) and checks timing.
//! Usage: harness <media> [play_seconds] [seek1,seek2,...]
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::time::{Duration, Instant};

use realplayer::*;

extern "C" fn on_event(_ctx: *mut std::ffi::c_void, ev: i32, msg: *const c_char) {
    let m = if msg.is_null() { String::new() } else { unsafe { CStr::from_ptr(msg).to_string_lossy().into_owned() } };
    if ev != EV_SEEK_DONE {
        println!("  [event {ev}] {m}");
    }
}

fn cs(b: &[c_char]) -> String {
    unsafe { CStr::from_ptr(b.as_ptr()).to_string_lossy().into_owned() }
}

struct Run {
    audio_frames: u64,
    video_frames: u64,
    late_frames: u64,
    first_audio: f64,
    first_video: f64,
    eos: bool,
    max_av_gap: f64,
}

/// Play `secs` of wall time from the current serial, as the app would.
unsafe fn play(p: *mut rp_player, serial: u64, secs: f64) -> Run {
    let mut fmt: rp_audio_format = std::mem::zeroed();
    let has_audio = rp_get_audio_format(p, &mut fmt) == 0;
    let ch = fmt.channels.max(1) as usize;
    let rate = fmt.sample_rate.max(1) as f64;
    let block = 512usize;
    let mut bufs = vec![vec![0f32; block]; ch];
    let ptrs: Vec<*mut f32> = bufs.iter_mut().map(|b| b.as_mut_ptr()).collect();
    let mut r = Run { audio_frames: 0, video_frames: 0, late_frames: 0, first_audio: f64::NAN, first_video: f64::NAN, eos: false, max_av_gap: 0.0 };
    let t0 = Instant::now();
    let mut clock = f64::NAN;
    let mut clock_at = Instant::now();
    let mut pending: Option<rp_video_frame> = None;
    let mut audio_eos = !has_audio;
    let mut video_eos = false;
    while t0.elapsed().as_secs_f64() < secs {
        // audio: one 512-frame block every 512/rate seconds
        if has_audio && !audio_eos {
            let want = (t0.elapsed().as_secs_f64() * rate) as u64;
            while r.audio_frames < want {
                let (mut pts, mut eos) = (0.0, 0);
                let n = rp_read_audio(p, serial, ptrs.as_ptr(), ch as i32, block as i32, &mut pts, &mut eos);
                if n == 0 {
                    if eos != 0 {
                        audio_eos = true;
                    }
                    break;
                }
                if r.first_audio.is_nan() {
                    r.first_audio = pts;
                }
                clock = pts + n as f64 / rate;
                clock_at = Instant::now();
                r.audio_frames += n as u64;
            }
        }
        let now_clock = if clock.is_nan() {
            if has_audio { f64::NAN } else { r.first_video.max(0.0) + t0.elapsed().as_secs_f64() }
        } else {
            clock + clock_at.elapsed().as_secs_f64()
        };
        // video: show every frame whose pts has come
        loop {
            if pending.is_none() {
                let mut f: rp_video_frame = std::mem::zeroed();
                match rp_read_video(p, serial, &mut f) {
                    1 => {
                        if r.first_video.is_nan() {
                            r.first_video = f.pts;
                        }
                        pending = Some(f);
                    }
                    -1 => {
                        video_eos = true;
                        break;
                    }
                    _ => break,
                }
            }
            let f = pending.as_mut().unwrap();
            if now_clock.is_nan() || f.pts > now_clock {
                break;
            }
            let late = now_clock - f.pts;
            if late > 0.05 {
                r.late_frames += 1;
            }
            r.max_av_gap = r.max_av_gap.max(late);
            r.video_frames += 1;
            rp_video_frame_release(f);
            pending = None;
        }
        if audio_eos && video_eos {
            r.eos = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if let Some(mut f) = pending {
        rp_video_frame_release(&mut f);
    }
    r
}

/// Magnet / .torrent: add it, wait for metadata, pick the largest media file
/// and return its torrent:// URL; print swarm stats every 2 s meanwhile.
unsafe fn torrent_url(source: &str) -> String {
    use realplayer::torrent::*;
    let dir = CString::new(std::env::var("RP_TORRENT_DIR").unwrap_or("/tmp/rp-torrent-test".into())).unwrap();
    rp_torrent_configure(dir.as_ptr());
    let mut err = [0 as c_char; 512];
    let src = CString::new(source).unwrap();
    let t = Instant::now();
    let id = rp_torrent_add(src.as_ptr(), err.as_mut_ptr(), 512);
    if id < 0 {
        println!("torrent add failed: {}", cs(&err));
        std::process::exit(1);
    }
    let mut st: rp_torrent_info = std::mem::zeroed();
    loop {
        rp_torrent_status(id, &mut st);
        if st.state >= 2 || t.elapsed() > Duration::from_secs(180) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if st.state != 2 {
        println!("torrent not ready (state {}): {}", st.state, cs(&st.error));
        std::process::exit(1);
    }
    println!("torrent metadata in {:.0} ms: {:?}, {} files", t.elapsed().as_secs_f64() * 1000.0, cs(&st.name), st.file_count);
    if std::env::var("RP_META_ONLY").is_ok() {
        std::process::exit(0);
    }
    let mut best = (-1, 0i64, String::new());
    for i in 0..st.file_count {
        let mut f: rp_torrent_entry = std::mem::zeroed();
        rp_torrent_file(id, i, &mut f);
        println!("  file {i}: {} ({:.1} MB) media={}", cs(&f.name), f.size as f64 / 1e6, f.is_media);
        if f.is_media != 0 && f.size > best.1 {
            best = (i, f.size, cs(&f.name));
        }
    }
    let file = std::env::var("RP_FILE").ok().and_then(|v| v.parse().ok()).unwrap_or(best.0);
    rp_torrent_select(id, file);
    std::thread::spawn(move || {
        let t = Instant::now();
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let mut st: rp_torrent_info = std::mem::zeroed();
            rp_torrent_status(id, &mut st);
            let mut map = [0u8; 40];
            rp_torrent_file_map(id, file, map.as_mut_ptr(), 40);
            let bar: String = map.iter().map(|&b| match b { 0 => '.', 255 => '#', _ => '+' }).collect();
            println!(
                "  [torrent {:4.0}s] {:.1}/{:.1} MB  ↓ {:.2} MB/s  ↑ {:.2} MB/s  peers {}/{}  web {}/{}  [{bar}]",
                t.elapsed().as_secs_f64(), st.downloaded as f64 / 1e6, st.total as f64 / 1e6,
                st.down_speed / 1e6, st.up_speed / 1e6, st.peers, st.peers_seen, st.webseeds_active, st.webseeds
            );
        }
    });
    format!("torrent://{id}/{file}/{}", best.2.rsplit('/').next().unwrap_or(""))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut src = args[1].clone();
    if src.starts_with("magnet:") || src.ends_with(".torrent") {
        src = unsafe { torrent_url(&src) };
        println!("streaming {src}");
    }
    let url = CString::new(src).unwrap();
    let secs: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(3.0);
    let seeks: Vec<f64> = args.get(3).map(|s| s.split(',').filter_map(|x| x.parse().ok()).collect()).unwrap_or_default();
    unsafe {
        let mut err = [0 as c_char; 512];
        let t = Instant::now();
        let opts = CString::new(std::env::var("RP_OPTS").unwrap_or("alang=rus,eng;atmos=objects".into())).unwrap();
        let p = rp_open(url.as_ptr(), opts.as_ptr(), err.as_mut_ptr(), 512);
        if p.is_null() {
            println!("open failed: {}", cs(&err));
            std::process::exit(1);
        }
        println!("opened in {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
        rp_set_event_cb(p, Some(on_event), std::ptr::null_mut());
        let mut mi: rp_media_info = std::mem::zeroed();
        rp_get_media_info(p, &mut mi);
        println!("format {} duration {:.1}s seekable {} chapters {}", cs(&mi.format), mi.duration, mi.seekable, mi.chapter_count);
        for i in 0..rp_track_count(p) {
            let mut tr: rp_track = std::mem::zeroed();
            rp_get_track(p, i, &mut tr);
            println!(
                "  track id={} type={} sel={} {} [{}] lang={} title={:?} {}x{} {:.3}fps hdr={} dv={} ch={} {} atmos={}",
                tr.id, tr.type_, tr.selected, cs(&tr.codec), cs(&tr.codec_desc), cs(&tr.language), cs(&tr.title),
                tr.width, tr.height, tr.fps, tr.hdr, tr.dovi_profile, tr.channels, cs(&tr.layout), tr.atmos
            );
        }
        rp_start(p);
        // wait for the audio format like the app does
        let t = Instant::now();
        let mut fmt: rp_audio_format = std::mem::zeroed();
        while t.elapsed() < Duration::from_secs(5) {
            if rp_get_audio_format(p, &mut fmt) == 0 && fmt.version > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        println!("audio format after {:.0} ms: {} ch @ {} Hz, objects={} layout={} decoder={}", t.elapsed().as_secs_f64() * 1000.0, fmt.channels, fmt.sample_rate, fmt.objects, cs(&fmt.layout), cs(&fmt.decoder));
        // let the queues prime
        std::thread::sleep(Duration::from_millis(300));
        let r = play(p, rp_serial(p), secs);
        report(p, "start", 0.0, &r, secs);
        for &s in &seeks {
            let t = Instant::now();
            let serial = rp_seek(p, s, 1);
            // wait until the first audio or video is ready
            loop {
                let mut pts = 0.0;
                if rp_peek_video(p, serial, &mut pts) == 1 || rp_audio_buffered(p) > 0.2 || t.elapsed() > Duration::from_secs(5) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let ready = t.elapsed().as_secs_f64() * 1000.0;
            let r = play(p, serial, secs);
            println!("  seek → {s}: ready after {ready:.0} ms");
            report(p, "seek", s, &r, secs);
        }
        let mut st: rp_stats = std::mem::zeroed();
        rp_get_stats(p, &mut st);
        println!("decoder {} hw={} decoded={} dropped={}", cs(&st.video_decoder), st.video_hw, st.frames_decoded, st.frames_dropped);
        let mut sub: rp_subtitle = std::mem::zeroed();
        let mut objs = [std::mem::zeroed::<rp_object>(); 32];
        let n = rp_get_objects(p, 0.0, objs.as_mut_ptr(), 32);
        let _ = n;
        rp_get_subtitle(p, 0.0, &mut sub);
        let t = Instant::now();
        rp_close(p);
        println!("closed in {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
        let t = Instant::now();
        realplayer::torrent::rp_torrent_shutdown();
        println!("torrent session closed in {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
    }
}

unsafe fn report(_p: *mut rp_player, what: &str, target: f64, r: &Run, secs: f64) {
    println!(
        "  {what}: audio {:.2}s from pts {:.3} | video {} frames ({:.1} fps) from pts {:.3} | late {} | max lateness {:.0} ms | eos {} | target {:.3}",
        r.audio_frames as f64 / 48000.0,
        r.first_audio,
        r.video_frames,
        r.video_frames as f64 / secs,
        r.first_video,
        r.late_frames,
        r.max_av_gap * 1000.0,
        r.eos,
        target
    );
}
