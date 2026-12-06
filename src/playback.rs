//! playback.rs — shared pieces of the playback pipeline.
//!
//! player.rs (terminal) and gui.rs (window) play with the same
//! discipline: ffplay-style clocks (FfClock/MasterClock), audio
//! driving the video, post-seek hold, audio landing on the first
//! frame, serial-based discard and late-frame drops. This module holds
//! the common part so there is a single source of truth:
//!
//!   * `wall_now_f64` / `fmt_time` — wall clock and time formatting.
//!   * `probe_tracks` — track inventory (with dual-input support).
//!   * `Pipeline` — opens the full pipeline: clocks, audio, master
//!     clock, video decoder and the startup gate.
//!   * `seek_window` — valid seek range (VOD or DVR window).
//!   * `plan_frame` — the ffplay-style sync arithmetic deciding
//!     whether the candidate frame shows now, gets dropped as late, or
//!     needs a wait. It's the heart of the sync; it used to live
//!     duplicated in player.rs and gui.rs, and every change had to be
//!     applied twice.
//!
//! What deliberately does NOT live here: the terminal presentation
//! loop (interleaved with the cell renderer, subtitles, HUD,
//! post-resize refinement and sync-log) and the GUI's eframe layer.
//! Each frontend keeps its own loop; both call into these pieces.

use crate::audio::{self, AudioHandle};
use crate::clock::{
    compute_target_delay, vp_duration, Clock, FfClock, MasterClock, AV_SYNC_THRESHOLD_MAX,
};
use crate::decoder::{self, DecoderHandle};
use crate::player::Config;
use crate::tracks::{self, TrackInfo};
use anyhow::Result;
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------
// Time
// ---------------------------------------------------------------

/// Monotonic wall time in seconds (based on `Instant::now` against a
/// per-process fixed origin). Equivalent to `av_gettime_relative()`.
pub fn wall_now_f64() -> f64 {
    use once_cell::sync::Lazy;
    static ORIGIN: Lazy<Instant> = Lazy::new(Instant::now);
    ORIGIN.elapsed().as_secs_f64()
}

/// h:mm:ss or m:ss; "--:--" when the time isn't finite (live stream
/// with no declared duration). Shared format for the terminal HUD and
/// the GUI.
pub fn fmt_time(t: f64) -> String {
    if !t.is_finite() || t < 0.0 {
        return "--:--".to_string();
    }
    let s = t as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

// ---------------------------------------------------------------
// Container tracks
// ---------------------------------------------------------------

/// Track inventory (audio + text subtitles), with dual-input support
/// (`--audio`): audio tracks live in the audio file/URL and subtitle
/// tracks in the video one; with a single input everything comes from
/// the same probe.
pub fn probe_tracks(cfg: &Config) -> (Vec<TrackInfo>, Vec<TrackInfo>) {
    match &cfg.audio_path {
        None => tracks::probe(&cfg.path),
        Some(ap) => {
            let (at, _) = tracks::probe(ap);
            let (_, st) = tracks::probe(&cfg.path);
            (at, st)
        }
    }
}

// ---------------------------------------------------------------
// Audio startup gate
// ---------------------------------------------------------------

/// Audio startup gate: starts closed (the sink emits silence without
/// consuming the ring or anchoring the clock) and opens when the first
/// video frame is shown, so picture and sound start together even when
/// the video open+probe takes a while (network URLs). Safety valve: if
/// no frame has arrived by `deadline` (broken video stream?), it opens
/// anyway so the player doesn't stay mute.
pub struct AudioGate {
    opened: bool,
    deadline: Instant,
}

impl AudioGate {
    pub fn new(valve_after: Duration) -> Self {
        Self { opened: false, deadline: Instant::now() + valve_after }
    }

    /// Open the gate (idempotent).
    pub fn open(&mut self, audio: &Option<AudioHandle>) {
        if !self.opened {
            self.opened = true;
            if let Some(a) = audio.as_ref() {
                a.open_gate();
            }
        }
    }

    /// Safety valve: open if the deadline passed and nobody opened it.
    pub fn tick(&mut self, audio: &Option<AudioHandle>) {
        if !self.opened && Instant::now() >= self.deadline {
            self.open(audio);
        }
    }
}

// ---------------------------------------------------------------
// Pipeline — shared opening (clocks + audio + master + decoder)
// ---------------------------------------------------------------

/// An opened playback pipeline: exactly the same steps and parameters
/// in terminal and GUI. Fields are public because each frontend weaves
/// its own loop around them.
pub struct Pipeline {
    pub dec: DecoderHandle,
    pub audio: Option<AudioHandle>,
    pub master: Arc<MasterClock>,
    pub vidclk: Arc<FfClock>,
    pub using_audio: bool,
    /// The container declares no duration (AV_NOPTS_VALUE / <=0):
    /// live stream (Twitch, live TV) → relative HUD + DVR window.
    pub is_live: bool,
    /// The stream's real 1/fps (falling back to 1/30 when the
    /// container doesn't declare it) — the "natural" duration between
    /// frames when PTS values are invalid.
    pub fallback_frame_dur: f64,
    /// Cap on the natural duration (ffplay uses 10 s for formats
    /// without AVFMT_TS_DISCONT): a larger PTS gap is treated as
    /// invalid.
    pub max_frame_dur: f64,
    pub gate: AudioGate,
}

impl Pipeline {
    /// Open the full pipeline. `audio_tracks` is the already-probed
    /// inventory (see `probe_tracks`; probing happens outside because
    /// the terminal needs the subtitle tracks before it can compute
    /// the decoder dimensions). `dst_w`/`dst_h` are the decoder's
    /// initial dimensions (a hint — you can `resize` later).
    pub fn open(cfg: &Config, audio_tracks: &[TrackInfo], dst_w: u32, dst_h: u32) -> Result<Self> {
        // Independent audio/video clocks. Audio clock staleness: cpal
        // callbacks arrive every 25-100 ms; more than 250 ms without a
        // `set_pts` means the device is not consuming (PulseAudio
        // stall, underrun, audio stream EOF). The clock freezes and
        // `anchored()` flips to false → the video (the slave) waits
        // instead of running on in silence.
        let audclk = FfClock::new();
        audclk.set_staleness(0.25);
        let vidclk = FfClock::new();

        // Audio (optional). Initial track: --aid (1-based) / --alang,
        // falling back to FFmpeg's "best" pick when nothing matches.
        let audio_media = cfg.audio_path.as_ref().unwrap_or(&cfg.path);
        let start_audio_stream = tracks::select(audio_tracks, cfg.aid, cfg.alang.as_deref())
            .map(|pos| audio_tracks[pos].stream_index);
        let audio: Option<AudioHandle> = if cfg.no_audio
            || cfg.audio_backend == audio::BackendPref::NoAudio
        {
            None
        } else {
            match audio::spawn(audio_media, audclk.clone(), start_audio_stream, cfg.audio_backend)
            {
                Ok(h) if h.has_audio => {
                    // Only visible with --verbose (stderr goes to /dev/null otherwise).
                    eprintln!("[rtv-audio] output backend: {}", h.backend_name);
                    Some(h)
                }
                _ => None,
            }
        };
        let using_audio = audio.as_ref().map(|a| a.has_audio).unwrap_or(false);

        // MasterClock: picks audclk or vidclk as the master.
        let master: Arc<MasterClock> = if using_audio {
            MasterClock::with_audio(audclk, vidclk.clone())
        } else {
            MasterClock::video_only(vidclk.clone())
        };

        // Initial volume.
        if let Some(a) = audio.as_ref() {
            a.set_volume(100);
        }

        // Video decoder.
        let dec = decoder::spawn(&cfg.path, dst_w.max(2), dst_h.max(2), cfg.hw_pref)?;
        let is_live = !(dec.duration.is_finite() && dec.duration > 0.0);
        let fallback_frame_dur = if dec.fps > 1.0 { 1.0 / dec.fps } else { 1.0 / 30.0 };

        Ok(Self {
            dec,
            audio,
            master,
            vidclk,
            using_audio,
            is_live,
            fallback_frame_dur,
            max_frame_dur: 10.0,
            gate: AudioGate::new(Duration::from_secs(10)),
        })
    }
}

// ---------------------------------------------------------------
// Seek window
// ---------------------------------------------------------------

/// Valid seek range `[min_t, max_t]`.
///   * VOD: `[0, duration - 0.5]` (margin so we never land exactly on
///     EOF → frozen picture).
///   * Live: `[first received PTS, live edge]` — the DVR window rtv
///     has seen so far. Careful: before the first frame `max_live_pts`
///     is -inf; the window collapses to `[lo, lo]` rather than
///     producing min_t > max_t (which used to send the seek to 0.0
///     while real Twitch PTS values sit in the thousands of seconds).
pub fn seek_window(
    is_live: bool,
    live_start_pts: Option<f64>,
    max_live_pts: f64,
    duration: f64,
) -> (f64, f64) {
    if is_live {
        let lo = live_start_pts.unwrap_or(0.0);
        let mut hi = if max_live_pts.is_finite() { max_live_pts.max(lo) } else { lo };
        // With the local DVR the real edge is what has been DOWNLOADED,
        // not the last decoded frame (that one trails it by the whole
        // buffer: ~2-4 s on Twitch). Clamping → to the decoded max
        // meant repeated → never got closer to the broadcast and,
        // since a forward seek lands on the keyframe >= target, often
        // asked for a keyframe that wasn't downloaded yet (freeze until
        // the next fragment arrived). The upper bound is the newest
        // fragment start that keeps the live cushion in hand (see
        // hlsdvr::live_jump_point) — the same point the catch-up uses:
        // with 0.5 s, → to the edge froze ~0.5 s on every landing.
        if hi > lo {
            if let Some(safe) = crate::hlsdvr::live_jump_point(hi, live_cushion()) {
                hi = hi.max(safe);
            }
        }
        (lo, hi)
    } else {
        (0.0, (duration - 0.5).max(0.0))
    }
}

/// Live: a FORWARD seek that moves less than 0.5 s (→ pressed while
/// already at the edge: the window clamps the target to just past
/// `now`) is dropped. Executing it was worse than useless: a forward
/// seek lands on the NEXT keyframe, one fragment ahead, which isn't
/// there yet — measured ~1.9 s frozen per press before the demuxer
/// gave up and fell back to the previous keyframe.
///
/// Same for a target the window clamped to within 0.5 s of `now` in
/// either direction: a "forward" jump clamped just BELOW `now` turned
/// into a backward seek, landing on the previous keyframe (2 s back).
pub fn live_seek_is_noop(is_live: bool, now: f64, target: f64) -> bool {
    is_live && now.is_finite() && (target - now).abs() < 0.5
}

// ---------------------------------------------------------------
// LiveCatchup — keep live latency from piling up
// ---------------------------------------------------------------

/// Automatic "catch up with the broadcast" for live HLS (local DVR).
///
/// Every stall (network hiccup, a slow fragment, the post-seek hold)
/// pushes playback further behind the edge and nothing ever won that
/// time back: measured against #EXT-X-PROGRAM-DATE-TIME, a session
/// started at ~3.5 s and drifted to 5-6 s (the web player keeps
/// ~2-3 s).
///
/// Two mechanisms, both only while the player is "following live":
///   * SMOOTH: with at least `cushion + 1 s` downloaded ahead for 2 s,
///     play at 1.05x (audio time-stretched, same pitch — barely
///     noticeable) until the excess drops to 0.25 s. Wins back 3 s
///     per minute without a visible cut.
///   * JUMP: with a large lag (≥ `cushion + 6 s` for 4 s, e.g. after a
///     long stall) 1.05x would take minutes, so it jumps to the newest
///     fragment start that still leaves `cushion` seconds downloaded
///     after it (hlsdvr::live_jump_point; exact landing: each fragment
///     opens with a keyframe). 10 s cooldown.
///
/// "Following live" stops when the user seeks backward or pauses
/// (they chose to watch behind) and resumes when they seek to the
/// edge. A user speed above 1x is reset to 1x when the buffer runs
/// out (it would stall at the edge otherwise). `RTV_LIVE_CATCHUP=0`
/// disables it, `=jump` keeps only the jumps (threshold 1 s, the
/// pre-1.05x behaviour); `RTV_LIVE_CUSHION=s` sets the cushion.
pub struct LiveCatchup {
    enabled: bool,
    jump_only: bool,
    following: bool,
    cushion: f64,
    above_since: Option<Instant>,
    last_jump: Option<Instant>,
    boosting: bool,
    boost_since: Option<Instant>,
}

/// What the catch-up wants this iteration.
pub struct CatchupStep {
    /// Seek here (same path as a keypress).
    pub jump: Option<f64>,
    /// Speed to play at (the user's, or 1.05 while catching up).
    pub speed: f64,
    /// The user's speed (> 1x) ran out of buffer: reset it to 1x.
    pub user_speed_reset: bool,
}

/// Speed of the smooth catch-up.
pub const CATCHUP_SPEED: f64 = 1.05;

/// Default seconds left downloaded after the landing point. Fragments
/// stream in at encoding pace, so this is real headroom against a
/// slow network: measured on Twitch (2 s fragments) — see CLAUDE.md.
const LIVE_CUSHION_S: f64 = 2.0;

/// The live cushion in effect (`RTV_LIVE_CUSHION=s` overrides).
pub fn live_cushion() -> f64 {
    static C: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *C.get_or_init(|| {
        std::env::var("RTV_LIVE_CUSHION")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|c| c.is_finite() && *c >= 0.0)
            .unwrap_or(LIVE_CUSHION_S)
    })
}

impl LiveCatchup {
    pub fn new(is_live: bool) -> Self {
        let mode = std::env::var("RTV_LIVE_CATCHUP").unwrap_or_default();
        Self {
            enabled: is_live && mode != "0",
            jump_only: mode == "jump",
            following: true,
            cushion: live_cushion(),
            above_since: None,
            last_jump: None,
            boosting: false,
            boost_since: None,
        }
    }

    /// A seek (user or catch-up) from `now` to `target`, with `max_t`
    /// the window's upper bound at that moment.
    pub fn on_seek(&mut self, now: f64, target: f64, max_t: f64) {
        if target < now - 0.1 {
            self.following = false;
        } else if target >= max_t - 0.5 {
            self.following = true;
        }
        self.above_since = None;
        self.boost_since = None;
        self.boosting = false;
    }

    pub fn on_pause(&mut self) {
        self.following = false;
        self.above_since = None;
        self.boost_since = None;
        self.boosting = false;
    }

    /// Call once per loop iteration. `ready` = playing normally (not
    /// paused, master anchored, no seek landing pending);
    /// `user_speed` = the speed the user picked.
    pub fn poll(&mut self, now: f64, ready: bool, user_speed: f64) -> CatchupStep {
        let mut out = CatchupStep { jump: None, speed: user_speed, user_speed_reset: false };
        let ahead = if self.enabled && ready && !crate::hlsdvr::ad_playing() {
            crate::hlsdvr::edge_ahead_of(now)
        } else {
            None
        };
        let Some(ahead) = ahead else {
            self.above_since = None;
            self.boost_since = None;
            self.boosting = false;
            return out;
        };
        let excess = ahead - self.cushion;
        if user_speed > 1.0 + 1e-6 && excess < 0.25 {
            self.boosting = false;
            out.speed = 1.0;
            out.user_speed_reset = true;
            return out;
        }
        if !self.following {
            self.above_since = None;
            self.boost_since = None;
            self.boosting = false;
            return out;
        }
        // Large lag: jump.
        let jump_excess = if self.jump_only { 1.0 } else { 6.0 };
        if excess >= jump_excess {
            let since = *self.above_since.get_or_insert_with(Instant::now);
            let cooled =
                self.last_jump.map(|t| t.elapsed() > Duration::from_secs(10)).unwrap_or(true);
            if since.elapsed() >= Duration::from_secs(4) && cooled {
                if let Some(t) =
                    crate::hlsdvr::live_jump_point(now, self.cushion).filter(|t| t - now >= 0.5)
                {
                    self.above_since = None;
                    self.last_jump = Some(Instant::now());
                    self.boosting = false;
                    out.jump = Some(t);
                    return out;
                }
            }
        } else {
            self.above_since = None;
        }
        // Smooth catch-up (only at the user's 1x).
        if self.jump_only || (user_speed - 1.0).abs() > 1e-6 {
            self.boosting = false;
            self.boost_since = None;
            return out;
        }
        if self.boosting {
            if excess <= 0.25 {
                self.boosting = false;
            }
        } else if excess >= 1.0 {
            let since = *self.boost_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(2) {
                self.boosting = true;
                self.boost_since = None;
            }
        } else {
            self.boost_since = None;
        }
        if self.boosting {
            out.speed = CATCHUP_SPEED;
        }
        out
    }
}

// ---------------------------------------------------------------
// plan_frame — the ffplay-style sync arithmetic
// ---------------------------------------------------------------

/// Timing decision for the candidate frame.
pub enum FramePlan {
    /// Show right now. `frame_timer` stays advanced (the frame
    /// consumed its slot).
    Show,
    /// Clearly late relative to the master. `frame_timer` is rolled
    /// back (a drop doesn't consume a presentation slot — without this
    /// the post-seek catch-up pushed the timer seconds into the future
    /// and the player got stuck at one frame every 500 ms). The caller
    /// decides: a regular drop, or show it anyway (the terminal's
    /// post-resize refinement catch-up) re-anchoring `frame_timer` to
    /// wall time.
    Late,
    /// Not due yet: sleep `sleep_s` (capped at 0.5 s) until the
    /// presentation instant. `frame_timer` stays advanced: if the
    /// caller postpones the frame (wait interrupted by an event, or
    /// looping back in the GUI) it must roll back by subtracting
    /// `target_delay`; if the wait completes, show it and touch
    /// nothing.
    Wait { sleep_s: f64, target_delay: f64 },
}

/// ffplay-style sync — identical in terminal and GUI:
///   1. natural delay between the previous frame and the candidate
///      (`vp_duration`, with fallback and cap),
///   2. drift adjustment `vidclk - master` (`compute_target_delay`;
///      vidclk extrapolates the PTS of the frame currently on screen —
///      using the pending one added a systematic +1 frame offset),
///   3. `frame_timer += target_delay`, resyncing to wall time when it
///      fell more than `AV_SYNC_THRESHOLD_MAX` (100 ms) behind so we
///      don't drag a time debt around,
///   4. drop if the frame is late relative to the master,
///   5. wait if it isn't due yet.
pub fn plan_frame(
    frame_pts: f64,
    last_shown_pts: f64,
    frame_timer: &mut f64,
    fallback_frame_dur: f64,
    max_frame_dur: f64,
    vidclk: &FfClock,
    master: &MasterClock,
) -> FramePlan {
    // Playback speed: PTS gaps and clock drift are MEDIA seconds;
    // frame_timer runs on wall time → divide both by the speed.
    let speed = master.speed().clamp(0.1, 10.0);
    let natural_delay =
        vp_duration(last_shown_pts, frame_pts, fallback_frame_dur, max_frame_dur) / speed;
    let vid_now = vidclk.now();
    let master_now = master.now();
    let diff = if vid_now.is_finite() && master_now.is_finite() {
        (vid_now - master_now) / speed
    } else {
        0.0
    };
    let target_delay = compute_target_delay(natural_delay, diff);

    // Wall-clock instant at which we "want" to show this frame.
    *frame_timer += target_delay;
    let now_wall = wall_now_f64();
    if now_wall - *frame_timer > AV_SYNC_THRESHOLD_MAX {
        *frame_timer = now_wall;
    }

    // Late relative to the master? → Late (timer already rolled back).
    let master_diff = frame_pts - master.now();
    if master_diff.is_finite() && master_diff < -AV_SYNC_THRESHOLD_MAX {
        *frame_timer -= target_delay;
        return FramePlan::Late;
    }

    // Not due yet? → Wait (timer advanced; the caller rolls it back if
    // it postpones the frame).
    if *frame_timer > now_wall {
        let sleep_s = (*frame_timer - now_wall).min(0.5);
        if sleep_s > 0.0005 {
            return FramePlan::Wait { sleep_s, target_delay };
        }
    }

    FramePlan::Show
}

// ---------------------------------------------------------------
// Playback controls shared by both frontends: speed, A-B loop,
// resume position.
// ---------------------------------------------------------------

/// Speed steps for `[` / `]` (mpv-like granularity near 1.0).
pub const SPEED_STEPS: [f64; 10] = [0.5, 0.6, 0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];

/// Next speed step from `cur` in direction `dir` (+1 faster, -1 slower).
pub fn next_speed(cur: f64, dir: i32) -> f64 {
    if dir > 0 {
        SPEED_STEPS.iter().copied().find(|&s| s > cur + 1e-6).unwrap_or(SPEED_STEPS[SPEED_STEPS.len() - 1])
    } else {
        SPEED_STEPS.iter().rev().copied().find(|&s| s < cur - 1e-6).unwrap_or(SPEED_STEPS[0])
    }
}

/// Applies a playback speed to the clocks AND the audio sink (WSOLA
/// time-stretch, same pitch). Order: the clocks rebase at the current
/// position first, then the sink switches; the samples already queued
/// in the device (≤ 1 period) play at the old speed — a few ms of
/// drift the ×1.02 limiter/next callback absorb.
pub fn apply_speed(master: &MasterClock, audio: &Option<AudioHandle>, speed: f64) {
    master.set_speed(speed);
    if let Some(a) = audio.as_ref() {
        a.set_speed(speed);
    }
}

/// "1.25x" style label (no trailing zeros).
pub fn speed_label(s: f64) -> String {
    let t = format!("{s:.2}");
    let t = t.trim_end_matches('0').trim_end_matches('.');
    format!("{t}x")
}

/// A-B loop: first press sets A, second sets B (must be after A),
/// third clears.
#[derive(Default)]
pub struct AbLoop {
    pub a: Option<f64>,
    pub b: Option<f64>,
}

impl AbLoop {
    /// Handles a key press at media time `t`; returns the OSD text.
    pub fn press(&mut self, t: f64) -> String {
        match (self.a, self.b) {
            (None, _) => {
                self.a = Some(t);
                format!("A-B loop: A = {}", fmt_time(t))
            }
            (Some(a), None) if t > a + 0.2 => {
                self.b = Some(t);
                format!("A-B loop: {} → {}", fmt_time(a), fmt_time(t))
            }
            (Some(_), None) => {
                // B before (or at) A: restart with A here.
                self.a = Some(t);
                format!("A-B loop: A = {}", fmt_time(t))
            }
            _ => {
                *self = Self::default();
                "A-B loop: off".to_string()
            }
        }
    }

    /// Where to jump when playback reached B (Some(A)), else None.
    pub fn wrap(&self, now: f64) -> Option<f64> {
        match (self.a, self.b) {
            (Some(a), Some(b)) if now.is_finite() && now >= b => Some(a),
            _ => None,
        }
    }

    /// Short HUD tag ("A-" while only A is set, "A-B" when looping).
    pub fn tag(&self) -> Option<&'static str> {
        match (self.a, self.b) {
            (Some(_), Some(_)) => Some("🔁A-B"),
            (Some(_), None) => Some("🔁A-"),
            _ => None,
        }
    }
}

/// Resume positions ("continue where you left off", `--resume`).
///
/// One line per media in `<state dir>/resume`: `<seconds>\t<key>`,
/// most recent first, capped at 200 entries. The key is the canonical
/// path for local files and the argument as typed for URLs (the
/// resolved CDN URL changes every time). State dir:
/// `$RTV_STATE_DIR`, else `$XDG_STATE_HOME/rtv`, `~/.local/state/rtv`,
/// `%LOCALAPPDATA%\rtv` on Windows.
/// Volume and speed remembered between sessions (`settings` file in
/// the state dir, `key=value` lines). `--no-remember` turns it off.
pub mod settings {
    use std::sync::atomic::{AtomicBool, Ordering};

    use std::sync::Mutex;

    static ENABLED: AtomicBool = AtomicBool::new(true);
    /// This process's last values (playlist entries carry them over
    /// even with --no-remember).
    static SESSION: Mutex<Option<(i32, f64)>> = Mutex::new(None);

    /// Values set earlier in this process (previous playlist entry).
    pub fn session() -> Option<(i32, f64)> {
        *SESSION.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_enabled(on: bool) {
        ENABLED.store(on, Ordering::Relaxed);
    }

    fn file() -> Option<std::path::PathBuf> {
        if !ENABLED.load(Ordering::Relaxed) {
            return None;
        }
        super::resume::state_dir().map(|d| d.join("settings"))
    }

    #[derive(Default, Debug, PartialEq)]
    pub struct Saved {
        pub volume: Option<i32>,
        pub speed: Option<f64>,
    }

    pub fn parse(text: &str) -> Saved {
        let mut s = Saved::default();
        for l in text.lines() {
            match l.split_once('=') {
                Some(("volume", v)) => s.volume = v.trim().parse().ok().filter(|v| (0..=200).contains(v)),
                Some(("speed", v)) => {
                    s.speed = v.trim().parse().ok().filter(|v: &f64| (0.5..=2.0).contains(v))
                }
                _ => {}
            }
        }
        s
    }

    pub fn load() -> Saved {
        file().and_then(|f| std::fs::read_to_string(f).ok()).map(|t| parse(&t)).unwrap_or_default()
    }

    pub fn store(volume: i32, speed: f64) {
        *SESSION.lock().unwrap_or_else(|e| e.into_inner()) = Some((volume, speed));
        let Some(f) = file() else { return };
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let tmp = f.with_extension("tmp");
        if std::fs::write(&tmp, format!("volume={volume}\nspeed={speed:.2}\n")).is_ok() {
            let _ = std::fs::rename(&tmp, &f);
        }
    }
}

pub mod resume {
    use std::path::PathBuf;

    const MAX_ENTRIES: usize = 200;

    pub(crate) fn state_dir() -> Option<PathBuf> {
        if let Some(d) = std::env::var_os("RTV_STATE_DIR") {
            return Some(PathBuf::from(d));
        }
        #[cfg(windows)]
        {
            std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("rtv"))
        }
        #[cfg(not(windows))]
        {
            if let Some(d) = std::env::var_os("XDG_STATE_HOME").filter(|d| !d.is_empty()) {
                return Some(PathBuf::from(d).join("rtv"));
            }
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state/rtv"))
        }
    }

    fn file() -> Option<PathBuf> {
        state_dir().map(|d| d.join("resume"))
    }

    /// Key for a user argument (path or URL).
    pub fn key_for(arg: &str) -> String {
        if crate::source::is_url(arg) {
            return arg.to_string();
        }
        std::fs::canonicalize(arg)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| arg.to_string())
    }

    fn read_all() -> Vec<(f64, String)> {
        let Some(f) = file() else { return Vec::new() };
        let Ok(text) = std::fs::read_to_string(f) else { return Vec::new() };
        text.lines()
            .filter_map(|l| {
                let (pos, key) = l.split_once('\t')?;
                Some((pos.parse::<f64>().ok().filter(|p| p.is_finite())?, key.to_string()))
            })
            .collect()
    }

    /// Saved position for `key`, if any.
    pub fn load(key: &str) -> Option<f64> {
        read_all().into_iter().find(|(_, k)| k == key).map(|(p, _)| p)
    }

    /// Stores `pos` for `key` — or forgets it when `pos` is None
    /// (watched to the end, or quit in the first seconds).
    pub fn store(key: &str, pos: Option<f64>) {
        let Some(f) = file() else { return };
        let mut all: Vec<(f64, String)> = read_all().into_iter().filter(|(_, k)| k != key).collect();
        if let Some(p) = pos {
            all.insert(0, (p, key.to_string()));
        }
        all.truncate(MAX_ENTRIES);
        if let Some(d) = f.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let body: String = all.iter().map(|(p, k)| format!("{p:.3}\t{k}\n")).collect();
        let tmp = f.with_extension("tmp");
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, &f);
        }
    }

    /// Position worth remembering when leaving at `pos` of `duration`:
    /// not in the first 10 s, not in the last 10 s (finished).
    pub fn worth_saving(pos: f64, duration: f64) -> Option<f64> {
        (pos.is_finite() && duration.is_finite() && pos > 10.0 && pos < duration - 10.0).then_some(pos)
    }
}

// ---------------------------------------------------------------
// Subtitle track cycle (`j`/`J`), shared by terminal and GUI.
// ---------------------------------------------------------------

/// One option in the subtitle cycle:
/// Off → [external --sub] → [external files next to the video] →
/// embedded 1 → embedded 2 → … → Off.
enum SubChoice {
    Off,
    External(std::path::PathBuf),
    /// ACTUAL stream_index in the container.
    Embedded(usize),
}

pub struct SubCycle {
    choices: Vec<SubChoice>,
    idx: usize,
    media: std::path::PathBuf,
    tracks: Vec<TrackInfo>,
}

impl SubCycle {
    /// Builds the cycle from the config (--sub, --sid/--slang, auto
    /// external files) and loads the initial choice.
    pub fn new(cfg: &Config, sub_tracks: &[TrackInfo]) -> (Self, Option<crate::subs::SubTrack>) {
        use crate::player::SubMode;
        let mut choices = vec![SubChoice::Off];
        if let SubMode::File(p) = &cfg.sub_mode {
            choices.push(SubChoice::External(p.clone()));
        }
        let n_auto = cfg.auto_subs.len();
        for p in &cfg.auto_subs {
            choices.push(SubChoice::External(p.clone()));
        }
        let first_embedded = choices.len();
        for t in sub_tracks {
            choices.push(SubChoice::Embedded(t.stream_index));
        }
        let idx = match &cfg.sub_mode {
            SubMode::Off => 0,
            SubMode::File(_) => 1,
            SubMode::Embedded => {
                if sub_tracks.is_empty() {
                    usize::from(n_auto > 0)
                } else {
                    // --sid/--slang pick a specific track; without
                    // them, the container's first subtitle track.
                    first_embedded + tracks::select(sub_tracks, cfg.sid, cfg.slang.as_deref()).unwrap_or(0)
                }
            }
        };
        let me = Self { choices, idx, media: cfg.path.clone(), tracks: sub_tracks.to_vec() };
        let track = if idx == 0 { None } else { me.load().0 };
        (me, track)
    }

    /// Loads the current choice: (track, label for the OSD).
    fn load(&self) -> (Option<crate::subs::SubTrack>, String) {
        use crate::subs;
        match &self.choices[self.idx] {
            SubChoice::Off => (None, "off".to_string()),
            SubChoice::External(p) => {
                let t = subs::load_external_file(p);
                let label = match &t {
                    Some(t) => format!("{} (external)", t.label),
                    None => "couldn't load file".to_string(),
                };
                (t, label)
            }
            SubChoice::Embedded(sidx) => {
                let t = subs::load_embedded_track(&self.media, *sidx);
                let label = self
                    .tracks
                    .iter()
                    .find(|ti| ti.stream_index == *sidx)
                    .map(|ti| ti.label())
                    .unwrap_or_else(|| "embedded".to_string());
                match &t {
                    Some(_) => (t, label),
                    None => (None, format!("{label} — error")),
                }
            }
        }
    }

    /// Moves `dir` choices and loads the new one: (track, OSD text),
    /// or None when there is nothing to cycle.
    pub fn cycle(&mut self, dir: i32) -> Option<(Option<crate::subs::SubTrack>, String)> {
        let n = self.choices.len();
        if n <= 1 {
            return None;
        }
        self.idx = (self.idx as i64 + i64::from(dir)).rem_euclid(n as i64) as usize;
        let (t, label) = self.load();
        Some((t, format!("Subs [{}/{}]: {}", self.idx + 1, n, label)))
    }
}

/// Bitmap subtitles (PGS/DVD…): blend the images active at the
/// frame's time into it, before it is drawn.
pub fn burn_bitmap_subs(
    frame: &mut decoder::RgbFrame,
    track: Option<&crate::subs::SubTrack>,
    sub_offset: f64,
    video_size: (u32, u32),
) {
    let Some(tr) = track.filter(|t| t.bitmap) else { return };
    if frame.yuv.is_some() {
        return; // only RGB frames (the GUI asks for RGB while on)
    }
    let imgs = tr.query_images(frame.pts - sub_offset);
    if imgs.is_empty() {
        return;
    }
    let canvas = if tr.canvas.0 > 0 && tr.canvas.1 > 0 { tr.canvas } else { video_size };
    crate::subs::blend_images(&mut frame.data, frame.width, frame.height, canvas, &imgs);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_steps_walk_and_clamp() {
        assert_eq!(next_speed(1.0, 1), 1.1);
        assert_eq!(next_speed(1.0, -1), 0.9);
        assert_eq!(next_speed(2.0, 1), 2.0);
        assert_eq!(next_speed(0.5, -1), 0.5);
        // Off-grid values (catch-up 1.05x) snap to the next step.
        assert_eq!(next_speed(1.05, 1), 1.1);
        assert_eq!(next_speed(1.05, -1), 1.0);
        assert_eq!(speed_label(1.25), "1.25x");
        assert_eq!(speed_label(2.0), "2x");
        assert_eq!(speed_label(0.5), "0.5x");
    }

    #[test]
    fn ab_loop_cycle() {
        let mut ab = AbLoop::default();
        ab.press(10.0);
        assert_eq!(ab.wrap(50.0), None);
        ab.press(5.0); // before A → A moves
        assert_eq!(ab.a, Some(5.0));
        ab.press(12.0);
        assert_eq!(ab.wrap(11.9), None);
        assert_eq!(ab.wrap(12.0), Some(5.0));
        ab.press(20.0);
        assert!(ab.a.is_none() && ab.b.is_none());
    }

    #[test]
    fn resume_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rtv-resume-test-{}", std::process::id()));
        std::env::set_var("RTV_STATE_DIR", &dir);
        resume::store("a.mkv", Some(42.5));
        resume::store("b.mkv", Some(7.0));
        assert_eq!(resume::load("a.mkv"), Some(42.5));
        resume::store("a.mkv", None);
        assert_eq!(resume::load("a.mkv"), None);
        assert_eq!(resume::load("b.mkv"), Some(7.0));
        assert_eq!(resume::worth_saving(5.0, 100.0), None);
        assert_eq!(resume::worth_saving(95.0, 100.0), None);
        assert_eq!(resume::worth_saving(50.0, 100.0), Some(50.0));
        let _ = std::fs::remove_dir_all(dir);
    }
}
