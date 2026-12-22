use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

pub const DEFAULT_NORMALIZATION_LEVEL: f32 = pw_client::DEFAULT_TARGET_LUFS;
pub const DEFAULT_AUDIO_RING_BUFFER_SIZE_MILLIS: u64 = 1000;

#[derive(Debug, Clone, Parser)]
#[command(version)]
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

    /// Target loudness in LUFS to normalize played audio to (e.g. -14.0, -16.0).
    #[arg(
        short = 'n',
        long = "normalization-level",
        default_value_t = DEFAULT_NORMALIZATION_LEVEL,
        allow_hyphen_values = true,
        value_parser = parse_finite_f32,
    )]
    pub normalization_level: f32,

    /// Disable loudness normalization and caching; play audio at its original level.
    #[arg(long = "no-normalize")]
    pub no_normalize: bool,

    /// Custom path to the loudness cache file (defaults to $XDG_CACHE_HOME/hijacker/loudness_v1.json).
    #[arg(long = "cache-path")]
    pub cache_path: Option<PathBuf>,
}

fn parse_finite_f32(s: &str) -> Result<f32, String> {
    s.parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or_else(|| format!("invalid finite number: `{s}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_negative_lufs_and_cache_flags() {
        let cli = CliArgs::try_parse_from([
            "hijacker",
            "play",
            "clip.wav",
            "-n",
            "-23.5",
            "--cache-path",
            "/tmp/custom-cache.json",
        ])
        .unwrap();

        match cli.command {
            Command::Play(args) => {
                assert_eq!(args.file_path, PathBuf::from("clip.wav"));
                assert_eq!(args.normalization_level, -23.5);
                assert!(!args.no_normalize);
                assert_eq!(
                    args.cache_path,
                    Some(PathBuf::from("/tmp/custom-cache.json"))
                );
            }
            _ => panic!("expected Play subcommand"),
        }

        let no_norm =
            CliArgs::try_parse_from(["hijacker", "play", "clip.wav", "--no-normalize"]).unwrap();
        match no_norm.command {
            Command::Play(args) => {
                assert_eq!(args.normalization_level, DEFAULT_NORMALIZATION_LEVEL);
                assert!(args.no_normalize);
                assert_eq!(args.cache_path, None);
            }
            _ => panic!("expected Play subcommand"),
        }
    }

    #[test]
    fn rejects_non_finite_normalization_levels() {
        for bad in ["NaN", "inf", "-inf"] {
            assert!(
                CliArgs::try_parse_from(["hijacker", "play", "clip.wav", "-n", bad]).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
    }
}
