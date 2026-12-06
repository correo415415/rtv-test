//! mediakeys.rs — desktop media controls: MPRIS on Linux (play/pause
//! keys, GNOME/KDE media widgets, `playerctl`), System Media Transport
//! Controls on Windows (keyboard media keys, the volume flyout).
//!
//! Both frontends poll [`MediaKeys::poll`] once per loop iteration and
//! report state with [`MediaKeys::update`] (cheap: only sends when the
//! play state changes or the position jumps). Failure to register
//! (no session bus, headless CI…) just means no media keys: playback
//! never depends on it. `RTV_NO_MEDIA_KEYS=1` turns it off.
//!
//! Windows: SMTC wants a window — a hidden one is created on its own
//! thread (with a message pump), for both frontends.
//!
//! One registration per process ([`with`]): playlist entries reuse it
//! (re-registering the D-Bus name per entry would race the release of
//! the previous one).

/// What a media key asks for, already in rtv's terms.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaCmd {
    Toggle,
    Play,
    Pause,
    Next,
    Prev,
    Stop,
    /// Relative seek in seconds.
    SeekBy(f64),
    /// Absolute position in seconds.
    SetPosition(f64),
}

#[cfg(any(windows, all(target_os = "linux", not(target_os = "android"))))]
mod imp {
    use super::MediaCmd;
    use crossbeam_channel::{unbounded, Receiver};
    use souvlaki::{MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig, SeekDirection};
    use std::time::Duration;

    pub struct MediaKeys {
        controls: MediaControls,
        rx: Receiver<MediaCmd>,
        last: Option<(bool, f64, std::time::Instant)>,
    }

    impl MediaKeys {
        /// Registers with the desktop.
        pub fn start() -> Option<Self> {
            if std::env::var_os("RTV_NO_MEDIA_KEYS").is_some() {
                return None;
            }
            #[cfg(windows)]
            let hwnd = Some(super::win::hidden_window()?);
            #[cfg(not(windows))]
            let hwnd = None;
            let dbus_name = format!("rtv.instance{}", std::process::id());
            let cfg = PlatformConfig { display_name: "rtv", dbus_name: &dbus_name, hwnd };
            let mut controls = MediaControls::new(cfg).ok()?;
            let (tx, rx) = unbounded();
            controls
                .attach(move |ev: MediaControlEvent| {
                    let cmd = match ev {
                        MediaControlEvent::Toggle => MediaCmd::Toggle,
                        MediaControlEvent::Play => MediaCmd::Play,
                        MediaControlEvent::Pause => MediaCmd::Pause,
                        MediaControlEvent::Next => MediaCmd::Next,
                        MediaControlEvent::Previous => MediaCmd::Prev,
                        MediaControlEvent::Stop | MediaControlEvent::Quit => MediaCmd::Stop,
                        MediaControlEvent::Seek(SeekDirection::Forward) => MediaCmd::SeekBy(5.0),
                        MediaControlEvent::Seek(SeekDirection::Backward) => MediaCmd::SeekBy(-5.0),
                        MediaControlEvent::SeekBy(d, by) => {
                            let s = by.as_secs_f64();
                            MediaCmd::SeekBy(if d == SeekDirection::Forward { s } else { -s })
                        }
                        MediaControlEvent::SetPosition(MediaPosition(p)) => MediaCmd::SetPosition(p.as_secs_f64()),
                        _ => return,
                    };
                    let _ = tx.send(cmd);
                })
                .ok()?;
            Some(Self { controls, rx, last: None })
        }

        pub fn poll(&self) -> Vec<MediaCmd> {
            self.rx.try_iter().collect()
        }

        /// Title and duration of the current entry.
        pub fn set_media(&mut self, title: &str, duration: f64) {
            let duration = (duration.is_finite() && duration > 0.0).then(|| Duration::from_secs_f64(duration));
            let _ = self.controls.set_metadata(MediaMetadata { title: Some(title), duration, ..Default::default() });
            self.last = None;
        }

        /// Play state and position; sent only on a state change or a
        /// position jump (players extrapolate in between).
        pub fn update(&mut self, playing: bool, pos: f64, now: std::time::Instant) {
            let pos = if pos.is_finite() { pos.max(0.0) } else { 0.0 };
            if let Some((was_playing, at_pos, t0)) = self.last {
                let el = if was_playing { now.duration_since(t0).as_secs_f64() } else { 0.0 };
                if was_playing == playing && (at_pos + el - pos).abs() <= 1.5 {
                    return;
                }
            }
            self.last = Some((playing, pos, now));
            let progress = Some(MediaPosition(Duration::from_secs_f64(pos)));
            let pb = if playing { MediaPlayback::Playing { progress } } else { MediaPlayback::Paused { progress } };
            let _ = self.controls.set_playback(pb);
        }
    }
}

#[cfg(not(any(windows, all(target_os = "linux", not(target_os = "android")))))]
mod imp {
    use super::MediaCmd;

    /// No media-control integration on this platform.
    pub struct MediaKeys;

    impl MediaKeys {
        pub fn start() -> Option<Self> {
            None
        }
        pub fn poll(&self) -> Vec<MediaCmd> {
            Vec::new()
        }
        pub fn set_media(&mut self, _title: &str, _duration: f64) {}
        pub fn update(&mut self, _playing: bool, _pos: f64, _now: std::time::Instant) {}
    }
}

pub use imp::MediaKeys;

static KEYS: std::sync::Mutex<Option<Option<MediaKeys>>> = std::sync::Mutex::new(None);

/// Runs `f` on this process's media controls (registered on first
/// use). None when unavailable.
pub fn with<R>(f: impl FnOnce(&mut MediaKeys) -> R) -> Option<R> {
    let mut g = KEYS.lock().unwrap_or_else(|e| e.into_inner());
    g.get_or_insert_with(MediaKeys::start).as_mut().map(f)
}

/// Windows: a hidden top-level window (never shown) with its own
/// message pump, for SMTC in terminal mode.
#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    #[repr(C)]
    struct WndClassExW {
        cb_size: u32,
        style: u32,
        wnd_proc: unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize,
        cls_extra: i32,
        wnd_extra: i32,
        instance: *mut c_void,
        icon: *mut c_void,
        cursor: *mut c_void,
        background: *mut c_void,
        menu_name: *const u16,
        class_name: *const u16,
        icon_sm: *mut c_void,
    }
    #[repr(C)]
    struct Msg {
        hwnd: *mut c_void,
        message: u32,
        wparam: usize,
        lparam: isize,
        time: u32,
        pt: [i32; 2],
        private: u32,
    }
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn RegisterClassExW(c: *const WndClassExW) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class: *const u16,
            title: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: *mut c_void,
            menu: *mut c_void,
            instance: *mut c_void,
            param: *mut c_void,
        ) -> *mut c_void;
        fn DefWindowProcW(h: *mut c_void, m: u32, w: usize, l: isize) -> isize;
        fn GetMessageW(m: *mut Msg, h: *mut c_void, min: u32, max: u32) -> i32;
        fn TranslateMessage(m: *const Msg) -> i32;
        fn DispatchMessageW(m: *const Msg) -> isize;
    }

    unsafe extern "system" fn proc_(h: *mut c_void, m: u32, w: usize, l: isize) -> isize {
        unsafe { DefWindowProcW(h, m, w, l) }
    }

    pub fn hidden_window() -> Option<*mut c_void> {
        let (tx, rx) = std::sync::mpsc::channel::<usize>();
        std::thread::Builder::new()
            .name("rtv-smtc-window".into())
            .spawn(move || unsafe {
                let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
                let class = wide("rtv-smtc");
                let title = wide("rtv");
                let inst = GetModuleHandleW(std::ptr::null());
                let wc = WndClassExW {
                    cb_size: std::mem::size_of::<WndClassExW>() as u32,
                    style: 0,
                    wnd_proc: proc_,
                    cls_extra: 0,
                    wnd_extra: 0,
                    instance: inst,
                    icon: std::ptr::null_mut(),
                    cursor: std::ptr::null_mut(),
                    background: std::ptr::null_mut(),
                    menu_name: std::ptr::null(),
                    class_name: class.as_ptr(),
                    icon_sm: std::ptr::null_mut(),
                };
                RegisterClassExW(&wc);
                // WS_OVERLAPPEDWINDOW, never shown.
                let h = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    title.as_ptr(),
                    0x00CF_0000,
                    0,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    inst,
                    std::ptr::null_mut(),
                );
                let _ = tx.send(h as usize);
                if h.is_null() {
                    return;
                }
                let mut msg: Msg = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .ok()?;
        let h = rx.recv_timeout(std::time::Duration::from_secs(2)).ok()?;
        (h != 0).then_some(h as *mut c_void)
    }
}
