//! stdin_spool.rs — `rtv -`: play from standard input.
//!
//! Every consumer opens its OWN AVFormatContext (track probe, audio,
//! video, subtitles, screenshots), so a plain `pipe:` input — readable
//! once — can't work. Instead:
//!
//!   1. stdin is taken over at startup: the pipe moves to a private fd
//!      and the terminal (`/dev/tty`, `CONIN$` on Windows) takes its
//!      place, so raw mode, key input and the terminal queries keep
//!      working exactly as with a file argument;
//!   2. a thread copies the pipe into an anonymous temp file (unlinked
//!      at once on Unix; removed at exit on Windows) — RAM stays flat
//!      whatever the size;
//!   3. a tiny HTTP server on 127.0.0.1 serves that file with Range
//!      support. A request for bytes that haven't arrived yet waits for
//!      them; while stdin is still open the answer is
//!      `206` + `Content-Range: bytes N-` without a length (libav reads
//!      to EOF and keeps the stream seekable); once stdin is done it's
//!      an ordinary sized 206.
//!
//! Seeks back work anywhere in what has been received; a seek forward
//! past it waits for the data (an mp4 with its index at the end plays
//! once fully received — same as any player reading a pipe).

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

struct Spool {
    state: Mutex<State>,
    cv: Condvar,
    file: File,
}

#[derive(Default)]
struct State {
    len: u64,
    done: bool,
}

static URL: OnceLock<String> = OnceLock::new();
static INPUT: Mutex<Option<File>> = Mutex::new(None);
static TEMP: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Is `arg` the stdin marker?
pub fn is_stdin(arg: &str) -> bool {
    arg == "-"
}

/// Takes the stdin pipe over and puts the terminal in its place. Call
/// once, at startup, before anything touches the terminal. Errors when
/// stdin is a terminal itself (nothing is being piped).
pub fn take_stdin() -> std::io::Result<()> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return Err(std::io::Error::other(
            "`-` reads the media from stdin, but stdin is a terminal (pipe something: `cat video.mkv | rtv -`)",
        ));
    }
    *INPUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(platform::swap_stdin()?);
    Ok(())
}

/// URL serving the spooled stdin (starts the spool on first use).
pub fn url() -> std::io::Result<String> {
    if let Some(u) = URL.get() {
        return Ok(u.clone());
    }
    let input = INPUT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .ok_or_else(|| std::io::Error::other("stdin was not taken over"))?;
    let u = start(input)?;
    let _ = URL.set(u.clone());
    Ok(u)
}

/// Removes the temp file (Windows; on Unix it's already unlinked).
pub fn cleanup() {
    if let Some(p) = TEMP.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = std::fs::remove_file(p);
    }
}

fn start(mut input: File) -> std::io::Result<String> {
    let path = std::env::temp_dir().join(format!("rtv-stdin-{}.bin", std::process::id()));
    let mut writer = std::fs::OpenOptions::new().read(true).write(true).create_new(true).open(&path)?;
    let file = File::open(&path)?;
    if cfg!(unix) {
        let _ = std::fs::remove_file(&path); // the handles keep it alive
    } else {
        *TEMP.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
    }
    let spool = Arc::new(Spool { state: Mutex::new(State::default()), cv: Condvar::new(), file });

    let sp = spool.clone();
    std::thread::Builder::new().name("rtv-stdin".into()).spawn(move || {
        let mut buf = vec![0u8; 1 << 16];
        loop {
            match input.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if writer.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    let mut st = sp.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.len += n as u64;
                    sp.cv.notify_all();
                }
            }
        }
        let _ = writer.flush();
        sp.state.lock().unwrap_or_else(|e| e.into_inner()).done = true;
        sp.cv.notify_all();
    })?;

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    std::thread::Builder::new().name("rtv-stdin-srv".into()).spawn(move || {
        for conn in listener.incoming().flatten() {
            let sp = spool.clone();
            let _ = std::thread::Builder::new().name("rtv-stdin-conn".into()).spawn(move || {
                let _ = serve(conn, &sp);
            });
        }
    })?;
    Ok(format!("http://127.0.0.1:{port}/stdin"))
}

/// Parses `Range: bytes=A-[B]` → (A, Some(B)).
fn parse_range(v: &str) -> Option<(u64, Option<u64>)> {
    let r = v.trim().strip_prefix("bytes=")?;
    let (a, b) = r.split_once('-')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()))
}

fn serve(conn: TcpStream, sp: &Spool) -> std::io::Result<()> {
    let mut rd = BufReader::new(conn.try_clone()?);
    let mut range = None;
    let mut first = true;
    let mut head_req = false;
    loop {
        let mut line = String::new();
        if rd.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let l = line.trim_end();
        if first {
            head_req = l.starts_with("HEAD ");
            first = false;
        } else if l.is_empty() {
            break;
        } else if let Some((k, v)) = l.split_once(':') {
            if k.eq_ignore_ascii_case("range") {
                range = parse_range(v);
            }
        }
    }
    let (off, end_req) = range.unwrap_or((0, None));
    // Wait until there is something at `off` (or stdin ended).
    let (len, done) = {
        let mut st = sp.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.len <= off && !st.done {
            st = sp.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        (st.len, st.done)
    };
    let mut out = conn;
    if done && off >= len && len > 0 {
        write!(out, "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        return Ok(());
    }
    let mut stop = u64::MAX; // exclusive end
    if done {
        let last = end_req.unwrap_or(len.saturating_sub(1)).min(len.saturating_sub(1));
        stop = last + 1;
        if range.is_some() {
            write!(
                out,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {off}-{last}/{len}\r\nContent-Length: {}\r\n",
                stop - off
            )?;
        } else {
            write!(out, "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\n")?;
        }
    } else {
        // Still arriving: no total yet. "bytes N-" (no slash) keeps
        // libav's offset right and its file size unknown.
        if let Some(e) = end_req {
            stop = e + 1;
        }
        write!(out, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {off}-\r\n")?;
    }
    write!(out, "Accept-Ranges: bytes\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n")?;
    if head_req {
        return Ok(());
    }
    let mut pos = off;
    let mut buf = vec![0u8; 1 << 16];
    while pos < stop {
        let (avail, done) = {
            let mut st = sp.state.lock().unwrap_or_else(|e| e.into_inner());
            while st.len <= pos && !st.done {
                st = sp.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            (st.len, st.done)
        };
        if pos >= avail && done {
            break;
        }
        let want = (avail.min(stop) - pos).min(buf.len() as u64) as usize;
        let n = platform::read_at(&sp.file, &mut buf[..want], pos)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        pos += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
mod platform {
    use std::fs::File;
    use std::os::unix::fs::FileExt;
    use std::os::unix::io::FromRawFd;

    extern "C" {
        fn dup(fd: i32) -> i32;
        fn dup2(old: i32, new: i32) -> i32;
        fn close(fd: i32) -> i32;
    }

    /// Moves the stdin pipe to a new fd and puts /dev/tty on fd 0.
    pub fn swap_stdin() -> std::io::Result<File> {
        let fd = unsafe { dup(0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if let Ok(tty) = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty") {
            use std::os::unix::io::AsRawFd;
            unsafe {
                dup2(tty.as_raw_fd(), 0);
            }
        } else {
            // No terminal at all (e.g. `--info`): just detach fd 0.
            unsafe {
                close(0);
            }
        }
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    pub fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
        f.read_at(buf, off)
    }
}

#[cfg(windows)]
mod platform {
    use std::fs::File;
    use std::os::windows::fs::FileExt;
    use std::os::windows::io::{FromRawHandle, IntoRawHandle};

    extern "system" {
        // Same signature as main.rs / terminfo.rs.
        fn GetStdHandle(n: u32) -> *mut core::ffi::c_void;
        fn SetStdHandle(n: u32, h: *mut core::ffi::c_void) -> i32;
    }
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;

    /// Keeps the stdin pipe handle and makes the console (CONIN$) the
    /// standard input.
    pub fn swap_stdin() -> std::io::Result<File> {
        let h = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if h.is_null() || h as isize == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let pipe = unsafe { File::from_raw_handle(h) };
        if let Ok(con) = std::fs::OpenOptions::new().read(true).write(true).open("CONIN$") {
            unsafe {
                SetStdHandle(STD_INPUT_HANDLE, con.into_raw_handle());
            }
        }
        Ok(pipe)
    }

    pub fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
        f.seek_read(buf, off)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_header() {
        assert_eq!(parse_range(" bytes=100-"), Some((100, None)));
        assert_eq!(parse_range("bytes=0-499"), Some((0, Some(499))));
        assert_eq!(parse_range("items=1-2"), None);
    }
}
