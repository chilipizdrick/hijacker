use std::{collections::HashSet, time::Duration};

use anyhow::{Context, anyhow};
use log::debug;
use pw_client::{
    AudioFileStream, AudioSource, FileLoudnessCache, LinkToggleResult, Models, NodeId, NodeModel,
    NormalizationConfig, NormalizedAudioFileStream, PipewireClient,
};

use crate::args::{LinkArgs, PlayArgs};

pub fn play(client: &PipewireClient, args: PlayArgs) -> anyhow::Result<()> {
    let snapshot = client.snapshot()?;
    play_with_snapshot(client, &snapshot, args)
}

fn play_with_snapshot(
    client: &PipewireClient,
    snapshot: &Models,
    args: PlayArgs,
) -> anyhow::Result<()> {
    debug!("got default metadata: {:?}", snapshot.default_meta);

    let source_node = resolve_reference_source(snapshot, args.source_node_name.as_deref())?;
    debug!("found reference source node: {source_node:?}");

    let downstream_links = snapshot.downstream_links(source_node.id);
    debug!("found {} downstream link(s)", downstream_links.len());

    let target_node_ids: HashSet<_> = downstream_links.iter().map(|l| l.input_node).collect();
    debug!("target consumer node IDs: {target_node_ids:?}");

    let buffer_size = Duration::from_millis(args.audio_ring_buffer_size_millis);
    let audio_source = open_audio_source(&args, buffer_size)?;

    let stream = client
        .stream_builder(audio_source)
        .with_name("hijacker")
        .with_autoconnect(true)
        .with_autoplay(false)
        .build()
        .context("failed to build playback stream")?;
    debug!("created stream with node ID: {}", stream.node_id());

    let mut total_links = 0;
    for target_node_id in target_node_ids {
        let created = client.link_nodes(stream.node_id(), target_node_id, false)?;
        total_links += created.len();
    }
    debug!("mirrored {total_links} total audio link(s) to downstream consumers");

    stream.play();
    debug!("started stream playback");

    debug!("waiting for stream playback to finish");
    stream.wait_until_finished()?;

    Ok(())
}

fn open_audio_source(
    args: &PlayArgs,
    buffer_size: Duration,
) -> anyhow::Result<Box<dyn AudioSource>> {
    if args.no_normalize {
        let stream = AudioFileStream::from_file(&args.file_path, buffer_size)
            .with_context(|| format!("failed to load audio file: {}", args.file_path.display()))?;
        debug!("created unnormalized audio source: {stream:?}");
        return Ok(Box::new(stream));
    }

    let mut cache = match &args.cache_path {
        Some(path) => FileLoudnessCache::open(path),
        None => FileLoudnessCache::for_app("hijacker")
            .context("failed to determine loudness cache path")?,
    };
    let config = NormalizationConfig::try_new(args.normalization_level)
        .context("invalid normalization configuration")?;
    let stream = NormalizedAudioFileStream::from_file_with_cache(
        &args.file_path,
        buffer_size,
        config,
        Some(&mut cache),
    )
    .with_context(|| {
        format!(
            "failed to load and normalize audio file: {}",
            args.file_path.display()
        )
    })?;

    debug!(
        "created normalized audio source (cache_hit={}, cache={}, target={:.1} LUFS, measured={:?}, gain={:+.2} dB)",
        stream.cache_hit(),
        cache.path().display(),
        config.target_lufs(),
        stream.measurement(),
        stream.gain_db(),
    );
    Ok(Box::new(stream))
}

/// Like `play`, but uses the provided node as reference "microphone" only if an
/// active audio source with that name exists; otherwise falls back to the
/// configured default audio source (useful for optional DSP tools like EasyEffects).
pub fn clever_play(client: &PipewireClient, mut args: PlayArgs) -> anyhow::Result<()> {
    let snapshot = client.snapshot()?;

    if args.source_node_name.is_some()
        && resolve_reference_source(&snapshot, args.source_node_name.as_deref()).is_ok()
    {
        debug!("playing with configured audio source as reference");
    } else {
        args.source_node_name = None;
        debug!("playing with default audio source as reference");
    }

    play_with_snapshot(client, &snapshot, args)
}

pub fn link(client: &PipewireClient, args: LinkArgs) -> anyhow::Result<()> {
    let snapshot = client.snapshot()?;

    let source_node = resolve_node(
        &snapshot,
        &args.source_node_name,
        |n| n.is_audio_source() || n.is_stream_output() || n.media_class.is_none(),
        "source (output)",
    )?;
    debug!("resolved source node: {source_node:?}");

    let target_node = resolve_node(
        &snapshot,
        &args.sink_node_name,
        |n| n.is_audio_sink() || n.is_stream_input() || n.media_class.is_none(),
        "target (input)",
    )?;
    debug!("resolved target node: {target_node:?}");

    match client.toggle_link_nodes(source_node.id, target_node.id, true)? {
        LinkToggleResult::Linked(ids) => {
            println!(
                "Linked '{}' -> '{}' across {} channel(s) (IDs: {:?})",
                source_node.name,
                target_node.name,
                ids.len(),
                ids.iter().map(|id| id.0).collect::<Vec<_>>()
            );
        }
        LinkToggleResult::Unlinked(count) => {
            println!(
                "Unlinked '{}' -X-> '{}' (removed {count} connection(s))",
                source_node.name, target_node.name
            );
        }
    }

    Ok(())
}

fn resolve_reference_source<'a>(
    snapshot: &'a Models,
    requested_source: Option<&'a str>,
) -> anyhow::Result<&'a NodeModel> {
    if let Some(name) = requested_source {
        debug!("selected source node name: {name}");
        return resolve_node(
            snapshot,
            name,
            |n| n.is_audio_source() || n.media_class.is_none(),
            "audio source",
        );
    }

    let meta = snapshot
        .default_meta
        .as_ref()
        .ok_or_else(|| anyhow!("pipewire default metadata is not available"))?;
    if meta.default_audio_source.is_none() && meta.default_configured_audio_source.is_none() {
        return Err(anyhow!(
            "pipewire metadata does not contain a default audio source"
        ));
    }

    snapshot
        .effective_default_audio_source()
        .ok_or_else(|| anyhow!("could not find an active default audio source in PipeWire graph"))
}

/// Resolves a node by numeric ID first, then by name/description with role disambiguation.
fn resolve_node<'a>(
    snapshot: &'a Models,
    identifier: &str,
    role_matcher: impl Fn(&NodeModel) -> bool,
    expected_role: &str,
) -> anyhow::Result<&'a NodeModel> {
    if let Ok(id) = identifier.parse::<u32>() {
        return snapshot
            .node(NodeId(id))
            .ok_or_else(|| anyhow!("no node found with ID {id}"));
    }

    let candidates = snapshot.filter_nodes_by_name(identifier);
    if candidates.is_empty() {
        return Err(anyhow!("could not find any node named `{identifier}`"));
    }

    candidates
        .into_iter()
        .find(|n| role_matcher(n))
        .ok_or_else(|| {
            anyhow!(
                "found node(s) matching `{identifier}`, but none matches the expected role: {expected_role}"
            )
        })
}

#[cfg(test)]
mod tests {
    use pw_client::{DefaultMetadataModel, MediaClass};

    use super::*;

    fn node(id: u32, name: &str, media_class: Option<MediaClass>) -> NodeModel {
        NodeModel {
            id: NodeId(id),
            name: name.into(),
            description: None,
            media_class,
            app_name: None,
            pid: None,
        }
    }

    #[test]
    fn resolves_active_default_source_over_stale_configured_source() {
        let mut snapshot = Models::default();
        snapshot.nodes.insert(
            NodeId(10),
            node(10, "builtin-mic", Some(MediaClass::AudioSource)),
        );
        snapshot.default_meta = Some(DefaultMetadataModel {
            default_audio_source: Some("builtin-mic".into()),
            default_configured_audio_source: Some("unplugged-usb-mic".into()),
            ..Default::default()
        });

        let resolved = resolve_reference_source(&snapshot, None).unwrap();
        assert_eq!(resolved.id, NodeId(10));
    }

    #[test]
    fn resolves_numeric_id_and_unclassified_nodes_consistently() {
        let mut snapshot = Models::default();
        snapshot.nodes.insert(
            NodeId(42),
            node(42, "my-mic", Some(MediaClass::AudioSource)),
        );
        snapshot
            .nodes
            .insert(NodeId(43), node(43, "ee_filter", None));

        assert_eq!(
            resolve_reference_source(&snapshot, Some("42")).unwrap().id,
            NodeId(42)
        );
        assert_eq!(
            resolve_reference_source(&snapshot, Some("ee_filter"))
                .unwrap()
                .id,
            NodeId(43)
        );
    }
}
