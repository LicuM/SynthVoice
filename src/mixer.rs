//! Per-listener spatial mixing.
//!
//! This is the part a Janus AudioBridge cannot do. AudioBridge produces ONE shared
//! mix per room (its `spatial_audio` option only pans each participant inside that
//! single shared stereo image), whereas Linden Lab's design requires the mix to be
//! computed from each LISTENER's own position and orientation: A hears B on their
//! left while B simultaneously hears A on their right.
//!
//! Everything runs on a 20 ms grid at 48 kHz:
//!   * every speaker is decoded to MONO (one decoder per speaker),
//!   * for each listener we sum every OTHER speaker with that listener's distance
//!     gain, per-user gain and mute applied, panned into stereo,
//!   * the result is encoded once per listener.
//!
//! Cost is O(N^2) frame adds per tick, which at the crowd sizes a region sees is
//! negligible; the Opus encodes (one per listener per 20 ms) dominate.

/// Opus internal clock for WebRTC. Source: llvoicewebrtc.cpp registers Opus at
/// 48000 in the SDP it offers; webrtc's MIME_TYPE_OPUS is defined at 48 kHz.
pub const SAMPLE_RATE: u32 = 48_000;

/// 20 ms of audio at 48 kHz, per channel. This is the standard WebRTC Opus frame
/// and what the viewer's encoder produces.
pub const FRAME_SAMPLES: usize = 960;

/// Distance model constants (Craft-World choice, 2026-12-17).
///
/// Full voice up to REF_DISTANCE, silence at MAX_DISTANCE. These replace the Vivox
/// channel defaults the fork started from (VivoxVoiceModule.cs:77/80: 10 m clamping,
/// 60 m max range, linear curve). MAX_DISTANCE now equals MAX_AUDIO_DIST, the
/// viewer's own 50 m tether.
pub const REF_DISTANCE: f64 = 8.0;
pub const MAX_DISTANCE: f64 = 50.0;

/// Hard cutoff the VIEWER itself enforces on the listener position.
/// Source: llvoicewebrtc.cpp:88 MAX_AUDIO_DIST = 50.0f, applied in enforceTether
/// (:1188-1200) so a camera further than 50 m from the avatar cannot be used to
/// eavesdrop. We re-apply it here because the tether must be server-enforced —
/// llvoicewebrtc.cpp:1209-1212 says as much, and a modified client could simply
/// not clamp.
pub const MAX_AUDIO_DIST: f64 = 50.0;

/// Distance attenuation, logarithmic model: full voice up to REF_DISTANCE, silence
/// at MAX_DISTANCE, and every doubling of the distance removes the same share of
/// gain (8 m 1.00, 16 m 0.62, 20 m 0.50, 25 m 0.38, 35 m 0.20, 45 m 0.06).
pub fn distance_gain(distance: f64) -> f32 {
    if distance <= REF_DISTANCE {
        return 1.0;
    }
    if distance >= MAX_DISTANCE {
        return 0.0;
    }
    (1.0 - (distance / REF_DISTANCE).ln() / (MAX_DISTANCE / REF_DISTANCE).ln()) as f32
}

/// Clamp a listener (ear) position to within MAX_AUDIO_DIST of the avatar.
///
/// Source: llvoicewebrtc.cpp:1188-1200 enforceTether — the same computation, done
/// client-side. Doing it again here is deliberate, not redundant.
pub fn tether(listener: [f64; 3], avatar: [f64; 3]) -> [f64; 3] {
    let off = [
        listener[0] - avatar[0],
        listener[1] - avatar[1],
        listener[2] - avatar[2],
    ];
    let d = (off[0] * off[0] + off[1] * off[1] + off[2] * off[2]).sqrt();
    if d <= MAX_AUDIO_DIST || d == 0.0 {
        return listener;
    }
    let k = MAX_AUDIO_DIST / d;
    [
        avatar[0] + off[0] * k,
        avatar[1] + off[1] * k,
        avatar[2] + off[2] * k,
    ]
}

/// Rotate a world-space vector into the listener's local frame using the
/// conjugate of the listener's orientation quaternion.
///
/// The quaternion arrives as (x, y, z, w) — llvoicewebrtc.cpp:1231-1236 writes
/// mListenerRot[0..3] in that order, and LLQuaternion stores x,y,z,w.
fn world_to_local(v: [f64; 3], q: [f64; 4]) -> [f64; 3] {
    // Conjugate: negate the vector part.
    let (qx, qy, qz, qw) = (-q[0], -q[1], -q[2], q[3]);
    // Standard quaternion-vector rotation: v' = q * v * q^-1, expanded.
    let tx = 2.0 * (qy * v[2] - qz * v[1]);
    let ty = 2.0 * (qz * v[0] - qx * v[2]);
    let tz = 2.0 * (qx * v[1] - qy * v[0]);
    [
        v[0] + qw * tx + (qy * tz - qz * ty),
        v[1] + qw * ty + (qz * tx - qx * tz),
        v[2] + qw * tz + (qx * ty - qy * tx),
    ]
}

/// Constant-power stereo pan weights (left, right) for a speaker heard by a
/// listener at the given orientation.
///
/// SL/OpenSim is Z-up with X east and Y north, and an agent's (or camera's) local
/// frame is X = forward ("at"), Y = left, Z = up: with the identity rotation the
/// avatar faces EAST. After rotating into that frame the listener's right is local
/// -Y, so -local[1] drives the pan. (Until 2026-12-17 this used local +X as "right",
/// a 90-degree error: a speaker in front was heard on the right, one behind on the
/// left, and side speakers in the centre.) We use the constant-power (sin/cos) law
/// so a source moving across the front does not change apparent loudness.
pub fn pan_weights(speaker_world: [f64; 3], listener_pos: [f64; 3], listener_rot: [f64; 4]) -> (f32, f32) {
    let (_, right) = horizontal_direction(speaker_world, listener_pos, listener_rot);
    // right is -1 (hard left) .. +1 (hard right); map to 0..PI/2.
    let angle = (right.clamp(-1.0, 1.0) + 1.0) * (std::f64::consts::FRAC_PI_4);
    (angle.cos() as f32, angle.sin() as f32)
}

/// Gain directly behind the listener: -3 dB. Stereo panning alone cannot tell front
/// from back, so a speaker behind is made slightly quieter as a cue.
pub const REAR_GAIN: f32 = 0.708;

/// Front/back cue: 1.0 in front and at the sides, sliding smoothly down to REAR_GAIN
/// directly behind the listener.
pub fn rear_gain(speaker_world: [f64; 3], listener_pos: [f64; 3], listener_rot: [f64; 4]) -> f32 {
    let (forward, _) = horizontal_direction(speaker_world, listener_pos, listener_rot);
    let behind = (-forward).clamp(0.0, 1.0) as f32;
    1.0 - (1.0 - REAR_GAIN) * behind
}

/// Direction of the speaker in the listener's horizontal plane, as unit components
/// (forward, right). A speaker exactly above or below the listener is (0, 0).
fn horizontal_direction(speaker_world: [f64; 3], listener_pos: [f64; 3], listener_rot: [f64; 4]) -> (f64, f64) {
    let rel = [
        speaker_world[0] - listener_pos[0],
        speaker_world[1] - listener_pos[1],
        speaker_world[2] - listener_pos[2],
    ];
    let local = world_to_local(rel, listener_rot);
    let horiz = (local[0] * local[0] + local[1] * local[1]).sqrt();
    // Directly on top of the listener: centre it rather than dividing by zero.
    if horiz < 1e-6 {
        return (0.0, 0.0);
    }
    (local[0] / horiz, -local[1] / horiz)
}

/// Normalised RMS that maps exactly onto the viewer's speaking threshold.
///
/// -40 dBFS: quiet-but-clear speech. Above it the indicator lights, below it room
/// tone and breath do not. This is the one value here NOT derivable from the
/// viewer: its own curve is fed by `microphoneEnergy`, a windowed RMS on libwebrtc's
/// internal sample scale (llwebrtc.cpp:269) which is not the normalised [-1,1] our
/// mixed frames use, so the two cannot be equated by reading the source alone.
/// Calibrate against real speech if the indicator proves too eager or too deaf.
pub const REF_RMS: f32 = 0.01;

/// RMS level of a mono frame, mapped to the viewer's 0-128 `p` scale.
///
/// The viewer computes `mLevel = p / 128.0` and treats `mLevel > SPEAKING_AUDIO_LEVEL`
/// (0.30) as speaking. For its OWN microphone it derives that level from
/// llwebrtc.cpp's `-20 * log10(microphoneEnergy)` passed through
/// `LEVEL_START_POINT - LEVEL_SCALE * x` (0.18 - 0.005x), which reduces to
///
///     level = 0.18 + 0.1 * log10(energy)
///
/// i.e. LOGARITHMIC in amplitude. This function used to map its own RMS LINEARLY
/// (`rms * 4.0`), and no scale factor can reconcile a linear map with a log one:
/// they agree at a single point and diverge either side, so a remote speaker's
/// indicator lit at a different loudness than the listener's own. Same log law here,
/// anchored so REF_RMS lands on the threshold rather than on the viewer's 0.18
/// intercept, which belongs to a different input scale.
pub fn level_to_wire(frame: &[f32]) -> u8 {
    if frame.is_empty() {
        return 0;
    }
    let sum: f32 = frame.iter().map(|s| s * s).sum();
    let rms = (sum / frame.len() as f32).sqrt();
    if rms <= 0.0 {
        return 0;
    }
    let level = crate::proto::SPEAKING_AUDIO_LEVEL + 0.1 * (rms / REF_RMS).log10();
    let clamped = level.clamp(0.0, 1.0);
    (clamped * crate::proto::LEVEL_SCALE_TO_WIRE).min(127.0) as u8
}

/// Biquad filter (RBJ "Audio EQ Cookbook" formulas), one state per speaker.
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl Biquad {
    fn from(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        Biquad {
            b0: (b0 / a0) as f32,
            b1: (b1 / a0) as f32,
            b2: (b2 / a0) as f32,
            a1: (a1 / a0) as f32,
            a2: (a2 / a0) as f32,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    /// High-pass: removes rumble, mic bumps and hum below f0.
    pub fn highpass(f0: f64, q: f64) -> Self {
        let w = 2.0 * std::f64::consts::PI * f0 / SAMPLE_RATE as f64;
        let (c, alpha) = (w.cos(), w.sin() / (2.0 * q));
        Self::from((1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0, 1.0 + alpha, -2.0 * c, 1.0 - alpha)
    }

    /// Peaking bell: raises (or lowers) the band around f0 by gain_db.
    pub fn peaking(f0: f64, q: f64, gain_db: f64) -> Self {
        let a = 10f64.powf(gain_db / 40.0);
        let w = 2.0 * std::f64::consts::PI * f0 / SAMPLE_RATE as f64;
        let (c, alpha) = (w.cos(), w.sin() / (2.0 * q));
        Self::from(1.0 + alpha * a, -2.0 * c, 1.0 - alpha * a, 1.0 + alpha / a, -2.0 * c, 1.0 - alpha / a)
    }

    pub fn process(&mut self, buf: &mut [f32]) {
        for s in buf.iter_mut() {
            let x = *s;
            let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2 - self.a1 * self.y1 - self.a2 * self.y2;
            self.x2 = self.x1;
            self.x1 = x;
            self.y2 = self.y1;
            self.y1 = y;
            *s = y;
        }
    }
}

/// Chain applied to every voice BEFORE the mix: high-pass at 90 Hz and +3 dB of
/// "presence" at 3 kHz, the band that makes consonants intelligible.
pub struct VoiceEq {
    hp: Biquad,
    presence: Biquad,
}

impl VoiceEq {
    pub fn new() -> Self {
        VoiceEq {
            hp: Biquad::highpass(90.0, 0.707),
            presence: Biquad::peaking(3000.0, 1.0, 3.0),
        }
    }

    pub fn process(&mut self, buf: &mut [f32]) {
        self.hp.process(buf);
        self.presence.process(buf);
    }
}

/// One speaker's contribution as seen by one listener.
pub struct Contribution<'a> {
    pub frame: &'a [f32],
    pub gain: f32,
    pub pan: (f32, f32),
}

/// Limiter threshold, about -1 dBFS: below it the signal is left untouched.
pub const LIMIT_THRESHOLD: f32 = 0.89;
/// How fast the gain recovers after a peak: +0.05 per 20 ms frame (0.5 -> 1 in 200 ms).
const LIMIT_RELEASE_PER_FRAME: f32 = 0.05;

/// Safety curve: linear up to 0.9, then approaches 1 with no step and no fold-back.
fn soft_knee(x: f32) -> f32 {
    const K: f32 = 0.9;
    let a = x.abs();
    if a <= K {
        return x;
    }
    (K + (1.0 - K) * ((a - K) / (1.0 - K)).tanh()).copysign(x)
}

/// Sum contributions into an interleaved stereo buffer and limit it.
///
/// `out` must be 2 * FRAME_SAMPLES long. `limiter_gain` is THIS listener's limiter
/// state: a gain that drops at once when the mix exceeds LIMIT_THRESHOLD and recovers
/// slowly, ramped sample by sample, so a peak lowers the whole frame evenly instead of
/// cutting single crests. The previous code applied tanh only to samples beyond 1.0,
/// and tanh(1.0) = 0.76: a sample at 1.01 dropped to 0.77, a step on every crest that
/// made loud voices crackle.
pub fn mix_stereo(contributions: &[Contribution<'_>], out: &mut [f32], limiter_gain: &mut f32) {
    debug_assert_eq!(out.len(), FRAME_SAMPLES * 2);
    out.fill(0.0);
    for c in contributions {
        if c.gain <= 0.0 {
            continue;
        }
        let gl = c.gain * c.pan.0;
        let gr = c.gain * c.pan.1;
        for (i, s) in c.frame.iter().take(FRAME_SAMPLES).enumerate() {
            out[i * 2] += s * gl;
            out[i * 2 + 1] += s * gr;
        }
    }
    let peak = out.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let target = if peak > LIMIT_THRESHOLD { LIMIT_THRESHOLD / peak } else { 1.0 };
    let start = *limiter_gain;
    let end = if target < start {
        target
    } else {
        (start + LIMIT_RELEASE_PER_FRAME).min(target)
    };
    for i in 0..FRAME_SAMPLES {
        let g = start + (end - start) * (i as f32 + 1.0) / FRAME_SAMPLES as f32;
        out[i * 2] = soft_knee(out[i * 2] * g);
        out[i * 2 + 1] = soft_knee(out[i * 2 + 1] * g);
    }
    *limiter_gain = end;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distance_gain_matches_documented_range() {
        // Inside the clamping distance: no attenuation at all.
        assert_eq!(distance_gain(0.0), 1.0);
        assert_eq!(distance_gain(8.0), 1.0);
        // Silent at and beyond the documented max range.
        assert_eq!(distance_gain(50.0), 0.0);
        assert_eq!(distance_gain(1000.0), 0.0);
        // Logarithmic model: half gain at the GEOMETRIC mean of 8 and 50, i.e. 20 m.
        assert!((distance_gain(20.0) - 0.5).abs() < 1e-6);
        // Monotonic: never louder further away.
        let mut prev = 1.0f32;
        for d in 8..=50 {
            let g = distance_gain(d as f64);
            assert!(g <= prev, "gain rose at {d} m");
            prev = g;
        }
    }

    #[test]
    fn limiter_leaves_normal_speech_untouched_and_never_folds_back() {
        // Below the threshold: bit-exact passthrough.
        let quiet = vec![0.5f32; FRAME_SAMPLES];
        let c = vec![Contribution { frame: &quiet, gain: 1.0, pan: (1.0, 1.0) }];
        let mut out = vec![0.0f32; FRAME_SAMPLES * 2];
        let mut g = 1.0;
        mix_stereo(&c, &mut out, &mut g);
        assert!(out.iter().all(|s| (*s - 0.5).abs() < 1e-6));
        assert_eq!(g, 1.0);

        // A smooth ramp crossing full scale must come out without steps: the old
        // tanh-beyond-1.0 turned 1.01 into 0.77, a jump of 0.24 between two adjacent
        // samples, which is what made loud voices crackle. Input steps are ~0.002.
        let ramp: Vec<f32> = (0..FRAME_SAMPLES).map(|i| i as f32 / FRAME_SAMPLES as f32 * 2.0).collect();
        let c = vec![Contribution { frame: &ramp, gain: 1.0, pan: (1.0, 0.0) }];
        let mut g = 1.0;
        mix_stereo(&c, &mut out, &mut g);
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        let max_step = left.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
        assert!(max_step < 0.01, "limited output must have no steps, max step {max_step}");
        assert!(left.iter().all(|s| s.abs() <= 1.0));
        assert!(g < 1.0, "a peak of 2.0 must lower the limiter gain");
    }

    #[test]
    fn voice_eq_removes_dc_and_keeps_speech_band() {
        let mut eq = VoiceEq::new();
        // DC (0 Hz) is below the high-pass: it must die out.
        let mut dc = vec![0.5f32; FRAME_SAMPLES * 10];
        eq.process(&mut dc);
        assert!(dc[dc.len() - 1].abs() < 0.01, "DC should be removed, got {}", dc[dc.len() - 1]);
        // 1 kHz passes at roughly unity.
        let mut eq = VoiceEq::new();
        let mut tone: Vec<f32> = (0..FRAME_SAMPLES * 10)
            .map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / SAMPLE_RATE as f32).sin() * 0.5)
            .collect();
        eq.process(&mut tone);
        let peak = tone[FRAME_SAMPLES * 5..].iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.45 && peak < 0.65, "1 kHz should pass near unity, peak {peak}");
    }

    #[test]
    fn tether_clamps_beyond_fifty_metres() {
        let avatar = [0.0, 0.0, 0.0];
        // 100 m east must come back to exactly 50 m east.
        let t = tether([100.0, 0.0, 0.0], avatar);
        assert!((t[0] - 50.0).abs() < 1e-9);
        // Inside the tether is untouched.
        let t = tether([10.0, 0.0, 0.0], avatar);
        assert_eq!(t, [10.0, 0.0, 0.0]);
    }

    #[test]
    fn pan_follows_the_sl_frame_of_an_east_facing_listener() {
        // Identity rotation: the avatar faces east (+X); its left is north (+Y).
        let ident = [0.0, 0.0, 0.0, 1.0];
        let (l, r) = pan_weights([0.0, -10.0, 0.0], [0.0, 0.0, 0.0], ident);
        assert!(r > l, "south should be on the right, got l={l} r={r}");

        let (l, r) = pan_weights([0.0, 10.0, 0.0], [0.0, 0.0, 0.0], ident);
        assert!(l > r, "north should be on the left, got l={l} r={r}");
    }

    #[test]
    fn turning_the_listener_moves_the_speaker() {
        // Turned 90 degrees left (facing north): a speaker to the east is now on the right.
        let s = std::f64::consts::FRAC_1_SQRT_2;
        let north = [0.0, 0.0, s, s];
        let (l, r) = pan_weights([10.0, 0.0, 0.0], [0.0, 0.0, 0.0], north);
        assert!(r > l * 10.0, "east must be hard right when facing north, got l={l} r={r}");
        // And a speaker to the north is now straight ahead, at full gain.
        let (l, r) = pan_weights([0.0, 10.0, 0.0], [0.0, 0.0, 0.0], north);
        assert!((l - r).abs() < 1e-5, "north must be centred when facing north, got l={l} r={r}");
        assert!((rear_gain([0.0, 10.0, 0.0], [0.0, 0.0, 0.0], north) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn rear_gain_is_minus_3_db_behind_and_unity_in_front_and_at_the_sides() {
        let ident = [0.0, 0.0, 0.0, 1.0];
        let o = [0.0, 0.0, 0.0];
        assert!((rear_gain([10.0, 0.0, 0.0], o, ident) - 1.0).abs() < 1e-6, "front");
        assert!((rear_gain([0.0, 10.0, 0.0], o, ident) - 1.0).abs() < 1e-6, "left side");
        assert!((rear_gain([0.0, -10.0, 0.0], o, ident) - 1.0).abs() < 1e-6, "right side");
        assert!((rear_gain([-10.0, 0.0, 0.0], o, ident) - REAR_GAIN).abs() < 1e-6, "behind");
        // Diagonally behind is in between.
        let g = rear_gain([-10.0, 10.0, 0.0], o, ident);
        assert!(g > REAR_GAIN && g < 1.0, "diagonal behind {g}");
    }

    #[test]
    fn pan_is_constant_power() {
        let ident = [0.0, 0.0, 0.0, 1.0];
        for pos in [[10.0, 0.0, 0.0], [0.0, 10.0, 0.0], [-3.0, 4.0, 0.0]] {
            let (l, r) = pan_weights(pos, [0.0, 0.0, 0.0], ident);
            let power = l * l + r * r;
            assert!((power - 1.0).abs() < 1e-5, "power {power} for {pos:?}");
        }
    }

    #[test]
    fn straight_ahead_and_behind_are_centred() {
        let ident = [0.0, 0.0, 0.0, 1.0];
        for pos in [[10.0, 0.0, 0.0], [-10.0, 0.0, 0.0]] {
            let (l, r) = pan_weights(pos, [0.0, 0.0, 0.0], ident);
            assert!((l - r).abs() < 1e-5, "front/back should be centred, got l={l} r={r}");
        }
    }

    #[test]
    fn mix_writes_interleaved_stereo_and_soft_clips() {
        let frame = vec![0.5f32; FRAME_SAMPLES];
        let contribs = vec![Contribution {
            frame: &frame,
            gain: 1.0,
            pan: (1.0, 0.0),
        }];
        let mut out = vec![0.0f32; FRAME_SAMPLES * 2];
        mix_stereo(&contribs, &mut out, &mut 1.0);
        assert!((out[0] - 0.5).abs() < 1e-6, "left carries the signal");
        assert_eq!(out[1], 0.0, "hard-left pan leaves the right channel silent");

        // Many loud sources must not exceed full scale.
        let loud = vec![1.0f32; FRAME_SAMPLES];
        let many: Vec<Contribution<'_>> = (0..8)
            .map(|_| Contribution { frame: &loud, gain: 1.0, pan: (1.0, 1.0) })
            .collect();
        mix_stereo(&many, &mut out, &mut 1.0);
        assert!(out.iter().all(|s| s.abs() <= 1.0), "soft clip bounds output");
    }

    #[test]
    fn silent_frame_reports_zero_level() {
        assert_eq!(level_to_wire(&[0.0; FRAME_SAMPLES]), 0);
        // A loud frame must clear the viewer's speaking threshold of 0.30.
        let loud = level_to_wire(&[0.5; FRAME_SAMPLES]);
        assert!(
            (loud as f32 / crate::proto::LEVEL_SCALE_TO_WIRE) > crate::proto::SPEAKING_AUDIO_LEVEL,
            "loud frame level {loud} should read as speaking"
        );
    }

    #[test]
    fn reference_rms_lands_exactly_on_the_speaking_threshold() {
        let wire = level_to_wire(&[REF_RMS; FRAME_SAMPLES]);
        let level = wire as f32 / crate::proto::LEVEL_SCALE_TO_WIRE;
        assert!(
            (level - crate::proto::SPEAKING_AUDIO_LEVEL).abs() < 0.01,
            "REF_RMS should sit on the threshold, got {level}"
        );
    }

    #[test]
    fn level_is_logarithmic_not_linear() {
        // The viewer's own curve is level = 0.18 + 0.1*log10(energy): each factor of
        // ten in amplitude is a FIXED +0.1 step, not a proportional one. Pin that
        // shape - a linear map would give steps growing with amplitude.
        let l1 = level_to_wire(&[REF_RMS; FRAME_SAMPLES]) as f32;
        let l10 = level_to_wire(&[REF_RMS * 10.0; FRAME_SAMPLES]) as f32;
        let l100 = level_to_wire(&[REF_RMS * 100.0; FRAME_SAMPLES]) as f32;

        let step_low = l10 - l1;
        let step_high = l100 - l10;
        assert!(
            (step_low - step_high).abs() < 2.0,
            "each decade must be the same step: {step_low} vs {step_high}"
        );
        // And that step is 0.1 on the viewer's 0..1 scale, i.e. ~12.8 wire units.
        assert!(
            (step_low - 0.1 * crate::proto::LEVEL_SCALE_TO_WIRE).abs() < 2.0,
            "a decade should be ~12.8 wire units, got {step_low}"
        );
    }

    #[test]
    fn quiet_room_tone_does_not_read_as_speaking() {
        // A decade below the reference is 0.30 - 0.1 = 0.20, under the threshold.
        let quiet = level_to_wire(&[REF_RMS / 10.0; FRAME_SAMPLES]);
        assert!(
            (quiet as f32 / crate::proto::LEVEL_SCALE_TO_WIRE) < crate::proto::SPEAKING_AUDIO_LEVEL,
            "room tone should not light the indicator, got {quiet}"
        );
    }
}
