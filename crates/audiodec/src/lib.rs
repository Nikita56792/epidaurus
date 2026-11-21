//! Audio decoding: FFmpeg for every codec, TrueHD Atmos object presentation,
//! and automatic stereo-to-spatial 3D upmixing (pure-Rust STFT ICC + Velvet
//! Noise DSP, or HTDemucs 6-stem ONNX neural separation).

mod ffdec;
pub mod render;
mod truehd_obj;
pub mod upmix_ai;
pub mod upmix_dsp;

use realgame_demux::{AtmosKind, Packet, StreamInfo};
use realgame_types::{AudioChunk, MediaResult, ObjectSnapshot, Speaker, LAYOUT_7_1_4};

pub use upmix_ai::ai_compiled_in;
pub use upmix_dsp::LiveWidth;

pub trait AudioDecode: Send {
    fn decode(&mut self, pkt: &Packet, out: &mut Vec<AudioChunk>) -> MediaResult<()>;
    /// End of stream: emit everything still buffered.
    fn drain(&mut self, out: &mut Vec<AudioChunk>);
    /// Seek: drop all state.
    fn flush(&mut self);
    fn name(&self) -> String;
    fn renders_objects(&self) -> bool {
        false
    }
    fn take_objects(&mut self) -> Vec<ObjectSnapshot> {
        Vec::new()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AtmosMode {
    /// Use the codec's channel-based presentation (TrueHD 7.1 bed).
    Off,
    /// Render objects onto 7.1.4 speakers.
    Speakers,
    /// Keep objects separate with positions (headphone HRTF rendering).
    Objects,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum UpmixMode {
    #[default]
    Off,
    /// Fast pure-Rust STFT Direct/Diffuse (ICC) + Velvet Noise → 12 objects / 7.1.4.
    Dsp,
    /// Neural 6-stem (HTDemucs ONNX) + Cinema 3D staging → 14 objects / 7.1.4.
    Cinema,
    /// Neural 6-stem (HTDemucs ONNX) + Concert/Studio Music 3D staging → 14 objects / 7.1.4.
    Music,
}

impl UpmixMode {
    pub fn is_ai(self) -> bool {
        matches!(self, UpmixMode::Cinema | UpmixMode::Music)
    }
}

pub struct AudioOptions {
    pub atmos: AtmosMode,
    /// AC-3 family dynamic range compression 0..1.
    pub drc: f32,
    /// Automatic stereo → spatial 3D upmixing mode.
    pub upmix: UpmixMode,
    /// Live immersion width 0..1 (shared atomically with the UI).
    pub upmix_width: LiveWidth,
    /// Path to HTDemucs ONNX model file for AI modes.
    pub upmix_model: String,
}

/// Create a decoder and return it with the speaker layout it will produce.
pub fn create(info: &StreamInfo, opts: &AudioOptions) -> MediaResult<(Box<dyn AudioDecode>, Vec<Speaker>)> {
    if info.atmos == AtmosKind::TrueHdObjects && opts.atmos != AtmosMode::Off {
        let mode = if opts.atmos == AtmosMode::Objects { render::RenderMode::Objects } else { render::RenderMode::Speakers714 };
        let dec = truehd_obj::TrueHdObjectDecoder::new(info.sample_rate, mode);
        // Object mode's real width is only known after the first access unit.
        let layout = if mode == render::RenderMode::Objects { vec![Speaker::Unknown; 16] } else { LAYOUT_7_1_4.to_vec() };
        return Ok((Box::new(dec), layout));
    }
    let dec = ffdec::FfAudioDecoder::new(&info.par, info.tb, opts.drc, info.speakers.clone())?;
    if info.channels == 2 && info.atmos == AtmosKind::None && opts.upmix != UpmixMode::Off {
        let render_mode = if opts.atmos == AtmosMode::Speakers {
            render::RenderMode::Speakers714
        } else {
            render::RenderMode::Objects
        };
        return match opts.upmix {
            UpmixMode::Dsp => {
                let up = upmix_dsp::DspUpmixDecoder::new(
                    Box::new(dec),
                    render_mode,
                    opts.upmix_width.clone(),
                    "3D DSP".into(),
                );
                let layout = match render_mode {
                    render::RenderMode::Objects => vec![Speaker::Unknown; upmix_dsp::DSP_OBJECTS],
                    render::RenderMode::Speakers714 => LAYOUT_7_1_4.to_vec(),
                };
                Ok((Box::new(up), layout))
            }
            UpmixMode::Cinema => Ok(upmix_ai::create_ai_or_dsp(
                Box::new(dec),
                &opts.upmix_model,
                upmix_ai::AiProfile::Cinema,
                render_mode,
                opts.upmix_width.clone(),
            )),
            UpmixMode::Music => Ok(upmix_ai::create_ai_or_dsp(
                Box::new(dec),
                &opts.upmix_model,
                upmix_ai::AiProfile::Music,
                render_mode,
                opts.upmix_width.clone(),
            )),
            UpmixMode::Off => unreachable!(),
        };
    }
    let layout = if info.speakers.is_empty() { vec![Speaker::L, Speaker::R] } else { info.speakers.clone() };
    Ok((Box::new(dec), layout))
}
