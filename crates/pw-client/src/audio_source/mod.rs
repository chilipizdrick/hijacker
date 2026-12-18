use std::array;

use pipewire::spa::{
    param::audio::{AudioFormat, AudioInfoRaw, AudioInfoRawFlags, MAX_CHANNELS},
    sys::spa_audio_channel,
};

#[cfg(feature = "audio-file")]
pub mod audio_file_stream;
#[cfg(feature = "normalization")]
pub mod normalization;

#[cfg(feature = "audio-file")]
pub use audio_file_stream::{AudioFileStream, AudioSourceError};
#[cfg(feature = "normalization")]
pub use normalization::{
    DEFAULT_LIMITER_THRESHOLD_DBFS, DEFAULT_MAX_GAIN_DB, DEFAULT_TARGET_LUFS, FileLoudnessCache,
    GainAudioSource, LoudnessCache, LoudnessMeasurement, MemoryLoudnessCache, NormalizationConfig,
    NormalizationError, NormalizedAudioFileStream, analyze_file, analyze_media_source, hash_bytes,
    hash_file,
};

/// Maximum number of audio channels supported by PipeWire SPA.
pub const MAX_AUDIO_CHANNELS: usize = MAX_CHANNELS;

/// Native-endian interleaved 32-bit float PCM format used by all [`AudioSource`]s.
#[cfg(target_endian = "little")]
const NATIVE_F32_FORMAT: AudioFormat = AudioFormat::F32LE;
#[cfg(target_endian = "big")]
const NATIVE_F32_FORMAT: AudioFormat = AudioFormat::F32BE;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AudioSpecError {
    #[error("audio sample rate must be greater than zero")]
    ZeroSampleRate,
    #[error("audio channel count must be greater than zero")]
    ZeroChannels,
    #[error("audio channel count {count} exceeds maximum of {max}")]
    TooManyChannels { count: u32, max: usize },
}

/// Validated format specification for an interleaved native-endian `f32` [`AudioSource`].
///
/// Always guarantees `sample_rate > 0` and `1 <= channels <= MAX_AUDIO_CHANNELS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSpec {
    sample_rate: u32,
    layout: ChannelLayout,
}

impl AudioSpec {
    /// Validates `sample_rate` and `layout`, returning an error if `sample_rate == 0`
    /// or channel count is not in `1..=MAX_AUDIO_CHANNELS`.
    pub fn try_new(sample_rate: u32, layout: ChannelLayout) -> Result<Self, AudioSpecError> {
        if sample_rate == 0 {
            return Err(AudioSpecError::ZeroSampleRate);
        }

        let channels = layout.channels();
        if channels == 0 {
            return Err(AudioSpecError::ZeroChannels);
        }
        if channels as usize > MAX_AUDIO_CHANNELS {
            return Err(AudioSpecError::TooManyChannels {
                count: channels,
                max: MAX_AUDIO_CHANNELS,
            });
        }

        Ok(Self {
            sample_rate,
            layout,
        })
    }

    /// Creates a validated `AudioSpec`, panicking if `sample_rate == 0` or
    /// channel count is outside `1..=MAX_AUDIO_CHANNELS`.
    pub fn new(sample_rate: u32, layout: ChannelLayout) -> Self {
        Self::try_new(sample_rate, layout).unwrap_or_else(|err| panic!("invalid AudioSpec: {err}"))
    }

    pub fn mono(sample_rate: u32) -> Self {
        Self::new(
            sample_rate,
            ChannelLayout::Positioned(vec![ChannelPosition::Mono]),
        )
    }

    pub fn stereo(sample_rate: u32) -> Self {
        Self::new(
            sample_rate,
            ChannelLayout::Positioned(vec![
                ChannelPosition::FrontLeft,
                ChannelPosition::FrontRight,
            ]),
        )
    }

    pub fn positioned(sample_rate: u32, positions: impl Into<Vec<ChannelPosition>>) -> Self {
        Self::new(sample_rate, ChannelLayout::Positioned(positions.into()))
    }

    pub fn unpositioned(sample_rate: u32, channels: u32) -> Self {
        Self::new(sample_rate, ChannelLayout::Unpositioned(channels))
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn layout(&self) -> &ChannelLayout {
        &self.layout
    }

    pub fn channels(&self) -> u32 {
        self.layout.channels()
    }

    /// Converts this validated spec into a PipeWire `AudioInfoRaw` configured
    /// for native-endian `f32` PCM.
    pub(crate) fn to_spa_audio_info(&self) -> AudioInfoRaw {
        let channels = self.channels();
        debug_assert!(self.sample_rate > 0);
        debug_assert!(channels > 0 && channels as usize <= MAX_AUDIO_CHANNELS);

        let mut info = AudioInfoRaw::new();
        info.set_format(NATIVE_F32_FORMAT);
        info.set_rate(self.sample_rate);
        info.set_channels(channels);

        match &self.layout {
            ChannelLayout::Positioned(positions) => {
                let mut iter = positions.iter().copied().map(ChannelPosition::to_spa);
                let position_map = array::from_fn(|_| {
                    iter.next()
                        .unwrap_or(pipewire::spa::sys::SPA_AUDIO_CHANNEL_UNKNOWN)
                });
                info.set_position(position_map);
            }
            ChannelLayout::Unpositioned(_) => {
                info.set_flags(AudioInfoRawFlags::UNPOSITIONED);
            }
        }

        info
    }
}

/// Speaker channel layout for an [`AudioSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelLayout {
    /// Positioned speaker channels; channel count is `positions.len()`.
    Positioned(Vec<ChannelPosition>),
    /// Unpositioned / discrete multi-channel audio (`SPA_AUDIO_FLAG_UNPOSITIONED`).
    Unpositioned(u32),
}

impl ChannelLayout {
    pub fn channels(&self) -> u32 {
        match self {
            Self::Positioned(positions) => positions.len() as u32,
            Self::Unpositioned(count) => *count,
        }
    }
}

/// Logical speaker position for a single channel in [`ChannelLayout::Positioned`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelPosition {
    Mono,
    FrontLeft,
    FrontRight,
    FrontCenter,
    Lfe,
    RearLeft,
    RearRight,
    FrontLeftCenter,
    FrontRightCenter,
    RearCenter,
    SideLeft,
    SideRight,
    TopCenter,
    TopFrontLeft,
    TopFrontCenter,
    TopFrontRight,
    TopRearLeft,
    TopRearCenter,
    TopRearRight,
    Lfe2,
    TopSideLeft,
    TopSideRight,
    BottomFrontCenter,
    BottomFrontLeft,
    BottomFrontRight,
    FrontLeftWide,
    FrontRightWide,
    Unknown,
}

impl ChannelPosition {
    pub(crate) fn to_spa(self) -> spa_audio_channel {
        use pipewire::spa::sys::*;

        match self {
            Self::Mono => SPA_AUDIO_CHANNEL_MONO,
            Self::FrontLeft => SPA_AUDIO_CHANNEL_FL,
            Self::FrontRight => SPA_AUDIO_CHANNEL_FR,
            Self::FrontCenter => SPA_AUDIO_CHANNEL_FC,
            Self::Lfe => SPA_AUDIO_CHANNEL_LFE,
            Self::RearLeft => SPA_AUDIO_CHANNEL_RL,
            Self::RearRight => SPA_AUDIO_CHANNEL_RR,
            Self::FrontLeftCenter => SPA_AUDIO_CHANNEL_FLC,
            Self::FrontRightCenter => SPA_AUDIO_CHANNEL_FRC,
            Self::RearCenter => SPA_AUDIO_CHANNEL_RC,
            Self::SideLeft => SPA_AUDIO_CHANNEL_SL,
            Self::SideRight => SPA_AUDIO_CHANNEL_SR,
            Self::TopCenter => SPA_AUDIO_CHANNEL_TC,
            Self::TopFrontLeft => SPA_AUDIO_CHANNEL_TFL,
            Self::TopFrontCenter => SPA_AUDIO_CHANNEL_TFC,
            Self::TopFrontRight => SPA_AUDIO_CHANNEL_TFR,
            Self::TopRearLeft => SPA_AUDIO_CHANNEL_TRL,
            Self::TopRearCenter => SPA_AUDIO_CHANNEL_TRC,
            Self::TopRearRight => SPA_AUDIO_CHANNEL_TRR,
            Self::Lfe2 => SPA_AUDIO_CHANNEL_LFE2,
            Self::TopSideLeft => SPA_AUDIO_CHANNEL_TSL,
            Self::TopSideRight => SPA_AUDIO_CHANNEL_TSR,
            Self::BottomFrontCenter => SPA_AUDIO_CHANNEL_BC,
            Self::BottomFrontLeft => SPA_AUDIO_CHANNEL_BLC,
            Self::BottomFrontRight => SPA_AUDIO_CHANNEL_BRC,
            Self::FrontLeftWide => SPA_AUDIO_CHANNEL_FLW,
            Self::FrontRightWide => SPA_AUDIO_CHANNEL_FRW,
            Self::Unknown => SPA_AUDIO_CHANNEL_UNKNOWN,
        }
    }
}

/// Outcome of pulling interleaved `f32` audio samples from an [`AudioSource`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadStatus {
    /// Wrote `n` interleaved `f32` samples into the start of the buffer.
    /// Any remaining slice `buf[n..]` should be zero-filled by the caller.
    Samples(usize),
    /// No samples are currently ready, but the source is still alive (e.g.
    /// decoder catching up or live input temporarily silent). Output silence
    /// and keep streaming.
    Underrun,
    /// The source has permanently ended and will produce no more samples.
    Finished,
}

/// A generic pull-based interleaved `f32` audio source (such as an audio file
/// decoder, an in-memory buffer, a synthesizer, or a real-time audio stream
/// coming from a physical device).
pub trait AudioSource: Send {
    /// Sample rate and channel layout for this source (always native-endian `f32` PCM).
    fn audio_spec(&self) -> &AudioSpec;

    /// Pulls up to `buf.len()` interleaved `f32` samples into `buf`.
    ///
    /// Invoked from PipeWire's real-time audio processing callback;
    /// implementations must be non-blocking and allocation-free.
    fn read_samples(&mut self, buf: &mut [f32]) -> ReadStatus;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_spec_converts_to_spa_audio_info() {
        let stereo = AudioSpec::stereo(48_000);
        let info = stereo.to_spa_audio_info();
        assert_eq!(info.format(), NATIVE_F32_FORMAT);
        assert_eq!(info.rate(), 48_000);
        assert_eq!(info.channels(), 2);
        assert_eq!(info.position()[0], pipewire::spa::sys::SPA_AUDIO_CHANNEL_FL);
        assert_eq!(info.position()[1], pipewire::spa::sys::SPA_AUDIO_CHANNEL_FR);

        let mono = AudioSpec::mono(44_100);
        let mono_info = mono.to_spa_audio_info();
        assert_eq!(mono_info.channels(), 1);
        assert_eq!(
            mono_info.position()[0],
            pipewire::spa::sys::SPA_AUDIO_CHANNEL_MONO
        );

        let unpos = AudioSpec::unpositioned(48_000, 4);
        let unpos_info = unpos.to_spa_audio_info();
        assert_eq!(unpos_info.channels(), 4);
        assert!(unpos_info.flags().contains(AudioInfoRawFlags::UNPOSITIONED));
    }

    #[test]
    fn audio_spec_try_new_rejects_invalid_rate_and_channels() {
        assert_eq!(
            AudioSpec::try_new(0, ChannelLayout::Unpositioned(2)),
            Err(AudioSpecError::ZeroSampleRate)
        );
        assert_eq!(
            AudioSpec::try_new(48_000, ChannelLayout::Unpositioned(0)),
            Err(AudioSpecError::ZeroChannels)
        );
        assert_eq!(
            AudioSpec::try_new(
                48_000,
                ChannelLayout::Unpositioned((MAX_AUDIO_CHANNELS + 1) as u32),
            ),
            Err(AudioSpecError::TooManyChannels {
                count: (MAX_AUDIO_CHANNELS + 1) as u32,
                max: MAX_AUDIO_CHANNELS,
            })
        );
    }

    #[test]
    #[should_panic(expected = "invalid AudioSpec")]
    fn audio_spec_new_panics_on_zero_rate() {
        let _ = AudioSpec::stereo(0);
    }
}
