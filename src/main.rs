//! rtv — a fast terminal video player.
//!
//! The broad strokes:
//!   * Decoding through FFmpeg via the `ffmpeg-the-third` bindings.
//!   * Real audio output with cpal + swresample, with audio acting as the
//!     master clock.
//!   * Adaptive scaling: we detect the real pixel size of each terminal cell
//!     and pick the target resolution accordingly (bigger cells = sharper).

use mimalloc::MiMalloc;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

mod audio;
mod audio_backend;
mod chat;
mod clock;
mod config;
mod decoder;
#[cfg(feature = "gui")]
mod gui;
mod hls;
mod hlsdvr;
mod hwdec;
mod info;
mod input;
mod playback;
mod player;
mod renderer;
mod rotation;
mod snapshot;
mod stdin_spool;
mod mediakeys;
#[cfg(feature = "gui")]
mod thumbs;
#[cfg(feature = "gui")]
mod gpu_video;
mod color;
mod source;
mod stretch;
mod subs;
mod terminfo;
mod tracks;
mod twitch;

use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "rtv", version, about = "Terminal video player (Rust)")]
struct Cli {
    /// Video file, folder, direct http/https URL, or a video site page
    /// (YouTube, Twitch, Vimeo…; needs yt-dlp installed). Several
    /// inputs, a folder or a YouTube playlist page make a playlist
    /// (`n`/`p` to move).
    #[arg(required = true, num_args = 1..)]
    paths: Vec<String>,

    /// Initial playback speed (0.5..=2.0); `[`/`]` change it while
    /// playing. Audio is time-stretched (same pitch).
    /// (Default: the last session's speed, else 1.0.)
    #[arg(long)]
    speed: Option<f64>,

    /// Initial volume 0..=200 (default: the last session's, else 100).
    #[arg(long)]
    volume: Option<i32>,

    /// Don't remember volume and speed between sessions.
    #[arg(long)]
    no_remember: bool,

    /// Deinterlacing: auto (frames flagged interlaced) | yes | no.
    /// `d` cycles it while playing.
    #[arg(long, default_value = "auto")]
    deinterlace: String,

    /// Playlist: wrap around after the last entry (and n/p at the
    /// ends).
    #[arg(long)]
    loop_playlist: bool,

    /// Playlist: play the entries in random order.
    #[arg(long)]
    shuffle: bool,

    /// Continue where you left off: the position is saved on quit and
    /// restored next time (VOD only).
    #[arg(long)]
    resume: bool,

    /// Don't play: show information about the file (format, duration,
    /// quality, audio/subtitle tracks, chapters…).
    #[arg(long)]
    info: bool,

    /// Force a render backend: kitty | iterm2 | sixel | blocks | braille | ascii
    #[arg(long)]
    backend: Option<String>,

    /// Maximum scale (fraction of the terminal, 0.1..=1.0). Defaults to 1.0
    #[arg(long, default_value_t = 1.0)]
    scale: f32,

    /// Loop forever
    #[arg(long)]
    loop_video: bool,

    /// Show performance stats in the HUD
    #[arg(long)]
    stats: bool,

    /// Disable audio (falls back to a monotonic clock)
    #[arg(long)]
    no_audio: bool,

    /// Audio output backend: auto | cpal | pulse | none.
    /// `auto` picks per platform (on Termux it tries pulse first).
    #[arg(long, default_value = "auto")]
    audio_backend: String,

    /// Subtitles. WITHOUT this option no subtitles are shown.
    /// `--sub` (no value) uses the container's embedded text track;
    /// `--sub file.srt|.ass` uses the external file.
    #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "FILE")]
    sub: Option<String>,

    /// Disable subtitles (redundant these days: it's already the
    /// default without --sub; kept for compatibility)
    #[arg(long)]
    no_subs: bool,

    /// Initial audio track by 1-based index among the audio tracks
    /// (`--aid 2` = second track), like mpv.
    #[arg(long, value_name = "N")]
    aid: Option<usize>,

    /// Initial audio track by language ("eng", "spa", "en"...).
    #[arg(long, value_name = "LANG")]
    alang: Option<String>,

    /// Initial embedded subtitle track by 1-based index among the
    /// container's text tracks. Implies subtitles ON.
    #[arg(long, value_name = "N")]
    sid: Option<usize>,

    /// Initial embedded subtitle track by language. Implies
    /// subtitles ON.
    #[arg(long, value_name = "LANG")]
    slang: Option<String>,

    /// Hardware decoding: auto | none | vaapi | cuda | qsv | d3d11va |
    /// dxva2 | videotoolbox | vulkan | drm | vdpau. `auto` tries the
    /// platform's hwaccels and falls back to software if none works.
    #[arg(long, default_value = "auto")]
    hwdec: String,

    /// Force yt-dlp resolution for ANY URL (sites that aren't on the
    /// automatic list but that yt-dlp supports).
    #[arg(long)]
    ytdl: bool,

    /// Format requested from yt-dlp (its -f option syntax). The
    /// default asks for the best video up to 1080p + best audio as
    /// separate streams (dual input), falling back to the best muxed
    /// format. "b" forces muxed (a single connection, up to ~720p on
    /// YouTube).
    #[arg(
        long,
        default_value = "bv*[height<=?1080]+ba/b",
        value_name = "FMT"
    )]
    ytdl_format: String,

    /// Play the AUDIO from another file/URL (dual input), like mpv's
    /// --audio-file. Takes priority over any separate audio stream
    /// returned by yt-dlp.
    #[arg(long, value_name = "FILE|URL")]
    audio_file: Option<String>,

    /// Show the Twitch chat of a live channel (twitch.tv/<channel>) in
    /// a side panel (anonymous, read-only). `c` toggles it.
    #[arg(long)]
    chat: bool,

    /// Let FFmpeg and its codecs write to stderr (handy for debugging).
    #[arg(long)]
    verbose: bool,

    /// Open the video in a WINDOW (mpv style) instead of the terminal.
    /// Only available when rtv was built with the `gui` feature
    /// (cargo build --release --features gui).
    #[cfg(feature = "gui")]
    #[arg(long)]
    gui: bool,
}

fn main() -> Result<()> {
    // Defaults from the config file go BEFORE the real arguments: clap
    // keeps the last value of an option, so the command line wins.
    let (cfg_args, cfg_warns) = config::load();
    for w in &cfg_warns {
        eprintln!("{w}");
    }
    let mut argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if !cfg_args.is_empty() && !argv.is_empty() {
        let tail = argv.split_off(1);
        argv.extend(cfg_args.into_iter().map(Into::into));
        argv.extend(tail);
    }
    let cli = Cli::parse_from(argv);

    // VISIBLE PANICS: the release profile uses panic=abort, and during
    // playback stderr is silenced and the terminal is in raw + alt
    // screen mode -- an internal panic used to kill rtv with NO message
    // and a broken terminal ("rtv crashes and says nothing"). The hook
    // runs before the abort: it restores the terminal and dumps the
    // panic to /dev/tty (the real stderr may be pointing at /dev/null).
    #[cfg(unix)]
    std::panic::set_hook(Box::new(|info| {
        use std::io::Write as _;
        let _ = crossterm::terminal::disable_raw_mode();
        let mut out: Box<dyn std::io::Write> = match std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/tty")
        {
            Ok(f) => Box::new(f),
            Err(_) => Box::new(std::io::stderr()),
        };
        // Release the mouse + show the cursor + leave the alt screen.
        let _ = out.write_all(b"\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?25h\x1b[?1049l");
        let _ = writeln!(out, "\nrtv: internal panic (this is a bug, please report it):\n{info}");
    }));

    // Validate --hwdec BEFORE silencing stderr: an invalid value must
    // be visible (exit 2, the usual CLI usage-error convention).
    let hw_pref = match hwdec::HwPref::parse(&cli.hwdec) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    // Same for --audio-backend.
    let audio_backend = match audio::BackendPref::parse(&cli.audio_backend) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    if cli.speed.is_some_and(|s| !(0.5..=2.0).contains(&s)) {
        eprintln!("error: --speed must be between 0.5 and 2.0");
        std::process::exit(2);
    }
    if cli.volume.is_some_and(|v| !(0..=200).contains(&v)) {
        eprintln!("error: --volume must be between 0 and 200");
        std::process::exit(2);
    }
    match color::Deinterlace::parse(&cli.deinterlace) {
        Ok(m) => decoder::DEINTERLACE.store(m.as_u8(), std::sync::atomic::Ordering::Relaxed),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    }
    playback::settings::set_enabled(!cli.no_remember);

    // Playlist: several arguments, folders and YouTube playlist pages
    // expand into entries (resolved one at a time, when their turn
    // comes). A single plain argument behaves exactly as before.
    let (mut entries, warns) = source::expand_inputs(&cli.paths);
    if cli.shuffle {
        source::shuffle(&mut entries);
    }
    for w in &warns {
        eprintln!("{w}");
    }
    if entries.is_empty() {
        eprintln!("error: nothing to play");
        std::process::exit(1);
    }
    // `rtv -`: take the stdin pipe over NOW, before anything touches
    // the terminal (the terminal takes stdin's place).
    if entries.iter().any(|e| stdin_spool::is_stdin(e)) {
        if let Err(e) = stdin_spool::take_stdin() {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    }

    let mut prep = Prep {
        cli,
        hw_pref,
        audio_backend,
        entries,
        dvr_used: false,
        silenced: false,
        saved_stderr: None,
        ff_ready: false,
        errors: Vec::new(),
    };

    // --info: inspection without playback (every entry). Exits before
    // touching the terminal (no raw mode, no alt screen): the output is
    // pipeable.
    if prep.cli.info {
        let mut failed = false;
        for i in 0..prep.entries.len() {
            if let Err(e) = prep.info(i) {
                eprintln!("error: {e:#}");
                failed = true;
            }
        }
        std::process::exit(i32::from(failed));
    }

    let single = prep.entries.len() == 1;
    let verbose = prep.cli.verbose;

    // --gui (the `gui` feature): an mpv-style window using the SAME
    // pipeline (decoder + audio + clocks). Terminal mode — the heart of
    // rtv — remains the default path and doesn't change at all. The
    // window lives for the whole playlist (winit allows one event loop
    // per process): it asks `prep` for the next entry itself.
    #[cfg(feature = "gui")]
    if prep.cli.gui {
        let first = match prep.config_for(0) {
            Ok(c) => c,
            Err(e) => prep.fail(&e, 0),
        };
        // The original stderr is taken out BEFORE `prep` moves into the
        // closure: a window error must be printed where the user sees
        // it (later entries don't silence again: `silenced` is set).
        let saved_stderr = prep.saved_stderr.take();
        let result = gui::run(first, Box::new(move |idx| prep.config_for(idx).ok()));
        stdin_spool::cleanup();
        if let Err(e) = result {
            if let Some(s) = saved_stderr {
                s.restore();
            }
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
        return Ok(());
    }

    let mut idx = 0usize;
    let mut forward = true;
    loop {
        let result = prep.config_for(idx).and_then(player::run);
        let quit = matches!(result, Ok(player::Outcome::Quit));
        let next = match result {
            Ok(player::Outcome::Quit) => None,
            Ok(player::Outcome::Prev) => {
                forward = false;
                idx.checked_sub(1)
            }
            Ok(_) => {
                forward = true;
                Some(idx + 1)
            }
            Err(e) if single => prep.fail(&e, idx),
            Err(e) => {
                let name = prep.entries[idx].clone();
                prep.errors.push(format!("{name}: {e:#}"));
                if forward { Some(idx + 1) } else { idx.checked_sub(1) }
            }
        };
        let len = prep.entries.len();
        match next {
            Some(n) if n < len => idx = n,
            // --loop-playlist: wrap at both ends.
            Some(_) if prep.cli.loop_playlist && len > 1 => idx = 0,
            None if prep.cli.loop_playlist && len > 1 && !quit => idx = len - 1,
            _ => break,
        }
    }

    // With --verbose: dump the hwaccel diagnostics ON EXIT, once the
    // terminal has been restored. Live eprintln calls happen INSIDE the
    // alternate screen (the decoder opens after we enter it): the video
    // covers them and leaving the alt screen throws them away — which
    // is why "--verbose only ever printed the available-hwaccels line".
    if verbose {
        let diags = hwdec::take_diagnostics();
        if diags.is_empty() {
            eprintln!("hwdec: no activity (--hwdec none?)");
        } else {
            for d in diags {
                eprintln!("{d}");
            }
        }
    }
    stdin_spool::cleanup();
    if !prep.errors.is_empty() {
        if let Some(s) = prep.saved_stderr.take() {
            s.restore();
        }
        for e in &prep.errors {
            eprintln!("error: {e}");
        }
    }
    Ok(())
}

/// Per-entry preparation shared by the terminal playlist loop and the
/// GUI (which asks for entries itself): input resolution (yt-dlp,
/// Twitch, HLS variant, DVR), stderr silencing, subtitle mode and the
/// player Config.
struct Prep {
    cli: Cli,
    hw_pref: hwdec::HwPref,
    audio_backend: audio::BackendPref,
    entries: Vec<String>,
    /// The local DVR keeps global state: only ONE live entry per run
    /// gets it (later live entries play straight from the network).
    dvr_used: bool,
    silenced: bool,
    saved_stderr: Option<stderr_gate::Saved>,
    ff_ready: bool,
    /// Entries that failed (playlist mode), reported at the end.
    errors: Vec<String>,
}

impl Prep {
    /// Resolves entry `idx` into a playable source.
    fn resolve(&mut self, idx: usize) -> Result<source::MediaSource> {
        let arg = self.entries.get(idx).ok_or_else(|| anyhow::anyhow!("no entry {idx}"))?.clone();
        // Resolve the input (the first time BEFORE silencing stderr:
        // yt-dlp can take a while and fail, and its errors must be
        // visible). For local paths and direct URLs this runs nothing.
        if stdin_spool::is_stdin(&arg) {
            let url = stdin_spool::url().map_err(|e| anyhow::anyhow!("stdin: {e}"))?;
            let mut src = source::resolve(&url, false, &self.cli.ytdl_format)?;
            if let Some(af) = &self.cli.audio_file {
                src.audio = Some(PathBuf::from(af));
            }
            return Ok(src);
        }
        let mut src = source::resolve(&arg, self.cli.ytdl, &self.cli.ytdl_format)?;
        // --audio-file wins over yt-dlp's separate audio stream.
        if let Some(af) = &self.cli.audio_file {
            src.audio = Some(PathBuf::from(af));
        }
        // HLS: if the URL (direct, or the one yt-dlp returned — Twitch
        // hands out the live master .m3u8) is a MASTER playlist, picking
        // ONE variant now keeps the demuxer from starting to download
        // every quality at once.
        if let Some(variant) = hls::pick_variant(&src.video) {
            src.video = variant;
        }
        // LIVE HLS → local DVR (hlsdvr.rs): fragments are downloaded
        // ahead of playback (zero network jitter while playing), a
        // growing EVENT playlist (seek across everything received so
        // far) and continuous prefetch if you fall behind the live
        // edge. RTV_NO_DVR=1 turns it off.
        if std::env::var_os("RTV_NO_DVR").is_none() && !self.dvr_used {
            if let Some(local) = hlsdvr::start_if_live(&src.video.to_string_lossy()) {
                src.video = PathBuf::from(local);
                self.dvr_used = true;
            }
        }
        Ok(src)
    }

    /// Silence libav (three layers of logging) and, unless `keep_stderr`,
    /// stderr itself — once. A copy of the ORIGINAL stderr is kept: if
    /// playback fails (e.g. the CDN URL yt-dlp returned gives 403 or
    /// has expired by open time), the error must be VISIBLE.
    fn silence(&mut self, keep_stderr: bool) -> Result<()> {
        if !self.silenced && !self.cli.verbose {
            ffmpeg_the_third::util::log::set_level(ffmpeg_the_third::util::log::Level::Quiet);
            unsafe {
                ffmpeg_the_third::sys::av_log_set_level(ffmpeg_the_third::sys::AV_LOG_QUIET);
                ffmpeg_the_third::sys::av_log_set_callback(None);
            }
            if !keep_stderr {
                self.saved_stderr = stderr_gate::silence();
            }
        }
        self.silenced = true;
        if !self.ff_ready {
            ffmpeg_the_third::init()?;
            self.ff_ready = true;
            if self.cli.verbose {
                eprintln!("available hwaccels: {:?}", hwdec::available_types());
            }
        }
        Ok(())
    }

    /// `--info` for entry `idx` (stderr stays visible).
    fn info(&mut self, idx: usize) -> Result<()> {
        let src = self.resolve(idx)?;
        self.silence(true)?;
        let arg = &self.entries[idx];
        // For URLs the useful "name" is yt-dlp's title or the original
        // URL the user typed (not the mile-long CDN URL).
        let display = if source::is_url(arg) {
            Some(src.title.as_deref().unwrap_or(arg.as_str()))
        } else {
            None
        };
        if self.entries.len() > 1 && idx > 0 {
            println!();
        }
        info::print_info(&src.video, src.audio.as_deref(), display)
    }

    /// Player configuration for entry `idx`.
    fn config_for(&mut self, idx: usize) -> Result<player::Config> {
        let src = self.resolve(idx)?;
        let arg = self.entries[idx].clone();
        let chat = if self.cli.chat {
            let ch = twitch::channel_from_url(&arg);
            if ch.is_none() && !self.silenced {
                eprintln!("rtv: --chat only works with live Twitch channels (twitch.tv/<channel>); ignoring");
            }
            ch
        } else {
            None
        };
        // stderr goes to /dev/null in GUI mode too (as before the
        // playlist refactor): libav/hwdec chatter must not leak into
        // the launching shell. Fatal errors stay visible: main restores
        // the original stderr before printing them.
        self.silence(false)?;

        // --sub semantics:
        //   * absent           → NO subtitles (SubMode::Off)
        //   * `--sub` (empty)  → the container's embedded track (or an
        //     external file found next to the video if it has none)
        //   * `--sub file`     → external .srt/.ass file
        // `--no-subs` forces Off in every case (compatibility).
        // `--sid/--slang` imply embedded subtitles ON even without
        // `--sub` (it would be absurd to ask for a track and never see it).
        let cli = &self.cli;
        let sub_mode = if cli.no_subs {
            player::SubMode::Off
        } else {
            match cli.sub.as_deref() {
                None => {
                    if cli.sid.is_some() || cli.slang.is_some() {
                        player::SubMode::Embedded
                    } else {
                        player::SubMode::Off
                    }
                }
                Some("") => player::SubMode::Embedded,
                Some(p) => player::SubMode::File(PathBuf::from(p)),
            }
        };
        // External subtitles next to a local video join the `j` cycle.
        let auto_subs = if !source::is_url(&arg) && !stdin_spool::is_stdin(&arg) && !matches!(sub_mode, player::SubMode::File(_)) {
            subs::find_external(std::path::Path::new(&arg))
        } else {
            Vec::new()
        };
        let n = self.entries.len();
        Ok(player::Config {
            path: src.video,
            audio_path: src.audio,
            forced_backend: cli.backend.clone(),
            scale: cli.scale.clamp(0.1, 1.0),
            loop_video: cli.loop_video,
            show_stats: cli.stats,
            no_audio: cli.no_audio,
            audio_backend: self.audio_backend,
            hw_pref: self.hw_pref,
            sub_mode,
            aid: cli.aid,
            alang: cli.alang.clone(),
            sid: cli.sid,
            slang: cli.slang.clone(),
            chat,
            // Previous entry of this run > explicit option > last
            // session > default.
            speed: playback::settings::session()
                .map(|s| s.1)
                .or(cli.speed)
                .or_else(|| playback::settings::load().speed)
                .unwrap_or(1.0),
            volume: playback::settings::session()
                .map(|s| s.0)
                .or(cli.volume)
                .or_else(|| playback::settings::load().volume)
                .unwrap_or(100),
            playlist_names: if n > 1 { self.entries.iter().map(|e| source::display_name(e)).collect() } else { Vec::new() },
            playlist_loop: cli.loop_playlist && n > 1,
            resume_key: (cli.resume && !stdin_spool::is_stdin(&arg)).then(|| playback::resume::key_for(&arg)),
            auto_subs,
            playlist: (n > 1).then_some((idx, n)),
            media_name: snapshot::name_for(&arg),
        })
    }

    /// Single-entry failure: restore stderr, explain, exit 1.
    fn fail(&mut self, e: &anyhow::Error, idx: usize) -> ! {
        // If playback failed, RESTORE the original stderr before
        // printing the error: with stderr pointed at /dev/null,
        // anyhow's `Err` died silently and "rtv didn't work with some
        // videos and didn't even show an error" (typically: an
        // expired/403 yt-dlp CDN URL).
        if let Some(s) = self.saved_stderr.take() {
            s.restore();
        }
        eprintln!("error: {e:#}");
        stdin_spool::cleanup();
        if self.ff_ready && source::is_url(&self.entries[idx]) {
            eprintln!(
                "(network input: the stream URL may have expired or be \
                 geo-restricted; try again or use --verbose to see \
                 FFmpeg's details)"
            );
        }
        std::process::exit(1);
    }
}

// --- stderr silencing (safety net for logs that slip through) ---
//
// `silence()` redirects stderr to /dev/null (or NUL) and returns a
// `Saved` holding the ORIGINAL stderr so it can be RESTORED if playback
// fails. The silencing used to be irreversible → playback-time errors
// (expired CDN URL, network drop…) died in /dev/null and "rtv didn't
// work with some videos and didn't even show an error".
mod stderr_gate {
    #[cfg(unix)]
    pub struct Saved {
        old_fd: i32,
    }

    #[cfg(unix)]
    pub fn silence() -> Option<Saved> {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn dup(oldfd: i32) -> i32;
            fn dup2(oldfd: i32, newfd: i32) -> i32;
        }
        let f = std::fs::OpenOptions::new().write(true).open("/dev/null").ok()?;
        unsafe {
            let saved = dup(2);
            if saved < 0 {
                return None;
            }
            dup2(f.as_raw_fd(), 2);
            Some(Saved { old_fd: saved })
        }
    }

    #[cfg(unix)]
    impl Saved {
        pub fn restore(self) {
            extern "C" {
                fn dup2(oldfd: i32, newfd: i32) -> i32;
                fn close(fd: i32) -> i32;
            }
            unsafe {
                dup2(self.old_fd, 2);
                close(self.old_fd);
            }
        }
    }

    #[cfg(windows)]
    pub struct Saved {
        old_handle: *mut core::ffi::c_void,
    }

    // The handle only travels from main back to itself (saved and
    // restored on the same thread); Send is safe here.
    #[cfg(windows)]
    unsafe impl Send for Saved {}

    #[cfg(windows)]
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(nStdHandle: u32) -> *mut core::ffi::c_void;
        fn SetStdHandle(nStdHandle: u32, handle: *mut core::ffi::c_void) -> i32;
        fn CreateFileA(
            lpFileName: *const u8,
            dwDesiredAccess: u32,
            dwShareMode: u32,
            lpSecurityAttributes: *mut core::ffi::c_void,
            dwCreationDisposition: u32,
            dwFlagsAndAttributes: u32,
            hTemplateFile: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
    }

    #[cfg(windows)]
    const STD_ERROR_HANDLE: u32 = 0xFFFFFFF4;

    #[cfg(windows)]
    pub fn silence() -> Option<Saved> {
        use std::ptr;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const FILE_SHARE_WRITE: u32 = 0x2;
        const FILE_SHARE_READ: u32 = 0x1;
        const OPEN_EXISTING: u32 = 3;
        const INVALID_HANDLE_VALUE: isize = -1;
        unsafe {
            let old = GetStdHandle(STD_ERROR_HANDLE);
            let h = CreateFileA(
                b"NUL\0".as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null_mut(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            );
            if !h.is_null() && h as isize != INVALID_HANDLE_VALUE {
                SetStdHandle(STD_ERROR_HANDLE, h);
                Some(Saved { old_handle: old })
            } else {
                None
            }
        }
    }

    #[cfg(windows)]
    impl Saved {
        pub fn restore(self) {
            unsafe {
                SetStdHandle(STD_ERROR_HANDLE, self.old_handle);
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    pub struct Saved;

    #[cfg(not(any(unix, windows)))]
    pub fn silence() -> Option<Saved> {
        None
    }

    #[cfg(not(any(unix, windows)))]
    impl Saved {
        pub fn restore(self) {}
    }
}
