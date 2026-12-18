use std::fs::File;
use std::io;
use std::path::Path;
use std::thread::{self, Thread};
use std::time::Duration;

use log::warn;
use rtrb::{Consumer, Producer, RingBuffer};
use symphonia::core::audio::{AudioSpec as SymphoniaAudioSpec, ChannelLabel, Channels, Position};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoder};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatReader, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};

use super::{
    AudioSource, AudioSpec, AudioSpecError, ChannelLayout, ChannelPosition, ReadStatus,
};

const MIN_SLEEP_MICROS: u64 = 2_000;
const MIN_TINY_BUFFER_SLEEP_MICROS: u64 = 100;
const MAX_SLEEP_MICROS: u64 = 100_000;

#[derive(Debug, thiserror::Error)]
pub enum AudioSourceError {
    #[error("failed to open audio file: {0}")]
    Io(#[from] io::Error),
    #[error("failed to probe audio format: {0}")]
    Probe(SymphoniaError),
    #[error("no default audio track found")]
    MissingAudioTrack,
    #[error("missing codec parameters on audio track")]
    MissingCodecParams,
    #[error("missing sample rate in audio codec parameters")]
    MissingSampleRate,
    #[error("missing channel layout in audio codec parameters")]
    MissingChannels,
    #[error(transparent)]
    InvalidSpec(#[from] AudioSpecError),
    #[error("failed to create audio decoder: {0}")]
    DecoderInit(SymphoniaError),
    #[error("failed to spawn audio decoder thread: {0}")]
    ThreadSpawn(io::Error),
}

#[derive(Debug)]
struct FrameRingConsumer {
    consumer: Consumer<f32>,
    channels: usize,
}

impl FrameRingConsumer {
    fn read_frames(&mut self, buf: &mut [f32]) -> ReadStatus {
        // Acquire-load abandonment BEFORE reading slots so observing `true`
        // guarantees all prior producer writes are visible via Release/Acquire.
        let abandoned = self.consumer.is_abandoned();
        let available = (self.consumer.slots() / self.channels) * self.channels;
        if available == 0 {
            return if abandoned {
                ReadStatus::Finished
            } else {
                ReadStatus::Underrun
            };
        }

        let to_read = available.min((buf.len() / self.channels) * self.channels);
        if to_read == 0 {
            return ReadStatus::Samples(0);
        }

        let (filled, _) = self.consumer.pop_partial_slice(&mut buf[..to_read]);
        ReadStatus::Samples(filled.len())
    }
}

#[derive(Debug)]
pub struct AudioFileStream {
    audio_spec: AudioSpec,
    consumer: Option<FrameRingConsumer>,
    decoder_thread: Thread,
}

impl AudioFileStream {
    /// Opens an audio file on disk and starts decoding it in a background thread.
    pub fn from_file(
        file_path: impl AsRef<Path>,
        ring_buffer_length: Duration,
    ) -> Result<Self, AudioSourceError> {
        let file = File::open(&file_path)?;

        let mut hint = Hint::new();
        if let Some(ext) = file_path.as_ref().extension() {
            hint.with_extension(&ext.to_string_lossy());
        }

        Self::from_media_source(Box::new(file), hint, ring_buffer_length)
    }

    /// Creates a stream from an in-memory [`io::Cursor`] (such as `Cursor<Vec<u8>>`
    /// or `Cursor<&'static [u8]>`). `extension_hint` (e.g. `Some("mp3")`) is
    /// optional and helps Symphonia probe the container format.
    pub fn from_cursor<T>(
        cursor: io::Cursor<T>,
        extension_hint: Option<&str>,
        ring_buffer_length: Duration,
    ) -> Result<Self, AudioSourceError>
    where
        T: AsRef<[u8]> + Send + Sync + 'static,
    {
        let mut hint = Hint::new();
        if let Some(ext) = extension_hint {
            hint.with_extension(ext);
        }

        Self::from_media_source(Box::new(cursor), hint, ring_buffer_length)
    }

    /// Creates a stream from any Symphonia [`MediaSource`].
    pub fn from_media_source(
        source: Box<dyn MediaSource>,
        hint: Hint,
        ring_buffer_length: Duration,
    ) -> Result<Self, AudioSourceError> {
        let ProbedAudioTrack {
            format_reader,
            decoder,
            audio_spec,
            track_id,
        } = probe_audio_track(source, hint)?;

        let channel_count = audio_spec.channels();
        let sample_rate = audio_spec.sample_rate();
        let capacity =
            calculate_ring_buffer_capacity(ring_buffer_length, sample_rate, channel_count);
        let (producer, consumer) = RingBuffer::new(capacity);

        let samples_per_second = u64::from(sample_rate) * u64::from(channel_count);
        let decoder_thread = spawn_decoder_thread(
            format_reader,
            decoder,
            producer,
            track_id,
            channel_count,
            samples_per_second,
        )
        .map_err(AudioSourceError::ThreadSpawn)?;

        Ok(Self {
            audio_spec,
            consumer: Some(FrameRingConsumer {
                consumer,
                channels: channel_count as usize,
            }),
            decoder_thread,
        })
    }
}

pub(super) struct ProbedAudioTrack {
    pub(super) format_reader: Box<dyn FormatReader>,
    pub(super) decoder: Box<dyn AudioDecoder>,
    pub(super) audio_spec: AudioSpec,
    pub(super) track_id: u32,
}

pub(super) fn probe_audio_track(
    source: Box<dyn MediaSource>,
    hint: Hint,
) -> Result<ProbedAudioTrack, AudioSourceError> {
    let mss = MediaSourceStream::new(source, Default::default());
    let format_reader = symphonia::default::get_probe()
        .probe(&hint, mss, Default::default(), Default::default())
        .map_err(AudioSourceError::Probe)?;

    let default_track = format_reader
        .default_track(TrackType::Audio)
        .ok_or(AudioSourceError::MissingAudioTrack)?;
    let audio_codec_params = default_track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or(AudioSourceError::MissingCodecParams)?;

    let audio_spec = AudioSpec::try_from(audio_codec_params)?;
    let decoder = symphonia::default::get_codecs()
        .make_audio_decoder(audio_codec_params, &Default::default())
        .map_err(AudioSourceError::DecoderInit)?;

    let track_id = default_track.id;

    Ok(ProbedAudioTrack {
        format_reader,
        decoder,
        audio_spec,
        track_id,
    })
}

impl AudioSource for AudioFileStream {
    fn audio_spec(&self) -> &AudioSpec {
        &self.audio_spec
    }

    fn read_samples(&mut self, buf: &mut [f32]) -> ReadStatus {
        match self.consumer.as_mut() {
            Some(consumer) => consumer.read_frames(buf),
            None => ReadStatus::Finished,
        }
    }
}

impl Drop for AudioFileStream {
    fn drop(&mut self) {
        // Drop the consumer first so the decoder thread immediately sees
        // `producer.is_abandoned() == true` when woken.
        self.consumer = None;
        self.decoder_thread.unpark();
    }
}

impl From<Position> for ChannelPosition {
    fn from(pos: Position) -> Self {
        match pos {
            Position::FRONT_LEFT => Self::FrontLeft,
            Position::FRONT_RIGHT => Self::FrontRight,
            Position::FRONT_CENTER => Self::FrontCenter,
            Position::LFE1 => Self::Lfe,
            Position::REAR_LEFT => Self::RearLeft,
            Position::REAR_RIGHT => Self::RearRight,
            Position::FRONT_LEFT_CENTER => Self::FrontLeftCenter,
            Position::FRONT_RIGHT_CENTER => Self::FrontRightCenter,
            Position::REAR_CENTER => Self::RearCenter,
            Position::SIDE_LEFT => Self::SideLeft,
            Position::SIDE_RIGHT => Self::SideRight,
            Position::TOP_CENTER => Self::TopCenter,
            Position::TOP_FRONT_LEFT => Self::TopFrontLeft,
            Position::TOP_FRONT_CENTER => Self::TopFrontCenter,
            Position::TOP_FRONT_RIGHT => Self::TopFrontRight,
            Position::TOP_REAR_LEFT => Self::TopRearLeft,
            Position::TOP_REAR_CENTER => Self::TopRearCenter,
            Position::TOP_REAR_RIGHT => Self::TopRearRight,
            Position::LFE2 => Self::Lfe2,
            Position::TOP_SIDE_LEFT => Self::TopSideLeft,
            Position::TOP_SIDE_RIGHT => Self::TopSideRight,
            Position::BOTTOM_FRONT_CENTER => Self::BottomFrontCenter,
            Position::BOTTOM_FRONT_LEFT => Self::BottomFrontLeft,
            Position::BOTTOM_FRONT_RIGHT => Self::BottomFrontRight,
            Position::FRONT_LEFT_WIDE => Self::FrontLeftWide,
            Position::FRONT_RIGHT_WIDE => Self::FrontRightWide,
            _ => Self::Unknown,
        }
    }
}

impl TryFrom<&Channels> for ChannelLayout {
    type Error = AudioSourceError;

    fn try_from(channels: &Channels) -> Result<Self, Self::Error> {
        let count = channels.count();
        if count == 0 {
            return Err(AudioSourceError::MissingChannels);
        }

        match channels {
            // Symphonia encodes mono as a single `FRONT_CENTER` bit.
            Channels::Positioned(pos) if *pos == Position::FRONT_CENTER => {
                Ok(Self::Positioned(vec![ChannelPosition::Mono]))
            }
            Channels::Positioned(pos) => Ok(Self::Positioned(
                pos.into_iter().map(ChannelPosition::from).collect(),
            )),
            Channels::Custom(labels)
                if labels
                    .iter()
                    .all(|label| matches!(label, ChannelLabel::Positioned(_))) =>
            {
                let positions = labels
                    .iter()
                    .map(|label| match label {
                        ChannelLabel::Positioned(pos) => ChannelPosition::from(*pos),
                        _ => unreachable!(),
                    })
                    .collect();
                Ok(Self::Positioned(positions))
            }
            _ => Ok(Self::Unpositioned(count as u32)),
        }
    }
}

impl TryFrom<&AudioCodecParameters> for AudioSpec {
    type Error = AudioSourceError;

    fn try_from(params: &AudioCodecParameters) -> Result<Self, Self::Error> {
        let sample_rate = params
            .sample_rate
            .ok_or(AudioSourceError::MissingSampleRate)?;
        let channels = params
            .channels
            .as_ref()
            .ok_or(AudioSourceError::MissingChannels)?;
        let layout = ChannelLayout::try_from(channels)?;

        Ok(Self::try_new(sample_rate, layout)?)
    }
}

impl TryFrom<&SymphoniaAudioSpec> for AudioSpec {
    type Error = AudioSourceError;

    fn try_from(spec: &SymphoniaAudioSpec) -> Result<Self, Self::Error> {
        let layout = ChannelLayout::try_from(spec.channels())?;
        Ok(Self::try_new(spec.rate(), layout)?)
    }
}

impl TryFrom<&dyn FormatReader> for AudioSpec {
    type Error = AudioSourceError;

    fn try_from(reader: &dyn FormatReader) -> Result<Self, Self::Error> {
        let track = reader
            .default_track(TrackType::Audio)
            .ok_or(AudioSourceError::MissingAudioTrack)?;
        let audio_params = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .ok_or(AudioSourceError::MissingCodecParams)?;

        Self::try_from(audio_params)
    }
}

/// Computes a frame-aligned ring buffer sample capacity (always a non-zero
/// multiple of `channel_count`).
fn calculate_ring_buffer_capacity(
    ring_buffer_length: Duration,
    sample_rate: u32,
    channel_count: u32,
) -> usize {
    let frames =
        ((ring_buffer_length.as_secs_f64() * f64::from(sample_rate)).ceil() as usize).max(1);
    frames.saturating_mul(channel_count as usize)
}

fn spawn_decoder_thread(
    mut format_reader: Box<dyn FormatReader>,
    mut decoder: Box<dyn AudioDecoder>,
    mut producer: Producer<f32>,
    track_id: u32,
    channel_count: u32,
    samples_per_second: u64,
) -> io::Result<Thread> {
    let ring_buffer_capacity = producer.buffer().capacity();
    let expected_channels = channel_count as usize;

    let handle = thread::Builder::new()
        .name("AudioFileStream".into())
        .spawn(move || {
            let mut sample_buf: Vec<f32> = Vec::new();

            loop {
                if producer.is_abandoned() {
                    return;
                }

                let packet = match format_reader.next_packet() {
                    Ok(Some(packet)) => packet,
                    Err(SymphoniaError::DecodeError(_)) => continue,
                    Ok(None) | Err(_) => return,
                };

                if packet.track_id != track_id {
                    continue;
                }

                let decoded = match decoder.decode(&packet) {
                    Ok(v) => v,
                    Err(SymphoniaError::ResetRequired) => {
                        decoder.reset();
                        continue;
                    }
                    Err(SymphoniaError::DecodeError(_) | SymphoniaError::IoError(_)) => continue,
                    Err(_) => return,
                };

                let decoded_channels = decoded.spec().channels().count();
                if decoded_channels != expected_channels {
                    warn!(
                        "skipping audio packet with {decoded_channels} channels (expected {expected_channels})"
                    );
                    continue;
                }

                let num_samples = decoded.frames() * decoded_channels;
                sample_buf.resize(num_samples, 0.0);
                decoded.copy_to_slice_interleaved(&mut sample_buf);
                for s in &mut sample_buf {
                    if !s.is_finite() {
                        *s = 0.0;
                    }
                }

                if !push_frames_to_ring_buffer(
                    &mut producer,
                    &sample_buf,
                    expected_channels,
                    ring_buffer_capacity,
                    samples_per_second,
                ) {
                    return;
                }
            }
        })?;

    Ok(handle.thread().clone())
}

/// Pushes `samples` in whole multi-channel frames into `producer`, parking
/// between retries if full. Returns `false` if the consumer was dropped.
fn push_frames_to_ring_buffer(
    producer: &mut Producer<f32>,
    samples: &[f32],
    channels: usize,
    ring_buffer_capacity: usize,
    samples_per_second: u64,
) -> bool {
    let mut remaining = samples;
    let buffer_micros =
        (ring_buffer_capacity as u64).saturating_mul(1_000_000) / samples_per_second.max(1);
    let min_sleep = MIN_SLEEP_MICROS.min((buffer_micros / 2).max(MIN_TINY_BUFFER_SLEEP_MICROS));
    let max_sleep = MAX_SLEEP_MICROS.max(min_sleep);

    while !remaining.is_empty() {
        if producer.is_abandoned() {
            return false;
        }

        let writable = (producer.slots() / channels) * channels;
        if writable > 0 {
            let to_push = writable.min(remaining.len());
            let (pushed, _) = producer.push_partial_slice(&remaining[..to_push]);
            remaining = &remaining[pushed.len()..];
        }

        if !remaining.is_empty() {
            let target_free_slots = (ring_buffer_capacity as u64 / 2)
                .min(remaining.len() as u64)
                .max(channels as u64);
            let sleep_micros = (target_free_slots.saturating_mul(1_000_000)
                / samples_per_second.max(1))
            .clamp(min_sleep, max_sleep);

            thread::park_timeout(Duration::from_micros(sleep_micros));
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_capacity_is_always_frame_aligned() {
        assert_eq!(calculate_ring_buffer_capacity(Duration::ZERO, 48_000, 2), 2);
        assert_eq!(
            calculate_ring_buffer_capacity(Duration::from_millis(10), 44_100, 6),
            441 * 6
        );
        assert_eq!(
            calculate_ring_buffer_capacity(Duration::from_millis(1), 44_100, 2) % 2,
            0
        );
    }

    #[test]
    fn symphonia_channels_map_to_channel_layout() {
        assert_eq!(
            ChannelLayout::try_from(&Channels::Positioned(Position::FRONT_CENTER)).unwrap(),
            ChannelLayout::Positioned(vec![ChannelPosition::Mono])
        );
        assert_eq!(
            ChannelLayout::try_from(&Channels::Positioned(
                Position::FRONT_LEFT | Position::FRONT_RIGHT
            ))
            .unwrap(),
            ChannelLayout::Positioned(vec![
                ChannelPosition::FrontLeft,
                ChannelPosition::FrontRight,
            ])
        );
        assert_eq!(
            ChannelLayout::try_from(&Channels::Custom(
                vec![
                    ChannelLabel::Positioned(Position::FRONT_RIGHT),
                    ChannelLabel::Positioned(Position::FRONT_LEFT),
                ]
                .into_boxed_slice()
            ))
            .unwrap(),
            ChannelLayout::Positioned(vec![
                ChannelPosition::FrontRight,
                ChannelPosition::FrontLeft,
            ])
        );
        assert_eq!(
            ChannelLayout::try_from(&Channels::Discrete(4)).unwrap(),
            ChannelLayout::Unpositioned(4)
        );
        assert!(ChannelLayout::try_from(&Channels::None).is_err());
    }

    #[test]
    fn frame_ring_consumer_drains_all_samples_after_abandon_and_finishes_on_tiny_buf() {
        let (mut producer, consumer) = RingBuffer::new(4);
        let (pushed, _) = producer.push_partial_slice(&[0.25, -0.25, 0.5, -0.5]);
        assert_eq!(pushed.len(), 4);
        drop(producer);

        let mut reader = FrameRingConsumer {
            consumer,
            channels: 2,
        };

        // Tiny buffer (< 1 frame) returns Samples(0) while data remains.
        let mut tiny = [0.0f32; 1];
        assert_eq!(reader.read_frames(&mut tiny), ReadStatus::Samples(0));

        // Drain all 4 samples even though producer is already abandoned.
        let mut buf = [0.0f32; 8];
        assert_eq!(reader.read_frames(&mut buf), ReadStatus::Samples(4));
        assert_eq!(&buf[..4], &[0.25, -0.25, 0.5, -0.5]);

        // After draining, even a tiny buffer (< 1 frame) reports Finished.
        assert_eq!(reader.read_frames(&mut tiny), ReadStatus::Finished);
    }
}
