//! What the PipeWire registry says, kept by the control thread and read by any thread: the audio
//! nodes and their ports, the cards they belong to, the clock settings and the default devices.
//! Turned into [`DeviceInfo`]s here, without touching PipeWire, so it is tested on its own.

use std::collections::BTreeMap;

use zonus_io_api::{BackendKind, BufferSizes, ChannelInfo, DeviceId, DeviceInfo};

/// The device that follows the system's default sink and source.
pub(crate) const DEFAULT: &str = "default";
const CARD: &str = "card:";
const NODE: &str = "node:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Sink,
    Source,
    /// Both: a pro-audio node with ports either way.
    Duplex,
}

impl Class {
    pub fn parse(media_class: &str) -> Option<Self> {
        match media_class {
            "Audio/Sink" => Some(Class::Sink),
            "Audio/Source" | "Audio/Source/Virtual" => Some(Class::Source),
            "Audio/Duplex" => Some(Class::Duplex),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Node {
    pub name: String,
    pub description: String,
    pub class: Class,
    /// The card (`device.id`) it belongs to; a virtual sink belongs to none.
    pub card: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Port {
    pub node: u32,
    /// An input port: audio goes into the node (a sink's playback port, our filter's input).
    pub input: bool,
    pub name: String,
    /// `audio.channel`: FL, FR, AUX0 …
    pub channel: Option<String>,
    /// `port.id`: its place on the node.
    pub index: u32,
    /// `port.monitor`: on a sink, its monitor, which is not a capture channel; on a duplex node
    /// (a null sink made `Audio/Duplex`) its capture ports carry it too, and are its inputs.
    pub monitor: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Card {
    pub name: String,
    pub description: String,
}

/// The graph clock's settings (the `settings` metadata), with PipeWire's own defaults.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Settings {
    pub rate: u32,
    pub allowed_rates: Vec<u32>,
    pub force_rate: u32,
    pub quantum: u32,
    pub min_quantum: u32,
    pub max_quantum: u32,
    pub force_quantum: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            rate: 48_000,
            allowed_rates: Vec::new(),
            force_rate: 0,
            quantum: 1024,
            min_quantum: 32,
            max_quantum: 2048,
            force_quantum: 0,
        }
    }
}

impl Settings {
    /// One `settings` metadata entry; false when the key is not one of the clock's.
    pub fn set(&mut self, key: &str, value: Option<&str>) -> bool {
        let n = || {
            value
                .and_then(|v| v.trim().parse::<u32>().ok())
                .unwrap_or(0)
        };
        match key {
            "clock.rate" => self.rate = n().max(1),
            "clock.allowed-rates" => {
                self.allowed_rates = value
                    .unwrap_or_default()
                    .split(|c: char| !c.is_ascii_digit())
                    .filter_map(|s| s.parse().ok())
                    .collect()
            }
            "clock.force-rate" => self.force_rate = n(),
            "clock.quantum" => self.quantum = n().max(1),
            "clock.min-quantum" => self.min_quantum = n().max(1),
            "clock.max-quantum" => self.max_quantum = n().max(1),
            "clock.force-quantum" => self.force_quantum = n(),
            _ => return false,
        }
        true
    }

    /// The rates a stream may ask for: the forced one, else the allowed ones (the graph switches
    /// between them while nothing else runs at another), else the graph's.
    pub fn rates(&self) -> Vec<u32> {
        let mut r = if self.force_rate > 0 {
            vec![self.force_rate]
        } else if self.allowed_rates.is_empty() {
            vec![self.rate]
        } else {
            self.allowed_rates.clone()
        };
        r.sort_unstable();
        r.dedup();
        r
    }

    /// The quantum the graph runs at now (the forced one wins).
    pub fn current_quantum(&self) -> u32 {
        if self.force_quantum > 0 {
            self.force_quantum
        } else {
            self.quantum
        }
    }
}

/// The name in a `default` metadata value: `{"name":"alsa_output.pci-0000_00_1b.0.analog-stereo"}`.
pub(crate) fn default_name(value: &str) -> Option<String> {
    let rest = &value[value.find("\"name\"")? + 6..];
    let rest = &rest[rest.find('"')? + 1..];
    Some(rest[..rest.find('"')?].to_string())
}

/// A device: the nodes whose ports are its inputs and outputs.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Device {
    pub id: DeviceId,
    pub name: String,
    /// Nodes whose input ports are the outputs.
    pub sinks: Vec<u32>,
    /// Nodes whose output ports are the inputs.
    pub sources: Vec<u32>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Graph {
    pub nodes: BTreeMap<u32, Node>,
    pub ports: BTreeMap<u32, Port>,
    pub cards: BTreeMap<u32, Card>,
    pub settings: Settings,
    pub default_sink: Option<String>,
    pub default_source: Option<String>,
}

impl Graph {
    fn node_named(&self, name: Option<&str>) -> Option<u32> {
        let name = name?;
        self.nodes
            .iter()
            .find(|(_, n)| n.name == name)
            .map(|(id, _)| *id)
    }

    fn plays(&self, node: u32) -> bool {
        matches!(self.nodes[&node].class, Class::Sink | Class::Duplex)
    }

    fn records(&self, node: u32) -> bool {
        matches!(self.nodes[&node].class, Class::Source | Class::Duplex)
    }

    /// The default device, then each card with audio nodes, then nodes of no card (virtual sinks,
    /// a filter chain's), each in the registry's order.
    pub fn devices(&self) -> Vec<Device> {
        let mut out = Vec::new();
        let sink = self.node_named(self.default_sink.as_deref());
        let source = self.node_named(self.default_source.as_deref());
        if sink.is_some() || source.is_some() {
            // Named for good: the app finds a saved device by its name, and which card the
            // default is changes under it.
            out.push(Device {
                id: DeviceId(DEFAULT.into()),
                name: "Default".into(),
                sinks: sink.into_iter().collect(),
                sources: source.into_iter().collect(),
            });
        }
        for (card_id, card) in &self.cards {
            let nodes: Vec<u32> = self
                .nodes
                .iter()
                .filter(|(_, n)| n.card == Some(*card_id))
                .map(|(id, _)| *id)
                .collect();
            if nodes.is_empty() {
                continue;
            }
            out.push(Device {
                id: DeviceId(format!("{CARD}{}", card.name)),
                name: card.description.clone(),
                sinks: nodes.iter().copied().filter(|n| self.plays(*n)).collect(),
                sources: nodes.iter().copied().filter(|n| self.records(*n)).collect(),
            });
        }
        for (id, node) in &self.nodes {
            if node.card.is_some_and(|c| self.cards.contains_key(&c)) {
                continue;
            }
            out.push(Device {
                id: DeviceId(format!("{NODE}{}", node.name)),
                name: node.description.clone(),
                sinks: self.plays(*id).then_some(*id).into_iter().collect(),
                sources: self.records(*id).then_some(*id).into_iter().collect(),
            });
        }
        out
    }

    pub fn device(&self, id: &DeviceId) -> Option<Device> {
        self.devices().into_iter().find(|d| d.id == *id)
    }

    /// A device's channel ports in order: its inputs (`capture`, the sources' output ports) or its
    /// outputs (the sinks' input ports), each node's by `port.id`, nodes in the device's order.
    pub fn channel_ports(&self, device: &Device, capture: bool) -> Vec<(u32, &Port)> {
        let nodes = if capture {
            &device.sources
        } else {
            &device.sinks
        };
        let mut out = Vec::new();
        for node in nodes {
            let mut ports: Vec<(u32, &Port)> = self
                .ports
                .iter()
                .filter(|(_, p)| {
                    p.node == *node
                        && p.input != capture
                        && !(p.monitor && self.nodes[node].class == Class::Sink)
                })
                .map(|(id, p)| (*id, p))
                .collect();
            ports.sort_by_key(|(_, p)| p.index);
            out.extend(ports);
        }
        out
    }

    /// A channel's name: its `audio.channel`, after its node's description where the device has
    /// more than one node that way ("HDMI 1 FL").
    fn channel_names(&self, device: &Device, capture: bool) -> Vec<ChannelInfo> {
        let several = if capture {
            device.sources.len()
        } else {
            device.sinks.len()
        } > 1;
        self.channel_ports(device, capture)
            .into_iter()
            .map(|(_, p)| {
                let ch = p.channel.clone().unwrap_or_else(|| p.name.clone());
                let name = if several {
                    format!("{} {ch}", self.nodes[&p.node].description)
                } else {
                    ch
                };
                ChannelInfo { name: Some(name) }
            })
            .collect()
    }

    /// What the app is offered: a device whose ports have not all arrived is left out.
    pub fn device_infos(&self) -> Vec<DeviceInfo> {
        let s = &self.settings;
        let rates = s.rates();
        let default_rate = if rates.contains(&s.rate) {
            s.rate
        } else {
            rates[0]
        };
        let (lo, hi) = (
            s.min_quantum.max(16),
            s.max_quantum.max(s.min_quantum.max(16)),
        );
        self.devices()
            .into_iter()
            .filter_map(|d| {
                let inputs = self.channel_names(&d, true);
                let outputs = self.channel_names(&d, false);
                if inputs.is_empty() && outputs.is_empty() {
                    return None;
                }
                let is_default = d.id.0 == DEFAULT;
                Some(DeviceInfo {
                    supports_duplex: !inputs.is_empty() && !outputs.is_empty(),
                    is_default_input: is_default && !inputs.is_empty(),
                    is_default_output: is_default && !outputs.is_empty(),
                    id: d.id,
                    name: d.name,
                    backend: BackendKind::PipeWire,
                    inputs,
                    outputs,
                    sample_rates: rates.clone(),
                    buffer_sizes: BufferSizes::Range { min: lo, max: hi },
                    default_sample_rate: default_rate,
                    default_buffer_frames: s.current_quantum().clamp(lo, hi),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(node: u32, input: bool, index: u32, ch: &str) -> Port {
        Port {
            node,
            input,
            name: format!("{}_{ch}", if input { "playback" } else { "capture" }),
            channel: Some(ch.into()),
            index,
            monitor: false,
        }
    }

    fn node(name: &str, class: Class, card: Option<u32>) -> Node {
        Node {
            name: name.into(),
            description: format!("{name} desc"),
            class,
            card,
        }
    }

    /// One card with an analog sink and source, a virtual sink of no card, the defaults on the card.
    fn graph() -> Graph {
        let mut g = Graph::default();
        g.cards.insert(
            40,
            Card {
                name: "alsa_card.pci".into(),
                description: "Built-in Audio".into(),
            },
        );
        g.nodes.insert(50, node("out", Class::Sink, Some(40)));
        g.nodes.insert(51, node("in", Class::Source, Some(40)));
        g.nodes.insert(60, node("fx", Class::Sink, None));
        // Out of order on purpose; a monitor port that is no capture channel.
        g.ports.insert(102, port(50, true, 1, "FR"));
        g.ports.insert(101, port(50, true, 0, "FL"));
        g.ports.insert(
            103,
            Port {
                monitor: true,
                ..port(50, false, 2, "FL")
            },
        );
        g.ports.insert(110, port(51, false, 0, "FL"));
        g.ports.insert(111, port(51, false, 1, "FR"));
        g.ports.insert(120, port(60, true, 0, "MONO"));
        g.default_sink = Some("out".into());
        g.default_source = Some("in".into());
        g
    }

    #[test]
    fn the_default_comes_first_then_cards_then_nodes_of_no_card() {
        let infos = graph().device_infos();
        let ids: Vec<&str> = infos.iter().map(|d| d.id.0.as_str()).collect();
        assert_eq!(ids, ["default", "card:alsa_card.pci", "node:fx"]);
        assert!(infos[0].is_default_input && infos[0].is_default_output);
        assert!(!infos[1].is_default_output);
        let names = |c: &[ChannelInfo]| {
            c.iter()
                .map(|c| c.name.clone().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&infos[1].outputs),
            ["FL", "FR"],
            "by port.id, no monitor"
        );
        assert_eq!(names(&infos[1].inputs), ["FL", "FR"]);
        assert!(infos[1].supports_duplex && !infos[2].supports_duplex);
        assert_eq!(
            infos[0].name, "Default",
            "a name that stays when the default moves"
        );
    }

    #[test]
    fn a_duplex_nodes_capture_ports_are_its_inputs_though_marked_monitor() {
        let mut g = graph();
        g.nodes.insert(70, node("loop", Class::Duplex, None));
        g.ports.insert(130, port(70, true, 0, "FL"));
        g.ports.insert(
            131,
            Port {
                monitor: true,
                ..port(70, false, 1, "FL")
            },
        );
        let d = g
            .device_infos()
            .into_iter()
            .find(|d| d.id.0 == "node:loop")
            .unwrap();
        assert_eq!((d.inputs.len(), d.outputs.len()), (1, 1));
        assert!(d.supports_duplex);
    }

    #[test]
    fn a_device_whose_ports_have_not_arrived_is_left_out() {
        let mut g = graph();
        g.ports.retain(|_, p| p.node != 60);
        assert!(g.device_infos().iter().all(|d| d.id.0 != "node:fx"));
    }

    #[test]
    fn the_clock_settings_give_the_rates_and_sizes() {
        let mut g = graph();
        for (k, v) in [
            ("clock.rate", "48000"),
            ("clock.allowed-rates", "[ 44100 48000 96000 ]"),
            ("clock.min-quantum", "32"),
            ("clock.max-quantum", "2048"),
            ("clock.force-quantum", "1024"),
        ] {
            assert!(g.settings.set(k, Some(v)));
        }
        let d = &g.device_infos()[1];
        assert_eq!(d.sample_rates, [44_100, 48_000, 96_000]);
        assert_eq!(d.default_sample_rate, 48_000);
        assert_eq!(d.buffer_sizes, BufferSizes::Range { min: 32, max: 2048 });
        assert_eq!(d.default_buffer_frames, 1024, "the forced quantum");
        g.settings.set("clock.force-rate", Some("44100"));
        assert_eq!(
            g.device_infos()[1].sample_rates,
            [44_100],
            "a forced rate only"
        );
        assert!(!g.settings.set("log.level", Some("2")));
    }

    #[test]
    fn a_default_metadata_value_names_its_node() {
        assert_eq!(
            default_name(r#"{"name":"alsa_output.pci-0000_00_1b.0.analog-stereo"}"#).as_deref(),
            Some("alsa_output.pci-0000_00_1b.0.analog-stereo")
        );
        assert_eq!(default_name("{}"), None);
    }
}
