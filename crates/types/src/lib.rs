//! Shared types between demux, decoders and the player core.

use std::fmt;

// ---------------------------------------------------------------- errors

#[derive(Debug, Clone)]
pub struct MediaError(pub String);

impl MediaError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MediaError {}

pub type MediaResult<T> = Result<T, MediaError>;

// ---------------------------------------------------------------- speakers

/// Loudspeaker positions used for channel layouts and the object renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Speaker {
    L,
    R,
    C,
    Lfe,
    /// Side surround (7.1 "Ls"/"Lss").
    Ls,
    Rs,
    /// Rear surround (7.1 "Lrs"/"Lb"); in 5.1(back) this is the only surround pair.
    Lb,
    Rb,
    Cb,
    Lc,
    Rc,
    Lw,
    Rw,
    /// Top front.
    Ltf,
    Rtf,
    Ctf,
    /// Top middle (side) and top centre.
    Ltm,
    Rtm,
    Tc,
    /// Top rear.
    Ltr,
    Rtr,
    Ctr,
    Lfe2,
    Unknown,
}

impl Speaker {
    /// CoreAudio `AudioChannelLabel` for this speaker.
    pub fn coreaudio_label(self) -> u32 {
        match self {
            Speaker::L => 1,
            Speaker::R => 2,
            Speaker::C => 3,
            Speaker::Lfe => 4,
            // Apple's Atmos 7.1.4 layout: LeftSurround = side, RearSurroundLeft = rear.
            Speaker::Ls => 5,
            Speaker::Rs => 6,
            Speaker::Lb => 33,
            Speaker::Rb => 34,
            Speaker::Cb => 9,
            Speaker::Lc => 7,
            Speaker::Rc => 8,
            Speaker::Lw => 35,
            Speaker::Rw => 36,
            Speaker::Ltf => 13, // VerticalHeightLeft
            Speaker::Rtf => 15,
            Speaker::Ctf => 14,
            Speaker::Ltm => 49, // LeftTopMiddle
            Speaker::Rtm => 51,
            Speaker::Tc => 12,  // TopCenterSurround
            Speaker::Ltr => 52, // LeftTopRear
            Speaker::Rtr => 54,
            Speaker::Ctr => 53,
            Speaker::Lfe2 => 37,
            Speaker::Unknown => 0xFFFF_FFFF,
        }
    }

    /// Short human label.
    pub fn name(self) -> &'static str {
        match self {
            Speaker::L => "L",
            Speaker::R => "R",
            Speaker::C => "C",
            Speaker::Lfe => "LFE",
            Speaker::Ls => "Ls",
            Speaker::Rs => "Rs",
            Speaker::Lb => "Lb",
            Speaker::Rb => "Rb",
            Speaker::Cb => "Cb",
            Speaker::Lc => "Lc",
            Speaker::Rc => "Rc",
            Speaker::Lw => "Lw",
            Speaker::Rw => "Rw",
            Speaker::Ltf => "Ltf",
            Speaker::Rtf => "Rtf",
            Speaker::Ctf => "Ctf",
            Speaker::Ltm => "Ltm",
            Speaker::Rtm => "Rtm",
            Speaker::Tc => "Tc",
            Speaker::Ltr => "Ltr",
            Speaker::Rtr => "Rtr",
            Speaker::Ctr => "Ctr",
            Speaker::Lfe2 => "LFE2",
            Speaker::Unknown => "?",
        }
    }

    pub fn is_lfe(self) -> bool {
        matches!(self, Speaker::Lfe | Speaker::Lfe2)
    }

    pub fn is_height(self) -> bool {
        matches!(
            self,
            Speaker::Ltf
                | Speaker::Rtf
                | Speaker::Ctf
                | Speaker::Ltm
                | Speaker::Rtm
                | Speaker::Tc
                | Speaker::Ltr
                | Speaker::Rtr
                | Speaker::Ctr
        )
    }
}

/// The 7.1.4 layout produced by the Atmos object renderer, in output order.
pub const LAYOUT_7_1_4: [Speaker; 12] = [
    Speaker::L,
    Speaker::R,
    Speaker::C,
    Speaker::Lfe,
    Speaker::Ls,
    Speaker::Rs,
    Speaker::Lb,
    Speaker::Rb,
    Speaker::Ltf,
    Speaker::Rtf,
    Speaker::Ltr,
    Speaker::Rtr,
];

/// Human name for a speaker list ("5.1", "7.1.4", ...).
pub fn layout_name(speakers: &[Speaker]) -> String {
    let lfe = speakers.iter().filter(|s| s.is_lfe()).count();
    let top = speakers.iter().filter(|s| s.is_height()).count();
    let main = speakers.len() - lfe - top;
    match (speakers.len(), lfe, top) {
        (1, 0, 0) => "Mono".into(),
        (2, 0, 0) => "Stereo".into(),
        (_, _, 0) => format!("{main}.{lfe}"),
        _ => format!("{main}.{lfe}.{top}"),
    }
}

// ---------------------------------------------------------------- audio

/// Where one channel of an object-mode stream should be rendered.
#[derive(Debug, Clone, Copy, Default)]
pub struct SourcePos {
    /// Dolby room cube: x -1 left … +1 right, y -1 back … +1 front, z 0 ear … 1 top.
    pub x: f32,
    pub y: f32,
    pub z: f32,
    /// Object size 0..1 (spread).
    pub size: f32,
    pub is_lfe: bool,
    pub is_bed: bool,
    /// False while the element carries no audio (inactive object).
    pub active: bool,
}

/// Decoded PCM, planar f32.
#[derive(Debug, Clone)]
pub struct AudioChunk {
    pub planes: Vec<Vec<f32>>,
    pub frames: usize,
    pub sample_rate: u32,
    /// Presentation time of the first sample, seconds.
    pub pts: f64,
    pub layout: Vec<Speaker>,
    /// Object mode: per-channel source positions at the first sample (gains
    /// are already applied to the PCM).
    pub sources: Option<std::sync::Arc<Vec<SourcePos>>>,
}

impl AudioChunk {
    pub fn duration(&self) -> f64 {
        self.frames as f64 / self.sample_rate.max(1) as f64
    }

    /// Drop the first `n` frames.
    pub fn trim_front(&mut self, n: usize) {
        let n = n.min(self.frames);
        if n == 0 {
            return;
        }
        for p in &mut self.planes {
            p.drain(..n);
        }
        self.frames -= n;
        self.pts += n as f64 / self.sample_rate.max(1) as f64;
    }
}

/// One renderable Atmos element for the visualizer.
#[derive(Debug, Clone, Copy)]
pub struct ObjectPosition {
    pub id: i32,
    /// -1..1, +x right.
    pub x: f32,
    /// -1..1, +y front.
    pub y: f32,
    /// 0..1, +z up.
    pub z: f32,
    pub gain: f32,
    pub is_bed: bool,
    /// Short-term signal level (linear RMS) for the visualizer.
    pub level: f32,
}

#[derive(Debug, Clone)]
pub struct ObjectSnapshot {
    pub pts: f64,
    pub objects: Vec<ObjectPosition>,
}

// ---------------------------------------------------------------- video

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum HdrKind {
    #[default]
    Sdr = 0,
    Hdr10 = 1,
    Hdr10Plus = 2,
    Hlg = 3,
    DolbyVision = 4,
}

/// A decoded picture: a +1 retained CVPixelBuffer plus timing.
pub struct VideoFrame {
    pub pixel_buffer: *mut std::ffi::c_void,
    pub pts: f64,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub sar: (i32, i32),
    pub hdr: HdrKind,
}

unsafe impl Send for VideoFrame {}

impl VideoFrame {
    /// Hand the pixel buffer to the caller without releasing it.
    pub fn into_raw(mut self) -> *mut std::ffi::c_void {
        std::mem::replace(&mut self.pixel_buffer, std::ptr::null_mut())
    }
}

impl Drop for VideoFrame {
    fn drop(&mut self) {
        if !self.pixel_buffer.is_null() {
            unsafe { CFRelease(self.pixel_buffer) }
        }
    }
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *mut std::ffi::c_void);
}
