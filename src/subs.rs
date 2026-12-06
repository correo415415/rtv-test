//! Softsub subtitles (SRT / ASS) — external files or tracks embedded
//! in the container.
//!
//! Design (zero impact on video performance):
//!
//!   * **External** (`--sub file.srt|.ass`): pure-Rust parser, loaded
//!     whole at startup (synchronously: these are KB-sized files).
//!
//!   * **Embedded** (the container's subtitle stream): a background
//!     thread opens ITS OWN demux context, marks every stream except
//!     the subtitle one with `AVDISCARD_ALL` (the MP4/MKV demuxer uses
//!     the index to skip audio/video packets → it only reads the
//!     subtitle samples, not the whole file) and decodes ALL the
//!     events in one pass with `avcodec_decode_subtitle2`. Events land
//!     in a shared `Vec`; it's complete within seconds even for long
//!     movies.
//!
//!   * The player calls `SubTrack::query(t)` once per refresh: a
//!     binary search by time over the sorted Vec — O(log n),
//!     nanoseconds. No channels, no synchronization with the video
//!     decoder, no touching the clocks.
//!
//! Text is normalized to plain text: ASS `{\...}` tags stripped,
//! `\N` → newline, SRT HTML tags (`<i>`, `<b>`...) removed.
//!
//! BITMAP tracks (PGS / DVD / DVB / XSUB) decode to RGBA images in the
//! track's canvas coordinates (the codec's width×height, normally the
//! video size). The frontend blends them INTO the video frame with
//! `blend_images` (area-averaged downscale, so text stays legible at
//! terminal resolutions) instead of using the text rows. PGS has no
//! end times: an empty display set clears the previous one.

use anyhow::{anyhow, Result};
use ffmpeg_the_third as ffmpeg;
use ffmpeg::media::Type;
use parking_lot::Mutex;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct SubEvent {
    pub start: f64,
    pub end: f64,
    pub text: String,
    /// Bitmap subtitles: images in canvas coordinates (empty for text).
    pub images: Vec<Arc<SubImage>>,
}

/// One bitmap subtitle rectangle, RGBA (straight alpha).
#[derive(Debug)]
pub struct SubImage {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

/// An active subtitle track. `events` is kept SORTED by `start` (the
/// loader thread inserts in order; external files get sorted after
/// parsing).
pub struct SubTrack {
    events: Arc<Mutex<Vec<SubEvent>>>,
    #[allow(dead_code)]
    loaded: Arc<AtomicBool>,
    /// Label for the HUD ("srt", "ass", "sub:eng"...).
    pub label: String,
    /// Bitmap track (PGS/DVD…): drawn into the frame, no text rows.
    pub bitmap: bool,
    /// Coordinate space of the images (0×0 = use the video size).
    pub canvas: (u32, u32),
}

impl SubTrack {
    /// Text that should be visible at instant `t` (media seconds), or
    /// `None` if no event is active. Overlapping events get joined
    /// with a newline (rare, but legal in ASS).
    pub fn query(&self, t: f64) -> Option<String> {
        let evs = self.events.lock();
        if evs.is_empty() {
            return None;
        }
        // Binary search for the first event with start > t; the active
        // ones sit (because of overlaps) in a small window just behind
        // it — 32 events covers any reasonable ASS file.
        let hi = evs.partition_point(|e| e.start <= t);
        let lo = hi.saturating_sub(32);
        let mut out: Option<String> = None;
        for e in &evs[lo..hi] {
            if e.start <= t && t < e.end {
                match out.as_mut() {
                    Some(s) => {
                        s.push('\n');
                        s.push_str(&e.text);
                    }
                    None => out = Some(e.text.clone()),
                }
            }
        }
        out
    }

    /// Bitmap images visible at `t`.
    pub fn query_images(&self, t: f64) -> Vec<Arc<SubImage>> {
        let evs = self.events.lock();
        let hi = evs.partition_point(|e| e.start <= t);
        let lo = hi.saturating_sub(32);
        evs[lo..hi]
            .iter()
            .filter(|e| e.start <= t && t < e.end)
            .flat_map(|e| e.images.iter().cloned())
            .collect()
    }
}

/// Blends bitmap subtitle `images` (in `canvas` coordinates) into an
/// RGB24 frame of `fw`×`fh`. Each destination pixel averages the
/// source pixels it covers (premultiplied), so thin glyph strokes
/// survive the heavy downscale to terminal cells.
pub fn blend_images(rgb: &mut [u8], fw: u32, fh: u32, canvas: (u32, u32), images: &[Arc<SubImage>]) {
    let (cw, ch) = canvas;
    if cw == 0 || ch == 0 || fw == 0 || fh == 0 || rgb.len() < (fw * fh * 3) as usize {
        return;
    }
    let sx = f64::from(fw) / f64::from(cw);
    let sy = f64::from(fh) / f64::from(ch);
    for img in images {
        if img.w == 0 || img.h == 0 || img.rgba.len() < (img.w * img.h * 4) as usize {
            continue;
        }
        let dx0 = (f64::from(img.x) * sx).floor() as i64;
        let dy0 = (f64::from(img.y) * sy).floor() as i64;
        let dx1 = (f64::from(img.x + img.w) * sx).ceil() as i64;
        let dy1 = (f64::from(img.y + img.h) * sy).ceil() as i64;
        for dy in dy0.max(0)..dy1.min(i64::from(fh)) {
            // Source rows covered by this destination row (image-local).
            let s0 = ((dy as f64 / sy) as i64 - i64::from(img.y)).max(0);
            let s1 = ((((dy + 1) as f64) / sy).ceil() as i64 - i64::from(img.y)).min(i64::from(img.h));
            if s1 <= s0 {
                continue;
            }
            for dx in dx0.max(0)..dx1.min(i64::from(fw)) {
                let t0 = ((dx as f64 / sx) as i64 - i64::from(img.x)).max(0);
                let t1 = ((((dx + 1) as f64) / sx).ceil() as i64 - i64::from(img.x)).min(i64::from(img.w));
                if t1 <= t0 {
                    continue;
                }
                let (mut r, mut g, mut b, mut a) = (0u32, 0u32, 0u32, 0u32);
                for y in s0..s1 {
                    let row = (y as usize) * img.w as usize;
                    for x in t0..t1 {
                        let p = (row + x as usize) * 4;
                        let al = u32::from(img.rgba[p + 3]);
                        r += u32::from(img.rgba[p]) * al;
                        g += u32::from(img.rgba[p + 1]) * al;
                        b += u32::from(img.rgba[p + 2]) * al;
                        a += al;
                    }
                }
                if a == 0 {
                    continue;
                }
                let n = ((s1 - s0) * (t1 - t0)) as u32;
                // Coverage = mean alpha; color = alpha-weighted mean.
                let cov = a / n; // 0..=255
                let o = (dy as usize * fw as usize + dx as usize) * 3;
                let mix = |dst: u8, src_premul: u32| -> u8 {
                    let src = src_premul / a; // straight color
                    ((u32::from(dst) * (255 - cov) + src * cov) / 255) as u8
                };
                rgb[o] = mix(rgb[o], r);
                rgb[o + 1] = mix(rgb[o + 1], g);
                rgb[o + 2] = mix(rgb[o + 2], b);
            }
        }
    }
}

/// External subtitle files next to a local video (mpv's `sub-auto`
/// "fuzzy-lite"): `<stem>.srt|ass|ssa` and `<stem>.<anything>.srt|…`
/// (e.g. `movie.en.srt`), sorted with the exact match first.
pub fn find_external(video: &Path) -> Vec<std::path::PathBuf> {
    let (Some(dir), Some(stem)) = (video.parent(), video.file_stem().and_then(|s| s.to_str())) else {
        return Vec::new();
    };
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<(bool, std::path::PathBuf)> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if !matches!(ext.as_str(), "srt" | "ass" | "ssa") || !p.is_file() {
                return false;
            }
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.strip_prefix(stem).is_some_and(|rest| rest.starts_with('.'))
        })
        .map(|p| {
            let exact = p.file_stem().and_then(|s| s.to_str()) == Some(stem);
            (!exact, p)
        })
        .collect();
    out.sort();
    out.into_iter().map(|(_, p)| p).collect()
}

/// Loads a SPECIFIC embedded track by container stream index (used by
/// the runtime `j`/`J` cycling and `--sid/--slang`).
pub fn load_embedded_track(media: &Path, stream_index: usize) -> Option<SubTrack> {
    load_embedded(media, Some(stream_index))
}

/// Loads an external subtitle file (public so the player can cycle
/// between embedded and external tracks).
pub fn load_external_file(path: &Path) -> Option<SubTrack> {
    load_external(path).ok()
}

// ------------------------- external files -------------------------

fn load_external(path: &Path) -> Result<SubTrack> {
    let raw = std::fs::read(path)?;
    // UTF-8 with tolerance (old SRT files come in latin-1).
    let text = match String::from_utf8(raw) {
        Ok(s) => s,
        Err(e) => e.into_bytes().iter().map(|&b| b as char).collect(),
    };
    let text = text.trim_start_matches('\u{feff}');
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut events = if ext == "ass" || ext == "ssa" || text.contains("[Events]") {
        parse_ass(text)
    } else {
        parse_srt(text)
    };
    if events.is_empty() {
        return Err(anyhow!("no subtitle events in {:?}", path));
    }
    events.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap());
    Ok(SubTrack {
        events: Arc::new(Mutex::new(events)),
        loaded: Arc::new(AtomicBool::new(true)),
        label: if ext == "ass" || ext == "ssa" { "ass" } else { "srt" }.into(),
        bitmap: false,
        canvas: (0, 0),
    })
}

fn parse_srt(text: &str) -> Vec<SubEvent> {
    let mut out = Vec::new();
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let l = line.trim();
        if !l.contains("-->") {
            continue;
        }
        let mut parts = l.splitn(2, "-->");
        let (Some(a), Some(b)) = (parts.next(), parts.next()) else { continue };
        let (Some(start), Some(end)) = (parse_srt_time(a.trim()), parse_srt_time(b.trim())) else {
            continue;
        };
        let mut body = String::new();
        for tl in lines.by_ref() {
            if tl.trim().is_empty() {
                break;
            }
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(tl.trim_end());
        }
        let clean = strip_html(&body);
        if !clean.trim().is_empty() {
            out.push(SubEvent { start, end, text: clean, images: Vec::new() });
        }
    }
    out
}

/// "HH:MM:SS,mmm" (SRT), or with '.' as the milliseconds separator.
fn parse_srt_time(s: &str) -> Option<f64> {
    let s = s.split_whitespace().next()?;
    let mut hms = s.splitn(3, ':');
    let h: f64 = hms.next()?.parse().ok()?;
    let m: f64 = hms.next()?.parse().ok()?;
    let rest = hms.next()?;
    let (sec, ms) = match rest.split_once([',', '.']) {
        Some((a, b)) => (a.parse::<f64>().ok()?, b.parse::<f64>().ok()? / 1000.0),
        None => (rest.parse::<f64>().ok()?, 0.0),
    };
    Some(h * 3600.0 + m * 60.0 + sec + ms)
}

fn parse_ass(text: &str) -> Vec<SubEvent> {
    let mut out = Vec::new();
    let mut in_events = false;
    let mut fmt: Vec<String> = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_events = l.eq_ignore_ascii_case("[Events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(rest) = l.strip_prefix("Format:") {
            fmt = rest.split(',').map(|f| f.trim().to_ascii_lowercase()).collect();
            continue;
        }
        let Some(rest) = l.strip_prefix("Dialogue:") else { continue };
        // The Text field is the LAST one and may contain commas: split
        // on n-1 commas where n = number of fields in the Format line.
        let nfields = if fmt.is_empty() { 10 } else { fmt.len() };
        let fields: Vec<&str> = rest.splitn(nfields, ',').collect();
        if fields.len() < nfields {
            continue;
        }
        let idx_of = |name: &str, def: usize| -> usize {
            fmt.iter().position(|f| f == name).unwrap_or(def)
        };
        let si = idx_of("start", 1);
        let ei = idx_of("end", 2);
        let ti = nfields - 1; // text is ALWAYS the last field
        let (Some(start), Some(end)) =
            (parse_ass_time(fields[si].trim()), parse_ass_time(fields[ei].trim()))
        else {
            continue;
        };
        let clean = strip_ass_tags(fields[ti]);
        if !clean.trim().is_empty() {
            out.push(SubEvent { start, end, text: clean, images: Vec::new() });
        }
    }
    out
}

/// "H:MM:SS.cc" (centiseconds).
fn parse_ass_time(s: &str) -> Option<f64> {
    let mut hms = s.splitn(3, ':');
    let h: f64 = hms.next()?.parse().ok()?;
    let m: f64 = hms.next()?.parse().ok()?;
    let sec: f64 = hms.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

/// Strips ASS override tags `{\...}` and vector drawings, converting
/// `\N`/`\n` into newlines and `\h` into a hard space.
pub fn strip_ass_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut drawing = false;
    while let Some(c) = chars.next() {
        match c {
            '{' => {
                // Tag block: consume up to '}'. Detect drawing mode
                // \p1..\p0 (the "text" is a list of coordinates).
                let mut tag = String::new();
                for t in chars.by_ref() {
                    if t == '}' {
                        break;
                    }
                    tag.push(t);
                }
                if let Some(i) = tag.rfind("\\p") {
                    let level = tag[i + 2..]
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect::<String>();
                    if let Ok(n) = level.parse::<u32>() {
                        drawing = n > 0;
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
                        out.push(' ');
                    }
                }
                _ => {
                    if !drawing {
                        out.push('\\');
                    }
                }
            },
            _ => {
                if !drawing {
                    out.push(c);
                }
            }
        }
    }
    out.trim().to_string()
}

/// Strips simple SRT HTML tags (<i>, </b>, <font ...>).
fn strip_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.trim().to_string()
}

// ------------------------- embedded tracks -------------------------

/// The "payload" line of an FFmpeg embedded ASS event:
/// `ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`
/// (no "Dialogue:" prefix). Returns the plain Text.
fn ass_payload_text(s: &str) -> String {
    // Text is field 9 → split on 8 commas.
    let fields: Vec<&str> = s.splitn(9, ',').collect();
    let raw = if fields.len() == 9 { fields[8] } else { s };
    strip_ass_tags(raw)
}

fn load_embedded(media: &Path, want_index: Option<usize>) -> Option<SubTrack> {
    // Quick probe: a text or bitmap (PGS/DVD/DVB) subtitle stream?
    let ictx = crate::source::open(media).ok()?;
    let stream = match want_index {
        Some(i) => {
            let s = ictx.stream(i)?;
            if s.parameters().medium() != Type::Subtitle {
                return None;
            }
            s
        }
        None => ictx.streams().best(Type::Subtitle)?,
    };
    let sidx = stream.index();
    let codec_id = stream.parameters().id();
    let bitmap = crate::tracks::is_bitmap_sub_codec(codec_id);
    if !bitmap && !crate::tracks::is_text_sub_codec(codec_id) {
        return None;
    }
    let canvas = unsafe {
        let par = stream.parameters().as_ptr();
        (((*par).width).max(0) as u32, ((*par).height).max(0) as u32)
    };
    let lang = stream
        .metadata()
        .get("language")
        .map(|l| l.to_string())
        .unwrap_or_default();
    drop(ictx);

    let events = Arc::new(Mutex::new(Vec::<SubEvent>::new()));
    let loaded = Arc::new(AtomicBool::new(false));
    let media = media.to_owned();
    let ev_th = events.clone();
    let loaded_th = loaded.clone();

    // Background thread: demux ONLY the subtitle stream + full decode.
    let _ = std::thread::Builder::new()
        .name("rtv-subs".into())
        .spawn(move || {
            let _ = decode_embedded(&media, sidx, &ev_th);
            loaded_th.store(true, Ordering::Release);
        });

    Some(SubTrack {
        events,
        loaded,
        label: if lang.is_empty() {
            "sub".to_string()
        } else {
            format!("sub:{lang}")
        },
        bitmap,
        canvas,
    })
}

fn decode_embedded(media: &Path, sidx: usize, out: &Mutex<Vec<SubEvent>>) -> Result<()> {
    let mut ictx = crate::source::open(media)?;

    // AVDISCARD_ALL on every stream except the subtitle one: the
    // demuxer uses the container index and does NOT read the
    // audio/video packets from disk.
    unsafe {
        let fmt = ictx.as_mut_ptr();
        for i in 0..(*fmt).nb_streams as isize {
            let st = *(*fmt).streams.offset(i);
            (*st).discard = if (*st).index as usize == sidx {
                ffmpeg::ffi::AVDiscard::DEFAULT
            } else {
                ffmpeg::ffi::AVDiscard::ALL
            };
        }
    }

    let stream = ictx
        .stream(sidx)
        .ok_or_else(|| anyhow!("subtitle stream disappeared"))?;
    let tb = stream.time_base();
    let tb_f = f64::from(tb.numerator()) / f64::from(tb.denominator());
    // start_time rebase — same base as video and audio (see
    // source::start_offset): without it the subs of a Twitch VOD
    // (broadcast-time PTS) would be offset against the 0-based clock.
    let start_offset = crate::source::start_offset(&ictx);
    let ctx = ffmpeg::codec::context::Context::from_parameters(stream.parameters())?;
    let mut dec = ctx.decoder().subtitle()?;

    for pkt in ictx.packets() {
        let Ok((s, pkt)) = pkt else { continue };
        if s.index() != sidx {
            continue;
        }
        let mut sub = ffmpeg::Subtitle::new();
        let Ok(got) = dec.decode(&pkt, &mut sub) else { continue };
        if !got {
            continue;
        }
        let pkt_pts = pkt.pts().or(pkt.dts()).unwrap_or(0) as f64 * tb_f - start_offset;
        let pkt_dur = pkt.duration() as f64 * tb_f;
        // start/end_display_time are in ms relative to the pts.
        let start = pkt_pts + sub.start() as f64 / 1000.0;
        let end = if sub.end() > 0 && sub.end() != u32::MAX {
            pkt_pts + sub.end() as f64 / 1000.0
        } else if pkt_dur > 0.0 {
            pkt_pts + pkt_dur
        } else {
            start + 3.0 // no known duration: default to 3 s
        };

        let mut text = String::new();
        let mut images: Vec<Arc<SubImage>> = Vec::new();
        let n_rects = sub.rects().count();
        for rect in sub.rects() {
            let piece = match rect.kind() {
                ffmpeg::codec::subtitle::Type::Text => strip_html(rect.text().unwrap_or("")),
                ffmpeg::codec::subtitle::Type::Ass => ass_payload_text(rect.ass().unwrap_or("")),
                ffmpeg::codec::subtitle::Type::Bitmap => {
                    if let Some(img) = unsafe { bitmap_rect(ffmpeg::AsPtr::as_ptr(&rect)) } {
                        images.push(Arc::new(img));
                    }
                    String::new()
                }
                _ => String::new(),
            };
            if !piece.trim().is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(piece.trim());
            }
        }
        // Free the AVSubtitle rects (the binding has no Drop impl).
        unsafe { ffmpeg::ffi::avsubtitle_free(sub.as_mut_ptr()) };

        // Bitmap formats (PGS above all) often carry no end time:
        // the next display set — possibly an EMPTY one — ends it.
        let open_ended = sub.end() == 0 || sub.end() == u32::MAX;
        let end = if !images.is_empty() && open_ended && pkt_dur <= 0.0 { start + 10.0 } else { end };
        if !images.is_empty() || n_rects == 0 {
            let mut evs = out.lock();
            for e in evs.iter_mut().rev().take(8) {
                if !e.images.is_empty() && e.start < start && e.end > start {
                    e.end = start;
                }
            }
        }
        if (!text.is_empty() || !images.is_empty()) && end > start {
            let mut evs = out.lock();
            // Demuxing already arrives in pts order; the sorted insert
            // is defensive in case the muxer interleaves.
            let pos = evs.partition_point(|e| e.start <= start);
            evs.insert(pos, SubEvent { start, end, text, images });
        }
    }
    Ok(())
}

/// PAL8 bitmap rect → RGBA image.
///
/// # Safety
/// `r` must point to a valid, decoded AVSubtitleRect.
unsafe fn bitmap_rect(r: *const ffmpeg::ffi::AVSubtitleRect) -> Option<SubImage> {
    let r = &*r;
    let (w, h) = (r.w.max(0) as usize, r.h.max(0) as usize);
    if w == 0 || h == 0 || r.data[0].is_null() || r.data[1].is_null() {
        return None;
    }
    let pal = std::slice::from_raw_parts(r.data[1] as *const u32, 256);
    let ncol = (r.nb_colors.max(0) as usize).min(256);
    let stride = r.linesize[0].max(0) as usize;
    let mut rgba = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let row = std::slice::from_raw_parts(r.data[0].add(y * stride), w);
        for &i in row {
            // Palette entries are native-endian 0xAARRGGBB.
            let c = if (i as usize) < ncol { pal[i as usize] } else { 0 };
            rgba.extend_from_slice(&[(c >> 16) as u8, (c >> 8) as u8, c as u8, (c >> 24) as u8]);
        }
    }
    Some(SubImage { x: r.x.max(0) as u32, y: r.y.max(0) as u32, w: w as u32, h: h as u32, rgba })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_downscales_with_coverage() {
        // 4×2 canvas, one opaque white 2×2 image at x=2 → right half.
        let img = Arc::new(SubImage { x: 2, y: 0, w: 2, h: 2, rgba: vec![255; 16] });
        let mut rgb = vec![0u8; 2 * 3]; // 2×1 frame
        blend_images(&mut rgb, 2, 1, (4, 2), &[img]);
        assert_eq!(&rgb[..3], &[0, 0, 0]);
        assert_eq!(&rgb[3..], &[255, 255, 255]);
        // Half-transparent pixels blend half way.
        let img = Arc::new(SubImage { x: 0, y: 0, w: 1, h: 1, rgba: vec![200, 100, 0, 128] });
        let mut rgb = vec![0u8; 3];
        blend_images(&mut rgb, 1, 1, (1, 1), &[img]);
        assert!((rgb[0] as i32 - 100).abs() <= 1 && (rgb[1] as i32 - 50).abs() <= 1, "{rgb:?}");
    }

    #[test]
    fn external_subs_found_next_to_video() {
        let d = std::env::temp_dir().join(format!("rtv-subs-auto-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        for f in ["movie.mkv", "movie.srt", "movie.en.ass", "movies.srt", "other.srt"] {
            std::fs::write(d.join(f), "x").unwrap();
        }
        let found = find_external(&d.join("movie.mkv"));
        let names: Vec<_> = found.iter().map(|p| p.file_name().unwrap().to_str().unwrap()).collect();
        assert_eq!(names, ["movie.srt", "movie.en.ass"]);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn srt_basic() {
        let s = "1\n00:00:01,000 --> 00:00:02,500\nHello <i>world</i>\nsecond line\n\n2\n00:01:00,000 --> 00:01:01,000\nGoodbye\n";
        let evs = parse_srt(s);
        assert_eq!(evs.len(), 2);
        assert!((evs[0].start - 1.0).abs() < 1e-9);
        assert!((evs[0].end - 2.5).abs() < 1e-9);
        assert_eq!(evs[0].text, "Hello world\nsecond line");
        assert!((evs[1].start - 60.0).abs() < 1e-9);
    }

    #[test]
    fn ass_basic() {
        let s = "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:05.00,0:00:07.50,Default,,0,0,0,,{\\i1}Italics{\\i0} and \\Nbreak, with comma\n";
        let evs = parse_ass(s);
        assert_eq!(evs.len(), 1);
        assert!((evs[0].start - 5.0).abs() < 1e-9);
        assert!((evs[0].end - 7.5).abs() < 1e-9);
        assert_eq!(evs[0].text, "Italics and \nbreak, with comma");
    }

    #[test]
    fn ass_drawing_stripped() {
        assert_eq!(strip_ass_tags("{\\p1}m 0 0 l 100 0{\\p0}visible"), "visible");
    }

    #[test]
    fn embedded_ass_payload() {
        assert_eq!(
            ass_payload_text("1,0,Default,,0,0,0,,Hello,with comma"),
            "Hello,with comma"
        );
    }

    #[test]
    fn query_overlap() {
        let track = SubTrack {
            events: Arc::new(Mutex::new(vec![
                SubEvent { start: 1.0, end: 5.0, text: "a".into(), images: Vec::new() },
                SubEvent { start: 2.0, end: 3.0, text: "b".into(), images: Vec::new() },
            ])),
            loaded: Arc::new(AtomicBool::new(true)),
            label: "srt".into(),
            bitmap: false,
            canvas: (0, 0),
        };
        assert_eq!(track.query(0.5), None);
        assert_eq!(track.query(1.5).as_deref(), Some("a"));
        assert_eq!(track.query(2.5).as_deref(), Some("a\nb"));
        assert_eq!(track.query(4.0).as_deref(), Some("a"));
        assert_eq!(track.query(6.0), None);
    }
}
