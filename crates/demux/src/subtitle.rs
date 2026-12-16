//! Subtitle decoding: every text format goes through FFmpeg's decoders (which
//! normalise SRT/WebVTT/mov_text/ASS into ASS events), bitmap formats
//! (PGS, VobSub, DVB) become positioned premultiplied BGRA rectangles.

use std::ffi::CString;
use std::os::raw::c_int;
use std::ptr;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use realgame_ffmpeg::*;
use realgame_types::{MediaError, MediaResult};

use crate::{av_error, cstr, Demuxer, MediaKind, Packet, AV_NOPTS_VALUE};

#[derive(Clone)]
pub struct SubRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// Premultiplied BGRA, stride = w * 4.
    pub bgra: Arc<Vec<u8>>,
}

#[derive(Clone)]
pub struct Cue {
    pub start: f64,
    /// `f64::INFINITY` until the next event closes it.
    pub end: f64,
    /// Text with minimal markup: `<i>`, `</i>`, `<b>`, `</b>`, newlines.
    pub text: String,
    /// ASS numpad alignment (2 = bottom centre).
    pub align: i32,
    pub rects: Vec<SubRect>,
    pub canvas: (i32, i32),
}

impl Cue {
    pub fn is_bitmap(&self) -> bool {
        !self.rects.is_empty()
    }
}

// ---------------------------------------------------------------- ASS text → markup

/// Convert one ASS dialogue text field into plain text with `<i>`/`<b>` tags.
/// Returns (text, alignment). Drawing commands (`\p1`) are skipped.
pub fn ass_to_markup(s: &str) -> (String, i32) {
    let mut out = String::with_capacity(s.len());
    let mut align = 2;
    let mut italic = false;
    let mut bold = false;
    let mut drawing = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => {
                let mut tag = String::new();
                for c2 in chars.by_ref() {
                    if c2 == '}' {
                        break;
                    }
                    tag.push(c2);
                }
                for t in tag.split('\\').map(str::trim).filter(|t| !t.is_empty()) {
                    if let Some(v) = t.strip_prefix("an") {
                        if let Ok(a) = v.parse::<i32>() {
                            if (1..=9).contains(&a) {
                                align = a;
                            }
                        }
                    } else if let Some(v) = t.strip_prefix('a').filter(|v| v.chars().all(|c| c.is_ascii_digit()) && !v.is_empty()) {
                        // legacy SSA alignment: 1-3 bottom, 5-7 top, 9-11 middle
                        if let Ok(a) = v.parse::<i32>() {
                            align = match a {
                                1..=3 => a,
                                5..=7 => a + 2,
                                9..=11 => a - 5,
                                _ => align,
                            };
                        }
                    } else if t == "i1" {
                        if !italic {
                            out.push_str("<i>");
                            italic = true;
                        }
                    } else if t == "i0" {
                        if italic {
                            out.push_str("</i>");
                            italic = false;
                        }
                    } else if t == "b1" || (t.starts_with('b') && t[1..].parse::<i32>().map(|w| w >= 600).unwrap_or(false)) {
                        if !bold {
                            out.push_str("<b>");
                            bold = true;
                        }
                    } else if t == "b0" || (t.starts_with('b') && t[1..].parse::<i32>().map(|w| (1..600).contains(&w)).unwrap_or(false)) {
                        if bold {
                            out.push_str("</b>");
                            bold = false;
                        }
                    } else if let Some(v) = t.strip_prefix('p') {
                        if let Ok(n) = v.parse::<i32>() {
                            drawing = n > 0;
                        }
                    } else if t == "r" || (t.starts_with('r') && !t.starts_with("rnd")) {
                        if italic {
                            out.push_str("</i>");
                            italic = false;
                        }
                        if bold {
                            out.push_str("</b>");
                            bold = false;
                        }
                    }
                }
            }
            '\\' => match chars.peek() {
                Some('N') | Some('n') => {
                    chars.next();
                    if !drawing {
                        out.push('\n');
                    }
                }
                Some('h') => {
                    chars.next();
                    if !drawing {
                        out.push('\u{a0}');
                    }
                }
                _ => {
                    if !drawing {
                        out.push('\\');
                    }
                }
            },
            '\r' => {}
            c => {
                if !drawing {
                    out.push(c);
                }
            }
        }
    }
    if italic {
        out.push_str("</i>");
    }
    if bold {
        out.push_str("</b>");
    }
    let text = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && *l != "<i></i>" && *l != "<b></b>")
        .collect::<Vec<_>>()
        .join("\n");
    (text, align)
}

/// FFmpeg's ASS event line: `ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`.
fn ass_event_text(line: &str) -> &str {
    let mut commas = 0;
    for (i, b) in line.bytes().enumerate() {
        if b == b',' {
            commas += 1;
            if commas == 8 {
                return &line[i + 1..];
            }
        }
    }
    line
}

// ---------------------------------------------------------------- decoder

pub struct SubtitleDecoder {
    ctx: *mut AVCodecContext,
    pub is_bitmap: bool,
    canvas: (i32, i32),
}

unsafe impl Send for SubtitleDecoder {}

impl Drop for SubtitleDecoder {
    fn drop(&mut self) {
        unsafe { avcodec_free_context(&mut self.ctx) }
    }
}

impl SubtitleDecoder {
    /// `video_size` is used as the bitmap canvas when the stream has none.
    pub fn new(par: *const AVCodecParameters, tb: f64, video_size: (u32, u32), charenc: Option<&str>) -> MediaResult<Self> {
        unsafe {
            let codec = avcodec_find_decoder((*par).codec_id);
            if codec.is_null() {
                return Err(MediaError::new(format!(
                    "no subtitle decoder for {}",
                    cstr(avcodec_get_name((*par).codec_id))
                )));
            }
            let mut ctx = avcodec_alloc_context3(codec);
            if ctx.is_null() || avcodec_parameters_to_context(ctx, par) < 0 {
                avcodec_free_context(&mut ctx);
                return Err(MediaError::new("subtitle context setup failed"));
            }
            (*ctx).pkt_timebase = av_d2q(tb, 1 << 30);
            let mut opts: *mut AVDictionary = ptr::null_mut();
            if let Some(enc) = charenc {
                let k = CString::new("sub_charenc").unwrap();
                let v = CString::new(enc).unwrap();
                av_dict_set(&mut opts, k.as_ptr(), v.as_ptr(), 0);
            }
            let ret = avcodec_open2(ctx, codec, &mut opts);
            av_dict_free(&mut opts);
            if ret < 0 {
                avcodec_free_context(&mut ctx);
                return Err(av_error("subtitle decoder open failed", ret));
            }
            let is_bitmap = (*codec).id == AVCodecID_AV_CODEC_ID_HDMV_PGS_SUBTITLE
                || (*codec).id == AVCodecID_AV_CODEC_ID_DVD_SUBTITLE
                || (*codec).id == AVCodecID_AV_CODEC_ID_DVB_SUBTITLE
                || (*codec).id == AVCodecID_AV_CODEC_ID_XSUB;
            let mut canvas = ((*ctx).width, (*ctx).height);
            if canvas.0 <= 0 || canvas.1 <= 0 {
                canvas = (video_size.0 as i32, video_size.1 as i32);
            }
            Ok(SubtitleDecoder { ctx, is_bitmap, canvas })
        }
    }

    pub fn flush(&mut self) {
        unsafe { avcodec_flush_buffers(self.ctx) }
    }

    /// Decode one packet. `start_offset` is subtracted from all times.
    pub fn decode(&mut self, pkt: &Packet, start_offset: f64) -> Vec<Cue> {
        unsafe {
            let mut sub: AVSubtitle = std::mem::zeroed();
            let mut got: c_int = 0;
            let ret = avcodec_decode_subtitle2(self.ctx, &mut sub, &mut got, pkt.as_ptr());
            if ret < 0 || got == 0 {
                return Vec::new();
            }
            let base = if sub.pts != AV_NOPTS_VALUE {
                sub.pts as f64 / AV_TIME_BASE as f64
            } else {
                pkt.pts().unwrap_or(0.0)
            } - start_offset;
            let start = base + sub.start_display_time as f64 / 1000.0;
            let end = if sub.end_display_time != u32::MAX && sub.end_display_time > sub.start_display_time {
                base + sub.end_display_time as f64 / 1000.0
            } else if pkt.duration() > 0.0 {
                start + pkt.duration()
            } else {
                f64::INFINITY
            };
            let cue = self.convert(&sub, start, end);
            avsubtitle_free(&mut sub);
            cue.into_iter().collect()
        }
    }

    unsafe fn convert(&mut self, sub: &AVSubtitle, start: f64, end: f64) -> Option<Cue> {
        if self.is_bitmap {
            let (cw, ch) = ((*self.ctx).width, (*self.ctx).height);
            if cw > 0 && ch > 0 {
                self.canvas = (cw, ch);
            }
        }
        let mut lines = Vec::new();
        let mut align = 2;
        let mut rects = Vec::new();
        for i in 0..sub.num_rects as usize {
            let r = *sub.rects.add(i);
            if r.is_null() {
                continue;
            }
            let r = &*r;
            match r.type_ {
                AVSubtitleType_SUBTITLE_BITMAP => {
                    if let Some(rect) = bitmap_rect(r) {
                        rects.push(rect);
                    }
                }
                AVSubtitleType_SUBTITLE_ASS => {
                    let (t, a) = ass_to_markup(ass_event_text(&cstr(r.ass)));
                    if !t.is_empty() {
                        lines.push(t);
                        align = a;
                    }
                }
                _ => {
                    let t = cstr(r.text);
                    if !t.trim().is_empty() {
                        lines.push(t.trim().to_string());
                    }
                }
            }
        }
        // An empty event is a "clear" marker (PGS end of display): keep it so it
        // closes the previous cue.
        Some(Cue {
            start,
            end,
            text: lines.join("\n"),
            align,
            rects,
            canvas: self.canvas,
        })
    }
}

unsafe fn bitmap_rect(r: &AVSubtitleRect) -> Option<SubRect> {
    let (w, h) = (r.w.max(0) as usize, r.h.max(0) as usize);
    let ls = r.linesize[0].max(0) as usize;
    if w == 0 || h == 0 || ls < w || r.data[0].is_null() || r.data[1].is_null() {
        return None;
    }
    let pal = std::slice::from_raw_parts(r.data[1] as *const u32, r.nb_colors.clamp(1, 256) as usize);
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        let row = std::slice::from_raw_parts(r.data[0].add(y * ls), w);
        for (x, &idx) in row.iter().enumerate() {
            let argb = *pal.get(idx as usize).unwrap_or(&0);
            let a = (argb >> 24) & 0xff;
            if a == 0 {
                continue;
            }
            let pm = |c: u32| ((c * a + 127) / 255) as u8;
            let o = (y * w + x) * 4;
            out[o] = pm(argb & 0xff);
            out[o + 1] = pm((argb >> 8) & 0xff);
            out[o + 2] = pm((argb >> 16) & 0xff);
            out[o + 3] = a as u8;
        }
    }
    Some(SubRect { x: r.x, y: r.y, w: w as i32, h: h as i32, bgra: Arc::new(out) })
}

// ---------------------------------------------------------------- external files

/// Guess a legacy encoding for subtitle files that are not valid UTF-8.
/// Cyrillic Windows-1251 is by far the most common case for .srt files.
pub fn guess_charenc(bytes: &[u8]) -> Option<&'static str> {
    match std::str::from_utf8(bytes) {
        Ok(_) => return None,
        // A prefix slice may cut a valid UTF-8 multi-byte character at the end.
        Err(e) if e.error_len().is_none() => return None,
        Err(_) => {}
    }
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        // FFmpeg's text subtitle demuxers (ff_text_init_avio) already decode
        // UTF-16 BOM files to UTF-8 before emitting packets; setting
        // `sub_charenc="UTF-16"` would double-decode and fail every cue.
        return None;
    }
    let high = bytes.iter().filter(|&&b| b >= 0xC0).count();
    let ext = bytes.iter().filter(|&&b| (0x80..0xC0).contains(&b)).count();
    if high > ext {
        Some("CP1251")
    } else {
        Some("CP1252")
    }
}

/// Load every cue of a standalone subtitle file (.srt/.ass/.vtt/.sup/...).
pub fn load_subtitle_file(path: &str, video_size: (u32, u32)) -> MediaResult<(String, Vec<Cue>)> {
    use std::io::Read;
    let mut head = Vec::new();
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.take(256 * 1024).read_to_end(&mut head);
    }
    let charenc = guess_charenc(&head);
    let mut dm = Demuxer::open(path, Arc::new(AtomicBool::new(false)))?;
    let Some(st) = dm.streams().iter().find(|s| s.kind == MediaKind::Subtitle).cloned() else {
        return Err(MediaError::new("no subtitle stream in file"));
    };
    let mut dec = SubtitleDecoder::new(st.par.as_ptr(), st.tb, video_size, charenc)?;
    let mut cues: Vec<Cue> = Vec::new();
    while let Some(pkt) = dm.read()? {
        if pkt.stream_index() != st.index {
            continue;
        }
        cues.extend(dec.decode(&pkt, 0.0));
    }
    cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    close_open_ends(&mut cues);
    Ok((st.codec.clone(), cues))
}

/// Give open-ended cues (PGS) the start of the following event as end time and
/// drop the empty "clear" markers.
pub fn close_open_ends(cues: &mut Vec<Cue>) {
    for i in 0..cues.len() {
        if cues[i].end.is_infinite() {
            if let Some(next) = cues.get(i + 1).map(|c| c.start) {
                cues[i].end = next;
            }
        }
    }
    cues.retain(|c| !c.text.is_empty() || !c.rects.is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markup() {
        let (t, a) = ass_to_markup(r"{\an8}{\i1}Hello{\i0}\Nworld");
        assert_eq!(t, "<i>Hello</i>\nworld");
        assert_eq!(a, 8);
        let (t, _) = ass_to_markup(r"{\p1}m 0 0 l 10 10{\p0}Sign");
        assert_eq!(t, "Sign");
        assert_eq!(ass_event_text("0,0,Default,,0,0,0,,Text, with comma"), "Text, with comma");
    }

    #[test]
    fn charenc() {
        assert_eq!(guess_charenc("Привет".as_bytes()), None);
        // Truncating in the middle of a multi-byte UTF-8 sequence must still detect UTF-8.
        let utf8 = "Привет мир".as_bytes();
        assert_eq!(guess_charenc(&utf8[..utf8.len() - 1]), None);
        assert_eq!(guess_charenc(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]), Some("CP1251"));
    }
}
