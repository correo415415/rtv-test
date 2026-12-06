//! gui.rs — windowed application mode (`gui` feature), mpv-style.
//!
//! rtv's heart remains the terminal mode; this GUI is an OPTIONAL
//! frontend that reuses exactly the same pipeline: video decoder
//! (RGB24 frames), audio pipeline (cpal/pulse) and ffplay clocks
//! (FfClock/MasterClock). Only the presentation and input layer
//! changes: instead of terminal cells and crossterm, a window with
//! GPU rendering and winit events.
//!
//! GPU STACK (eframe = winit + wgpu + egui):
//!   * winit: cross-platform window + events.
//!   * wgpu: accelerated presentation (Vulkan/Metal/DX12/GL, with a
//!     software fallback via lavapipe/llvmpipe on GPU-less machines).
//!     Video is uploaded as a texture (RGB24 → egui::ColorImage) and
//!     the GPU scales it with linear filtering — better quality than
//!     a software nearest blit.
//!   * egui: immediate-mode HUD with real typography, antialiasing
//!     and transparency — a polished look without hand-drawn glyphs.
//!
//!   Costs more binary size than winit+softbuffer — a deliberate
//!   trade-off for a much better visual result.
//!
//! mpv-style UX:
//!   * space = pause, ←/→ = seek ±5 s, ↑/↓ = volume ±5,
//!     PgUp/PgDn = next/previous chapter (±60 s without chapters),
//!     f = fullscreen, m = mute, q/Esc = quit, a = audio track,
//!     j = subtitles (text drawn by egui, bitmap burned into the
//!     frame), z/x = subtitle offset, d = deinterlace, Tab = playlist.
//!   * Bottom OSD with a clickable/draggable progress bar, times and
//!     status; auto-hides after 2.5 s without mouse activity (the
//!     cursor hides with it), reappears on movement.
//!   * Mouse wheel = volume. Double click = fullscreen.
//!   * Live streams: the bar maps the DVR window and shows "LIVE".

use crate::audio::AudioHandle;
use crate::clock::{Clock, FfClock, MasterClock};
use crate::decoder::{DecoderHandle, RgbFrame};
use crate::playback::{self, fmt_time, wall_now_f64, AudioGate, FramePlan, Pipeline};
use crate::player::Config;
use anyhow::Result;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------
// PlayerCore — the same pipeline and the same sync discipline as
// player.rs (ffplay clocks, post-seek hold, audio landing,
// serial-based discard, dropping late frames), but without a
// terminal: "showing" means leaving the frame in `self.current` and
// returning StepResult::Frame so the window blits it. The shared
// pieces (pipeline opening, audio gate, seek window and sync
// arithmetic) live in `crate::playback` — a single source of truth
// for terminal and GUI.
// ---------------------------------------------------------------

pub enum StepResult {
    /// New frame available in `current` — repaint the window.
    Frame,
    /// Nothing to show yet; call again after `wake_in`.
    Idle { wake_in: Duration },
    /// Playback finished (EOF without loop).
    Eof,
}

struct PlayerCore {
    dec: DecoderHandle,
    audio: Option<AudioHandle>,
    master: Arc<MasterClock>,
    vidclk: Arc<FfClock>,
    using_audio: bool,
    loop_video: bool,
    is_live: bool,
    live_start_pts: Option<f64>,
    max_live_pts: f64,
    catchup: playback::LiveCatchup,

    volume: i32,
    muted: bool,

    // Sync state (identical in spirit to player.rs).
    frame_timer: f64,
    last_shown_pts: f64,
    pending: Option<RgbFrame>,
    pending_audio_landing: bool,
    pending_video_landing: bool,
    held_frame_serial: Option<i32>,
    hold_started: Option<Instant>,
    show_one_frame_paused: bool,
    gate: AudioGate,
    fallback_frame_dur: f64,
    max_frame_dur: f64,

    /// Last frame shown (the window re-blits it on every redraw,
    /// e.g. after a resize or when painting the OSD over it).
    current: Option<RgbFrame>,

    // --- Playback controls (same meaning as in player.rs) ---
    /// Speed the user picked / speed in effect (they differ while the
    /// live catch-up plays at 1.05x).
    user_speed: f64,
    applied_speed: f64,
    /// Last catch-up step said "boost" (1.05x over the user's 1x).
    catch_boost: bool,
    ab: playback::AbLoop,
    audio_offset_ms: i32,
    /// Frame-stepped while paused: re-land the audio on resume.
    step_realign: bool,
    snapshot_rx: Option<crossbeam_channel::Receiver<Result<std::path::PathBuf, String>>>,
    media: std::path::PathBuf,
    media_name: String,
    resume_key: Option<String>,
    /// Messages for the OSD raised inside `step()` (the app drains
    /// them into its flash pill).
    notes: Vec<String>,

    // --- Tracks (same cycle as player.rs) ---
    audio_tracks: Vec<crate::tracks::TrackInfo>,
    cur_audio_pos: usize,
    no_audio: bool,
    sub_cycle: playback::SubCycle,
    sub_track: Option<crate::subs::SubTrack>,
    sub_offset_ms: i32,
}

impl PlayerCore {
    fn open(cfg: &Config, dst_w: u32, dst_h: u32) -> Result<Self> {
        // Opening SHARED with player.rs (playback::Pipeline): clocks
        // with staleness, audio honoring --aid/--alang, master clock,
        // decoder, is_live and the startup gate.
        let (audio_tracks, sub_tracks) = playback::probe_tracks(cfg);
        let (sub_cycle, sub_track) = playback::SubCycle::new(cfg, &sub_tracks);
        let Pipeline {
            dec,
            audio,
            master,
            vidclk,
            using_audio,
            is_live,
            fallback_frame_dur,
            max_frame_dur,
            gate,
        } = Pipeline::open(cfg, &audio_tracks, dst_w, dst_h)?;
        let cur_audio_pos = audio
            .as_ref()
            .and_then(|a| a.track_index)
            .and_then(|si| audio_tracks.iter().position(|t| t.stream_index == si))
            .unwrap_or(0);

        crate::mediakeys::with(|k| {
            k.set_media(&crate::source::display_name(&cfg.path.to_string_lossy()), if is_live { f64::NAN } else { dec.duration })
        });
        Ok(Self {
            dec,
            audio,
            master,
            vidclk,
            using_audio,
            loop_video: cfg.loop_video,
            is_live,
            live_start_pts: None,
            max_live_pts: f64::NEG_INFINITY,
            catchup: playback::LiveCatchup::new(is_live),
            volume: cfg.volume.clamp(0, 200),
            muted: false,
            frame_timer: wall_now_f64(),
            last_shown_pts: 0.0,
            pending: None,
            pending_audio_landing: using_audio,
            pending_video_landing: false,
            held_frame_serial: None,
            hold_started: None,
            show_one_frame_paused: false,
            gate,
            fallback_frame_dur,
            max_frame_dur,
            current: None,
            user_speed: cfg.speed.clamp(0.5, 2.0),
            applied_speed: 1.0,
            catch_boost: false,
            ab: playback::AbLoop::default(),
            audio_offset_ms: 0,
            step_realign: false,
            snapshot_rx: None,
            media: cfg.path.clone(),
            media_name: cfg.media_name.clone(),
            resume_key: cfg.resume_key.clone(),
            notes: Vec::new(),
            audio_tracks,
            cur_audio_pos,
            no_audio: cfg.no_audio,
            sub_cycle,
            sub_track,
            sub_offset_ms: 0,
        }
        .started())
    }

    /// Initial speed/volume and --resume (after the pipeline is open).
    fn started(mut self) -> Self {
        self.refresh_speed();
        self.apply_volume();
        if let (Some(key), false) = (self.resume_key.as_deref(), self.is_live) {
            if let Some(p) = playback::resume::load(key).filter(|p| *p < self.dec.duration - 5.0) {
                self.seek_impl(p, true);
                self.notes.push(format!("Resuming at {}", fmt_time(p)));
            }
        }
        self
    }

    /// Applies the speed in effect: the user's, or the catch-up's
    /// 1.05x while it boosts.
    fn refresh_speed(&mut self) {
        let want = if self.catch_boost { playback::CATCHUP_SPEED } else { self.user_speed };
        if (want - self.applied_speed).abs() > 1e-6 {
            playback::apply_speed(&self.master, &self.audio, want);
            self.applied_speed = want;
        }
    }

    fn change_speed(&mut self, dir: i32) {
        self.user_speed = if dir == 0 { 1.0 } else { playback::next_speed(self.user_speed, dir) };
        // A user change wins over the catch-up until its next poll.
        self.catch_boost = false;
        self.refresh_speed();
    }

    /// `.` / `,`: pause and show the next / previous frame.
    fn frame_step(&mut self, dir: i32) {
        if !self.master.is_paused() {
            self.master.pause();
            if let Some(a) = self.audio.as_ref() {
                a.pause_stream();
            }
            self.catchup.on_pause();
        }
        if dir < 0 {
            // Exact re-decode landing on the frame BEFORE the one on
            // screen (see player.rs).
            let (min_t, _) = self.seek_window();
            let target = (self.last_shown_pts - 1.5 * self.fallback_frame_dur).max(min_t);
            if target < self.last_shown_pts - 1e-3 {
                self.dec.refine_at(target);
                self.pending = None;
            }
        }
        self.show_one_frame_paused = true;
        self.step_realign = true;
    }

    fn set_audio_offset(&mut self, delta_ms: i32) -> String {
        match self.audio.as_ref() {
            Some(a) => {
                self.audio_offset_ms = (self.audio_offset_ms + delta_ms).clamp(-10_000, 10_000);
                a.set_offset_ms(self.audio_offset_ms);
                format!("Audio offset: {:+} ms", self.audio_offset_ms)
            }
            None => "Audio offset: no audio".to_string(),
        }
    }

    fn screenshot(&mut self) -> String {
        if self.snapshot_rx.is_some() {
            return "Screenshot: still saving the previous one…".to_string();
        }
        self.snapshot_rx = Some(crate::snapshot::spawn(
            self.media.clone(),
            self.last_shown_pts,
            self.media_name.clone(),
            self.is_live,
        ));
        "Screenshot…".to_string()
    }

    /// --resume bookkeeping when leaving this entry (`finished` = EOF).
    fn save_resume(&self, finished: bool) {
        if let (Some(key), false) = (self.resume_key.as_deref(), self.is_live) {
            let pos = if finished {
                None
            } else {
                playback::resume::worth_saving(self.last_shown_pts, self.dec.duration)
            };
            playback::resume::store(key, pos);
        }
    }

    /// `a` / `A`: hot audio track switch (same protocol as player.rs:
    /// master.set(now) + switch_track; the video holds until the new
    /// track's first chunk anchors the clock).
    fn cycle_audio(&mut self, dir: i32) -> String {
        if self.no_audio || self.audio_tracks.is_empty() {
            return "Audio: no audio".to_string();
        }
        let n = self.audio_tracks.len();
        if n < 2 {
            return format!("Audio: {} (only track)", self.audio_tracks[0].label());
        }
        self.cur_audio_pos = (self.cur_audio_pos as i64 + i64::from(dir)).rem_euclid(n as i64) as usize;
        let track = &self.audio_tracks[self.cur_audio_pos];
        if let Some(a) = self.audio.as_ref() {
            let now_t = self.master.now().max(0.0);
            self.master.set(now_t);
            a.switch_track(track.stream_index, now_t);
            self.pending_audio_landing = false;
            self.frame_timer = wall_now_f64();
            if self.master.is_paused() {
                self.show_one_frame_paused = false;
            }
        }
        format!("Audio [{}/{n}]: {}", self.cur_audio_pos + 1, track.label())
    }

    /// `j` / `J`: subtitle cycle (Off → external → embedded).
    fn cycle_subs(&mut self, dir: i32) -> String {
        match self.sub_cycle.cycle(dir) {
            None => "Subs: no tracks".to_string(),
            Some((t, msg)) => {
                self.sub_track = t;
                msg
            }
        }
    }

    fn set_sub_offset(&mut self, delta_ms: i32) -> String {
        self.sub_offset_ms = (self.sub_offset_ms + delta_ms).clamp(-60_000, 60_000);
        format!("Subtitle offset: {:+} ms", self.sub_offset_ms)
    }

    fn sub_offset(&self) -> f64 {
        f64::from(self.sub_offset_ms) / 1000.0
    }

    /// Text subtitle visible now (bitmap tracks are burned instead).
    fn sub_text(&self) -> Option<String> {
        let t = self.sub_track.as_ref().filter(|t| !t.bitmap)?;
        t.query(self.last_shown_pts - self.sub_offset()).filter(|s| !s.trim().is_empty())
    }

    /// PgUp / PgDn: next / previous chapter, ±60 s without chapters.
    fn chapter(&mut self, dir: i32) -> String {
        if self.is_live || self.dec.chapters.is_empty() {
            self.seek_rel(60.0 * f64::from(dir));
            return format!("{}60 s", if dir > 0 { "+" } else { "-" });
        }
        let now = self.master.now();
        let now = if now.is_finite() { now } else { self.last_shown_pts };
        match crate::decoder::chapter_step(&self.dec.chapters, now, dir) {
            Some((i, t)) => {
                self.seek_impl(t, true);
                let title = &self.dec.chapters[i].title;
                let sep = if title.is_empty() { "" } else { ": " };
                format!("Chapter {}/{}{sep}{title}", i + 1, self.dec.chapters.len())
            }
            None => format!("Chapter: already at the {} one", if dir > 0 { "last" } else { "first" }),
        }
    }

    /// Chapter starts as bar fractions (VOD).
    fn chapter_marks(&self) -> Vec<f32> {
        let d = self.dec.duration;
        if self.is_live || !d.is_finite() || d <= 0.0 {
            return Vec::new();
        }
        self.dec.chapters.iter().map(|c| (c.start / d) as f32).filter(|f| *f > 0.0 && *f < 1.0).collect()
    }

    /// Extra OSD tags: speed, A-B loop, chapter.
    fn status_tags(&self) -> String {
        let mut e = String::new();
        if !self.is_live && self.dec.chapters.len() > 1 {
            if let Some(c) = crate::decoder::chapter_at(&self.dec.chapters, self.last_shown_pts) {
                e.push_str(&format!("§{}/{} ", c + 1, self.dec.chapters.len()));
            }
        }
        if (self.applied_speed - 1.0).abs() > 1e-6 {
            e.push_str(&format!("⏩{}", playback::speed_label(self.applied_speed)));
        }
        if let Some(t) = self.ab.tag() {
            if !e.is_empty() {
                e.push(' ');
            }
            e.push_str(t);
        }
        e
    }

    fn open_gate(&mut self) {
        self.gate.open(&self.audio);
    }

    fn effective_volume(&self) -> i32 {
        if self.muted {
            0
        } else {
            self.volume
        }
    }

    fn apply_volume(&self) {
        if let Some(a) = self.audio.as_ref() {
            a.set_volume(self.effective_volume());
        }
    }

    fn toggle_pause(&mut self) {
        if self.master.is_paused() {
            self.master.resume();
            if let Some(a) = self.audio.as_ref() {
                a.play_stream();
            }
            self.frame_timer = wall_now_f64();
            if self.step_realign {
                // Frame-stepped: re-land the audio at the frame on
                // screen, like a seek landing (see player.rs).
                self.step_realign = false;
                self.master.set(self.last_shown_pts);
                if let Some(a) = self.audio.as_ref() {
                    a.seek(self.last_shown_pts);
                }
                if self.using_audio {
                    self.held_frame_serial = Some(self.dec.current_serial());
                    self.hold_started = Some(Instant::now());
                }
            }
        } else {
            self.master.pause();
            if let Some(a) = self.audio.as_ref() {
                a.pause_stream();
            }
            self.catchup.on_pause();
        }
    }

    /// Valid seek window [min_t, max_t] (VOD, or live with DVR).
    fn seek_window(&self) -> (f64, f64) {
        playback::seek_window(
            self.is_live,
            self.live_start_pts,
            self.max_live_pts,
            self.dec.duration,
        )
    }

    /// ABSOLUTE seek with the same atomic order as player.rs:
    /// master.set → dec.seek_dir; audio lands with the first
    /// post-seek frame (pending_audio_landing).
    fn seek_to(&mut self, target: f64) {
        self.seek_impl(target, false);
    }

    /// `keyframe_before`: land on the keyframe <= target (resume, A-B
    /// wrap) instead of the forward landing for targets ahead.
    fn seek_impl(&mut self, target: f64, keyframe_before: bool) {
        let (min_t, max_t) = self.seek_window();
        if self.is_live && max_t - min_t < 1.0 {
            return; // live stream with no window yet
        }
        let now = self.master.now();
        let target = target.max(min_t).min(max_t);
        if playback::live_seek_is_noop(self.is_live, now, target) {
            return;
        }
        self.catchup.on_seek(now, target, max_t);
        self.master.set(target);
        self.dec.seek_dir(target, !keyframe_before && (!now.is_finite() || target > now));
        self.step_realign = false;
        self.pending = None;
        self.pending_audio_landing = self.using_audio;
        self.pending_video_landing = true;
        self.frame_timer = wall_now_f64();
        self.last_shown_pts = target;
        if self.master.is_paused() {
            self.show_one_frame_paused = true;
        }
    }

    fn seek_rel(&mut self, delta: f64) {
        let now = self.master.now();
        let base = if now.is_finite() { now } else { self.last_shown_pts };
        self.seek_to(base + delta);
    }

    /// Bar fraction [0,1] → proportional seek (VOD: duration;
    /// live: DVR window).
    fn seek_frac(&mut self, frac: f64) {
        let (min_t, max_t) = self.seek_window();
        if max_t <= min_t {
            return;
        }
        self.seek_to(min_t + frac.clamp(0.0, 1.0) * (max_t - min_t));
    }

    /// Current progress for the bar: (fraction, time, total).
    fn progress(&self) -> (f64, f64, f64) {
        let now = self.master.now();
        let t = if now.is_finite() { now } else { self.last_shown_pts };
        if self.is_live {
            let (lo, hi) = self.seek_window();
            let total = (hi - lo).max(0.0);
            let cur = (t - lo).clamp(0.0, total);
            let frac = if total > 0.0 { cur / total } else { 1.0 };
            (frac, cur, total)
        } else {
            let total = self.dec.duration.max(0.0);
            let cur = t.clamp(0.0, total);
            let frac = if total > 0.0 { cur / total } else { 0.0 };
            (frac, cur, total)
        }
    }

    /// One step of the presentation loop. Blocking time while
    /// waiting for a frame is kept short — the GUI must keep
    /// servicing window events.
    fn step(&mut self) -> StepResult {
        // Audio gate relief valve (broken video — let it play).
        self.gate.tick(&self.audio);

        // Live catch-up (see playback::LiveCatchup), same as player.rs.
        let ready = !self.master.is_paused()
            && !self.pending_video_landing
            && !self.pending_audio_landing
            && (!self.using_audio || self.master.master_anchored());
        let catch = self.catchup.poll(self.master.now(), ready, self.user_speed);
        if let Some(t) = catch.jump {
            self.seek_to(t);
        }
        if catch.user_speed_reset {
            self.user_speed = 1.0;
            self.notes.push("Speed: 1x (live edge reached)".to_string());
        }
        self.catch_boost = (catch.speed - self.user_speed).abs() > 1e-6
            && (catch.speed - playback::CATCHUP_SPEED).abs() < 1e-6;
        self.refresh_speed();
        // A-B loop: past B → back to A.
        if let Some(a) = self.ab.wrap(self.master.now()).filter(|_| ready) {
            self.seek_impl(a, true);
        }
        if let Some(rx) = self.snapshot_rx.as_ref() {
            if let Ok(r) = rx.try_recv() {
                self.notes.push(match r {
                    Ok(p) => format!("Screenshot: {}", p.display()),
                    Err(e) => format!("Screenshot failed: {e}"),
                });
                self.snapshot_rx = None;
            }
        }

        // Paused: only pull ONE frame if a seek/frame step is pending.
        if self.master.is_paused() {
            if self.show_one_frame_paused {
                let got = match self.pending.take() {
                    Some(f) => Ok(f),
                    None => self.dec.rx.recv_timeout(Duration::from_millis(100)),
                };
                if let Ok(frame) = got {
                    if frame.serial == self.dec.current_serial() {
                        if self.pending_audio_landing {
                            self.master.retarget(frame.pts);
                            if let Some(a) = self.audio.as_ref() {
                                a.seek(frame.pts);
                            }
                            self.pending_audio_landing = false;
                        }
                        if self.step_realign {
                            self.master.retarget(frame.pts);
                        }
                        self.last_shown_pts = frame.pts;
                        self.show_one_frame_paused = false;
                        self.current = Some(frame);
                        return StepResult::Frame;
                    }
                }
                return StepResult::Idle { wake_in: Duration::from_millis(10) };
            }
            return StepResult::Idle { wake_in: Duration::from_millis(50) };
        }

        // Post-seek/startup HOLD: target frame already shown, audio
        // not yet anchored — wait (1.5 s valve → force_anchor).
        if self.using_audio
            && !self.master.master_anchored()
            && self.held_frame_serial == Some(self.dec.current_serial())
        {
            if self
                .hold_started
                .map(|t| t.elapsed() > Duration::from_millis(1500))
                .unwrap_or(false)
            {
                self.master.master().force_anchor();
            } else {
                return StepResult::Idle { wake_in: Duration::from_millis(4) };
            }
        }

        // Next frame: pending one, or from the channel.
        let frame = match self.pending.take() {
            Some(f) => f,
            None => match self.dec.rx.recv_timeout(Duration::from_millis(20)) {
                Ok(f) => f,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    if self.dec.eof.load(Ordering::Relaxed) {
                        if self.loop_video {
                            self.master.set(0.0);
                            self.dec.seek(0.0);
                            self.pending_audio_landing = self.using_audio;
                            self.pending_video_landing = true;
                            self.frame_timer = wall_now_f64();
                            self.last_shown_pts = 0.0;
                            return StepResult::Idle { wake_in: Duration::from_millis(4) };
                        }
                        return StepResult::Eof;
                    }
                    return StepResult::Idle { wake_in: Duration::from_millis(5) };
                }
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return StepResult::Eof,
            },
        };

        // Stale serial (post-seek residue).
        if frame.serial != self.dec.current_serial() {
            return StepResult::Idle { wake_in: Duration::ZERO };
        }

        // Clock unanchored (startup/post-seek with audio): show this
        // frame NOW (it's the target's) and enter the hold.
        if self.using_audio && !self.master.master_anchored() {
            if self.pending_audio_landing {
                self.master.retarget(frame.pts);
                if let Some(a) = self.audio.as_ref() {
                    a.seek(frame.pts);
                }
                self.pending_audio_landing = false;
            }
            self.vidclk.set_pts(frame.pts, self.vidclk.current_serial());
            self.last_shown_pts = frame.pts;
            self.frame_timer = wall_now_f64();
            self.pending_video_landing = false;
            self.held_frame_serial = Some(frame.serial);
            self.hold_started = Some(Instant::now());
            self.live_accounting(frame.pts);
            self.open_gate();
            self.current = Some(frame);
            return StepResult::Frame;
        }
        // Leaving the hold: re-anchor vidclk and frame_timer (see
        // player.rs — without this, video starts late after anchoring).
        if self.held_frame_serial.take().is_some() {
            self.frame_timer = wall_now_f64();
            self.hold_started = None;
            self.vidclk.set_pts(self.last_shown_pts, self.vidclk.current_serial());
        }

        // LIVE: PTS discontinuity (stitched ads) — re-anchor.
        if self.is_live {
            let prev_max_live = self.max_live_pts;
            self.live_accounting(frame.pts);
            let jump = frame.pts - self.last_shown_pts;
            if jump.is_finite()
                && jump.abs() > 10.0
                && !self.pending_audio_landing
                && !self.pending_video_landing
            {
                let elapsed =
                    (self.last_shown_pts - self.live_start_pts.unwrap_or(frame.pts)).max(0.0);
                // With audio: no seek, it crosses the discontinuity on
                // its own — see player.rs 4.7. Video-only: re-anchor.
                if !self.using_audio {
                    self.master.set(frame.pts);
                }
                self.vidclk.set_pts(frame.pts, self.vidclk.current_serial());
                self.last_shown_pts = frame.pts;
                self.frame_timer = wall_now_f64();
                self.live_start_pts = Some(frame.pts - elapsed);
                self.max_live_pts = (prev_max_live + jump).max(frame.pts);
            }
        }

        // Video-only landing (seek with --no-audio / distant HLS).
        if self.pending_video_landing {
            self.pending_video_landing = false;
            if !self.using_audio {
                self.master.retarget(frame.pts);
            }
            self.last_shown_pts = frame.pts;
            self.frame_timer = wall_now_f64();
        }

        // ffplay-style SYNC — arithmetic SHARED with player.rs
        // (playback::plan_frame: vp_duration + compute_target_delay +
        // 100 ms resync + late-frame drop + wait).
        match playback::plan_frame(
            frame.pts,
            self.last_shown_pts,
            &mut self.frame_timer,
            self.fallback_frame_dur,
            self.max_frame_dur,
            &self.vidclk,
            &self.master,
        ) {
            FramePlan::Late => {
                // Drop (frame_timer already reverted: consumes no slot).
                self.last_shown_pts = frame.pts;
                return StepResult::Idle { wake_in: Duration::ZERO };
            }
            FramePlan::Wait { sleep_s, target_delay } => {
                // Not due yet: put it back in pending, reverting the
                // timer advance (it gets re-added on reprocessing).
                self.frame_timer -= target_delay;
                self.pending = Some(frame);
                return StepResult::Idle { wake_in: Duration::from_secs_f64(sleep_s) };
            }
            FramePlan::Show => {}
        }

        // Show it.
        self.vidclk.set_pts(frame.pts, self.vidclk.current_serial());
        self.last_shown_pts = frame.pts;
        self.open_gate();
        if self.is_live {
            self.live_accounting(frame.pts);
        }
        self.current = Some(frame);
        StepResult::Frame
    }

    fn live_accounting(&mut self, pts: f64) {
        if self.is_live {
            if self.live_start_pts.is_none() {
                self.live_start_pts = Some(pts);
            }
            if pts > self.max_live_pts {
                self.max_live_pts = pts;
            }
        }
    }
}

// ---------------------------------------------------------------
// Window + GPU rendering + HUD: eframe (winit + wgpu + egui).
// ---------------------------------------------------------------

use eframe::egui;

/// Fits (sw, sh) inside (bw, bh) preserving aspect ratio.
fn fit_inside(sw: u32, sh: u32, bw: u32, bh: u32) -> (u32, u32) {
    if sw == 0 || sh == 0 || bw == 0 || bh == 0 {
        return (bw.max(1), bh.max(1));
    }
    let scale = (bw as f64 / sw as f64).min(bh as f64 / sh as f64);
    (
        ((sw as f64 * scale) as u32).max(1),
        ((sh as f64 * scale) as u32).max(1),
    )
}

/// How long until the OSD/cursor auto-hides without activity.
const OSD_HIDE_AFTER: Duration = Duration::from_millis(2500);
/// Lifetime of the transient OSD (volume, mute…).
const FLASH_DURATION: Duration = Duration::from_millis(1500);
/// HUD accent color (rtv blue).
const ACCENT: egui::Color32 = egui::Color32::from_rgb(0x3d, 0x9b, 0xff);

/// Rectangle with a vertical gradient (OSD scrims) — a 4-vertex Mesh
/// with per-vertex color; the GPU interpolates.
fn gradient_rect(
    painter: &egui::Painter,
    rect: egui::Rect,
    top: egui::Color32,
    bottom: egui::Color32,
) {
    use egui::epaint::{Mesh, Vertex, WHITE_UV};
    let mut mesh = Mesh::default();
    let v = |pos: egui::Pos2, color: egui::Color32| Vertex { pos, uv: WHITE_UV, color };
    mesh.vertices.push(v(rect.left_top(), top));
    mesh.vertices.push(v(rect.right_top(), top));
    mesh.vertices.push(v(rect.right_bottom(), bottom));
    mesh.vertices.push(v(rect.left_bottom(), bottom));
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
}

/// Input actions resolved in one pass (collected inside `ctx.input`
/// and applied afterwards, to avoid fighting the borrow checker).
#[derive(Default)]
struct Actions {
    quit: bool,
    toggle_pause: bool,
    toggle_fullscreen: bool,
    toggle_mute: bool,
    seek_rel: Option<f64>,
    /// Live: jump to the live edge (l / End).
    go_live: bool,
    /// Live: quality step (v = lower, V = higher).
    quality: i32,
    /// Show/hide the Twitch chat panel (c, with --chat).
    toggle_chat: bool,
    /// Show/hide the key help overlay (? / F1).
    toggle_help: bool,
    vol_delta: i32,
    /// Proportional seek from a click/drag on the bar.
    seek_frac: Option<f64>,
    touched: bool,
    /// [ / ] (±1), Backspace (0 = reset).
    speed: Option<i32>,
    frame_step: i32,
    ab_loop: bool,
    screenshot: bool,
    audio_offset: i32,
    /// n / p: next / previous playlist entry.
    playlist: i32,
    /// a / A: audio track; j / J: subtitles.
    audio_track: i32,
    subs: i32,
    sub_offset: i32,
    deinterlace: bool,
    /// PgUp / PgDn.
    chapter: i32,
    toggle_playlist: bool,
}

struct RtvApp {
    core: PlayerCore,
    title_base: String,
    /// Texture of the current video frame (updated on every Frame).
    tex: Option<egui::TextureHandle>,
    /// GPU YUV path available (gpu_video installed, `RTV_GPU_YUV` != 0).
    gpu_yuv: bool,
    /// Latest frame when it came as YUV (drawn by gpu_video's paint
    /// callback instead of `tex`), with its upload id.
    yuv_frame: Option<(Arc<RgbFrame>, u64)>,
    /// Dims requested from the decoder (video fit to the window, px).
    fit_w: u32,
    fit_h: u32,

    // --- OSD / mouse ---
    last_activity: Instant,
    last_cursor: Option<egui::Pos2>,
    dragging_bar: bool,
    last_click: Option<Instant>,
    flash: Option<(String, Instant)>,
    fullscreen: bool,
    title_paused: bool,
    /// Twitch chat (--chat) and whether its side panel is shown.
    chat: Option<crate::chat::Chat>,
    chat_visible: bool,
    help_visible: bool,
    /// Playlist position (index, count) and the source of the next
    /// entries (main.rs resolves them on demand).
    playlist: Option<(usize, usize)>,
    next_entry: EntrySource,
    /// Close already requested (resume saved once).
    closing: bool,
    /// Every entry's name (Tab page) and --loop-playlist.
    playlist_names: Vec<String>,
    playlist_loop: bool,
    playlist_visible: bool,
    /// Bar-hover thumbnails (VOD; the worker starts on first hover)
    /// and the texture of the one shown (with its bucket key).
    thumbs: Option<crate::thumbs::Thumbs>,
    thumb_tex: Option<(i64, egui::TextureHandle)>,
}

/// Resolves playlist entry `idx` into a Config (None = unplayable).
pub type EntrySource = Box<dyn FnMut(usize) -> Option<Config>>;

impl RtvApp {
    /// Moves `dir` entries away from `from` (skipping unplayable ones)
    /// and swaps the pipeline in place: winit allows a single event
    /// loop per process, so the window stays and the core is reopened.
    /// Returns false when there is nothing left in that direction.
    fn switch_entry(&mut self, ctx: &egui::Context, from: usize, dir: i32) -> bool {
        let Some((_, n)) = self.playlist else { return false };
        let mut idx = from as i64;
        // Remember volume/speed now: config_for() reads them.
        playback::settings::store(self.core.volume, self.core.user_speed);
        for _ in 0..n {
            idx += i64::from(dir.signum());
            if self.playlist_loop {
                idx = idx.rem_euclid(n as i64);
            } else if idx < 0 || idx >= n as i64 {
                return false;
            }
            let Some(cfg) = (self.next_entry)(idx as usize) else { continue };
            // Stop the old pipeline BEFORE opening the new one (one
            // audio device, one hwaccel decoder at a time).
            let vol = (self.core.volume, self.core.muted);
            let speed = self.core.user_speed;
            self.core.audio = None;
            match PlayerCore::open(&cfg, self.fit_w.max(64), self.fit_h.max(36)) {
                Ok(mut core) => {
                    core.volume = vol.0;
                    core.muted = vol.1;
                    core.apply_volume();
                    core.user_speed = speed;
                    core.refresh_speed();
                    self.core = core;
                }
                Err(_) => continue,
            }
            self.playlist = cfg.playlist;
            self.title_base = title_for(&cfg);
            self.title_paused = !self.core.master.is_paused(); // force a title refresh
            self.fit_w = 0;
            self.fit_h = 0;
            self.tex = None;
            self.yuv_frame = None;
            self.thumbs = None;
            self.thumb_tex = None;
            if self.chat.as_ref().map(|c| c.channel.as_str()) != cfg.chat.as_deref() {
                self.chat = cfg.chat.as_deref().map(crate::chat::Chat::start);
                self.chat_visible = self.chat.is_some();
            }
            if let Some((i, n)) = self.playlist {
                self.flash_msg(format!("[{}/{n}] {}", i + 1, self.title_base));
            }
            ctx.request_repaint();
            return true;
        }
        false
    }

    fn osd_visible(&self) -> bool {
        self.last_activity.elapsed() < OSD_HIDE_AFTER
            || self.core.master.is_paused()
            || self.dragging_bar
    }

    fn flash_msg(&mut self, s: String) {
        self.flash = Some((s, Instant::now()));
        self.last_activity = Instant::now();
    }

    /// Progress-bar geometry in points: (track rect, clickable-zone
    /// rect with a grace margin).
    fn bar_geom(&self, screen: egui::Rect, k: f32) -> (egui::Rect, egui::Rect) {
        let m = (screen.width() / 26.0).clamp(16.0, 48.0);
        let h = (3.5 * k).max(4.0);
        let y = screen.bottom() - 34.0 * k - h;
        let track = egui::Rect::from_min_size(
            egui::pos2(screen.left() + m, y),
            egui::vec2((screen.width() - 2.0 * m).max(1.0), h),
        );
        let hit = track.expand2(egui::vec2(0.0, 12.0));
        (track, hit)
    }

    /// Pumps the player and returns when the next repaint is due.
    fn pump(&mut self, ctx: &egui::Context) -> Option<Duration> {
        for _ in 0..8 {
            match self.core.step() {
                StepResult::Frame => {
                    let off = self.core.sub_offset();
                    let src = self.core.dec.source_size;
                    // Bitmap subs are blended into RGB on the CPU: while
                    // a bitmap track is on, ask the decoder for RGB.
                    let bitmap_subs = self.core.sub_track.as_ref().is_some_and(|t| t.bitmap);
                    crate::decoder::YUV_OUT.store(self.gpu_yuv && !bitmap_subs, std::sync::atomic::Ordering::Relaxed);
                    if !self.gpu_yuv {
                        if let Some(f) = self.core.current.as_mut().filter(|f| f.yuv.is_some()) {
                            crate::color::yuv_frame_to_rgb(f);
                        }
                    }
                    if let Some(f) = self.core.current.as_mut() {
                        playback::burn_bitmap_subs(f, self.core.sub_track.as_ref(), off, src);
                    }
                    if self.core.current.as_ref().is_some_and(|f| f.yuv.is_some()) {
                        if let Some(f) = self.core.current.take() {
                            let id = self.yuv_frame.as_ref().map_or(1, |(_, id)| id + 1);
                            self.yuv_frame = Some((Arc::new(f), id));
                        }
                        return Some(Duration::ZERO);
                    }
                    self.yuv_frame = None;
                    if let Some(f) = self.core.current.as_ref() {
                        let img = egui::ColorImage::from_rgb(
                            [f.width as usize, f.height as usize],
                            &f.data,
                        );
                        match self.tex.as_mut() {
                            Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                            None => {
                                self.tex = Some(ctx.load_texture(
                                    "video",
                                    img,
                                    egui::TextureOptions::LINEAR,
                                ));
                            }
                        }
                    }
                    return Some(Duration::ZERO);
                }
                StepResult::Idle { wake_in } => {
                    if wake_in == Duration::ZERO {
                        continue; // retry now (frame was dropped)
                    }
                    return Some(wake_in);
                }
                StepResult::Eof => return None,
            }
        }
        Some(Duration::from_millis(1))
    }

    /// Collects this frame's input and translates it into actions.
    fn collect_input(&mut self, ctx: &egui::Context, bar_hit: egui::Rect, bar_track: egui::Rect) -> Actions {
        let mut a = Actions::default();
        ctx.input(|i| {
            use egui::Key;
            if i.viewport().close_requested() {
                a.quit = true;
            }
            if i.key_pressed(Key::Q) || i.key_pressed(Key::Escape) {
                a.quit = true;
            }
            if i.key_pressed(Key::Space) {
                a.toggle_pause = true;
            }
            if i.key_pressed(Key::ArrowRight) {
                a.seek_rel = Some(5.0);
            }
            if i.key_pressed(Key::ArrowLeft) {
                a.seek_rel = Some(-5.0);
            }
            if i.key_pressed(Key::PageUp) {
                a.chapter = 1;
            }
            if i.key_pressed(Key::Tab) {
                a.toggle_playlist = true;
            }
            if i.key_pressed(Key::L) || i.key_pressed(Key::End) {
                a.go_live = true;
            }
            if i.key_pressed(Key::Questionmark) || i.key_pressed(Key::F1) {
                a.toggle_help = true;
            }
            if i.key_pressed(Key::C) && !i.modifiers.ctrl {
                a.toggle_chat = true;
            }
            if i.key_pressed(Key::V) {
                a.quality = if i.modifiers.shift { -1 } else { 1 };
            }
            if i.key_pressed(Key::PageDown) {
                a.chapter = -1;
            }
            if i.key_pressed(Key::ArrowUp) {
                a.vol_delta += 5;
            }
            if i.key_pressed(Key::ArrowDown) {
                a.vol_delta -= 5;
            }
            if i.key_pressed(Key::M) {
                a.toggle_mute = true;
            }
            if i.key_pressed(Key::F) {
                a.toggle_fullscreen = true;
            }
            // Character keys come as Text events (layout-independent:
            // `[`, `+`… sit on different physical keys).
            for ev in &i.events {
                if let egui::Event::Text(t) = ev {
                    for c in t.chars() {
                        match c {
                            ']' => a.speed = Some(1),
                            '[' => a.speed = Some(-1),
                            '.' => a.frame_step = 1,
                            ',' => a.frame_step = -1,
                            'b' | 'B' => a.ab_loop = true,
                            's' | 'S' => a.screenshot = true,
                            '+' | '=' => a.audio_offset += 50,
                            '-' => a.audio_offset -= 50,
                            'n' | 'N' | '>' => a.playlist = 1,
                            'p' | 'P' | '<' => a.playlist = -1,
                            'a' | '#' => a.audio_track = 1,
                            'A' => a.audio_track = -1,
                            'j' => a.subs = 1,
                            'J' => a.subs = -1,
                            'x' | 'X' => a.sub_offset += 50,
                            'z' | 'Z' => a.sub_offset -= 50,
                            'd' | 'D' => a.deinterlace = true,
                            _ => {}
                        }
                    }
                }
            }
            if i.key_pressed(Key::Backspace) {
                a.speed = Some(0);
            }
            if !i.keys_down.is_empty() || !i.events.is_empty() {
                // Any key/event brings the OSD back.
                if i.events.iter().any(|e| matches!(e, egui::Event::Key { .. })) {
                    a.touched = true;
                }
            }

            // Mouse wheel = volume (like mpv). Read from the raw
            // MouseWheel event: smooth_scroll_delta is smoothed and
            // fires several times per notch.
            for ev in &i.raw.events {
                if let egui::Event::MouseWheel { delta, .. } = ev {
                    if delta.y > 0.0 {
                        a.vol_delta += 5;
                    } else if delta.y < 0.0 {
                        a.vol_delta -= 5;
                    }
                }
            }

            // Mouse movement — make the OSD visible.
            let pos = i.pointer.latest_pos();
            if pos != self.last_cursor && pos.is_some() {
                self.last_cursor = pos;
                a.touched = true;
            }

            // Bar: click/drag — proportional seek.
            if i.pointer.primary_pressed() {
                a.touched = true;
                if let Some(p) = pos {
                    if bar_hit.contains(p) {
                        self.dragging_bar = true;
                        a.seek_frac = Some(
                            ((p.x - bar_track.left()) / bar_track.width().max(1.0))
                                .clamp(0.0, 1.0) as f64,
                        );
                    } else {
                        // Double click = fullscreen; single click = pause.
                        let now = Instant::now();
                        let dbl = self
                            .last_click
                            .map(|t| now.duration_since(t) < Duration::from_millis(350))
                            .unwrap_or(false);
                        self.last_click = Some(now);
                        if dbl {
                            a.toggle_fullscreen = true;
                        } else {
                            a.toggle_pause = true;
                        }
                    }
                }
            }
            if self.dragging_bar {
                if i.pointer.primary_down() {
                    if let Some(p) = pos {
                        a.seek_frac = Some(
                            ((p.x - bar_track.left()) / bar_track.width().max(1.0))
                                .clamp(0.0, 1.0) as f64,
                        );
                    }
                } else {
                    self.dragging_bar = false;
                }
            }
        });
        a
    }

    /// Applies the collected actions to the core/window.
    fn apply_actions(&mut self, ctx: &egui::Context, mut a: Actions) {
        // Desktop media keys (MPRIS / SMTC).
        for m in crate::mediakeys::with(|k| k.poll()).unwrap_or_default() {
            use crate::mediakeys::MediaCmd;
            let paused = self.core.master.is_paused();
            match m {
                MediaCmd::Toggle => a.toggle_pause = true,
                MediaCmd::Play if paused => a.toggle_pause = true,
                MediaCmd::Pause if !paused => a.toggle_pause = true,
                MediaCmd::Play | MediaCmd::Pause => {}
                MediaCmd::Next => a.playlist = 1,
                MediaCmd::Prev => a.playlist = -1,
                MediaCmd::Stop => a.quit = true,
                MediaCmd::SeekBy(d) => a.seek_rel = Some(d),
                MediaCmd::SetPosition(p) if !self.core.is_live => self.core.seek_impl(p, true),
                MediaCmd::SetPosition(_) => {}
            }
        }
        crate::mediakeys::with(|k| {
            let pos = if self.core.is_live { 0.0 } else { self.core.last_shown_pts };
            k.update(!self.core.master.is_paused(), pos, Instant::now())
        });
        if a.touched {
            self.last_activity = Instant::now();
        }
        if a.quit && !self.closing {
            self.closing = true;
            self.core.save_resume(false);
            playback::settings::store(self.core.volume, self.core.user_speed);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if a.toggle_pause {
            self.core.toggle_pause();
            self.last_activity = Instant::now();
        }
        if let Some(d) = a.seek_rel {
            self.core.seek_rel(d);
            let sign = if d >= 0.0 { "+" } else { "-" };
            self.flash_msg(format!("{sign}{} s", d.abs() as i64));
        }
        if a.quality != 0 {
            if let Some(label) = crate::hlsdvr::switch_variant(a.quality) {
                self.flash_msg(format!("Quality: {label}"));
            }
        }
        if let Some(label) = crate::hlsdvr::take_auto_downgrade() {
            self.flash_msg(format!("Quality: {label} (slow network)"));
        }
        if a.toggle_help {
            self.help_visible = !self.help_visible;
        }
        if a.toggle_chat && self.chat.is_some() {
            self.chat_visible = !self.chat_visible;
        }
        if a.go_live && self.core.is_live {
            // Clamped to the window's upper bound = live edge − cushion.
            self.core.seek_to(f64::INFINITY);
            self.flash_msg("LIVE".to_string());
        }
        if let Some(f) = a.seek_frac {
            self.core.seek_frac(f);
            self.last_activity = Instant::now();
        }
        if a.vol_delta != 0 {
            self.core.volume = (self.core.volume + a.vol_delta).clamp(0, 200);
            self.core.muted = false;
            self.core.apply_volume();
            self.flash_msg(format!("Volume {}%", self.core.volume));
        }
        if a.toggle_mute {
            self.core.muted = !self.core.muted;
            self.core.apply_volume();
            let m = if self.core.muted {
                "Muted".to_string()
            } else {
                format!("Volume {}%", self.core.volume)
            };
            self.flash_msg(m);
        }
        if let Some(d) = a.speed {
            self.core.change_speed(d);
            self.flash_msg(format!("Speed: {}", playback::speed_label(self.core.user_speed)));
        }
        if a.frame_step != 0 {
            self.core.frame_step(a.frame_step);
            self.last_activity = Instant::now();
        }
        if a.ab_loop {
            let msg = if self.core.is_live {
                "A-B loop: not available on live streams".to_string()
            } else {
                self.core.ab.press(self.core.last_shown_pts)
            };
            self.flash_msg(msg);
        }
        if a.screenshot {
            let msg = self.core.screenshot();
            self.flash_msg(msg);
        }
        if a.audio_offset != 0 {
            let msg = self.core.set_audio_offset(a.audio_offset);
            self.flash_msg(msg);
        }
        if a.audio_track != 0 {
            let msg = self.core.cycle_audio(a.audio_track);
            self.flash_msg(msg);
        }
        if a.subs != 0 {
            let msg = self.core.cycle_subs(a.subs);
            self.flash_msg(msg);
        }
        if a.sub_offset != 0 {
            let msg = self.core.set_sub_offset(a.sub_offset);
            self.flash_msg(msg);
        }
        if a.deinterlace {
            use crate::color::Deinterlace;
            let m = Deinterlace::from_u8(crate::decoder::DEINTERLACE.load(Ordering::Relaxed)).next();
            crate::decoder::DEINTERLACE.store(m.as_u8(), Ordering::Relaxed);
            self.flash_msg(format!("Deinterlace: {}", m.label()));
        }
        if a.chapter != 0 {
            let msg = self.core.chapter(a.chapter);
            self.flash_msg(msg);
        }
        if a.toggle_playlist {
            if self.playlist.is_some() {
                self.playlist_visible = !self.playlist_visible;
                self.help_visible = false;
            } else {
                self.flash_msg("Playlist: single file".to_string());
            }
        }
        if a.toggle_help {
            self.playlist_visible = false;
        }
        if a.playlist != 0 {
            match self.playlist {
                Some((i, n)) if self.playlist_loop || (a.playlist > 0 && i + 1 < n) || (a.playlist < 0 && i > 0) => {
                    self.core.save_resume(false);
                    self.switch_entry(ctx, i, a.playlist);
                }
                Some(_) => {
                    let edge = if a.playlist > 0 { "last" } else { "first" };
                    self.flash_msg(format!("Playlist: already at the {edge} entry"));
                }
                None => self.flash_msg("Playlist: single file".to_string()),
            }
        }
        for n in std::mem::take(&mut self.core.notes) {
            self.flash_msg(n);
        }
        if a.toggle_fullscreen {
            self.fullscreen = !self.fullscreen;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
            self.last_activity = Instant::now();
        }
        // Title with a pause indicator (only when it changes).
        let paused = self.core.master.is_paused();
        if paused != self.title_paused {
            self.title_paused = paused;
            let state = if paused { " ⏸" } else { "" };
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
                "{} — rtv{state}",
                self.title_base
            )));
        }
    }

    /// Tells the decoder the current fit dims (physical px).
    fn relayout(&mut self, screen: egui::Rect, ppp: f32) {
        let (sw, sh) = self.core.dec.source_size;
        let (fw, fh) = fit_inside(
            sw,
            sh,
            (screen.width() * ppp) as u32,
            (screen.height() * ppp) as u32,
        );
        if (fw, fh) != (self.fit_w, self.fit_h) {
            self.fit_w = fw;
            self.fit_h = fh;
            self.core.dec.resize(fw, fh);
        }
    }
}

impl eframe::App for RtvApp {
    // eframe 0.36: the trait wants `ui(&mut Ui, &mut Frame)` — the
    // CentralPanel is shown on the root Ui, not on the Context.
    fn ui(&mut self, root: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = root.ctx().clone();
        let ctx = &ctx;
        // 1) Pump the player (decodes/syncs/updates the texture).
        let wake = self.pump(ctx);
        let Some(wake) = wake else {
            // EOF without loop: next playlist entry, or close.
            self.core.save_resume(true);
            let from = self.playlist.map(|p| p.0);
            if from.is_some_and(|i| self.switch_entry(ctx, i, 1)) {
                return;
            }
            if !self.closing {
                self.closing = true;
                playback::settings::store(self.core.volume, self.core.user_speed);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        };

        let mut screen = ctx.content_rect();
        // Chat side panel first: it takes the right edge and the video,
        // OSD and bar geometry all use what's left.
        if let (Some(chat), true) = (self.chat.as_ref(), self.chat_visible) {
            let r = egui::Panel::right("rtv-chat")
                .resizable(true)
                .default_size(320.0)
                .min_size(180.0)
                .frame(
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgb(0x18, 0x18, 0x1b))
                        .inner_margin(egui::Margin::same(8)),
                )
                .show(root, |ui| draw_chat(ui, chat));
            screen.max.x = screen.max.x.min(r.response.rect.min.x).max(screen.min.x + 1.0);
        }
        let ppp = ctx.pixels_per_point();
        self.relayout(screen, ppp);

        // HUD scale: grows smoothly with the window.
        let k = (screen.height() / 480.0).clamp(0.85, 2.2);
        let (bar_track, bar_hit) = self.bar_geom(screen, k);

        // 2) Input → actions → apply.
        let actions = self.collect_input(ctx, bar_hit, bar_track);
        self.apply_actions(ctx, actions);

        // Flash expiry.
        if let Some((_, t0)) = &self.flash {
            if t0.elapsed() >= FLASH_DURATION {
                self.flash = None;
            }
        }

        let osd_vis = self.osd_visible();
        ctx.set_cursor_icon(if osd_vis {
            egui::CursorIcon::Default
        } else {
            egui::CursorIcon::None
        });

        // 3) Painting.
        let paused = self.core.master.is_paused();
        let (frac, cur, total) = self.core.progress();
        let hover_pos = self.last_cursor;
        let dragging = self.dragging_bar;
        // Bar hover → preview thumbnail (VOD only).
        let mut thumb: Option<(egui::TextureId, egui::Vec2)> = None;
        if osd_vis && !self.core.is_live && total > 0.0 {
            if let Some(p) = hover_pos.filter(|p| bar_hit.contains(*p)) {
                let hf = ((p.x - bar_track.left()) / bar_track.width().max(1.0)).clamp(0.0, 1.0);
                let media = self.core.media.clone();
                let th = self.thumbs.get_or_insert_with(|| crate::thumbs::Thumbs::start(media, total));
                if let Some((key, f)) = th.get(total * f64::from(hf)) {
                    if self.thumb_tex.as_ref().map(|(k, _)| *k) != Some(key) {
                        let img = egui::ColorImage::from_rgb([f.width as usize, f.height as usize], &f.data);
                        match self.thumb_tex.as_mut() {
                            Some((k, t)) => {
                                t.set(img, egui::TextureOptions::LINEAR);
                                *k = key;
                            }
                            None => {
                                self.thumb_tex = Some((key, ctx.load_texture("thumb", img, egui::TextureOptions::LINEAR)));
                            }
                        }
                    }
                    if let Some((_, t)) = &self.thumb_tex {
                        thumb = Some((t.id(), egui::vec2(f.width as f32, f.height as f32)));
                    }
                }
            }
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
            .show(root, |ui| {
                let painter = ui.painter();

                // --- Video centered, fitted, linear GPU scaling ---
                let mut video_rect = screen;
                if self.yuv_frame.is_some() || self.tex.is_some() {
                    let (fw, fh) = fit_inside(
                        self.core.dec.source_size.0,
                        self.core.dec.source_size.1,
                        screen.width() as u32,
                        screen.height() as u32,
                    );
                    let size = egui::vec2(fw as f32, fh as f32);
                    let rect = egui::Rect::from_center_size(screen.center(), size);
                    video_rect = rect;
                    if let Some((f, id)) = &self.yuv_frame {
                        painter.add(eframe::egui_wgpu::Callback::new_paint_callback(
                            rect,
                            crate::gpu_video::VideoCallback { frame: f.clone(), id: *id },
                        ));
                    } else if let Some(tex) = &self.tex {
                        painter.image(
                            tex.id(),
                            rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            egui::Color32::WHITE,
                        );
                    }
                }

                let font = |sz: f32| egui::FontId::proportional(sz * k);

                // --- Text subtitles: centered at the bottom of the
                // picture, white with a dark outline; raised above the
                // bar while the OSD is shown.
                if let Some(text) = self.core.sub_text() {
                    let size = (video_rect.height() / 17.0).clamp(14.0, 64.0);
                    let mut bottom = video_rect.bottom() - video_rect.height() * 0.05;
                    if osd_vis {
                        bottom = bottom.min(bar_track.top() - 40.0 * k);
                    }
                    let mut job = egui::text::LayoutJob::default();
                    job.wrap.max_width = video_rect.width() * 0.9;
                    job.halign = egui::Align::Center;
                    job.append(&text, 0.0, egui::TextFormat::simple(egui::FontId::proportional(size), egui::Color32::WHITE));
                    let g = painter.layout_job(job);
                    let pos = egui::pos2(video_rect.center().x, bottom - g.size().y);
                    let o = (size / 14.0).max(1.0);
                    for (dx, dy) in [(-o, 0.0), (o, 0.0), (0.0, -o), (0.0, o), (-o, -o), (o, o), (-o, o), (o, -o)] {
                        painter.galley_with_override_text_color(pos + egui::vec2(dx, dy), g.clone(), egui::Color32::BLACK);
                    }
                    painter.galley(pos, g, egui::Color32::WHITE);
                }

                if osd_vis {
                    // --- Gradient scrims (subtle top, stronger bottom) ---
                    let top_h = (48.0_f32 * k).min(screen.height() / 3.0);
                    gradient_rect(
                        painter,
                        egui::Rect::from_min_size(screen.left_top(), egui::vec2(screen.width(), top_h)),
                        egui::Color32::from_black_alpha(110),
                        egui::Color32::TRANSPARENT,
                    );
                    let block_h = (screen.height() / 4.0).clamp(96.0, 190.0);
                    gradient_rect(
                        painter,
                        egui::Rect::from_min_size(
                            egui::pos2(screen.left(), screen.bottom() - block_h),
                            egui::vec2(screen.width(), block_h),
                        ),
                        egui::Color32::TRANSPARENT,
                        egui::Color32::from_black_alpha(190),
                    );

                    // --- Title, top-left ---
                    painter.text(
                        egui::pos2(bar_track.left(), screen.top() + 12.0 * k),
                        egui::Align2::LEFT_TOP,
                        &self.title_base,
                        font(15.0),
                        egui::Color32::from_gray(240),
                    );

                    // --- Progress bar ---
                    let r = bar_track.height() / 2.0;
                    painter.rect_filled(bar_track, r, egui::Color32::from_white_alpha(50));
                    let mut filled = bar_track;
                    filled.set_right(bar_track.left() + bar_track.width() * frac as f32);
                    painter.rect_filled(filled, r, ACCENT);
                    for f in self.core.chapter_marks() {
                        let x = bar_track.left() + bar_track.width() * f;
                        painter.rect_filled(
                            egui::Rect::from_center_size(
                                egui::pos2(x, bar_track.center().y),
                                egui::vec2(2.0 * k, bar_track.height() + 2.0),
                            ),
                            0.0,
                            egui::Color32::from_black_alpha(200),
                        );
                    }

                    // Hover: marker + time tooltip under the cursor.
                    let hover_frac = hover_pos.filter(|p| bar_hit.contains(*p) && !dragging).map(|p| {
                        ((p.x - bar_track.left()) / bar_track.width().max(1.0)).clamp(0.0, 1.0)
                    });
                    if let Some(hf) = hover_frac {
                        let hx = bar_track.left() + bar_track.width() * hf;
                        painter.rect_filled(
                            egui::Rect::from_center_size(
                                egui::pos2(hx, bar_track.center().y),
                                egui::vec2(2.0, bar_track.height() + 8.0),
                            ),
                            1.0,
                            egui::Color32::WHITE,
                        );
                        if total > 0.0 {
                            let txt = fmt_time(total * hf as f64);
                            let galley = painter.layout_no_wrap(txt, font(12.0), egui::Color32::WHITE);
                            let pad = egui::vec2(7.0 * k, 4.0 * k);
                            let tip_size = galley.size() + 2.0 * pad;
                            let tip_x = (hx - tip_size.x / 2.0)
                                .clamp(bar_track.left(), (bar_track.right() - tip_size.x).max(bar_track.left()));
                            let tip = egui::Rect::from_min_size(
                                egui::pos2(tip_x, bar_track.top() - tip_size.y - 8.0 * k),
                                tip_size,
                            );
                            painter.rect_filled(tip, 4.0 * k, egui::Color32::from_black_alpha(200));
                            painter.galley(tip.min + pad, galley, egui::Color32::WHITE);
                            // Preview thumbnail above the time tip.
                            if let Some((id, sz)) = thumb {
                                let scale = (k * 1.1).clamp(0.9, 1.8);
                                let sz = sz * scale;
                                let x = (hx - sz.x / 2.0)
                                    .clamp(bar_track.left(), (bar_track.right() - sz.x).max(bar_track.left()));
                                let r = egui::Rect::from_min_size(egui::pos2(x, tip.top() - sz.y - 6.0 * k), sz);
                                painter.rect_filled(r.expand(2.0), 4.0, egui::Color32::from_black_alpha(220));
                                painter.image(id, r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
                            }
                        }
                    }

                    // Circular knob (grows while dragging).
                    let knob_r = if dragging { 8.0 * k } else { 6.0 * k };
                    painter.circle_filled(
                        egui::pos2(filled.right(), bar_track.center().y),
                        knob_r,
                        egui::Color32::WHITE,
                    );

                    // --- Controls row under the bar ---
                    let row_y = bar_track.bottom() + 8.0 * k;
                    let icon = if paused { "⏸" } else { "▶" };
                    painter.text(
                        egui::pos2(bar_track.left(), row_y),
                        egui::Align2::LEFT_TOP,
                        icon,
                        font(15.0),
                        egui::Color32::WHITE,
                    );
                    // Times: current in white, total dimmed.
                    let cur_txt = fmt_time(cur);
                    let g = painter.layout_no_wrap(cur_txt, font(13.0), egui::Color32::WHITE);
                    let tx = bar_track.left() + 26.0 * k;
                    let cur_w = g.size().x;
                    painter.galley(egui::pos2(tx, row_y + 2.0 * k), g, egui::Color32::WHITE);
                    let mut tail = format!(" / {}", fmt_time(total));
                    let tags = self.core.status_tags();
                    if !tags.is_empty() {
                        tail.push_str("   ");
                        tail.push_str(&tags);
                    }
                    if let Some((i, n)) = self.playlist {
                        tail.push_str(&format!("   [{}/{n}]", i + 1));
                    }
                    painter.text(
                        egui::pos2(tx + cur_w, row_y + 2.0 * k),
                        egui::Align2::LEFT_TOP,
                        tail,
                        font(13.0),
                        egui::Color32::from_gray(150),
                    );

                    // Right side: LIVE (red dot) or volume with a meter.
                    if self.core.is_live {
                        let g = painter.layout_no_wrap(
                            "LIVE".into(),
                            font(13.0),
                            egui::Color32::WHITE,
                        );
                        let rx = bar_track.right() - g.size().x;
                        painter.circle_filled(
                            egui::pos2(rx - 10.0 * k, row_y + 2.0 * k + g.size().y / 2.0),
                            4.0 * k,
                            egui::Color32::from_rgb(0xff, 0x3b, 0x30),
                        );
                        painter.galley(egui::pos2(rx, row_y + 2.0 * k), g, egui::Color32::WHITE);
                    } else {
                        let vol_txt = if self.core.muted {
                            "MUTE".to_string()
                        } else {
                            format!("{}%", self.core.volume)
                        };
                        let vcol = if self.core.muted {
                            egui::Color32::from_rgb(0xff, 0x9f, 0x0a)
                        } else {
                            egui::Color32::from_gray(216)
                        };
                        let g = painter.layout_no_wrap(vol_txt, font(13.0), vcol);
                        let rx = bar_track.right() - g.size().x;
                        let gh = g.size().y;
                        painter.galley(egui::pos2(rx, row_y + 2.0 * k), g, vcol);
                        // Small volume meter to the left of the text.
                        let meter_w = 52.0 * k;
                        let meter = egui::Rect::from_min_size(
                            egui::pos2(rx - meter_w - 8.0 * k, row_y + 2.0 * k + gh / 2.0 - 1.5 * k),
                            egui::vec2(meter_w, 3.0 * k),
                        );
                        painter.rect_filled(meter, 1.5 * k, egui::Color32::from_white_alpha(50));
                        if !self.core.muted {
                            let mut mf = meter;
                            mf.set_right(
                                meter.left()
                                    + meter.width() * (self.core.volume.clamp(0, 100) as f32 / 100.0),
                            );
                            painter.rect_filled(mf, 1.5 * k, egui::Color32::WHITE);
                        }
                    }

                    // --- Centered pause badge ---
                    if paused {
                        let r = (44.0_f32 * k).min(screen.width() / 6.0).min(screen.height() / 6.0);
                        painter.circle_filled(
                            screen.center(),
                            r,
                            egui::Color32::from_black_alpha(150),
                        );
                        painter.text(
                            screen.center(),
                            egui::Align2::CENTER_CENTER,
                            "⏸",
                            egui::FontId::proportional(r * 1.1),
                            egui::Color32::from_gray(245),
                        );
                    }
                }

                // --- Key help overlay (? / F1) ---
                if self.help_visible {
                    let mut rows: Vec<(&str, &str)> = vec![
                        ("Space / click", "pause / resume"),
                        ("double click / F", "fullscreen"),
                        ("← / →", "seek -5 / +5 s"),
                        ("PgDn / PgUp", "previous / next chapter (±60 s without)"),
                        ("A / Shift+A", "next / previous audio track"),
                        ("J / Shift+J", "next / previous subtitles"),
                        ("Z / X", "subtitle offset -/+ 50 ms"),
                        ("D", "deinterlace: auto / on / off"),
                        ("↑ / ↓ / wheel", "volume"),
                        ("M", "mute"),
                        ("[ / ]", "slower / faster (0.5x – 2x)"),
                        ("Backspace", "normal speed"),
                        (". / ,", "frame step forward / back"),
                        ("- / +", "audio offset -/+ 50 ms"),
                        ("S", "save the frame as PNG"),
                    ];
                    if !self.core.is_live {
                        rows.push(("B", "A-B loop: set A, set B, clear"));
                    }
                    if self.playlist.is_some() {
                        rows.push(("N / P", "next / previous file"));
                        rows.push(("Tab", "show the playlist"));
                    }
                    if self.core.is_live {
                        rows.push(("L / End", "back to the live edge"));
                        rows.push(("V / Shift+V", "lower / raise quality"));
                    }
                    if self.chat.is_some() {
                        rows.push(("C", "show / hide chat"));
                    }
                    rows.push(("? / F1", "close this help"));
                    rows.push(("Q / Esc", "quit"));
                    let mut job = egui::text::LayoutJob::default();
                    let f = font(14.0 * k.min(1.4));
                    job.append("rtv — keys\n\n", 0.0, egui::TextFormat::simple(f.clone(), egui::Color32::WHITE));
                    for (key, what) in &rows {
                        job.append(&format!("{key:<18}"), 0.0, egui::TextFormat::simple(egui::FontId::monospace(f.size), egui::Color32::from_rgb(0xFF, 0xD0, 0x60)));
                        job.append(&format!("{what}\n"), 0.0, egui::TextFormat::simple(f.clone(), egui::Color32::from_gray(0xE0)));
                    }
                    let g = painter.layout_job(job);
                    let pad = egui::vec2(18.0, 14.0) * k;
                    let size = g.size() + 2.0 * pad;
                    let rect = egui::Rect::from_center_size(screen.center(), size);
                    painter.rect_filled(rect, 10.0 * k, egui::Color32::from_black_alpha(210));
                    painter.galley(rect.min + pad, g, egui::Color32::WHITE);
                }

                // --- Playlist page (Tab) ---
                if self.playlist_visible {
                    let cur = self.playlist.map(|p| p.0).unwrap_or(0);
                    let n = self.playlist_names.len();
                    let f = font(14.0 * k.min(1.4));
                    let room = (((screen.height() - 80.0 * k) / (f.size * 1.35)) as usize).max(3);
                    let first = cur.saturating_sub(room / 2).min(n.saturating_sub(room));
                    let mut job = egui::text::LayoutJob::default();
                    job.wrap.max_width = screen.width() * 0.8;
                    job.append(&format!("rtv — playlist ({}/{n})\n\n", cur + 1), 0.0, egui::TextFormat::simple(f.clone(), egui::Color32::WHITE));
                    for (i, name) in self.playlist_names.iter().enumerate().skip(first).take(room) {
                        let (mark, col) = if i == cur {
                            ("▶", egui::Color32::from_rgb(0xFF, 0xD0, 0x60))
                        } else {
                            (" ", egui::Color32::from_gray(0xE0))
                        };
                        job.append(&format!("{mark} {:>3}. {name}\n", i + 1), 0.0, egui::TextFormat::simple(f.clone(), col));
                    }
                    let g = painter.layout_job(job);
                    let pad = egui::vec2(18.0, 14.0) * k;
                    let size = g.size() + 2.0 * pad;
                    let rect = egui::Rect::from_center_size(screen.center(), size);
                    painter.rect_filled(rect, 10.0 * k, egui::Color32::from_black_alpha(210));
                    painter.galley(rect.min + pad, g, egui::Color32::WHITE);
                }

                // --- Transient OSD (top-right pill) ---
                if let Some((msg, t0)) = &self.flash {
                    // Fade out over the last third.
                    let life = t0.elapsed().as_secs_f32() / FLASH_DURATION.as_secs_f32();
                    let alpha = if life > 0.66 { (1.0 - life) / 0.34 } else { 1.0 };
                    let a = (alpha.clamp(0.0, 1.0) * 255.0) as u8;
                    let g = painter.layout_no_wrap(
                        msg.clone(),
                        font(13.0),
                        egui::Color32::from_white_alpha(a),
                    );
                    let pad = egui::vec2(10.0 * k, 6.0 * k);
                    let size = g.size() + 2.0 * pad;
                    let pos = egui::pos2(
                        screen.right() - size.x - 16.0 * k,
                        screen.top() + 16.0 * k,
                    );
                    let rect = egui::Rect::from_min_size(pos, size);
                    painter.rect_filled(
                        rect,
                        size.y / 2.0,
                        egui::Color32::from_black_alpha((180.0 * alpha) as u8),
                    );
                    painter.galley(rect.min + pad, g, egui::Color32::WHITE);
                }
            });

        // 4) Schedule the next frame: immediately if new video is
        // ready, or at the core's requested wake-up; with the OSD
        // visible, repaint periodically so the bar clock advances.
        let mut next = wake;
        if osd_vis || self.flash.is_some() {
            next = next.min(Duration::from_millis(100));
        }
        ctx.request_repaint_after(next);
    }
}

/// GUI mode entry point (`rtv --gui …`). Blocks until the user
/// closes the window or the video ends.
pub fn run(cfg: Config, next_entry: EntrySource) -> Result<()> {
    // Open the pipeline BEFORE creating the window: the initial size
    // is the video's (capped at 1280x720).
    let title_base = title_for(&cfg);
    // The decoder starts (and queues seconds of frames) before the
    // window exists: ask for YUV from the start. If wgpu then isn't
    // available, `pump` converts the queued YUV frames on the CPU.
    let gpu_wanted = std::env::var("RTV_GPU_YUV").map_or(true, |v| v != "0");
    crate::decoder::YUV_OUT.store(gpu_wanted, std::sync::atomic::Ordering::Relaxed);
    let core = PlayerCore::open(&cfg, 640, 360)?;
    let (sw, sh) = core.dec.source_size;
    let (iw, ih) = fit_inside(sw.max(2), sh.max(2), 1280, 720);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("{title_base} — rtv"))
            .with_inner_size([iw as f32, ih as f32])
            .with_min_inner_size([160.0, 90.0])
            .with_app_id("rtv"),
        ..Default::default()
    };

    let app = RtvApp {
        core,
        title_base,
        tex: None,
        gpu_yuv: false,
        yuv_frame: None,
        fit_w: 0,
        fit_h: 0,
        last_activity: Instant::now(),
        last_cursor: None,
        dragging_bar: false,
        last_click: None,
        flash: None,
        fullscreen: false,
        title_paused: false,
        chat_visible: cfg.chat.is_some(),
        help_visible: false,
        chat: cfg.chat.as_deref().map(crate::chat::Chat::start),
        playlist: cfg.playlist,
        next_entry,
        closing: false,
        playlist_names: cfg.playlist_names.clone(),
        playlist_loop: cfg.playlist_loop,
        playlist_visible: false,
        thumbs: None,
        thumb_tex: None,
    };

    eframe::run_native(
        "rtv",
        options,
        Box::new(move |cc| {
            let mut app = app;
            app.gpu_yuv = gpu_wanted && crate::gpu_video::install(cc.wgpu_render_state.as_ref());
            crate::decoder::YUV_OUT.store(app.gpu_yuv, std::sync::atomic::Ordering::Relaxed);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| {
        anyhow::anyhow!(
            "couldn't start the graphical environment ({e}); is an X11/Wayland server available? \
             (terminal mode always works: run rtv without --gui)"
        )
    })
}

/// Window title for an entry: the file name (or the URL's last part).
fn title_for(cfg: &Config) -> String {
    cfg.path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| cfg.path.to_string_lossy().into_owned())
}

/// The chat panel's contents: channel/status header and the messages,
/// scrolled to the bottom (stays there unless the user scrolls up).
fn draw_chat(ui: &mut egui::Ui, chat: &crate::chat::Chat) {
    use egui::{text::LayoutJob, Color32, FontId, TextFormat};
    let (status, msgs) = chat.snapshot(200);
    ui.label(
        egui::RichText::new(format!("#{} · {}", chat.channel, status))
            .color(Color32::GRAY)
            .size(13.0),
    );
    ui.separator();
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .stick_to_bottom(true)
        .show(ui, |ui| {
            let font = FontId::proportional(14.0);
            for m in &msgs {
                let (r, g, b) = m.color;
                let nick_color = Color32::from_rgb(r, g, b);
                let mut job = LayoutJob::default();
                job.wrap.max_width = ui.available_width();
                let head = if m.action {
                    format!("* {} ", m.nick)
                } else {
                    format!("{}: ", m.nick)
                };
                job.append(&head, 0.0, TextFormat::simple(font.clone(), nick_color));
                let body = if m.action { nick_color } else { Color32::from_gray(0xE6) };
                job.append(&m.text, 0.0, TextFormat::simple(font.clone(), body));
                ui.label(job);
            }
        });
}
