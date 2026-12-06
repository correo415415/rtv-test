//! color.rs — correct colors out of sws_scale: YUV matrix and range,
//! HDR → SDR tone mapping, and a cheap deinterlacer.
//!
//! * MATRIX + RANGE. `SwsCtx::get` alone converts with swscale's
//!   defaults: BT.601 coefficients, limited ("TV") range. That is
//!   right for SD video only: HD/4K (BT.709) came out with shifted
//!   greens/reds, and full-range sources (phones, MJPEG) washed out.
//!   `configure()` reads the frame's colorspace/range (guessing like
//!   ffmpeg/mpv when unspecified: ≥ 720 lines → BT.709) and calls
//!   `sws_setColorspaceDetails`, output always full-range RGB.
//!
//! * HDR (PQ / HLG transfer). Plain 8-bit conversion of an HDR10 or
//!   HLG stream shows a grey, flat picture (PQ code values are not a
//!   display gamma). libavfilter (zscale/tonemap) is NOT in rtv's
//!   minimal FFmpeg builds, so the mapping is done here: sws outputs
//!   RGB48 (BT.2020 matrix, still non-linear), then per pixel —
//!   PQ/HLG EOTF (LUT) → linear light relative to reference white
//!   (203 nits) → BT.2020 → BT.709 primaries → highlight roll-off
//!   (identity below a knee, Reinhard-style shoulder up to the
//!   assumed 1000-nit peak, continuous slope) on max(R,G,B) so hues
//!   are kept → sRGB OETF (LUT) → RGB24. It runs on the SCALED frame
//!   (terminal/window size), so the cost stays small.
//!
//! * DEINTERLACE. `field_view()` returns a zero-copy view of the top
//!   field (every other line: stride ×2, half height); sws then scales
//!   that field to the target size. Half the vertical resolution
//!   (irrelevant once scaled to a terminal) and no combing.

use ffmpeg::format::Pixel;
use ffmpeg::software::scaling::context::Context as SwsCtx;
use ffmpeg::util::color::{Range, Space, TransferCharacteristic};
use ffmpeg::util::frame::video::Video as VideoFrame;
use ffmpeg_the_third as ffmpeg;
use std::sync::OnceLock;

/// HDR transfer functions rtv tone-maps.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Hdr {
    /// SMPTE ST 2084 (HDR10, Dolby Vision base layer).
    Pq,
    /// ARIB STD-B67 (broadcast HDR, YouTube HLG).
    Hlg,
}

/// How a frame must be converted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ColorInfo {
    /// `SWS_CS_*` coefficient set.
    pub matrix: i32,
    pub full_range: bool,
    pub hdr: Option<Hdr>,
}

/// Reads (or guesses) the conversion parameters of a decoded frame.
pub fn info(frame: &VideoFrame) -> ColorInfo {
    use ffmpeg::ffi as ff;
    let fmt = frame.format();
    let rgb_like = matches!(
        fmt,
        Pixel::RGB24 | Pixel::BGR24 | Pixel::RGBA | Pixel::BGRA | Pixel::GBRP | Pixel::PAL8
    );
    let matrix = match frame.color_space() {
        Space::BT709 => ff::SWS_CS_ITU709,
        Space::FCC => ff::SWS_CS_FCC,
        Space::BT470BG | Space::SMPTE170M => ff::SWS_CS_ITU601,
        Space::SMPTE240M => ff::SWS_CS_SMPTE240M,
        Space::BT2020NCL | Space::BT2020CL => ff::SWS_CS_BT2020,
        // Unspecified: same heuristic as ffmpeg/mpv — HD is BT.709.
        _ => {
            if frame.height() >= 720 || frame.width() >= 1280 {
                ff::SWS_CS_ITU709
            } else {
                ff::SWS_CS_ITU601
            }
        }
    };
    let full_range = rgb_like
        || frame.color_range() == Range::JPEG
        || matches!(fmt, Pixel::YUVJ420P | Pixel::YUVJ422P | Pixel::YUVJ444P | Pixel::YUVJ440P);
    let hdr = match frame.color_transfer_characteristic() {
        TransferCharacteristic::SMPTE2084 => Some(Hdr::Pq),
        TransferCharacteristic::ARIB_STD_B67 => Some(Hdr::Hlg),
        _ => None,
    };
    ColorInfo { matrix, full_range, hdr }
}

/// Output pixel format for a frame with `ci`: RGB24, or RGB48 (native
/// endian) for the HDR path.
pub fn out_format(ci: &ColorInfo) -> Pixel {
    if ci.hdr.is_some() {
        if cfg!(target_endian = "little") {
            Pixel::RGB48LE
        } else {
            Pixel::RGB48BE
        }
    } else {
        Pixel::RGB24
    }
}

/// Applies matrix + range to a freshly created context (full-range
/// RGB out). Failure is harmless: sws keeps its defaults.
pub fn configure(sws: &mut SwsCtx, ci: &ColorInfo) {
    use ffmpeg::ffi as ff;
    unsafe {
        let ctx = sws.as_mut_ptr();
        let src = ff::sws_getCoefficients(ci.matrix);
        let dst = ff::sws_getCoefficients(ff::SWS_CS_DEFAULT);
        ff::sws_setColorspaceDetails(ctx, src, i32::from(ci.full_range), dst, 1, 0, 1 << 16, 1 << 16);
    }
}

/// Zero-copy view of the top field of an interlaced frame (stride ×2,
/// half height). `None` if the frame can't be referenced.
pub fn field_view(src: &VideoFrame) -> Option<VideoFrame> {
    use ffmpeg::ffi as ff;
    let mut v = VideoFrame::empty();
    unsafe {
        let d = v.as_mut_ptr();
        if ff::av_frame_ref(d, src.as_ptr()) < 0 {
            return None;
        }
        for i in 0..(*d).linesize.len() {
            if !(*d).data[i].is_null() {
                (*d).linesize[i] *= 2;
            }
        }
        (*d).height = ((*d).height + 1) / 2;
    }
    Some(v)
}

/// `AV_FRAME_FLAG_INTERLACED` (1 << 3) read straight from the frame:
/// ffmpeg-the-third drops `is_interlaced()` with FFmpeg >= 8 (the old
/// `interlaced_frame` field is gone) and its `Flags` truncates unknown
/// bits. Decoders set the flag since FFmpeg 6.1; with an older FFmpeg
/// `auto` never fires (`--deinterlace yes` still works).
fn is_interlaced(frame: &VideoFrame) -> bool {
    const AV_FRAME_FLAG_INTERLACED: i32 = 1 << 3;
    unsafe { (*frame.as_ptr()).flags & AV_FRAME_FLAG_INTERLACED != 0 }
}

/// Should this frame be deinterlaced? `mode`: auto = the frame says
/// so, yes = always, no = never.
pub fn wants_deinterlace(mode: Deinterlace, frame: &VideoFrame) -> bool {
    match mode {
        Deinterlace::Auto => is_interlaced(frame) && frame.height() >= 4,
        Deinterlace::Yes => frame.height() >= 4,
        Deinterlace::No => false,
    }
}

/// `--deinterlace` value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Deinterlace {
    Auto,
    Yes,
    No,
}

impl Deinterlace {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Self::Auto),
            "yes" | "on" => Ok(Self::Yes),
            "no" | "off" => Ok(Self::No),
            _ => Err(format!("invalid --deinterlace '{s}' (auto, yes, no)")),
        }
    }
    pub fn as_u8(self) -> u8 {
        self as u8
    }
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Yes,
            2 => Self::No,
            _ => Self::Auto,
        }
    }
    /// The `d` key: auto → yes → no → auto.
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Yes,
            Self::Yes => Self::No,
            Self::No => Self::Auto,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Yes => "on",
            Self::No => "off",
        }
    }
}

// ---------------------------------------------------------------
// HDR → SDR
// ---------------------------------------------------------------

/// Reference (diffuse) white, nits (ITU-R BT.2408).
const REF_WHITE_NITS: f32 = 203.0;
/// Assumed mastering peak (HDR10 metadata is not read: 1000 nits is
/// by far the most common grade and HLG's nominal peak).
const PEAK_NITS: f32 = 1000.0;
/// Below this (relative to reference white) the mapping is identity.
const KNEE: f32 = 0.6;

/// 16-bit code value → linear light relative to reference white.
fn eotf_lut(hdr: Hdr) -> &'static [f32] {
    static PQ: OnceLock<Vec<f32>> = OnceLock::new();
    static HLG: OnceLock<Vec<f32>> = OnceLock::new();
    let build = |f: fn(f32) -> f32| (0..65536u32).map(|v| f(v as f32 / 65535.0)).collect::<Vec<f32>>();
    match hdr {
        Hdr::Pq => PQ.get_or_init(|| build(pq_eotf)),
        Hdr::Hlg => HLG.get_or_init(|| build(hlg_eotf)),
    }
}

fn pq_eotf(e: f32) -> f32 {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.843_75;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 18.851_563;
    const C3: f32 = 18.6875;
    let p = e.max(0.0).powf(1.0 / M2);
    let l = ((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1);
    l * 10000.0 / REF_WHITE_NITS
}

fn hlg_eotf(e: f32) -> f32 {
    const A: f32 = 0.178_832_77;
    const B: f32 = 0.284_668_92;
    const C: f32 = 0.559_910_7;
    let e = e.clamp(0.0, 1.0);
    let scene = if e <= 0.5 { e * e / 3.0 } else { (((e - C) / A).exp() + B) / 12.0 };
    // OOTF approximated per channel (system gamma 1.2 at 1000 nits).
    scene.powf(1.2) * PEAK_NITS / REF_WHITE_NITS
}

/// Linear [0,1] (4096 steps) → sRGB-encoded byte.
fn oetf_lut() -> &'static [u8; 4097] {
    static L: OnceLock<[u8; 4097]> = OnceLock::new();
    L.get_or_init(|| {
        let mut t = [0u8; 4097];
        for (i, o) in t.iter_mut().enumerate() {
            let x = i as f32 / 4096.0;
            let v = if x <= 0.003_130_8 { 12.92 * x } else { 1.055 * x.powf(1.0 / 2.4) - 0.055 };
            *o = (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
        t
    })
}

/// Highlight roll-off: identity up to KNEE, then a Reinhard shoulder
/// that reaches 1.0 at the peak with a continuous slope.
#[inline]
fn rolloff(x: f32) -> f32 {
    if x <= KNEE {
        return x;
    }
    let w = (PEAK_NITS / REF_WHITE_NITS - KNEE) / (1.0 - KNEE);
    let s = (x - KNEE) / (1.0 - KNEE);
    KNEE + (1.0 - KNEE) * (s * (1.0 + s / (w * w)) / (1.0 + s)).min(1.0)
}

/// RGB48 (BT.2020, PQ/HLG-encoded) → tightly packed RGB24 SDR.
pub fn tonemap_rgb48(src: &VideoFrame, hdr: Hdr) -> Vec<u8> {
    let (w, h) = (src.width() as usize, src.height() as usize);
    let stride = src.stride(0);
    let data = src.data(0);
    let eotf = eotf_lut(hdr);
    let oetf = oetf_lut();
    let mut out = Vec::with_capacity(w * h * 3);
    let le = cfg!(target_endian = "little");
    let rd = |b: &[u8], i: usize| -> u16 {
        if le {
            u16::from_le_bytes([b[i], b[i + 1]])
        } else {
            u16::from_be_bytes([b[i], b[i + 1]])
        }
    };
    for y in 0..h {
        let row = &data[y * stride..];
        if row.len() < w * 6 {
            break;
        }
        for x in 0..w {
            let i = x * 6;
            let r = eotf[rd(row, i) as usize];
            let g = eotf[rd(row, i + 2) as usize];
            let b = eotf[rd(row, i + 4) as usize];
            let [r, g, b] = map_pixel(r, g, b);
            out.push(oetf[(r * 4096.0) as usize]);
            out.push(oetf[(g * 4096.0) as usize]);
            out.push(oetf[(b * 4096.0) as usize]);
        }
    }
    out.resize(w * h * 3, 0);
    out
}

/// Linear BT.2020 (relative to reference white) → linear BT.709 in
/// [0, 1] after the roll-off.
#[inline]
fn map_pixel(r: f32, g: f32, b: f32) -> [f32; 3] {
    let r7 = (1.660_491 * r - 0.587_641_1 * g - 0.072_849_9 * b).max(0.0);
    let g7 = (-0.124_550_5 * r + 1.132_899_9 * g - 0.008_349_4 * b).max(0.0);
    let b7 = (-0.018_150_8 * r - 0.100_578_9 * g + 1.118_729_7 * b).max(0.0);
    let m = r7.max(g7).max(b7);
    if m <= 1e-6 {
        return [0.0; 3];
    }
    let k = rolloff(m) / m;
    [(r7 * k).min(1.0), (g7 * k).min(1.0), (b7 * k).min(1.0)]
}

/// A frame left in YUV for the GUI's GPU conversion: the matrix
/// (`SWS_CS_*`) and range the shader must apply.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct YuvMeta {
    pub matrix: i32,
    pub full_range: bool,
}

/// YUV (0..1 texture values) → RGB as a 3×4 matrix, rows R, G, B and
/// the 4th column the offset: `rgb = M · (y, u, v) + off`. Same
/// coefficients sws uses for `matrix`, with the range folded in.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn yuv_to_rgb(meta: &YuvMeta) -> [[f32; 4]; 3] {
    use ffmpeg::ffi as ff;
    let (kr, kb): (f64, f64) = match meta.matrix {
        m if m == ff::SWS_CS_ITU709 => (0.2126, 0.0722),
        m if m == ff::SWS_CS_BT2020 => (0.2627, 0.0593),
        m if m == ff::SWS_CS_SMPTE240M => (0.212, 0.087),
        m if m == ff::SWS_CS_FCC => (0.30, 0.11),
        _ => (0.299, 0.114),
    };
    let kg = 1.0 - kr - kb;
    // Range: limited Y 16..235, C 16..240 (of 255).
    let (ys, yo, cs) = if meta.full_range {
        (1.0, 0.0, 1.0)
    } else {
        (255.0 / 219.0, 16.0 / 255.0, 255.0 / 224.0)
    };
    let co = 128.0 / 255.0;
    let rv = 2.0 * (1.0 - kr) * cs;
    let bu = 2.0 * (1.0 - kb) * cs;
    let gu = -2.0 * kb * (1.0 - kb) / kg * cs;
    let gv = -2.0 * kr * (1.0 - kr) / kg * cs;
    // rgb = ys·(y − yo) + c·(u − co) …
    let row = |cu: f64, cv: f64| -> [f32; 4] {
        [ys as f32, cu as f32, cv as f32, (-ys * yo - cu * co - cv * co) as f32]
    };
    [row(0.0, rv), row(gu, gv), row(bu, 0.0)]
}

/// CPU fallback: a YUV 4:2:0 frame (`RgbFrame.yuv`) → RGB24 in place
/// (GUI when the GPU path turned out not to be available).
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn yuv_frame_to_rgb(f: &mut crate::decoder::RgbFrame) {
    let Some(meta) = f.yuv.take() else { return };
    let (w, h) = (f.width as usize, f.height as usize);
    let (cw, ch) = (w / 2, h / 2);
    if f.data.len() < w * h + 2 * cw * ch || cw == 0 || ch == 0 {
        f.data = vec![0; w * h * 3];
        return;
    }
    let m = yuv_to_rgb(&meta);
    let (yp, rest) = f.data.split_at(w * h);
    let (up, vp) = rest.split_at(cw * ch);
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        let cy = (y / 2).min(ch - 1) * cw;
        for x in 0..w {
            let ci = cy + (x / 2).min(cw - 1);
            let (yy, u, v) = (f32::from(yp[y * w + x]) / 255.0, f32::from(up[ci]) / 255.0, f32::from(vp[ci]) / 255.0);
            for r in &m {
                out.push(((r[0] * yy + r[1] * u + r[2] * v + r[3]).clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            }
        }
    }
    f.data = out;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_reference_points() {
        // PQ code 0.58 ≈ 203 nits (reference white), 0.75 ≈ 1000 nits.
        assert!((pq_eotf(0.580_7) - 1.0).abs() < 0.02, "{}", pq_eotf(0.5807));
        assert!((pq_eotf(0.751_8) * REF_WHITE_NITS - 1000.0).abs() < 15.0);
        assert_eq!(pq_eotf(0.0), 0.0);
    }

    #[test]
    fn rolloff_is_continuous_and_bounded() {
        assert_eq!(rolloff(0.3), 0.3);
        let eps = 1e-3;
        let slope = (rolloff(KNEE + eps) - rolloff(KNEE)) / eps;
        assert!((slope - 1.0).abs() < 0.02, "slope {slope}");
        let peak = PEAK_NITS / REF_WHITE_NITS;
        assert!((rolloff(peak) - 1.0).abs() < 1e-3);
        assert!(rolloff(50.0) <= 1.0);
        // Monotonic.
        let mut prev = 0.0;
        for i in 0..1000 {
            let v = rolloff(i as f32 * 0.01);
            assert!(v >= prev);
            prev = v;
        }
    }

    #[test]
    fn grey_stays_neutral() {
        let [r, g, b] = map_pixel(0.4, 0.4, 0.4);
        assert!((r - g).abs() < 1e-3 && (g - b).abs() < 1e-3 && (r - 0.4).abs() < 1e-3);
    }

    #[test]
    fn deinterlace_modes() {
        assert_eq!(Deinterlace::parse("auto"), Ok(Deinterlace::Auto));
        assert!(Deinterlace::parse("maybe").is_err());
        for m in [Deinterlace::Auto, Deinterlace::Yes, Deinterlace::No] {
            assert_eq!(Deinterlace::from_u8(m.as_u8()), m);
        }
        assert_eq!(Deinterlace::No.next(), Deinterlace::Auto);
    }

    #[test]
    fn yuv_matrix_matches_reference() {
        let apply = |m: &[[f32; 4]; 3], y: f32, u: f32, v: f32| -> [f32; 3] {
            let f = |r: &[f32; 4]| r[0] * y + r[1] * u + r[2] * v + r[3];
            [f(&m[0]), f(&m[1]), f(&m[2])]
        };
        // Limited BT.709: (235,128,128) is white, (16,128,128) black.
        let m = yuv_to_rgb(&YuvMeta { matrix: ffmpeg::ffi::SWS_CS_ITU709, full_range: false });
        let w = apply(&m, 235.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0);
        let b = apply(&m, 16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0);
        assert!(w.iter().all(|c| (c - 1.0).abs() < 1e-3), "{w:?}");
        assert!(b.iter().all(|c| c.abs() < 1e-3), "{b:?}");
        // 0x20C040 through BT.709 limited (ffmpeg: Y=142 U=88 V=63) and
        // back: within 2/255.
        let g = apply(&m, 142.0 / 255.0, 88.0 / 255.0, 63.0 / 255.0);
        let want = [0x20 as f32 / 255.0, 0xC0 as f32 / 255.0, 0x40 as f32 / 255.0];
        for (a, b) in g.iter().zip(want) {
            assert!((a - b).abs() < 2.5 / 255.0, "{g:?} vs {want:?}");
        }
    }

    #[test]
    fn yuv_frame_fallback_converts() {
        // 2x2 limited BT.709 white with neutral chroma.
        let mut f = crate::decoder::RgbFrame {
            width: 2,
            height: 2,
            pts: 0.0,
            serial: 0,
            data: vec![235, 235, 235, 235, 128, 128],
            yuv: Some(YuvMeta { matrix: ffmpeg::ffi::SWS_CS_ITU709, full_range: false }),
        };
        yuv_frame_to_rgb(&mut f);
        assert!(f.yuv.is_none());
        assert_eq!(f.data, vec![255; 12]);
    }
}
