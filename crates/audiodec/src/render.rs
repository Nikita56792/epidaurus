//! Dolby Atmos object rendering for the TrueHD object presentation.
//!
//! Two output modes:
//! * `Objects` (headphones): every element stays a separate signal with its
//!   exact, continuously ramped position; the app renders each one as an HRTF
//!   point source, the way Dolby's binaural renderer does. Gains are applied
//!   here sample-accurately.
//! * `Speakers714`: power-preserving panning in the Dolby room cube onto a
//!   7.1.4 loudspeaker layout (for real multichannel speaker systems).
//!
//! Room cube: x -1 left … +1 right, y -1 back … +1 front, z 0 ear level … 1 top.

use std::collections::VecDeque;
use std::f32::consts::FRAC_PI_2;

use oamd::{ObjectAudioMetadataPayload, SpeakerLabels, GAIN_MINUS_INFINITY};
use realgame_types::{ObjectPosition, ObjectSnapshot, SourcePos};
use truehd::structs::channel::ChannelLabel;

pub const OUT_CH: usize = 12;
pub const MAX_IN: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RenderMode {
    Objects,
    Speakers714,
}

// Output indices in realgame_types::LAYOUT_7_1_4 order.
const L: usize = 0;
const R: usize = 1;
const C: usize = 2;
const LFE: usize = 3;
const LS: usize = 4;
const RS: usize = 5;
const LB: usize = 6;
const RB: usize = 7;
const LTF: usize = 8;
const RTF: usize = 9;
const LTR: usize = 10;
const RTR: usize = 11;

type Gains = [f32; OUT_CH];

fn pair(x: f32, x0: f32, x1: f32) -> (f32, f32) {
    let u = ((x - x0) / (x1 - x0)).clamp(0.0, 1.0) * FRAC_PI_2;
    (u.cos(), u.sin())
}

/// Pan across a row of speakers sorted by x.
fn row(g: &mut Gains, speakers: &[(usize, f32)], x: f32, w: f32) {
    if speakers.len() == 1 {
        g[speakers[0].0] += w;
        return;
    }
    let x = x.clamp(speakers[0].1, speakers[speakers.len() - 1].1);
    for s in speakers.windows(2) {
        let ((a, xa), (b, xb)) = (s[0], s[1]);
        if x <= xb {
            let (ga, gb) = pair(x, xa, xb);
            g[a] += ga * w;
            g[b] += gb * w;
            return;
        }
    }
}

/// Power-preserving 7.1.4 gains for a point at (x, y, z) in the room cube.
pub fn pan(x: f32, y: f32, z: f32) -> Gains {
    let mut g = [0.0; OUT_CH];
    let (x, y, z) = (x.clamp(-1.0, 1.0), y.clamp(-1.0, 1.0), z.clamp(0.0, 1.0));
    let (ear, top) = pair(z, 0.0, 1.0);
    const FRONT: [(usize, f32); 3] = [(L, -1.0), (C, 0.0), (R, 1.0)];
    const SIDE: [(usize, f32); 2] = [(LS, -1.0), (RS, 1.0)];
    const BACK: [(usize, f32); 2] = [(LB, -1.0), (RB, 1.0)];
    if ear > 1e-6 {
        if y >= 0.0 {
            let (gs, gf) = pair(y, 0.0, 1.0);
            row(&mut g, &SIDE, x, ear * gs);
            row(&mut g, &FRONT, x, ear * gf);
        } else {
            let (gb, gs) = pair(y, -1.0, 0.0);
            row(&mut g, &BACK, x, ear * gb);
            row(&mut g, &SIDE, x, ear * gs);
        }
    }
    if top > 1e-6 {
        let (gr, gf) = pair(y, -1.0, 1.0);
        row(&mut g, &[(LTR, -1.0), (RTR, 1.0)], x, top * gr);
        row(&mut g, &[(LTF, -1.0), (RTF, 1.0)], x, top * gf);
    }
    g
}

/// Blend a point source towards a diffuse spread (object size 0..1) while
/// keeping total power.
fn spread(mut g: Gains, size: f32) -> Gains {
    if size <= 0.01 {
        return g;
    }
    let s = size.clamp(0.0, 1.0);
    let diffuse = 1.0 / (OUT_CH as f32 - 1.0);
    for (i, v) in g.iter_mut().enumerate() {
        if i != LFE {
            *v = ((1.0 - s) * *v * *v + s * diffuse).sqrt();
        }
    }
    g
}

/// Cube position of a Dolby bed speaker label (OAMD numbering); None = LFE.
fn bed_pos(label: usize) -> Option<(f32, f32, f32)> {
    match SpeakerLabels::from_u8(label as u8) {
        Some(SpeakerLabels::LFE) | Some(SpeakerLabels::LFE2) | None => None,
        Some(l) => {
            let p = l.pos();
            Some((p[0], p[1], p[2].max(0.0)))
        }
    }
}

/// Cube position for a channel label of a channel-based presentation.
fn label_pos(l: ChannelLabel) -> Option<(f32, f32, f32)> {
    use ChannelLabel::*;
    Some(match l {
        LFE | LFE2 => return None,
        L => (-1.0, 1.0, 0.0),
        R => (1.0, 1.0, 0.0),
        C => (0.0, 1.0, 0.0),
        Ls | Lsd => (-1.0, 0.0, 0.0),
        Rs | Rsd => (1.0, 0.0, 0.0),
        Lb => (-1.0, -1.0, 0.0),
        Rb => (1.0, -1.0, 0.0),
        Cb => (0.0, -1.0, 0.0),
        Lsc => (-0.5, 1.0, 0.0),
        Rsc => (0.5, 1.0, 0.0),
        Lw => (-1.0, 0.677, 0.0),
        Rw => (1.0, 0.677, 0.0),
        Tfl => (-1.0, 1.0, 1.0),
        Tfr => (1.0, 1.0, 1.0),
        Tfc => (0.0, 1.0, 1.0),
        Tsl => (-1.0, 0.0, 1.0),
        Tsr => (1.0, 0.0, 1.0),
        Tc => (0.0, 0.0, 1.0),
        Tbl => (-1.0, -1.0, 1.0),
        Tbr => (1.0, -1.0, 1.0),
    })
}

#[derive(Clone, Copy)]
struct Chan {
    // shared state
    known: bool,
    is_bed: bool,
    is_lfe: bool,
    left: u32,
    // object mode: scalar gain + position ramps
    gain: f32,
    gain_step: f32,
    gain_target: f32,
    pos: [f32; 3],
    pos_step: [f32; 3],
    pos_target: [f32; 3],
    size: f32,
    // 7.1.4 mode: gain vector ramps
    cur: Gains,
    step: Gains,
    target: Gains,
    energy: f32,
}

impl Default for Chan {
    fn default() -> Self {
        Chan {
            known: false,
            is_bed: false,
            is_lfe: false,
            left: 0,
            gain: 0.0,
            gain_step: 0.0,
            gain_target: 0.0,
            pos: [0.0, 1.0, 0.0],
            pos_step: [0.0; 3],
            pos_target: [0.0, 1.0, 0.0],
            size: 0.0,
            cur: [0.0; OUT_CH],
            step: [0.0; OUT_CH],
            target: [0.0; OUT_CH],
            energy: 0.0,
        }
    }
}

struct Target {
    ch: usize,
    /// None = LFE
    pos: Option<(f32, f32, f32)>,
    gain: f32,
    size: f32,
    is_bed: bool,
}

struct Update {
    at: u64,
    ramp: u32,
    targets: Vec<Target>,
}

pub struct ObjectRenderer {
    ch: [Chan; MAX_IN],
    pending: VecDeque<Update>,
    /// Absolute sample index of the next input sample.
    pos: u64,
    sample_rate: u32,
    pub mode: RenderMode,
    pub saw_metadata: bool,
    last_snapshot: u64,
    snapshots: Vec<ObjectSnapshot>,
    /// pts of sample `pos`.
    pub pts: f64,
}

impl ObjectRenderer {
    pub fn new(sample_rate: u32, mode: RenderMode) -> Self {
        ObjectRenderer {
            ch: [Chan::default(); MAX_IN],
            pending: VecDeque::new(),
            pos: 0,
            sample_rate: sample_rate.max(1),
            mode,
            saw_metadata: false,
            last_snapshot: 0,
            snapshots: Vec::new(),
            pts: 0.0,
        }
    }

    /// Forget timing (after a seek) but keep the last known layout so sound
    /// continues until the next metadata update arrives (~30 ms).
    pub fn reset_timing(&mut self) {
        self.pending.clear();
        self.snapshots.clear();
        for c in self.ch.iter_mut() {
            c.cur = c.target;
            c.gain = c.gain_target;
            c.pos = c.pos_target;
            c.left = 0;
            c.energy = 0.0;
        }
    }

    pub fn take_snapshots(&mut self) -> Vec<ObjectSnapshot> {
        std::mem::take(&mut self.snapshots)
    }

    /// Current per-channel positions (object mode metadata).
    pub fn sources(&self, nch: usize) -> Vec<SourcePos> {
        self.ch
            .iter()
            .take(nch.min(MAX_IN))
            .map(|c| SourcePos {
                x: c.pos[0],
                y: c.pos[1],
                z: c.pos[2],
                size: c.size,
                is_lfe: c.is_lfe,
                is_bed: c.is_bed,
                active: c.known && (c.gain > 0.0 || c.gain_target > 0.0),
            })
            .collect()
    }

    /// Schedule an OAMD payload that arrived with the access unit starting at
    /// the current position.
    pub fn schedule(&mut self, p: &ObjectAudioMetadataPayload) {
        let Some(oe) = &p.object_element else { return };
        let positions = p.get_damf_pos();
        let beds: Vec<usize> = p
            .program_assignment
            .bed_assignment
            .iter()
            .flat_map(|b| b.to_index_vec())
            .collect();
        let info = &oe.md_update_info;
        let blocks = info.num_obj_info_blocks.max(1);
        let au_samples = ((self.sample_rate as u64) / 1200).max(40);
        for b in 0..blocks {
            let ramp = info.block_update_info.get(b).map(|u| u.ramp_duration as u32).unwrap_or(0);
            // Payloads normally carry one block; extra blocks are spaced one AU apart (40 @ 48 kHz, 80 @ 96 kHz).
            let block_offset = (b as u64) * au_samples;
            let mut targets = Vec::new();
            for (i, obj) in oe.object_data.iter().enumerate().take(MAX_IN) {
                let Some(od) = obj.get(b).or(obj.last()) else { continue };
                let gain = if od.b_object_not_active || od.object_basic_info.object_gain == GAIN_MINUS_INFINITY {
                    0.0
                } else {
                    10f32.powf(od.object_basic_info.object_gain as f32 / 20.0)
                };
                if od.b_object_in_bed_or_isf {
                    let pos = beds
                        .get(i)
                        .copied()
                        .map(bed_pos)
                        .unwrap_or(Some((0.0, 1.0, 0.0)));
                    targets.push(Target { ch: i, pos, gain, size: 0.0, is_bed: true });
                } else {
                    let pos = positions.get(i).and_then(|v| v.get(b).or(v.last())).copied().unwrap_or([0.0, 1.0, 0.0]);
                    let ri = &od.object_render_info;
                    // Dolby home rendering has no speakers below ear level.
                    let z = if ri.b_enable_elevation { (pos[2] as f32).max(0.0) } else { 0.0 };
                    targets.push(Target {
                        ch: i,
                        pos: Some((pos[0] as f32, pos[1] as f32, z)),
                        gain,
                        size: ri.object_size[0] as f32,
                        is_bed: false,
                    });
                }
            }
            let at = self.pos + info.sample_offset as u64 + p.evo_sample_offset + block_offset;
            let idx = self.pending.partition_point(|u| u.at <= at);
            self.pending.insert(idx, Update { at, ramp, targets });
        }
        self.saw_metadata = true;
    }

    /// Before any OAMD arrives, route channels by their presentation labels.
    pub fn apply_labels(&mut self, labels: &[ChannelLabel]) {
        let targets: Vec<Target> = labels
            .iter()
            .enumerate()
            .take(MAX_IN)
            .filter(|(i, _)| !self.ch[*i].known)
            .map(|(i, l)| Target { ch: i, pos: label_pos(*l), gain: 1.0, size: 0.0, is_bed: true })
            .collect();
        if !targets.is_empty() {
            self.apply(Update { at: 0, ramp: 0, targets });
        }
    }

    fn apply(&mut self, u: Update) {
        for t in u.targets {
            let c = &mut self.ch[t.ch];
            let (pos, gains) = match t.pos {
                Some((x, y, z)) => ([x, y, z], spread(pan(x, y, z), t.size)),
                None => {
                    let mut g = [0.0; OUT_CH];
                    g[LFE] = 1.0;
                    ([0.0, 1.0, 0.0], g)
                }
            };
            let mut gains = gains;
            gains.iter_mut().for_each(|v| *v *= t.gain);
            let switched_role = c.is_lfe != t.pos.is_none() || c.is_bed != t.is_bed;
            c.is_lfe = t.pos.is_none();
            c.is_bed = t.is_bed;
            c.size = t.size;
            c.target = gains;
            c.gain_target = t.gain;
            c.pos_target = pos;
            // Jumps (first update, bed/object/LFE switch, no ramp) apply instantly.
            if !c.known || switched_role || u.ramp == 0 {
                c.cur = gains;
                c.gain = t.gain;
                c.pos = pos;
                c.left = 0;
            } else {
                let r = u.ramp as f32;
                for o in 0..OUT_CH {
                    c.step[o] = (gains[o] - c.cur[o]) / r;
                }
                c.gain_step = (t.gain - c.gain) / r;
                for k in 0..3 {
                    c.pos_step[k] = (pos[k] - c.pos[k]) / r;
                }
                c.left = u.ramp;
            }
            c.known = true;
        }
    }

    /// Render `n` samples of `nch` input channels (24-bit integer PCM,
    /// sample-major) and append them to `out`: 12 planes in 7.1.4 mode, `nch`
    /// planes in object mode.
    pub fn render(&mut self, pcm: &[[i32; 16]], n: usize, nch: usize, out: &mut Vec<Vec<f32>>) {
        let nch = nch.min(MAX_IN);
        let planes = match self.mode {
            RenderMode::Objects => nch,
            RenderMode::Speakers714 => OUT_CH,
        };
        if planes == 0 || n == 0 {
            return;
        }
        if out.len() < planes {
            out.resize_with(planes, Vec::new);
        }
        const SCALE: f32 = 1.0 / 8_388_608.0;
        let base = out[0].len();
        for o in out.iter_mut() {
            o.resize(base + n, 0.0);
        }
        for (i, frame) in pcm.iter().take(n).enumerate() {
            while self.pending.front().is_some_and(|u| u.at <= self.pos) {
                let u = self.pending.pop_front().unwrap();
                self.apply(u);
            }
            match self.mode {
                RenderMode::Speakers714 => {
                    let mut acc = [0.0f32; OUT_CH];
                    for (c, &raw) in frame.iter().take(nch).enumerate() {
                        let ch = &mut self.ch[c];
                        let s = raw as f32 * SCALE;
                        ch.energy = ch.energy * 0.9995 + s * s * 0.0005;
                        if raw != 0 {
                            for o in 0..OUT_CH {
                                acc[o] += s * ch.cur[o];
                            }
                        }
                    }
                    for o in 0..OUT_CH {
                        out[o][base + i] = acc[o];
                    }
                }
                RenderMode::Objects => {
                    for (c, &raw) in frame.iter().take(nch).enumerate() {
                        let ch = &mut self.ch[c];
                        let s = raw as f32 * SCALE;
                        ch.energy = ch.energy * 0.9995 + s * s * 0.0005;
                        out[c][base + i] = s * ch.gain;
                    }
                }
            }
            for ch in self.ch.iter_mut().take(nch) {
                if ch.left > 0 {
                    for o in 0..OUT_CH {
                        ch.cur[o] += ch.step[o];
                    }
                    ch.gain += ch.gain_step;
                    for k in 0..3 {
                        ch.pos[k] += ch.pos_step[k];
                    }
                    ch.left -= 1;
                    if ch.left == 0 {
                        ch.cur = ch.target;
                        ch.gain = ch.gain_target;
                        ch.pos = ch.pos_target;
                    }
                }
            }
            self.pos += 1;
        }
        self.pts += n as f64 / self.sample_rate as f64;
        // ~30 visualisation snapshots per second
        if self.pos - self.last_snapshot >= (self.sample_rate / 30) as u64 {
            self.last_snapshot = self.pos;
            let objects = self
                .ch
                .iter()
                .take(nch)
                .enumerate()
                .filter(|(_, c)| c.known && !c.is_lfe)
                .map(|(i, c)| ObjectPosition {
                    id: i as i32,
                    x: c.pos[0],
                    y: c.pos[1],
                    z: c.pos[2].max(0.0),
                    gain: c.gain,
                    is_bed: c.is_bed,
                    level: (c.energy.sqrt() * c.gain).min(1.0),
                })
                .collect();
            self.snapshots.push(ObjectSnapshot { pts: self.pts, objects });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn power(g: &Gains) -> f32 {
        g.iter().map(|v| v * v).sum()
    }

    #[test]
    fn speaker_positions_hit_one_speaker() {
        assert!((pan(-1.0, 1.0, 0.0)[L] - 1.0).abs() < 1e-5);
        assert!((pan(0.0, 1.0, 0.0)[C] - 1.0).abs() < 1e-5);
        assert!((pan(1.0, 0.0, 0.0)[RS] - 1.0).abs() < 1e-5);
        assert!((pan(-1.0, -1.0, 0.0)[LB] - 1.0).abs() < 1e-5);
        assert!((pan(1.0, 1.0, 1.0)[RTF] - 1.0).abs() < 1e-5);
        assert!((pan(-1.0, -1.0, 1.0)[LTR] - 1.0).abs() < 1e-5);
    }

    #[test]
    fn power_is_preserved_everywhere() {
        for xi in -4..=4 {
            for yi in -4..=4 {
                for zi in 0..=4 {
                    let g = pan(xi as f32 / 4.0, yi as f32 / 4.0, zi as f32 / 4.0);
                    assert!((power(&g) - 1.0).abs() < 1e-4, "{xi} {yi} {zi}");
                    assert!((power(&spread(g, 0.5)) - 1.0).abs() < 1e-4);
                }
            }
        }
    }

    fn moving_update(r: &mut ObjectRenderer) {
        r.apply(Update { at: 0, ramp: 0, targets: vec![Target { ch: 0, pos: Some((-1.0, 1.0, 0.0)), gain: 1.0, size: 0.0, is_bed: false }] });
        r.pending.push_back(Update {
            at: 0,
            ramp: 100,
            targets: vec![Target { ch: 0, pos: Some((1.0, 1.0, 0.0)), gain: 0.5, size: 0.0, is_bed: false }],
        });
    }

    #[test]
    fn speaker_ramps_reach_target() {
        let mut r = ObjectRenderer::new(48000, RenderMode::Speakers714);
        moving_update(&mut r);
        let pcm = vec![[1 << 22; 16]; 160];
        let mut out = Vec::new();
        r.render(&pcm, 160, 1, &mut out);
        assert!(out[L][0] > 0.4 && out[R][0] < 0.01);
        assert!(out[L][159] < 1e-4 && (out[R][159] - 0.25).abs() < 0.01);
    }

    #[test]
    fn object_mode_ramps_gain_and_position() {
        let mut r = ObjectRenderer::new(48000, RenderMode::Objects);
        moving_update(&mut r);
        let pcm = vec![[1 << 22; 16]; 160];
        let mut out = Vec::new();
        r.render(&pcm, 50, 1, &mut out);
        let mid = r.sources(1)[0];
        assert!(mid.x > -0.1 && mid.x < 0.1, "halfway x = {}", mid.x);
        r.render(&pcm, 110, 1, &mut out);
        assert_eq!(out.len(), 1);
        assert!((out[0][0] - 0.5).abs() < 0.02);
        assert!((out[0][159] - 0.25).abs() < 0.01);
        assert!((r.sources(1)[0].x - 1.0).abs() < 1e-4);
    }
}
