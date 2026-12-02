use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_ulong, c_void},
    mem::MaybeUninit,
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr,
    rc::Rc,
    slice,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    thread::{self, ThreadId},
    time::{Duration, Instant},
};

use clap_sys::{
    audio_buffer::clap_audio_buffer,
    entry::clap_plugin_entry,
    events::{
        CLAP_CORE_EVENT_SPACE_ID, CLAP_EVENT_PARAM_VALUE, clap_event_header,
        clap_event_param_value, clap_input_events, clap_output_events,
    },
    ext::{
        audio_ports::{
            CLAP_AUDIO_PORT_IS_MAIN, CLAP_EXT_AUDIO_PORTS, clap_audio_port_info,
            clap_plugin_audio_ports,
        },
        gui::{
            CLAP_EXT_GUI, CLAP_WINDOW_API_X11, clap_host_gui, clap_plugin_gui, clap_window,
            clap_window_handle,
        },
        params::{
            CLAP_EXT_PARAMS, CLAP_PARAM_IS_HIDDEN, CLAP_PARAM_IS_READONLY, CLAP_PARAM_IS_STEPPED,
            clap_host_params, clap_param_info, clap_plugin_params,
        },
        posix_fd_support::{
            CLAP_EXT_POSIX_FD_SUPPORT, CLAP_POSIX_FD_ERROR, CLAP_POSIX_FD_READ,
            CLAP_POSIX_FD_WRITE, clap_host_posix_fd_support, clap_plugin_posix_fd_support,
        },
        state::{CLAP_EXT_STATE, clap_plugin_state},
        thread_check::{CLAP_EXT_THREAD_CHECK, clap_host_thread_check},
        timer_support::{
            CLAP_EXT_TIMER_SUPPORT, clap_host_timer_support, clap_plugin_timer_support,
        },
    },
    factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory},
    host::clap_host,
    plugin::{clap_plugin, clap_plugin_descriptor},
    process::{CLAP_PROCESS_ERROR, clap_process},
    stream::{clap_istream, clap_ostream},
    version::{CLAP_VERSION, clap_version_is_compatible},
};
use libloading::Library;

use super::{
    Controls, EditorError, NativeEditor, ParameterControl, audio::Buses, c_buffer, editor_size,
    native_state, ready_events,
};
use crate::{PluginId, PluginProcessor, PluginState, scan::Metadata, state::MAX_STATE_BYTES};

thread_local! {
    static AUDIO_THREAD: Cell<bool> = const { Cell::new(false) };
}

fn audio_callback<T>(call: impl FnOnce() -> T) -> T {
    AUDIO_THREAD.with(|state| {
        let previous = state.replace(true);
        let result = call();
        state.set(previous);
        result
    })
}

pub(super) struct Module {
    deinit: unsafe extern "C" fn(),
    factory: *const clap_plugin_factory,
    _library: Library,
}

impl Module {
    pub(super) fn load(path: &Path) -> Result<Self, String> {
        let plugin_path =
            CString::new(path.as_os_str().as_bytes()).map_err(|error| error.to_string())?;
        // The exported entry and factory remain valid while the library is loaded.
        unsafe {
            let library = Library::new(path).map_err(|error| error.to_string())?;
            let entry = library
                .get::<*const clap_plugin_entry>(b"clap_entry\0")
                .map_err(|_| "The library has no CLAP entry point.")?;
            let entry = (*entry).as_ref().ok_or("The CLAP entry point is null.")?;
            if !clap_version_is_compatible(entry.clap_version) {
                return Err("The CLAP version is incompatible.".into());
            }
            let init = entry.init.ok_or("The CLAP library has no init function.")?;
            let deinit = entry
                .deinit
                .ok_or("The CLAP library has no deinit function.")?;
            let factory = entry
                .get_factory
                .ok_or("The CLAP library has no factory function.")?;
            if !init(plugin_path.as_ptr()) {
                return Err("The CLAP library could not initialize.".into());
            }
            let module = Self {
                deinit,
                factory: factory(CLAP_PLUGIN_FACTORY_ID.as_ptr()).cast(),
                _library: library,
            };
            if module.factory.is_null() {
                return Err("The CLAP library has no plugin factory.".into());
            }
            Ok(module)
        }
    }

    fn descriptors(&self) -> Result<impl Iterator<Item = &clap_plugin_descriptor>, String> {
        unsafe {
            let factory = &*self.factory;
            let count = factory
                .get_plugin_count
                .ok_or("The CLAP factory cannot count plugins.")?;
            let get = factory
                .get_plugin_descriptor
                .ok_or("The CLAP factory cannot list plugins.")?;
            Ok((0..count(factory).min(65536)).filter_map(move |index| {
                let descriptor = get(factory, index).as_ref()?;
                (!descriptor.id.is_null() && clap_version_is_compatible(descriptor.clap_version))
                    .then_some(descriptor)
            }))
        }
    }

    fn descriptor(&self, name: &str, id: Option<&str>) -> Result<&clap_plugin_descriptor, String> {
        let mut descriptors = self.descriptors()?;
        unsafe {
            if let Some(id) = id {
                return descriptors
                    .find(|descriptor| CStr::from_ptr(descriptor.id).to_bytes() == id.as_bytes())
                    .ok_or_else(|| "The selected effect is missing from the CLAP factory.".into());
            }
            let first = descriptors
                .next()
                .ok_or("The CLAP factory has no compatible plugins.")?;
            Ok(std::iter::once(first)
                .chain(descriptors)
                .find(|descriptor| descriptor_text(descriptor.name).as_deref() == Some(name))
                .unwrap_or(first))
        }
    }

    pub(super) fn metadata(&self) -> Result<Vec<Metadata>, String> {
        Ok(self
            .descriptors()?
            .filter_map(|descriptor| unsafe {
                let id = CStr::from_ptr(descriptor.id).to_str().ok()?;
                Some(Metadata {
                    id: Some(PluginId::Clap(id.to_owned())),
                    name: descriptor_text(descriptor.name),
                    vendor: descriptor_text(descriptor.vendor),
                    version: descriptor_text(descriptor.version),
                })
            })
            .collect())
    }
}

unsafe fn descriptor_text(text: *const c_char) -> Option<String> {
    if text.is_null() {
        return None;
    }
    let text = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

impl Drop for Module {
    fn drop(&mut self) {
        unsafe { (self.deinit)() };
    }
}

struct HostState {
    main_thread: ThreadId,
    callback_requested: AtomicBool,
    flush_requested: AtomicBool,
    editor_open: AtomicBool,
    editor_closed: AtomicBool,
    editor_size: AtomicU32,
    active: AtomicBool,
    timers: RefCell<HashMap<u32, (Instant, Duration)>>,
    next_timer: Cell<u32>,
    fds: RefCell<HashMap<i32, u32>>,
}

pub(super) struct Instance {
    plugin: *const clap_plugin,
    destroy: unsafe extern "C" fn(*const clap_plugin),
    params: Option<clap_plugin_params>,
    name: Option<String>,
    _host: Box<clap_host>,
    state: Box<HostState>,
    _module: Rc<Module>,
}

impl Instance {
    pub(super) fn new(module: Rc<Module>, name: &str, id: Option<&str>) -> Result<Self, String> {
        let mut state = Box::new(HostState {
            main_thread: thread::current().id(),
            callback_requested: AtomicBool::new(false),
            flush_requested: AtomicBool::new(false),
            editor_open: AtomicBool::new(false),
            editor_closed: AtomicBool::new(false),
            editor_size: AtomicU32::new(0),
            active: AtomicBool::new(false),
            timers: RefCell::default(),
            next_timer: Cell::default(),
            fds: RefCell::default(),
        });
        let host = Box::new(clap_host {
            clap_version: CLAP_VERSION,
            host_data: ptr::from_mut(state.as_mut()).cast(),
            name: c"VSTVoice".as_ptr(),
            vendor: c"VSTVoice".as_ptr(),
            url: c"".as_ptr(),
            version: concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast(),
            get_extension: Some(host_extension),
            request_restart: Some(ignore_request),
            request_process: Some(ignore_request),
            request_callback: Some(request_callback),
        });
        // The plugin may retain the host pointer and call it until destroy returns.
        unsafe {
            let factory = &*module.factory;
            let create = factory
                .create_plugin
                .ok_or("The CLAP factory cannot create plugins.")?;
            let descriptor = module.descriptor(name, id)?;
            let plugin_name = descriptor_text(descriptor.name);
            let plugin = create(factory, host.as_ref(), descriptor.id);
            let api = plugin
                .as_ref()
                .ok_or("The CLAP factory could not create the plugin.")?;
            let destroy = api
                .destroy
                .ok_or("The CLAP plugin has no destroy function.")?;
            let mut instance = Self {
                plugin,
                destroy,
                params: None,
                name: plugin_name,
                _host: host,
                state,
                _module: module,
            };
            let init = api.init.ok_or("The CLAP plugin has no init function.")?;
            if !init(plugin) {
                return Err("The CLAP plugin could not initialize.".into());
            }
            instance.params = api.get_extension.and_then(|get| {
                get(plugin, CLAP_EXT_PARAMS.as_ptr())
                    .cast::<clap_plugin_params>()
                    .as_ref()
                    .copied()
            });
            Ok(instance)
        }
    }

    unsafe fn extension<T>(&self, id: &CStr) -> Option<&T> {
        unsafe {
            ((*self.plugin).get_extension?)(self.plugin, id.as_ptr())
                .cast::<T>()
                .as_ref()
        }
    }

    fn flush_parameters(&self, input: &clap_input_events) -> bool {
        let Some(flush) = self.params.and_then(|params| params.flush) else {
            return false;
        };
        let output = clap_output_events {
            ctx: ptr::null_mut(),
            try_push: Some(discard_output),
        };
        let flush = || unsafe { flush(self.plugin, input, &output) };
        if self.state.active.load(Ordering::Relaxed) {
            audio_callback(flush);
        } else {
            flush();
        }
        true
    }

    fn flush_requested_parameters(&self) {
        if self.state.flush_requested.swap(false, Ordering::Relaxed) {
            self.flush_parameters(&clap_input_events {
                ctx: ptr::null_mut(),
                size: Some(empty_input),
                get: Some(input_get),
            });
        }
    }

    fn audio_buses(
        &self,
        is_input: bool,
        max_frames: usize,
    ) -> Result<(Buses, Vec<clap_audio_buffer>), String> {
        let ports = unsafe { self.extension::<clap_plugin_audio_ports>(CLAP_EXT_AUDIO_PORTS) }
            .ok_or("The CLAP plugin does not expose audio ports.")?;
        let count = ports
            .count
            .ok_or("The CLAP plugin cannot count audio ports.")?;
        let get = ports
            .get
            .ok_or("The CLAP plugin cannot enumerate audio ports.")?;
        let count = unsafe { count(self.plugin, is_input) };
        if count > 256 {
            return Err("The CLAP plugin reports too many audio ports.".into());
        }
        let mut layout = Vec::new();
        let mut main = None;
        for index in 0..count {
            let mut info = MaybeUninit::<clap_audio_port_info>::zeroed();
            if !unsafe { get(self.plugin, index, is_input, info.as_mut_ptr()) } {
                return Err("The CLAP plugin could not describe an audio port.".into());
            }
            let info = unsafe { info.assume_init() };
            if info.flags & CLAP_AUDIO_PORT_IS_MAIN != 0 {
                main.get_or_insert(index as usize);
            }
            layout.push(info.channel_count as usize);
        }
        let buses = Buses::new(&layout, main.unwrap_or(0), max_frames)?;
        Ok((
            buses,
            vec![
                clap_audio_buffer {
                    data32: ptr::null_mut(),
                    data64: ptr::null_mut(),
                    channel_count: 0,
                    latency: 0,
                    constant_mask: 0
                };
                count as usize
            ],
        ))
    }
}

impl Controls for Instance {
    fn prepare_audio(
        &self,
        rate: u32,
        max_frames: usize,
    ) -> Result<Box<dyn PluginProcessor>, String> {
        let (input, inputs) = self.audio_buses(true, max_frames)?;
        let (output, outputs) = self.audio_buses(false, max_frames)?;
        let api = unsafe { &*self.plugin };
        let (Some(activate), Some(deactivate), Some(start), Some(stop), Some(process)) = (
            api.activate,
            api.deactivate,
            api.start_processing,
            api.stop_processing,
            api.process,
        ) else {
            return Err("The CLAP plugin is missing required audio callbacks.".into());
        };
        if !unsafe { activate(self.plugin, rate.into(), 1, max_frames as u32) } {
            return Err("The CLAP plugin could not activate audio processing.".into());
        }
        if !audio_callback(|| unsafe { start(self.plugin) }) {
            unsafe { deactivate(self.plugin) };
            return Err("The CLAP plugin could not start audio processing.".into());
        }
        self.state.active.store(true, Ordering::Relaxed);
        Ok(Box::new(Processor {
            plugin: self.plugin,
            deactivate,
            stop,
            process,
            input,
            output,
            inputs,
            outputs,
            time: 0,
        }))
    }

    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn parameters(&self) -> Vec<ParameterControl> {
        let Some(params) = self.params else {
            return Vec::new();
        };
        let (Some(count), Some(get_info)) = (params.count, params.get_info) else {
            return Vec::new();
        };
        unsafe {
            (0..count(self.plugin).min(65536))
                .filter_map(|index| {
                    let mut info = MaybeUninit::<clap_param_info>::zeroed();
                    if !get_info(self.plugin, index, info.as_mut_ptr()) {
                        return None;
                    }
                    let info = info.assume_init();
                    let range = info.max_value - info.min_value;
                    if info.flags & CLAP_PARAM_IS_HIDDEN != 0 || !range.is_finite() || range <= 0.0
                    {
                        return None;
                    }
                    Some(ParameterControl {
                        id: info.id,
                        name: c_buffer(&info.name)
                            .unwrap_or_else(|| format!("Parameter {}", index + 1)),
                        min: info.min_value,
                        max: info.max_value,
                        step: if info.flags & CLAP_PARAM_IS_STEPPED != 0 {
                            1.0
                        } else {
                            range / 1000.0
                        },
                        writable: info.flags & CLAP_PARAM_IS_READONLY == 0
                            && params.flush.is_some(),
                    })
                })
                .collect()
        }
    }

    fn value(&self, id: u32) -> Option<f64> {
        let get_value = self.params?.get_value?;
        let mut value = 0.0;
        unsafe { get_value(self.plugin, id, &mut value) }.then_some(value)
    }

    fn display_value(&self, id: u32, value: f64) -> Option<String> {
        let value_to_text = self.params?.value_to_text?;
        let mut buffer = [0; 256];
        if unsafe {
            value_to_text(
                self.plugin,
                id,
                value,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
            )
        } {
            c_buffer(&buffer)
        } else {
            None
        }
    }

    fn set_value(&self, id: u32, value: f64) -> bool {
        let event = clap_event_param_value {
            header: clap_event_header {
                size: size_of::<clap_event_param_value>() as u32,
                time: 0,
                space_id: CLAP_CORE_EVENT_SPACE_ID,
                type_: CLAP_EVENT_PARAM_VALUE,
                flags: 0,
            },
            param_id: id,
            cookie: ptr::null_mut(),
            note_id: -1,
            port_index: -1,
            channel: -1,
            key: -1,
            value,
        };
        let input = clap_input_events {
            ctx: ptr::from_ref(&event).cast_mut().cast(),
            size: Some(input_size),
            get: Some(input_get),
        };
        self.flush_parameters(&input)
    }

    fn state_requires_audio_setup(&self) -> bool {
        false
    }

    fn capture_native_state(&self) -> Result<Option<PluginState>, String> {
        self.flush_requested_parameters();
        let Some(state) = (unsafe { self.extension::<clap_plugin_state>(CLAP_EXT_STATE) }) else {
            return Ok(None);
        };
        let (Some(save), Some(_)) = (state.save, state.load) else {
            return Ok(None);
        };
        let mut output = StateOutput::default();
        let stream = clap_ostream {
            ctx: ptr::from_mut(&mut output).cast(),
            write: Some(write_state),
        };
        if !unsafe { save(self.plugin, &stream) } || output.failed {
            return Err("The CLAP plugin could not save its state.".into());
        }
        Ok(Some(native_state(output.bytes, None)))
    }

    fn restore_native_state(
        &self,
        component: &[u8],
        _controller: Option<&[u8]>,
    ) -> Result<(), String> {
        let load = unsafe { self.extension::<clap_plugin_state>(CLAP_EXT_STATE) }
            .and_then(|state| state.load)
            .ok_or("The CLAP plugin no longer supports saved state.")?;
        let mut remaining = component;
        let stream = clap_istream {
            ctx: ptr::from_mut(&mut remaining).cast(),
            read: Some(read_state),
        };
        if !unsafe { load(self.plugin, &stream) } {
            return Err("The CLAP plugin could not restore its state.".into());
        }
        Ok(())
    }

    fn poll(&self) {
        if !self.state.active.load(Ordering::Relaxed) {
            self.flush_requested_parameters();
        }
        if self.state.callback_requested.swap(false, Ordering::Relaxed)
            && let Some(callback) = unsafe { (*self.plugin).on_main_thread }
        {
            unsafe { callback(self.plugin) };
        }
        if !self.state.timers.borrow().is_empty()
            && let Some(on_timer) =
                unsafe { self.extension::<clap_plugin_timer_support>(CLAP_EXT_TIMER_SUPPORT) }
                    .and_then(|extension| extension.on_timer)
        {
            let now = Instant::now();
            let timers: Vec<_> = self
                .state
                .timers
                .borrow()
                .iter()
                .filter_map(|(&id, (next, _))| (*next <= now).then_some(id))
                .collect();
            for id in timers {
                let due =
                    self.state
                        .timers
                        .borrow_mut()
                        .get_mut(&id)
                        .is_some_and(|(next, interval)| {
                            *next = now + *interval;
                            true
                        });
                if due {
                    unsafe { on_timer(self.plugin, id) };
                }
            }
        }
        if !self.state.fds.borrow().is_empty()
            && let Some(on_fd) =
                unsafe { self.extension::<clap_plugin_posix_fd_support>(CLAP_EXT_POSIX_FD_SUPPORT) }
                    .and_then(|extension| extension.on_fd)
        {
            let fds: Vec<_> = self.state.fds.borrow().keys().copied().collect();
            for fd in fds {
                let registered = self.state.fds.borrow().get(&fd).copied();
                let Some(flags) = registered else { continue };
                let read = if flags & CLAP_POSIX_FD_READ != 0 {
                    libc::POLLIN
                } else {
                    0
                };
                let write = if flags & CLAP_POSIX_FD_WRITE != 0 {
                    libc::POLLOUT
                } else {
                    0
                };
                let events = ready_events(fd, read | write);
                let mut ready = 0;
                if events & libc::POLLIN != 0 {
                    ready |= CLAP_POSIX_FD_READ;
                }
                if events & libc::POLLOUT != 0 {
                    ready |= CLAP_POSIX_FD_WRITE;
                }
                if events & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    ready |= CLAP_POSIX_FD_ERROR;
                }
                if ready != 0 {
                    unsafe { on_fd(self.plugin, fd, ready) };
                }
            }
        }
    }

    fn has_no_editor(&self) -> bool {
        unsafe { self.extension::<clap_plugin_gui>(CLAP_EXT_GUI) }.is_none()
    }

    fn embed_x11(
        self: Rc<Self>,
        _display: *mut c_void,
        parent: c_ulong,
    ) -> Result<Box<dyn NativeEditor>, EditorError> {
        if self.state.editor_open.load(Ordering::Relaxed) {
            return Err("The CLAP editor is already open.".into());
        }
        let gui = *unsafe { self.extension::<clap_plugin_gui>(CLAP_EXT_GUI) }
            .ok_or(EditorError::NoEditor)?;
        let api = CLAP_WINDOW_API_X11.as_ptr();
        let (Some(supported), Some(create), Some(destroy), Some(set_parent), Some(show)) = (
            gui.is_api_supported,
            gui.create,
            gui.destroy,
            gui.set_parent,
            gui.show,
        ) else {
            return Err("The CLAP GUI extension is missing required embedding functions.".into());
        };
        if !unsafe { supported(self.plugin, api, false) } {
            return Err("The CLAP editor does not support X11 embedding.".into());
        }
        self.state.editor_closed.store(false, Ordering::Relaxed);
        self.state.editor_size.store(0, Ordering::Relaxed);
        self.state.editor_open.store(true, Ordering::Relaxed);
        if !unsafe { create(self.plugin, api, false) } {
            self.state.editor_open.store(false, Ordering::Relaxed);
            return Err("CLAP gui.create rejected the embedded X11 editor.".into());
        }
        let mut editor = Editor {
            instance: self,
            gui,
            destroy,
            shown: false,
        };
        let plugin = editor.instance.plugin;
        let window = clap_window {
            api,
            specific: clap_window_handle { x11: parent },
        };
        if !unsafe { set_parent(plugin, &window) } {
            return Err("CLAP gui.set_parent rejected the X11 parent window.".into());
        }
        if !unsafe { show(plugin) } {
            return Err("CLAP gui.show could not display the editor.".into());
        }
        editor.shown = true;
        Ok(Box::new(editor))
    }
}

struct Editor {
    instance: Rc<Instance>,
    gui: clap_plugin_gui,
    destroy: unsafe extern "C" fn(*const clap_plugin),
    shown: bool,
}

struct Processor {
    plugin: *const clap_plugin,
    deactivate: unsafe extern "C" fn(*const clap_plugin),
    stop: unsafe extern "C" fn(*const clap_plugin),
    process: unsafe extern "C" fn(*const clap_plugin, *const clap_process) -> i32,
    input: Buses,
    output: Buses,
    inputs: Vec<clap_audio_buffer>,
    outputs: Vec<clap_audio_buffer>,
    time: i64,
}

// The host serializes audio callbacks, keeps the plugin and its host alive, and deactivates
// it on the main thread before destroying either object.
unsafe impl Send for Processor {}

impl PluginProcessor for Processor {
    fn process(&mut self, samples: &mut [f32]) {
        self.input.prepare_input(samples);
        self.output.clear(samples.len());
        for (buffer, (count, channels)) in self.inputs.iter_mut().zip(self.input.buffers()) {
            buffer.channel_count = count as u32;
            buffer.data32 = channels;
        }
        for (buffer, (count, channels)) in self.outputs.iter_mut().zip(self.output.buffers()) {
            buffer.channel_count = count as u32;
            buffer.data32 = channels;
            buffer.constant_mask = 0;
        }
        let input = clap_input_events {
            ctx: ptr::null_mut(),
            size: Some(empty_input),
            get: Some(input_get),
        };
        let output = clap_output_events {
            ctx: ptr::null_mut(),
            try_push: Some(discard_output),
        };
        let process = clap_process {
            steady_time: self.time,
            frames_count: samples.len() as u32,
            transport: ptr::null(),
            audio_inputs: self.inputs.as_ptr(),
            audio_outputs: self.outputs.as_mut_ptr(),
            audio_inputs_count: self.inputs.len() as u32,
            audio_outputs_count: self.outputs.len() as u32,
            in_events: &input,
            out_events: &output,
        };
        self.time = self.time.saturating_add(samples.len() as i64);
        if audio_callback(|| unsafe { (self.process)(self.plugin, &process) }) != CLAP_PROCESS_ERROR
        {
            self.output.copy_output(samples);
        }
    }
}

impl Drop for Processor {
    fn drop(&mut self) {
        audio_callback(|| unsafe { (self.stop)(self.plugin) });
        unsafe { (self.deactivate)(self.plugin) };
    }
}

impl NativeEditor for Editor {
    fn size(&self) -> Option<(u32, u32)> {
        let requested = self.instance.state.editor_size.load(Ordering::Relaxed);
        if requested != 0 {
            return Some((requested >> 16, requested & 0xffff));
        }
        let mut width = 0;
        let mut height = 0;
        let get_size = self.gui.get_size?;
        if !unsafe { get_size(self.instance.plugin, &mut width, &mut height) } {
            return None;
        }
        editor_size(i64::from(width), i64::from(height))
    }

    fn set_scale(&self, scale: f64) -> bool {
        let Some(set_scale) = self.gui.set_scale else {
            return false;
        };
        self.change_size(|| unsafe { set_scale(self.instance.plugin, scale) })
    }

    fn is_closed(&self) -> bool {
        self.instance.state.editor_closed.load(Ordering::Relaxed)
    }
}

impl Editor {
    fn change_size(&self, change: impl FnOnce() -> bool) -> bool {
        let size = &self.instance.state.editor_size;
        let previous = size.swap(0, Ordering::Relaxed);
        if change() {
            true
        } else {
            let _ = size.compare_exchange(0, previous, Ordering::Relaxed, Ordering::Relaxed);
            false
        }
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        self.instance
            .state
            .editor_open
            .store(false, Ordering::Relaxed);
        unsafe {
            if self.shown
                && !self.is_closed()
                && let Some(hide) = self.gui.hide
            {
                hide(self.instance.plugin);
            }
            (self.destroy)(self.instance.plugin);
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe { (self.destroy)(self.plugin) };
    }
}

unsafe extern "C" fn input_size(_list: *const clap_input_events) -> u32 {
    1
}

unsafe extern "C" fn empty_input(_list: *const clap_input_events) -> u32 {
    0
}

unsafe extern "C" fn input_get(
    list: *const clap_input_events,
    index: u32,
) -> *const clap_event_header {
    if index == 0 {
        unsafe { (*list).ctx.cast() }
    } else {
        ptr::null()
    }
}

unsafe extern "C" fn discard_output(
    _list: *const clap_output_events,
    _event: *const clap_event_header,
) -> bool {
    true
}

unsafe extern "C" fn ignore_request(_host: *const clap_host) {}

unsafe extern "C" fn request_callback(host: *const clap_host) {
    let state = unsafe { &*(*host).host_data.cast::<HostState>() };
    state.callback_requested.store(true, Ordering::Relaxed);
}

unsafe extern "C" fn host_extension(_host: *const clap_host, id: *const c_char) -> *const c_void {
    static THREAD_CHECK: clap_host_thread_check = clap_host_thread_check {
        is_main_thread: Some(is_main_thread),
        is_audio_thread: Some(is_audio_thread),
    };
    static GUI: clap_host_gui = clap_host_gui {
        resize_hints_changed: Some(ignore_request),
        request_resize: Some(request_resize),
        request_show: Some(deny_request),
        request_hide: Some(deny_request),
        closed: Some(editor_closed),
    };
    static TIMER: clap_host_timer_support = clap_host_timer_support {
        register_timer: Some(register_timer),
        unregister_timer: Some(unregister_timer),
    };
    static FD: clap_host_posix_fd_support = clap_host_posix_fd_support {
        register_fd: Some(register_fd),
        modify_fd: Some(modify_fd),
        unregister_fd: Some(unregister_fd),
    };
    static PARAMS: clap_host_params = clap_host_params {
        rescan: Some(rescan_parameters),
        clear: Some(clear_automation),
        request_flush: Some(request_parameter_flush),
    };
    if id.is_null() {
        return ptr::null();
    }
    match unsafe { CStr::from_ptr(id) } {
        id if id == CLAP_EXT_THREAD_CHECK => ptr::from_ref(&THREAD_CHECK).cast(),
        id if id == CLAP_EXT_GUI => ptr::from_ref(&GUI).cast(),
        id if id == CLAP_EXT_TIMER_SUPPORT => ptr::from_ref(&TIMER).cast(),
        id if id == CLAP_EXT_POSIX_FD_SUPPORT => ptr::from_ref(&FD).cast(),
        id if id == CLAP_EXT_PARAMS => ptr::from_ref(&PARAMS).cast(),
        _ => ptr::null(),
    }
}

unsafe extern "C" fn rescan_parameters(_host: *const clap_host, _flags: u32) {}

unsafe extern "C" fn clear_automation(_host: *const clap_host, _id: u32, _flags: u32) {}

unsafe extern "C" fn request_parameter_flush(host: *const clap_host) {
    let state = unsafe { &*(*host).host_data.cast::<HostState>() };
    state.flush_requested.store(true, Ordering::Relaxed);
}

#[derive(Default)]
struct StateOutput {
    bytes: Vec<u8>,
    failed: bool,
}

unsafe extern "C" fn write_state(
    stream: *const clap_ostream,
    buffer: *const c_void,
    size: u64,
) -> i64 {
    let output = unsafe { &mut *(*stream).ctx.cast::<StateOutput>() };
    if size == 0 {
        return 0;
    }
    if buffer.is_null() || size > (MAX_STATE_BYTES - output.bytes.len()) as u64 {
        output.failed = true;
        return -1;
    }
    let bytes = unsafe { slice::from_raw_parts(buffer.cast(), size as usize) };
    output.bytes.extend_from_slice(bytes);
    size as i64
}

unsafe extern "C" fn read_state(
    stream: *const clap_istream,
    buffer: *mut c_void,
    size: u64,
) -> i64 {
    let remaining = unsafe { &mut *(*stream).ctx.cast::<&[u8]>() };
    let count = size.min(remaining.len() as u64) as usize;
    if count == 0 {
        return 0;
    }
    if buffer.is_null() {
        return -1;
    }
    unsafe { ptr::copy_nonoverlapping(remaining.as_ptr(), buffer.cast(), count) };
    *remaining = &remaining[count..];
    count as i64
}

unsafe extern "C" fn deny_request(_host: *const clap_host) -> bool {
    false
}

unsafe extern "C" fn request_resize(host: *const clap_host, width: u32, height: u32) -> bool {
    let state = unsafe { &*(*host).host_data.cast::<HostState>() };
    if !state.editor_open.load(Ordering::Relaxed)
        || editor_size(i64::from(width), i64::from(height)).is_none()
    {
        return false;
    }
    state
        .editor_size
        .store((width << 16) | height, Ordering::Relaxed);
    true
}

unsafe extern "C" fn editor_closed(host: *const clap_host, _was_destroyed: bool) {
    let state = unsafe { &*(*host).host_data.cast::<HostState>() };
    state.editor_closed.store(true, Ordering::Relaxed);
}

unsafe extern "C" fn register_timer(host: *const clap_host, period: u32, id: *mut u32) -> bool {
    let state = unsafe { &*(*host).host_data.cast::<HostState>() };
    if thread::current().id() != state.main_thread || id.is_null() {
        return false;
    }
    let interval = Duration::from_millis(u64::from(period.max(1)));
    let timer = state.next_timer.get();
    let Some(next) = timer.checked_add(1) else {
        return false;
    };
    state.next_timer.set(next);
    state
        .timers
        .borrow_mut()
        .insert(timer, (Instant::now() + interval, interval));
    unsafe { id.write(timer) };
    true
}

unsafe extern "C" fn unregister_timer(host: *const clap_host, id: u32) -> bool {
    let state = unsafe { &*(*host).host_data.cast::<HostState>() };
    thread::current().id() == state.main_thread && state.timers.borrow_mut().remove(&id).is_some()
}

unsafe extern "C" fn register_fd(host: *const clap_host, fd: i32, flags: u32) -> bool {
    let state = unsafe { &*(*host).host_data.cast::<HostState>() };
    if thread::current().id() != state.main_thread || fd < 0 {
        return false;
    }
    let mut fds = state.fds.borrow_mut();
    let std::collections::hash_map::Entry::Vacant(entry) = fds.entry(fd) else {
        return false;
    };
    entry.insert(flags);
    true
}

unsafe extern "C" fn modify_fd(host: *const clap_host, fd: i32, flags: u32) -> bool {
    let state = unsafe { &*(*host).host_data.cast::<HostState>() };
    if thread::current().id() != state.main_thread {
        return false;
    }
    let mut fds = state.fds.borrow_mut();
    let Some(current) = fds.get_mut(&fd) else {
        return false;
    };
    *current = flags;
    true
}

unsafe extern "C" fn unregister_fd(host: *const clap_host, fd: i32) -> bool {
    let state = unsafe { &*(*host).host_data.cast::<HostState>() };
    thread::current().id() == state.main_thread && state.fds.borrow_mut().remove(&fd).is_some()
}

unsafe extern "C" fn is_main_thread(host: *const clap_host) -> bool {
    let state = unsafe { &*(*host).host_data.cast::<HostState>() };
    thread::current().id() == state.main_thread
}

unsafe extern "C" fn is_audio_thread(_host: *const clap_host) -> bool {
    AUDIO_THREAD.get()
}
