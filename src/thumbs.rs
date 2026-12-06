//! thumbs.rs — preview thumbnails for the GUI's progress bar (hover).
//!
//! A `rtv-thumbs` thread keeps its OWN demuxer + software decoder open
//! (started on the first hover, so playback never pays for it) and
//! answers "frame near t" with the keyframe <= t, scaled to ~160 px
//! wide with playback's colorimetry. Only the LATEST request is served
//! (sweeping the mouse queues nothing); results are cached per bucket
//! of the timeline, so going back over the bar is instant.

use crate::decoder::RgbFrame;
use crossbeam_channel::{unbounded, Receiver, Sender};
use ffmpeg::media::Type;
use ffmpeg::software::scaling::flag::Flags;
use ffmpeg::util::frame::video::Video as VideoFrame;
use ffmpeg_the_third as ffmpeg;
use std::collections::HashMap;
use std::path::PathBuf;

/// Thumbnail width in pixels (height follows the aspect ratio).
const THUMB_W: u32 = 160;
/// Max cached thumbnails (~160×90×3 ≈ 43 KB each).
const CACHE_MAX: usize = 300;

pub struct Thumbs {
    tx: Sender<(i64, f64)>,
    rx: Receiver<(i64, Option<RgbFrame>)>,
    cache: HashMap<i64, Option<RgbFrame>>,
    requested: Option<i64>,
    /// Bucket size in seconds (≈ 1/150 of the duration, ≥ 1 s).
    step: f64,
}

impl Thumbs {
    pub fn start(media: PathBuf, duration: f64) -> Self {
        let (tx, req_rx) = unbounded::<(i64, f64)>();
        let (res_tx, rx) = unbounded();
        let _ = std::thread::Builder::new().name("rtv-thumbs".into()).spawn(move || worker(media, req_rx, res_tx));
        Self { tx, rx, cache: HashMap::new(), requested: None, step: (duration / 150.0).max(1.0) }
    }

    /// Bucket key of time `t`.
    pub fn key(&self, t: f64) -> i64 {
        (t / self.step).floor() as i64
    }

    /// Thumbnail for `t` if ready (asks for it otherwise). Returns the
    /// bucket key with it, so the caller re-uploads only on change.
    pub fn get(&mut self, t: f64) -> Option<(i64, &RgbFrame)> {
        for (k, f) in self.rx.try_iter() {
            if self.cache.len() >= CACHE_MAX {
                self.cache.clear();
            }
            self.cache.insert(k, f);
            if self.requested == Some(k) {
                self.requested = None;
            }
        }
        let k = self.key(t);
        if !self.cache.contains_key(&k) && self.requested != Some(k) {
            self.requested = Some(k);
            let _ = self.tx.send((k, (k as f64 + 0.5) * self.step));
        }
        self.cache.get(&k).and_then(|f| f.as_ref()).map(|f| (k, f))
    }
}

fn worker(media: PathBuf, rx: Receiver<(i64, f64)>, tx: Sender<(i64, Option<RgbFrame>)>) {
    let Ok(mut ictx) = crate::source::open(&media) else { return };
    let Some(stream) = ictx.streams().best(Type::Video) else { return };
    let vidx = stream.index();
    let transform = crate::rotation::from_stream(&stream);
    let Ok(ctx) = ffmpeg::codec::context::Context::from_parameters(stream.parameters()) else { return };
    let Ok(mut dec) = ctx.decoder().video() else { return };
    let start_offset = crate::source::start_offset(&ictx);
    while let Ok(mut req) = rx.recv() {
        // Only the latest request matters.
        while let Ok(r) = rx.try_recv() {
            req = r;
        }
        let (key, t) = req;
        let ts = ((t + start_offset) * f64::from(ffmpeg::ffi::AV_TIME_BASE)) as i64;
        let mut got: Option<VideoFrame> = None;
        if ictx.seek(ts, ..=ts).is_ok() {
            dec.flush();
            let mut frame = VideoFrame::empty();
            let mut packets = 0;
            for res in ictx.packets() {
                let Ok((s, pkt)) = res else { continue };
                if s.index() != vidx {
                    continue;
                }
                packets += 1;
                if dec.send_packet(&pkt).is_ok() && dec.receive_frame(&mut frame).is_ok() {
                    got = Some(frame.clone());
                    break;
                }
                if packets > 300 {
                    break;
                }
            }
        }
        let thumb = got.and_then(|f| {
            // Displayed aspect (after rotation) → THUMB_W wide.
            let (sw, sh) = transform.display_size(f.width().max(1), f.height().max(1));
            let w = THUMB_W;
            let h = ((u64::from(w) * u64::from(sh) / u64::from(sw.max(1))) as u32).clamp(8, 400) & !1;
            let (dw, dh) = transform.pre_rotate_dims(w, h);
            let mut out = crate::snapshot::convert(&f, dw, dh, t, Flags::BILINEAR).ok()?;
            crate::rotation::rotate_frame(&mut out, transform);
            Some(out)
        });
        if tx.send((key, thumb)).is_err() {
            return;
        }
    }
}
