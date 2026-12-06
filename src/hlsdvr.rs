//! hlsdvr.rs — local DVR for live HLS: a proxy that downloads
//! fragments as they're published and serves them to the demuxer from
//! memory.
//!
//! WHY: playing a live stream by reading from the CDN "at playback
//! pace" has three ills this module kills at the root:
//!
//!   1. STUTTERS — every fragment boundary pays for network on the
//!      demuxer's hot path (even if http_multiple overlaps some of
//!      it). Here a thread DOWNLOADS fragments as soon as the playlist
//!      publishes them, at network speed, and the demuxer ALWAYS reads
//!      from localhost (memory): zero network jitter during playback.
//!
//!   2. SEEKING — Twitch's playlist only retains ~30 s and the hls
//!      demuxer marks the context UNSEEKABLE (playlist without
//!      ENDLIST). The proxy serves an EVENT playlist that GROWS and
//!      retains everything received since startup: a real DVR window
//!      to move through (source::open clears the UNSEEKABLE flag).
//!
//!   3. LAZY LOADING / PRELOAD — if you fall behind (pause, seek
//!      back), downloading does NOT stop: everything the channel keeps
//!      broadcasting stays preloaded locally, and watching it "time
//!      shifted" never touches the network. The latency against the
//!      live edge shows up in --stats (via `stats()`).
//!
//!   4. ADS — during an ad the download continues unchanged (it never
//!      stopped), the playlist is polled faster (400 ms) and the
//!      #EXT-X-TWITCH-PREFETCH segments (fast_bread's advanced edge)
//!      are pulled: when the ad ends the live content is already in
//!      the DVR and the return to live has no stutters. (Note: with
//!      stitched ads Twitch replaces the viewer's fragments
//!      server-side — the content broadcast DURING the ad isn't
//!      delivered in this playlist; what we guarantee is a perfectly
//!      smooth exit.)
//!
//! Design: zero new dependencies. Download HTTP goes through
//! libavformat's avio stack (hls::http_get*), and the serving side is
//! a minimal HTTP server on std::net::TcpListener at
//! 127.0.0.1:ephemeral-port. It only answers GET /live.m3u8, /seg/N
//! and /init from our own local demuxer.
//!
//! Memory: configurable cap RTV_DVR_MB (512 MB by default ≈ 10-15 min
//! of Twitch 1080p60). Past the cap the oldest fragments are dropped
//! (the playlist advances MEDIA-SEQUENCE, just like a CDN would).

use anyhow::{anyhow, Result};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Total milliseconds RECEIVED (the live edge, since DVR startup).
/// 0 = nothing received yet.
static EDGE_MS: AtomicU64 = AtomicU64::new(0);
/// End (ms) of the last fragment SERVED to the demuxer ≈ playback
/// position (give or take the small lead of the decode queue).
static SERVED_MS: AtomicU64 = AtomicU64::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// The fragment currently being SERVED to the demuxer is an ad.
static AD_PLAYING: AtomicBool = AtomicBool::new(false);
/// Total ad milliseconds RECEIVED (for --stats / telemetry).
static AD_MS: AtomicU64 = AtomicU64::new(0);
/// Media PTS → wall clock mapping, in ms: `epoch_ms = pts_ms + this`.
/// Derived from the latest fragment carrying #EXT-X-PROGRAM-DATE-TIME
/// (wall time of its first frame at the origin) and the first PTS of
/// its MPEG-TS payload. i64::MIN = unknown (no PDT / not TS).
static PTS_EPOCH_OFFSET_MS: AtomicI64 = AtomicI64::new(i64::MIN);
/// Live edge in MEDIA time (raw TS clock, ms): how far the newest
/// non-ad fragment has arrived. A fragment still trickling in (Twitch
/// prefetch) counts as `first PTS + time since its first byte`
/// (they arrive at encoding pace), a finished one as `first PTS +
/// duration`. Only the highest sequence number moves it.
struct Edge {
    seq: u64,
    pts_ms: i64,
}
static EDGE: Mutex<Edge> = Mutex::new(Edge { seq: 0, pts_ms: i64::MIN });

/// Start (first PTS, raw TS ms) of the most recent non-ad fragments
/// and when their first byte arrived: the exact points a live jump
/// can land on (each fragment opens with a keyframe).
static STARTS: Mutex<VecDeque<(u64, i64, Instant)>> = Mutex::new(VecDeque::new());

fn note_start(seq: u64, pts_ms: i64, first_byte: Instant) {
    let mut st = STARTS.lock().unwrap();
    if st.iter().any(|e| e.0 == seq) {
        return;
    }
    let pos = st.iter().position(|e| e.0 > seq).unwrap_or(st.len());
    st.insert(pos, (seq, pts_ms, first_byte));
    while st.len() > 16 {
        st.pop_front();
    }
}

/// Wrap-safe `a - b` on the 33-bit TS clock (ms).
fn ts_diff_ms(a: i64, b: i64) -> i64 {
    let d = (a - b).rem_euclid(TS_WRAP_MS);
    if d > TS_WRAP_MS / 2 { d - TS_WRAP_MS } else { d }
}

/// Where a forward live jump should land, in the player's timeline
/// (`pts` = a media time the player knows, e.g. `now`): just before
/// the start of the NEWEST fragment that (a) leaves at least
/// `cushion` seconds downloaded after it and (b) started arriving
/// ≥ 0.8 s ago, so the demuxer's copy of the local playlist (reloaded
/// every ~0.5 s) already lists it. A jump past every listed keyframe
/// can't land (the hls demuxer only stops on a keyframe at or after
/// the target): measured as ~2 s freezes before it fell back BEHIND.
/// The 0.2 s margin keeps that fragment's keyframe (DTS a frame or
/// two before its PTS) at or after the target.
pub fn live_jump_point(pts: f64, cushion: f64) -> Option<f64> {
    if !ACTIVE.load(Ordering::Relaxed) || !pts.is_finite() {
        return None;
    }
    let edge = EDGE.lock().unwrap().pts_ms;
    if edge == i64::MIN {
        return None;
    }
    let pts_ms = (pts * 1000.0).rem_euclid(TS_WRAP_MS as f64) as i64;
    let cushion_ms = (cushion * 1000.0) as i64;
    let st = STARTS.lock().unwrap();
    st.iter()
        .rev()
        .filter(|e| e.2.elapsed() >= Duration::from_millis(800))
        .find(|e| ts_diff_ms(edge, e.1) >= cushion_ms)
        .map(|e| ts_diff_ms(e.1, pts_ms))
        .filter(|d| d.abs() < 60_000)
        .map(|d| pts + d as f64 / 1000.0 - 0.2)
}

fn update_edge(seq: u64, pts_ms: i64) {
    let mut e = EDGE.lock().unwrap();
    if e.pts_ms == i64::MIN || seq > e.seq || (seq == e.seq && pts_ms > e.pts_ms) {
        *e = Edge { seq, pts_ms };
    }
}
/// Local playlist URL served by the proxy (set once it's up).
static LOCAL_URL: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Live quality switching. The variants come from the master playlist
/// (hls::variants, best first); Twitch keeps them aligned — same
/// MEDIA-SEQUENCE and PROGRAM-DATE-TIME for every quality — so the
/// downloader simply fetches the NEXT fragments from the new variant's
/// playlist: fragments already fetched or in flight keep the old
/// quality and the switch shows up seamlessly a cushion later (H.264
/// decoders reinit on the new SPS; the decoder's Scaler rebuilds on
/// the new size).
struct Variants {
    list: Vec<crate::hls::VariantInfo>,
    cur: usize,
    /// Requested by the user / auto-downgrade, applied by the
    /// downloader on its next pass.
    req: Option<usize>,
}
static VARIANTS: Mutex<Variants> = Mutex::new(Variants { list: Vec::new(), cur: 0, req: None });
/// Consecutive fragments that downloaded slower than real time.
static SLOW_FRAGS: AtomicU64 = AtomicU64::new(0);

/// Steps the quality: +1 = lower, -1 = higher. Returns the new label
/// (None if there's nothing to switch: no DVR / single variant).
pub fn switch_variant(delta: i32) -> Option<String> {
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let mut v = VARIANTS.lock().unwrap();
    if v.list.len() < 2 {
        return None;
    }
    let base = v.req.unwrap_or(v.cur) as i64;
    let idx = (base + i64::from(delta)).clamp(0, v.list.len() as i64 - 1) as usize;
    v.req = Some(idx);
    Some(v.list[idx].label.clone())
}

/// Label of the quality being downloaded (for the HUD).
pub fn variant_label() -> Option<String> {
    let v = VARIANTS.lock().unwrap();
    (v.list.len() > 1).then(|| v.list[v.cur].label.clone())
}

/// A fragment finished downloading in `took` (from request start for
/// a complete-on-the-CDN fragment, from first byte for a trickling
/// prefetch). Two slow ones in a row → step one quality down
/// (RTV_ABR=0 disables): the network can't keep up with real time
/// and the cushion would drain into stalls. Never steps up on its own.
fn note_fetch_speed(dur_ms: u64, took: Duration, prefetch: bool) {
    // A prefetch arrives at encoding pace (≈ its duration); an official
    // fragment is already complete and should take a fraction of it.
    let limit = if prefetch { dur_ms * 3 / 2 } else { dur_ms * 9 / 10 };
    if (took.as_millis() as u64) <= limit {
        SLOW_FRAGS.store(0, Ordering::Relaxed);
        return;
    }
    if SLOW_FRAGS.fetch_add(1, Ordering::Relaxed) + 1 >= 2
        && std::env::var("RTV_ABR").map(|v| v != "0").unwrap_or(true)
    {
        SLOW_FRAGS.store(0, Ordering::Relaxed);
        let mut v = VARIANTS.lock().unwrap();
        let next = v.req.unwrap_or(v.cur) + 1;
        if next < v.list.len() {
            v.req = Some(next);
            AUTO_DOWNGRADED.store(true, Ordering::Relaxed);
        }
    }
}
/// Set when the auto-downgrade kicked in (the player shows an OSD).
static AUTO_DOWNGRADED: AtomicBool = AtomicBool::new(false);

/// Did the auto-downgrade switch quality since the last call?
pub fn take_auto_downgrade() -> Option<String> {
    if AUTO_DOWNGRADED.swap(false, Ordering::Relaxed) {
        let v = VARIANTS.lock().unwrap();
        v.req.or(Some(v.cur)).and_then(|i| v.list.get(i)).map(|x| x.label.clone())
    } else {
        None
    }
}

/// Is `url` the DVR's own local playlist? (source::open tunes the
/// hls demuxer differently for it: the DVR already picked the start.)
pub fn is_local_url(url: &str) -> bool {
    LOCAL_URL.get().is_some_and(|u| u == url)
}

/// For the --stats HUD: (seconds_behind_live, total_dvr_s).
/// None when the DVR isn't active.
pub fn stats() -> Option<(f64, f64)> {
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let edge = EDGE_MS.load(Ordering::Relaxed);
    let served = SERVED_MS.load(Ordering::Relaxed);
    let behind = edge.saturating_sub(served) as f64 / 1000.0;
    Some((behind, edge as f64 / 1000.0))
}

/// Real latency of the frame with media timestamp `pts` (seconds,
/// as the player sees it): wall clock now minus the wall time the
/// origin stamped on that frame (#EXT-X-PROGRAM-DATE-TIME). This is
/// the same "latency to broadcaster" figure the Twitch web player
/// shows, so the two can be compared directly. None when the stream
/// has no PDT (or isn't MPEG-TS).
pub fn latency_at(pts: f64) -> Option<f64> {
    if !ACTIVE.load(Ordering::Relaxed) || !pts.is_finite() {
        return None;
    }
    let off = PTS_EPOCH_OFFSET_MS.load(Ordering::Relaxed);
    if off == i64::MIN {
        return None;
    }
    // The offset comes from the RAW 33-bit TS clock; libavformat may
    // unwrap past 2^33 on very long streams → compare modulo the wrap.
    let pts_ms = (pts * 1000.0).rem_euclid(TS_WRAP_MS as f64) as i64;
    let lat_ms = now_epoch_ms() - (pts_ms + off);
    let lat_ms = lat_ms.rem_euclid(TS_WRAP_MS);
    let lat_ms = if lat_ms > TS_WRAP_MS / 2 { lat_ms - TS_WRAP_MS } else { lat_ms };
    Some(lat_ms as f64 / 1000.0)
}

/// Seconds of media already downloaded AHEAD of `pts` (the media
/// time the player is at): live edge in media time minus `pts`. This
/// is what the player has in hand before it would stall, and what it
/// can skip to catch up with the broadcast. None without a known edge
/// (no DVR, not MPEG-TS) or when `pts` is on another timeline (an ad
/// splice): more than a minute away either way.
pub fn edge_ahead_of(pts: f64) -> Option<f64> {
    if !ACTIVE.load(Ordering::Relaxed) || !pts.is_finite() {
        return None;
    }
    let edge = EDGE.lock().unwrap().pts_ms;
    if edge == i64::MIN {
        return None;
    }
    let pts_ms = (pts * 1000.0).rem_euclid(TS_WRAP_MS as f64) as i64;
    let d = ts_diff_ms(edge, pts_ms);
    (d.abs() < 60_000).then_some(d as f64 / 1000.0)
}

/// 2^33 ticks of the 90 kHz MPEG-TS clock, in ms (~26.5 h).
const TS_WRAP_MS: i64 = (1i64 << 33) / 90;

fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Parses an #EXT-X-PROGRAM-DATE-TIME value (ISO 8601, e.g.
/// `2026-12-05T23:26:46.468Z` or `...+01:00`) into Unix epoch ms.
fn parse_pdt_ms(v: &str) -> Option<i64> {
    let v = v.trim();
    let num = |s: &str| -> Option<i64> { s.parse::<i64>().ok() };
    let (date, rest) = v.split_once(['T', ' '])?;
    let mut d = date.splitn(3, '-');
    let (y, mo, da) = (num(d.next()?)?, num(d.next()?)?, num(d.next()?)?);
    // Time part up to the zone designator.
    let zpos = rest.find(['Z', 'z', '+', '-']).unwrap_or(rest.len());
    let (time, zone) = rest.split_at(zpos);
    let mut t = time.splitn(3, ':');
    let (h, mi) = (num(t.next()?)?, num(t.next()?)?);
    let sec_f: f64 = t.next().unwrap_or("0").parse().ok()?;
    let tz_ms = match zone.chars().next() {
        Some(c @ ('+' | '-')) => {
            let z = &zone[1..];
            let (zh, zm) = z.split_once(':').unwrap_or((z.get(..2)?, z.get(2..).unwrap_or("0")));
            let m = num(zh)? * 60 + num(zm).unwrap_or(0);
            if c == '+' { m * 60_000 } else { -m * 60_000 }
        }
        _ => 0,
    };
    // days_from_civil (Howard Hinnant): proleptic Gregorian → days
    // since 1970-01-01.
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + da - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let ms = ((days * 24 + h) * 60 + mi) * 60_000 + (sec_f * 1000.0).round() as i64;
    Some(ms - tz_ms)
}

/// First PTS (90 kHz ticks) of the first VIDEO PES in an MPEG-TS
/// buffer (falls back to any PES if there is no video stream id).
fn ts_first_pts(data: &[u8]) -> Option<i64> {
    let mut any: Option<i64> = None;
    for pkt in data.as_chunks::<188>().0.iter().take(4096) {
        if pkt[0] != 0x47 || pkt[1] & 0x40 == 0 {
            continue; // lost sync, or not a payload unit start
        }
        let afc = (pkt[3] >> 4) & 3;
        let mut off = 4usize;
        if afc == 2 || afc == 0 {
            continue; // no payload
        }
        if afc == 3 {
            off += 1 + pkt[4] as usize;
        }
        let p = pkt.get(off..)?;
        if p.len() < 14 || p[0] != 0 || p[1] != 0 || p[2] != 1 {
            continue; // PSI section, not a PES
        }
        let sid = p[3];
        if p[7] & 0x80 == 0 {
            continue; // no PTS
        }
        let pts = (i64::from(p[9] >> 1) & 7) << 30
            | i64::from(p[10]) << 22
            | i64::from(p[11] >> 1) << 15
            | i64::from(p[12]) << 7
            | i64::from(p[13] >> 1);
        if (0xE0..=0xEF).contains(&sid) {
            return Some(pts);
        }
        any.get_or_insert(pts);
    }
    any
}

/// Is what's playing RIGHT NOW an ad? (detection only: DATERANGE
/// twitch-stitched-ad / SCTE-35 CUE-OUT / ad EXTINF title — to know
/// one showed up and, down the road, act on it.)
pub fn ad_playing() -> bool {
    ACTIVE.load(Ordering::Relaxed) && AD_PLAYING.load(Ordering::Relaxed)
}

/// Total ad seconds received since DVR startup.
pub fn ad_total_s() -> f64 {
    AD_MS.load(Ordering::Relaxed) as f64 / 1000.0
}

struct Seg {
    /// GLOBAL sequence number (never reset when old ones are dropped).
    seq: u64,
    dur_ms: u64,
    /// End of the fragment in ms since DVR startup.
    end_ms: u64,
    /// #EXT-X-DISCONTINUITY before this fragment? (Twitch ads)
    disc_before: bool,
    /// Is this fragment an ad? (see detection in parse_media)
    is_ad: bool,
    /// Filled by the fragment's own fetch thread while it downloads.
    buf: Arc<SegBuf>,
}

/// One fragment's bytes, appended by its fetch thread AS THEY ARRIVE
/// and streamed to the demuxer from the first byte (see `handle_conn`)
/// — a prefetch fragment is playable while Twitch is still encoding
/// it. Stored as a list of shared chunks: each GET clones Arcs, never
/// the payload (several MB at 1080p60).
struct SegBuf {
    st: Mutex<SegData>,
    cv: Condvar,
    /// First video PTS (90 kHz) once parsed; i64::MIN = not yet.
    first_pts: AtomicI64,
}

#[derive(Default)]
struct SegData {
    chunks: Vec<Arc<[u8]>>,
    len: usize,
    done: bool,
}

impl SegBuf {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            st: Mutex::new(SegData::default()),
            cv: Condvar::new(),
            first_pts: AtomicI64::new(i64::MIN),
        })
    }
    #[cfg(test)]
    fn complete(data: Vec<u8>) -> Arc<Self> {
        let b = Self::new();
        b.push(data);
        b.finish();
        b
    }
    fn push(&self, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        let mut st = self.st.lock().unwrap();
        st.len += data.len();
        st.chunks.push(Arc::from(data));
        self.cv.notify_all();
    }
    fn finish(&self) {
        self.st.lock().unwrap().done = true;
        self.cv.notify_all();
    }
    fn len(&self) -> usize {
        self.st.lock().unwrap().len
    }
    fn is_done(&self) -> bool {
        self.st.lock().unwrap().done
    }
    /// Chunks from index `from` on, waiting up to `timeout` for new
    /// ones while the download is still running. Returns them plus
    /// "download finished".
    fn wait_from(&self, from: usize, timeout: Duration) -> (Vec<Arc<[u8]>>, bool) {
        let mut st = self.st.lock().unwrap();
        if st.chunks.len() <= from && !st.done {
            st = self.cv.wait_timeout(st, timeout).unwrap().0;
        }
        (st.chunks.get(from..).unwrap_or(&[]).to_vec(), st.done)
    }
}

struct Store {
    segs: VecDeque<Seg>,
    /// fMP4 init fragment (#EXT-X-MAP), served at /init.
    init: Option<Arc<[u8]>>,
    target_dur: u32,
    /// The source ended (ENDLIST or dead) → so does our playlist.
    ended: bool,
    /// Bytes of FINISHED fragments (for the memory cap).
    bytes: usize,
}

impl Store {
    /// Fragments the local playlist lists: every fragment being
    /// fetched, INCLUDING ones still waiting for their first byte.
    /// Listing a fragment only once bytes arrived cost a stall of
    /// ~0.13 s at every boundary near the edge (the demuxer reloads the
    /// playlist every ~0.5 s, so it learned of the next fragment late);
    /// listed early, its GET simply blocks in `stream_seg` until the
    /// data starts flowing. A fetch that fails is removed and its GET
    /// answered 404 (the demuxer skips it).
    fn listed(&self) -> impl Iterator<Item = &Seg> {
        self.segs.iter()
    }
}

/// If `url` is a live HLS MEDIA playlist (no ENDLIST), starts the DVR
/// and returns the local URL to use instead. VOD, master or error →
/// None (the original URL plays as-is).
pub fn start_if_live(url: &str) -> Option<String> {
    if !crate::hls::is_hls_url(url) {
        return None;
    }
    let text = crate::hls::http_get(url, 1024 * 1024).ok()?;
    if !text.contains("#EXTM3U") || text.contains("#EXT-X-ENDLIST") {
        return None; // VOD (or not HLS): the demuxer already nails it
    }
    if text.contains("#EXT-X-STREAM-INF") {
        return None; // master: pick_variant comes first, then here
    }
    match start(url.to_string(), text) {
        Ok(local) => {
            eprintln!("live HLS: local DVR active ({local})");
            Some(local)
        }
        Err(e) => {
            eprintln!("local DVR unavailable ({e}); playing directly");
            None
        }
    }
}

fn start(url: String, first_playlist: String) -> Result<String> {
    {
        let list = crate::hls::variants();
        let mut v = VARIANTS.lock().unwrap();
        v.cur = list.iter().position(|x| x.url == url).unwrap_or(0);
        v.list = if list.iter().any(|x| x.url == url) { list } else { Vec::new() };
    }
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    let store = Arc::new(Mutex::new(Store {
        segs: VecDeque::new(),
        init: None,
        target_dur: 6,
        ended: false,
        bytes: 0,
    }));
    let cap_bytes = std::env::var("RTV_DVR_MB")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(512)
        .saturating_mul(1024 * 1024);

    // ── downloader thread ──────────────────────────────────────────
    {
        let store = Arc::clone(&store);
        std::thread::Builder::new()
            .name("hlsdvr-dl".into())
            .spawn(move || downloader(url, first_playlist, store, cap_bytes))
            .map_err(|e| anyhow!("spawn dl: {e}"))?;
    }
    // ── server thread ──────────────────────────────────────────────
    {
        let store = Arc::clone(&store);
        std::thread::Builder::new()
            .name("hlsdvr-srv".into())
            .spawn(move || {
                for conn in listener.incoming().flatten() {
                    let store = Arc::clone(&store);
                    let _ = std::thread::Builder::new()
                        .name("hlsdvr-conn".into())
                        .spawn(move || handle_conn(conn, store));
                }
            })
            .map_err(|e| anyhow!("spawn srv: {e}"))?;
    }
    // Wait for the first fragment: if the demuxer opens an empty
    // playlist it finds no streams and aborts. Generous timeout; if
    // nothing arrives, falling back to direct playback beats failing.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    loop {
        {
            let st = store.lock().unwrap();
            let have = st.segs.front().is_some_and(|s| s.buf.len() > 0);
            if have || st.ended {
                if !have {
                    return Err(anyhow!("source ended with no fragments"));
                }
                break;
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(anyhow!("no fragments after 12s"));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    ACTIVE.store(true, Ordering::Relaxed);
    let local = format!("http://127.0.0.1:{port}/live.m3u8");
    let _ = LOCAL_URL.set(local.clone());
    Ok(local)
}

/// SOURCE playlist entry awaiting download.
struct RemoteSeg {
    seq: u64,
    dur_ms: u64,
    disc_before: bool,
    is_ad: bool,
    /// #EXT-X-TWITCH-PREFETCH segment: the advanced edge Twitch
    /// publishes before the official EXTINF. If its download fails
    /// (still being uploaded to the CDN) it is NOT skipped: it'll
    /// arrive as official later.
    prefetch: bool,
    /// Wall time (epoch ms) of the fragment's start per
    /// #EXT-X-PROGRAM-DATE-TIME (extrapolated for prefetches).
    pdt_ms: Option<i64>,
    url: String,
}

/// Parses a MEDIA playlist: fragments with global sequence, MAP and
/// target duration. (Master playlists are hls.rs's business.)
fn parse_media(text: &str, base: &str) -> (Vec<RemoteSeg>, Option<String>, u32, bool) {
    let mut segs = Vec::new();
    let mut map_url = None;
    let mut target = 6u32;
    let mut seq = 0u64;
    let mut dur_ms = 0u64;
    let mut disc = false;
    let mut ended = false;
    // AD detection (of any kind). Two mechanisms:
    //  * in_ad_range: a RANGE tag opened an ad break
    //    (#EXT-X-DATERANGE with the twitch-stitched-ad class, or
    //    SCTE-35 #EXT-X-CUE-OUT) — every fragment until the close
    //    (CUE-IN / DATERANGE whose END-DATE already passed) is an ad.
    //  * next_is_ad: PER-FRAGMENT signal — the EXTINF title Twitch
    //    puts on ad fragments ("Amazon|123..."; normal content says
    //    "live"). Only marks the very next fragment.
    let mut in_ad_range = false;
    let mut next_is_ad = false;
    let mut next_is_live = false;
    // Advanced edge: #EXT-X-TWITCH-PREFETCH URLs (fast_bread). They
    // continue the sequence after the last official fragment; their
    // duration isn't declared → estimated from the last EXTINF.
    let mut prefetch_urls: Vec<String> = Vec::new();
    let mut last_dur_ms = 2000u64;
    // #EXT-X-PROGRAM-DATE-TIME for the next fragment; once a PDT has
    // been seen, later fragments without one extrapolate from it.
    let mut next_pdt: Option<i64> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("#EXT-X-PROGRAM-DATE-TIME:") {
            next_pdt = parse_pdt_ms(v);
        } else if let Some(v) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            seq = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target = v.trim().parse().unwrap_or(6);
        } else if let Some(v) = line.strip_prefix("#EXTINF:") {
            let mut it = v.splitn(2, ',');
            let d: f64 = it.next().unwrap_or("0").trim().parse().unwrap_or(0.0);
            dur_ms = (d * 1000.0).round() as u64;
            if dur_ms > 0 {
                last_dur_ms = dur_ms;
            }
            // EXTINF title: Twitch tags ad fragments with the provider
            // ("Amazon|...") and real content as "live". Any title
            // starting with a known provider or containing "-ad-"
            // counts as an ad.
            let title = it.next().unwrap_or("").trim();
            if title == "live" {
                next_is_live = true;
            } else if !title.is_empty() {
                let t = title.to_ascii_lowercase();
                if t.starts_with("amazon") || t.contains("stitched-ad") || t.contains("commercial") {
                    next_is_ad = true;
                }
            }
        } else if line == "#EXT-X-DISCONTINUITY" {
            disc = true;
        } else if let Some(v) = line.strip_prefix("#EXT-X-DATERANGE:") {
            // Twitch stitched ads: CLASS="twitch-stitched-ad". The
            // range spans from this point for its duration; as a
            // robust approximation, open ad mode until "live" content
            // or a CUE-IN shows up.
            if v.contains("twitch-stitched-ad") || v.to_ascii_lowercase().contains("class=\"ad") {
                in_ad_range = true;
            }
        } else if line.starts_with("#EXT-X-CUE-OUT") {
            // SCTE-35: start (or continuation) of an ad break.
            in_ad_range = true;
        } else if line.starts_with("#EXT-X-CUE-IN") {
            in_ad_range = false;
        } else if let Some(v) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(u) = crate::hls::attr_value(v, "URI") {
                map_url = Some(crate::hls::join_url(base, u));
            }
        } else if line == "#EXT-X-ENDLIST" {
            ended = true;
        } else if let Some(u) = line.strip_prefix("#EXT-X-TWITCH-PREFETCH:") {
            let u = u.trim();
            if !u.is_empty() {
                prefetch_urls.push(crate::hls::join_url(base, u));
            }
        } else if !line.is_empty() && !line.starts_with('#') {
            // A fragment titled "live" CLOSES range-based ad mode:
            // Twitch's DATERANGEs don't always emit an explicit close
            // visible within the playlist window, but real content
            // comes back tagged "live".
            if next_is_live {
                in_ad_range = false;
            }
            let is_ad = (in_ad_range || next_is_ad) && !next_is_live;
            segs.push(RemoteSeg {
                seq,
                dur_ms: dur_ms.max(1),
                disc_before: disc,
                is_ad,
                prefetch: false,
                pdt_ms: next_pdt,
                url: crate::hls::join_url(base, line),
            });
            next_pdt = next_pdt.map(|p| p + dur_ms.max(1) as i64);
            seq += 1;
            dur_ms = 0;
            disc = false;
            next_is_ad = false;
            next_is_live = false;
        }
    }
    // Materialize the prefetches as fragments that CONTINUE the
    // sequence. Key during ADS: the DVR keeps pulling the stream's
    // advanced edge so that when the ad ends there's already content
    // downloaded and the return to live has no stutters.
    for u in prefetch_urls {
        segs.push(RemoteSeg {
            seq,
            dur_ms: last_dur_ms,
            disc_before: false,
            is_ad: in_ad_range,
            prefetch: true,
            pdt_ms: next_pdt,
            url: u,
        });
        next_pdt = next_pdt.map(|p| p + last_dur_ms as i64);
        seq += 1;
    }
    (segs, map_url, target, ended)
}

/// Fetches running at once. Twitch lists ~2 prefetches past the last
/// official fragment, each request blocking until encoding reaches it;
/// a few slots keep one slow or not-yet-published fragment from
/// holding up the next one or the playlist refresh.
const MAX_INFLIGHT: usize = 6;

fn downloader(mut url: String, first: String, store: Arc<Mutex<Store>>, cap: usize) {
    let mut start_seq: Option<u64> = None; // first fragment not pinned yet
    let mut fails = 0u32;
    let mut playlist = Some(first);
    let inflight = Arc::new(AtomicUsize::new(0));
    // Official fragments whose download failed (expired on the CDN):
    // never retried.
    let mut dead: std::collections::HashSet<u64> = std::collections::HashSet::new();
    loop {
        // Quality switch requested: from now on fragments come from the
        // new variant's playlist (aligned sequence numbers).
        {
            let mut v = VARIANTS.lock().unwrap();
            if let Some(r) = v.req.take() {
                if r != v.cur {
                    if let Some(x) = v.list.get(r) {
                        if std::env::var_os("RTV_DVR_DEBUG").is_some() {
                            let last = store.lock().unwrap().segs.back().map(|s| s.seq);
                            eprintln!("[dvr] variant -> {} after seq {last:?}", x.label);
                        }
                        url = x.url.clone();
                        v.cur = r;
                        playlist = None;
                        SLOW_FRAGS.store(0, Ordering::Relaxed);
                    }
                }
            }
        }
        let text = match playlist.take() {
            Some(t) => t,
            None => match crate::hls::http_get(&url, 1024 * 1024) {
                Ok(t) => {
                    fails = 0;
                    t
                }
                Err(_) => {
                    fails += 1;
                    if fails > 20 {
                        store.lock().unwrap().ended = true;
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(1000));
                    continue;
                }
            },
        };
        let (remote, map_url, target, src_ended) = parse_media(&text, &url);
        {
            let mut st = store.lock().unwrap();
            st.target_dur = target;
            if st.init.is_none() {
                if let Some(mu) = &map_url {
                    st.init = crate::hls::http_get_bytes(mu, 16 * 1024 * 1024).ok().map(Arc::from);
                }
            }
        }
        // First pass: pick where playback starts — the DVR retains
        // FROM here and the demuxer starts at our first fragment
        // (live_start_index=0 for the local playlist). The usual
        // "3 fragments behind the edge" put rtv ~8.7 s behind the
        // broadcaster on Twitch (measured with PROGRAM-DATE-TIME, see
        // `latency_at`). Starting at the LAST official fragment gets
        // the first picture fast (it's complete on the CDN) while the
        // prefetches stream in behind it; the player's live catch-up
        // trims what's left. RTV_LIVE_START_SEGS=N starts N fragments
        // back (more latency, more headroom on bad networks).
        // Prefetches don't count as the edge here: the probe would
        // have to wait for them to be encoded.
        if start_seq.is_none() {
            let official: Vec<u64> =
                remote.iter().filter(|r| !r.prefetch).map(|r| r.seq).collect();
            let n = official.len();
            let back = std::env::var("RTV_LIVE_START_SEGS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1)
                .max(1);
            start_seq = Some(*official.get(n.saturating_sub(back)).unwrap_or(&0));
            if std::env::var_os("RTV_DVR_DEBUG").is_some() {
                let pf = remote.iter().filter(|r| r.prefetch).count();
                eprintln!("[dvr] official={n} prefetch={pf} start_back={back}");
            }
        }
        let from = start_seq.unwrap_or(0);
        {
            let mut st = store.lock().unwrap();
            // Fragments below the oldest one kept (memory cap) are gone.
            let floor = st.segs.front().map(|s| s.seq).unwrap_or(from).max(from);
            dead.retain(|&q| q >= floor);
            for rs in remote.iter().filter(|r| r.seq >= floor) {
                // Already fetched or being fetched (a prefetch shows up
                // again as official with the same sequence number):
                // an official PDT now pins the PTS → wall-clock mapping
                // (prefetch PDTs are extrapolated).
                if let Some(seg) = st.segs.iter().find(|s| s.seq == rs.seq) {
                    let p = seg.buf.first_pts.load(Ordering::Relaxed);
                    if let (false, false, Some(pdt), true) =
                        (rs.prefetch, rs.is_ad, rs.pdt_ms, p != i64::MIN)
                    {
                        PTS_EPOCH_OFFSET_MS.store(pdt - p / 90, Ordering::Relaxed);
                    }
                    continue;
                }
                if dead.contains(&rs.seq) {
                    continue;
                }
                if inflight.load(Ordering::Relaxed) >= MAX_INFLIGHT {
                    break;
                }
                // Keep `segs` sorted by sequence (a failed prefetch is
                // removed and comes back later as official).
                let pos = st.segs.iter().position(|s| s.seq > rs.seq).unwrap_or(st.segs.len());
                let prev_end = if pos > 0 { st.segs[pos - 1].end_ms } else { 0 };
                let buf = SegBuf::new();
                st.segs.insert(
                    pos,
                    Seg {
                        seq: rs.seq,
                        dur_ms: rs.dur_ms,
                        end_ms: prev_end + rs.dur_ms,
                        disc_before: rs.disc_before,
                        is_ad: rs.is_ad,
                        buf: Arc::clone(&buf),
                    },
                );
                inflight.fetch_add(1, Ordering::Relaxed);
                let job = FetchJob {
                    seq: rs.seq,
                    url: rs.url.clone(),
                    dur_ms: rs.dur_ms,
                    is_ad: rs.is_ad,
                    prefetch: rs.prefetch,
                    pdt_ms: rs.pdt_ms,
                };
                let (store2, inflight2) = (Arc::clone(&store), Arc::clone(&inflight));
                let spawned = std::thread::Builder::new()
                    .name("hlsdvr-fetch".into())
                    .spawn(move || {
                        let ok = fetch(&job, &buf, &store2, cap);
                        inflight2.fetch_sub(1, Ordering::Relaxed);
                        ok
                    });
                if spawned.is_err() {
                    inflight.fetch_sub(1, Ordering::Relaxed);
                    st.segs.retain(|s| s.seq != rs.seq);
                    break;
                }
            }
        }
        {
            let mut st = store.lock().unwrap();
            dead.extend(std::mem::take(&mut *DEAD_SEQS.lock().unwrap()));
            if src_ended {
                st.ended = true;
            }
        }
        if src_ended {
            return;
        }
        // Twitch publishes every ~2 s and lists 2 prefetches ahead, so
        // ~0.7 s polling has every fragment in flight well before it
        // is needed. During an AD we poll faster (400 ms) to latch onto
        // the first live fragment as soon as Twitch publishes it.
        let in_ad = remote.last().map(|r| r.is_ad).unwrap_or(false);
        let poll_ms = if in_ad { 400 } else { 700 };
        std::thread::sleep(Duration::from_millis(poll_ms));
    }
}

/// Official fragments whose fetch failed with no data, reported by
/// fetch threads to the playlist loop.
static DEAD_SEQS: Mutex<Vec<u64>> = Mutex::new(Vec::new());

struct FetchJob {
    seq: u64,
    url: String,
    dur_ms: u64,
    is_ad: bool,
    prefetch: bool,
    pdt_ms: Option<i64>,
}

/// Downloads one fragment into `buf`, publishing bytes as they arrive
/// (every ≥16 KB). Returns false if nothing at all came in — the entry
/// is then dropped from the store (a prefetch that isn't on the CDN
/// yet comes back as official on a later reload).
fn fetch(job: &FetchJob, buf: &Arc<SegBuf>, store: &Arc<Mutex<Store>>, cap: usize) -> bool {
    let mut pending: Vec<u8> = Vec::with_capacity(64 * 1024);
    // Start of the payload, until its first PTS is found.
    let mut head: Option<Vec<u8>> = (!job.is_ad).then(Vec::new);
    let mut first_byte: Option<Instant> = None;
    let mut got = 0usize;
    let req_start = Instant::now();
    let res = crate::hls::http_stream(&job.url, 64 * 1024 * 1024, |chunk| {
        got += chunk.len();
        let fb = *first_byte.get_or_insert_with(Instant::now);
        pending.extend_from_slice(chunk);
        if pending.len() >= 16 * 1024 {
            buf.push(std::mem::replace(&mut pending, Vec::with_capacity(64 * 1024)));
        }
        if let Some(h) = head.as_mut() {
            h.extend_from_slice(chunk);
            if let Some(p) = ts_first_pts(h) {
                buf.first_pts.store(p, Ordering::Relaxed);
                note_start(job.seq, p / 90, fb);
                // PTS → wall clock for `latency_at`: an official PDT
                // wins; an extrapolated (prefetch) one only fills in.
                if let Some(pdt) = job.pdt_ms {
                    if !job.prefetch
                        || PTS_EPOCH_OFFSET_MS.load(Ordering::Relaxed) == i64::MIN
                    {
                        PTS_EPOCH_OFFSET_MS.store(pdt - p / 90, Ordering::Relaxed);
                    }
                }
                head = None;
            } else if h.len() > 512 * 1024 {
                head = None; // not MPEG-TS (fMP4): no media-time edge
            }
        }
        let p = buf.first_pts.load(Ordering::Relaxed);
        if p != i64::MIN {
            let el = (fb.elapsed().as_millis() as u64).min(job.dur_ms);
            update_edge(job.seq, p / 90 + el as i64);
        }
        true
    });
    buf.push(pending);
    let ok = got > 0;
    let mut st = store.lock().unwrap();
    if !ok {
        st.segs.retain(|s| s.seq != job.seq);
        if !job.prefetch {
            DEAD_SEQS.lock().unwrap().push(job.seq);
        }
        drop(st);
        buf.finish();
        return false;
    }
    // A mid-body error keeps what arrived (truncated TS is fine).
    let p = buf.first_pts.load(Ordering::Relaxed);
    if p != i64::MIN {
        update_edge(job.seq, p / 90 + job.dur_ms as i64);
    }
    if job.is_ad {
        AD_MS.fetch_add(job.dur_ms, Ordering::Relaxed);
    }
    if res.is_ok() {
        let from = if job.prefetch { first_byte.unwrap_or(req_start) } else { req_start };
        note_fetch_speed(job.dur_ms, from.elapsed(), job.prefetch);
    }
    st.bytes += got;
    if let Some(seg) = st.segs.iter().find(|s| s.seq == job.seq) {
        EDGE_MS.fetch_max(seg.end_ms, Ordering::Relaxed);
    }
    buf.finish();
    // Memory cap: drop the oldest FINISHED ones.
    while st.bytes > cap && st.segs.len() > 4 && st.segs.front().is_some_and(|s| s.buf.is_done()) {
        if let Some(old) = st.segs.pop_front() {
            st.bytes = st.bytes.saturating_sub(old.buf.len());
        }
    }
    true
}

fn handle_conn(mut conn: TcpStream, store: Arc<Mutex<Store>>) {
    let _ = conn.set_read_timeout(Some(std::time::Duration::from_secs(5)));
    let mut buf = [0u8; 2048];
    let mut req = Vec::new();
    // Read until end of headers (the demuxer sends small GETs).
    loop {
        match conn.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") || req.len() > 16 * 1024 {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let line = String::from_utf8_lossy(&req);
    let path = line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split(['?', '#'])
        .next()
        .unwrap_or("/")
        .to_string();

    if path == "/live.m3u8" {
        let body = build_playlist(&store);
        let _ = write_resp(&mut conn, "application/vnd.apple.mpegurl", body.as_bytes());
    } else if path == "/init" {
        let data = store.lock().unwrap().init.clone().unwrap_or_else(|| Arc::from(Vec::new()));
        let _ = write_resp(&mut conn, "video/mp4", &data);
    } else if let Some(nstr) = path.strip_prefix("/seg/") {
        let n: u64 = nstr.trim_end_matches(".ts").parse().unwrap_or(u64::MAX);
        let found = {
            let st = store.lock().unwrap();
            // fMP4 stream (has an init section) → its fragments are
            // MP4 too; otherwise MPEG-TS.
            let ctype = if st.init.is_some() { "video/mp4" } else { "video/mp2t" };
            st.segs
                .iter()
                .find(|s| s.seq == n)
                .map(|s| (Arc::clone(&s.buf), s.end_ms, s.is_ad, ctype))
        };
        match found {
            Some((buf, end_ms, is_ad, ctype)) => {
                // Playback position ≈ the last fragment served.
                SERVED_MS.store(end_ms, Ordering::Relaxed);
                // Ad detection: what the demuxer is consuming NOW is
                // (or isn't) an ad — the player shows it in the HUD
                // and could act on it in the future (mute, visual
                // skip…).
                AD_PLAYING.store(is_ad, Ordering::Relaxed);
                let _ = stream_seg(&mut conn, ctype, &buf);
            }
            None => {
                let _ = conn.write_all(
                    b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                );
            }
        }
    } else {
        let _ = conn.write_all(
            b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
    }
}

/// Serves a fragment, streaming it while it is still downloading. A
/// finished fragment goes out with Content-Length; an unfinished one
/// without it (body ends when we close — `Connection: close`), each
/// chunk written as soon as the fetch thread appends it.
fn stream_seg(conn: &mut TcpStream, ctype: &str, buf: &SegBuf) -> std::io::Result<()> {
    // Listed before its first byte (see Store::listed): wait for data,
    // or 404 if the fetch failed / nothing came within 10 s.
    let (first, _) = buf.wait_from(0, Duration::from_secs(10));
    if first.is_empty() {
        return conn.write_all(
            b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
    }
    let head = if buf.is_done() {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            buf.len()
        )
    } else {
        format!("HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nConnection: close\r\n\r\n")
    };
    conn.write_all(head.as_bytes())?;
    let mut idx = 0usize;
    loop {
        let (chunks, done) = buf.wait_from(idx, Duration::from_secs(10));
        if chunks.is_empty() {
            if done {
                break;
            }
            // 10 s without a byte on a running fetch: give up (the
            // demuxer retries / moves on) rather than hang forever.
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        idx += chunks.len();
        for c in &chunks {
            conn.write_all(c)?;
        }
        conn.flush()?;
    }
    Ok(())
}

fn build_playlist(store: &Arc<Mutex<Store>>) -> String {
    let st = store.lock().unwrap();
    let mut out = String::with_capacity(64 + st.segs.len() * 40);
    out.push_str("#EXTM3U\n#EXT-X-VERSION:3\n");
    // TARGETDURATION drives how often the hls demuxer re-polls once
    // it has consumed every listed fragment: it waits target/2 between
    // reloads that bring nothing new. Echoing the source's value
    // (Twitch: 6) meant 3 s naps at the live edge — a stall of up to
    // 3 s whenever a reload landed just before the next fragment.
    // This playlist only feeds our own demuxer over loopback, so poll
    // fast: 1 → 0.5 s naps. (`target_dur` is kept for reference.)
    let _ = st.target_dur;
    out.push_str("#EXT-X-TARGETDURATION:1\n");
    // PLAYLIST-TYPE:EVENT: "append-only at the end" — the demuxer
    // knows it can seek within what's already listed. MEDIA-SEQUENCE
    // only advances when the memory cap dropped old fragments.
    out.push_str("#EXT-X-PLAYLIST-TYPE:EVENT\n");
    let first = st.listed().next().map(|s| s.seq).unwrap_or(0);
    out.push_str(&format!("#EXT-X-MEDIA-SEQUENCE:{first}\n"));
    if st.init.is_some() {
        out.push_str("#EXT-X-MAP:URI=\"/init\"\n");
    }
    for s in st.listed() {
        if s.disc_before {
            out.push_str("#EXT-X-DISCONTINUITY\n");
        }
        out.push_str(&format!(
            "#EXTINF:{:.3},\n/seg/{}\n",
            s.dur_ms as f64 / 1000.0,
            s.seq
        ));
    }
    if st.ended {
        out.push_str("#EXT-X-ENDLIST\n");
    }
    out
}

fn write_resp(conn: &mut TcpStream, ctype: &str, body: &[u8]) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    conn.write_all(head.as_bytes())?;
    conn.write_all(body)?;
    conn.flush()
}

// ---------------------------------------------------------------- test --

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n\
#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:2.000,live\nseg100.ts\n#EXTINF:2.000,live\n\
seg101.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2.002,Amazon\nad0.ts\n";

    #[test]
    fn parses_media_playlist() {
        let (segs, map, target, ended) = parse_media(SAMPLE, "https://cdn.x/v1/pl.m3u8");
        assert_eq!(target, 6);
        assert!(!ended);
        assert!(map.is_none());
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].seq, 100);
        assert_eq!(segs[0].dur_ms, 2000);
        assert_eq!(segs[0].url, "https://cdn.x/v1/seg100.ts");
        assert!(!segs[1].disc_before);
        assert!(segs[2].disc_before); // the ad comes after DISCONTINUITY
        assert_eq!(segs[2].seq, 102);
        // Ad detection: EXTINF title "Amazon" -> is_ad; "live" doesn't.
        assert!(!segs[0].is_ad);
        assert!(!segs[1].is_ad);
        assert!(segs[2].is_ad);
    }

    #[test]
    fn detects_scte35_and_daterange_ads() {
        // SCTE-35: CUE-OUT opens the break, CUE-IN closes it.
        let pl = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2.0,\na.ts\n\
#EXT-X-CUE-OUT:30\n#EXTINF:2.0,\nb.ts\n#EXTINF:2.0,\nc.ts\n\
#EXT-X-CUE-IN\n#EXTINF:2.0,\nd.ts\n";
        let (segs, _, _, _) = parse_media(pl, "https://x/p.m3u8");
        assert_eq!(segs.iter().map(|s| s.is_ad).collect::<Vec<_>>(), vec![false, true, true, false]);
        // DATERANGE twitch-stitched-ad: opens ad mode.
        let pl2 = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:2.0,live\na.ts\n\
#EXT-X-DATERANGE:ID=\"stitched-ad-123\",CLASS=\"twitch-stitched-ad\",START-DATE=\"2026\"\n\
#EXT-X-DISCONTINUITY\n#EXTINF:2.0,Amazon|x\nad1.ts\n#EXTINF:2.0,Amazon|x\nad2.ts\n";
        let (segs2, _, _, _) = parse_media(pl2, "https://x/p.m3u8");
        assert_eq!(segs2.iter().map(|s| s.is_ad).collect::<Vec<_>>(), vec![false, true, true]);
        // "live" content coming back CLOSES the DATERANGE ad mode.
        let pl3 = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:1\n\
#EXT-X-DATERANGE:CLASS=\"twitch-stitched-ad\"\n\
#EXTINF:2.0,Amazon|x\nad1.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2.0,live\nc.ts\n#EXTINF:2.0,live\nd.ts\n";
        let (segs3, _, _, _) = parse_media(pl3, "https://x/p.m3u8");
        assert_eq!(segs3.iter().map(|s| s.is_ad).collect::<Vec<_>>(), vec![true, false, false]);
    }

    #[test]
    fn prefetch_continues_the_sequence() {
        // fast_bread: TWITCH-PREFETCH entries continue the sequence
        // after the last official one, duration estimated from the
        // last EXTINF.
        let pl = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:2.000,live\na.ts\n\
#EXTINF:2.500,live\nb.ts\n\
#EXT-X-TWITCH-PREFETCH:https://cdn.x/pre1.ts\n\
#EXT-X-TWITCH-PREFETCH:https://cdn.x/pre2.ts\n";
        let (segs, _, _, ended) = parse_media(pl, "https://cdn.x/pl.m3u8");
        assert!(!ended);
        assert_eq!(segs.len(), 4);
        assert!(!segs[1].prefetch);
        assert!(segs[2].prefetch && segs[3].prefetch);
        assert_eq!(segs[2].seq, 12);
        assert_eq!(segs[3].seq, 13);
        assert_eq!(segs[2].dur_ms, 2500); // estimated = last EXTINF
        assert_eq!(segs[2].url, "https://cdn.x/pre1.ts");
        // During an open ad (CUE-OUT with no close) the prefetch
        // inherits the range state.
        let pl2 = "#EXTM3U\n#EXT-X-CUE-OUT:30\n#EXTINF:2.0,\nad.ts\n\
#EXT-X-TWITCH-PREFETCH:https://cdn.x/p.ts\n";
        let (s2, _, _, _) = parse_media(pl2, "https://cdn.x/pl.m3u8");
        assert!(s2[0].is_ad && s2[1].is_ad && s2[1].prefetch);
    }

    #[test]
    fn detects_endlist_and_map() {
        let vod = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\na.m4s\n#EXT-X-ENDLIST\n";
        let (segs, map, _, ended) = parse_media(vod, "https://h.x/d/pl.m3u8");
        assert!(ended);
        assert_eq!(map.as_deref(), Some("https://h.x/d/init.mp4"));
        assert_eq!(segs.len(), 1);
    }

    #[test]
    fn local_playlist_is_correct() {
        let store = Arc::new(Mutex::new(Store {
            segs: VecDeque::from([
                Seg { seq: 5, dur_ms: 2000, end_ms: 2000, disc_before: false, is_ad: false, buf: SegBuf::complete(vec![1u8]) },
                Seg { seq: 6, dur_ms: 2002, end_ms: 4002, disc_before: true, is_ad: true, buf: SegBuf::complete(vec![2u8]) },
                // Still waiting for its first byte: listed too.
                Seg { seq: 7, dur_ms: 2000, end_ms: 6002, disc_before: false, is_ad: false, buf: SegBuf::new() },
            ]),
            init: None,
            target_dur: 6,
            ended: false,
            bytes: 2,
        }));
        let pl = build_playlist(&store);
        assert!(pl.contains("#EXT-X-MEDIA-SEQUENCE:5"));
        assert!(pl.contains("#EXT-X-PLAYLIST-TYPE:EVENT"));
        assert!(pl.contains("#EXTINF:2.000,\n/seg/5"));
        assert!(pl.contains("#EXT-X-DISCONTINUITY\n#EXTINF:2.002,\n/seg/6"));
        assert!(pl.contains("/seg/7"));
        assert!(!pl.contains("#EXT-X-ENDLIST"));
        store.lock().unwrap().segs.pop_back();
        store.lock().unwrap().ended = true;
        assert!(build_playlist(&store).contains("#EXT-X-ENDLIST"));
    }

    #[test]
    fn segbuf_streams_chunks_as_they_arrive() {
        let b = SegBuf::new();
        assert_eq!(b.wait_from(0, Duration::from_millis(1)), (vec![], false));
        b.push(vec![1, 2]);
        let (c, done) = b.wait_from(0, Duration::from_millis(1));
        assert_eq!((c.len(), done), (1, false));
        let b2 = Arc::clone(&b);
        let t = std::thread::spawn(move || b2.wait_from(1, Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(20));
        b.push(vec![3]);
        let (c, _) = t.join().unwrap();
        assert_eq!(&*c[0], &[3u8][..]);
        b.finish();
        assert_eq!(b.wait_from(2, Duration::from_secs(5)), (vec![], true));
        assert_eq!(b.len(), 3);
    }

    #[test]
    fn parses_program_date_time() {
        // 2026-12-05T23:26:46.468Z = 1796513206468 ms (cross-checked
        // with the X-SERVER-TIME Twitch puts next to it).
        assert_eq!(parse_pdt_ms("2026-12-05T23:26:46.468Z"), Some(1_796_513_206_468));
        assert_eq!(parse_pdt_ms("1970-01-01T00:00:00Z"), Some(0));
        // Offsets: the same instant written in another zone.
        assert_eq!(parse_pdt_ms("2026-12-06T00:26:46.468+01:00"), Some(1_796_513_206_468));
        assert_eq!(parse_pdt_ms("2026-12-05T22:26:46.468-0100"), Some(1_796_513_206_468));
        assert_eq!(parse_pdt_ms("garbage"), None);
    }

    #[test]
    fn pdt_propagates_to_fragments_and_prefetch() {
        let pl = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-PROGRAM-DATE-TIME:1970-01-01T00:00:10.000Z\n#EXTINF:2.000,live\na.ts\n\
#EXTINF:2.000,live\nb.ts\n#EXT-X-TWITCH-PREFETCH:c.ts\n";
        let (segs, _, _, _) = parse_media(pl, "https://h.x/p.m3u8");
        let pdts: Vec<_> = segs.iter().map(|s| s.pdt_ms).collect();
        // b has no tag of its own: extrapolated from a + 2 s; the
        // prefetch continues the sequence.
        assert_eq!(pdts, vec![Some(10_000), Some(12_000), Some(14_000)]);
    }

    #[test]
    fn finds_first_video_pts_in_ts() {
        // One TS packet: PUSI, PID 0x100, payload only, carrying a
        // video PES (stream id 0xE0) with PTS = 900000 (10 s).
        let pts: i64 = 900_000;
        let mut pkt = vec![0x47, 0x41, 0x00, 0x10];
        pkt.extend_from_slice(&[0, 0, 1, 0xE0, 0, 0, 0x80, 0x80, 5]);
        pkt.push(0x21 | (((pts >> 30) & 7) as u8) << 1);
        pkt.push((pts >> 22) as u8);
        pkt.push((((pts >> 15) & 0x7F) as u8) << 1 | 1);
        pkt.push((pts >> 7) as u8);
        pkt.push(((pts & 0x7F) as u8) << 1 | 1);
        pkt.resize(188, 0xFF);
        assert_eq!(ts_first_pts(&pkt), Some(pts));
        assert_eq!(ts_first_pts(&[0u8; 188]), None);
    }
}
