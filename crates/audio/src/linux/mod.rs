//! Linux capture: a PipeWire stream linked to every application's playback node except brp's own,
//! so what we play from other participants never comes back to them. Each application gets its own
//! pair of the stream's ports, so its volume can be applied before the pairs are mixed to stereo.

pub mod graph;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::rc::Rc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use brp_proto::constants::{
    AUDIO_CAPTURE_START_TIMEOUT, AUDIO_SAMPLE_RATE, AUDIO_SOURCE_LIST_TIMEOUT,
};
use brp_proto::monotonic_us;
use pipewire as pw;
use pw::spa::param::ParamType;
use pw::spa::param::audio::{AudioFormat, AudioInfoRaw};
use pw::spa::pod::serialize::PodSerializer;
use pw::spa::pod::{Object, Pod, Value};
use pw::spa::sys::{SPA_AUDIO_CHANNEL_START_Aux, SPA_AUDIO_MAX_CHANNELS};
use pw::spa::utils::{Direction, SpaTypes};
use pw::types::ObjectType;

use self::graph::{
    APP_SLOTS, Client, Graph, Input, LinkPlan, Node, NodeVerdict, OWN_STREAM_NAME, Port, mix_slots,
};
use crate::chunk::{AudioCapture, AudioCaptureSession, AudioChunk, AudioSink};
use crate::error::AudioError;
use crate::selection::{AppKey, AudioSelection, AudioSource, SendVolumeSupport, SendVolumes};

pub struct PipeWireCapture {
    process_id: u32,
    volumes: SendVolumes,
}

impl PipeWireCapture {
    pub fn new(process_id: u32) -> Self {
        Self {
            process_id,
            volumes: SendVolumes::default(),
        }
    }
}

struct Session {
    quit: pw::channel::Sender<()>,
    error: Arc<Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture for PipeWireCapture {
    fn sources(&self) -> Result<Vec<AudioSource>, AudioError> {
        let (tx, rx) = mpsc::channel::<Result<Vec<AudioSource>, AudioError>>();
        let process_id = self.process_id;
        let thread = thread::Builder::new()
            .name("brp-audio-pw-list".into())
            .spawn(move || {
                let _ = tx.send(list(process_id));
            })
            .map_err(|e| {
                AudioError::PipeWire(format!("failed to spawn the PipeWire thread: {e}"))
            })?;
        // This runs on the window thread through the command-drain path, so it is bounded far more
        // tightly than a capture start. The loop arms the same deadline, so a thread still wedged
        // past it ends on its own rather than being joined here.
        match rx.recv_timeout(AUDIO_SOURCE_LIST_TIMEOUT) {
            Ok(result) => {
                let _ = thread.join();
                result
            }
            Err(RecvTimeoutError::Timeout) => Err(AudioError::PipeWire(format!(
                "the application list did not arrive within {AUDIO_SOURCE_LIST_TIMEOUT:?}"
            ))),
            Err(RecvTimeoutError::Disconnected) => Err(AudioError::PipeWire(
                "PipeWire thread exited before listing".into(),
            )),
        }
    }

    fn start(
        &self,
        selection: AudioSelection,
        sink: AudioSink,
    ) -> Result<Box<dyn AudioCaptureSession>, AudioError> {
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), AudioError>>();
        let (quit_tx, quit_rx) = pw::channel::channel();
        let error = Arc::new(Mutex::new(None));
        let error_slot = error.clone();
        let process_id = self.process_id;
        let volumes = self.volumes.clone();
        let thread = thread::Builder::new()
            .name("brp-audio-pw".into())
            .spawn(move || {
                if let Err(e) = run(
                    process_id,
                    selection,
                    volumes,
                    sink,
                    quit_rx,
                    ready_tx.clone(),
                ) {
                    let message = e.to_string();
                    let _ = ready_tx.send(Err(e));
                    *error_slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
                }
            })
            .map_err(|e| {
                AudioError::PipeWire(format!("failed to spawn the PipeWire thread: {e}"))
            })?;
        // The registry starts capture with its lock released, but a wedged daemon must not hold
        // the subscriber that asked for it either.
        match ready_rx.recv_timeout(AUDIO_CAPTURE_START_TIMEOUT) {
            Ok(result) => result?,
            Err(RecvTimeoutError::Timeout) => {
                let _ = quit_tx.send(());
                let _ = thread.join();
                return Err(AudioError::PipeWire(format!(
                    "the capture stream did not become ready within {AUDIO_CAPTURE_START_TIMEOUT:?}"
                )));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(AudioError::PipeWire(
                    "PipeWire thread exited before connecting".into(),
                ));
            }
        }
        Ok(Box::new(Session {
            quit: quit_tx,
            error,
            thread: Some(thread),
        }))
    }

    fn send_volume_support(&self) -> SendVolumeSupport {
        SendVolumeSupport::Always
    }

    fn set_send_volumes(&self, volumes: BTreeMap<AppKey, u8>) {
        self.volumes.set(volumes);
    }
}

impl AudioCaptureSession for Session {
    fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
    fn stop(mut self: Box<Self>) {
        let _ = self.quit.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.quit.send(());
    }
}

/// Everything the registry callbacks need. The PipeWire main loop is single-threaded, so `Rc` and
/// `RefCell` are the right tools here.
struct State {
    core: pw::core::CoreRc,
    graph: RefCell<Graph>,
    pending_nodes: RefCell<BTreeMap<u32, Node>>,
    pending_inputs: RefCell<Vec<Port>>,
    /// Our capture stream's node id. `Stream::node_id` is unassigned until the stream is paused,
    /// so it is learned from the registry instead, via `Graph`'s `NodeVerdict::Own`.
    stream_node: RefCell<Option<u32>>,
    inputs: RefCell<Inputs>,
    /// Which application feeds each of our stereo pairs, read by the process callback.
    owners: Arc<Mutex<Vec<Option<AppKey>>>>,
    /// Links we created by output node, kept alive by holding the proxies.
    links: RefCell<Vec<(u32, pw::link::Link)>>,
}

#[derive(Default)]
struct Inputs {
    /// Our input port ids by channel index: slot `s` is channels `2s` (left) and `2s + 1` (right).
    ports: BTreeMap<usize, u32>,
    /// Plans that arrived before our own ports existed.
    deferred: Vec<LinkPlan>,
}

impl Inputs {
    fn complete(&self) -> bool {
        self.ports.len() == APP_SLOTS * 2
    }
}

/// What the process callback owns.
struct Capture {
    sink: AudioSink,
    owners: Arc<Mutex<Vec<Option<AppKey>>>>,
    volumes: SendVolumes,
    gains: Vec<f32>,
}

impl Capture {
    /// Runs on the data thread, which must not wait: a cycle that loses a race for either lock
    /// mixes with the gains of the cycle before.
    fn refresh_gains(&mut self) {
        if let Ok(owners) = self.owners.try_lock() {
            self.volumes.try_gains(&owners, &mut self.gains);
        }
    }
}

fn run(
    process_id: u32,
    selection: AudioSelection,
    volumes: SendVolumes,
    sink: AudioSink,
    quit: pw::channel::Receiver<()>,
    ready: mpsc::Sender<Result<(), AudioError>>,
) -> Result<(), AudioError> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(pw_error)?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(pw_error)?;
    let core = context.connect_rc(None).map_err(pw_error)?;
    let registry = core.get_registry_rc().map_err(pw_error)?;

    let stream = pw::stream::StreamBox::new(
        &core,
        OWN_STREAM_NAME,
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Production",
            *pw::keys::NODE_AUTOCONNECT => "false",
            // The `name` argument above only fills in `media.name`; `node.name` must be set
            // explicitly for the registry lookup below to recognise our own stream.
            *pw::keys::NODE_NAME => OWN_STREAM_NAME,
        },
    )
    .map_err(pw_error)?;
    let owners = Arc::new(Mutex::new(vec![None; APP_SLOTS]));
    let _listener = stream
        .add_local_listener_with_user_data(Capture {
            sink,
            owners: owners.clone(),
            volumes,
            gains: vec![1.0; APP_SLOTS],
        })
        .process(|stream, capture| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let size = data.chunk().size() as usize;
            let offset = data.chunk().offset() as usize;
            let Some(bytes) = data.data() else { return };
            let Some(bytes) = bytes.get(offset..offset.saturating_add(size)) else {
                return;
            };
            let samples: Vec<f32> = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect();
            capture.refresh_gains();
            let samples = mix_slots(&samples, &capture.gains);
            if !samples.is_empty() {
                (capture.sink)(AudioChunk {
                    samples,
                    capture_ts_us: monotonic_us(),
                });
            }
        })
        .register()
        .map_err(pw_error)?;

    let format = format_pod();
    let Some(pod) = Pod::from_bytes(&format) else {
        return Err(AudioError::PipeWire("format pod did not serialize".into()));
    };
    let mut params = [pod];
    // No autoconnect and no target: the stream negotiates against its own adapter and waits for
    // the links we make.
    stream
        .connect(
            Direction::Input,
            None,
            pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
        .map_err(pw_error)?;

    let state = Rc::new(State {
        core: core.clone(),
        graph: RefCell::new(Graph::new(process_id, own_binary(), selection)),
        pending_nodes: RefCell::default(),
        pending_inputs: RefCell::default(),
        stream_node: RefCell::new(None),
        inputs: RefCell::new(Inputs::default()),
        owners,
        links: RefCell::new(Vec::new()),
    });
    let on_global = state.clone();
    let on_remove = state.clone();
    let on_client = state.clone();
    let _registry_listener = watch_registry(
        &registry,
        move |global| on_global.global(global),
        move |id, client| on_client.add_client(id, client),
        move |id| on_remove.remove(id),
    );

    // Distinguishes a deliberate `Session::stop()`/`Drop` (expected exit, `Ok`) from the mainloop
    // returning for any other reason (daemon disconnect, core error) — the latter must surface
    // through the registry's `error()` poll, so it is reported as a failure.
    let quit_requested = Rc::new(Cell::new(false));
    let core_error = Rc::new(RefCell::new(None::<String>));
    let _core_listener = {
        let mainloop = mainloop.clone();
        let core_error = core_error.clone();
        core.add_listener_local()
            .error(move |id, seq, res, message| {
                tracing::warn!(id, seq, res, message, "PipeWire object reported an error");
                // Per-object errors are routine (e.g. a link target vanished between the
                // registry announcing it and our `create_object` racing it); only the core's
                // own error means the daemon connection itself is gone.
                if id == pw::core::PW_ID_CORE {
                    *core_error.borrow_mut() = Some(message.to_string());
                    mainloop.quit();
                }
            })
            .register()
    };

    // Our own node and both of its input ports come from the registry, and every link plan waits
    // for them. If the graph never gives us that verdict nothing is ever linked, no chunk ever
    // flows, and the session would otherwise report itself healthy for ever.
    let not_linkable = Rc::new(Cell::new(false));
    let _linkable_timer = {
        let quit_loop = mainloop.clone();
        let state = state.clone();
        let not_linkable = not_linkable.clone();
        let timer = mainloop.loop_().add_timer(move |_| {
            if !state.linkable() {
                not_linkable.set(true);
                quit_loop.quit();
            }
        });
        timer
            .update_timer(Some(AUDIO_CAPTURE_START_TIMEOUT), None)
            .into_result()
            .map_err(|e| AudioError::PipeWire(format!("could not arm the link deadline: {e}")))?;
        timer
    };

    let _ = ready.send(Ok(()));
    let _quit = quit.attach(mainloop.loop_(), {
        let mainloop = mainloop.clone();
        let quit_requested = quit_requested.clone();
        move |_| {
            quit_requested.set(true);
            mainloop.quit();
        }
    });
    mainloop.run();

    if quit_requested.get() {
        return Ok(());
    }
    if not_linkable.get() {
        let message = "capture stream never became linkable";
        tracing::warn!(
            "no PipeWire link could be made within {AUDIO_CAPTURE_START_TIMEOUT:?}; stopping audio capture"
        );
        return Err(AudioError::PipeWire(message.into()));
    }
    Err(match core_error.borrow_mut().take() {
        Some(message) => AudioError::PipeWire(message),
        None => AudioError::PipeWire("the PipeWire loop exited unexpectedly".into()),
    })
}

/// Take a snapshot of playback nodes and the full properties of their owners.
fn list(process_id: u32) -> Result<Vec<AudioSource>, AudioError> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(pw_error)?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(pw_error)?;
    let core = context.connect_rc(None).map_err(pw_error)?;
    let registry = core.get_registry_rc().map_err(pw_error)?;

    let seen_clients = Rc::new(RefCell::new(BTreeMap::<u32, Client>::new()));
    let seen_nodes = Rc::new(RefCell::new(BTreeMap::<u32, Node>::new()));
    let _registry_listener = watch_registry(
        &registry,
        {
            let nodes = seen_nodes.clone();
            move |global| {
                if global.type_ == ObjectType::Node
                    && let Some(props) = global.props
                {
                    nodes
                        .borrow_mut()
                        .insert(global.id, node_of(global.id, props));
                }
            }
        },
        {
            let clients = seen_clients.clone();
            move |id, client| {
                clients.borrow_mut().insert(id, client);
            }
        },
        {
            let clients = seen_clients.clone();
            let nodes = seen_nodes.clone();
            move |id| {
                clients.borrow_mut().remove(&id);
                nodes.borrow_mut().remove(&id);
            }
        },
    );

    let registry_sync = core.sync(0).map_err(pw_error)?.seq();
    let done = Rc::new(Cell::new(false));
    let core_error = Rc::new(RefCell::new(None::<String>));
    let _core_listener = {
        let quit_on_done = mainloop.clone();
        let quit_on_error = mainloop.clone();
        let done = done.clone();
        let core_error = core_error.clone();
        let sync_core = core.clone();
        let sync_error = core_error.clone();
        let metadata_sync = Cell::new(None);
        core.add_listener_local()
            .done(move |id, seq| {
                if id != pw::core::PW_ID_CORE {
                    return;
                }
                if seq.seq() == registry_sync {
                    // The first fence receives the globals. Client binds issued by their callbacks
                    // need a second fence before the snapshot can use their full properties.
                    match sync_core.sync(0) {
                        Ok(seq) => metadata_sync.set(Some(seq.seq())),
                        Err(error) => {
                            *sync_error.borrow_mut() = Some(error.to_string());
                            quit_on_done.quit();
                        }
                    }
                } else if metadata_sync.get() == Some(seq.seq()) {
                    done.set(true);
                    quit_on_done.quit();
                }
            })
            .error(move |id, seq, res, message| {
                tracing::warn!(id, seq, res, message, "PipeWire object reported an error");
                if id == pw::core::PW_ID_CORE {
                    *core_error.borrow_mut() = Some(message.to_string());
                    quit_on_error.quit();
                }
            })
            .register()
    };

    // A daemon that never answers must not hold the window thread past its own deadline.
    let _deadline = {
        let quit = mainloop.clone();
        let timer = mainloop.loop_().add_timer(move |_| quit.quit());
        timer
            .update_timer(Some(AUDIO_SOURCE_LIST_TIMEOUT), None)
            .into_result()
            .map_err(|e| AudioError::PipeWire(format!("could not arm the list deadline: {e}")))?;
        timer
    };
    mainloop.run();

    if let Some(message) = core_error.borrow_mut().take() {
        return Err(AudioError::PipeWire(message));
    }
    if !done.get() {
        return Err(AudioError::PipeWire(format!(
            "the application list did not complete within {AUDIO_SOURCE_LIST_TIMEOUT:?}"
        )));
    }
    // A node can be announced before the Client global it names, so the graph is fed after the
    // roundtrip rather than during it. Everything foreign is tracked, whatever is selected: the
    // list reports what is playing, and our own pid and binary are what keep brp out of it.
    let mut graph = Graph::new(process_id, own_binary(), AudioSelection::All);
    for (id, client) in seen_clients.take() {
        graph.add_client(id, client);
    }
    for node in seen_nodes.take().into_values() {
        graph.add_node(node);
    }
    Ok(graph.sources())
}

type ClientProxies = BTreeMap<u32, (pw::client::ClientListener, pw::client::Client)>;
type Global<'a> = pw::registry::GlobalObject<&'a pw::spa::utils::dict::DictRef>;

fn watch_registry(
    registry: &pw::registry::RegistryRc,
    on_global: impl Fn(&Global<'_>) + 'static,
    on_client: impl Fn(u32, Client) + 'static,
    on_remove: impl Fn(u32) + 'static,
) -> pw::registry::Listener {
    let proxies = Rc::new(RefCell::new(ClientProxies::new()));
    registry
        .add_listener_local()
        .global({
            let registry = registry.clone();
            let proxies = proxies.clone();
            let on_client = Rc::new(on_client);
            move |global| {
                if global.type_ == ObjectType::Client {
                    let on_client = on_client.clone();
                    watch_client(&registry, &proxies, global, move |id, client| {
                        on_client(id, client)
                    });
                } else {
                    on_global(global);
                }
            }
        })
        .global_remove(move |id| {
            proxies.borrow_mut().remove(&id);
            on_remove(id);
        })
        .register()
}

fn watch_client(
    registry: &pw::registry::Registry,
    proxies: &RefCell<ClientProxies>,
    global: &Global<'_>,
    on_client: impl Fn(u32, Client) + 'static,
) {
    let id = global.id;
    let proxy = match registry.bind::<pw::client::Client, _>(global) {
        Ok(proxy) => proxy,
        Err(error) => {
            tracing::debug!(id, %error, "could not bind PipeWire client for its properties");
            return;
        }
    };
    // Registry announcements expose a subset of properties. Client info includes the binary
    // and the kernel-verified PID, including for clients connected through pipewire-pulse.
    let seen = Cell::new(false);
    let listener = proxy
        .add_listener_local()
        .info(move |info| {
            if let Some(props) = info.props().filter(|_| !seen.replace(true)) {
                on_client(id, client_of(props));
            }
        })
        .register();
    proxies.borrow_mut().insert(id, (listener, proxy));
}

impl State {
    fn add_client(&self, id: u32, client: Client) {
        self.graph.borrow_mut().add_client(id, client);
        for (_, node) in self
            .pending_nodes
            .borrow_mut()
            .extract_if(.., |_, node| node.client == Some(id))
        {
            self.add_node(node);
        }
    }

    fn add_node(&self, node: Node) {
        let id = node.id;
        let name = node.name.clone();
        let verdict = self.graph.borrow_mut().add_node(node);
        match verdict {
            NodeVerdict::Own => {
                *self.stream_node.borrow_mut() = Some(id);
                for port in self
                    .pending_inputs
                    .take()
                    .into_iter()
                    .filter(|port| port.node == id)
                {
                    self.own_port(port.id, port.direction_out, &port.channel);
                }
            }
            NodeVerdict::Linked => {
                // Build and free the owners list outside the lock the data thread also takes.
                let owners = self.graph.borrow().slot_owners();
                let _previous = std::mem::replace(&mut *lock(&self.owners), owners);
                for plan in self.graph.borrow().pending_links(id) {
                    self.link(plan);
                }
            }
            NodeVerdict::Unresolved => {
                tracing::warn!(
                    node = id,
                    name = name.as_deref().unwrap_or(""),
                    "could not resolve the pid owning this audio output node; leaving it unlinked"
                );
            }
            NodeVerdict::NotSelected => {
                tracing::debug!(
                    node = id,
                    name = name.as_deref().unwrap_or(""),
                    "this application is not in the audio selection; leaving it unlinked"
                );
            }
            NodeVerdict::Ignored => {}
        }
    }

    fn global(&self, global: &Global<'_>) {
        let Some(props) = global.props else { return };
        match global.type_ {
            ObjectType::Node => {
                let node = node_of(global.id, props);
                if node
                    .client
                    .is_some_and(|id| !self.graph.borrow().has_client(id))
                {
                    self.pending_nodes.borrow_mut().insert(node.id, node);
                } else {
                    self.add_node(node);
                }
            }
            ObjectType::Port => {
                let Some(node) = props.get(*pw::keys::NODE_ID).and_then(|n| n.parse().ok()) else {
                    return;
                };
                let direction_out = props.get(*pw::keys::PORT_DIRECTION) == Some("out");
                let channel = props
                    .get(*pw::keys::AUDIO_CHANNEL)
                    .unwrap_or("")
                    .to_string();
                let stream_node = *self.stream_node.borrow();
                if Some(node) == stream_node {
                    self.own_port(global.id, direction_out, &channel);
                    return;
                }
                let port = Port {
                    id: global.id,
                    node,
                    direction_out,
                    channel,
                };
                if !direction_out && stream_node.is_none() {
                    self.pending_inputs.borrow_mut().push(port);
                } else if let Some(plan) = self.graph.borrow_mut().add_port(port) {
                    self.link(plan);
                }
            }
            _ => {}
        }
    }

    /// True once our own node and all of its input ports are known, which is what every link plan
    /// waits for.
    fn linkable(&self) -> bool {
        self.stream_node.borrow().is_some() && self.inputs.borrow().complete()
    }

    fn own_port(&self, id: u32, direction_out: bool, channel: &str) {
        if direction_out {
            return;
        }
        let Some(index) = channel
            .strip_prefix("AUX")
            .and_then(|index| index.parse::<usize>().ok())
        else {
            return;
        };
        let mut inputs = self.inputs.borrow_mut();
        inputs.ports.insert(index, id);
        if inputs.complete() {
            let deferred = std::mem::take(&mut inputs.deferred);
            drop(inputs);
            for plan in deferred {
                self.link(plan);
            }
        }
    }

    fn remove(&self, id: u32) {
        self.pending_nodes
            .borrow_mut()
            .retain(|node_id, node| *node_id != id && node.client != Some(id));
        self.pending_inputs
            .borrow_mut()
            .retain(|port| port.id != id && port.node != id);
        self.graph.borrow_mut().remove(id);
        // Links to a removed node die with it on the server; dropping our proxies just tidies up.
        self.links.borrow_mut().retain(|(node, _)| *node != id);
    }

    fn link(&self, plan: LinkPlan) {
        let (left, right) = {
            let inputs = self.inputs.borrow();
            (
                inputs.ports.get(&(plan.slot * 2)).copied(),
                inputs.ports.get(&(plan.slot * 2 + 1)).copied(),
            )
        };
        let stream_node = *self.stream_node.borrow();
        let (Some(left), Some(right), Some(stream_node)) = (left, right, stream_node) else {
            self.inputs.borrow_mut().deferred.push(plan);
            return;
        };
        let targets: &[u32] = match plan.input {
            Input::Left => &[left],
            Input::Right => &[right],
            Input::Both => &[left, right],
        };
        for input in targets {
            let result = self.core.create_object::<pw::link::Link>(
                "link-factory",
                &pw::properties::properties! {
                    *pw::keys::LINK_OUTPUT_NODE => plan.node.to_string(),
                    *pw::keys::LINK_OUTPUT_PORT => plan.port.to_string(),
                    *pw::keys::LINK_INPUT_NODE => stream_node.to_string(),
                    *pw::keys::LINK_INPUT_PORT => input.to_string(),
                    // Passive links do not keep an idle application node running.
                    "link.passive" => "true",
                },
            );
            match result {
                Ok(link) => self.links.borrow_mut().push((plan.node, link)),
                Err(error) => {
                    tracing::warn!(node = plan.node, port = plan.port, %error, "could not link audio node")
                }
            }
        }
    }
}

fn format_pod() -> Vec<u8> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::F32LE);
    info.set_rate(AUDIO_SAMPLE_RATE);
    info.set_channels((APP_SLOTS * 2) as u32);
    let mut position = [0u32; SPA_AUDIO_MAX_CHANNELS as usize];
    for (index, channel) in position.iter_mut().take(APP_SLOTS * 2).enumerate() {
        *channel = SPA_AUDIO_CHANNEL_START_Aux + index as u32;
    }
    info.set_position(position);
    let obj = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj))
        .expect("the audio format is a valid SPA object")
        .0
        .into_inner()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn pw_error(error: pw::Error) -> AudioError {
    AudioError::PipeWire(error.to_string())
}

/// brp's own executable identity, excluded from capture in both modes. An unreadable
/// `current_exe` leaves it empty, which matches no reported binary, so exclusion then rests on the
/// pid alone.
fn own_binary() -> AppKey {
    match std::env::current_exe() {
        Ok(path) => AppKey::new(&path.to_string_lossy()),
        Err(error) => {
            tracing::warn!(
                %error,
                "could not read our own executable path; a second brp instance will not be \
                 recognised by name"
            );
            AppKey::new("")
        }
    }
}

/// Resolve the application identity separately from the kernel-verified connection owner.
fn client_of(props: &pw::spa::utils::dict::DictRef) -> Client {
    let pid: Option<u32> = props
        .get(*pw::keys::SEC_PID)
        .and_then(|pid| pid.parse().ok());
    let key = props
        .get(*pw::keys::APP_PROCESS_BINARY)
        .filter(|binary| !binary.is_empty())
        .map(AppKey::new);
    let proxied = props.get(*pw::keys::CLIENT_API) == Some("pipewire-pulse");
    let key = if proxied {
        key
    } else {
        key.or_else(|| pid.and_then(binary_of_pid))
    };
    Client {
        pid,
        key,
        label: props.get(*pw::keys::APP_NAME).map(str::to_string),
    }
}

/// A node global as the graph wants it.
fn node_of(id: u32, props: &pw::spa::utils::dict::DictRef) -> Node {
    Node {
        id,
        media_class: props.get(*pw::keys::MEDIA_CLASS).unwrap_or("").to_string(),
        name: props.get(*pw::keys::NODE_NAME).map(str::to_string),
        client: props.get(*pw::keys::CLIENT_ID).and_then(|c| c.parse().ok()),
    }
}

/// The basename of a running process's executable, read through `/proc/<pid>/exe` rather than
/// `comm`, which the kernel truncates to fifteen characters.
fn binary_of_pid(pid: u32) -> Option<AppKey> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|path| AppKey::new(&path.to_string_lossy()))
}
