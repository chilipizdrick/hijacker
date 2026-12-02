use std::{collections::HashMap, fmt::Display, str::FromStr};

use log::error;
use pipewire::{
    link::{Link, LinkListener},
    metadata::{Metadata, MetadataListener},
    node::{Node, NodeListener},
    port::{Port, PortListener},
    properties::PropertiesBox,
    registry::{GlobalObject, Registry},
    spa::utils::dict::DictRef,
    stream::{StreamListener, StreamRc},
    types::ObjectType,
};

#[derive(Default)]
struct Graph {
    global_objects: HashMap<u32, GlobalObject<PropertiesBox>>,
    models: Models,
    proxies: Proxies,
    listeners: Listeners,
}

impl Graph {
    fn new() -> Self {
        Self::default()
    }

    fn on_global_added(&mut self, registry: &Registry, id: u32, obj: &GlobalObject<&DictRef>) {
        if let Err(err) = self.on_global_added_fallible(registry, id, obj) {
            error!("{err}")
        }
    }

    fn on_global_added_fallible(
        &mut self,
        registry: &Registry,
        id: u32,
        obj: &GlobalObject<&DictRef>,
    ) -> anyhow::Result<()> {
        match obj.type_ {
            ObjectType::Node => {
                let id = NodeId(id);
                let proxy: Node = registry.bind(obj)?;
                let listener = proxy.add_listener_local().register();
                self.proxies.nodes.insert(id, proxy);
                self.listeners.nodes.insert(id, listener);
            }
            // ObjectType::Port
            // ObjectType::Link
            // ObjectType::Metadata
            _ => {}
        }
        Ok(())
    }

    fn on_global_removed(&mut self, registry: &Registry, id: u32) {
        self.models.nodes.remove(&NodeId(id));
        self.models.ports.remove(&PortId(id));
        self.models.links.remove(&LinkId(id));
    }
}

#[derive(Debug, Default, Clone)]
struct Models {
    nodes: HashMap<NodeId, NodeModel>,
    ports: HashMap<PortId, PortModel>,
    links: HashMap<LinkId, LinkModel>,
    default_meta: Option<DefaultMetadataModel>,
}

#[derive(Default)]
struct Proxies {
    nodes: HashMap<NodeId, Node>,
    ports: HashMap<PortId, Port>,
    links: HashMap<LinkId, Link>,
    default_meta: Option<Metadata>,
    streams: HashMap<NodeId, StreamRc>,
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
                write!(f, "{}", self)
            }
        }
    };
}

id_type!(NodeId);
id_type!(PortId);
id_type!(LinkId);

#[derive(Debug, Clone)]
pub struct NodeModel {
    pub id: NodeId,
    pub name: String,
    pub description: Option<String>,
    pub media_class: Option<MediaClass>,
    pub app_name: Option<String>,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct PortModel {
    pub id: PortId,
    pub node_id: NodeId,
    pub direction: Direction,
    pub channel: String,
}

#[derive(Debug, Clone)]
pub struct LinkModel {
    pub id: LinkId,
    pub output_node: NodeId,
    pub output_port: PortId,
    pub input_node: NodeId,
    pub input_port: PortId,
}

#[derive(Debug, Default, Clone)]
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
