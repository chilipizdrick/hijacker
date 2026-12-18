use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

pub const DEFAULT_NORMALIZATION_LEVEL: f32 = 10.0;
pub const DEFAULT_AUDIO_RING_BUFFER_SIZE_MILLIS: u64 = 1000;

#[derive(Debug, Clone, Parser)]
pub struct CliArgs {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Play audio into all nodes connected to a provided or default audio source
    Play(PlayArgs),
    /// Link source node to sink node (preferably preserving port channel)
    Link(LinkArgs),
    /// Like using `play`, but tries to use the provided node as default "microphone", or falls back to the configured default
    CleverPlay(PlayArgs),
}

#[derive(Debug, Clone, Args)]
pub struct LinkArgs {
    /// Name of pipewire source node
    #[arg(short = 's', long = "source")]
    pub source_node_name: String,
    /// Name of pipewire sink node
    #[arg(short = 't', long = "target")]
    pub sink_node_name: String,
}

#[derive(Debug, Clone, Args)]
pub struct PlayArgs {
    /// Path to the audio file to be played
    pub file_path: PathBuf,

    /// Name of the audio source node to use as the reference "microphone". If not specified, the default
    /// audio source node will be used.
    #[arg(short = 's', long = "source")]
    pub source_node_name: Option<String>,

    /// Length of audio ring buffer in milliseconds. Use with caution!
    #[arg(short = 'b', long = "buffer-size", default_value_t = DEFAULT_AUDIO_RING_BUFFER_SIZE_MILLIS)]
    pub audio_ring_buffer_size_millis: u64,

    /// Level in dB to normalize played audio volume to.
    #[arg(short = 'n', long = "normalization-level", default_value_t = DEFAULT_NORMALIZATION_LEVEL)]
    pub normalization_level: f32,
}
