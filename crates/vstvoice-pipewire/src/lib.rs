//! Native PipeWire device discovery, capture, virtual microphone and monitoring.

mod graph;
mod native;

use std::{
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use native::NativeSession;
use vstvoice_core::{AudioBuffer, AudioProcessor, Meter, PluginChain};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeviceKind {
    Input,
    Output,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub kind: DeviceKind,
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Routing {
    pub input: Option<String>,
    pub output: Option<String>,
    pub listening: bool,
    pub audio_buffer: AudioBuffer,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum StreamState {
    #[default]
    Offline,
    Connecting,
    Ready,
    Streaming,
    Error(String),
}

#[derive(Clone, Debug, Default)]
pub struct AudioStatus {
    pub devices: Vec<Device>,
    pub capture: StreamState,
    pub virtual_source: StreamState,
    pub monitor: StreamState,
    pub connection_error: Option<String>,
}

struct SharedStatus {
    streams: AudioStatus,
    devices: Vec<(u32, Device)>,
    disconnected: bool,
}

impl SharedStatus {
    fn new() -> Self {
        Self {
            streams: AudioStatus::default(),
            devices: Vec::new(),
            disconnected: false,
        }
    }
}

enum Command {
    Configure(Routing),
    Shutdown,
}

pub struct AudioService {
    status: Arc<Mutex<SharedStatus>>,
    command: Sender<Command>,
    worker: Option<JoinHandle<()>>,
}

impl AudioService {
    pub fn start(chain: PluginChain, meter: Meter, routing: Routing) -> Self {
        let status = Arc::new(Mutex::new(SharedStatus::new()));
        let (command, receiver) = mpsc::channel();
        let worker_status = status.clone();
        let worker = thread::spawn(move || run(receiver, worker_status, chain, meter, routing));
        Self {
            status,
            command,
            worker: Some(worker),
        }
    }

    pub fn configure(&self, routing: Routing) {
        let _ = self.command.send(Command::Configure(routing));
    }

    pub fn is_capturing(&self) -> bool {
        self.status.lock().unwrap().streams.capture == StreamState::Streaming
    }

    pub fn status(&self) -> AudioStatus {
        let (mut status, devices) = {
            let shared = self.status.lock().unwrap();
            (shared.streams.clone(), shared.devices.clone())
        };
        status.devices = devices.into_iter().map(|(_, device)| device).collect();
        status.devices.sort_by(|a, b| {
            a.kind
                .cmp(&b.kind)
                .then_with(|| a.description.cmp(&b.description))
                .then_with(|| a.name.cmp(&b.name))
        });
        status
    }
}

impl Drop for AudioService {
    fn drop(&mut self) {
        let _ = self.command.send(Command::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run(
    receiver: Receiver<Command>,
    status: Arc<Mutex<SharedStatus>>,
    chain: PluginChain,
    meter: Meter,
    mut routing: Routing,
) {
    let mut session = None;
    let mut next_attempt = Instant::now();
    loop {
        if status.lock().unwrap().disconnected {
            drop(session.take());
            let mut state = status.lock().unwrap();
            state.disconnected = false;
            state.devices.clear();
        }
        let now = Instant::now();
        if session.is_none() && now >= next_attempt {
            next_attempt = now + Duration::from_secs(2);
            let processor = AudioProcessor::new(chain.clone(), meter.clone());
            match NativeSession::open(processor, status.clone()) {
                Ok(mut connected) => {
                    connected.configure(&routing);
                    session = Some(connected);
                }
                Err(error) => {
                    status.lock().unwrap().streams.connection_error = Some(error.to_string());
                }
            }
        }

        match receiver.recv_timeout(Duration::from_millis(250)) {
            Ok(Command::Configure(update)) => {
                routing = update;
                if let Some(session) = &mut session {
                    session.configure(&routing);
                }
            }
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}
