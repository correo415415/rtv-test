//! snapshot.rs — "save the current frame as PNG" (`s`).
//!
//! The frames the player holds are scaled down to the terminal (or
//! window) size, so a screenshot re-decodes the frame at the media's
//! NATIVE resolution instead: a short-lived thread opens its own
//! context, seeks to the keyframe <= pts, decodes up to the frame on
//! screen, converts it to RGB24 (bicubic sws, no resize), applies the
//! display rotation and writes a PNG. Nothing in the playback pipeline
//! is touched; the result comes back over a channel for the OSD.
//!
//! The PNG encoder is a minimal one (IHDR + one zlib IDAT + IEND,
//! filter 0) on top of flate2, which rtv already uses for kitty.
//!
//! File name: `rtv-<name>-<h-mm-ss.mmm>.png` in `$RTV_SCREENSHOT_DIR`
//! or the current directory; never overwrites (adds -2, -3…).

use anyhow::{anyhow, Result};
use crossbeam_channel::{bounded, Receiver};
use ffmpeg::media::Type;
use ffmpeg::software::scaling::{context::Context as SwsCtx, flag::Flags};
use ffmpeg::util::frame::video::Video as VideoFrame;
use ffmpeg_the_third as ffmpeg;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Starts a capture of `media` at `pts` (player seconds). `name` is
/// the base for the file name; `live` selects the hls back-off seek.
pub fn spawn(media: PathBuf, pts: f64, name: String, live: bool) -> Receiver<Result<PathBuf, String>> {
    let (tx, rx) = bounded(1);
    let _ = std::thread::Builder::new().name("rtv-snapshot".into()).spawn(move || {
        let r = capture(&media, pts, live)
            .and_then(|f| {
                let path = out_path(&name, pts);
                std::fs::write(&path, encode_png(f.width, f.height, &f.data))?;
                Ok(path)
            })
            .map_err(|e| format!("{e:#}"));
        let _ = tx.send(r);
    });
    rx
}

/// Decodes the frame shown at `pts` at native resolution (rotated).
fn capture(media: &Path, pts: f64, live: bool) -> Result<crate::decoder::RgbFrame> {
    let mut ictx = crate::source::open(media)?;
    let stream = ictx.streams().best(Type::Video).ok_or_else(|| anyhow!("no video stream"))?;
    let vidx = stream.index();
    let tb = stream.time_base();
    let tb_f = f64::from(tb.numerator()) / f64::from(tb.denominator());
    let transform = crate::rotation::from_stream(&stream);
    let ctx = ffmpeg::codec::context::Context::from_parameters(stream.parameters())?;
    let mut dec = ctx.decoder().video()?;
    let start_offset = crate::source::start_offset(&ictx);
    let ts = ((pts + start_offset) * f64::from(ffmpeg::ffi::AV_TIME_BASE)) as i64;
    if live {
        crate::hls::seek_live_backoff(&mut ictx, ts)?;
    } else {
        ictx.seek(ts, ..=ts)?;
    }

    let mut frame = VideoFrame::empty();
    let mut best: Option<VideoFrame> = None;
    let mut decoded = 0usize;
    let mut done = false;
    let mut take = |dec: &mut ffmpeg::decoder::Video, best: &mut Option<VideoFrame>| -> bool {
        while dec.receive_frame(&mut frame).is_ok() {
            decoded += 1;
            let t = frame.pts().unwrap_or(0) as f64 * tb_f - start_offset;
            // The frame on screen has exactly `pts`; past it by more
            // than a frame means we're beyond it — keep the previous.
            if t > pts + 0.002 && best.is_some() {
                return true;
            }
            *best = Some(frame.clone());
            if t >= pts - 0.002 || decoded > 1500 {
                return true;
            }
        }
        false
    };
    for res in ictx.packets() {
        let Ok((s, pkt)) = res else { continue };
        if s.index() != vidx {
            continue;
        }
        if dec.send_packet(&pkt).is_err() {
            continue;
        }
        if take(&mut dec, &mut best) {
            done = true;
            break;
        }
    }
    if !done {
        let _ = dec.send_eof();
        take(&mut dec, &mut best);
    }
    let decoded = best.ok_or_else(|| anyhow!("no frame decoded at {pts:.3}s"))?;
    // Full native size (a field is stretched back to the frame height).
    let mut out = convert(&decoded, decoded.width(), decoded.height(), pts, Flags::BICUBIC)?;
    crate::rotation::rotate_frame(&mut out, transform);
    Ok(out)
}

/// Decoded frame → RGB24 at `w`×`h` with the same colorimetry as
/// playback (matrix, range, HDR tone mapping, deinterlace — see
/// color.rs). Shared with the GUI's bar thumbnails.
pub(crate) fn convert(decoded: &VideoFrame, w: u32, h: u32, pts: f64, flags: Flags) -> Result<crate::decoder::RgbFrame> {
    let mode = crate::color::Deinterlace::from_u8(
        crate::decoder::DEINTERLACE.load(std::sync::atomic::Ordering::Relaxed),
    );
    let field = if crate::color::wants_deinterlace(mode, decoded) {
        crate::color::field_view(decoded)
    } else {
        None
    };
    let src = field.as_ref().unwrap_or(decoded);
    let ci = crate::color::info(decoded);
    let mut sws = SwsCtx::get(src.format(), src.width(), src.height(), crate::color::out_format(&ci), w, h, flags)?;
    crate::color::configure(&mut sws, &ci);
    let mut rgb = VideoFrame::empty();
    sws.run(src, &mut rgb)?;
    Ok(match ci.hdr {
        Some(hdr) => crate::decoder::RgbFrame { width: w, height: h, pts, serial: 0, data: crate::color::tonemap_rgb48(&rgb, hdr), yuv: None },
        None => crate::decoder::build_rgb_frame(&rgb, pts, 0),
    })
}

fn out_path(name: &str, pts: f64) -> PathBuf {
    let dir = std::env::var_os("RTV_SCREENSHOT_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let safe: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(60)
        .collect();
    let ms = (pts.max(0.0) * 1000.0).round() as u64;
    let stamp = format!("{}-{:02}-{:02}.{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
    let base = format!("rtv-{}-{stamp}", if safe.is_empty() { "frame" } else { &safe });
    let mut p = dir.join(format!("{base}.png"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{base}-{n}.png"));
        n += 1;
    }
    p
}

/// File-name base for a media argument: the file stem, or "stream".
pub fn name_for(arg: &str) -> String {
    if crate::stdin_spool::is_stdin(arg) {
        return "stdin".to_string();
    }
    if crate::source::is_url(arg) {
        return "stream".to_string();
    }
    Path::new(arg).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn crc32(chunks: &[&[u8]]) -> u32 {
    static TABLE: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (n, e) in t.iter_mut().enumerate() {
            let mut c = n as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *e = c;
        }
        t
    });
    let mut c = 0xFFFF_FFFFu32;
    for ch in chunks {
        for &b in *ch {
            c = t[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
        }
    }
    c ^ 0xFFFF_FFFF
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(&[kind, data]).to_be_bytes());
}

/// RGB24 → PNG bytes (8-bit truecolor, filter 0 on every row).
pub fn encode_png(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let row = w as usize * 3;
    let mut raw = Vec::with_capacity((row + 1) * h as usize);
    for y in 0..h as usize {
        raw.push(0);
        raw.extend_from_slice(&rgb[y * row..(y + 1) * row]);
    }
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(6));
    let _ = z.write_all(&raw);
    let idat = z.finish().unwrap_or_default();
    let mut out = Vec::with_capacity(idat.len() + 64);
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &idat);
    chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_reference() {
        // CRC-32 of "IEND" is the well-known AE426082.
        assert_eq!(crc32(&[b"IEND"]), 0xAE42_6082);
        assert_eq!(crc32(&[b"123456789"]), 0xCBF4_3926);
    }

    #[test]
    fn png_structure_and_pixels_roundtrip() {
        let (w, h) = (3u32, 2u32);
        let rgb: Vec<u8> = (0..18).map(|i| (i * 13) as u8).collect();
        let png = encode_png(w, h, &rgb);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), w);
        assert!(png.ends_with(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]));
        // Inflate IDAT and compare with the filtered rows.
        let idat_len = u32::from_be_bytes(png[33..37].try_into().unwrap()) as usize;
        assert_eq!(&png[37..41], b"IDAT");
        let mut d = flate2::read::ZlibDecoder::new(&png[41..41 + idat_len]);
        let mut raw = Vec::new();
        std::io::Read::read_to_end(&mut d, &mut raw).unwrap();
        assert_eq!(raw.len(), (9 + 1) * 2);
        assert_eq!(&raw[1..10], &rgb[0..9]);
        assert_eq!(raw[10], 0);
        assert_eq!(&raw[11..20], &rgb[9..18]);
    }
}
