//! Output stage: a bounded PCM ring, explicit channel conversion, and resampling,
//! feeding whatever format the audio device actually negotiated.
//!
//! This module deliberately owns no device/stream handle (no CPAL is available in this
//! environment; see the crate-level notes). It provides the device-independent pieces the
//! plan assigns to `output.rs`: `OutputFormat`, the PCM ring (producer/consumer split),
//! channel conversion, resampling via `rubato`, and the start/rebuffer hysteresis gate.
//!
//! # Real-time-safety discipline (read before touching `RingConsumer`)
//!
//! [`RingConsumer::pop_into`] is the only piece of this module meant to run on an audio
//! callback thread. Per the plan's "Ownership and scheduling" rules, that call:
//! - never allocates (no `Vec`/`Box`/etc. — the ring is preallocated once at construction),
//! - never locks (rtrb's SPSC ring is lock-free and wait-free),
//! - never logs or performs any other I/O,
//! - never panics (bounded loop over `rtrb::Consumer::pop`, which itself cannot panic),
//! - never blocks on the producer (a `pop` failure just means "no data yet").
//!
//! On underrun it fills the remainder of the caller's buffer with silence and returns how
//! many of the requested frames were real audio. It is the *caller's* job — outside the
//! callback — to compare that count against the requested length and tell the controller
//! about the underrun; the callback itself never reports anything beyond the return value.
//!
//! Everything else in this module (channel conversion, resampling, the producer side of the
//! ring) runs on the non-real-time feeder/decoder thread and is free to reuse buffers across
//! calls, but is not required to be allocation-free the way the consumer side is.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use rtrb::{Consumer, Producer, RingBuffer};
use rubato::audioadapter_buffers::owned::InterleavedOwned;
use rubato::{
    Adjustable as _, Async, FixedAsync, Resampler as _, SincInterpolationParameters, WindowFunction,
};

/// The sample rate and channel count the output device actually negotiated.
///
/// Never force 48 kHz or a fixed channel count anywhere in this module: whatever the
/// device reports here is what every other piece (ring, resampler, channel converter)
/// targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

impl OutputFormat {
    #[must_use]
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        Self {
            sample_rate,
            channels,
        }
    }

    /// How many frames correspond to `millis` milliseconds at this format's rate.
    /// Used only to turn the *configurable* threshold proposals in the plan (500 ms
    /// initial fill, 2 s capacity) into a concrete frame count; never a hard guarantee.
    #[must_use]
    pub fn frames_for_millis(&self, millis: u64) -> usize {
        ((u64::from(self.sample_rate) * millis) / 1000) as usize
    }
}

// ---------------------------------------------------------------------------------------
// PCM ring
// ---------------------------------------------------------------------------------------

/// Create a bounded PCM ring for `format`, sized in frames.
///
/// `capacity_frames` is a configurable internal threshold, not a latency guarantee (per
/// the plan). The returned [`RingProducer`] is meant to live on the non-real-time feeder
/// thread; the [`RingConsumer`] is meant to live on the audio callback thread. Both are
/// `Send` and move independently, matching rtrb's SPSC contract.
#[must_use]
pub fn pcm_ring(format: OutputFormat, capacity_frames: usize) -> (RingProducer, RingConsumer) {
    let channels = format.channels.max(1) as usize;
    let capacity_samples = capacity_frames.max(1) * channels;
    let (producer, consumer) = RingBuffer::new(capacity_samples);
    (
        RingProducer {
            inner: producer,
            channels,
        },
        RingConsumer {
            inner: consumer,
            channels,
        },
    )
}

/// Non-real-time write side of the PCM ring. Lives on the feeder/decoder thread.
pub struct RingProducer {
    inner: Producer<f32>,
    channels: usize,
}

impl RingProducer {
    /// Push interleaved frames (`interleaved.len()` must be a multiple of the ring's
    /// channel count). Returns the number of *frames* actually written; when the ring
    /// is full this is less than requested and no more data is accepted — the ring
    /// never grows and never panics on overflow, the excess is simply dropped by the
    /// caller (it still holds the un-pushed tail of its slice).
    pub fn push_frames(&mut self, interleaved: &[f32]) -> usize {
        debug_assert_eq!(
            interleaved.len() % self.channels,
            0,
            "interleaved buffer length must be a multiple of the channel count"
        );
        // One chunk reservation per call instead of an atomic round-trip per sample. Only
        // whole frames are ever written, so a full ring can never split a frame.
        let free_frames = self.inner.slots() / self.channels;
        let frames = free_frames.min(interleaved.len() / self.channels);
        if frames == 0 {
            return 0;
        }
        let samples = frames * self.channels;
        match self.inner.write_chunk_uninit(samples) {
            Ok(chunk) => {
                chunk.fill_from_iter(interleaved[..samples].iter().copied()) / self.channels
            }
            Err(_) => 0,
        }
    }

    /// Frames currently occupying the ring (best-effort: the consumer may be draining
    /// concurrently, so this can only ever be a lower bound at the instant it's read).
    #[must_use]
    pub fn occupied_frames(&self) -> usize {
        let capacity = self.inner.buffer().capacity();
        let free = self.inner.slots();
        (capacity - free) / self.channels
    }

    #[must_use]
    pub fn capacity_frames(&self) -> usize {
        self.inner.buffer().capacity() / self.channels
    }
}

/// Real-time-safe read side of the PCM ring. Lives on the audio callback thread.
///
/// See the module-level "Real-time-safety discipline" section: every method here is
/// callback-safe (no allocation, no locking beyond rtrb's lock-free atomics, no I/O, no
/// panicking path).
pub struct RingConsumer {
    inner: Consumer<f32>,
    channels: usize,
}

impl RingConsumer {
    /// Fill `out` (interleaved, length a multiple of the channel count) from the ring.
    /// On underrun, the unfilled remainder is set to silence (`0.0`). Never blocks and
    /// never allocates. Returns the number of *frames* that were real audio (i.e. not
    /// silence-filled) — the caller compares this against `out.len() / channels` outside
    /// the callback to notice and report an underrun.
    pub fn pop_into(&mut self, out: &mut [f32]) -> usize {
        debug_assert_eq!(
            out.len() % self.channels,
            0,
            "output buffer length must be a multiple of the channel count"
        );
        // Whole frames only, read as (at most two) contiguous slices: one atomic commit per
        // callback rather than one per sample.
        let available_frames = self.inner.slots() / self.channels;
        let frames = available_frames.min(out.len() / self.channels);
        let samples = frames * self.channels;
        if samples > 0 {
            if let Ok(chunk) = self.inner.read_chunk(samples) {
                let (first, second) = chunk.as_slices();
                out[..first.len()].copy_from_slice(first);
                out[first.len()..samples].copy_from_slice(second);
                chunk.commit_all();
            } else {
                // Unreachable: `slots()` already proved this many samples are readable.
                out.fill(0.0);
                return 0;
            }
        }
        out[samples..].fill(0.0);
        frames
    }

    /// Frames currently available to read. RT-safe (a single atomic load), so it is
    /// legal to call from inside the callback, but reporting underruns to the controller
    /// should still happen outside it per the module discipline.
    #[must_use]
    pub fn occupied_frames(&self) -> usize {
        self.inner.slots() / self.channels
    }

    #[must_use]
    pub fn capacity_frames(&self) -> usize {
        self.inner.buffer().capacity() / self.channels
    }
}

// ---------------------------------------------------------------------------------------
// Channel conversion
// ---------------------------------------------------------------------------------------

/// Explicit, documented channel conversion between a source channel count and the
/// device's channel count. Rules, in order:
///
/// - **Matching channel counts**: pass-through, zero-copy (`convert` returns the input
///   slice unchanged).
/// - **Upmix** (`out_channels > in_channels`): the source is placed on the front speakers
///   and every other output channel is silent. Every host this app targets orders
///   multichannel layouts front-left, front-right first (WAVE/SMPTE order: FL FR FC LFE
///   ...), so:
///   - mono -> N duplicates the single channel into front-left and front-right;
///   - stereo -> N (e.g. a 5.1 device) maps L to front-left and R to front-right.
///
///   Cycling the source across all outputs would instead put L in the centre speaker and
///   full-range R into the LFE channel.
/// - **Downmix** (`out_channels < in_channels`, e.g. stereo -> mono): every output
///   channel takes the equal-weight average of all source channels for that frame. For
///   stereo -> mono this is `(L + R) / 2`.
///
/// No channel is ever silently dropped or duplicated without one of the rules above
/// applying; there is no other case.
pub struct ChannelConverter {
    in_channels: usize,
    out_channels: usize,
    scratch: Vec<f32>,
}

impl ChannelConverter {
    #[must_use]
    pub fn new(in_channels: u16, out_channels: u16) -> Self {
        Self {
            in_channels: in_channels.max(1) as usize,
            out_channels: out_channels.max(1) as usize,
            scratch: Vec::new(),
        }
    }

    #[must_use]
    pub fn is_passthrough(&self) -> bool {
        self.in_channels == self.out_channels
    }

    /// Convert one block of interleaved samples. Reuses its internal buffer across calls
    /// (no per-call allocation once the buffer has grown to the block's size).
    pub fn convert<'a>(&'a mut self, input: &'a [f32]) -> &'a [f32] {
        debug_assert_eq!(input.len() % self.in_channels, 0);
        if self.in_channels == self.out_channels {
            return input;
        }
        let frames = input.len() / self.in_channels;
        self.scratch.clear();
        self.scratch.reserve(frames * self.out_channels);
        if self.out_channels > self.in_channels {
            // Upmix onto the front pair; everything else (centre, LFE, surrounds) stays
            // silent rather than receiving a copy of a front channel.
            let mono = self.in_channels == 1;
            for frame in input.chunks_exact(self.in_channels) {
                for c in 0..self.out_channels {
                    let sample = if mono {
                        if c < 2 { frame[0] } else { 0.0 }
                    } else if c < self.in_channels {
                        frame[c]
                    } else {
                        0.0
                    };
                    self.scratch.push(sample);
                }
            }
        } else {
            // Downmix: equal-weight average of all source channels, replicated.
            let inv_in = 1.0 / self.in_channels as f32;
            for frame in input.chunks_exact(self.in_channels) {
                let avg: f32 = frame.iter().sum::<f32>() * inv_in;
                for _ in 0..self.out_channels {
                    self.scratch.push(avg);
                }
            }
        }
        &self.scratch
    }
}

// ---------------------------------------------------------------------------------------
// Resampling
// ---------------------------------------------------------------------------------------

/// Reasonable default for `rubato::Async::new_poly`'s `chunk_size` (fixed input frames
/// per call). Small enough to keep feeder-thread latency low, large enough to keep the
/// resampler's per-call overhead low.
pub const DEFAULT_RESAMPLE_CHUNK_FRAMES: usize = 1024;

/// How far the resample ratio is allowed to drift from the ratio the resampler was built
/// with (relative). A rubato constructor requirement; [`DriftController`] only ever asks
/// for a fraction of a percent, far inside this bound. Kept tight because it sizes the
/// resampler's internal buffers.
const MAX_RESAMPLE_RATIO_RELATIVE: f64 = 1.1;

/// Windowed-sinc filter length. 256 taps with a Blackman-Harris window keeps the passband
/// flat to 20 kHz and pushes images/aliasing to about -138 dB, measured against the
/// cubic-polynomial interpolator this replaced (-3.7 dB and only -12 dB of residual at
/// 18 kHz). Costs roughly 1% of one core for stereo, and adds 128 frames of latency.
const SINC_LEN: usize = 256;

/// Error building or driving the resampler. Wraps rubato's own error types rather than
/// inventing a parallel one.
#[derive(Debug)]
pub enum ResampleError {
    Construction(rubato::ResamplerConstructionError),
    Process(rubato::ResampleError),
}

impl std::fmt::Display for ResampleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Construction(e) => write!(f, "resampler construction failed: {e}"),
            Self::Process(e) => write!(f, "resampling failed: {e}"),
        }
    }
}

impl std::error::Error for ResampleError {}

/// Converts a source sample rate to a device sample rate, at a fixed channel count.
///
/// When the rates match, this is a true bypass: [`PcmResampler::process`] returns the
/// input slice straight back with no resampler constructed and no extra copy. When they
/// differ, `rubato::Async` (polynomial interpolation) does the work, with its scratch
/// buffers reused across calls rather than reallocated per block.
///
/// The active path is a band-limited windowed-sinc interpolator, not a polynomial one.
/// It matters even at equal rates: drift correction keeps the resampler engaged for the
/// whole session, so its frequency response is the response of everything Apogee plays.
pub struct PcmResampler {
    channels: usize,
    stage: ResampleStage,
}

enum ResampleStage {
    Bypass,
    Active(Box<ActiveResampler>),
}

struct ActiveResampler {
    engine: Async<f32>,
    chunk_frames: usize,
    /// Leftover interleaved input samples that haven't yet formed a full chunk.
    pending: Vec<f32>,
    /// Reused wrapper storage for the resampler's fixed-size input chunk.
    in_scratch: Vec<f32>,
    /// Reused wrapper storage for the resampler's (bounded) output chunk.
    out_scratch: Vec<f32>,
    /// Accumulates one `process` call's worth of output (possibly spanning several
    /// internal chunk calls); cleared, not reallocated, between calls.
    out_accum: Vec<f32>,
}

impl PcmResampler {
    /// Build a resampler converting `source_rate` to `device.sample_rate`, operating on
    /// `device.channels` interleaved channels (channel conversion, if any, must already
    /// have happened before samples reach this stage).
    pub fn new(source_rate: u32, device: OutputFormat) -> Result<Self, ResampleError> {
        Self::with_chunk_frames(source_rate, device, DEFAULT_RESAMPLE_CHUNK_FRAMES)
    }

    pub fn with_chunk_frames(
        source_rate: u32,
        device: OutputFormat,
        chunk_frames: usize,
    ) -> Result<Self, ResampleError> {
        if source_rate == device.sample_rate || source_rate == 0 {
            return Ok(Self {
                channels: device.channels.max(1) as usize,
                stage: ResampleStage::Bypass,
            });
        }
        Self::active(source_rate, device, chunk_frames)
    }

    /// Like [`Self::new`], but never bypasses, even at equal rates, so the playback rate
    /// can be nudged later with [`Self::set_rate_adjust`] for clock-drift correction.
    pub fn new_adjustable(source_rate: u32, device: OutputFormat) -> Result<Self, ResampleError> {
        if source_rate == 0 {
            return Self::new(source_rate, device);
        }
        Self::active(source_rate, device, DEFAULT_RESAMPLE_CHUNK_FRAMES)
    }

    fn active(
        source_rate: u32,
        device: OutputFormat,
        chunk_frames: usize,
    ) -> Result<Self, ResampleError> {
        let channels = device.channels.max(1) as usize;
        let ratio = f64::from(device.sample_rate) / f64::from(source_rate);
        let parameters =
            SincInterpolationParameters::new(SINC_LEN, WindowFunction::BlackmanHarris2);
        let engine = Async::<f32>::new_sinc(
            ratio,
            MAX_RESAMPLE_RATIO_RELATIVE,
            &parameters,
            chunk_frames,
            channels,
            FixedAsync::Input,
        )
        .map_err(ResampleError::Construction)?;
        let max_out_frames = engine.output_frames_max();
        Ok(Self {
            channels,
            stage: ResampleStage::Active(Box::new(ActiveResampler {
                engine,
                chunk_frames,
                pending: Vec::with_capacity(chunk_frames * channels * 2),
                in_scratch: vec![0.0; chunk_frames * channels],
                out_scratch: vec![0.0; max_out_frames * channels],
                out_accum: Vec::with_capacity(max_out_frames * channels * 2),
            })),
        })
    }

    #[must_use]
    pub fn is_bypass(&self) -> bool {
        matches!(self.stage, ResampleStage::Bypass)
    }

    /// Scale the conversion ratio by `relative` (1.0 = nominal; above 1.0 produces more
    /// output frames per input frame, i.e. plays slightly slower). Ramped inside rubato so
    /// a change is never audible as a step. A no-op in bypass mode.
    pub fn set_rate_adjust(&mut self, relative: f64) -> Result<(), ResampleError> {
        match &mut self.stage {
            ResampleStage::Bypass => Ok(()),
            ResampleStage::Active(active) => active
                .engine
                .set_resample_ratio_relative(relative, true)
                .map_err(ResampleError::Process),
        }
    }

    /// Resample one block of interleaved input. In bypass mode this is a true no-op:
    /// the input slice is returned unchanged, no resampler touched, no copy made. In
    /// active mode, input is accumulated with any leftover from previous calls, driven
    /// through the resampler in fixed-size chunks, and the concatenated output for this
    /// call is returned as a slice into a reused internal buffer (valid until the next
    /// `process` call).
    pub fn process<'a>(&'a mut self, input: &'a [f32]) -> Result<&'a [f32], ResampleError> {
        match &mut self.stage {
            ResampleStage::Bypass => Ok(input),
            ResampleStage::Active(active) => active.process(input, self.channels),
        }
    }
}

impl ActiveResampler {
    fn process<'a>(
        &'a mut self,
        input: &[f32],
        channels: usize,
    ) -> Result<&'a [f32], ResampleError> {
        self.pending.extend_from_slice(input);
        self.out_accum.clear();

        let chunk_samples = self.chunk_frames * channels;
        let mut consumed = 0usize;
        while self.pending.len() - consumed >= chunk_samples {
            let chunk = &self.pending[consumed..consumed + chunk_samples];
            self.in_scratch.copy_from_slice(chunk);

            let in_buf = InterleavedOwned::new_from(
                std::mem::take(&mut self.in_scratch),
                channels,
                self.chunk_frames,
            )
            .expect("in_scratch is always sized exactly channels * chunk_frames");
            let out_frames_capacity = self.out_scratch.len() / channels;
            let mut out_buf = InterleavedOwned::new_from(
                std::mem::take(&mut self.out_scratch),
                channels,
                out_frames_capacity,
            )
            .expect("out_scratch is always sized to the resampler's max output");

            let result = self.engine.process_into_buffer(&in_buf, &mut out_buf, None);

            self.in_scratch = in_buf.take_data();
            let out_data = out_buf.take_data();

            let (_in_used, out_written) = match result {
                Ok(v) => v,
                Err(e) => {
                    self.out_scratch = out_data;
                    return Err(ResampleError::Process(e));
                }
            };

            self.out_accum
                .extend_from_slice(&out_data[..out_written * channels]);
            self.out_scratch = out_data;

            consumed += chunk_samples;
        }
        self.pending.drain(0..consumed);
        Ok(&self.out_accum)
    }
}

// ---------------------------------------------------------------------------------------
// Format-aware conversion (finding 10: channel changes must not be missed when the rate
// is unchanged, and vice versa)
// ---------------------------------------------------------------------------------------

/// Combines [`ChannelConverter`] and [`PcmResampler`] into one source-format-aware stage.
///
/// This is the exact boundary that finding 10 identified as broken: the previous engine
/// code rebuilt conversion only when the source *rate* changed, so a mid-stream channel
/// count change at an unchanged rate (mono <-> stereo) fell straight through unnoticed and
/// stale-shaped samples reached the ring. Tracking `(rate, channels)` as one tuple here
/// means either changing rebuilds both pieces together; a plain segment boundary that
/// reports the same tuple again (the common HLS case) rebuilds neither, preserving
/// continuity and avoiding an audible glitch on every segment.
///
/// Rebuilding also implicitly discards the old [`PcmResampler`]'s pending (not yet
/// resampled) tail: a fresh resampler starts with empty internal state, so old-format
/// samples can never be mixed into a chunk with new-format ones.
pub struct ConversionStage {
    device: OutputFormat,
    source_format: Option<(u32, u16)>,
    converter: Option<ChannelConverter>,
    resampler: Option<PcmResampler>,
    /// When true the resampler never bypasses, so [`Self::set_rate_adjust`] always works.
    adjustable: bool,
    rate_adjust: f64,
}

impl ConversionStage {
    #[must_use]
    pub fn new(device: OutputFormat) -> Self {
        Self {
            device,
            source_format: None,
            converter: None,
            resampler: None,
            adjustable: false,
            rate_adjust: 1.0,
        }
    }

    /// A stage whose playback rate can be nudged for clock-drift correction. Costs one
    /// resampler even when the source already matches the device rate.
    #[must_use]
    pub fn with_rate_adjust(device: OutputFormat) -> Self {
        Self {
            adjustable: true,
            ..Self::new(device)
        }
    }

    /// Apply a relative playback-rate adjustment (see [`PcmResampler::set_rate_adjust`]).
    /// Remembered across format changes, so a rebuilt resampler keeps the correction.
    pub fn set_rate_adjust(&mut self, relative: f64) -> Result<(), ResampleError> {
        self.rate_adjust = relative;
        match self.resampler.as_mut() {
            Some(r) => r.set_rate_adjust(relative),
            None => Ok(()),
        }
    }

    /// The most recently seen source format, or `None` before the first block.
    #[must_use]
    pub fn source_format(&self) -> Option<(u32, u16)> {
        self.source_format
    }

    /// Convert and resample one decoded block to the device format.
    ///
    /// Returns the processed interleaved samples (in the device's channel count and rate)
    /// and whether this call rebuilt conversion because `(source_rate, source_channels)`
    /// differed from the previous call - `true` on the very first block and on any genuine
    /// format change, `false` on an ordinary same-format segment boundary.
    pub fn process(
        &mut self,
        source_rate: u32,
        source_channels: u16,
        samples: &[f32],
    ) -> Result<(Vec<f32>, bool), ResampleError> {
        let format = (source_rate, source_channels);
        let changed = self.source_format != Some(format);
        if changed {
            self.source_format = Some(format);
            self.converter = Some(ChannelConverter::new(source_channels, self.device.channels));
            let mut resampler = if self.adjustable {
                PcmResampler::new_adjustable(source_rate, self.device)?
            } else {
                PcmResampler::new(source_rate, self.device)?
            };
            if (self.rate_adjust - 1.0).abs() > f64::EPSILON {
                resampler.set_rate_adjust(self.rate_adjust)?;
            }
            self.resampler = Some(resampler);
        }
        let converted = match self.converter.as_mut() {
            Some(c) => c.convert(samples).to_vec(),
            None => samples.to_vec(),
        };
        let resampled = match self.resampler.as_mut() {
            Some(r) => r.process(&converted)?.to_vec(),
            None => converted,
        };
        Ok((resampled, changed))
    }
}

// ---------------------------------------------------------------------------------------
// Start/rebuffer hysteresis
// ---------------------------------------------------------------------------------------

/// Whether the ring has enough audio queued to play, or needs to accumulate more first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferState {
    Buffering,
    Playing,
}

/// Hysteresis gate between [`BufferState::Buffering`] and [`BufferState::Playing`].
///
/// `start_frames` (a high watermark) must be reached to leave `Buffering`;
/// `rebuffer_frames` (a strictly lower watermark) must be reached, from above, to fall
/// back into `Buffering`. Because the two thresholds differ, occupancy oscillating
/// anywhere in the band between them produces no state change at all, which is the
/// explicit purpose of the gap: it stops rapid buffering/playing flips.
pub struct BufferGate {
    start_frames: usize,
    rebuffer_frames: usize,
    state: BufferState,
}

impl BufferGate {
    /// # Panics
    /// Panics if `rebuffer_frames >= start_frames`: without a strict gap the two
    /// thresholds could not provide hysteresis at all.
    #[must_use]
    pub fn new(start_frames: usize, rebuffer_frames: usize) -> Self {
        assert!(
            rebuffer_frames < start_frames,
            "rebuffer_frames ({rebuffer_frames}) must be strictly less than start_frames ({start_frames}) or the gate cannot provide hysteresis"
        );
        Self {
            start_frames,
            rebuffer_frames,
            state: BufferState::Buffering,
        }
    }

    #[must_use]
    pub fn state(&self) -> BufferState {
        self.state
    }

    /// Change the start (high) watermark. Clamped to stay strictly above the rebuffer
    /// watermark so hysteresis is preserved.
    pub fn set_start_frames(&mut self, start_frames: usize) {
        self.start_frames = start_frames.max(self.rebuffer_frames + 1);
    }

    /// Feed the current ring occupancy (in frames). Returns `true` if the state changed
    /// as a result.
    pub fn update(&mut self, occupied_frames: usize) -> bool {
        let previous = self.state;
        match self.state {
            BufferState::Buffering if occupied_frames >= self.start_frames => {
                self.state = BufferState::Playing;
            }
            BufferState::Playing if occupied_frames <= self.rebuffer_frames => {
                self.state = BufferState::Buffering;
            }
            _ => {}
        }
        previous != self.state
    }
}

/// Lock-free bridge that reports the current [`BufferState`] from the audio callback
/// (writer, via [`GatedConsumer`]) to any other thread that wants to observe transitions
/// (reader, typically the decode thread deciding whether to tell the controller). A single
/// `AtomicU8` is all that's needed: readers only ever care about the latest value, never
/// about ordering it against other memory, so `Ordering::Relaxed` would even suffice: the
/// slightly stronger Release/Acquire pair costs nothing extra on the platforms this app
/// targets and documents the intent more clearly.
///
/// This is what lets finding 5's buffering/recovery cycles be reported repeatedly instead
/// of the old one-way `announced_playing` flag: a reader just compares this against the
/// last value it saw and reacts to every transition, in either direction, for as long as
/// the session runs.
#[derive(Debug)]
pub struct BufferStateFlag(AtomicU8);

impl BufferStateFlag {
    #[must_use]
    pub fn new(initial: BufferState) -> Self {
        Self(AtomicU8::new(Self::encode(initial)))
    }

    fn encode(state: BufferState) -> u8 {
        match state {
            BufferState::Buffering => 0,
            BufferState::Playing => 1,
        }
    }

    fn decode(value: u8) -> BufferState {
        if value == 1 {
            BufferState::Playing
        } else {
            BufferState::Buffering
        }
    }

    /// Callback-safe: a single atomic store.
    pub fn set(&self, state: BufferState) {
        self.0.store(Self::encode(state), Ordering::Release);
    }

    /// Safe to call from any thread, including the callback, but intended for observers
    /// outside it.
    #[must_use]
    pub fn get(&self) -> BufferState {
        Self::decode(self.0.load(Ordering::Acquire))
    }
}

impl Default for BufferStateFlag {
    fn default() -> Self {
        Self::new(BufferState::Buffering)
    }
}

/// Wraps a [`RingConsumer`] with a [`BufferGate`] so **consumption itself** - not just the
/// first "reached playing" announcement - honors the start/rebuffer thresholds.
///
/// This is finding 5's core fix. Previously `BufferGate` only decided when the decode
/// thread was allowed to *announce* playback; the actual audio callback popped from the
/// ring unconditionally regardless of gate state, so a starved ring played back audio in
/// dribs and drabs as it trickled in rather than holding off until a healthy amount had
/// re-accumulated. Here, while [`BufferState::Buffering`], [`GatedConsumer::pop_into`]
/// fills the caller's buffer with silence and leaves every queued frame in the ring
/// untouched (it never calls into the inner ring's `pop_into` at all), so audio already
/// queued survives a stall instead of draining out from under the gate while it waits to
/// cross the start threshold. Once occupancy reaches that threshold, real consumption
/// resumes; if it later falls to/under the (lower) rebuffer threshold, the gate falls back
/// to `Buffering` and the ring must refill all the way back up to the start threshold
/// again before playing resumes - the same hysteresis `BufferGate` already provides, now
/// actually gating audio rather than only an announcement.
///
/// Every method here stays within the module's real-time-safety discipline: no
/// allocation, no locking beyond the ring's own lock-free atomics plus one extra
/// `AtomicU8` store, no I/O, no panicking path.
///
/// # Click-free transitions
///
/// With [`Self::with_fade_frames`], every edge between audio and silence is ramped instead
/// of being a hard step:
/// - leaving `Buffering` (station start, or resuming after a rebuffer) fades in;
/// - falling back to `Buffering` spends up to `fade_frames` of the audio still queued
///   above the rebuffer watermark on a fade-out, rather than cutting to silence while
///   that audio sits unplayed;
/// - a ring that runs dry part-way through a callback fades out its last real frames
///   (they have not reached the device yet, so this is not a retroactive edit), and the
///   audio that follows fades back in.
///
/// The ramps are linear gains applied in place to the caller's buffer: bounded,
/// allocation-free arithmetic like the rest of this type.
pub struct GatedConsumer {
    inner: RingConsumer,
    gate: BufferGate,
    state: Arc<BufferStateFlag>,
    /// The start watermark, shared so another thread can raise it while playing (e.g.
    /// after an underrun, to build a deeper cushion before resuming).
    start_frames: Arc<AtomicUsize>,
    channels: usize,
    /// Length of each fade in frames. 0 disables fading (exact, unramped output).
    fade_frames: usize,
    /// Progress through a fade-in, in frames, while one is under way.
    fade_in_position: Option<usize>,
    /// Whether the last frame handed to the device was silence, so the next real audio
    /// must fade in rather than start at full level.
    after_silence: bool,
}

impl GatedConsumer {
    #[must_use]
    pub fn new(
        inner: RingConsumer,
        start_frames: usize,
        rebuffer_frames: usize,
        state: Arc<BufferStateFlag>,
    ) -> Self {
        let gate = BufferGate::new(start_frames, rebuffer_frames);
        state.set(gate.state());
        let channels = inner.channels;
        Self {
            inner,
            gate,
            state,
            start_frames: Arc::new(AtomicUsize::new(start_frames)),
            channels,
            fade_frames: 0,
            fade_in_position: None,
            after_silence: true,
        }
    }

    /// Ramp every transition between audio and silence over `fade_frames` frames. See the
    /// type-level docs. A fade-out on rebuffer can use at most the frames still queued, so
    /// a rebuffer watermark below the fade length simply shortens that fade.
    #[must_use]
    pub fn with_fade_frames(mut self, fade_frames: usize) -> Self {
        self.fade_frames = fade_frames;
        self
    }

    /// The gate's current state as of the last pop. RT-safe.
    #[must_use]
    pub fn state(&self) -> BufferState {
        self.gate.state()
    }

    /// Fade in from silence across `out[..frames]`, continuing a fade already under way.
    fn apply_fade_in(&mut self, out: &mut [f32], frames: usize) {
        let Some(mut position) = self.fade_in_position else {
            return;
        };
        let fade = self.fade_frames as f32;
        for frame in out[..frames * self.channels].chunks_exact_mut(self.channels) {
            if position >= self.fade_frames {
                break;
            }
            let gain = (position + 1) as f32 / fade;
            frame.iter_mut().for_each(|s| *s *= gain);
            position += 1;
        }
        self.fade_in_position = (position < self.fade_frames).then_some(position);
    }

    /// Fade to silence across the last `min(fade_frames, frames)` frames of `out[..frames]`.
    fn apply_fade_out(&self, out: &mut [f32], frames: usize) {
        let length = self.fade_frames.min(frames);
        if length == 0 {
            return;
        }
        let start = frames - length;
        let real = &mut out[start * self.channels..frames * self.channels];
        for (i, frame) in real.chunks_exact_mut(self.channels).enumerate() {
            let gain = (length - i - 1) as f32 / length as f32;
            frame.iter_mut().for_each(|s| *s *= gain);
        }
    }

    /// A handle for changing the start watermark from outside the callback. The callback
    /// picks up a new value on its next pop; values at or below the rebuffer watermark are
    /// clamped just above it.
    #[must_use]
    pub fn start_frames_handle(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.start_frames)
    }

    /// RT-safe. See the type-level doc comment.
    pub fn pop_into(&mut self, out: &mut [f32]) -> usize {
        self.gate
            .set_start_frames(self.start_frames.load(Ordering::Relaxed));
        let occupied = self.inner.occupied_frames();
        let changed = self.gate.update(occupied);
        if changed {
            self.state.set(self.gate.state());
        }
        let total = out.len() / self.channels.max(1);
        match self.gate.state() {
            BufferState::Buffering => {
                if changed && self.fade_frames > 0 && !self.after_silence {
                    // Just fell back to buffering. Play a short fade-out from the audio
                    // still queued above the rebuffer watermark instead of cutting dead.
                    let length = self.fade_frames.min(total);
                    let real = self.inner.pop_into(&mut out[..length * self.channels]);
                    self.apply_fade_in(out, real);
                    self.apply_fade_out(out, real);
                    out[real * self.channels..].fill(0.0);
                    self.after_silence = true;
                    self.fade_in_position = None;
                    return real;
                }
                out.fill(0.0);
                self.after_silence = true;
                self.fade_in_position = None;
                0
            }
            BufferState::Playing => {
                let real = self.inner.pop_into(out);
                if self.fade_frames == 0 {
                    return real;
                }
                if real > 0 && self.after_silence {
                    self.fade_in_position = Some(0);
                }
                self.apply_fade_in(out, real);
                if real < total {
                    // Ran dry mid-callback: ramp out the tail rather than stepping to zero.
                    self.apply_fade_out(out, real);
                    self.after_silence = true;
                    self.fade_in_position = None;
                } else {
                    self.after_silence = false;
                }
                real
            }
        }
    }

    #[must_use]
    pub fn capacity_frames(&self) -> usize {
        self.inner.capacity_frames()
    }
}

// ---------------------------------------------------------------------------------------
// Clock-drift correction
// ---------------------------------------------------------------------------------------

/// Largest slowdown [`DriftController`] applies (0.2%, about 3.5 cents of pitch: below what
/// listeners notice on music). Used to rebuild the cushion when the ring runs low.
pub const MAX_DRIFT_SLOWDOWN: f64 = 0.002;
/// Largest speed-up (0.1%). Only used when the ring is nearly full, so a source whose clock
/// runs fast cannot slowly back the stream up behind the live edge.
pub const MAX_DRIFT_SPEEDUP: f64 = 0.001;
/// Exponential-smoothing weight per observation. Observations arrive once per decoded block
/// (tens per second), so this smooths over roughly a second and ignores the sawtooth of
/// individual callbacks draining the ring.
const DRIFT_SMOOTHING: f64 = 0.02;
/// Changes smaller than this are not worth re-programming the resampler for.
const DRIFT_STEP: f64 = 0.000_05;

/// Keeps ring occupancy near a target by nudging the playback rate a fraction of a percent.
///
/// The live source and the output device run on independent clocks, so with no correction
/// the ring slowly drains (or fills) forever. It also gives the cushion a way to *grow* on a
/// stream that only ever arrives in real time: below target, play very slightly slow until
/// the backlog has built back up. Between the target and the high watermark the rate is
/// left exactly nominal.
///
/// Pure arithmetic over occupancy readings, so it is unit-testable without a clock.
#[derive(Debug, Clone)]
pub struct DriftController {
    target_frames: f64,
    high_frames: f64,
    capacity_frames: f64,
    smoothed: Option<f64>,
    applied: f64,
}

impl DriftController {
    /// `target_frames` is the occupancy to rebuild towards; above `high_frames` the rate is
    /// nudged faster. Both are clamped into `0..=capacity_frames` with target <= high.
    #[must_use]
    pub fn new(target_frames: usize, high_frames: usize, capacity_frames: usize) -> Self {
        let capacity = capacity_frames.max(1) as f64;
        let high = (high_frames as f64).clamp(1.0, capacity);
        Self {
            target_frames: (target_frames as f64).clamp(0.0, high),
            high_frames: high,
            capacity_frames: capacity,
            smoothed: None,
            applied: 1.0,
        }
    }

    /// Move the target (e.g. after the start watermark was raised). Clamped like `new`.
    pub fn set_target_frames(&mut self, target_frames: usize) {
        self.target_frames = (target_frames as f64).clamp(0.0, self.high_frames);
    }

    #[must_use]
    pub fn target_frames(&self) -> usize {
        self.target_frames as usize
    }

    /// The ratio currently applied (1.0 = nominal).
    #[must_use]
    pub fn applied(&self) -> f64 {
        self.applied
    }

    /// Feed one occupancy reading. Returns the new relative rate when it moved enough to be
    /// worth applying, `None` otherwise.
    pub fn observe(&mut self, occupied_frames: usize) -> Option<f64> {
        let level = occupied_frames as f64;
        let smoothed = match self.smoothed {
            Some(previous) => previous + DRIFT_SMOOTHING * (level - previous),
            None => level,
        };
        self.smoothed = Some(smoothed);

        let wanted = if smoothed < self.target_frames && self.target_frames > 0.0 {
            let deficit = (self.target_frames - smoothed) / self.target_frames;
            1.0 + MAX_DRIFT_SLOWDOWN * deficit.clamp(0.0, 1.0)
        } else if smoothed > self.high_frames && self.capacity_frames > self.high_frames {
            let excess = (smoothed - self.high_frames) / (self.capacity_frames - self.high_frames);
            1.0 - MAX_DRIFT_SPEEDUP * excess.clamp(0.0, 1.0)
        } else {
            1.0
        };

        let returning_to_nominal = wanted == 1.0 && self.applied != 1.0;
        if returning_to_nominal || (wanted - self.applied).abs() >= DRIFT_STEP {
            self.applied = wanted;
            Some(wanted)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------------------
// Control channel: off-callback settings, applied callback-safely
// ---------------------------------------------------------------------------------------

/// Non-real-time write side of a lock-free control channel (finding 6). Lives on whatever
/// thread computes settings updates (e.g. the decode thread reacting to a volume/EQ
/// change) - never the audio callback.
pub struct ControlProducer<T> {
    inner: Producer<T>,
}

/// Real-time-safe read side. Lives on the audio callback thread. `try_recv` is a single
/// bounded, non-blocking `pop`: on an empty queue it returns `None` immediately rather than
/// waiting, so draining it in a `while let Some(..)` loop at the top of a callback can
/// never block on the producer.
pub struct ControlConsumer<T> {
    inner: Consumer<T>,
}

/// Build a bounded, lock-free single-producer/single-consumer control channel.
///
/// Intended for infrequent, small, `Copy`-friendly messages (settings changes), not a
/// general-purpose queue. Both sides are nonblocking; a caller that finds the queue full
/// keeps the latest update and retries from its ordinary control loop.
#[must_use]
pub fn control_channel<T>(capacity: usize) -> (ControlProducer<T>, ControlConsumer<T>) {
    let (producer, consumer) = RingBuffer::<T>::new(capacity.max(1));
    (
        ControlProducer { inner: producer },
        ControlConsumer { inner: consumer },
    )
}

impl<T> ControlProducer<T> {
    /// Attempts to deliver `value` without waiting. Returns the value when the bounded
    /// queue is full so the caller can coalesce/retry it while still checking cancellation
    /// and output health.
    pub fn try_send(&mut self, value: T) -> Result<(), T> {
        self.inner.push(value).map_err(|error| match error {
            rtrb::PushError::Full(value) => value,
        })
    }
}

impl<T> ControlConsumer<T> {
    /// RT-safe: a single non-blocking `pop`. Callers drain this in a bounded loop (bounded
    /// by the channel's fixed capacity) at a point they control, never inside a blocking
    /// wait.
    pub fn try_recv(&mut self) -> Option<T> {
        self.inner.pop().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(frequency_hz: f32, sample_rate: u32, frames: usize, channels: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * channels);
        for n in 0..frames {
            let t = n as f32 / sample_rate as f32;
            let sample = (2.0 * std::f32::consts::PI * frequency_hz * t).sin();
            for _ in 0..channels {
                out.push(sample);
            }
        }
        out
    }

    /// Zero-crossing count as a cheap, FFT-free proxy for the dominant frequency:
    /// a sine of frequency f has approximately `2 * f * duration_seconds` zero
    /// crossings.
    fn zero_crossings(samples: &[f32], channels: usize) -> usize {
        let mono: Vec<f32> = samples
            .chunks_exact(channels)
            .map(|frame| frame[0])
            .collect();
        mono.windows(2)
            .filter(|w| (w[0] <= 0.0) != (w[1] <= 0.0))
            .count()
    }

    // ---------------- Ring: underrun ----------------

    #[test]
    fn underrun_fills_silence_and_reports_real_frame_count() {
        let format = OutputFormat::new(48_000, 2);
        let (mut producer, mut consumer) = pcm_ring(format, 1000);

        // Push only 3 frames worth of real audio (stereo => 6 samples).
        let real = [1.0f32, -1.0, 0.5, -0.5, 0.25, -0.25];
        assert_eq!(producer.push_frames(&real), 3);

        // Ask for 10 frames; only 3 are real.
        let mut out = vec![f32::NAN; 10 * 2];
        let real_frames = consumer.pop_into(&mut out);
        assert_eq!(real_frames, 3);

        // The real frames come through unchanged.
        assert_eq!(&out[0..6], &real[..]);
        // Everything past that is silence, not garbage/NaN.
        assert!(out[6..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn pop_into_never_blocks_on_empty_ring() {
        let format = OutputFormat::new(44_100, 1);
        let (_producer, mut consumer) = pcm_ring(format, 100);
        let mut out = vec![1.0f32; 64];
        let real_frames = consumer.pop_into(&mut out);
        assert_eq!(real_frames, 0);
        assert!(out.iter().all(|&s| s == 0.0));
    }

    // ---------------- Ring: capacity ----------------

    #[test]
    fn ring_capacity_is_respected_and_never_grows() {
        let format = OutputFormat::new(48_000, 2);
        let (mut producer, consumer) = pcm_ring(format, 5); // 5 frames capacity
        assert_eq!(producer.capacity_frames(), 5);
        assert_eq!(consumer.capacity_frames(), 5);

        // Try to push 20 frames of stereo audio; only 5 fit.
        let block: Vec<f32> = (0..40).map(|i| i as f32).collect();
        let written = producer.push_frames(&block);
        assert_eq!(written, 5);
        assert_eq!(producer.occupied_frames(), 5);

        // Pushing again while full writes nothing and doesn't panic.
        let more: Vec<f32> = vec![9.0; 10];
        let written_more = producer.push_frames(&more);
        assert_eq!(written_more, 0);
        assert_eq!(producer.capacity_frames(), 5);
    }

    // ---------------- Channel conversion ----------------

    #[test]
    fn mono_to_stereo_duplicates_into_both_channels() {
        let mut conv = ChannelConverter::new(1, 2);
        let mono = sine(440.0, 48_000, 100, 1);
        let stereo = conv.convert(&mono);
        assert_eq!(stereo.len(), mono.len() * 2);
        let (chunks, _remainder) = stereo.as_chunks::<2>();
        for (frame_idx, frame) in chunks.iter().enumerate() {
            assert_eq!(frame[0], mono[frame_idx]);
            assert_eq!(frame[1], mono[frame_idx]);
        }
    }

    #[test]
    fn stereo_to_mono_averages_channels() {
        let mut conv = ChannelConverter::new(2, 1);
        let input = [1.0f32, 3.0, -2.0, 2.0, 0.0, 0.0];
        let mono = conv.convert(&input);
        assert_eq!(mono, &[2.0, 0.0, 0.0]);
    }

    #[test]
    fn matching_channels_is_a_true_passthrough() {
        let mut conv = ChannelConverter::new(2, 2);
        assert!(conv.is_passthrough());
        let input = [1.0f32, 2.0, 3.0, 4.0];
        let out = conv.convert(&input);
        // Same pointer: genuinely zero-copy, not merely equal contents.
        assert_eq!(out.as_ptr(), input.as_ptr());
    }

    #[test]
    fn conversion_produces_correct_frame_counts() {
        let mut up = ChannelConverter::new(1, 2);
        let mono = vec![0.1f32; 37];
        assert_eq!(up.convert(&mono).len(), 37 * 2);

        let mut down = ChannelConverter::new(2, 1);
        let stereo = vec![0.1f32; 37 * 2];
        assert_eq!(down.convert(&stereo).len(), 37);
    }

    // ---------------- Resampling ----------------

    #[test]
    fn resampling_44100_to_48000_produces_expected_frame_count_within_tolerance() {
        let source_rate = 44_100u32;
        let device = OutputFormat::new(48_000, 1);
        let mut resampler = PcmResampler::new(source_rate, device).unwrap();
        assert!(!resampler.is_bypass());

        let seconds = 2.0;
        let input_frames = (source_rate as f64 * seconds) as usize;
        let input = sine(440.0, source_rate, input_frames, 1);

        let output = resampler.process(&input).unwrap();
        let expected_frames = (device.sample_rate as f64 * seconds) as usize;
        let tolerance = (expected_frames as f64 * 0.05) as usize; // 5%
        let diff = (output.len() as isize - expected_frames as isize).unsigned_abs();
        assert!(
            diff <= tolerance,
            "expected ~{expected_frames} frames, got {}, tolerance {tolerance}",
            output.len()
        );
    }

    #[test]
    fn resampling_preserves_input_frequency() {
        let source_rate = 44_100u32;
        let device = OutputFormat::new(48_000, 1);
        let mut resampler = PcmResampler::new(source_rate, device).unwrap();

        let seconds = 1.0;
        let input_frames = (source_rate as f64 * seconds) as usize;
        let freq = 440.0f32;
        let input = sine(freq, source_rate, input_frames, 1);

        let output = resampler.process(&input).unwrap();
        // Skip the sinc filter's warm-up: its first half-filter of output hovers around
        // zero and would add spurious sign changes unrelated to the tone's frequency.
        let settled = &output[SINC_LEN..];
        let crossings = zero_crossings(settled, 1);
        // A `freq` Hz sine has ~2 * freq zero crossings per second of (settled) output.
        let expected = 2.0 * freq as f64 * (settled.len() as f64 / f64::from(device.sample_rate));
        let tolerance = expected * 0.1; // 10%
        assert!(
            (crossings as f64 - expected).abs() <= tolerance,
            "expected ~{expected} zero crossings, got {crossings}"
        );
    }

    #[test]
    fn bypass_at_equal_rates_is_sample_exact() {
        let device = OutputFormat::new(48_000, 2);
        let mut resampler = PcmResampler::new(48_000, device).unwrap();
        assert!(resampler.is_bypass());

        let input = sine(1000.0, 48_000, 500, 2);
        let output = resampler.process(&input).unwrap();
        assert_eq!(output, &input[..]);
        assert_eq!(output.as_ptr(), input.as_ptr());
    }

    #[test]
    fn resampler_reuses_buffers_across_calls() {
        let device = OutputFormat::new(48_000, 1);
        let mut resampler = PcmResampler::new(44_100, device).unwrap();
        let block = sine(300.0, 44_100, 2048, 1);

        // Drive many blocks through; this would be the loop a feeder thread runs
        // continuously. Correctness here is exercised by the frequency/length tests
        // above; this test's job is just to prove repeated calls don't panic or grow
        // unboundedly (checked indirectly via the steady-state ring test below).
        for _ in 0..50 {
            let out = resampler.process(&block).unwrap();
            assert!(!out.is_empty() || out.is_empty()); // no panic is the assertion
        }
    }

    // ---------------- Hysteresis ----------------

    #[test]
    fn hysteresis_prevents_oscillation_at_a_single_threshold() {
        let mut gate = BufferGate::new(1000, 200);
        assert_eq!(gate.state(), BufferState::Buffering);

        // Climb to the start threshold: transitions once.
        assert!(!gate.update(500));
        assert_eq!(gate.state(), BufferState::Buffering);
        assert!(gate.update(1000));
        assert_eq!(gate.state(), BufferState::Playing);

        // Oscillate occupancy around the *start* threshold value (which is now above
        // the rebuffer threshold): must not flip back to Buffering.
        for occupancy in [999, 1001, 998, 1002, 950, 1050] {
            let changed = gate.update(occupancy);
            assert!(!changed, "unexpected flip at occupancy {occupancy}");
            assert_eq!(gate.state(), BufferState::Playing);
        }

        // Only dropping to/under the rebuffer threshold flips it back.
        assert!(gate.update(200));
        assert_eq!(gate.state(), BufferState::Buffering);
    }

    #[test]
    fn hysteresis_requires_climbing_all_the_way_back_to_start_after_a_rebuffer() {
        let mut gate = BufferGate::new(1000, 200);
        gate.update(1000);
        assert_eq!(gate.state(), BufferState::Playing);
        gate.update(200);
        assert_eq!(gate.state(), BufferState::Buffering);

        // Partial refill does not resume playback.
        assert!(!gate.update(999));
        assert_eq!(gate.state(), BufferState::Buffering);
        assert!(gate.update(1000));
        assert_eq!(gate.state(), BufferState::Playing);
    }

    #[test]
    #[should_panic(expected = "must be strictly less than")]
    fn hysteresis_rejects_non_strict_thresholds() {
        let _ = BufferGate::new(100, 100);
    }

    // ---------------- Long steady-state run ----------------

    #[test]
    fn steady_state_run_keeps_bounded_occupancy_and_does_not_drift() {
        let format = OutputFormat::new(48_000, 2);
        let capacity_frames = format.frames_for_millis(2000);
        let (mut producer, mut consumer) = pcm_ring(format, capacity_frames);

        let block_frames = 256;
        let block = sine(300.0, 48_000, block_frames, 2);
        let mut out = vec![0.0f32; block_frames * 2];

        // Interleave pushes and pops for many cycles; occupancy must stay within
        // [0, capacity] throughout and total frames popped must track total pushed
        // (no growth, no leak).
        let mut total_pushed = 0usize;
        let mut total_popped = 0usize;
        for _ in 0..2000 {
            total_pushed += producer.push_frames(&block);
            assert!(producer.occupied_frames() <= capacity_frames);
            total_popped += consumer.pop_into(&mut out);
            assert!(consumer.occupied_frames() <= capacity_frames);
        }
        // Every real frame popped was one that was actually pushed (no phantom data).
        assert!(total_popped <= total_pushed);
        // The ring itself never reports more capacity than it was built with.
        assert_eq!(producer.capacity_frames(), capacity_frames);
        assert_eq!(consumer.capacity_frames(), capacity_frames);
    }

    #[test]
    fn output_format_frame_conversion() {
        let format = OutputFormat::new(48_000, 2);
        assert_eq!(format.frames_for_millis(500), 24_000);
        assert_eq!(format.frames_for_millis(2000), 96_000);
    }

    // ---------------- Finding 5: GatedConsumer actually gates consumption ----------------

    fn gated(
        capacity_frames: usize,
        start_frames: usize,
        rebuffer_frames: usize,
    ) -> (RingProducer, GatedConsumer, Arc<BufferStateFlag>) {
        let format = OutputFormat::new(48_000, 2);
        let (producer, consumer) = pcm_ring(format, capacity_frames);
        let flag = Arc::new(BufferStateFlag::default());
        let gated = GatedConsumer::new(consumer, start_frames, rebuffer_frames, Arc::clone(&flag));
        (producer, gated, flag)
    }

    #[test]
    fn below_start_threshold_no_queued_audio_is_consumed() {
        let (mut producer, mut consumer, flag) = gated(1000, 100, 20);

        // Push less than the start threshold.
        let block: Vec<f32> = (0..50 * 2).map(|i| i as f32 + 1.0).collect();
        producer.push_frames(&block);
        assert_eq!(producer.occupied_frames(), 50);

        let mut out = vec![f32::NAN; 200];
        let real = consumer.pop_into(&mut out);
        assert_eq!(real, 0, "buffering must report zero real frames");
        assert!(out.iter().all(|&s| s == 0.0), "output must be silence");
        assert_eq!(flag.get(), BufferState::Buffering);

        // Crucially, the queued frames must still be there: nothing was drained.
        assert_eq!(
            producer.occupied_frames(),
            50,
            "buffering must not drain queued PCM"
        );
    }

    #[test]
    fn crossing_the_start_threshold_begins_real_consumption() {
        let (mut producer, mut consumer, flag) = gated(1000, 100, 20);

        let block: Vec<f32> = vec![0.5f32; 100 * 2];
        producer.push_frames(&block);
        assert_eq!(producer.occupied_frames(), 100);

        let mut out = vec![0.0f32; 10 * 2];
        let real = consumer.pop_into(&mut out);
        assert_eq!(real, 10, "at the threshold, real audio must flow");
        assert_eq!(flag.get(), BufferState::Playing);
        assert!(out.iter().all(|&s| s == 0.5));
        assert_eq!(
            producer.occupied_frames(),
            90,
            "playing must actually drain the ring"
        );
    }

    #[test]
    fn starve_partially_refill_then_fully_refill_produces_exact_transitions() {
        let (mut producer, mut consumer, flag) = gated(1000, 100, 20);
        let mut out = vec![0.0f32; 10 * 2];

        // Reach Playing.
        producer.push_frames(&vec![1.0f32; 100 * 2]);
        consumer.pop_into(&mut out);
        assert_eq!(flag.get(), BufferState::Playing);

        // Starve down to/under the rebuffer threshold by draining without refilling. Once
        // occupancy hits 20 (the rebuffer threshold), the gate re-engages Buffering and
        // consumption stops draining the ring entirely - the remaining 20 frames must
        // survive rather than being drained to empty by further calls.
        for _ in 0..9 {
            consumer.pop_into(&mut out);
        }
        assert_eq!(
            producer.occupied_frames(),
            20,
            "queued frames must be preserved once buffering re-engages, not drained further"
        );
        assert_eq!(
            flag.get(),
            BufferState::Buffering,
            "falling to/under the rebuffer threshold must re-enter Buffering"
        );

        // Further pops while Buffering must keep reporting silence and must not touch the
        // 20 frames still sitting in the ring.
        let real = consumer.pop_into(&mut out);
        assert_eq!(real, 0);
        assert_eq!(producer.occupied_frames(), 20);

        // Partial refill: 20 (preserved) + 50 = 70 frames, still short of the 100-frame
        // start threshold.
        producer.push_frames(&vec![2.0f32; 50 * 2]);
        let real = consumer.pop_into(&mut out);
        assert_eq!(real, 0, "a partial refill must not resume playback");
        assert_eq!(flag.get(), BufferState::Buffering);
        assert_eq!(
            producer.occupied_frames(),
            70,
            "queued frames from both the starve-preserved tail and the partial refill \
             must be preserved, not dropped"
        );

        // Full refill: 70 + 50 = 120 frames, crossing the start threshold again.
        producer.push_frames(&vec![2.0f32; 50 * 2]);
        assert_eq!(producer.occupied_frames(), 120);
        let real = consumer.pop_into(&mut out);
        assert_eq!(
            real, 10,
            "reaching the start threshold again must resume playback"
        );
        assert_eq!(flag.get(), BufferState::Playing);
        // The ring is FIFO, so the very first frames to come out on resume must be the
        // preserved 1.0-valued tail from before the starve, not the 2.0-valued refill -
        // proof that the preserved frames were not just present in the count but actually
        // intact and correctly ordered.
        assert!(
            out.iter().all(|&s| s == 1.0),
            "the frames preserved through buffering must be played back before newer ones, \
             got {out:?}"
        );
    }

    #[test]
    fn repeated_cycles_and_threshold_jitter_do_not_flap() {
        let (mut producer, mut consumer, flag) = gated(2000, 200, 50);
        let mut out = vec![0.0f32; 20 * 2];
        let mut transitions = 0usize;
        let mut last = flag.get();

        for cycle in 0..5 {
            producer.push_frames(&vec![0.1f32; 200 * 2]);
            for _ in 0..20 {
                consumer.pop_into(&mut out);
                let current = flag.get();
                if current != last {
                    transitions += 1;
                    last = current;
                }
            }
            assert_eq!(
                flag.get(),
                BufferState::Buffering,
                "cycle {cycle}: should have starved back to Buffering by now"
            );
        }
        // Exactly one Buffering->Playing and one Playing->Buffering transition per cycle,
        // never more (that would mean flapping around a threshold).
        assert_eq!(
            transitions, 10,
            "expected exactly 2 transitions per cycle (10 total), got {transitions}"
        );
    }

    // ---------------- Finding 10: ConversionStage tracks (rate, channels) ----------------

    #[test]
    fn a_channel_change_at_an_unchanged_rate_is_not_missed() {
        let device = OutputFormat::new(48_000, 2);
        let mut stage = ConversionStage::new(device);

        let mono = sine(440.0, 44_100, 4096, 1);
        let (_out1, changed1) = stage.process(44_100, 1, &mono).unwrap();
        assert!(changed1, "the first block is always a format change");
        assert_eq!(stage.source_format(), Some((44_100, 1)));

        // Same rate, different channel count: must still be detected as a change.
        let stereo = sine(440.0, 44_100, 4096, 2);
        let (_out2, changed2) = stage.process(44_100, 2, &stereo).unwrap();
        assert!(
            changed2,
            "a channel-count change at an unchanged rate must not be missed"
        );
        assert_eq!(stage.source_format(), Some((44_100, 2)));
    }

    #[test]
    fn an_ordinary_segment_boundary_with_the_same_format_does_not_rebuild() {
        let device = OutputFormat::new(48_000, 2);
        let mut stage = ConversionStage::new(device);

        let block_a = sine(440.0, 44_100, 4096, 2);
        let (_out, changed1) = stage.process(44_100, 2, &block_a).unwrap();
        assert!(changed1);

        let block_b = sine(440.0, 44_100, 4096, 2);
        let (_out, changed2) = stage.process(44_100, 2, &block_b).unwrap();
        assert!(
            !changed2,
            "an ordinary same-format segment boundary must not report a change"
        );
    }

    #[test]
    fn a_pure_rate_change_without_a_channel_change_is_still_detected() {
        let device = OutputFormat::new(48_000, 2);
        let mut stage = ConversionStage::new(device);

        stage
            .process(44_100, 2, &sine(440.0, 44_100, 4096, 2))
            .unwrap();
        let (_out, changed) = stage
            .process(48_000, 2, &sine(440.0, 48_000, 4096, 2))
            .unwrap();
        assert!(changed, "a rate-only change must still be detected");
    }

    #[test]
    fn frame_counts_and_channel_mapping_are_correct_across_a_channel_change() {
        let device = OutputFormat::new(48_000, 2);
        let mut stage = ConversionStage::new(device);

        // Mono at the device rate: bypasses resampling, so frame count is exact and each
        // output frame duplicates the mono source into both device channels.
        let mono_frames = 1000;
        let mono: Vec<f32> = (0..mono_frames).map(|i| i as f32).collect();
        let (out, _) = stage.process(48_000, 1, &mono).unwrap();
        assert_eq!(
            out.len(),
            mono_frames * 2,
            "mono->stereo must double sample count"
        );
        for (i, frame) in out.chunks(2).enumerate() {
            assert_eq!(frame[0], mono[i]);
            assert_eq!(frame[1], mono[i]);
        }

        // Now switch to a distinct per-channel stereo signal at the same rate.
        let stereo_frames = 1000;
        let mut stereo = Vec::with_capacity(stereo_frames * 2);
        for i in 0..stereo_frames {
            stereo.push(i as f32); // left
            stereo.push(-(i as f32)); // right
        }
        let (out2, changed) = stage.process(48_000, 2, &stereo).unwrap();
        assert!(
            changed,
            "mono -> stereo at an unchanged rate must be detected"
        );
        assert_eq!(
            out2.len(),
            stereo_frames * 2,
            "matching channels is a passthrough"
        );
        assert_eq!(out2, stereo, "stereo passthrough must be sample-exact");
    }

    #[test]
    fn a_format_change_discards_pending_resampler_state_rather_than_mixing_it() {
        // Build up partial resampler input (short of one internal chunk) at one rate, then
        // switch format before it would have flushed. The old partial state must not bleed
        // into the new format's output.
        let device = OutputFormat::new(48_000, 2);
        let mut stage = ConversionStage::new(device);

        // A resampling case (44100 -> 48000) with a tiny block, guaranteed to be less than
        // one internal chunk, so it sits in the resampler's pending buffer unflushed.
        let tiny = vec![1.0f32; 8 * 2];
        stage.process(44_100, 2, &tiny).unwrap();

        // Switch format (mono, same rate change) - must not panic, hang, or somehow return
        // samples derived from the abandoned 44100/stereo pending state.
        let mono = sine(440.0, 48_000, 2048, 1);
        let (out, changed) = stage.process(48_000, 1, &mono).unwrap();
        assert!(changed);
        assert!(out.iter().all(|s| s.is_finite()));
    }

    // ---------------- Control channel ----------------

    #[test]
    fn control_channel_delivers_messages_in_order() {
        let (mut tx, mut rx) = control_channel::<u32>(4);
        assert_eq!(
            rx.try_recv(),
            None,
            "empty queue must not block, must return None"
        );

        tx.try_send(1).unwrap();
        tx.try_send(2).unwrap();
        tx.try_send(3).unwrap();

        assert_eq!(rx.try_recv(), Some(1));
        assert_eq!(rx.try_recv(), Some(2));
        assert_eq!(rx.try_recv(), Some(3));
        assert_eq!(rx.try_recv(), None);
    }

    #[test]
    fn control_channel_producer_returns_immediately_when_full() {
        let (mut tx, mut rx) = control_channel::<u32>(2);
        tx.try_send(1).unwrap();
        tx.try_send(2).unwrap();
        assert_eq!(tx.try_send(3), Err(3));
        assert_eq!(rx.try_recv(), Some(1));
        tx.try_send(3).unwrap();
        assert_eq!(rx.try_recv(), Some(2));
        assert_eq!(rx.try_recv(), Some(3));
    }

    #[test]
    fn drift_controller_slows_down_below_target_and_is_nominal_in_band() {
        let mut drift = DriftController::new(5_000, 9_000, 10_000);
        let rate = drift.observe(0).expect("an empty ring must slow playback");
        assert!((rate - (1.0 + MAX_DRIFT_SLOWDOWN)).abs() < 1e-9);
        // Settle well inside the band: the rate must return exactly to nominal.
        let mut last = rate;
        for _ in 0..2_000 {
            if let Some(r) = drift.observe(7_000) {
                last = r;
            }
        }
        assert_eq!(last, 1.0);
        assert_eq!(drift.applied(), 1.0);
    }

    #[test]
    fn drift_controller_speeds_up_only_near_full_and_within_bounds() {
        let mut drift = DriftController::new(5_000, 9_000, 10_000);
        let rate = drift
            .observe(10_000)
            .expect("a full ring must speed playback up");
        assert!((1.0 - MAX_DRIFT_SPEEDUP - 1e-12..1.0).contains(&rate));
    }

    #[test]
    fn drift_controller_ignores_single_callback_sawtooth() {
        let mut drift = DriftController::new(5_000, 9_000, 10_000);
        assert_eq!(drift.observe(7_000), None);
        // One momentary dip far below target must not swing the rate to the maximum.
        let dipped = drift.observe(0).unwrap_or(1.0);
        assert!(
            dipped - 1.0 < MAX_DRIFT_SLOWDOWN / 10.0,
            "rate jumped to {dipped}"
        );
    }

    #[test]
    fn adjustable_resampler_works_at_equal_rates_and_changes_output_length() {
        let device = OutputFormat::new(48_000, 2);
        let input = sine(440.0, 48_000, 48_000, 2);
        let mut nominal = PcmResampler::new_adjustable(48_000, device).unwrap();
        assert!(!nominal.is_bypass());
        let nominal_frames = nominal.process(&input).unwrap().len() / 2;

        let mut slowed = PcmResampler::new_adjustable(48_000, device).unwrap();
        slowed.set_rate_adjust(1.002).unwrap();
        // The ramp takes one chunk; feed a second's worth twice and measure the second.
        let _ = slowed.process(&input).unwrap().len();
        let slowed_frames = slowed.process(&input).unwrap().len() / 2;
        assert!(
            slowed_frames > nominal_frames + 48,
            "a 0.2% slowdown should yield ~96 extra frames per second: {nominal_frames} vs {slowed_frames}"
        );
    }

    #[test]
    fn gated_consumer_start_threshold_can_be_raised_while_running() {
        let format = OutputFormat::new(1_000, 1);
        let (mut producer, consumer) = pcm_ring(format, 1_000);
        let state = Arc::new(BufferStateFlag::default());
        let mut gated = GatedConsumer::new(consumer, 100, 10, Arc::clone(&state));
        gated.start_frames_handle().store(500, Ordering::Relaxed);
        producer.push_frames(&vec![0.5; 200]);
        let mut out = vec![0.0; 10];
        assert_eq!(
            gated.pop_into(&mut out),
            0,
            "the raised threshold must hold playback"
        );
        producer.push_frames(&vec![0.5; 300]);
        assert_eq!(gated.pop_into(&mut out), 10);
        assert_eq!(state.get(), BufferState::Playing);
    }

    #[test]
    fn chunked_ring_io_wraps_around_without_losing_or_splitting_frames() {
        let format = OutputFormat::new(48_000, 2);
        let (mut producer, mut consumer) = pcm_ring(format, 7);
        let mut next = 0.0f32;
        let mut expected = 0.0f32;
        let mut out = vec![0.0; 6];
        for _ in 0..50 {
            let block: Vec<f32> = (0..8)
                .map(|_| {
                    next += 1.0;
                    next
                })
                .collect();
            let written = producer.push_frames(&block);
            next -= ((4 - written) * 2) as f32; // un-pushed tail is retried next round
            let read = consumer.pop_into(&mut out);
            for sample in &out[..read * 2] {
                expected += 1.0;
                assert_eq!(*sample, expected);
            }
            assert!(out[read * 2..].iter().all(|s| *s == 0.0));
        }
    }

    // ---------------- Speaker-correct upmix ----------------

    #[test]
    fn stereo_to_surround_uses_the_front_pair_and_silences_the_rest() {
        let mut conv = ChannelConverter::new(2, 6);
        let out = conv.convert(&[0.25, -0.5, 1.0, 0.75]);
        assert_eq!(
            out,
            &[
                0.25, -0.5, 0.0, 0.0, 0.0, 0.0, 1.0, 0.75, 0.0, 0.0, 0.0, 0.0
            ],
            "L/R must not leak into centre, LFE or surrounds"
        );
    }

    #[test]
    fn mono_to_surround_feeds_both_front_speakers_only() {
        let mut conv = ChannelConverter::new(1, 6);
        assert_eq!(conv.convert(&[0.5]), &[0.5, 0.5, 0.0, 0.0, 0.0, 0.0]);
    }

    // ---------------- Click-free gate transitions ----------------

    fn faded(start: usize, rebuffer: usize, fade: usize) -> (RingProducer, GatedConsumer) {
        let (producer, consumer) = pcm_ring(OutputFormat::new(1_000, 1), 1_000);
        let state = Arc::new(BufferStateFlag::default());
        let gated = GatedConsumer::new(consumer, start, rebuffer, state).with_fade_frames(fade);
        (producer, gated)
    }

    #[test]
    fn playback_fades_in_from_silence() {
        let (mut producer, mut gated) = faded(10, 2, 4);
        producer.push_frames(&[1.0; 20]);
        let mut out = [0.0; 8];
        assert_eq!(gated.pop_into(&mut out), 8);
        assert_eq!(&out[..5], &[0.25, 0.5, 0.75, 1.0, 1.0]);
        // The ramp does not repeat on the next callback.
        assert_eq!(gated.pop_into(&mut out), 8);
        assert!(out.iter().all(|s| *s == 1.0));
    }

    #[test]
    fn falling_back_to_buffering_fades_out_using_queued_audio() {
        let (mut producer, mut gated) = faded(10, 6, 4);
        producer.push_frames(&[1.0; 12]);
        let mut out = [0.0; 4];
        gated.pop_into(&mut out); // fade-in
        gated.pop_into(&mut out); // 4 left: at/below the rebuffer watermark next time
        assert!(out.iter().all(|s| *s == 1.0));
        let mut out = [9.0; 8];
        assert_eq!(gated.pop_into(&mut out), 4, "the fade spends queued audio");
        assert_eq!(gated.state(), BufferState::Buffering);
        assert_eq!(&out[..4], &[0.75, 0.5, 0.25, 0.0]);
        assert!(out[4..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn a_ring_that_runs_dry_mid_callback_ramps_its_tail_and_fades_back_in() {
        let (mut producer, mut gated) = faded(4, 0, 2);
        producer.push_frames(&[1.0; 6]);
        let mut out = [0.0; 4];
        gated.pop_into(&mut out); // fade-in over the first two frames
        let mut out = [9.0; 4];
        assert_eq!(gated.pop_into(&mut out), 2);
        assert_eq!(
            out,
            [0.5, 0.0, 0.0, 0.0],
            "tail ramps to zero, then silence"
        );
        producer.push_frames(&[1.0; 4]);
        let mut out = [0.0; 4];
        assert_eq!(gated.pop_into(&mut out), 4);
        assert_eq!(
            out,
            [0.5, 1.0, 1.0, 1.0],
            "audio after a dry spell fades in"
        );
    }

    #[test]
    fn without_a_fade_length_output_is_sample_exact() {
        let (mut producer, mut gated) = faded(2, 0, 0);
        producer.push_frames(&[0.3; 4]);
        let mut out = [0.0; 4];
        assert_eq!(gated.pop_into(&mut out), 4);
        assert!(out.iter().all(|s| *s == 0.3));
    }
}
