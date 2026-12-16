//! Subtitle cue storage for embedded and external tracks.

use realgame_demux::subtitle::{close_open_ends, Cue, SubtitleDecoder};
use realgame_demux::Packet;

pub struct SubTrack {
    pub id: i32,
    decoder: Option<SubtitleDecoder>,
    pub cues: Vec<Cue>,
    pub is_bitmap: bool,
}

#[derive(Default)]
pub struct SubStore {
    pub tracks: Vec<SubTrack>,
    /// Last time the app asked for subtitles (prunes bitmap memory).
    last_query: f64,
    pub revision: u64,
}

impl SubStore {
    pub fn add_embedded(&mut self, id: i32, dec: Option<SubtitleDecoder>) {
        let is_bitmap = dec.as_ref().is_some_and(|d| d.is_bitmap);
        self.tracks.push(SubTrack { id, decoder: dec, cues: Vec::new(), is_bitmap });
    }

    pub fn add_external(&mut self, id: i32, cues: Vec<Cue>) {
        let is_bitmap = cues.iter().any(|c| c.is_bitmap());
        self.tracks.push(SubTrack { id, decoder: None, cues, is_bitmap });
        self.revision += 1;
    }

    pub fn decode(&mut self, id: i32, pkt: &Packet, start_offset: f64) {
        let last_query = self.last_query;
        let Some(t) = self.tracks.iter_mut().find(|t| t.id == id) else { return };
        let Some(dec) = t.decoder.as_mut() else { return };
        for cue in dec.decode(pkt, start_offset) {
            // Close the previous open-ended event (PGS) at this one's start.
            if let Some(prev) = t.cues.iter_mut().rev().find(|c| c.start < cue.start) {
                if prev.end.is_infinite() || (t.is_bitmap && prev.end > cue.start) {
                    prev.end = cue.start;
                }
            }
            if cue.text.is_empty() && cue.rects.is_empty() {
                continue; // clear marker
            }
            // Re-read after a backward seek: skip duplicates (comparing rect geometry for bitmaps).
            if t.cues.iter().any(|c| {
                (c.start - cue.start).abs() < 0.001
                    && c.text == cue.text
                    && c.rects.len() == cue.rects.len()
                    && c.rects
                        .iter()
                        .zip(&cue.rects)
                        .all(|(a, b)| a.x == b.x && a.y == b.y && a.w == b.w && a.h == b.h)
            }) {
                continue;
            }
            let at = t.cues.partition_point(|c| c.start <= cue.start);
            t.cues.insert(at, cue);
            self.revision += 1;
        }
        if t.is_bitmap {
            // bitmaps are big: keep a window around the playback position
            t.cues.retain(|c| c.end > last_query - 30.0 && c.start < last_query + 120.0);
        }
    }

    /// Update the pruning cursor even when subtitles are currently disabled.
    pub fn touch_query(&mut self, time: f64) {
        self.last_query = time;
    }

    /// Bitmap decoders keep state between packets; reset after seeks, drop
    /// open-ended cues that would otherwise stick/stretch across the jump, and
    /// move the pruning window to the seek target.
    pub fn after_seek(&mut self, target: f64) {
        self.last_query = target;
        for t in &mut self.tracks {
            if t.decoder.is_some() {
                // Drop open-ended embedded cues (PGS) so they neither linger at
                // the new seek position nor stretch across the skipped interval.
                t.cues.retain(|c| !c.end.is_infinite());
                if t.is_bitmap {
                    t.cues.retain(|c| c.end > target - 30.0 && c.start < target + 120.0);
                    if let Some(d) = t.decoder.as_mut() {
                        d.flush();
                    }
                }
            }
        }
        self.revision += 1;
    }

    pub fn finish(&mut self) {
        for t in &mut self.tracks {
            close_open_ends(&mut t.cues);
        }
    }

    /// Active cues of a track at `time`, oldest first.
    pub fn active(&mut self, id: i32, time: f64) -> Vec<Cue> {
        self.last_query = time;
        let Some(t) = self.tracks.iter().find(|t| t.id == id) else { return Vec::new() };
        let end = t.cues.partition_point(|c| c.start <= time);
        t.cues[..end].iter().filter(|c| c.end > time).cloned().collect()
    }
}
