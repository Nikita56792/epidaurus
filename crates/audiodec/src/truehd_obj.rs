//! TrueHD Atmos: decode the 16-channel object presentation with the truehd
//! crate and render the objects to 7.1.4 with their OAMD positions.

use realgame_demux::Packet;
use std::sync::Arc;

use realgame_types::{AudioChunk, MediaResult, ObjectSnapshot, Speaker, LAYOUT_7_1_4};
use truehd::process::decode::Decoder;
use truehd::process::extract::Extractor;
use truehd::process::parse::Parser;
use truehd::utils::errors::ExtractError;

use crate::render::{ObjectRenderer, RenderMode};
use crate::AudioDecode;

const OBJECT_PRESENTATION: [bool; 4] = [false, false, false, true];
/// Emit chunks of at least this many frames (TrueHD AUs are only 40 samples).
/// Object mode uses short chunks: each carries one position update.
const CHUNK_SPEAKERS: usize = 1024;
const CHUNK_OBJECTS: usize = 480;

pub struct TrueHdObjectDecoder {
    extractor: Extractor,
    parser: Parser,
    decoder: Decoder,
    renderer: ObjectRenderer,
    mode: RenderMode,
    acc: Vec<Vec<f32>>,
    acc_pts: f64,
    acc_sources: Option<Arc<Vec<realgame_types::SourcePos>>>,
    channels: usize,
    next_pts: Option<f64>,
    sample_rate: u32,
    errors: u64,
}

impl TrueHdObjectDecoder {
    pub fn new(sample_rate: u32, mode: RenderMode) -> Self {
        let sr = if sample_rate > 0 { sample_rate } else { 48000 };
        let mut parser = Parser::default();
        parser.set_required_presentations(&OBJECT_PRESENTATION);
        TrueHdObjectDecoder {
            extractor: Extractor::default(),
            parser,
            decoder: Decoder::default(),
            renderer: ObjectRenderer::new(sr, mode),
            mode,
            acc: Vec::new(),
            acc_pts: 0.0,
            acc_sources: None,
            channels: 0,
            next_pts: None,
            sample_rate: sr,
            errors: 0,
        }
    }

    fn emit(&mut self, out: &mut Vec<AudioChunk>) {
        let frames = self.acc.first().map_or(0, |p| p.len());
        if frames == 0 {
            return;
        }
        let planes: Vec<Vec<f32>> = self.acc.iter_mut().map(std::mem::take).collect();
        let (layout, sources) = match self.mode {
            RenderMode::Speakers714 => (LAYOUT_7_1_4.to_vec(), None),
            RenderMode::Objects => (vec![Speaker::Unknown; planes.len()], self.acc_sources.take()),
        };
        out.push(AudioChunk { planes, frames, sample_rate: self.sample_rate, pts: self.acc_pts, layout, sources });
    }

    fn resync(&mut self) {
        self.parser.reset_for_next_major_sync();
        self.decoder.reset_for_next_major_sync();
    }
}

impl AudioDecode for TrueHdObjectDecoder {
    fn decode(&mut self, pkt: &Packet, out: &mut Vec<AudioChunk>) -> MediaResult<()> {
        if let Some(p) = pkt.pts() {
            match self.next_pts {
                Some(np) if (p - np).abs() < 0.05 => {}
                _ => {
                    // discontinuity (start, seek, broken timestamps)
                    self.emit(out);
                    self.next_pts = Some(p);
                    self.renderer.pts = p;
                }
            }
        }
        self.extractor.push_bytes(pkt.data());
        while let Some(frame) = self.extractor.next() {
            let frame = match frame {
                Ok(f) => f,
                Err(ExtractError::InsufficientData) => break,
                // damaged frames are skipped; the extractor resyncs on its own
                Err(_) => {
                    self.errors += 1;
                    continue;
                }
            };
            let au = match self.parser.parse(&frame) {
                Ok(au) => au,
                Err(_) => {
                    self.resync();
                    continue;
                }
            };
            let decoded = match self.decoder.decode_presentations(&au, &OBJECT_PRESENTATION) {
                Ok(d) => d,
                Err(_) => {
                    self.decoder.reset_for_next_major_sync();
                    continue;
                }
            };
            let Some(d) = decoded.iter().flatten().next() else { continue };
            if d.is_duplicate || d.sample_length == 0 {
                continue;
            }
            if d.sampling_frequency > 0 && d.sampling_frequency != self.sample_rate {
                self.emit(out);
                self.sample_rate = d.sampling_frequency;
                self.renderer = ObjectRenderer::new(self.sample_rate, self.mode);
                self.renderer.pts = self.next_pts.unwrap_or(0.0);
            }
            if self.mode == RenderMode::Objects && d.channel_count != self.channels {
                // element count changed: start a new chunk with the new width
                self.emit(out);
                self.acc.clear();
                self.channels = d.channel_count;
            }
            for p in &d.oamd {
                self.renderer.schedule(p);
            }
            if !self.renderer.saw_metadata {
                self.renderer.apply_labels(&d.channel_labels);
            }
            if self.acc.first().is_none_or(|p| p.is_empty()) {
                let np = *self.next_pts.get_or_insert(0.0);
                self.acc_pts = np;
                if self.mode == RenderMode::Objects {
                    // positions as of the first sample (after this AU's updates apply)
                    self.acc_sources = None;
                }
            }
            self.renderer.render(&d.pcm_data[..], d.sample_length, d.channel_count, &mut self.acc);
            if self.mode == RenderMode::Objects && self.acc_sources.is_none() {
                self.acc_sources = Some(Arc::new(self.renderer.sources(d.channel_count)));
            }
            let np = self.next_pts.get_or_insert(0.0);
            *np += d.sample_length as f64 / self.sample_rate.max(1) as f64;
            let chunk = if self.mode == RenderMode::Objects { CHUNK_OBJECTS } else { CHUNK_SPEAKERS };
            if self.acc.first().is_some_and(|p| p.len() >= chunk) {
                self.emit(out);
            }
        }
        Ok(())
    }

    fn drain(&mut self, out: &mut Vec<AudioChunk>) {
        self.emit(out);
    }

    fn flush(&mut self) {
        self.extractor = Extractor::default();
        self.parser = Parser::default();
        self.parser.set_required_presentations(&OBJECT_PRESENTATION);
        self.decoder = Decoder::default();
        self.renderer.reset_timing();
        self.acc.clear();
        self.acc_sources = None;
        self.channels = 0;
        self.next_pts = None;
    }

    fn name(&self) -> String {
        match self.mode {
            RenderMode::Objects => "Dolby TrueHD Atmos · objects".into(),
            RenderMode::Speakers714 => "Dolby TrueHD Atmos · rendered to 7.1.4".into(),
        }
    }

    fn renders_objects(&self) -> bool {
        true
    }

    fn take_objects(&mut self) -> Vec<ObjectSnapshot> {
        self.renderer.take_snapshots()
    }
}
