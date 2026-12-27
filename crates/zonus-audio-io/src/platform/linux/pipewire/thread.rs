//! The backend's control thread: PipeWire's main loop, the registry kept in the [`Graph`], the
//! streams' filters and links, and the commands the other threads send. PipeWire objects live
//! and die here (they are not `Send`); the rest of the backend talks to it over a channel and
//! waits for the answer.
//!
//! A timer (every [`TICK`]) does what must not happen inside PipeWire's callbacks or the real-time
//! one: answers a stream's open once its node and ports are in the registry, stops a stream whose
//! graph runs at another rate, reports a new quantum, and delivers the device events.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use pipewire::context::ContextRc;
use pipewire::core::CoreRc;
use pipewire::link::Link;
use pipewire::main_loop::MainLoopRc;
use pipewire::metadata::{Metadata, MetadataListener};
use pipewire::properties::properties;
use pipewire::registry::{GlobalObject, RegistryRc};
use pipewire::spa::utils::dict::DictRef;
use pipewire::types::ObjectType;
use zonus_io_api::{
    ActiveConfig, AudioCallback, DeviceEvent, DeviceId, IoError, IoResult, Latency, StreamConfig,
    validate,
};

use super::filter::{Filter, RtShared, Spec, port_name};
use super::graph::{Card, Class, Graph, Port, default_name};
use super::{Events, emit};

const TICK: Duration = Duration::from_millis(20);
/// How long an open waits for the server to make the node and its ports.
const OPEN_TIMEOUT: Duration = Duration::from_secs(3);
/// A graph at another rate is allowed this long after a start: the server switches its rate for a
/// stream that asks, once nothing else holds it.
const RATE_GRACE: Duration = Duration::from_millis(500);

pub(crate) enum Cmd {
    Open {
        device: DeviceId,
        config: StreamConfig,
        callback: Box<dyn AudioCallback>,
        reply: mpsc::Sender<IoResult<Opened>>,
    },
    Start {
        key: u64,
        reply: mpsc::Sender<IoResult<()>>,
    },
    Stop {
        key: u64,
        reply: mpsc::Sender<()>,
    },
    Close {
        key: u64,
        reply: mpsc::Sender<()>,
    },
    Quit,
}

pub(crate) struct Opened {
    pub key: u64,
    pub config: Arc<Mutex<ActiveConfig>>,
}

/// What the control thread and the backend's handles share.
pub(crate) struct Shared {
    pub graph: Mutex<Graph>,
    pub events: Events,
    pub connected: AtomicBool,
}

struct Stream {
    filter: Filter,
    device: DeviceId,
    config: Arc<Mutex<ActiveConfig>>,
    rt: Arc<RtShared>,
    links: Vec<Link>,
    /// The device's nodes the links reach: one leaving stops the stream.
    nodes: Vec<u32>,
    started: Option<Instant>,
    /// An open not answered yet: the node and its ports are not all in the registry.
    pending: Option<(mpsc::Sender<IoResult<Opened>>, Instant)>,
}

#[derive(Default)]
struct State {
    streams: HashMap<u64, Stream>,
    next_key: u64,
    metadata: Vec<(Metadata, MetadataListener)>,
    /// The first registry round is done: before it, nothing is reported.
    synced: bool,
    list_dirty: bool,
    default_dirty: [bool; 2],
}

/// Starts the thread; answers once the registry's first round is in, or why it cannot connect.
pub(crate) fn spawn(
    shared: Arc<Shared>,
) -> IoResult<(pipewire::channel::Sender<Cmd>, std::thread::JoinHandle<()>)> {
    let (tx, rx) = pipewire::channel::channel::<Cmd>();
    let (ready_tx, ready_rx) = mpsc::channel::<IoResult<()>>();
    let thread = std::thread::Builder::new()
        .name("zonus-pipewire".into())
        .spawn(move || {
            if let Err(e) = run(shared, rx, ready_tx.clone()) {
                let _ = ready_tx.send(Err(e));
            }
        })
        .map_err(|e| IoError::Backend(format!("the PipeWire thread: {e}")))?;
    match ready_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => Ok((tx, thread)),
        Ok(Err(e)) => Err(e),
        Err(_) => {
            let _ = tx.send(Cmd::Quit);
            Err(IoError::NotFound(
                "PipeWire: no answer from the server".into(),
            ))
        }
    }
}

fn props_of<'a>(g: &'a GlobalObject<&DictRef>) -> Option<&'a DictRef> {
    g.props
}

fn run(
    shared: Arc<Shared>,
    rx: pipewire::channel::Receiver<Cmd>,
    ready: mpsc::Sender<IoResult<()>>,
) -> IoResult<()> {
    pipewire::init();
    let backend =
        |what: &str, e: pipewire::Error| IoError::NotFound(format!("PipeWire: {what}: {e}"));
    let main = MainLoopRc::new(None).map_err(|e| backend("main loop", e))?;
    let context = ContextRc::new(&main, None).map_err(|e| backend("context", e))?;
    let core: CoreRc = context
        .connect_rc(None)
        .map_err(|e| backend("no server", e))?;
    let registry: RegistryRc = core.get_registry_rc().map_err(|e| backend("registry", e))?;
    let state = Rc::new(RefCell::new(State::default()));
    CONTROL.with(|c| *c.borrow_mut() = Some((shared.clone(), state.clone())));
    shared.connected.store(true, Ordering::Release);

    let _registry_listener = {
        let (shared1, state1, registry1) = (shared.clone(), state.clone(), registry.clone());
        let (shared2, state2) = (shared.clone(), state.clone());
        registry
            .add_listener_local()
            .global(move |g| on_global(&shared1, &state1, &registry1, g))
            .global_remove(move |id| on_global_remove(&shared2, &state2, id))
            .register()
    };

    let sync = core.sync(0).map_err(|e| backend("sync", e))?;
    let _core_listener = {
        let (state1, state2, shared, main) =
            (state.clone(), state.clone(), shared.clone(), main.clone());
        let ready = RefCell::new(Some(ready));
        core.add_listener_local()
            .done(move |id, seq| {
                if id == pipewire::core::PW_ID_CORE && seq == sync {
                    state1.borrow_mut().synced = true;
                    if let Some(r) = ready.borrow_mut().take() {
                        let _ = r.send(Ok(()));
                    }
                }
            })
            .error(move |id, _seq, res, message| {
                if id == pipewire::core::PW_ID_CORE && res == -libc::EPIPE {
                    lost(&shared, &state2, message);
                    main.quit();
                }
            })
            .register()
    };

    let _commands = {
        let (shared, state, core, main2) =
            (shared.clone(), state.clone(), core.clone(), main.clone());
        rx.attach(main.loop_(), move |cmd| {
            on_command(&shared, &state, &core, &main2, cmd)
        })
    };

    let timer = {
        let (shared, state, core) = (shared.clone(), state.clone(), core.clone());
        main.loop_()
            .add_timer(move |_| tick(&shared, &state, &core))
    };
    timer.update_timer(Some(TICK), Some(TICK));

    main.run();
    shared.connected.store(false, Ordering::Release);
    // The filters go before the core they were made on.
    state.borrow_mut().streams.clear();
    CONTROL.with(|c| c.borrow_mut().take());
    Ok(())
}

fn on_global(
    shared: &Shared,
    state: &RefCell<State>,
    registry: &RegistryRc,
    g: &GlobalObject<&DictRef>,
) {
    let Some(p) = props_of(g) else { return };
    let num = |k: &str| p.get(k).and_then(|v| v.parse::<u32>().ok());
    let mut graph = shared.graph.lock().unwrap();
    match g.type_ {
        ObjectType::Node => {
            let Some(class) = p.get("media.class").and_then(Class::parse) else {
                return;
            };
            let name = p.get("node.name").unwrap_or_default().to_string();
            let description = p
                .get("node.description")
                .or(p.get("node.nick"))
                .unwrap_or(&name)
                .to_string();
            graph.nodes.insert(
                g.id,
                super::graph::Node {
                    name,
                    description,
                    class,
                    card: num("device.id"),
                },
            );
            state.borrow_mut().list_dirty = true;
        }
        ObjectType::Port => {
            let Some(node) = num("node.id") else { return };
            graph.ports.insert(
                g.id,
                Port {
                    node,
                    input: p.get("port.direction") == Some("in"),
                    name: p.get("port.name").unwrap_or_default().to_string(),
                    channel: p.get("audio.channel").map(str::to_string),
                    index: num("port.id").unwrap_or(0),
                    monitor: p.get("port.monitor") == Some("true"),
                },
            );
            if graph.nodes.contains_key(&node) {
                state.borrow_mut().list_dirty = true;
            }
        }
        ObjectType::Device if p.get("media.class") == Some("Audio/Device") => {
            let name = p.get("device.name").unwrap_or_default().to_string();
            let description = p
                .get("device.description")
                .or(p.get("device.nick"))
                .unwrap_or(&name)
                .to_string();
            graph.cards.insert(g.id, Card { name, description });
            state.borrow_mut().list_dirty = true;
        }
        ObjectType::Metadata => {
            let which = p.get("metadata.name").unwrap_or_default().to_string();
            if which != "settings" && which != "default" {
                return;
            }
            drop(graph);
            let Ok(metadata) = registry.bind::<Metadata, _>(g) else {
                return;
            };
            let listener = metadata_listener(&metadata, which);
            state.borrow_mut().metadata.push((metadata, listener));
        }
        _ => {}
    }
}

/// The property listener of the `settings` or `default` metadata. It reaches the graph through a
/// thread-local the control thread sets (the listener must be `'static` and not `Send`).
fn metadata_listener(metadata: &Metadata, which: String) -> MetadataListener {
    metadata
        .add_listener_local()
        .property(move |subject, key, _type, value| {
            if subject != pipewire::core::PW_ID_CORE {
                return 0;
            }
            CONTROL.with(|c| {
                let c = c.borrow();
                let Some((shared, state)) = c.as_ref() else {
                    return;
                };
                let mut graph = shared.graph.lock().unwrap();
                let mut st = state.borrow_mut();
                match (which.as_str(), key) {
                    ("settings", Some(k)) => {
                        if graph.settings.set(k, value) {
                            st.list_dirty = true;
                        }
                    }
                    ("default", Some(k)) => {
                        let name = value.and_then(default_name);
                        if k == "default.audio.sink" {
                            graph.default_sink = name;
                            st.default_dirty[1] = true;
                        } else if k == "default.audio.source" {
                            graph.default_source = name;
                            st.default_dirty[0] = true;
                        }
                    }
                    _ => {}
                }
            });
            0
        })
        .register()
}

/// What the metadata listeners reach: the backend's shared state and the loop's own.
type Control = (Arc<Shared>, Rc<RefCell<State>>);

thread_local! {
    /// Set while the control thread runs, for the metadata listeners.
    static CONTROL: RefCell<Option<Control>> = const { RefCell::new(None) };
}

fn on_global_remove(shared: &Shared, state: &RefCell<State>, id: u32) {
    let mut graph = shared.graph.lock().unwrap();
    let was = graph.nodes.remove(&id).is_some() | graph.cards.remove(&id).is_some();
    let port = graph.ports.remove(&id);
    drop(graph);
    let mut st = state.borrow_mut();
    if was || port.is_some() {
        st.list_dirty = true;
    }
    let gone: Vec<u64> = st
        .streams
        .iter()
        .filter(|(_, s)| s.started.is_some() && s.nodes.contains(&id))
        .map(|(k, _)| *k)
        .collect();
    for key in gone {
        let s = st.streams.get_mut(&key).unwrap();
        stop(s, None);
        let device = s.device.clone();
        drop(st);
        emit(&shared.events, DeviceEvent::Removed(device));
        st = state.borrow_mut();
    }
}

/// The server went away: every stream is failed, the graph emptied.
fn lost(shared: &Shared, state: &RefCell<State>, message: &str) {
    shared.connected.store(false, Ordering::Release);
    *shared.graph.lock().unwrap() = Graph::default();
    let devices: Vec<DeviceId> = state
        .borrow_mut()
        .streams
        .values_mut()
        .filter(|s| s.started.is_some())
        .map(|s| {
            s.rt.running.store(false, Ordering::Release);
            s.started = None;
            s.device.clone()
        })
        .collect();
    for device in devices {
        emit(
            &shared.events,
            DeviceEvent::Failed {
                device,
                message: format!("PipeWire went away: {message}"),
            },
        );
    }
    emit(&shared.events, DeviceEvent::ListChanged);
}

fn on_command(
    shared: &Arc<Shared>,
    state: &Rc<RefCell<State>>,
    core: &CoreRc,
    main: &MainLoopRc,
    cmd: Cmd,
) {
    match cmd {
        Cmd::Open {
            device,
            config,
            callback,
            reply,
        } => {
            if let Err(e) = open(shared, state, core, device, config, callback, reply.clone()) {
                let _ = reply.send(Err(e));
            }
        }
        Cmd::Start { key, reply } => {
            let mut st = state.borrow_mut();
            let r = match st.streams.get_mut(&key) {
                Some(s) => start(shared, core, s),
                None => Err(IoError::Backend("PipeWire: the stream is closed".into())),
            };
            let _ = reply.send(r);
        }
        Cmd::Stop { key, reply } => {
            if let Some(s) = state.borrow_mut().streams.get_mut(&key) {
                stop(s, Some(core));
            }
            let _ = reply.send(());
        }
        Cmd::Close { key, reply } => {
            let removed = state.borrow_mut().streams.remove(&key);
            if let Some(mut s) = removed {
                stop(&mut s, Some(core));
            }
            let _ = reply.send(());
        }
        Cmd::Quit => main.quit(),
    }
}

fn open(
    shared: &Shared,
    state: &RefCell<State>,
    core: &CoreRc,
    device: DeviceId,
    config: StreamConfig,
    mut callback: Box<dyn AudioCallback>,
    reply: mpsc::Sender<IoResult<Opened>>,
) -> IoResult<()> {
    let (info, quantum) = {
        let graph = shared.graph.lock().unwrap();
        let info = graph
            .device_infos()
            .into_iter()
            .find(|d| d.id == device)
            .ok_or_else(|| IoError::NotFound(format!("PipeWire: no device {}", device.0)))?;
        (info, graph.settings.current_quantum())
    };
    validate(&info, &config)?;
    if config.input_channels.len() > super::filter::MAX_CHANNELS
        || config.output_channels.len() > super::filter::MAX_CHANNELS
    {
        return Err(IoError::Unsupported(format!(
            "{}: more than {} channels on a side",
            device.0,
            super::filter::MAX_CHANNELS
        )));
    }
    let active = ActiveConfig {
        device: device.clone(),
        sample_rate: config.sample_rate,
        max_frames: config.buffer_frames,
        input_channels: config.input_channels.clone(),
        output_channels: config.output_channels.clone(),
        latency: latency(&config, quantum),
    };
    callback.prepare(&active);
    let rt = Arc::new(RtShared::default());
    let spec = Spec {
        name: "Zonus",
        rate: config.sample_rate,
        block: config.buffer_frames,
        inputs: config.input_channels.len(),
        outputs: config.output_channels.len(),
    };
    let filter = Filter::new(core, &spec, callback, rt.clone())?;
    let mut st = state.borrow_mut();
    let key = st.next_key;
    st.next_key += 1;
    st.streams.insert(
        key,
        Stream {
            filter,
            device,
            config: Arc::new(Mutex::new(active)),
            rt,
            links: Vec::new(),
            nodes: Vec::new(),
            started: None,
            pending: Some((reply, Instant::now() + OPEN_TIMEOUT)),
        },
    );
    Ok(())
}

/// One quantum each way: the graph's cycle is the buffer the device and the stream exchange.
fn latency(config: &StreamConfig, quantum: u32) -> Latency {
    Latency {
        input_frames: if config.input_channels.is_empty() {
            0
        } else {
            quantum
        },
        output_frames: if config.output_channels.is_empty() {
            0
        } else {
            quantum
        },
    }
}

/// Our node's port `name`, once the registry has it.
fn own_port(graph: &Graph, node: u32, name: &str) -> Option<u32> {
    graph
        .ports
        .iter()
        .find(|(_, p)| p.node == node && p.name == name)
        .map(|(id, _)| *id)
}

/// Links the device's channels to the filter's ports and lets `process` run the callback.
fn start(shared: &Shared, core: &CoreRc, s: &mut Stream) -> IoResult<()> {
    if s.started.is_some() {
        return Ok(());
    }
    let node = s
        .filter
        .node_id()
        .ok_or_else(|| IoError::Backend("PipeWire: the stream's node is gone".into()))?;
    let config = s.config.lock().unwrap().clone();
    let mut pairs: Vec<(u32, u32, u32, u32)> = Vec::new(); // out node, out port, in node, in port
    {
        let graph = shared.graph.lock().unwrap();
        let device = graph
            .device(&s.device)
            .ok_or_else(|| IoError::NotFound(format!("PipeWire: no device {}", s.device.0)))?;
        let missing = || IoError::NotFound(format!("PipeWire: {} lost a channel", s.device.0));
        let capture = graph.channel_ports(&device, true);
        for (i, ch) in config.input_channels.iter().enumerate() {
            let (port, p) = capture.get(*ch as usize).ok_or_else(missing)?;
            let ours = own_port(&graph, node, &port_name(true, i)).ok_or_else(missing)?;
            pairs.push((p.node, *port, node, ours));
        }
        let playback = graph.channel_ports(&device, false);
        for (i, ch) in config.output_channels.iter().enumerate() {
            let (port, p) = playback.get(*ch as usize).ok_or_else(missing)?;
            let ours = own_port(&graph, node, &port_name(false, i)).ok_or_else(missing)?;
            pairs.push((node, ours, p.node, *port));
        }
    }
    let mut links = Vec::with_capacity(pairs.len());
    for (on, op, inn, ip) in pairs {
        let props = properties! {
            "link.output.node" => on.to_string(),
            "link.output.port" => op.to_string(),
            "link.input.node" => inn.to_string(),
            "link.input.port" => ip.to_string(),
            "object.linger" => "false",
        };
        match core.create_object::<Link>("link-factory", &props) {
            Ok(l) => links.push(l),
            Err(e) => {
                for l in links {
                    let _ = core.destroy_object(l);
                }
                return Err(IoError::Backend(format!("PipeWire: a link: {e}")));
            }
        }
        for n in [on, inn] {
            if n != node && !s.nodes.contains(&n) {
                s.nodes.push(n);
            }
        }
    }
    s.links = links;
    s.rt.running.store(true, Ordering::Release);
    s.filter.set_active(true);
    s.started = Some(Instant::now());
    Ok(())
}

/// The callback no longer runs; the links go where the core is still there to take them.
fn stop(s: &mut Stream, core: Option<&CoreRc>) {
    s.rt.running.store(false, Ordering::Release);
    s.filter.set_active(false);
    s.started = None;
    for l in s.links.drain(..) {
        if let Some(core) = core {
            let _ = core.destroy_object(l);
        }
    }
    s.nodes.clear();
}

fn tick(shared: &Arc<Shared>, state: &Rc<RefCell<State>>, core: &CoreRc) {
    let mut events = Vec::new();
    {
        let mut st = state.borrow_mut();
        let graph = shared.graph.lock().unwrap();
        let mut failed = Vec::new();
        for (key, s) in st.streams.iter_mut() {
            if let Some((reply, deadline)) = s.pending.take() {
                let ready = match s.filter.state() {
                    Err(e) => Err(IoError::Backend(format!("PipeWire: {e}"))),
                    Ok(true) => Ok(s.filter.node_id().is_some_and(|node| {
                        let c = s.config.lock().unwrap();
                        (0..c.input_channels.len())
                            .all(|i| own_port(&graph, node, &port_name(true, i)).is_some())
                            && (0..c.output_channels.len())
                                .all(|i| own_port(&graph, node, &port_name(false, i)).is_some())
                    })),
                    Ok(false) => Ok(false),
                };
                match ready {
                    Ok(true) => {
                        let _ = reply.send(Ok(Opened {
                            key: *key,
                            config: s.config.clone(),
                        }));
                    }
                    Ok(false) if Instant::now() < deadline => s.pending = Some((reply, deadline)),
                    Ok(false) => {
                        let _ = reply.send(Err(IoError::Backend(
                            "PipeWire: the stream's node did not appear".into(),
                        )));
                        failed.push(*key);
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                        failed.push(*key);
                    }
                }
                continue;
            }
            let Some(started) = s.started else { continue };
            let wrong = s.rt.wrong_rate.load(Ordering::Acquire);
            if wrong != 0 && started.elapsed() > RATE_GRACE {
                stop(s, Some(core));
                events.push(DeviceEvent::RateChanged {
                    device: s.device.clone(),
                    sample_rate: wrong,
                });
                continue;
            }
            let q = s.rt.quantum.load(Ordering::Relaxed);
            let mut c = s.config.lock().unwrap();
            let now = latency(
                &StreamConfig {
                    sample_rate: c.sample_rate,
                    buffer_frames: c.max_frames,
                    input_channels: c.input_channels.clone(),
                    output_channels: c.output_channels.clone(),
                },
                q,
            );
            if q != 0 && now != c.latency {
                c.latency = now;
                events.push(DeviceEvent::ConfigChanged(s.device.clone()));
            }
        }
        for key in failed {
            st.streams.remove(&key);
        }
        if st.synced && std::mem::take(&mut st.list_dirty) {
            events.push(DeviceEvent::ListChanged);
        }
        for (i, input) in [(0, true), (1, false)] {
            if std::mem::take(&mut st.default_dirty[i]) && st.synced {
                events.push(DeviceEvent::DefaultChanged { input });
            }
        }
    }
    for e in events {
        emit(&shared.events, e);
    }
}
