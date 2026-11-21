//! Video decode throughput: demux + decode + conversion to CVPixelBuffer as
//! fast as possible (no display). Usage: vbench <file> [hw=1]
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use realgame_demux::{Demuxer, MediaKind};
use realgame_videodec::VideoDecoder;

fn cpu_seconds() -> f64 {
    unsafe {
        let mut u: libc_rusage = std::mem::zeroed();
        getrusage(0, &mut u);
        let t = |tv: [i64; 2]| tv[0] as f64 + tv[1] as f64 / 1e6;
        t(u.ru_utime) + t(u.ru_stime)
    }
}

#[repr(C)]
struct libc_rusage {
    ru_utime: [i64; 2],
    ru_stime: [i64; 2],
    _rest: [i64; 14],
}

extern "C" {
    fn getrusage(who: i32, usage: *mut libc_rusage) -> i32;
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let hw = args.get(2).map(|v| v != "0").unwrap_or(true);
    let mut dm = Demuxer::open(&args[1], Arc::new(AtomicBool::new(false))).expect("open");
    let s = dm.streams().iter().find(|s| s.kind == MediaKind::Video).expect("no video").clone();
    dm.set_active(&[s.index]);
    let mut dec = VideoDecoder::new(&s.par, s.tb, hw, s.hdr).expect("decoder");
    println!("{} {}x{} decoder {}", args[1], s.width, s.height, dec.name);
    let (t0, c0) = (Instant::now(), cpu_seconds());
    let mut frames = 0u64;
    let mut first = None;
    loop {
        let pkt = dm.read().expect("read");
        match &pkt {
            Some(p) if p.stream_index() != s.index => continue,
            _ => {}
        }
        let eof = pkt.is_none();
        while !dec.send(pkt.as_ref()).expect("send") {
            while let Some(_f) = dec.receive().expect("receive") {
                frames += 1;
            }
        }
        while let Some(_f) = dec.receive().expect("receive") {
            frames += 1;
            first.get_or_insert(t0.elapsed());
        }
        if eof {
            break;
        }
    }
    let wall = t0.elapsed().as_secs_f64();
    let cpu = cpu_seconds() - c0;
    let maxrss = unsafe {
        let mut u: libc_rusage = std::mem::zeroed();
        getrusage(0, &mut u);
        u._rest[0] as f64 / 1e9
    };
    println!(
        "{frames} frames in {wall:.2} s = {:.1} fps | first frame after {:.0} ms | CPU {:.1} s ({:.1} cores busy) | peak RSS {maxrss:.2} GB",
        frames as f64 / wall,
        first.map(|d| d.as_secs_f64() * 1000.0).unwrap_or(f64::NAN),
        cpu,
        cpu / wall
    );
}
