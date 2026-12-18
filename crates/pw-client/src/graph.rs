use std::{
    cell::{Ref, RefCell},
    collections::{HashMap, HashSet},
    fmt::Display,
    rc::Rc,
    str::FromStr,
};

use log::error;
use pipewire::{
    core::PW_ID_CORE,
    keys,
    link::{Link, LinkInfoRef, LinkListener},
    metadata::{Metadata, MetadataListener},
    node::{Node, NodeChangeMask, NodeListener},
    port::{Port, PortChangeMask, PortListener},
    properties::PropertiesBox,
    registry::{GlobalObject, Registry},
    spa::utils::{Direction as SpaDirection, dict::DictRef},
    stream::{StreamListener, StreamRc},
    types::ObjectType,
};
use serde::Deserialize;

use crate::stream::StreamControl;

/// Signal returned by [`Graph`] mutation methods indicating whether an
/// asynchronous PipeWire request (such as `registry.bind`) was sent to the
/// server and therefore requires a `core.sync` round-trip to settle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub(crate) enum GraphSyncStatus {
    /// No asynchronous PipeWire request was issued; existing sync state is unaffected.
    Settled,
    /// One or more asynchronous PipeWire requests were issued (e.g. a proxy was
    /// bound and its listener registered). Callers should schedule or re-arm a
    /// `core.sync` round-trip.
    SyncNeeded,
}

impl GraphSyncStatus {
    pub(crate) fn needs_sync(self) -> bool {
        matches!(self, Self::SyncNeeded)
    }
}

/// Live client-side mirror of the PipeWire graph.
///
/// Tracks registry globals, binds proxies for nodes, ports, links, and the
/// `"default"` metadata object, and keeps [`Models`] continuously updated from
/// live PipeWire events.
///
/// Synchronization itself is owned externally (e.g. by `SyncEngine`); whenever
/// `Graph` issues an asynchronous PipeWire request, it signals
/// [`GraphSyncStatus::SyncNeeded`].
#[derive(Default)]
pub struct Graph {
    global_objects: HashMap<u32, GlobalObject<PropertiesBox>>,
    models: Rc<RefCell<Models>>,
    default_meta_id: Option<u32>,
    // Listeners MUST be declared before proxies so Rust drops them first,
    // removing SPA hooks before the underlying proxies are destroyed.
    listeners: Listeners,
    proxies: Proxies,
}

impl Graph {
    /// Borrows the current live [`Models`] on the PipeWire main-loop thread.
    pub fn models(&self) -> Ref<'_, Models> {
        self.models.borrow()
    }

    /// Clones a thread-safe snapshot of the current [`Models`].
    pub fn snapshot(&self) -> Models {
        self.models.borrow().clone()
    }

    pub fn global_objects(&self) -> &HashMap<u32, GlobalObject<PropertiesBox>> {
        &self.global_objects
    }

    pub fn global_object(&self, id: u32) -> Option<&GlobalObject<PropertiesBox>> {
        self.global_objects.get(&id)
    }

    pub fn node_proxy(&self, id: NodeId) -> Option<&Node> {
        self.proxies.nodes.get(&id)
    }

    pub fn port_proxy(&self, id: PortId) -> Option<&Port> {
        self.proxies.ports.get(&id)
    }

    pub fn link_proxy(&self, id: LinkId) -> Option<&Link> {
        self.proxies.links.get(&id)
    }

    /// Stores a client-created non-lingering link proxy so it stays alive on
    /// the PipeWire server until destroyed or removed.
    pub(crate) fn insert_owned_link(&mut self, id: LinkId, link: Link) {
        self.proxies.owned_links.insert(id, link);
    }

    /// Drops owned non-lingering link proxies in `link_ids` (which destroys them
    /// on the server automatically) and returns only the remaining external or
    /// lingering link IDs that require `registry.destroy_global`.
    pub(crate) fn take_external_links_to_destroy(&mut self, link_ids: &[LinkId]) -> Vec<LinkId> {
        link_ids
            .iter()
            .copied()
            .filter(|&id| self.proxies.owned_links.remove(&id).is_none())
            .collect()
    }

    pub fn default_metadata_proxy(&self) -> Option<&Metadata> {
        self.proxies.default_meta.as_ref()
    }

    /// Registers a client-owned PipeWire stream and its listener under its node ID.
    pub(crate) fn insert_stream(
        &mut self,
        node_id: NodeId,
        stream: StreamRc,
        listener: StreamListener<()>,
        control: Rc<RefCell<StreamControl>>,
    ) {
        self.listeners.streams.remove(&node_id);
        self.proxies
            .streams
            .insert(node_id, StreamEntry { stream, control });
        self.listeners.streams.insert(node_id, listener);
    }

    pub fn get_stream(&self, node_id: NodeId) -> Option<&StreamRc> {
        self.proxies.streams.get(&node_id).map(|e| &e.stream)
    }

    pub(crate) fn set_stream_playing(&self, node_id: NodeId, playing: bool) -> Option<StreamRc> {
        let entry = self.proxies.streams.get(&node_id)?;
        entry.control.borrow().set_playing(playing);
        Some(entry.stream.clone())
    }

    /// Unregisters and drops a client-owned stream (removing its listener first).
    pub(crate) fn remove_stream(&mut self, node_id: NodeId) -> bool {
        self.listeners.streams.remove(&node_id);
        self.proxies.streams.remove(&node_id).is_some()
    }

    /// Handles a `registry::global` event, logging any proxy binding error.
    ///
    /// Returns [`GraphSyncStatus::SyncNeeded`] when a proxy was bound and its
    /// listener registered.
    pub(crate) fn on_global_added(
        &mut self,
        registry: &Registry,
        obj: &GlobalObject<&DictRef>,
    ) -> GraphSyncStatus {
        match self.try_on_global_added(registry, obj) {
            Ok(status) => status,
            Err(err) => {
                error!(
                    "failed to handle PipeWire global {} ({:?}): {err}",
                    obj.id, obj.type_
                );
                GraphSyncStatus::Settled
            }
        }
    }

    /// Fallible variant of [`Self::on_global_added`].
    pub(crate) fn try_on_global_added(
        &mut self,
        registry: &Registry,
        obj: &GlobalObject<&DictRef>,
    ) -> Result<GraphSyncStatus, pipewire::Error> {
        self.global_objects.insert(obj.id, obj.to_owned());

        match obj.type_ {
            ObjectType::Node => self.bind_node(registry, obj),
            ObjectType::Port => self.bind_port(registry, obj),
            ObjectType::Link => self.bind_link(registry, obj),
            ObjectType::Metadata => self.bind_metadata(registry, obj),
            _ => Ok(GraphSyncStatus::Settled),
        }
    }

    fn bind_node(
        &mut self,
        registry: &Registry,
        obj: &GlobalObject<&DictRef>,
    ) -> Result<GraphSyncStatus, pipewire::Error> {
        let id = NodeId(obj.id);
        let proxy: Node = registry.bind(obj)?;

        if let Some(props) = obj.props {
            let node = NodeModel::from_props(id, props);
            self.models.borrow_mut().nodes.insert(id, node);
        }

        let models = Rc::clone(&self.models);
        let listener = proxy
            .add_listener_local()
            .info(move |info| {
                if info.change_mask().contains(NodeChangeMask::PROPS)
                    && let Some(props) = info.props()
                {
                    let node = NodeModel::from_props(NodeId(info.id()), props);
                    models.borrow_mut().nodes.insert(node.id, node);
                }
            })
            .register();

        self.listeners.nodes.remove(&id);
        self.proxies.nodes.insert(id, proxy);
        self.listeners.nodes.insert(id, listener);

        Ok(GraphSyncStatus::SyncNeeded)
    }

    fn bind_port(
        &mut self,
        registry: &Registry,
        obj: &GlobalObject<&DictRef>,
    ) -> Result<GraphSyncStatus, pipewire::Error> {
        let id = PortId(obj.id);
        let proxy: Port = registry.bind(obj)?;

        if let Some(props) = obj.props
            && let Some(port) = PortModel::from_global_props(id, props)
        {
            self.models.borrow_mut().ports.insert(id, port);
        }

        let models = Rc::clone(&self.models);
        let listener = proxy
            .add_listener_local()
            .info(move |info| {
                let port_id = PortId(info.id());
                let Ok(direction) = Direction::try_from(info.direction()) else {
                    return;
                };

                let mut models = models.borrow_mut();
                if info.change_mask().contains(PortChangeMask::PROPS)
                    && let Some(props) = info.props()
                {
                    let existing_node_id = models.ports.get(&port_id).map(|p| p.node_id);
                    if let Some(port) =
                        PortModel::from_info_props(port_id, direction, props, existing_node_id)
                    {
                        models.ports.insert(port_id, port);
                    }
                } else if let Some(port) = models.ports.get_mut(&port_id) {
                    port.direction = direction;
                }
            })
            .register();

        self.listeners.ports.remove(&id);
        self.proxies.ports.insert(id, proxy);
        self.listeners.ports.insert(id, listener);

        Ok(GraphSyncStatus::SyncNeeded)
    }

    fn bind_link(
        &mut self,
        registry: &Registry,
        obj: &GlobalObject<&DictRef>,
    ) -> Result<GraphSyncStatus, pipewire::Error> {
        let id = LinkId(obj.id);
        let proxy: Link = registry.bind(obj)?;

        if let Some(props) = obj.props
            && let Some(link) = LinkModel::from_props(id, props)
        {
            self.models.borrow_mut().links.insert(id, link);
        }

        let models = Rc::clone(&self.models);
        let listener = proxy
            .add_listener_local()
            .info(move |info| {
                let link = LinkModel::from_info(info);
                models.borrow_mut().links.insert(link.id, link);
            })
            .register();

        self.listeners.links.remove(&id);
        self.proxies.links.insert(id, proxy);
        self.listeners.links.insert(id, listener);

        Ok(GraphSyncStatus::SyncNeeded)
    }

    fn bind_metadata(
        &mut self,
        registry: &Registry,
        obj: &GlobalObject<&DictRef>,
    ) -> Result<GraphSyncStatus, pipewire::Error> {
        let is_default = obj.props.and_then(|p| p.get("metadata.name")) == Some("default");
        if !is_default {
            return Ok(GraphSyncStatus::Settled);
        }

        let proxy: Metadata = registry.bind(obj)?;

        self.listeners.default_meta = None;
        self.proxies.default_meta = None;
        self.models.borrow_mut().default_meta = Some(DefaultMetadataModel::default());

        let models = Rc::clone(&self.models);
        let listener = proxy
            .add_listener_local()
            .property(move |subject, key, _type, value| {
                if subject != PW_ID_CORE {
                    return 0;
                }

                let mut models = models.borrow_mut();
                let meta = models
                    .default_meta
                    .get_or_insert_with(DefaultMetadataModel::default);

                match key {
                    // Per PipeWire metadata protocol, `key == None` clears all
                    // properties for `subject`.
                    None => *meta = DefaultMetadataModel::default(),
                    // `value == None` removes `key`, yielding `entry_name == None`.
                    Some(key) => {
                        let entry_name = value.and_then(parse_named_entry);
                        match key {
                            "default.audio.sink" => meta.default_audio_sink = entry_name,
                            "default.audio.source" => meta.default_audio_source = entry_name,
                            "default.configured.audio.sink" => {
                                meta.default_configured_audio_sink = entry_name;
                            }
                            "default.configured.audio.source" => {
                                meta.default_configured_audio_source = entry_name;
                            }
                            _ => {}
                        }
                    }
                }

                0
            })
            .register();

        self.default_meta_id = Some(obj.id);
        self.proxies.default_meta = Some(proxy);
        self.listeners.default_meta = Some(listener);

        Ok(GraphSyncStatus::SyncNeeded)
    }

    pub(crate) fn on_global_removed(&mut self, id: u32) {
        let removed = self.global_objects.remove(&id);

        match removed.as_ref().map(|g| &g.type_) {
            Some(ObjectType::Node) => self.remove_node(NodeId(id)),
            Some(ObjectType::Port) => self.remove_port(PortId(id)),
            Some(ObjectType::Link) => self.remove_link(LinkId(id)),
            Some(ObjectType::Metadata) => {
                if self.default_meta_id == Some(id) {
                    self.clear_default_meta();
                }
            }
            Some(_) => {}
            None => {
                self.remove_node(NodeId(id));
                self.remove_port(PortId(id));
                self.remove_link(LinkId(id));
                if self.default_meta_id == Some(id) {
                    self.clear_default_meta();
                }
            }
        }
    }

    fn remove_node(&mut self, id: NodeId) {
        self.listeners.nodes.remove(&id);
        self.proxies.nodes.remove(&id);
        if let Some(entry) = self.proxies.streams.get(&id) {
            entry.control.borrow_mut().on_node_removed();
        }
        self.listeners.streams.remove(&id);
        self.proxies.streams.remove(&id);
        self.models.borrow_mut().nodes.remove(&id);
    }

    fn remove_port(&mut self, id: PortId) {
        self.listeners.ports.remove(&id);
        self.proxies.ports.remove(&id);
        self.models.borrow_mut().ports.remove(&id);
    }

    fn remove_link(&mut self, id: LinkId) {
        self.listeners.links.remove(&id);
        self.proxies.links.remove(&id);
        self.proxies.owned_links.remove(&id);
        self.models.borrow_mut().links.remove(&id);
    }

    fn clear_default_meta(&mut self) {
        self.listeners.default_meta = None;
        self.proxies.default_meta = None;
        self.default_meta_id = None;
        self.models.borrow_mut().default_meta = None;
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Models {
    pub nodes: HashMap<NodeId, NodeModel>,
    pub ports: HashMap<PortId, PortModel>,
    pub links: HashMap<LinkId, LinkModel>,
    pub default_meta: Option<DefaultMetadataModel>,
}

impl Models {
    pub fn node(&self, id: NodeId) -> Option<&NodeModel> {
        self.nodes.get(&id)
    }

    pub fn port(&self, id: PortId) -> Option<&PortModel> {
        self.ports.get(&id)
    }

    pub fn link(&self, id: LinkId) -> Option<&LinkModel> {
        self.links.get(&id)
    }

    pub fn filter_nodes_by_name<'a>(&'a self, name: &str) -> Vec<&'a NodeModel> {
        self.nodes
            .values()
            .filter(|n| n.name == name || n.description.as_deref() == Some(name))
            .collect()
    }

    pub fn filter_nodes_by_app<'a>(&'a self, app: &str) -> Vec<&'a NodeModel> {
        self.nodes
            .values()
            .filter(|n| n.app_name.as_deref() == Some(app))
            .collect()
    }

    pub fn ports_for_node(&self, node_id: NodeId, dir: Direction) -> Vec<&PortModel> {
        self.ports
            .values()
            .filter(|p| p.node_id == node_id && p.direction == dir)
            .collect()
    }

    pub fn downstream_links(&self, source: NodeId) -> Vec<&LinkModel> {
        self.links
            .values()
            .filter(|l| l.output_node == source)
            .collect()
    }

    pub fn upstream_links(&self, target: NodeId) -> Vec<&LinkModel> {
        self.links
            .values()
            .filter(|l| l.input_node == target)
            .collect()
    }

    pub fn links_between(&self, source: NodeId, target: NodeId) -> Vec<&LinkModel> {
        self.links
            .values()
            .filter(|l| l.output_node == source && l.input_node == target)
            .collect()
    }

    /// Pairs audio output ports of `src` with audio input ports of `dst` 1-to-1
    /// by matching channel name first, falling back to positional pairing if no
    /// channel names match. Non-audio (e.g. MIDI/control/video) ports are ignored.
    pub fn match_ports(&self, src: NodeId, dst: NodeId) -> Vec<(PortId, PortId)> {
        let mut out_ports: Vec<&PortModel> = self
            .ports
            .values()
            .filter(|p| p.node_id == src && p.direction == Direction::Out && p.is_audio())
            .collect();
        let mut in_ports: Vec<&PortModel> = self
            .ports
            .values()
            .filter(|p| p.node_id == dst && p.direction == Direction::In && p.is_audio())
            .collect();
        out_ports.sort_by_key(|p| p.id);
        in_ports.sort_by_key(|p| p.id);

        let mut used_in = vec![false; in_ports.len()];
        let mut matches = Vec::new();
        for out in &out_ports {
            let Some(out_ch) = out.channel.as_deref() else {
                continue;
            };
            if let Some((idx, matching_in)) = in_ports
                .iter()
                .enumerate()
                .find(|(idx, inp)| !used_in[*idx] && inp.channel.as_deref() == Some(out_ch))
            {
                used_in[idx] = true;
                matches.push((out.id, matching_in.id));
            }
        }

        if matches.is_empty() {
            for (out, inp) in out_ports.iter().zip(in_ports.iter()) {
                matches.push((out.id, inp.id));
            }
        }

        matches
    }

    /// Like [`Self::match_ports`], but excludes port pairs that already have an
    /// active link between `src` and `dst`, making node linking idempotent.
    pub fn missing_port_pairs(&self, src: NodeId, dst: NodeId) -> Vec<(PortId, PortId)> {
        let existing: HashSet<_> = self
            .links_between(src, dst)
            .into_iter()
            .map(|l| (l.output_port, l.input_port))
            .collect();
        self.match_ports(src, dst)
            .into_iter()
            .filter(|pair| !existing.contains(pair))
            .collect()
    }

    /// Resolves the active default audio source from PipeWire metadata,
    /// preferring `default.audio.source` over persisted `default.configured.audio.source`
    /// and verifying that the referenced node currently exists in the graph.
    pub fn effective_default_audio_source(&self) -> Option<&NodeModel> {
        let meta = self.default_meta.as_ref()?;
        self.resolve_default_node(
            [
                meta.default_audio_source.as_deref(),
                meta.default_configured_audio_source.as_deref(),
            ],
            |n| n.is_audio_source() || n.media_class.is_none(),
        )
    }

    /// Resolves the active default audio sink from PipeWire metadata,
    /// preferring `default.audio.sink` over persisted `default.configured.audio.sink`
    /// and verifying that the referenced node currently exists in the graph.
    pub fn effective_default_audio_sink(&self) -> Option<&NodeModel> {
        let meta = self.default_meta.as_ref()?;
        self.resolve_default_node(
            [
                meta.default_audio_sink.as_deref(),
                meta.default_configured_audio_sink.as_deref(),
            ],
            |n| n.is_audio_sink() || n.media_class.is_none(),
        )
    }

    fn resolve_default_node(
        &self,
        candidates: [Option<&str>; 2],
        role_matcher: impl Fn(&NodeModel) -> bool,
    ) -> Option<&NodeModel> {
        candidates.into_iter().flatten().find_map(|name| {
            self.filter_nodes_by_name(name)
                .into_iter()
                .find(|n| role_matcher(n))
        })
    }
}

struct StreamEntry {
    stream: StreamRc,
    control: Rc<RefCell<StreamControl>>,
}

#[derive(Default)]
struct Proxies {
    nodes: HashMap<NodeId, Node>,
    ports: HashMap<PortId, Port>,
    links: HashMap<LinkId, Link>,
    owned_links: HashMap<LinkId, Link>,
    default_meta: Option<Metadata>,
    streams: HashMap<NodeId, StreamEntry>,
}

#[derive(Default)]
struct Listeners {
    nodes: HashMap<NodeId, NodeListener>,
    ports: HashMap<PortId, PortListener>,
    links: HashMap<LinkId, LinkListener>,
    default_meta: Option<MetadataListener>,
    streams: HashMap<NodeId, StreamListener<()>>,
}

macro_rules! id_type {
    ($type:ident) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $type(pub u32);

        impl Display for $type {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

id_type!(NodeId);
id_type!(PortId);
id_type!(LinkId);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeModel {
    pub id: NodeId,
    pub name: String,
    pub description: Option<String>,
    pub media_class: Option<MediaClass>,
    pub app_name: Option<String>,
    pub pid: Option<u32>,
}

impl NodeModel {
    fn from_props(id: NodeId, props: &DictRef) -> Self {
        Self {
            id,
            name: props.get(*keys::NODE_NAME).unwrap_or_default().to_owned(),
            description: props.get(*keys::NODE_DESCRIPTION).map(str::to_owned),
            media_class: props.get(*keys::MEDIA_CLASS).map(MediaClass::from),
            app_name: props.get(*keys::APP_NAME).map(str::to_owned),
            pid: props
                .get(*keys::APP_PROCESS_ID)
                .and_then(|pid| pid.parse().ok()),
        }
    }

    pub fn is_audio_source(&self) -> bool {
        matches!(
            self.media_class,
            Some(MediaClass::AudioSource | MediaClass::AudioSourceVirtual)
        )
    }

    pub fn is_audio_sink(&self) -> bool {
        matches!(
            self.media_class,
            Some(MediaClass::AudioSink | MediaClass::AudioSinkVirtual)
        )
    }

    pub fn is_stream_input(&self) -> bool {
        matches!(self.media_class, Some(MediaClass::StreamInput))
    }

    pub fn is_stream_output(&self) -> bool {
        matches!(self.media_class, Some(MediaClass::StreamOutput))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortModel {
    pub id: PortId,
    pub node_id: NodeId,
    pub direction: Direction,
    pub channel: Option<String>,
    pub format_dsp: Option<String>,
    pub is_monitor: bool,
    pub is_control: bool,
}

impl PortModel {
    pub fn is_audio(&self) -> bool {
        !self.is_control
            && (self.channel.is_some()
                || self
                    .format_dsp
                    .as_deref()
                    .is_some_and(|fmt| fmt.contains("audio")))
    }

    fn from_global_props(id: PortId, props: &DictRef) -> Option<Self> {
        let direction = props
            .get(*keys::PORT_DIRECTION)
            .and_then(|d| Direction::from_str(d).ok())?;
        Self::from_info_props(id, direction, props, None)
    }

    fn from_info_props(
        id: PortId,
        direction: Direction,
        props: &DictRef,
        fallback_node_id: Option<NodeId>,
    ) -> Option<Self> {
        let node_id = props
            .get(*keys::NODE_ID)
            .and_then(|v| v.parse().ok())
            .map(NodeId)
            .or(fallback_node_id)?;

        Some(Self {
            id,
            node_id,
            direction,
            channel: props.get(*keys::AUDIO_CHANNEL).map(str::to_owned),
            format_dsp: props.get(*keys::FORMAT_DSP).map(str::to_owned),
            is_monitor: props.get(*keys::PORT_MONITOR) == Some("true"),
            is_control: props.get(*keys::PORT_CONTROL) == Some("true"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkModel {
    pub id: LinkId,
    pub output_node: NodeId,
    pub output_port: PortId,
    pub input_node: NodeId,
    pub input_port: PortId,
}

impl LinkModel {
    fn from_props(id: LinkId, props: &DictRef) -> Option<Self> {
        let output_node = props
            .get(*keys::LINK_OUTPUT_NODE)
            .and_then(|v| v.parse().ok())
            .map(NodeId)?;
        let output_port = props
            .get(*keys::LINK_OUTPUT_PORT)
            .and_then(|v| v.parse().ok())
            .map(PortId)?;
        let input_node = props
            .get(*keys::LINK_INPUT_NODE)
            .and_then(|v| v.parse().ok())
            .map(NodeId)?;
        let input_port = props
            .get(*keys::LINK_INPUT_PORT)
            .and_then(|v| v.parse().ok())
            .map(PortId)?;

        Some(Self {
            id,
            output_node,
            output_port,
            input_node,
            input_port,
        })
    }

    fn from_info(info: &LinkInfoRef) -> Self {
        Self {
            id: LinkId(info.id()),
            output_node: NodeId(info.output_node_id()),
            output_port: PortId(info.output_port_id()),
            input_node: NodeId(info.input_node_id()),
            input_port: PortId(info.input_port_id()),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DefaultMetadataModel {
    pub default_audio_sink: Option<String>,
    pub default_audio_source: Option<String>,
    pub default_configured_audio_sink: Option<String>,
    pub default_configured_audio_source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaClass {
    AudioSource,
    AudioSourceVirtual,
    AudioSink,
    AudioSinkVirtual,
    StreamInput,
    StreamOutput,
    Other(String),
}

impl<S: AsRef<str>> From<S> for MediaClass {
    fn from(s: S) -> Self {
        match s.as_ref() {
            "Audio/Source" => Self::AudioSource,
            "Audio/Source/Virtual" => Self::AudioSourceVirtual,
            "Audio/Sink" => Self::AudioSink,
            "Audio/Sink/Virtual" => Self::AudioSinkVirtual,
            "Stream/Input/Audio" => Self::StreamInput,
            "Stream/Output/Audio" => Self::StreamOutput,
            other => Self::Other(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    In,
    Out,
}

impl FromStr for Direction {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "in" => Ok(Self::In),
            "out" => Ok(Self::Out),
            _ => Err(()),
        }
    }
}

impl TryFrom<SpaDirection> for Direction {
    type Error = ();

    fn try_from(dir: SpaDirection) -> Result<Self, Self::Error> {
        match dir {
            SpaDirection::Input => Ok(Self::In),
            SpaDirection::Output => Ok(Self::Out),
            _ => Err(()),
        }
    }
}

#[derive(Deserialize)]
struct NamedMetadataEntry {
    name: String,
}

/// Extracts the `"name"` string field from a PipeWire default-metadata JSON
/// object (e.g. `{"name": "alsa_output.pci-0000_00_1f.3.analog-stereo"}`).
fn parse_named_entry(object: &str) -> Option<String> {
    serde_json::from_str::<NamedMetadataEntry>(object)
        .ok()
        .map(|entry| entry.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_display_formats_inner_u32() {
        assert_eq!(NodeId(42).to_string(), "42");
        assert_eq!(PortId(7).to_string(), "7");
        assert_eq!(LinkId(99).to_string(), "99");
    }

    #[test]
    fn parse_named_entry_handles_standard_and_edge_cases() {
        assert_eq!(
            parse_named_entry(r#"{"name":"alsa_output.pci-0000_00_1f.3.analog-stereo"}"#),
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo".into())
        );
        assert_eq!(
            parse_named_entry("{\n  \"name\": \"bluez_output.AA:BB:CC:DD:EE:FF.1\"\n}"),
            Some("bluez_output.AA:BB:CC:DD:EE:FF.1".into())
        );
        assert_eq!(
            parse_named_entry(r#"{"id": 12, "name": "mic \"usb\""}"#),
            Some("mic \"usb\"".into())
        );
        assert_eq!(parse_named_entry(r#"{"other": "val"}"#), None);
        assert_eq!(parse_named_entry("{}"), None);
        assert_eq!(parse_named_entry(""), None);
    }

    #[test]
    fn direction_conversions() {
        assert_eq!(Direction::from_str("in"), Ok(Direction::In));
        assert_eq!(Direction::from_str("out"), Ok(Direction::Out));
        assert_eq!(Direction::from_str("control"), Err(()));
        assert_eq!(Direction::try_from(SpaDirection::Input), Ok(Direction::In));
        assert_eq!(
            Direction::try_from(SpaDirection::Output),
            Ok(Direction::Out)
        );
    }

    fn audio_port(id: u32, node_id: u32, direction: Direction, channel: Option<&str>) -> PortModel {
        PortModel {
            id: PortId(id),
            node_id: NodeId(node_id),
            direction,
            channel: channel.map(str::to_owned),
            format_dsp: Some("32 bit float mono audio".into()),
            is_monitor: false,
            is_control: false,
        }
    }

    #[test]
    fn models_match_ports_by_channel_and_fallback() {
        let mut models = Models::default();
        models
            .ports
            .insert(PortId(10), audio_port(10, 1, Direction::Out, Some("FL")));
        models
            .ports
            .insert(PortId(11), audio_port(11, 1, Direction::Out, Some("FR")));
        models
            .ports
            .insert(PortId(20), audio_port(20, 2, Direction::In, Some("FR")));
        models
            .ports
            .insert(PortId(21), audio_port(21, 2, Direction::In, Some("FL")));

        assert_eq!(
            models.match_ports(NodeId(1), NodeId(2)),
            vec![(PortId(10), PortId(21)), (PortId(11), PortId(20))]
        );
    }

    #[test]
    fn models_match_ports_pairs_duplicate_channels_one_to_one_and_skips_midi() {
        let mut models = Models::default();
        models
            .ports
            .insert(PortId(10), audio_port(10, 1, Direction::Out, Some("MONO")));
        models
            .ports
            .insert(PortId(11), audio_port(11, 1, Direction::Out, Some("MONO")));
        // Non-audio MIDI port on src must be ignored.
        models.ports.insert(
            PortId(12),
            PortModel {
                id: PortId(12),
                node_id: NodeId(1),
                direction: Direction::Out,
                channel: None,
                format_dsp: Some("8 bit raw midi".into()),
                is_monitor: false,
                is_control: false,
            },
        );
        models
            .ports
            .insert(PortId(20), audio_port(20, 2, Direction::In, Some("MONO")));
        models
            .ports
            .insert(PortId(21), audio_port(21, 2, Direction::In, Some("MONO")));
        // Control port on dst must be ignored.
        models.ports.insert(
            PortId(22),
            PortModel {
                id: PortId(22),
                node_id: NodeId(2),
                direction: Direction::In,
                channel: Some("MONO".into()),
                format_dsp: None,
                is_monitor: false,
                is_control: true,
            },
        );

        assert_eq!(
            models.match_ports(NodeId(1), NodeId(2)),
            vec![(PortId(10), PortId(20)), (PortId(11), PortId(21))]
        );
    }

    #[test]
    fn port_model_is_audio_classification() {
        assert!(audio_port(1, 1, Direction::Out, Some("FL")).is_audio());
        assert!(audio_port(2, 1, Direction::Out, None).is_audio());

        let midi = PortModel {
            id: PortId(3),
            node_id: NodeId(1),
            direction: Direction::Out,
            channel: None,
            format_dsp: Some("8 bit raw midi".into()),
            is_monitor: false,
            is_control: false,
        };
        assert!(!midi.is_audio());

        let control = PortModel {
            id: PortId(4),
            node_id: NodeId(1),
            direction: Direction::In,
            channel: Some("MONO".into()),
            format_dsp: Some("32 bit float mono audio".into()),
            is_monitor: false,
            is_control: true,
        };
        assert!(!control.is_audio());
    }

    #[test]
    fn missing_port_pairs_excludes_existing_links() {
        let mut models = Models::default();
        models
            .ports
            .insert(PortId(10), audio_port(10, 1, Direction::Out, Some("FL")));
        models
            .ports
            .insert(PortId(11), audio_port(11, 1, Direction::Out, Some("FR")));
        models
            .ports
            .insert(PortId(20), audio_port(20, 2, Direction::In, Some("FL")));
        models
            .ports
            .insert(PortId(21), audio_port(21, 2, Direction::In, Some("FR")));
        models.links.insert(
            LinkId(100),
            LinkModel {
                id: LinkId(100),
                output_node: NodeId(1),
                output_port: PortId(10),
                input_node: NodeId(2),
                input_port: PortId(20),
            },
        );

        assert_eq!(
            models.missing_port_pairs(NodeId(1), NodeId(2)),
            vec![(PortId(11), PortId(21))]
        );
    }

    #[test]
    fn effective_default_prefers_active_and_verifies_existence() {
        let mut models = Models::default();
        models.nodes.insert(
            NodeId(1),
            NodeModel {
                id: NodeId(1),
                name: "active-mic".into(),
                description: None,
                media_class: Some(MediaClass::AudioSource),
                app_name: None,
                pid: None,
            },
        );
        models.default_meta = Some(DefaultMetadataModel {
            default_audio_source: Some("active-mic".into()),
            default_configured_audio_source: Some("unplugged-mic".into()),
            ..Default::default()
        });
        assert_eq!(
            models.effective_default_audio_source().map(|n| n.id),
            Some(NodeId(1))
        );

        // Falls back to configured source when active default is absent/stale.
        models.default_meta = Some(DefaultMetadataModel {
            default_audio_source: Some("gone-mic".into()),
            default_configured_audio_source: Some("active-mic".into()),
            ..Default::default()
        });
        assert_eq!(
            models.effective_default_audio_source().map(|n| n.id),
            Some(NodeId(1))
        );
    }
}
