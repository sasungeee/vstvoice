//! Native plugin instances used on the application's main thread.

mod audio;
mod clap;
mod vst2;
mod vst3;

use std::{
    collections::HashMap,
    ffi::{c_char, c_ulong, c_void},
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::{Arc, Mutex},
};

use crate::{
    PluginDescriptor, PluginFormat, PluginId, PluginProcessor, PluginState, scan::Metadata,
    state::StateBytes,
};

#[derive(Debug)]
pub struct ParameterControl {
    pub name: String,
    pub min: f64,
    pub max: f64,
    pub step: f64,
    pub writable: bool,
    id: u32,
}

#[derive(Default)]
pub struct PluginLoader {
    clap: HashMap<PathBuf, Weak<clap::Module>>,
    vst3: HashMap<PathBuf, Weak<vst3::Module>>,
}

impl PluginLoader {
    pub fn load(&mut self, descriptor: &PluginDescriptor) -> Result<PluginInstance, String> {
        let path = binary_path(descriptor)?;
        let plugin: Rc<dyn Controls> = match descriptor.format {
            PluginFormat::Clap => {
                let module = shared_module(&mut self.clap, &path, clap::Module::load)?;
                let id = match &descriptor.id {
                    Some(PluginId::Clap(id)) => Some(id.as_str()),
                    _ => None,
                };
                Rc::new(clap::Instance::new(module, &descriptor.name, id)?)
            }
            PluginFormat::Vst2 => {
                let id = match descriptor.id {
                    Some(PluginId::Vst2(id)) => id,
                    _ => 0,
                };
                Rc::new(vst2::Instance::load(&path, id)?)
            }
            PluginFormat::Vst3 => {
                let module = shared_module(&mut self.vst3, &path, vst3::Module::load)?;
                let id = match descriptor.id {
                    Some(PluginId::Vst3(id)) => Some(id),
                    _ => None,
                };
                Rc::new(vst3::Instance::new(module, &descriptor.name, id)?)
            }
        };
        Ok(PluginInstance {
            plugin,
            audio: Arc::default(),
        })
    }
}

fn shared_module<T>(
    modules: &mut HashMap<PathBuf, Weak<T>>,
    path: &Path,
    load: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<Rc<T>, String> {
    if let Some(module) = modules.get(path).and_then(Weak::upgrade) {
        return Ok(module);
    }
    modules.retain(|_, module| module.strong_count() > 0);
    let module = Rc::new(load(path)?);
    modules.insert(path.to_owned(), Rc::downgrade(&module));
    Ok(module)
}

pub struct PluginInstance {
    plugin: Rc<dyn Controls>,
    audio: SharedAudio,
}

type SharedAudio = Arc<Mutex<Option<Box<dyn PluginProcessor>>>>;

struct AudioEndpoint {
    audio: SharedAudio,
    max_frames: usize,
}

impl PluginProcessor for AudioEndpoint {
    fn process(&mut self, samples: &mut [f32]) {
        if let Ok(mut processor) = self.audio.try_lock()
            && let Some(processor) = processor.as_mut()
        {
            for block in samples.chunks_mut(self.max_frames) {
                processor.process(block);
            }
        }
    }
}

impl Drop for PluginInstance {
    fn drop(&mut self) {
        // Wait for the last audio callback, then deactivate before releasing the native owner.
        self.audio.lock().unwrap().take();
    }
}

#[derive(Debug)]
pub enum EditorError {
    NoEditor,
    Open(String),
    Closed,
}

impl From<&str> for EditorError {
    fn from(reason: &str) -> Self {
        Self::Open(reason.into())
    }
}

impl std::fmt::Display for EditorError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoEditor => formatter.write_str("This plugin has no graphical editor."),
            Self::Open(reason) => {
                write!(formatter, "Could not open the graphical editor. {reason}")
            }
            Self::Closed => formatter.write_str("The plugin closed its graphical editor."),
        }
    }
}

pub trait NativeEditor {
    /// The editor's preferred size in X11 pixels.
    fn size(&self) -> Option<(u32, u32)>;

    /// Set an absolute content scale, where 1.0 is the original size.
    fn set_scale(&self, _scale: f64) -> bool {
        false
    }

    fn attachment_error(&self) -> &'static str {
        "The plugin did not map an X11 child window under the editor panel."
    }

    fn poll(&self) {}

    fn is_closed(&self) -> bool {
        false
    }
}

impl PluginInstance {
    pub fn processor(
        &self,
        rate: u32,
        max_frames: usize,
    ) -> Result<Box<dyn PluginProcessor>, String> {
        self.processor_with_state(rate, max_frames, None)
    }

    pub fn processor_with_state(
        &self,
        rate: u32,
        max_frames: usize,
        state: Option<&PluginState>,
    ) -> Result<Box<dyn PluginProcessor>, String> {
        let mut audio = self.audio.lock().unwrap();
        if audio.is_some() {
            return Err("The plugin already has an audio processor.".into());
        }
        if rate == 0 || !(1..=8192).contains(&max_frames) {
            return Err("Invalid plugin sample rate or block size.".into());
        }
        let restore_after_setup = self.plugin.state_requires_audio_setup();
        if let Some(state) = state.filter(|_| !restore_after_setup) {
            self.restore_state(state)?;
        }
        let processor = self.plugin.prepare_audio(rate, max_frames)?;
        if let Some(state) = state.filter(|_| restore_after_setup) {
            self.restore_state(state)?;
        }
        *audio = Some(processor);
        Ok(Box::new(AudioEndpoint {
            audio: self.audio.clone(),
            max_frames,
        }))
    }

    pub fn name(&self) -> Option<&str> {
        self.plugin.name()
    }

    pub fn parameters(&self) -> Vec<ParameterControl> {
        let _audio = self.audio.lock().unwrap();
        self.plugin.parameters()
    }

    pub fn value(&self, parameter: &ParameterControl) -> Option<f64> {
        let _audio = self.audio.lock().unwrap();
        self.plugin
            .value(parameter.id)
            .filter(|value| value.is_finite())
    }

    pub fn display_value(&self, parameter: &ParameterControl, value: f64) -> Option<String> {
        let _audio = self.audio.lock().unwrap();
        self.plugin.display_value(parameter.id, value)
    }

    pub fn set_value(&self, parameter: &ParameterControl, value: f64) -> bool {
        let _audio = self.audio.lock().unwrap();
        parameter.writable
            && value.is_finite()
            && self
                .plugin
                .set_value(parameter.id, value.clamp(parameter.min, parameter.max))
    }

    pub fn capture_state(&self) -> Result<Option<PluginState>, String> {
        let mut audio = self.audio.lock().unwrap();
        if let Some(processor) = audio.as_mut() {
            processor.flush_parameters()?;
        }
        if let Some(state) = self.plugin.capture_native_state()? {
            return Ok(Some(state));
        }
        let program = self.plugin.current_program();
        let values: Vec<_> = self
            .plugin
            .parameters()
            .into_iter()
            .filter(|parameter| parameter.writable)
            .filter_map(|parameter| {
                self.plugin
                    .value(parameter.id)
                    .filter(|value| value.is_finite())
                    .map(|value| (parameter.id, value))
            })
            .collect();
        Ok((program.is_some() || !values.is_empty())
            .then_some(PluginState::Parameters { program, values }))
    }

    fn restore_state(&self, state: &PluginState) -> Result<(), String> {
        match state {
            PluginState::Native {
                component,
                controller,
            } => self.plugin.restore_native_state(
                &component.0,
                controller.as_ref().map(|data| data.0.as_slice()),
            ),
            PluginState::Parameters { program, values } => {
                if let Some(program) = program {
                    self.plugin.set_program(*program);
                }
                let parameters: HashMap<_, _> = self
                    .plugin
                    .parameters()
                    .into_iter()
                    .filter(|parameter| parameter.writable)
                    .map(|parameter| (parameter.id, parameter))
                    .collect();
                for (id, value) in values {
                    if let Some(parameter) = parameters.get(id)
                        && value.is_finite()
                    {
                        self.plugin
                            .set_value(*id, value.clamp(parameter.min, parameter.max));
                    }
                }
                Ok(())
            }
        }
    }

    pub fn poll(&self) {
        self.plugin.poll();
    }

    /// Whether the format reports that no editor is available before creating a view.
    pub fn has_no_editor(&self) -> bool {
        let _audio = self.audio.lock().unwrap();
        self.plugin.has_no_editor()
    }

    /// # Safety
    /// The display and parent window must stay valid until the returned editor is dropped.
    pub unsafe fn embed_x11(
        &self,
        display: *mut c_void,
        parent: c_ulong,
    ) -> Result<Box<dyn NativeEditor>, EditorError> {
        self.plugin.clone().embed_x11(display, parent)
    }
}

trait Controls {
    fn prepare_audio(
        &self,
        rate: u32,
        max_frames: usize,
    ) -> Result<Box<dyn PluginProcessor>, String>;
    fn name(&self) -> Option<&str>;
    fn parameters(&self) -> Vec<ParameterControl>;
    fn value(&self, id: u32) -> Option<f64>;
    fn display_value(&self, id: u32, value: f64) -> Option<String>;
    fn set_value(&self, id: u32, value: f64) -> bool;
    fn state_requires_audio_setup(&self) -> bool {
        true
    }
    fn capture_native_state(&self) -> Result<Option<PluginState>, String> {
        Ok(None)
    }
    fn restore_native_state(
        &self,
        component: &[u8],
        controller: Option<&[u8]>,
    ) -> Result<(), String>;
    fn current_program(&self) -> Option<i32> {
        None
    }
    fn set_program(&self, _program: i32) {}
    fn poll(&self) {}
    fn has_no_editor(&self) -> bool;
    fn embed_x11(
        self: Rc<Self>,
        display: *mut c_void,
        parent: c_ulong,
    ) -> Result<Box<dyn NativeEditor>, EditorError>;
}

fn native_state(component: Vec<u8>, controller: Option<Vec<u8>>) -> PluginState {
    PluginState::Native {
        component: StateBytes(component),
        controller: controller.map(StateBytes),
    }
}

pub(super) fn metadata(descriptor: &PluginDescriptor) -> Result<Vec<Metadata>, String> {
    let path = binary_path(descriptor)?;
    match descriptor.format {
        PluginFormat::Vst2 => Ok(vst2::Instance::load(&path, 0)?.metadata()),
        PluginFormat::Vst3 => Ok(vst3::Module::load(&path)?.metadata()),
        PluginFormat::Clap => clap::Module::load(&path)?.metadata(),
    }
}

pub(super) fn binary_path(descriptor: &PluginDescriptor) -> Result<PathBuf, String> {
    let path = &descriptor.path;
    if path.is_file() {
        return Ok(path.clone());
    }
    let stem = path.file_stem().unwrap_or_default();
    let arch = match std::env::consts::ARCH {
        "x86" => "i386",
        "arm" => "armv7l",
        arch => arch,
    };
    let platform = path.join("Contents").join(format!("{arch}-linux"));
    let locations = [platform, path.clone()];
    let mut binary_name = stem.to_os_string();
    binary_name.push(".so");
    for directory in locations {
        let binary = directory.join(&binary_name);
        if binary.is_file() {
            return Ok(binary);
        }
        if let Some(name) = path.file_name() {
            let binary = directory.join(name);
            if binary.is_file() {
                return Ok(binary);
            }
        }
    }
    Err(format!(
        "No Linux plugin binary for {arch} was found in this bundle."
    ))
}

fn c_buffer(buffer: &[c_char]) -> Option<String> {
    let bytes: Vec<u8> = buffer
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| byte as u8)
        .collect();
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn editor_size(width: i64, height: i64) -> Option<(u32, u32)> {
    // X11 window dimensions are unsigned 16-bit values.
    let valid = 1..=i64::from(i16::MAX);
    (valid.contains(&width) && valid.contains(&height)).then_some((width as u32, height as u32))
}

fn ready_events(fd: i32, events: libc::c_short) -> libc::c_short {
    let mut descriptor = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    if unsafe { libc::poll(&mut descriptor, 1, 0) } > 0 {
        descriptor.revents
    } else {
        0
    }
}
