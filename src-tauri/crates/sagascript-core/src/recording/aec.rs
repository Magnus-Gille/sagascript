//! Offline adaptive acoustic echo cancellation for two-track recordings (SAGA-309).
//!
//! When a meeting is recorded without headphones, the microphone track (`near`)
//! captures both the local speaker and delayed, reverberant loudspeaker bleed
//! from the system-audio track (`far`). This module implements a pure-Rust,
//! deterministic, bounded-memory waveform-domain echo canceller:
//!
//! 1. **Coarse delay estimation**: decimated, pre-emphasized normalized
//!    cross-correlation across far-end-active frames searches `0..=max_delay_ms`
//!    (default 100 ms) and refines around the peak at full sample rate. A small
//!    causal pre-delay margin keeps early energy inside the FIR span.
//! 2. **Two-path PBFDAF**: a Partitioned Block Frequency-Domain Adaptive Filter
//!    with overlap-save and gradient constraint runs a background (shadow)
//!    filter and a foreground (output) filter. The foreground outputs strictly
//!    linear subtraction `e = d - y_hat`, preserving near-end speech during
//!    double-talk without nonlinear gating or voice deletion.
//! 3. **Double-talk protection (DTD)**: Geigel energy checks plus
//!    post-convergence residual-to-echo and error-to-mic correlation freeze
//!    shadow updates during strong near-end speech, while the two-path gate
//!    copies `shadow -> foreground` only on sustained residual energy reduction.
//!
//! If no acoustic coupling is detected (e.g. headphones or silent far-end), the
//! microphone signal is returned unchanged with `echo_detected = false`.

use std::f64::consts::TAU;

use crate::audio::resample::TARGET_SAMPLE_RATE;

/// Overlap-save hop size (16 ms at 16 kHz).
const BLOCK_SIZE: usize = 256;
/// FFT size (`2 * BLOCK_SIZE`).
const FFT_SIZE: usize = BLOCK_SIZE * 2;
/// Unique Hermitian-symmetric bins (`0..=BLOCK_SIZE`).
const NUM_BINS: usize = BLOCK_SIZE + 1;
/// Decimation factor used in coarse delay estimation (16 kHz -> 4 kHz).
const DELAY_DECIM: usize = 4;
/// Frame length in milliseconds for selecting far-end-active delay windows.
const DELAY_FRAME_MS: usize = 250;
/// Maximum number of active frames included in coarse delay estimation (20 s).
const MAX_DELAY_FRAMES: usize = 80;
/// Minimum RMS for a frame or block to be treated as containing signal.
const SILENCE_RMS: f64 = 1e-3;
/// Small floor to prevent division by zero.
const EPS: f64 = 1e-12;
/// Hard cap on partition count (32 * 256 = 8192 taps = 512 ms at 16 kHz).
const MAX_PARTITIONS: usize = 32;
/// Minimum acceptable normalized cross-correlation peak to treat tracks as coupled.
pub const DEFAULT_MIN_ECHO_CORRELATION: f64 = 0.12;

/// Configuration for offline adaptive echo cancellation.
#[derive(Debug, Clone, PartialEq)]
pub struct AecConfig {
    /// Sample rate of both input tracks in Hz.
    pub sample_rate: u32,
    /// Maximum speaker-to-microphone acoustic delay searched in milliseconds.
    pub max_delay_ms: u32,
    /// Adaptive FIR tail length in milliseconds.
    pub filter_length_ms: u32,
    /// Causal pre-delay margin subtracted from the detected peak lag.
    pub pre_delay_ms: u32,
    /// Normalized cross-correlation threshold below which echo cancellation is skipped.
    pub min_echo_correlation: f64,
}

impl Default for AecConfig {
    fn default() -> Self {
        Self {
            sample_rate: TARGET_SAMPLE_RATE,
            max_delay_ms: 100,
            filter_length_ms: 96,
            pre_delay_ms: 8,
            min_echo_correlation: DEFAULT_MIN_ECHO_CORRELATION,
        }
    }
}

/// Diagnostic summary produced by [`cancel_echo`].
#[derive(Debug, Clone, PartialEq)]
pub struct AecReport {
    /// Coarse lag applied to align `far` with `near`, in samples.
    pub estimated_delay_samples: usize,
    /// Coarse lag applied to align `far` with `near`, in milliseconds.
    pub estimated_delay_ms: f64,
    /// Peak normalized cross-correlation found during delay estimation (`[0, 1]`).
    pub delay_correlation: f64,
    /// Whether echo coupling exceeded the threshold and filtering was applied.
    pub echo_detected: bool,
    /// Estimated energy reduction on far-end-active blocks, in dB (`>= 0`).
    pub attenuation_db: f64,
    /// Fraction of far-end-active blocks where double-talk detection froze adaptation.
    pub double_talk_fraction: f64,
    /// Effective adaptive FIR length in samples.
    pub filter_len: usize,
}

/// Output of offline echo cancellation.
#[derive(Debug, Clone)]
pub struct AecResult {
    /// Microphone signal after echo cancellation (same length as `near`).
    pub cleaned: Vec<f32>,
    /// Diagnostics describing delay estimation and filter behavior.
    pub report: AecReport,
}

#[derive(Debug, Clone, Copy, Default)]
struct Complex {
    re: f64,
    im: f64,
}

impl Complex {
    fn new(re: f64, im: f64) -> Self {
        Self { re, im }
    }

    fn mul(self, rhs: Self) -> Self {
        Self {
            re: self.re * rhs.re - self.im * rhs.im,
            im: self.re * rhs.im + self.im * rhs.re,
        }
    }

    fn conj_mul(self, rhs: Self) -> Self {
        // conj(self) * rhs
        Self {
            re: self.re * rhs.re + self.im * rhs.im,
            im: self.re * rhs.im - self.im * rhs.re,
        }
    }

    fn norm_sq(self) -> f64 {
        self.re * self.re + self.im * self.im
    }
}

/// Minimal in-place iterative radix-2 Cooley-Tukey FFT with precomputed twiddles.
struct Radix2Fft {
    n: usize,
    bit_rev: Vec<usize>,
    twiddles: Vec<Complex>,
    scratch: Vec<Complex>,
}

impl Radix2Fft {
    fn new(n: usize) -> Self {
        let mut bit_rev = vec![0usize; n];
        let bits = n.trailing_zeros();
        for (i, slot) in bit_rev.iter_mut().enumerate() {
            let mut x = i;
            let mut r = 0usize;
            for _ in 0..bits {
                r = (r << 1) | (x & 1);
                x >>= 1;
            }
            *slot = r;
        }
        let mut twiddles = Vec::with_capacity(n / 2);
        for k in 0..(n / 2) {
            let angle = -TAU * (k as f64) / (n as f64);
            twiddles.push(Complex::new(angle.cos(), angle.sin()));
        }
        Self {
            n,
            bit_rev,
            twiddles,
            scratch: vec![Complex::default(); n],
        }
    }

    fn transform(&mut self, inverse: bool) {
        let n = self.n;
        for i in 0..n {
            let j = self.bit_rev[i];
            if i < j {
                self.scratch.swap(i, j);
            }
        }
        let mut len = 2usize;
        while len <= n {
            let half = len / 2;
            let step = n / len;
            let mut base = 0usize;
            while base < n {
                for k in 0..half {
                    let mut tw = self.twiddles[k * step];
                    if inverse {
                        tw.im = -tw.im;
                    }
                    let u = self.scratch[base + k];
                    let v = self.scratch[base + k + half].mul(tw);
                    self.scratch[base + k] = Complex::new(u.re + v.re, u.im + v.im);
                    self.scratch[base + k + half] = Complex::new(u.re - v.re, u.im - v.im);
                }
                base += len;
            }
            len *= 2;
        }
        if inverse {
            let scale = 1.0 / (n as f64);
            for c in &mut self.scratch {
                c.re *= scale;
                c.im *= scale;
            }
        }
    }

    fn forward_real(&mut self, input: &[f64], out: &mut [Complex]) {
        for (slot, &sample) in self.scratch.iter_mut().zip(input.iter()) {
            *slot = Complex::new(sample, 0.0);
        }
        self.transform(false);
        for (dst, &src) in out.iter_mut().zip(self.scratch.iter()) {
            *dst = src;
        }
    }

    fn inverse_real(&mut self, spectrum: &[Complex], out: &mut [f64]) {
        let half = self.n / 2;
        for (k, &val) in spectrum.iter().enumerate().take(half + 1) {
            self.scratch[k] = val;
        }
        for (k, &val) in spectrum.iter().enumerate().take(half).skip(1) {
            self.scratch[self.n - k] = Complex::new(val.re, -val.im);
        }
        // Keep DC and Nyquist strictly real.
        self.scratch[0].im = 0.0;
        self.scratch[half].im = 0.0;
        self.transform(true);
        for (dst, src) in out.iter_mut().zip(self.scratch.iter()) {
            *dst = src.re;
        }
    }
}

fn sanitize(sample: f32) -> f64 {
    let v = f64::from(sample);
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

fn ms_to_samples(ms: u32, sample_rate: u32) -> usize {
    ((u64::from(ms) * u64::from(sample_rate)) / 1000) as usize
}

/// Box-average decimate by `DELAY_DECIM` followed by first-order pre-emphasis
/// to sharpen voiced-speech cross-correlation peaks and strip DC.
fn decimate_preemphasis(samples: &[f32]) -> Vec<f64> {
    let out_len = samples.len() / DELAY_DECIM;
    let mut out = Vec::with_capacity(out_len);
    let mut prev = 0.0;
    let inv = 1.0 / (DELAY_DECIM as f64);
    for chunk in samples.as_chunks::<DELAY_DECIM>().0 {
        let mut sum = 0.0;
        for &s in chunk {
            sum += sanitize(s);
        }
        let avg = sum * inv;
        out.push(avg - 0.85 * prev);
        prev = avg;
    }
    out
}

fn preemphasize_slice(samples: &[f32], start: usize, len: usize) -> Vec<f64> {
    let end = start.saturating_add(len).min(samples.len());
    let actual_start = start.min(end);
    let mut out = Vec::with_capacity(end - actual_start);
    let mut prev = if actual_start > 0 {
        sanitize(samples[actual_start - 1])
    } else {
        0.0
    };
    for &s in &samples[actual_start..end] {
        let cur = sanitize(s);
        out.push(cur - 0.95 * prev);
        prev = cur;
    }
    out
}

fn rms_f64(slice: &[f64]) -> f64 {
    if slice.is_empty() {
        return 0.0;
    }
    let energy: f64 = slice.iter().map(|&v| v * v).sum();
    (energy / (slice.len() as f64)).sqrt()
}

/// Select far-end-active frames, prioritizing those with lowest `near_rms / far_rms`
/// (single-talk far-end segments give the cleanest lag estimate).
fn select_delay_frames(near: &[f64], far: &[f64], frame_len: usize) -> Vec<usize> {
    let overlap = near.len().min(far.len());
    if frame_len == 0 || overlap < frame_len {
        return Vec::new();
    }
    let mut scored: Vec<(f64, usize)> = Vec::new();
    let num_frames = overlap / frame_len;
    for idx in 0..num_frames {
        let start = idx * frame_len;
        let end = start + frame_len;
        let far_rms = rms_f64(&far[start..end]);
        if far_rms < SILENCE_RMS * 0.5 {
            continue;
        }
        let near_rms = rms_f64(&near[start..end]);
        if near_rms < EPS {
            continue;
        }
        scored.push((near_rms / far_rms, start));
    }
    scored.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(MAX_DELAY_FRAMES)
        .map(|(_, start)| start)
        .collect()
}

fn normalized_corr_at_lag(
    near: &[f64],
    far: &[f64],
    frame_starts: &[usize],
    frame_len: usize,
    lag: usize,
) -> f64 {
    let mut cross = 0.0;
    let mut near_e = 0.0;
    let mut far_e = 0.0;
    let overlap = near.len().min(far.len());
    for &start in frame_starts {
        let end = (start + frame_len).min(overlap);
        let begin = start.max(lag);
        if begin >= end {
            continue;
        }
        let near_slice = &near[begin..end];
        let far_slice = &far[(begin - lag)..(end - lag)];
        for (&n, &f) in near_slice.iter().zip(far_slice.iter()) {
            cross += n * f;
            near_e += n * n;
            far_e += f * f;
        }
    }
    let denom = (near_e * far_e).sqrt();
    if denom <= EPS {
        0.0
    } else {
        (cross.abs() / denom).clamp(0.0, 1.0)
    }
}

/// Estimate speaker-to-mic peak lag (in samples) and its normalized correlation.
fn estimate_delay(near: &[f32], far: &[f32], config: &AecConfig) -> (usize, f64) {
    let overlap = near.len().min(far.len());
    if overlap == 0 || config.sample_rate == 0 {
        return (0, 0.0);
    }
    let max_delay_samples = ms_to_samples(config.max_delay_ms, config.sample_rate);
    let max_delay_dec = max_delay_samples / DELAY_DECIM;
    let near_dec = decimate_preemphasis(&near[..overlap]);
    let far_dec = decimate_preemphasis(&far[..overlap]);
    let dec_rate = (config.sample_rate as usize) / DELAY_DECIM;
    let frame_len_dec = (dec_rate * DELAY_FRAME_MS / 1000)
        .max(16)
        .min(near_dec.len());
    let mut frames_dec = select_delay_frames(&near_dec, &far_dec, frame_len_dec);
    if frames_dec.is_empty() {
        // Fall back to the whole overlap when audio is shorter than one 250 ms frame.
        if near_dec.len() > max_delay_dec + 1 {
            frames_dec.push(0);
        } else {
            return (0, 0.0);
        }
    }
    let actual_frame_len = if frames_dec.len() == 1 && frames_dec[0] == 0 {
        near_dec.len().min(frame_len_dec)
    } else {
        frame_len_dec
    };

    let mut best_dec_lag = 0usize;
    let mut best_dec_corr = 0.0;
    for lag in 0..=max_delay_dec {
        let corr = normalized_corr_at_lag(&near_dec, &far_dec, &frames_dec, actual_frame_len, lag);
        if corr > best_dec_corr {
            best_dec_corr = corr;
            best_dec_lag = lag;
        }
    }

    // Refine at full sample rate around the coarse peak on the best frames.
    let refine_frames = frames_dec.len().min(16);
    let center = best_dec_lag * DELAY_DECIM;
    let lo = center.saturating_sub(DELAY_DECIM);
    let hi = center.saturating_add(DELAY_DECIM).min(max_delay_samples);
    let full_frame_len = actual_frame_len * DELAY_DECIM;

    let mut best_lag = center.min(max_delay_samples);
    let mut best_corr = best_dec_corr;

    // Precompute pre-emphasized windows for the top frames once.
    let mut near_wins = Vec::with_capacity(refine_frames);
    let mut far_wins = Vec::with_capacity(refine_frames);
    let mut win_starts = Vec::with_capacity(refine_frames);
    let mut far_pad_left = Vec::with_capacity(refine_frames);
    for &start_dec in frames_dec.iter().take(refine_frames) {
        let start = start_dec * DELAY_DECIM;
        let end = (start + full_frame_len).min(overlap);
        if end <= start {
            continue;
        }
        let far_begin = start.saturating_sub(hi);
        near_wins.push(preemphasize_slice(near, start, end - start));
        far_wins.push(preemphasize_slice(far, far_begin, end - far_begin));
        win_starts.push(start);
        far_pad_left.push(start - far_begin);
    }

    for lag in lo..=hi {
        let mut cross = 0.0;
        let mut near_e = 0.0;
        let mut far_e = 0.0;
        for i in 0..near_wins.len() {
            let n_win = &near_wins[i];
            let f_win = &far_wins[i];
            let start = win_starts[i];
            let pad = far_pad_left[i];
            let skip = lag.saturating_sub(start);
            if skip >= n_win.len() {
                continue;
            }
            let f_start = (pad + skip).saturating_sub(lag);
            let count = (n_win.len() - skip).min(f_win.len().saturating_sub(f_start));
            for j in 0..count {
                let n = n_win[skip + j];
                let f = f_win[f_start + j];
                cross += n * f;
                near_e += n * n;
                far_e += f * f;
            }
        }
        let denom = (near_e * far_e).sqrt();
        let corr = if denom <= EPS {
            0.0
        } else {
            (cross.abs() / denom).clamp(0.0, 1.0)
        };
        if corr > best_corr {
            best_corr = corr;
            best_lag = lag;
        }
    }

    (best_lag, best_corr)
}

/// Two-path Partitioned Block Frequency-Domain Adaptive Filter (MDF / PBFDAF).
struct TwoPathPbfdaf {
    partitions: usize,
    fft: Radix2Fft,
    x_time: Vec<f64>,
    x_hist: Vec<Vec<Complex>>,
    head: usize,
    w_fg: Vec<Vec<Complex>>,
    w_bg: Vec<Vec<Complex>>,
    s_x: Vec<f64>,
    y_spec: Vec<Complex>,
    e_spec: Vec<Complex>,
    grad_spec: Vec<Complex>,
    y_time: Vec<f64>,
    e_pad: Vec<f64>,
    grad_time: Vec<f64>,
    e_fg: Vec<f64>,
    e_bg: Vec<f64>,
    y_fg: Vec<f64>,
    y_bg: Vec<f64>,
    bg_win_streak: usize,
    bg_div_streak: usize,
    fg_div_streak: usize,
    fg_erle_smooth: f64,
    active_blocks: usize,
    double_talk_blocks: usize,
    active_in_energy: f64,
    active_out_energy: f64,
    recent_far_energy: Vec<f64>,
    far_energy_pos: usize,
}

impl TwoPathPbfdaf {
    fn new(partitions: usize) -> Self {
        let p = partitions.clamp(1, MAX_PARTITIONS);
        Self {
            partitions: p,
            fft: Radix2Fft::new(FFT_SIZE),
            x_time: vec![0.0; FFT_SIZE],
            x_hist: vec![vec![Complex::default(); NUM_BINS]; p],
            head: 0,
            w_fg: vec![vec![Complex::default(); NUM_BINS]; p],
            w_bg: vec![vec![Complex::default(); NUM_BINS]; p],
            s_x: vec![0.0; NUM_BINS],
            y_spec: vec![Complex::default(); NUM_BINS],
            e_spec: vec![Complex::default(); NUM_BINS],
            grad_spec: vec![Complex::default(); NUM_BINS],
            y_time: vec![0.0; FFT_SIZE],
            e_pad: vec![0.0; FFT_SIZE],
            grad_time: vec![0.0; FFT_SIZE],
            e_fg: vec![0.0; BLOCK_SIZE],
            e_bg: vec![0.0; BLOCK_SIZE],
            y_fg: vec![0.0; BLOCK_SIZE],
            y_bg: vec![0.0; BLOCK_SIZE],
            bg_win_streak: 0,
            bg_div_streak: 0,
            fg_div_streak: 0,
            fg_erle_smooth: 1.0,
            active_blocks: 0,
            double_talk_blocks: 0,
            active_in_energy: 0.0,
            active_out_energy: 0.0,
            recent_far_energy: vec![0.0; p],
            far_energy_pos: 0,
        }
    }

    fn predict(&mut self, foreground: bool) {
        for val in &mut self.y_spec {
            *val = Complex::default();
        }
        let weights = if foreground { &self.w_fg } else { &self.w_bg };
        for (m, w_m) in weights.iter().enumerate() {
            let slot = (self.head + m) % self.partitions;
            let x_m = &self.x_hist[slot];
            for k in 0..NUM_BINS {
                let prod = w_m[k].mul(x_m[k]);
                self.y_spec[k].re += prod.re;
                self.y_spec[k].im += prod.im;
            }
        }
        self.fft.inverse_real(&self.y_spec, &mut self.y_time);
        let dst = if foreground {
            &mut self.y_fg
        } else {
            &mut self.y_bg
        };
        dst.copy_from_slice(&self.y_time[BLOCK_SIZE..FFT_SIZE]);
    }

    fn copy_bg_to_fg(&mut self) {
        for (fg, bg) in self.w_fg.iter_mut().zip(self.w_bg.iter()) {
            fg.copy_from_slice(bg);
        }
    }

    fn reset_bg_to_fg(&mut self) {
        for (bg, fg) in self.w_bg.iter_mut().zip(self.w_fg.iter()) {
            bg.copy_from_slice(fg);
        }
    }

    fn reset_all(&mut self) {
        for w in &mut self.w_fg {
            w.fill(Complex::default());
        }
        for w in &mut self.w_bg {
            w.fill(Complex::default());
        }
        self.bg_win_streak = 0;
        self.bg_div_streak = 0;
        self.fg_div_streak = 0;
        self.fg_erle_smooth = 1.0;
    }

    fn update_background(&mut self, step_scale: f64) {
        if step_scale <= 0.0 {
            return;
        }
        self.e_pad[..BLOCK_SIZE].fill(0.0);
        self.e_pad[BLOCK_SIZE..FFT_SIZE].copy_from_slice(&self.e_bg);
        self.fft.forward_real(&self.e_pad, &mut self.e_spec);

        let reg = 1e-3 * (FFT_SIZE as f64);
        for m in 0..self.partitions {
            let slot = (self.head + m) % self.partitions;
            for k in 0..NUM_BINS {
                let mu = step_scale / (self.s_x[k] + reg);
                let g = self.x_hist[slot][k].conj_mul(self.e_spec[k]);
                self.grad_spec[k] = Complex::new(mu * g.re, mu * g.im);
            }
            self.fft.inverse_real(&self.grad_spec, &mut self.grad_time);
            // Enforce causal linear convolution constraint (zero the upper half).
            self.grad_time[BLOCK_SIZE..FFT_SIZE].fill(0.0);
            self.fft.forward_real(&self.grad_time, &mut self.grad_spec);
            let w_m = &mut self.w_bg[m];
            for (dst, src) in w_m.iter_mut().zip(self.grad_spec.iter()) {
                dst.re += src.re;
                dst.im += src.im;
            }
        }
    }

    fn process_block(&mut self, d_block: &[f64], x_block: &[f64], out_block: &mut [f64]) {
        // Slide overlap-save far-end buffer and push new spectrum into the ring.
        self.x_time.copy_within(BLOCK_SIZE..FFT_SIZE, 0);
        self.x_time[BLOCK_SIZE..FFT_SIZE].copy_from_slice(x_block);
        self.head = (self.head + self.partitions - 1) % self.partitions;
        self.fft
            .forward_real(&self.x_time, &mut self.x_hist[self.head]);

        let e_x: f64 = x_block.iter().map(|&v| v * v).sum();
        self.recent_far_energy[self.far_energy_pos] = e_x;
        self.far_energy_pos = (self.far_energy_pos + 1) % self.partitions;
        let max_far_e = self
            .recent_far_energy
            .iter()
            .copied()
            .fold(0.0_f64, f64::max);
        let active_thresh = (BLOCK_SIZE as f64) * SILENCE_RMS * SILENCE_RMS;

        if max_far_e < active_thresh {
            // Entire delay line is silent: pass microphone through untouched.
            out_block.copy_from_slice(d_block);
            return;
        }

        // Update smoothed per-bin far-end power across all partitions.
        let beta = 0.8;
        for k in 0..NUM_BINS {
            let mut p_k = 0.0;
            for m in 0..self.partitions {
                let slot = (self.head + m) % self.partitions;
                p_k += self.x_hist[slot][k].norm_sq();
            }
            self.s_x[k] = beta * self.s_x[k] + (1.0 - beta) * p_k;
        }

        // Run both filter paths.
        self.predict(true);
        self.predict(false);

        let mut e_d = 0.0;
        let mut e_fg = 0.0;
        let mut e_bg = 0.0;
        let mut e_y_fg = 0.0;
        let mut cov_d_efg = 0.0;
        for (i, &d) in d_block.iter().enumerate() {
            let ef = d - self.y_fg[i];
            let eb = d - self.y_bg[i];
            self.e_fg[i] = ef;
            self.e_bg[i] = eb;
            e_d += d * d;
            e_fg += ef * ef;
            e_bg += eb * eb;
            e_y_fg += self.y_fg[i] * self.y_fg[i];
            cov_d_efg += d * ef;
        }

        let far_active = e_x >= active_thresh;
        let mut is_double_talk = false;
        if far_active {
            self.active_blocks += 1;
            self.active_in_energy += e_d;

            let fg_converged = self.fg_erle_smooth > 1.8;
            let geigel_dt = e_d > 4.0 * max_far_e;
            let corr_de = if e_d * e_fg > EPS {
                cov_d_efg.abs() / (e_d * e_fg).sqrt()
            } else {
                0.0
            };
            let post_conv_dt = fg_converged && e_fg > 0.5 * e_y_fg && corr_de > 0.5;
            is_double_talk = geigel_dt || post_conv_dt;
            if is_double_talk {
                self.double_talk_blocks += 1;
            }
        }

        // Update foreground/background relationship before gradient step.
        if far_active && e_d > EPS {
            if e_fg > 1.5 * e_d {
                self.fg_div_streak += 1;
                if self.fg_div_streak >= 3 {
                    self.reset_all();
                    out_block.copy_from_slice(d_block);
                    self.active_out_energy += e_d;
                    return;
                }
            } else {
                self.fg_div_streak = 0;
            }

            if e_bg > 2.5 * e_d {
                self.bg_div_streak += 1;
                if self.bg_div_streak >= 3 {
                    self.reset_bg_to_fg();
                    self.bg_div_streak = 0;
                    self.bg_win_streak = 0;
                }
            } else {
                self.bg_div_streak = 0;
            }

            if e_bg < 0.85 * e_fg && e_bg < 0.98 * e_d {
                self.bg_win_streak += 1;
            } else if e_bg > 1.15 * e_fg {
                self.bg_win_streak = 0;
            }

            let copy_now = self.bg_win_streak >= 2 || (e_bg < 0.5 * e_fg && e_bg < 0.90 * e_d);
            if copy_now {
                self.copy_bg_to_fg();
                self.bg_win_streak = 0;
                self.e_fg.copy_from_slice(&self.e_bg);
                e_fg = e_bg;
            }

            let block_erle = e_d / e_fg.max(EPS);
            self.fg_erle_smooth = 0.85 * self.fg_erle_smooth + 0.15 * block_erle.min(100.0);
            self.active_out_energy += e_fg;
        }

        // Adapt background filter only when far-end is active and DTD has not frozen it.
        if far_active && !is_double_talk {
            let step = if self.fg_erle_smooth > 1.8 {
                0.35
            } else {
                0.45
            };
            self.update_background(step);
        }

        // Guard against any non-finite value entering output.
        for (dst, (&ef, &d)) in out_block
            .iter_mut()
            .zip(self.e_fg.iter().zip(d_block.iter()))
        {
            *dst = if ef.is_finite() { ef } else { d };
        }
    }

    fn attenuation_db(&self) -> f64 {
        if self.active_in_energy <= EPS || self.active_out_energy <= EPS {
            return 0.0;
        }
        let ratio = self.active_in_energy / self.active_out_energy;
        if ratio <= 1.0 {
            0.0
        } else {
            10.0 * ratio.log10()
        }
    }

    fn double_talk_fraction(&self) -> f64 {
        if self.active_blocks == 0 {
            0.0
        } else {
            self.double_talk_blocks as f64 / self.active_blocks as f64
        }
    }
}

/// Run offline adaptive echo cancellation with default settings (16 kHz, 100 ms max delay).
pub fn cancel_echo_default(near: &[f32], far: &[f32]) -> AecResult {
    cancel_echo(near, far, &AecConfig::default())
}

/// Remove acoustic echo of `far` (system audio) from `near` (microphone).
///
/// The returned `cleaned` slice always has the exact length of `near`. When no
/// acoustic coupling is detected (silent far-end or correlation below
/// `config.min_echo_correlation`), `cleaned` is a copy of `near` and
/// `report.echo_detected` is `false`.
pub fn cancel_echo(near: &[f32], far: &[f32], config: &AecConfig) -> AecResult {
    let filter_len_samples = ms_to_samples(config.filter_length_ms, config.sample_rate);
    let partitions = filter_len_samples
        .max(BLOCK_SIZE)
        .div_ceil(BLOCK_SIZE)
        .clamp(1, MAX_PARTITIONS);
    let effective_filter_len = partitions * BLOCK_SIZE;

    let passthrough = |delay_samples: usize, delay_correlation: f64| AecResult {
        cleaned: near.to_vec(),
        report: AecReport {
            estimated_delay_samples: delay_samples,
            estimated_delay_ms: if config.sample_rate > 0 {
                delay_samples as f64 * 1000.0 / f64::from(config.sample_rate)
            } else {
                0.0
            },
            delay_correlation,
            echo_detected: false,
            attenuation_db: 0.0,
            double_talk_fraction: 0.0,
            filter_len: effective_filter_len,
        },
    };

    if near.is_empty() || far.is_empty() || config.sample_rate == 0 {
        return passthrough(0, 0.0);
    }

    let (peak_lag, peak_corr) = estimate_delay(near, far, config);
    let pre_delay_samples = ms_to_samples(config.pre_delay_ms, config.sample_rate);
    let aligned_delay = peak_lag.saturating_sub(pre_delay_samples);

    if peak_corr < config.min_echo_correlation {
        return passthrough(aligned_delay, peak_corr);
    }

    let mut filter = TwoPathPbfdaf::new(partitions);
    let mut cleaned = Vec::with_capacity(near.len());
    let mut d_block = [0.0_f64; BLOCK_SIZE];
    let mut x_block = [0.0_f64; BLOCK_SIZE];
    let mut out_block = [0.0_f64; BLOCK_SIZE];

    let num_blocks = near.len().div_ceil(BLOCK_SIZE);
    for b in 0..num_blocks {
        let start = b * BLOCK_SIZE;
        let count = (near.len() - start).min(BLOCK_SIZE);
        d_block.fill(0.0);
        x_block.fill(0.0);
        for i in 0..count {
            let idx = start + i;
            d_block[i] = sanitize(near[idx]);
            if idx >= aligned_delay {
                let far_idx = idx - aligned_delay;
                if far_idx < far.len() {
                    x_block[i] = sanitize(far[far_idx]);
                }
            }
        }
        filter.process_block(&d_block, &x_block, &mut out_block);
        for &val in out_block.iter().take(count) {
            cleaned.push(val as f32);
        }
    }

    let estimated_delay_ms = aligned_delay as f64 * 1000.0 / f64::from(config.sample_rate);
    AecResult {
        cleaned,
        report: AecReport {
            estimated_delay_samples: aligned_delay,
            estimated_delay_ms,
            delay_correlation: peak_corr,
            echo_detected: true,
            attenuation_db: filter.attenuation_db(),
            double_talk_fraction: filter.double_talk_fraction(),
            filter_len: effective_filter_len,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::test_signals::Rng;

    const RATE: u32 = TARGET_SAMPLE_RATE;

    /// Deterministic band-limited speech-like signal (voiced pitch bursts, formants,
    /// consonants, and natural pauses).
    fn synthetic_speech(seconds: f64, seed: u64, base_f0: f64) -> Vec<f32> {
        let len = (seconds * f64::from(RATE)) as usize;
        let mut rng = Rng::new(seed);
        let mut out = Vec::with_capacity(len);
        let mut lp1 = 0.0_f64;
        let mut lp2 = 0.0_f64;
        for i in 0..len {
            let t = i as f64 / f64::from(RATE);
            // Syllabic amplitude modulation with pauses.
            let syllable = (TAU * 3.1 * t + seed as f64 * 0.13).sin();
            let env = if syllable > -0.25 {
                ((syllable + 0.25) / 1.25).powf(0.7)
            } else {
                0.0
            };
            // Slowly drifting fundamental pitch.
            let f0 = base_f0 + 18.0 * (TAU * 0.8 * t).sin();
            let voiced = 0.50 * (TAU * f0 * t).sin()
                + 0.30 * (TAU * 2.0 * f0 * t + 0.3).sin()
                + 0.20 * (TAU * 3.0 * f0 * t + 0.7).sin()
                + 0.10 * (TAU * 5.0 * f0 * t + 1.1).sin();
            let white = rng.range(-10_000, 10_000) as f64 / 10_000.0;
            // Two-pole low-pass for realistic colored noise spectrum.
            lp1 = 0.65 * lp1 + 0.35 * white;
            lp2 = 0.55 * lp2 + 0.45 * lp1;
            let s = env * (0.18 * voiced + 0.55 * lp2);
            out.push(s as f32);
        }
        out
    }

    /// Apply a realistic multi-tap room impulse response with given bulk delay.
    fn convolve_rir(far: &[f32], delay_ms: f64, gain: f64) -> Vec<f32> {
        let base_delay = (delay_ms * f64::from(RATE) / 1000.0).round() as usize;
        // Direct path plus early reflections and decaying tail.
        let taps: &[(usize, f64)] = &[
            (0, 0.72),
            (47, -0.34),
            (113, 0.25),
            (199, -0.18),
            (311, 0.12),
            (467, 0.08),
            (619, -0.05),
        ];
        let mut out = vec![0.0_f32; far.len()];
        for (i, slot) in out.iter_mut().enumerate() {
            let mut sum = 0.0_f64;
            for &(offset, coeff) in taps {
                let d = base_delay + offset;
                if i >= d {
                    sum += f64::from(far[i - d]) * coeff;
                }
            }
            *slot = (gain * sum) as f32;
        }
        out
    }

    fn energy(samples: &[f32]) -> f64 {
        samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum()
    }

    fn db_reduction(before: &[f32], after: &[f32]) -> f64 {
        let e_in = energy(before);
        let e_out = energy(after);
        assert!(e_in > 0.0, "input energy must be positive");
        if e_out <= 1e-18 {
            return 120.0;
        }
        10.0 * (e_in / e_out).log10()
    }

    fn gain_from_db(db: f64) -> f64 {
        10.0_f64.powf(db / 20.0)
    }

    fn correlation(a: &[f32], b: &[f32]) -> f64 {
        let mut cross = 0.0;
        let mut ea = 0.0;
        let mut eb = 0.0;
        for (&x, &y) in a.iter().zip(b.iter()) {
            let x = f64::from(x);
            let y = f64::from(y);
            cross += x * y;
            ea += x * x;
            eb += y * y;
        }
        if ea <= EPS || eb <= EPS {
            0.0
        } else {
            cross / (ea * eb).sqrt()
        }
    }

    fn scale_to_rms(signal: &[f32], target_rms: f64) -> Vec<f32> {
        let cur = (energy(signal) / signal.len().max(1) as f64).sqrt();
        if cur <= EPS {
            return signal.to_vec();
        }
        let g = target_rms / cur;
        signal.iter().map(|&s| (f64::from(s) * g) as f32).collect()
    }

    #[test]
    fn fft_round_trips_accurately() {
        let mut fft = Radix2Fft::new(FFT_SIZE);
        let mut rng = Rng::new(42);
        let input: Vec<f64> = (0..FFT_SIZE)
            .map(|_| rng.range(-1000, 1000) as f64 / 1000.0)
            .collect();
        let mut spec = vec![Complex::default(); NUM_BINS];
        let mut out = vec![0.0_f64; FFT_SIZE];
        fft.forward_real(&input, &mut spec);
        fft.inverse_real(&spec, &mut out);
        let max_err = input
            .iter()
            .zip(out.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(max_err < 1e-12, "max round-trip error {max_err}");
    }

    #[test]
    fn pure_far_end_leak_at_minus_15_db_and_minus_6_db_is_strongly_attenuated() {
        let far = synthetic_speech(8.0, 101, 135.0);
        // Evaluate steady-state attenuation after the initial 1.5 s convergence window.
        let eval_start = (1.5 * f64::from(RATE)) as usize;
        for (gain_db, delay_ms) in [(-15.0, 5.0), (-15.0, 42.0), (-6.0, 28.0), (-6.0, 80.0)] {
            let echo = convolve_rir(&far, delay_ms, gain_from_db(gain_db));
            let res = cancel_echo_default(&echo, &far);
            assert!(
                res.report.echo_detected,
                "expected echo detected for {gain_db} dB @ {delay_ms} ms (corr={:.3})",
                res.report.delay_correlation
            );
            assert_eq!(res.cleaned.len(), echo.len());
            let total_db = db_reduction(&echo, &res.cleaned);
            let steady_db = db_reduction(&echo[eval_start..], &res.cleaned[eval_start..]);
            assert!(
                steady_db > 20.0,
                "expected >20 dB steady-state ERLE for {gain_db} dB @ {delay_ms} ms, got {steady_db:.2} dB (total {total_db:.2} dB, report={:?})",
                res.report
            );
            eprintln!(
                "pure_leak gain={gain_db:.0}dB delay={delay_ms:.0}ms: total={total_db:.2}dB steady={steady_db:.2}dB corr={:.3} est_delay={:.1}ms",
                res.report.delay_correlation, res.report.estimated_delay_ms
            );
        }
    }

    #[test]
    fn pure_local_speech_with_silent_far_end_is_preserved() {
        let local = synthetic_speech(5.0, 202, 165.0);
        let silent_far = vec![0.0_f32; local.len()];
        let res = cancel_echo_default(&local, &silent_far);
        assert!(!res.report.echo_detected);
        assert_eq!(res.cleaned, local);
        let preserved = energy(&res.cleaned) / energy(&local);
        assert!(preserved > 0.9999, "preserved={preserved}");
    }

    #[test]
    fn uncorrelated_headphone_speech_leaves_local_speech_preserved() {
        let local = synthetic_speech(6.0, 303, 185.0);
        let remote = synthetic_speech(6.0, 404, 118.0);
        let res = cancel_echo_default(&local, &remote);
        let preserved = energy(&res.cleaned) / energy(&local);
        let corr = correlation(&res.cleaned, &local);
        assert!(
            preserved > 0.99 && corr > 0.995,
            "headphone speech damaged: preserved={preserved:.4} corr={corr:.4} report={:?}",
            res.report
        );
    }

    #[test]
    fn equal_energy_double_talk_preserves_near_end_speech_and_attenuates_echo() {
        // 3 s remote-only warm-up, 4 s simultaneous equal-energy double-talk, 3 s remote-only.
        let far = synthetic_speech(10.0, 505, 128.0);
        let echo = convolve_rir(&far, 35.0, gain_from_db(-6.0));
        let dt_start = 3 * RATE as usize;
        let dt_end = 7 * RATE as usize;

        let echo_dt_rms = (energy(&echo[dt_start..dt_end]) / (dt_end - dt_start) as f64).sqrt();
        let raw_local = synthetic_speech(4.0, 606, 210.0);
        let local_dt = scale_to_rms(&raw_local, echo_dt_rms);

        let mut near = echo.clone();
        for (slot, &loc) in near[dt_start..dt_end].iter_mut().zip(local_dt.iter()) {
            *slot += loc;
        }

        let res = cancel_echo_default(&near, &far);
        assert!(res.report.echo_detected, "report={:?}", res.report);

        // During double-talk, the cleaned output should match the true local speech closely.
        let out_dt = &res.cleaned[dt_start..dt_end];
        let local_energy = energy(&local_dt);
        let err_dt: Vec<f32> = out_dt
            .iter()
            .zip(local_dt.iter())
            .map(|(o, l)| o - l)
            .collect();
        let residual_vs_local_db = db_reduction(&echo[dt_start..dt_end], &err_dt);
        let local_corr = correlation(out_dt, &local_dt);
        let projection_ratio = {
            let dot: f64 = out_dt
                .iter()
                .zip(local_dt.iter())
                .map(|(&o, &l)| f64::from(o) * f64::from(l))
                .sum();
            dot / local_energy
        };
        assert!(
            projection_ratio >= 0.95 && local_corr >= 0.95,
            "double-talk damaged near-end: projection={projection_ratio:.4} corr={local_corr:.4} echo_err_red={residual_vs_local_db:.2}dB report={:?}",
            res.report
        );
        // Check pure-echo tail after double-talk is still strongly attenuated.
        let tail_db = db_reduction(&echo[dt_end..], &res.cleaned[dt_end..]);
        assert!(
            tail_db > 15.0,
            "expected >15 dB echo reduction after double-talk, got {tail_db:.2} dB (report={:?})",
            res.report
        );
        eprintln!(
            "double_talk (after warmup): proj={projection_ratio:.4} corr={local_corr:.4} dt_echo_red={residual_vs_local_db:.2}dB tail_red={tail_db:.2}dB dt_frac={:.2}",
            res.report.double_talk_fraction
        );
    }

    #[test]
    fn simultaneous_double_talk_from_start_preserves_near_end_speech() {
        let far = synthetic_speech(6.0, 707, 122.0);
        let echo = convolve_rir(&far, 24.0, gain_from_db(-6.0));
        let echo_rms = (energy(&echo) / echo.len() as f64).sqrt();
        let local = scale_to_rms(&synthetic_speech(6.0, 808, 225.0), echo_rms);
        let near: Vec<f32> = echo.iter().zip(local.iter()).map(|(e, l)| e + l).collect();

        let res = cancel_echo_default(&near, &far);
        let local_energy = energy(&local);
        let dot: f64 = res
            .cleaned
            .iter()
            .zip(local.iter())
            .map(|(&o, &l)| f64::from(o) * f64::from(l))
            .sum();
        let projection_ratio = dot / local_energy;
        let local_corr = correlation(&res.cleaned, &local);
        assert!(
            projection_ratio >= 0.95,
            "from-start double-talk damaged near-end: projection={projection_ratio:.4} corr={local_corr:.4} report={:?}",
            res.report
        );
        eprintln!(
            "double_talk (from sample 0): proj={projection_ratio:.4} corr={local_corr:.4} echo_detected={} dt_frac={:.2}",
            res.report.echo_detected, res.report.double_talk_fraction
        );
    }

    #[test]
    fn empty_short_and_non_finite_inputs_never_panic() {
        assert!(cancel_echo_default(&[], &[]).cleaned.is_empty());
        assert_eq!(cancel_echo_default(&[0.1, 0.2], &[]).cleaned, [0.1, 0.2]);
        let near = vec![f32::NAN, f32::INFINITY, 0.1, -0.1];
        let far = vec![0.2, f32::NEG_INFINITY, 0.1, -0.1];
        let res = cancel_echo_default(&near, &far);
        assert_eq!(res.cleaned.len(), near.len());
    }
}
