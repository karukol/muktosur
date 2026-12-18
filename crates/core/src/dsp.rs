//! DSP primitives: gain staging, TPDF dithered quantization, ReplayGain
//! maths, and biquad filters (EQ proper lands in Phase 7; the peaking
//! biquad is here for its coefficient maths and tests).

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ReplayGainMode {
    #[default]
    Off,
    Track,
    Album,
}

pub fn db_to_gain(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

pub fn gain_to_db(gain: f64) -> f64 {
    if gain > 0.0 {
        20.0 * gain.log10()
    } else {
        f64::NEG_INFINITY
    }
}

/// Linear ReplayGain multiplier for a track: selected gain + preamp,
/// clamped so the declared peak cannot clip (and to a sane 4× ceiling
/// against corrupt tags). Returns 1.0 when off or no tag is present.
pub fn replaygain_linear(
    track_db: Option<f64>,
    album_db: Option<f64>,
    peak: Option<f64>,
    preamp_db: f64,
    mode: ReplayGainMode,
) -> f64 {
    let selected = match mode {
        ReplayGainMode::Off => None,
        ReplayGainMode::Track => track_db.or(album_db),
        ReplayGainMode::Album => album_db.or(track_db),
    };
    let Some(db) = selected.filter(|v| v.is_finite()) else {
        return 1.0;
    };
    let preamp = if preamp_db.is_finite() {
        preamp_db
    } else {
        0.0
    };
    let mut gain = db_to_gain(preamp + db);
    if let Some(p) = peak {
        if p.is_finite() && p > 0.0 {
            gain = gain.min(1.0 / p);
        }
    }
    if !gain.is_finite() {
        return 1.0;
    }
    gain.clamp(0.0, 4.0)
}

/// One xorshift64* step, returned as a float in [0, 1).
fn rand01(state: &mut u64) -> f64 {
    let mut x = *state;
    if x == 0 {
        x = 0x9E37_79B9_7F4A_7C15;
    }
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
    ((v >> 40) as f64) / ((1u64 << 24) as f64)
}

/// Quantize f64 samples in [-1, 1] to left-justified i32 at
/// `target_bits`, applying a per-frame gain ramp (start→end linear),
/// a whole-chunk peak limiter, and TPDF dither (±1 LSB).
pub fn quantize_f64(
    input: &[f64],
    channels: usize,
    gain_start: f64,
    gain_end: f64,
    target_bits: u16,
    rng_state: &mut u64,
    out: &mut Vec<i32>,
) {
    out.clear();
    if input.is_empty() || channels == 0 {
        return;
    }
    let frames = input.len() / channels;
    if frames == 0 {
        return;
    }
    let gain_at = |f: usize| -> f64 {
        if frames > 1 {
            let t = f as f64 / (frames - 1) as f64;
            gain_start + (gain_end - gain_start) * t
        } else {
            gain_end
        }
    };
    let mut peak = 0.0f64;
    for f in 0..frames {
        let gain = gain_at(f);
        for c in 0..channels {
            peak = peak.max((input[f * channels + c] * gain).abs());
        }
    }
    let scale = if peak > 1.0 { 1.0 / peak } else { 1.0 };
    let bits = if target_bits == 0 {
        32
    } else {
        target_bits.clamp(1, 32)
    };
    let levels = 2f64.powi(bits as i32 - 1);
    let shift = 32 - bits;
    out.reserve(frames * channels);
    for f in 0..frames {
        let gain = gain_at(f) * scale;
        for c in 0..channels {
            let v = input[f * channels + c] * gain;
            let dither = rand01(rng_state) + rand01(rng_state) - 1.0;
            let mut q = (v * levels + dither).round();
            q = q.clamp(-levels, levels - 1.0);
            out.push(((q as i64) << shift) as i32);
        }
    }
}

/// Apply a per-frame gain ramp (start→end linear, in linear gain) to
/// canonical i32 samples, limit peaks to full scale, and quantize back
/// to left-justified i32 at `target_bits` with TPDF dither (±1 LSB).
/// `scratch` holds f64 intermediates (caller-owned, reused).
/// Only whole frames of `input` are processed.
#[allow(clippy::too_many_arguments)]
pub fn apply_gain_dither(
    input: &[i32],
    channels: usize,
    gain_start: f64,
    gain_end: f64,
    target_bits: u16,
    rng_state: &mut u64,
    scratch: &mut Vec<f64>,
    out: &mut Vec<i32>,
) {
    if input.is_empty() || channels == 0 {
        out.clear();
        return;
    }
    let frames = input.len() / channels;
    scratch.clear();
    scratch.reserve(frames * channels);
    for &s in &input[..frames * channels] {
        scratch.push(s as f64 / 2147483648.0);
    }
    quantize_f64(
        scratch,
        channels,
        gain_start,
        gain_end,
        target_bits,
        rng_state,
        out,
    );
}

/// RBJ peaking biquad (Phase 7 EQ builds on this).
#[derive(Clone, Copy, Debug)]
pub struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Biquad {
    fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn valid_params(sample_rate: f64, freq_hz: f64, q: f64) -> Option<(f64, f64)> {
        if !sample_rate.is_finite()
            || !freq_hz.is_finite()
            || sample_rate <= 0.0
            || freq_hz < 1.0
            || freq_hz >= sample_rate * 0.499
        {
            return None;
        }
        let q = if q.is_finite() && q > 0.0 {
            q.clamp(0.01, 100.0)
        } else {
            std::f64::consts::FRAC_1_SQRT_2
        };
        Some((2.0 * std::f64::consts::PI * freq_hz / sample_rate, q))
    }

    pub fn magnitude_db(&self, sample_rate: f64, freq_hz: f64) -> f64 {
        if !sample_rate.is_finite()
            || !freq_hz.is_finite()
            || sample_rate <= 0.0
            || freq_hz <= 0.0
            || sample_rate * 0.499 < 1.0
        {
            return 0.0;
        }
        let w = std::f64::consts::TAU * freq_hz.clamp(1.0, sample_rate * 0.499) / sample_rate;
        let (sin_w, cos_w) = w.sin_cos();
        let cos_2w = 2.0 * cos_w * cos_w - 1.0;
        let sin_2w = 2.0 * sin_w * cos_w;
        let num_re = self.b0 + self.b1 * cos_w + self.b2 * cos_2w;
        let num_im = -(self.b1 * sin_w + self.b2 * sin_2w);
        let den_re = 1.0 + self.a1 * cos_w + self.a2 * cos_2w;
        let den_im = -(self.a1 * sin_w + self.a2 * sin_2w);
        let den_sq = (den_re * den_re + den_im * den_im).max(1e-24);
        let mag_sq = ((num_re * num_re + num_im * num_im) / den_sq).max(1e-24);
        10.0 * mag_sq.log10()
    }

    fn from_coeffs(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        if !a0.is_finite() || a0.abs() < 1e-12 {
            return Self::identity();
        }
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    pub fn low_shelf(sample_rate: f64, freq_hz: f64, q: f64, gain_db: f64) -> Self {
        let Some((w, q)) = Self::valid_params(sample_rate, freq_hz, q) else {
            return Self::identity();
        };
        let gain_db = if gain_db.is_finite() {
            gain_db.clamp(-60.0, 60.0)
        } else {
            0.0
        };
        let a = db_to_gain(gain_db / 2.0);
        let alpha = w.sin() / (2.0 * q);
        let cos_w = w.cos();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        Self::from_coeffs(
            a * ((a + 1.0) - (a - 1.0) * cos_w + two_sqrt_a_alpha),
            2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w),
            a * ((a + 1.0) - (a - 1.0) * cos_w - two_sqrt_a_alpha),
            (a + 1.0) + (a - 1.0) * cos_w + two_sqrt_a_alpha,
            -2.0 * ((a - 1.0) + (a + 1.0) * cos_w),
            (a + 1.0) + (a - 1.0) * cos_w - two_sqrt_a_alpha,
        )
    }

    pub fn high_shelf(sample_rate: f64, freq_hz: f64, q: f64, gain_db: f64) -> Self {
        let Some((w, q)) = Self::valid_params(sample_rate, freq_hz, q) else {
            return Self::identity();
        };
        let gain_db = if gain_db.is_finite() {
            gain_db.clamp(-60.0, 60.0)
        } else {
            0.0
        };
        let a = db_to_gain(gain_db / 2.0);
        let alpha = w.sin() / (2.0 * q);
        let cos_w = w.cos();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        Self::from_coeffs(
            a * ((a + 1.0) + (a - 1.0) * cos_w + two_sqrt_a_alpha),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w),
            a * ((a + 1.0) + (a - 1.0) * cos_w - two_sqrt_a_alpha),
            (a + 1.0) - (a - 1.0) * cos_w + two_sqrt_a_alpha,
            2.0 * ((a - 1.0) - (a + 1.0) * cos_w),
            (a + 1.0) - (a - 1.0) * cos_w - two_sqrt_a_alpha,
        )
    }

    pub fn low_pass(sample_rate: f64, freq_hz: f64, q: f64) -> Self {
        let Some((w, q)) = Self::valid_params(sample_rate, freq_hz, q) else {
            return Self::identity();
        };
        let alpha = w.sin() / (2.0 * q);
        let cos_w = w.cos();
        Self::from_coeffs(
            (1.0 - cos_w) / 2.0,
            1.0 - cos_w,
            (1.0 - cos_w) / 2.0,
            1.0 + alpha,
            -2.0 * cos_w,
            1.0 - alpha,
        )
    }

    pub fn high_pass(sample_rate: f64, freq_hz: f64, q: f64) -> Self {
        let Some((w, q)) = Self::valid_params(sample_rate, freq_hz, q) else {
            return Self::identity();
        };
        let alpha = w.sin() / (2.0 * q);
        let cos_w = w.cos();
        Self::from_coeffs(
            (1.0 + cos_w) / 2.0,
            -(1.0 + cos_w),
            (1.0 + cos_w) / 2.0,
            1.0 + alpha,
            -2.0 * cos_w,
            1.0 - alpha,
        )
    }

    pub fn peaking(sample_rate: f64, freq_hz: f64, q: f64, gain_db: f64) -> Self {
        let Some((w, q)) = Self::valid_params(sample_rate, freq_hz, q) else {
            return Self::identity();
        };
        let gain_db = if gain_db.is_finite() {
            gain_db.clamp(-60.0, 60.0)
        } else {
            0.0
        };
        let a = db_to_gain(gain_db / 2.0);
        let alpha = w.sin() / (2.0 * q);
        let cos_w = w.cos();
        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w;
        let a2 = 1.0 - alpha / a;
        Self::from_coeffs(b0, b1, b2, a0, a1, a2)
    }

    pub fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum EqBandKind {
    #[default]
    Peaking,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct EqBand {
    pub kind: EqBandKind,
    pub freq_hz: f64,
    pub q: f64,
    pub gain_db: f64,
}

impl Default for EqBand {
    fn default() -> Self {
        Self::peaking(1000.0, 1.0, 0.0)
    }
}

impl EqBand {
    pub fn peaking(freq_hz: f64, q: f64, gain_db: f64) -> Self {
        Self {
            kind: EqBandKind::Peaking,
            freq_hz,
            q,
            gain_db,
        }
    }

    fn biquad(&self, sample_rate: f64) -> Biquad {
        match self.kind {
            EqBandKind::Peaking => Biquad::peaking(sample_rate, self.freq_hz, self.q, self.gain_db),
            EqBandKind::LowShelf => {
                Biquad::low_shelf(sample_rate, self.freq_hz, self.q, self.gain_db)
            }
            EqBandKind::HighShelf => {
                Biquad::high_shelf(sample_rate, self.freq_hz, self.q, self.gain_db)
            }
            EqBandKind::LowPass => Biquad::low_pass(sample_rate, self.freq_hz, self.q),
            EqBandKind::HighPass => Biquad::high_pass(sample_rate, self.freq_hz, self.q),
        }
    }
}

/// Stateful multi-channel parametric EQ (independent state per channel).
#[derive(Clone, Debug)]
pub struct ParametricEq {
    /// [channel][band]
    states: Vec<Vec<Biquad>>,
}

impl ParametricEq {
    pub fn new(sample_rate: f64, bands: &[EqBand], channels: usize) -> Self {
        let channels = channels.max(1);
        let states = (0..channels)
            .map(|_| bands.iter().map(|b| b.biquad(sample_rate)).collect())
            .collect();
        Self { states }
    }

    pub fn is_empty(&self) -> bool {
        self.states.iter().all(|c| c.is_empty())
    }

    pub fn process(&mut self, samples: &mut [f64], channels: usize) {
        if channels == 0 || self.is_empty() {
            return;
        }
        let frames = samples.len() / channels;
        for f in 0..frames {
            for c in 0..channels {
                let idx = f * channels + c;
                let mut v = samples[idx];
                if let Some(channel_states) = self.states.get_mut(c) {
                    for b in channel_states.iter_mut() {
                        v = b.process(v);
                    }
                }
                samples[idx] = v;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CrossfeedConfig {
    /// Feed reduction in dB (e.g. -6 for the classic Bauer setting).
    pub feed_db: f64,
    pub cutoff_hz: f64,
}

impl Default for CrossfeedConfig {
    fn default() -> Self {
        Self::medium()
    }
}

impl CrossfeedConfig {
    pub const fn medium() -> Self {
        Self {
            feed_db: -6.0,
            cutoff_hz: 700.0,
        }
    }
}

/// Bauer-style stereo crossfeed: each channel gets a low-passed,
/// attenuated copy of the other (one-pole filters).
#[derive(Clone, Copy, Debug)]
pub struct Crossfeed {
    lp_l: f64,
    lp_r: f64,
    alpha: f64,
    feed: f64,
}

impl Crossfeed {
    pub fn new(sample_rate: f64, config: &CrossfeedConfig) -> Self {
        if !sample_rate.is_finite()
            || sample_rate <= 0.0
            || !config.cutoff_hz.is_finite()
            || !config.feed_db.is_finite()
        {
            return Self {
                lp_l: 0.0,
                lp_r: 0.0,
                alpha: 0.0,
                feed: 0.0,
            };
        }
        let max_cutoff = (sample_rate * 0.499).max(1.0);
        let cutoff = config.cutoff_hz.clamp(1.0, max_cutoff);
        let feed_db = config.feed_db.clamp(-60.0, 0.0);
        let alpha = (1.0 - (-2.0 * std::f64::consts::PI * cutoff / sample_rate).exp())
            .clamp(0.0, 1.0);
        Self {
            lp_l: 0.0,
            lp_r: 0.0,
            alpha,
            feed: db_to_gain(feed_db),
        }
    }

    /// Process interleaved stereo f64 in place. No-op layouts other
    /// than stereo are the caller's responsibility to avoid.
    pub fn process_stereo(&mut self, samples: &mut [f64]) {
        for frame in samples.as_chunks_mut::<2>().0 {
            let (l, r) = (frame[0], frame[1]);
            self.lp_r += self.alpha * (r - self.lp_r);
            self.lp_l += self.alpha * (l - self.lp_l);
            frame[0] = l + self.feed * self.lp_r;
            frame[1] = r + self.feed * self.lp_l;
        }
    }
}

/// Parse an AutoEq profile:
/// - ParametricEQ (`Filter N: ON|OFF PK|HS|LS|LP|HP Fc <f> Hz Gain <g> dB Q <q>`),
/// - GraphicEQ (`GraphicEQ: f1 g1; f2 g2; ...`), or
/// - Measured / target curve CSV/TSV (`frequency,raw,target,equalization` or `freq,gain_db`).
///
/// Graphic and measured target curves are fitted onto log-spaced peaking filters
/// compensating for biquad skirt overlap.
pub fn parse_autoeq(text: &str) -> Result<Vec<EqBand>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut bands = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with("Filter") {
            continue;
        }
        if line.contains(": OFF") {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let kind = tokens.iter().find_map(|t| match *t {
            "PK" => Some(EqBandKind::Peaking),
            "HS" | "HSC" => Some(EqBandKind::HighShelf),
            "LS" | "LSC" => Some(EqBandKind::LowShelf),
            "LP" | "LPQ" => Some(EqBandKind::LowPass),
            "HP" | "HPQ" => Some(EqBandKind::HighPass),
            _ => None,
        });
        let Some(kind) = kind else { continue };
        let num_after = |key: &str| -> f64 {
            tokens
                .iter()
                .position(|t| *t == key)
                .and_then(|i| tokens.get(i + 1))
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
        };
        let freq = num_after("Fc");
        if freq <= 0.0 {
            continue;
        }
        bands.push(EqBand {
            kind,
            freq_hz: freq,
            q: {
                let q = num_after("Q");
                if q > 0.0 {
                    q
                } else {
                    std::f64::consts::FRAC_1_SQRT_2
                }
            },
            gain_db: num_after("Gain"),
        });
    }
    if !bands.is_empty() {
        return Ok(bands);
    }
    let points = parse_measured_curve(text)?;
    Ok(fit_curve_to_bands(&points))
}

fn parse_measured_curve(text: &str) -> Result<Vec<(f64, f64)>, String> {
    let mut points: Vec<(f64, f64)> = Vec::new();
    // 1. Check GraphicEQ: f1 g1; f2 g2; ...
    for line in text.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest_idx) = lower.find("graphiceq:") {
            let after = &trimmed[rest_idx + "graphiceq:".len()..];
            for entry in after.split(';') {
                // Strict pairing: an unparsable freq token skips the entry
                // instead of shifting gain values into freq slots.
                let toks: Vec<&str> = entry.split_whitespace().collect();
                if toks.len() >= 2 {
                    if let (Ok(f), Ok(g)) = (toks[0].parse::<f64>(), toks[1].parse::<f64>()) {
                        if f.is_finite() && f > 0.0 && g.is_finite() {
                            points.push((f, g));
                        }
                    }
                }
            }
        }
    }
    if points.len() >= 2 {
        points.sort_by(|a, b| a.0.total_cmp(&b.0));
        return Ok(points);
    }
    points.clear();

    // 2. AutoEq / squig CSV, TSV, or plain 2-column frequency/gain rows.
    let mut freq_col = 0usize;
    let mut eq_col: Option<usize> = None;
    let mut raw_col: Option<usize> = None;
    let mut target_col: Option<usize> = None;
    let mut saw_header = false;
    let mut header_cols = 0usize;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        let cols: Vec<&str> = if line.contains(',') {
            line.split(',').map(str::trim).collect()
        } else if line.contains('\t') {
            line.split('\t').map(str::trim).collect()
        } else if line.contains(';') {
            line.split(';').map(str::trim).collect()
        } else {
            line.split_whitespace().collect()
        };
        if cols.len() < 2 {
            continue;
        }
        // Detect named AutoEq CSV headers cleanly (ignore non-header preamble lines,
        // and once latched check `freq_col` so headers where `freq_col != 0` work).
        let is_data_row = if saw_header {
            cols.get(freq_col).is_some_and(|c| c.parse::<f64>().is_ok())
        } else {
            cols[0].parse::<f64>().is_ok()
        };
        if !is_data_row {
            if !saw_header {
                let mut matched = false;
                for (i, name) in cols.iter().enumerate() {
                    match name.to_ascii_lowercase().as_str() {
                        "frequency" | "freq" | "freq_hz" | "hz" => {
                            freq_col = i;
                            matched = true;
                        }
                        "equalization" | "eq" | "gain" | "gain_db" => {
                            eq_col = Some(i);
                            matched = true;
                        }
                        "raw" | "measured" => {
                            raw_col = Some(i);
                            matched = true;
                        }
                        "target" => {
                            target_col = Some(i);
                            matched = true;
                        }
                        _ => {}
                    }
                }
                if matched {
                    saw_header = true;
                    header_cols = cols.len();
                }
            }
            continue;
        }
        let Ok(freq) = cols
            .get(freq_col)
            .and_then(|s| s.parse::<f64>().ok())
            .ok_or(())
        else {
            continue;
        };
        if !freq.is_finite() || freq <= 0.0 {
            continue;
        }
        let gain_opt = if let Some(ei) = eq_col {
            cols.get(ei).and_then(|s| s.parse::<f64>().ok())
        } else if let (Some(ri), Some(ti)) = (raw_col, target_col) {
            match (
                cols.get(ri).and_then(|s| s.parse::<f64>().ok()),
                cols.get(ti).and_then(|s| s.parse::<f64>().ok()),
            ) {
                (Some(r), Some(t)) => Some(t - r),
                _ => None,
            }
        } else {
            cols.get(1).and_then(|s| s.parse::<f64>().ok())
        };
        if let Some(g) = gain_opt {
            if g.is_finite() {
                points.push((freq, g));
            }
        }
    }

    if saw_header
        && header_cols > 2
        && eq_col.is_none()
        && !(raw_col.is_some() && target_col.is_some())
    {
        // Unrecognized multi-column header: falling back to column 1 would
        // silently use the raw response (~100 dB) as the correction curve.
        return Err(
            "unrecognized curve header: expected frequency + equalization/gain              (or raw + target) columns"
                .to_string(),
        );
    }
    if points.len() < 2 {
        return Err("no EQ filters or target curve points found in AutoEq profile".to_string());
    }
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(points)
}

fn eval_curve_log(points: &[(f64, f64)], freq_hz: f64) -> f64 {
    if points.is_empty() {
        return 0.0;
    }
    if freq_hz <= points[0].0 {
        return points[0].1;
    }
    if freq_hz >= points[points.len() - 1].0 {
        return points[points.len() - 1].1;
    }
    let idx = points.partition_point(|p| p.0 <= freq_hz);
    let (f0, g0) = points[idx - 1];
    let (f1, g1) = points[idx];
    if (f1 - f0).abs() < 1e-12 || f0 <= 0.0 || f1 <= 0.0 {
        return g0;
    }
    let t = (freq_hz.ln() - f0.ln()) / (f1.ln() - f0.ln());
    g0 + t * (g1 - g0)
}

/// Fit dense measured/GraphicEQ `(freq_hz, gain_db)` points onto 15
/// log-spaced ISO peaking filters (`Q = 2.0`), compensating for adjacent
/// filter skirt overlap via iterative residual coordinate refinement.
pub fn fit_curve_to_bands(points: &[(f64, f64)]) -> Vec<EqBand> {
    const CENTERS: [f64; 15] = [
        25.0, 40.0, 63.0, 100.0, 160.0, 250.0, 400.0, 630.0, 1000.0, 1600.0, 2500.0, 4000.0,
        6300.0, 10000.0, 16000.0,
    ];
    const FIT_Q: f64 = 2.0;
    const FIT_SR: f64 = 48_000.0;

    // Defensive copy: callers may pass unsorted/non-finite points; the
    // range math below must not assume `points[0]`/`last` are min/max.
    let mut pts: Vec<(f64, f64)> = points
        .iter()
        .copied()
        .filter(|(f, g)| f.is_finite() && *f > 0.0 && g.is_finite())
        .collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    if pts.is_empty() {
        return Vec::new();
    }
    let min_f = pts[0].0 * 0.85;
    let max_f = pts[pts.len() - 1].0 * 1.15;
    let freqs: Vec<f64> = CENTERS
        .iter()
        .copied()
        .filter(|&f| f >= min_f && f <= max_f)
        .collect();
    if freqs.is_empty() {
        // No ISO center inside the measured range: inventing bands at
        // unrelated frequencies would apply someone else's correction.
        return Vec::new();
    }
    let targets: Vec<f64> = freqs
        .iter()
        .map(|&f| eval_curve_log(&pts, f).clamp(-24.0, 24.0))
        .collect();
    let mut gains = vec![0.0f64; freqs.len()];

    for _ in 0..24 {
        let filters: Vec<Biquad> = freqs
            .iter()
            .zip(gains.iter())
            .map(|(&f, &g)| Biquad::peaking(FIT_SR, f, FIT_Q, g))
            .collect();
        for k in 0..freqs.len() {
            let f_k = freqs[k];
            let current_db: f64 = filters.iter().map(|b| b.magnitude_db(FIT_SR, f_k)).sum();
            let err = targets[k] - current_db;
            gains[k] = (gains[k] + 0.65 * err).clamp(-24.0, 24.0);
        }
    }

    freqs
        .into_iter()
        .zip(gains)
        .filter(|&(_, g)| g.abs() >= 0.05)
        .map(|(f, g)| EqBand::peaking(f, FIT_Q, (g * 100.0).round() / 100.0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_gain_roundtrip() {
        assert!((db_to_gain(0.0) - 1.0).abs() < 1e-12);
        assert!((db_to_gain(6.020599913) - 2.0).abs() < 1e-6);
        assert!((gain_to_db(2.0) - 6.020599913).abs() < 1e-6);
    }

    #[test]
    fn replaygain_clamps_to_peak() {
        // +6 dB tag but peak 0.9: gain limited to 1/0.9.
        let g = replaygain_linear(Some(6.0), None, Some(0.9), 0.0, ReplayGainMode::Track);
        assert!((g - (1.0 / 0.9)).abs() < 1e-12);
        // Off / missing tag -> unity.
        assert_eq!(
            replaygain_linear(Some(-6.0), None, None, 0.0, ReplayGainMode::Off),
            1.0
        );
        assert_eq!(
            replaygain_linear(None, None, None, 0.0, ReplayGainMode::Album),
            1.0
        );
        // Album falls back to track gain and vice versa.
        let g = replaygain_linear(None, Some(-6.020599913), None, 0.0, ReplayGainMode::Track);
        assert!((g - 0.5).abs() < 1e-6);
    }

    #[test]
    fn gain_dither_unity_32bit_is_near_exact() {
        let input: Vec<i32> = (0..1000).map(|i| i * 123_456 - 50_000_000).collect();
        let mut scratch = Vec::new();
        let mut out = Vec::new();
        let mut rng = 0x1234_5678_9ABC_DEF0;
        apply_gain_dither(&input, 1, 1.0, 1.0, 32, &mut rng, &mut scratch, &mut out);
        assert_eq!(out.len(), input.len());
        for (a, b) in input.iter().zip(out.iter()) {
            assert!((a - b).abs() <= 1, "32-bit unity within 1 LSB: {a} vs {b}");
        }
    }

    #[test]
    fn gain_dither_half_at_16bit() {
        let input: Vec<i32> = vec![1_000_000_000i32; 64];
        let mut scratch = Vec::new();
        let mut out = Vec::new();
        let mut rng = 42;
        apply_gain_dither(&input, 1, 0.5, 0.5, 16, &mut rng, &mut scratch, &mut out);
        // Expected ≈ 0.5 * (1e9 / 2^31) * 32768 << 16, within a few LSB16.
        let expected = 0.5 * (1e9 / 2147483648.0) * 32768.0 * 65536.0;
        for v in &out {
            assert!(
                (*v as f64 - expected).abs() < 4.0 * 65536.0,
                "half-scale quantized value {v} vs expected {expected}"
            );
        }
    }

    #[test]
    fn limiter_scales_peaks_to_full_scale() {
        // +12 dB on a 0.5 FS sine peak would clip; limiter must prevent.
        let n = 256;
        let input: Vec<i32> = (0..n)
            .map(|i| {
                let s = (i as f64 / n as f64 * std::f64::consts::TAU).sin() * 0.5;
                (s * 2147483648.0) as i32
            })
            .collect();
        let mut scratch = Vec::new();
        let mut out = Vec::new();
        let mut rng = 7;
        apply_gain_dither(
            &input,
            1,
            db_to_gain(12.0),
            db_to_gain(12.0),
            32,
            &mut rng,
            &mut scratch,
            &mut out,
        );
        let peak = out.iter().map(|v| (*v as i64).abs()).max().unwrap_or(0);
        // Check waveform proportionality (hard clipping would flatten sin(pi/4)
        // to ~1.0 × peak instead of preserving ~0.707 × peak).
        let eighth = (out[n / 8] as i64).abs() as f64;
        let ratio = eighth / peak as f64;
        assert!(
            (ratio - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.02,
            "limiter must scale proportionally instead of clipping (ratio={ratio})"
        );
        assert!(
            peak > (i32::MAX / 2) as i64,
            "limiter should use the range, peak {peak}"
        );
    }

    #[test]
    fn peaking_biquad_dc_unity_and_center_gain() {
        let mut dc = Biquad::peaking(48_000.0, 1000.0, 1.0, 6.0);
        let mut y = 0.0;
        for _ in 0..10_000 {
            y = dc.process(1.0);
        }
        assert!((y - 1.0).abs() < 1e-6, "DC gain should be unity, got {y}");

        let mut bp = Biquad::peaking(48_000.0, 1000.0, 1.0, 6.020599913);
        let mut peak = 0.0f64;
        for i in 0..48_000 {
            let x = (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_000.0).sin();
            let y = bp.process(x);
            if i >= 47_000 {
                peak = peak.max(y.abs());
            }
        }
        assert!(
            (peak - 2.0).abs() < 0.05,
            "center-frequency gain ≈2×, got {peak}"
        );
    }

    #[test]
    fn shelf_gains_at_band_edges() {
        // Low shelf: DC settles to the shelf gain.
        let mut ls = Biquad::low_shelf(
            48_000.0,
            200.0,
            std::f64::consts::FRAC_1_SQRT_2,
            6.020599913,
        );
        let mut y = 0.0;
        for _ in 0..20_000 {
            y = ls.process(1.0);
        }
        assert!((y - 2.0).abs() < 0.01, "low-shelf DC gain ≈2, got {y}");

        // High shelf: far above the corner approaches the shelf gain.
        let mut hs = Biquad::high_shelf(
            48_000.0,
            8000.0,
            std::f64::consts::FRAC_1_SQRT_2,
            6.020599913,
        );
        let mut peak = 0.0f64;
        for i in 0..48_000 {
            let x = (2.0 * std::f64::consts::PI * 20_000.0 * i as f64 / 48_000.0).sin();
            let y = hs.process(x);
            if i >= 47_000 {
                peak = peak.max(y.abs());
            }
        }
        assert!(
            (peak - 2.0).abs() < 0.1,
            "high-shelf HF gain ≈2, got {peak}"
        );
    }

    #[test]
    fn parametric_eq_channels_are_independent() {
        let mut eq = ParametricEq::new(48_000.0, &[EqBand::peaking(1000.0, 1.0, 6.020599913)], 2);
        let mut left_peak = 0.0f64;
        let mut right_peak = 0.0f64;
        for i in 0..48_000 {
            let x = (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_000.0).sin();
            let mut frame = [x, 0.0];
            eq.process(&mut frame, 2);
            if i >= 47_000 {
                left_peak = left_peak.max(frame[0].abs());
                right_peak = right_peak.max(frame[1].abs());
            }
        }
        assert!(
            (left_peak - 2.0).abs() < 0.05,
            "L boosted ≈2, got {left_peak}"
        );
        assert_eq!(right_peak, 0.0, "silent channel must stay silent");
    }

    #[test]
    fn crossfeed_moves_lowpassed_opposite_channel() {
        let mut cf = Crossfeed::new(48_000.0, &CrossfeedConfig::medium());
        let (mut l_peak, mut r_peak) = (0.0f64, 0.0f64);
        for i in 0..48_000 {
            let x = (2.0 * std::f64::consts::PI * 100.0 * i as f64 / 48_000.0).sin();
            let mut frame = [x, 0.0];
            cf.process_stereo(&mut frame);
            if i >= 47_000 {
                l_peak = l_peak.max(frame[0].abs());
                r_peak = r_peak.max(frame[1].abs());
            }
        }
        // 100 Hz is well inside the 700 Hz lowpass: R ≈ feed·LP(100Hz)·1 ≈ 0.5.
        assert!(
            (0.4..0.55).contains(&r_peak),
            "crossfed R peak ≈0.5, got {r_peak}"
        );
        assert!((l_peak - 1.0).abs() < 0.05, "L stays ≈1, got {l_peak}");
    }

    #[test]
    fn parses_autoeq_profile() {
        let text = "ParametricEQ\n\
            Filter 1: ON PK Fc 105 Hz Gain 4.0 dB Q 1.41\n\
            Filter 2: OFF LP Fc 10000 Hz Q 0.707\n\
            Filter 3: ON HS Fc 8000 Hz Gain -3.5 dB Q 0.717\n";
        let bands = parse_autoeq(text).unwrap();
        assert_eq!(bands.len(), 2);
        assert_eq!(bands[0].kind, EqBandKind::Peaking);
        assert_eq!(bands[0].freq_hz, 105.0);
        assert_eq!(bands[0].gain_db, 4.0);
        assert_eq!(bands[0].q, 1.41);
        assert_eq!(bands[1].kind, EqBandKind::HighShelf);
        assert_eq!(bands[1].gain_db, -3.5);
    }

    #[test]
    fn parses_graphiceq_and_measured_target_curves() {
        // 1. GraphicEQ line (including negative bass dip and HF boost)
        let graphic = "GraphicEQ: 25 -4.0; 100 -2.0; 1000 0.0; 4000 3.0; 10000 4.0; 16000 4.0";
        let bands = parse_autoeq(graphic).unwrap();
        assert!(!bands.is_empty());
        let response_at = |f: f64| -> f64 {
            bands
                .iter()
                .map(|b| b.biquad(48_000.0).magnitude_db(48_000.0, f))
                .sum()
        };
        assert!(
            (response_at(25.0) - (-4.0)).abs() < 0.8,
            "25 Hz fitted response={}, expected ≈ -4.0",
            response_at(25.0)
        );
        assert!(
            (response_at(4000.0) - 3.0).abs() < 0.8,
            "4 kHz fitted response={}, expected ≈ 3.0",
            response_at(4000.0)
        );

        // 2. Measured AutoEq CSV with `raw` + `target` -> `target - raw` compensation
        let csv = "frequency,raw,target\n25,95.0,100.0\n100,98.0,100.0\n1000,100.0,100.0\n6300,104.0,100.0\n16000,102.0,100.0\n";
        let csv_bands = parse_autoeq(csv).unwrap();
        let csv_resp = |f: f64| -> f64 {
            csv_bands
                .iter()
                .map(|b| b.biquad(48_000.0).magnitude_db(48_000.0, f))
                .sum()
        };
        assert!((csv_resp(25.0) - 5.0).abs() < 0.8);
        assert!((csv_resp(6300.0) - (-4.0)).abs() < 0.8);
    }

    #[test]
    fn biquad_above_nyquist_stays_finite_and_bounded() {
        let mut filters = [
            Biquad::peaking(22_050.0, 20_000.0, 1.0, 12.0),
            Biquad::low_shelf(22_050.0, 11_025.0, 0.7, 6.0),
            Biquad::high_shelf(32_000.0, 18_000.0, 0.0, -6.0),
            Biquad::low_pass(0.0, 1000.0, 1.0),
            Biquad::high_pass(48_000.0, -50.0, 1.0),
        ];
        for b in &mut filters {
            for i in 0..1000 {
                let x = if i == 0 { 1.0 } else { 0.5 };
                let y = b.process(x);
                assert!(y.is_finite() && y.abs() <= 2.0, "unstable output {y}");
            }
        }
    }

    #[test]
    fn fit_curve_narrow_range_invents_no_bands() {
        // 20-22 kHz only: no ISO center in range -> no bands at all.
        let pts = vec![(20_000.0, -6.0), (21_000.0, -6.0), (22_000.0, -6.0)];
        assert!(fit_curve_to_bands(&pts).is_empty());
    }

    #[test]
    fn fit_curve_unsorted_input_matches_sorted() {
        let sorted = vec![
            (100.0, 2.0),
            (250.0, 1.0),
            (1000.0, -2.0),
            (4000.0, 1.0),
            (12000.0, -1.0),
        ];
        let mut shuffled = sorted.clone();
        shuffled.reverse();
        shuffled.push((f64::NAN, 5.0));
        shuffled.push((500.0, f64::INFINITY));
        assert_eq!(fit_curve_to_bands(&shuffled), fit_curve_to_bands(&sorted));
    }

    #[test]
    fn autoeq_parametric_rejects_nan() {
        let text = "Preamp: -3 dB\nFilter 1: ON PK Fc NaN Hz Gain -4 dB Q 2\n\
                    Filter 2: ON PK Fc 1000 Hz Gain NaN dB Q 2\n\
                    Filter 3: ON PK Fc 250 Hz Gain 3 dB Q 1.4\n";
        let bands = parse_autoeq(text).unwrap();
        // NaN-frequency band dropped; NaN gain neutralizes to 0 dB (identity).
        assert_eq!(bands.len(), 2);
        assert!(bands
            .iter()
            .all(|b| b.freq_hz.is_finite() && b.gain_db.is_finite() && b.q.is_finite()));
        assert_eq!(bands[0].freq_hz, 1000.0);
        assert_eq!(bands[0].gain_db, 0.0);
        assert_eq!(bands[1].freq_hz, 250.0);
    }

    #[test]
    fn measured_curve_unrecognized_header_errors() {
        let text = "frequency,foo,bar\n100,90,1\n1000,85,2\n10000,80,3\n";
        assert!(parse_autoeq(text).is_err());
    }

    #[test]
    fn magnitude_db_never_panics_on_bad_inputs() {
        let b = Biquad::peaking(48_000.0, 1000.0, 1.0, 3.0);
        assert_eq!(b.magnitude_db(f64::NAN, 1000.0), 0.0);
        assert_eq!(b.magnitude_db(48_000.0, f64::NAN), 0.0);
        assert_eq!(b.magnitude_db(1.0, 0.5), 0.0);
        assert!(b.magnitude_db(48_000.0, 1000.0).is_finite());
    }

    #[test]
    fn replaygain_rejects_non_finite_values() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let g = replaygain_linear(Some(bad), None, None, 0.0, ReplayGainMode::Track);
            assert_eq!(g, 1.0, "bad track_db={bad}");
            let g = replaygain_linear(Some(bad), None, Some(0.9), 0.0, ReplayGainMode::Track);
            assert_eq!(g, 1.0, "bad track_db={bad} with peak");
            let g = replaygain_linear(Some(-6.0), None, Some(bad), 0.0, ReplayGainMode::Track);
            assert!(g.is_finite() && (g - db_to_gain(-6.0)).abs() < 1e-6);
            let g = replaygain_linear(Some(-6.0), None, None, bad, ReplayGainMode::Track);
            assert!(g.is_finite() && (g - db_to_gain(-6.0)).abs() < 1e-6);
        }
        // Extreme finite sum overflowing powf to +inf must fall back to 1.0.
        assert_eq!(
            replaygain_linear(Some(1e5), None, None, 0.0, ReplayGainMode::Track),
            1.0
        );
    }

    #[test]
    fn autoeq_strips_bom_supports_aliases_and_skips_preamble() {
        let apo = "\u{feff}Filter 1: ON LSC Fc 100 Hz Gain 3.0 dB Q 0.707\n\
                   Filter 2: ON HSC Fc 8000 Hz Gain -2.0 dB Q 0.707\n";
        let bands = parse_autoeq(apo).unwrap();
        assert_eq!(bands.len(), 2);
        assert_eq!(bands[0].kind, EqBandKind::LowShelf);
        assert_eq!(bands[1].kind, EqBandKind::HighShelf);

        let csv = "Device: HD650\nlabel,frequency,equalization\nrow1,100,-2.0\nrow2,1000,0.0\nrow3,8000,3.0\n";
        let curve = parse_autoeq(csv).unwrap();
        assert!(!curve.is_empty());
    }
}
