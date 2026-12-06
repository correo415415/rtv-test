//! Twitch chat for live channels (`--chat`): anonymous, read-only IRC.
//!
//! Twitch lets anyone read a channel's chat over plain IRC with a
//! `justinfanNNNN` nick and no password — the same thing the web
//! player's embedded chat does when logged out. A background thread
//! (`rtv-chat`) keeps the connection (reconnecting with back-off) and
//! appends messages to a shared ring; the frontends poll `generation()`
//! and repaint only when it changed.
//!
//! SECURITY: chat text is untrusted and goes straight to the terminal,
//! so every control character (C0, DEL, C1 — which includes ESC and
//! the 8-bit CSI) is stripped in `sanitize` before it's stored.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const HOST: &str = "irc.chat.twitch.tv:6667";
/// Messages kept (a busy channel does ~10-50/s; the panel shows the
/// last screenful anyway).
const MAX_MSGS: usize = 200;

#[derive(Clone, Debug, PartialEq)]
pub struct ChatMsg {
    pub nick: String,
    pub color: (u8, u8, u8),
    pub text: String,
    /// /me message ("* nick text", whole line in the nick color).
    pub action: bool,
}

struct State {
    msgs: VecDeque<ChatMsg>,
    generation: u64,
    status: String,
}

pub struct Chat {
    pub channel: String,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
}

impl Chat {
    /// Starts the reader thread for `channel` (login, lowercase).
    pub fn start(channel: &str) -> Chat {
        let state = Arc::new(Mutex::new(State {
            msgs: VecDeque::new(),
            generation: 1,
            status: "connecting…".into(),
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (st, sp, ch) = (state.clone(), stop.clone(), channel.to_string());
        let _ = thread::Builder::new()
            .name("rtv-chat".into())
            .spawn(move || reader_loop(&ch, &st, &sp));
        Chat {
            channel: channel.to_string(),
            state,
            stop,
        }
    }

    /// Bumped on every new message / status change.
    pub fn generation(&self) -> u64 {
        self.state.lock().map(|s| s.generation).unwrap_or(0)
    }

    /// Status text and the newest `n` messages (oldest first).
    pub fn snapshot(&self, n: usize) -> (String, Vec<ChatMsg>) {
        match self.state.lock() {
            Ok(s) => {
                let skip = s.msgs.len().saturating_sub(n);
                (s.status.clone(), s.msgs.iter().skip(skip).cloned().collect())
            }
            Err(_) => (String::new(), Vec::new()),
        }
    }
}

impl Drop for Chat {
    fn drop(&mut self) {
        // The thread notices within its 1 s read timeout; nobody waits.
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn set_status(state: &Mutex<State>, s: &str) {
    if let Ok(mut st) = state.lock() {
        if st.status != s {
            st.status = s.to_string();
            st.generation += 1;
        }
    }
}

fn reader_loop(channel: &str, state: &Mutex<State>, stop: &AtomicBool) {
    let mut backoff = 1u64;
    while !stop.load(Ordering::Relaxed) {
        set_status(state, "connecting…");
        match session(channel, state, stop) {
            Ok(()) => backoff = 1, // RECONNECT request or stop
            Err(e) => {
                set_status(state, &format!("offline ({e}), retrying…"));
                backoff = (backoff * 2).min(30);
            }
        }
        for _ in 0..backoff {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_secs(1));
        }
    }
}

/// One connection. Ok(()) = server asked to reconnect, or stop.
fn session(channel: &str, state: &Mutex<State>, stop: &AtomicBool) -> std::io::Result<()> {
    let addr = HOST
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::other("no address"))?;
    let mut sock = TcpStream::connect_timeout(&addr, Duration::from_secs(10))?;
    sock.set_read_timeout(Some(Duration::from_secs(1)))?;
    let nick = format!("justinfan{}", 10000 + std::process::id() % 80000);
    write!(
        sock,
        "CAP REQ :twitch.tv/tags\r\nPASS SCHMOOPIIE\r\nNICK {nick}\r\nJOIN #{channel}\r\n"
    )?;
    let mut pending: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    // Silence watchdog: Twitch PINGs every ~5 min; nothing at all for
    // 6 min means a dead connection.
    let mut idle = 0u32;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let n = match sock.read(&mut buf) {
            Ok(0) => return Err(std::io::Error::other("closed")),
            Ok(n) => n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                idle += 1;
                if idle > 360 {
                    return Err(std::io::Error::other("timeout"));
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        idle = 0;
        pending.extend_from_slice(&buf[..n]);
        while let Some(pos) = pending.windows(2).position(|w| w == b"\r\n") {
            let line = String::from_utf8_lossy(&pending[..pos]).into_owned();
            pending.drain(..pos + 2);
            match parse_line(&line) {
                Line::Ping(arg) => write!(sock, "PONG :{arg}\r\n")?,
                Line::Joined => set_status(state, "live"),
                Line::Reconnect => return Ok(()),
                Line::Msg(m) => {
                    if let Ok(mut st) = state.lock() {
                        st.msgs.push_back(m);
                        while st.msgs.len() > MAX_MSGS {
                            st.msgs.pop_front();
                        }
                        st.generation += 1;
                    }
                }
                Line::Other => {}
            }
        }
        if pending.len() > 64 * 1024 {
            pending.clear(); // garbage without line breaks
        }
    }
}

#[derive(Debug, PartialEq)]
enum Line {
    Ping(String),
    Joined,
    Reconnect,
    Msg(ChatMsg),
    Other,
}

fn parse_line(line: &str) -> Line {
    let mut rest = line;
    let mut tags = "";
    if let Some(r) = rest.strip_prefix('@') {
        let (t, r) = r.split_once(' ').unwrap_or((r, ""));
        tags = t;
        rest = r;
    }
    let mut prefix = "";
    if let Some(r) = rest.strip_prefix(':') {
        let (p, r) = r.split_once(' ').unwrap_or((r, ""));
        prefix = p;
        rest = r;
    }
    let (cmd, params) = rest.split_once(' ').unwrap_or((rest, ""));
    match cmd {
        "PING" => Line::Ping(params.trim_start_matches(':').to_string()),
        "RECONNECT" => Line::Reconnect,
        "366" => Line::Joined, // end of NAMES = JOIN done
        "PRIVMSG" => {
            let Some((_, text)) = params.split_once(" :") else {
                return Line::Other;
            };
            let login = prefix.split('!').next().unwrap_or("");
            let mut nick = String::new();
            let mut color = None;
            for kv in tags.split(';') {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                match k {
                    "display-name" if !v.is_empty() => nick = unescape_tag(v),
                    "color" => color = parse_hex(v),
                    _ => {}
                }
            }
            if nick.is_empty() {
                nick = login.to_string();
            }
            let (text, action) = match text
                .strip_prefix("\u{1}ACTION ")
                .map(|t| t.trim_end_matches('\u{1}'))
            {
                Some(t) => (t, true),
                None => (text, false),
            };
            let nick = sanitize(&nick);
            let color = readable(color.unwrap_or_else(|| default_color(&nick)));
            Line::Msg(ChatMsg {
                nick,
                color,
                text: sanitize(text),
                action,
            })
        }
        _ => Line::Other,
    }
}

/// IRCv3 tag value escapes (`\s` = space etc.).
fn unescape_tag(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('s') => out.push(' '),
                Some(':') => out.push(';'),
                Some('\\') => out.push('\\'),
                Some(_) | None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Drops every control character (C0 incl. ESC, DEL, C1 incl. the
/// 8-bit CSI U+009B): chat text must never reach the terminal as an
/// escape sequence. Tabs become spaces.
pub fn sanitize(s: &str) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\t' => Some(' '),
            c if c.is_control() => None,
            // Bidi overrides could visually reorder the rest of the line.
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => None,
            c => Some(c),
        })
        .collect()
}

fn parse_hex(v: &str) -> Option<(u8, u8, u8)> {
    let h = v.strip_prefix('#')?;
    if h.len() != 6 {
        return None;
    }
    let n = u32::from_str_radix(h, 16).ok()?;
    Some(((n >> 16) as u8, (n >> 8) as u8, n as u8))
}

/// Twitch's default name colors, picked by a hash of the nick for
/// users who never chose one.
fn default_color(nick: &str) -> (u8, u8, u8) {
    const P: [(u8, u8, u8); 15] = [
        (0xFF, 0x00, 0x00), (0x00, 0x00, 0xFF), (0x00, 0x80, 0x00), (0xB2, 0x22, 0x22),
        (0xFF, 0x7F, 0x50), (0x9A, 0xCD, 0x32), (0xFF, 0x45, 0x00), (0x2E, 0x8B, 0x57),
        (0xDA, 0xA5, 0x20), (0xD2, 0x69, 0x1E), (0x5F, 0x9E, 0xA0), (0x1E, 0x90, 0xFF),
        (0xFF, 0x69, 0xB4), (0x8A, 0x2B, 0xE2), (0x00, 0xFF, 0x7F),
    ];
    let h = nick.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    P[h as usize % P.len()]
}

/// Lifts colors that would be unreadable on a dark terminal (navy,
/// dark green…) toward white, like the web chat's dark mode does.
fn readable((r, g, b): (u8, u8, u8)) -> (u8, u8, u8) {
    let lum = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
    if lum >= 110.0 {
        return (r, g, b);
    }
    let k = (110.0 - lum) / (255.0 - lum).max(1.0);
    let up = |c: u8| (c as f32 + (255.0 - c as f32) * k).round().min(255.0) as u8;
    (up(r), up(g), up(b))
}

/// Word-wraps one message to `width` cells. Each output line is
/// (styled text with SGR escapes, visible width ≤ width).
pub fn wrap_msg(m: &ChatMsg, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let width = width.max(4);
    let (r, g, b) = m.color;
    let nick_sgr = format!("\x1b[1;38;2;{r};{g};{b}m");
    let body_sgr = if m.action {
        format!("\x1b[0;38;2;{r};{g};{b}m")
    } else {
        "\x1b[0m".to_string()
    };
    // Visible tokens: (text, is_nick). Nick and body wrap together.
    let head = if m.action {
        format!("* {} ", m.nick)
    } else {
        format!("{}: ", m.nick)
    };
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    let mut in_nick = true;
    cur.push_str(&nick_sgr);
    let flush = |cur: &mut String, cur_w: &mut usize, lines: &mut Vec<String>, in_nick: bool| {
        lines.push(std::mem::take(cur));
        *cur_w = 0;
        cur.push_str(if in_nick { &nick_sgr } else { &body_sgr });
    };
    let mut push_word = |word: &str, nick: bool, cur: &mut String, cur_w: &mut usize, lines: &mut Vec<String>| {
        if !nick && in_nick {
            cur.push_str(&body_sgr);
            in_nick = false;
        }
        let ww: usize = word.chars().map(|c| c.width().unwrap_or(0)).sum();
        let trimmed_w = ww - word.ends_with(' ') as usize;
        if *cur_w > 0 && *cur_w + trimmed_w > width {
            flush(cur, cur_w, lines, in_nick);
            if word == " " {
                return;
            }
        }
        for c in word.chars() {
            let cw = c.width().unwrap_or(0);
            if *cur_w + cw > width {
                if c == ' ' {
                    continue;
                }
                flush(cur, cur_w, lines, in_nick);
            }
            cur.push(c);
            *cur_w += cw;
        }
    };
    for w in head.split_inclusive(' ') {
        push_word(w, true, &mut cur, &mut cur_w, &mut lines);
    }
    for w in m.text.split_inclusive(' ') {
        push_word(w, false, &mut cur, &mut cur_w, &mut lines);
    }
    if cur_w > 0 {
        lines.push(cur);
    }
    lines
}

/// The panel's rows (top to bottom, exactly `height` of them): a
/// header, then the newest messages that fit, bottom-aligned.
pub fn panel_lines(chat: &Chat, width: usize, height: usize) -> Vec<String> {
    let (status, msgs) = chat.snapshot(height.max(1));
    let mut body: Vec<String> = Vec::new();
    for m in msgs.iter().rev() {
        let mut l = wrap_msg(m, width);
        if body.len() + l.len() > height.saturating_sub(1) {
            break;
        }
        l.reverse();
        body.extend(l);
    }
    body.reverse();
    let header = format!("#{} · {}", chat.channel, status);
    let (header, _) = crate::renderer::truncate_to_width(&header, width);
    let mut out = Vec::with_capacity(height);
    out.push(format!("\x1b[0;2m{header}"));
    for _ in 0..height.saturating_sub(1 + body.len()) {
        out.push(String::new());
    }
    out.extend(body);
    out.truncate(height);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_privmsg_with_tags() {
        let l = "@badge-info=;color=#1E90FF;display-name=Some\\sOne;emotes= :someone!someone@someone.tmi.twitch.tv PRIVMSG #chan :hello there";
        match parse_line(l) {
            Line::Msg(m) => {
                assert_eq!(m.nick, "Some One");
                assert_eq!(m.text, "hello there");
                assert!(!m.action);
            }
            other => panic!("{other:?}"),
        }
        let l = ":bob!bob@bob.tmi.twitch.tv PRIVMSG #chan :\u{1}ACTION waves\u{1}";
        match parse_line(l) {
            Line::Msg(m) => {
                assert_eq!((m.nick.as_str(), m.text.as_str(), m.action), ("bob", "waves", true));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(parse_line("PING :tmi.twitch.tv"), Line::Ping("tmi.twitch.tv".into()));
        assert_eq!(parse_line(":tmi.twitch.tv RECONNECT"), Line::Reconnect);
    }

    #[test]
    fn strips_terminal_escapes() {
        let evil = "hi\x1b[2J\x1b]52;c;AAAA\x07\u{9b}31m\u{202E}x\r\n";
        let s = sanitize(evil);
        assert!(!s.chars().any(|c| c.is_control()));
        assert_eq!(s, "hi[2J]52;c;AAAA31mx");
    }

    #[test]
    fn wraps_within_width() {
        use unicode_width::UnicodeWidthStr;
        let m = ChatMsg {
            nick: "nick".into(),
            color: (200, 200, 200),
            text: "a fairly long message with averyveryverylongwordthatdoesnotfit 日本語の文字".into(),
            action: false,
        };
        let strip = |s: &str| {
            let mut out = String::new();
            let mut esc = false;
            for c in s.chars() {
                if c == '\x1b' {
                    esc = true;
                } else if esc {
                    if c == 'm' {
                        esc = false;
                    }
                } else {
                    out.push(c);
                }
            }
            out
        };
        let lines = wrap_msg(&m, 12);
        assert!(lines.len() > 3);
        let joined: String = lines.iter().map(|l| strip(l)).collect::<Vec<_>>().join("|");
        for l in &lines {
            assert!(strip(l).width() <= 12, "{joined}");
        }
        assert!(joined.starts_with("nick: a |fairly long |"), "{joined}");
        assert!(joined.ends_with("|日本語の文字"), "{joined}");
    }
}
