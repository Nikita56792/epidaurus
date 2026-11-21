//! Render a TrueHD Atmos track to a 12-channel 7.1.4 WAV and print stats.
//! Usage: atmos_render <media> <start_s> <seconds> [out.wav]
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Instant;

use realgame_audiodec::{create, AtmosMode, AudioOptions, LiveWidth, UpmixMode};
use realgame_demux::{Demuxer, MediaKind};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let start: f64 = a[2].parse().unwrap();
    let secs: f64 = a[3].parse().unwrap();
    let mut dm = Demuxer::open(&a[1], Arc::new(AtomicBool::new(false))).expect("open");
    let st = dm.streams().iter().find(|s| s.kind == MediaKind::Audio).cloned().expect("audio");
    println!("stream: {} | {} | {} ch | atmos={:?}", st.codec_desc, st.layout, st.channels, st.atmos);
    dm.set_active(&[st.index]);
    dm.seek(start).unwrap();
    let (mut dec, layout) = create(
        &st,
        &AudioOptions {
            atmos: if std::env::var("OBJ").is_ok() { AtmosMode::Objects } else { AtmosMode::Speakers },
            drc: 0.0,
            upmix: UpmixMode::Off,
            upmix_width: LiveWidth::new(0.75),
            upmix_model: String::new(),
        },
    )
    .unwrap();
    println!("decoder: {} -> {:?}", dec.name(), layout.iter().map(|s| s.name()).collect::<Vec<_>>());
    let t0 = Instant::now();
    let mut chunks = Vec::new();
    let mut first_pts = None;
    let mut last_end: Option<f64> = None;
    let mut gaps = 0;
    let mut total = 0usize;
    let mut sr = 48000;
    while let Some(p) = dm.read().unwrap() {
        if p.stream_index() != st.index { continue; }
        let mut out = Vec::new();
        dec.decode(&p, &mut out).unwrap();
        for c in out {
            if first_pts.is_none() { first_pts = Some(c.pts); }
            if let Some(e) = last_end { if (c.pts - e).abs() > 0.002 { gaps += 1; if gaps < 5 { println!("  discontinuity: expected {e:.4} got {:.4}", c.pts); } } }
            last_end = Some(c.pts + c.duration());
            total += c.frames; sr = c.sample_rate;
            chunks.push(c);
        }
        if total as f64 / sr as f64 >= secs { break; }
    }
    let el = t0.elapsed().as_secs_f64();
    let dur = total as f64 / sr as f64;
    println!("rendered {dur:.1}s in {el:.2}s ({:.0}x realtime), first pts {:.3} (seek target {start}), discontinuities {gaps}, snapshots {}", dur / el, first_pts.unwrap_or(-1.0), dec.take_objects().len());
    let nch = chunks[0].planes.len();
    let mut rms = vec![0f64; nch]; let mut peak = vec![0f32; nch];
    for c in &chunks { for (i, p) in c.planes.iter().enumerate() { for &s in p { rms[i] += (s as f64) * (s as f64); peak[i] = peak[i].max(s.abs()); } } }
    for (i, s) in layout.iter().enumerate() { println!("  {:>4}: rms {:6.1} dBFS  peak {:5.2}", s.name(), 10.0 * (rms[i] / total as f64).max(1e-12).log10(), peak[i]); }
    if let Some(path) = a.get(4) {
        let mut data = Vec::with_capacity(total * nch * 4);
        for c in &chunks { for i in 0..c.frames { for p in &c.planes { data.extend_from_slice(&p[i].to_le_bytes()); } } }
        let mut w = Vec::new();
        let ext_size = 40u32;
        w.extend_from_slice(b"RIFF"); w.extend_from_slice(&(4 + 8 + ext_size + 8 + data.len() as u32).to_le_bytes()); w.extend_from_slice(b"WAVE");
        w.extend_from_slice(b"fmt "); w.extend_from_slice(&ext_size.to_le_bytes());
        w.extend_from_slice(&0xFFFEu16.to_le_bytes()); w.extend_from_slice(&(nch as u16).to_le_bytes()); w.extend_from_slice(&sr.to_le_bytes());
        w.extend_from_slice(&(sr * 4 * nch as u32).to_le_bytes()); w.extend_from_slice(&(4 * nch as u16).to_le_bytes()); w.extend_from_slice(&32u16.to_le_bytes());
        w.extend_from_slice(&22u16.to_le_bytes()); w.extend_from_slice(&32u16.to_le_bytes());
        // FL FR FC LFE BL BR SL SR TFL TFR TBL TBR mask: 0x3 |0x4|0x8|0x10|0x20|0x200|0x400|0x1000|0x4000|0x8000|0x20000
        let mask: u32 = 0x1|0x2|0x4|0x8|0x10|0x20|0x200|0x400|0x1000|0x4000|0x8000|0x20000;
        w.extend_from_slice(&mask.to_le_bytes());
        w.extend_from_slice(&[0x03,0,0,0,0,0,0x10,0,0x80,0,0,0xAA,0,0x38,0x9B,0x71]);
        w.extend_from_slice(b"data"); w.extend_from_slice(&(data.len() as u32).to_le_bytes()); w.extend_from_slice(&data);
        std::fs::write(path, w).unwrap();
        println!("wrote {path}");
    }
}
