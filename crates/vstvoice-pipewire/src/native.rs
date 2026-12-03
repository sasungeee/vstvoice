use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    io,
    ptr::{self, NonNull},
    slice,
    sync::{Arc, Mutex, Once},
};

use vstvoice_core::{AudioProcessor, MAX_BLOCK_FRAMES, SAMPLE_RATE};

use crate::{Device, DeviceKind, Routing, SharedStatus, StreamState, graph::AudioGraph};

const CAPTURE: c_int = 0;
const SOURCE: c_int = 1;
const MONITOR: c_int = 2;

#[repr(C)]
struct Callbacks {
    capture: unsafe extern "C" fn(*mut c_void, *const f32, usize),
    render: unsafe extern "C" fn(*mut c_void, c_int, *mut f32, usize, usize),
    state: unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char),
    device: unsafe extern "C" fn(*mut c_void, u32, c_int, *const c_char, *const c_char),
    remove_device: unsafe extern "C" fn(*mut c_void, u32),
    disconnect: unsafe extern "C" fn(*mut c_void, *const c_char),
}

static CALLBACKS: Callbacks = Callbacks {
    capture,
    render,
    state,
    device,
    remove_device,
    disconnect,
};

unsafe extern "C" {
    fn vstvoice_pw_init();
    fn vstvoice_pw_open(
        callbacks: *const Callbacks,
        data: *mut c_void,
        rate: u32,
        error: *mut c_int,
    ) -> *mut c_void;
    fn vstvoice_pw_stop(session: *mut c_void);
    fn vstvoice_pw_configure(
        session: *mut c_void,
        input: *const c_char,
        output: *const c_char,
        update_capture: bool,
        update_monitor: bool,
        listening: bool,
        latency_frames: u32,
    );
}

struct Context {
    graph: AudioGraph,
    status: Arc<Mutex<SharedStatus>>,
}

pub(crate) struct NativeSession {
    handle: NonNull<c_void>,
    context: NonNull<Context>,
    routing: Option<Routing>,
}

impl NativeSession {
    pub fn open(processor: AudioProcessor, status: Arc<Mutex<SharedStatus>>) -> io::Result<Self> {
        static INIT: Once = Once::new();
        // PipeWire's process-wide initialization precedes any API calls.
        INIT.call_once(|| unsafe { vstvoice_pw_init() });
        status.lock().unwrap().streams.connection_error = None;
        let context = NonNull::from(Box::leak(Box::new(Context {
            graph: AudioGraph::new(processor),
            status,
        })));
        let mut error = 0;
        // The box remains at the same address until after the session has stopped.
        let handle = unsafe {
            vstvoice_pw_open(&CALLBACKS, context.as_ptr().cast(), SAMPLE_RATE, &mut error)
        };
        let Some(handle) = NonNull::new(handle) else {
            // A failed open has already released any C references to the context.
            unsafe { drop(Box::from_raw(context.as_ptr())) };
            return Err(io::Error::from_raw_os_error(error));
        };
        Ok(Self {
            handle,
            context,
            routing: None,
        })
    }

    pub fn configure(&mut self, routing: &Routing) {
        let update_capture = self
            .routing
            .as_ref()
            .is_none_or(|old| old.input != routing.input);
        let update_monitor = self.routing.as_ref().is_none_or(|old| {
            old.listening != routing.listening
                || (routing.listening && old.output != routing.output)
        });
        let to_c_string = |name: &Option<String>| {
            name.as_ref()
                .and_then(|value| CString::new(value.as_str()).ok())
        };
        let input = to_c_string(&routing.input);
        let output = to_c_string(&routing.output);
        let c_name =
            |name: &Option<CString>| name.as_ref().map_or(ptr::null(), |name| name.as_ptr());

        // The bridge serializes this call with callbacks and copies target names.
        unsafe {
            vstvoice_pw_configure(
                self.handle.as_ptr(),
                c_name(&input),
                c_name(&output),
                update_capture,
                update_monitor,
                routing.listening,
                routing.audio_buffer.frames(),
            );
        }
        self.routing = Some(routing.clone());
    }
}

impl Drop for NativeSession {
    fn drop(&mut self) {
        // This stops callbacks before Rust drops their context.
        unsafe {
            vstvoice_pw_stop(self.handle.as_ptr());
            drop(Box::from_raw(self.context.as_ptr()));
        }
    }
}

// The bridge serializes callbacks and borrows its aligned buffers for each call.
// A null capture buffer represents silence for the given frame count.
unsafe extern "C" fn capture(data: *mut c_void, samples: *const f32, frames: usize) {
    let context = unsafe { &mut *data.cast::<Context>() };
    if samples.is_null() {
        static SILENCE: [f32; MAX_BLOCK_FRAMES] = [0.0; MAX_BLOCK_FRAMES];
        let mut remaining = frames;
        while remaining > 0 {
            let block = remaining.min(MAX_BLOCK_FRAMES);
            context.graph.capture(&SILENCE[..block]);
            remaining -= block;
        }
    } else {
        context
            .graph
            .capture(unsafe { slice::from_raw_parts(samples, frames) });
    }
}

unsafe extern "C" fn render(
    data: *mut c_void,
    role: c_int,
    samples: *mut f32,
    frames: usize,
    capture_frames: usize,
) {
    let context = unsafe { &mut *data.cast::<Context>() };
    context.graph.render(
        role == MONITOR,
        unsafe { slice::from_raw_parts_mut(samples, frames) },
        capture_frames,
    );
}

unsafe extern "C" fn state(data: *mut c_void, role: c_int, state: c_int, error: *const c_char) {
    let context = unsafe { &mut *data.cast::<Context>() };
    let streaming = state == 3;
    if role == CAPTURE {
        if !streaming {
            context.graph.reset_capture();
        }
    } else {
        context
            .graph
            .set_output_streaming(role == MONITOR, streaming);
    }

    let state = match state {
        -1 => StreamState::Error(
            unsafe { optional_string(error) }.unwrap_or_else(|| "Stream failed".into()),
        ),
        1 => StreamState::Connecting,
        2 => StreamState::Ready,
        3 => StreamState::Streaming,
        _ => StreamState::Offline,
    };
    let mut status = context.status.lock().unwrap();
    match role {
        CAPTURE => status.streams.capture = state,
        SOURCE => status.streams.virtual_source = state,
        MONITOR => status.streams.monitor = state,
        _ => {}
    }
}

unsafe extern "C" fn device(
    data: *mut c_void,
    id: u32,
    kind: c_int,
    name: *const c_char,
    description: *const c_char,
) {
    let context = unsafe { &mut *data.cast::<Context>() };
    let Some(name) = (unsafe { optional_string(name) }) else {
        return;
    };
    let description = unsafe { optional_string(description) }.unwrap_or_else(|| name.clone());
    let mut status = context.status.lock().unwrap();
    status.devices.retain(|(device_id, _)| *device_id != id);
    status.devices.push((
        id,
        Device {
            name,
            description,
            kind: if kind == 0 {
                DeviceKind::Input
            } else {
                DeviceKind::Output
            },
        },
    ));
}

unsafe extern "C" fn remove_device(data: *mut c_void, id: u32) {
    let context = unsafe { &mut *data.cast::<Context>() };
    context
        .status
        .lock()
        .unwrap()
        .devices
        .retain(|(device_id, _)| *device_id != id);
}

unsafe extern "C" fn disconnect(data: *mut c_void, message: *const c_char) {
    let context = unsafe { &mut *data.cast::<Context>() };
    let mut status = context.status.lock().unwrap();
    status.disconnected = true;
    status.streams.connection_error = Some(
        unsafe { optional_string(message) }.unwrap_or_else(|| "Disconnected from PipeWire".into()),
    );
}

unsafe fn optional_string(value: *const c_char) -> Option<String> {
    (!value.is_null()).then(|| {
        unsafe { CStr::from_ptr(value) }
            .to_string_lossy()
            .into_owned()
    })
}
