//! stretch.rs — WSOLA time-stretch for playback speed (0.5x–2x)
//! without changing the pitch.
//!
//! Runs INSIDE the audio sink (`SinkFeeder::fill`, i.e. the real-time
//! callback), so everything is preallocated in `new()`: `push`, `step`,
//! `pop` and `take_raw` never allocate or free.
//!
//! Classic WSOLA (waveform-similarity overlap-add):
//!   * frames of N = 40 ms with a periodic Hann window, output hop
//!     Ho = N/2 (50 % overlap: rise + fall = 1 exactly);
//!   * the next frame's NOMINAL start advances Ha = Ho × speed per
//!     step; the real start is searched within ±15 ms of it for the
//!     best normalized correlation with the natural continuation of
//!     the previous frame (`tail`), so the overlap-add stays in phase;
//!   * search: coarse pass (step 4, every 4th sample, mono L+R) then a
//!     ±3 sample refine at full resolution — ~100 k MACs per 20 ms.
//!
//! Entry and exit are seamless. The overlap buffer always holds the
//! falling half of the frame that started at `tail − Ho`, i.e. a
//! windowed copy of `fifo[tail..tail+Ho]`. Leaving the stretcher
//! (speed back to 1.0) therefore means: emit what's ready, then the
//! RAW samples from `tail` on (rise + fall of the same samples = the
//! samples themselves). Entering primes the overlap buffer from the
//! first Ho raw samples.
//!
//! Timing: each output block carries the media PTS of its nominal
//! position; inside a block the PTS advances `speed / rate` per output
//! frame. Discontinuities (seek, serial change, a gap in the chunk
//! PTS) are handled by the caller with `reset()`.

pub struct Wsola {
    ch: usize,
    rate: f64,
    /// Frame length (frames, even).
    n: usize,
    /// Output hop = n / 2.
    ho: usize,
    /// Search radius (frames, multiple of 4).
    search: usize,
    /// Rising half of the Hann window (len ho); the falling half is
    /// `1 - rise`.
    rise: Vec<f32>,
    /// Input FIFO, interleaved; `len` frames valid.
    fifo: Vec<f32>,
    len: usize,
    cap: usize,
    /// PTS of fifo frame 0.
    base_pts: f64,
    have_pts: bool,
    /// Falling half of the previous frame (len ho*ch).
    acc: Vec<f32>,
    primed: bool,
    /// Start of the region `acc` covers = natural next frame start.
    tail: usize,
    /// Nominal start of the next frame (fifo frames, fractional).
    nom: f64,
    /// Output block ready to be popped.
    ready: Vec<f32>,
    ready_len: usize,
    ready_off: usize,
    ready_pts: f64,
    ready_speed: f64,
}

impl Wsola {
    pub fn new(rate: u32, channels: u16) -> Self {
        let rate_f = f64::from(rate.max(8000));
        let ch = usize::from(channels.max(1));
        let n = (((rate_f * 0.040) as usize) / 8 * 8).max(64);
        let ho = n / 2;
        let search = (((rate_f * 0.015) as usize) / 4 * 4).max(8);
        // Worst case needed after compaction: search*2 + Ha(max=2·ho)
        // + n, plus slack for incremental pushes.
        let cap = 2 * search + 2 * ho + n + n;
        let rise = (0..ho)
            .map(|i| (0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / n as f64).cos()) as f32)
            .collect();
        Self {
            ch,
            rate: rate_f,
            n,
            ho,
            search,
            rise,
            fifo: vec![0.0; cap * ch],
            len: 0,
            cap,
            base_pts: 0.0,
            have_pts: false,
            acc: vec![0.0; ho * ch],
            primed: false,
            tail: 0,
            nom: 0.0,
            ready: vec![0.0; ho * ch],
            ready_len: 0,
            ready_off: 0,
            ready_pts: 0.0,
            ready_speed: 1.0,
        }
    }

    /// Drop everything (seek / serial change / timeline gap).
    pub fn reset(&mut self) {
        self.len = 0;
        self.have_pts = false;
        self.primed = false;
        self.tail = 0;
        self.nom = 0.0;
        self.ready_len = 0;
        self.ready_off = 0;
    }

    /// Holds no input and no pending output.
    pub fn is_empty(&self) -> bool {
        self.len == 0 && self.ready_off >= self.ready_len
    }

    pub fn has_ready(&self) -> bool {
        self.ready_off < self.ready_len
    }

    /// Frames that `push` can still take.
    pub fn space(&self) -> usize {
        self.cap - self.len
    }

    /// PTS right after the last pushed frame (to detect chunk gaps).
    pub fn input_end_pts(&self) -> Option<f64> {
        self.have_pts.then(|| self.base_pts + self.len as f64 / self.rate)
    }

    /// Append interleaved samples (whole frames, at most `space()`).
    pub fn push(&mut self, src: &[f32], pts_first: f64) {
        let frames = (src.len() / self.ch).min(self.space());
        if frames == 0 {
            return;
        }
        if !self.have_pts {
            self.base_pts = pts_first - self.len as f64 / self.rate;
            self.have_pts = true;
        }
        let a = self.len * self.ch;
        self.fifo[a..a + frames * self.ch].copy_from_slice(&src[..frames * self.ch]);
        self.len += frames;
    }

    fn needed(&self) -> usize {
        if !self.primed {
            self.ho
        } else {
            self.nom.ceil() as usize + self.search + self.n + 1
        }
    }

    /// Input frames still missing before the next `step` can run.
    #[cfg(test)]
    pub fn missing(&self) -> usize {
        self.needed().saturating_sub(self.len)
    }

    fn pts_at(&self, idx: f64) -> f64 {
        self.base_pts + idx / self.rate
    }

    /// Mono sample (sum of channels) at fifo frame `i`.
    #[inline]
    fn mono(&self, i: usize) -> f32 {
        let b = i * self.ch;
        self.fifo[b..b + self.ch].iter().sum()
    }

    /// Normalized correlation of the template `fifo[tail..tail+ho]`
    /// with the candidate starting at `k`, sampling every `step`.
    fn score(&self, k: usize, step: usize) -> f32 {
        let mut c = 0.0f32;
        let mut e = 1e-9f32;
        let mut j = 0;
        while j < self.ho {
            let x = self.mono(k + j);
            c += x * self.mono(self.tail + j);
            e += x * x;
            j += step;
        }
        c / e.sqrt()
    }

    /// Produce the next output block (Ho frames) if there is enough
    /// input. Returns false when more input is needed.
    pub fn step(&mut self, speed: f64) -> bool {
        if self.has_ready() {
            return true;
        }
        if self.len < self.needed() {
            return false;
        }
        let ch = self.ch;
        if !self.primed {
            for i in 0..self.ho {
                let w = 1.0 - self.rise[i];
                for c in 0..ch {
                    self.acc[i * ch + c] = self.fifo[i * ch + c] * w;
                }
            }
            self.primed = true;
            self.tail = 0;
            self.nom = 0.0;
            if self.len < self.needed() {
                return false;
            }
        }
        // --- best frame start k in [nom - S, nom + S] ---
        let nom = self.nom.round() as i64;
        let lo = (nom - self.search as i64).max(0) as usize;
        let hi = (nom + self.search as i64) as usize;
        let k = if (speed - 1.0).abs() < 1e-6 && self.tail == nom as usize {
            // Exact continuation (the only perfect match): skip the
            // search so 1.0x through the stretcher is bit-transparent.
            self.tail
        } else {
            let dist = |k: usize| (k as i64 - nom).unsigned_abs();
            let mut best = lo;
            let mut best_s = f32::MIN;
            let mut k = lo;
            while k <= hi {
                let s = self.score(k, 4);
                if s > best_s || (s == best_s && dist(k) < dist(best)) {
                    best_s = s;
                    best = k;
                }
                k += 4;
            }
            let (rlo, rhi) = (best.saturating_sub(3).max(lo), (best + 3).min(hi));
            let mut best_s = f32::MIN;
            for k in rlo..=rhi {
                let s = self.score(k, 1);
                if s > best_s {
                    best_s = s;
                    best = k;
                }
            }
            best
        };
        // --- overlap-add: ready = acc + rise·fifo[k..k+ho];
        //     acc = fall·fifo[k+ho..k+n] ---
        for i in 0..self.ho {
            let r = self.rise[i];
            let f = 1.0 - r;
            let a = (k + i) * ch;
            let b = (k + self.ho + i) * ch;
            for c in 0..ch {
                self.ready[i * ch + c] = self.acc[i * ch + c] + self.fifo[a + c] * r;
                self.acc[i * ch + c] = self.fifo[b + c] * f;
            }
        }
        self.ready_len = self.ho;
        self.ready_off = 0;
        self.ready_pts = self.pts_at(self.nom);
        self.ready_speed = speed;
        self.tail = k + self.ho;
        self.nom += self.ho as f64 * speed;
        // --- compact: keep from min(tail, nom - S) ---
        let keep = self.tail.min((self.nom - self.search as f64).max(0.0) as usize);
        if keep > 0 {
            self.fifo.copy_within(keep * ch..self.len * ch, 0);
            self.len -= keep;
            self.tail -= keep;
            self.nom -= keep as f64;
            self.base_pts += keep as f64 / self.rate;
        }
        true
    }

    /// Copy ready output into `out`. Returns (frames, PTS of the first
    /// copied frame).
    pub fn pop(&mut self, out: &mut [f32]) -> (usize, f64) {
        let ch = self.ch;
        let frames = (out.len() / ch).min(self.ready_len - self.ready_off);
        let pts = self.ready_pts + self.ready_off as f64 * self.ready_speed / self.rate;
        let a = self.ready_off * ch;
        out[..frames * ch].copy_from_slice(&self.ready[a..a + frames * ch]);
        self.ready_off += frames;
        (frames, pts)
    }

    /// Leaving the stretcher: raw samples from `tail` on (after the
    /// ready block was popped). Returns (frames, PTS of the first);
    /// resets itself once drained.
    pub fn take_raw(&mut self, out: &mut [f32]) -> (usize, f64) {
        let ch = self.ch;
        let start = if self.primed { self.tail } else { 0 };
        let frames = (out.len() / ch).min(self.len.saturating_sub(start));
        let pts = self.pts_at(start as f64);
        out[..frames * ch].copy_from_slice(&self.fifo[start * ch..(start + frames) * ch]);
        let left = self.len - start - frames;
        if left == 0 {
            self.reset();
        } else {
            // Shift so the next take starts at 0 (unprimed).
            self.fifo.copy_within((start + frames) * ch..self.len * ch, 0);
            self.base_pts += (start + frames) as f64 / self.rate;
            self.len = left;
            self.primed = false;
            self.tail = 0;
            self.nom = 0.0;
        }
        (frames, pts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f64, rate: u32, secs: f64) -> Vec<f32> {
        let n = (f64::from(rate) * secs) as usize;
        let mut v = Vec::with_capacity(n * 2);
        for i in 0..n {
            let s = (std::f64::consts::TAU * freq * i as f64 / f64::from(rate)).sin() as f32 * 0.5;
            v.push(s);
            v.push(s);
        }
        v
    }

    /// Runs `input` through the stretcher; returns output samples and
    /// the PTS of every block.
    fn run(input: &[f32], speed: f64, rate: u32) -> (Vec<f32>, Vec<f64>) {
        let mut w = Wsola::new(rate, 2);
        let mut out = Vec::new();
        let mut pts = Vec::new();
        let mut pos = 0usize; // frames consumed
        let total = input.len() / 2;
        let mut buf = vec![0f32; 4096 * 2];
        loop {
            while w.missing() > 0 && pos < total {
                let take = w.space().min(total - pos).min(300);
                w.push(&input[pos * 2..(pos + take) * 2], pos as f64 / f64::from(rate));
                pos += take;
            }
            if !w.step(speed) {
                if pos >= total {
                    break;
                }
                continue;
            }
            while w.has_ready() {
                let (f, p) = w.pop(&mut buf);
                pts.push(p);
                out.extend_from_slice(&buf[..f * 2]);
            }
        }
        (out, pts)
    }

    fn zero_crossings(v: &[f32]) -> usize {
        v.chunks(2).collect::<Vec<_>>().windows(2).filter(|w| (w[0][0] < 0.0) != (w[1][0] < 0.0)).count()
    }

    #[test]
    fn speed_one_is_transparent() {
        let rate = 48000;
        let input = sine(440.0, rate, 1.0);
        let (out, _) = run(&input, 1.0, rate);
        assert!(out.len() > input.len() / 2);
        for (i, (a, b)) in out.iter().zip(&input).enumerate() {
            assert!((a - b).abs() < 1e-5, "sample {i}: {a} vs {b}");
        }
    }

    #[test]
    fn duration_scales_and_pitch_is_kept() {
        let rate = 48000;
        let input = sine(440.0, rate, 3.0);
        for speed in [0.5, 0.75, 1.5, 2.0] {
            let (out, pts) = run(&input, speed, rate);
            let in_s = input.len() as f64 / 2.0 / f64::from(rate);
            let out_s = out.len() as f64 / 2.0 / f64::from(rate);
            // Output length ≈ input / speed (minus the search tail).
            let ratio = out_s * speed / in_s;
            assert!((0.93..=1.01).contains(&ratio), "speed {speed}: ratio {ratio}");
            // Same pitch: zero crossings per OUTPUT second ≈ 2·440.
            let zc = zero_crossings(&out) as f64 / out_s;
            assert!((zc - 880.0).abs() < 25.0, "speed {speed}: {zc} crossings/s");
            // Block PTS advance at `speed` media seconds per second.
            let blk = (pts[pts.len() - 1] - pts[1]) / (pts.len() - 2) as f64;
            let expect = speed * 0.020;
            assert!((blk - expect).abs() < 1e-3, "speed {speed}: block pts step {blk}");
        }
    }

    #[test]
    fn exit_continues_raw_from_tail() {
        let rate = 48000;
        let input = sine(300.0, rate, 0.5);
        let mut w = Wsola::new(rate, 2);
        w.push(&input[..w.space() * 2], 0.0);
        assert!(w.step(1.0));
        let mut buf = vec![0f32; 4096];
        let (f, p0) = w.pop(&mut buf);
        assert_eq!(p0, 0.0);
        // Exit: raw continues exactly where the ready block ended.
        let (g, p1) = w.take_raw(&mut buf[f * 2..]);
        assert!(g > 0);
        assert!((p1 - f as f64 / f64::from(rate)).abs() < 1e-9);
        for i in 0..(f + g) * 2 {
            assert!((buf[i] - input[i]).abs() < 1e-5, "sample {i}");
        }
    }
}
