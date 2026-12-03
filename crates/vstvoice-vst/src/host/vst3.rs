mod audio;
mod message;
mod stream;

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::{c_ulong, c_void},
    mem::MaybeUninit,
    path::Path,
    ptr,
    rc::Rc,
    time::{Duration, Instant},
};

use ::vst3::{
    Class, ComPtr, ComRef, ComWrapper, Interface,
    Steinberg::{
        FUnknown, IPlugFrame, IPlugFrameTrait, IPlugView, IPlugViewContentScaleSupport,
        IPlugViewContentScaleSupportTrait, IPlugViewTrait, IPluginBaseTrait, IPluginFactory,
        IPluginFactory3, IPluginFactory3Trait, IPluginFactoryTrait,
        Linux::{
            IEventHandler, IEventHandlerTrait, IRunLoop, IRunLoopTrait, ITimerHandler,
            ITimerHandlerTrait,
        },
        PClassInfo, PFactoryInfo, TUID, ViewRect,
        Vst::{
            IComponent, IComponentHandler, IComponentTrait, IConnectionPoint,
            IConnectionPointTrait, IEditController, IEditControllerTrait, IHostApplication,
            IHostApplicationTrait, ParameterInfo,
            ParameterInfo_::ParameterFlags_::{kIsHidden, kIsReadOnly},
            String128,
        },
        kInvalidArgument, kPlatformTypeX11EmbedWindowID, kResultFalse, kResultOk, tresult,
    },
};
use libloading::os::unix::Library;

use super::{
    Controls, EditorError, NativeEditor, ParameterControl, c_buffer, editor_size, native_state,
    ready_events,
};
use crate::{PluginId, PluginProcessor, PluginState, scan::Metadata};

use self::audio::ParameterEdits;

pub(super) struct Module {
    factory: ComPtr<IPluginFactory>,
    host: ComWrapper<Host>,
    _library: EnteredLibrary,
}

struct EnteredLibrary {
    exit: unsafe extern "C" fn() -> bool,
    _library: Library,
}

impl Module {
    pub(super) fn load(path: &Path) -> Result<Self, String> {
        // The factory is released before running ModuleExit and unloading its library.
        unsafe {
            let library = Library::new(path).map_err(|error| error.to_string())?;
            let get_factory = *library
                .get::<unsafe extern "C" fn() -> *mut IPluginFactory>(b"GetPluginFactory\0")
                .map_err(|_| "The library has no VST3 factory entry point.")?;
            let enter = *library
                .get::<unsafe extern "C" fn(*mut c_void) -> bool>(b"ModuleEntry\0")
                .map_err(|_| "The VST3 library has no ModuleEntry function.")?;
            let exit = *library
                .get::<unsafe extern "C" fn() -> bool>(b"ModuleExit\0")
                .map_err(|_| "The VST3 library has no ModuleExit function.")?;
            let handle = library.into_raw();
            let library = Library::from_raw(handle);
            if !enter(handle) {
                return Err("The VST3 library could not initialize.".into());
            }
            let library = EnteredLibrary {
                exit,
                _library: library,
            };
            let factory = ComPtr::from_raw(get_factory()).ok_or("The VST3 factory is null.")?;
            let host = ComWrapper::new(Host::default());
            if let Some(factory) = factory.cast::<IPluginFactory3>() {
                let context = host.to_com_ptr::<IHostApplication>().unwrap();
                factory.setHostContext(context.as_ptr().cast());
            }
            Ok(Self {
                factory,
                host,
                _library: library,
            })
        }
    }

    pub(super) fn metadata(&self) -> Vec<Metadata> {
        let mut info = MaybeUninit::<PFactoryInfo>::zeroed();
        let vendor = unsafe {
            (self.factory.getFactoryInfo(info.as_mut_ptr()) == kResultOk)
                .then(|| c_buffer(&info.assume_init().vendor))
                .flatten()
        };
        self.effect_classes()
            .map(|(cid, name)| Metadata {
                id: Some(PluginId::Vst3(cid.map(|byte| byte as u8))),
                name,
                vendor: vendor.clone(),
                version: None,
            })
            .collect()
    }

    fn effect_classes(&self) -> impl Iterator<Item = (TUID, Option<String>)> {
        unsafe {
            (0..self.factory.countClasses().clamp(0, 65536)).filter_map(|index| {
                let mut info = MaybeUninit::<PClassInfo>::zeroed();
                if self.factory.getClassInfo(index, info.as_mut_ptr()) != kResultOk {
                    return None;
                }
                let info = info.assume_init();
                (c_buffer(&info.category).as_deref() == Some("Audio Module Class"))
                    .then(|| (info.cid, c_buffer(&info.name)))
            })
        }
    }

    fn effect_class(&self, name: &str, id: Option<[u8; 16]>) -> Option<(TUID, Option<String>)> {
        let mut classes = self.effect_classes();
        if let Some(id) = id {
            return classes.find(|(cid, _)| cid.map(|byte| byte as u8) == id);
        }
        let first = classes.next()?;
        if first.1.as_deref() == Some(name) {
            return Some(first);
        }
        classes
            .find(|(_, class_name)| class_name.as_deref() == Some(name))
            .or(Some(first))
    }

    fn create<I: Interface>(&self, class: &TUID) -> Option<ComPtr<I>> {
        let mut object = ptr::null_mut();
        unsafe {
            if self
                .factory
                .createInstance(class.as_ptr(), I::IID.as_ptr().cast(), &mut object)
                != kResultOk
            {
                return None;
            }
            ComPtr::from_raw(object.cast())
        }
    }
}

impl Drop for EnteredLibrary {
    fn drop(&mut self) {
        unsafe { (self.exit)() };
    }
}

pub(super) struct Instance {
    controller: Option<ComPtr<IEditController>>,
    separate_controller: bool,
    component: ComPtr<IComponent>,
    connections: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
    edits: ComWrapper<ParameterEdits>,
    name: Option<String>,
    editor_open: Cell<bool>,
    _module: Rc<Module>,
}

impl Instance {
    pub(super) fn new(
        module: Rc<Module>,
        name: &str,
        id: Option<[u8; 16]>,
    ) -> Result<Self, String> {
        let (class, name) = module
            .effect_class(name, id)
            .ok_or("The selected audio plugin class is missing from the VST3 factory.")?;
        let host = module.host.to_com_ptr::<IHostApplication>().unwrap();
        let component = module
            .create::<IComponent>(&class)
            .ok_or("The VST3 factory could not create the plugin.")?;
        let context = host.as_ptr().cast::<FUnknown>();
        // VST3 controllers can share the component's lifetime or require separate initialization.
        unsafe {
            if component.initialize(context) != kResultOk {
                return Err("The VST3 plugin could not initialize.".into());
            }
            let mut instance = Self {
                controller: component.cast(),
                separate_controller: false,
                component,
                connections: None,
                edits: ComWrapper::new(ParameterEdits::default()),
                name,
                editor_open: Cell::new(false),
                _module: module,
            };
            if instance.controller.is_none() {
                let mut class = [0; 16];
                if instance.component.getControllerClassId(&mut class) == kResultOk {
                    let controller = instance
                        ._module
                        .create::<IEditController>(&class)
                        .ok_or("The VST3 factory could not create the parameter controller.")?;
                    if controller.initialize(context) != kResultOk {
                        return Err("The VST3 parameter controller could not initialize.".into());
                    }
                    instance.controller = Some(controller);
                    instance.separate_controller = true;
                }
            }
            if let Some(controller) = &instance.controller {
                let handler = instance.edits.as_com_ref::<IComponentHandler>().unwrap();
                controller.setComponentHandler(handler.as_ptr());
                if instance.separate_controller
                    && let (Some(component), Some(controller)) = (
                        instance.component.cast::<IConnectionPoint>(),
                        controller.cast::<IConnectionPoint>(),
                    )
                {
                    component.connect(controller.as_ptr());
                    controller.connect(component.as_ptr());
                    instance.connections = Some((component, controller));
                }
            }
            Ok(instance)
        }
    }
}

impl Controls for Instance {
    fn prepare_audio(
        &self,
        rate: u32,
        max_frames: usize,
    ) -> Result<Box<dyn PluginProcessor>, String> {
        let processor =
            audio::Processor::new(self.component.clone(), self.edits.clone(), rate, max_frames)?;
        Ok(Box::new(processor))
    }

    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn parameters(&self) -> Vec<ParameterControl> {
        let Some(controller) = &self.controller else {
            return Vec::new();
        };
        unsafe {
            (0..controller.getParameterCount().clamp(0, 65536))
                .filter_map(|index| {
                    let mut info = MaybeUninit::<ParameterInfo>::zeroed();
                    if controller.getParameterInfo(index, info.as_mut_ptr()) != kResultOk {
                        return None;
                    }
                    let info = info.assume_init();
                    if info.flags & kIsHidden != 0 {
                        return None;
                    }
                    Some(ParameterControl {
                        id: info.id,
                        name: utf16_buffer(&info.title)
                            .unwrap_or_else(|| format!("Parameter {}", index + 1)),
                        min: 0.0,
                        max: 1.0,
                        step: if info.stepCount > 0 {
                            1.0 / f64::from(info.stepCount)
                        } else {
                            0.001
                        },
                        writable: info.flags & kIsReadOnly == 0,
                    })
                })
                .collect()
        }
    }

    fn value(&self, id: u32) -> Option<f64> {
        Some(unsafe { self.controller.as_ref()?.getParamNormalized(id) })
    }

    fn display_value(&self, id: u32, value: f64) -> Option<String> {
        let mut buffer = [0; 128];
        let result = unsafe {
            self.controller
                .as_ref()?
                .getParamStringByValue(id, value, &mut buffer)
        };
        if result == kResultOk {
            utf16_buffer(&buffer)
        } else {
            None
        }
    }

    fn set_value(&self, id: u32, value: f64) -> bool {
        let updated = self.controller.as_ref().is_some_and(|controller| unsafe {
            controller.setParamNormalized(id, value) == kResultOk
        });
        updated && self.edits.push(id, value)
    }

    fn capture_native_state(&self) -> Result<Option<PluginState>, String> {
        let Some(component) = stream::capture(|stream| unsafe { self.component.getState(stream) })?
        else {
            return Ok(None);
        };
        let controller = match &self.controller {
            Some(controller) => stream::capture(|stream| unsafe { controller.getState(stream) })?,
            None => None,
        };
        Ok(Some(native_state(component, controller)))
    }

    fn restore_native_state(
        &self,
        component: &[u8],
        controller: Option<&[u8]>,
    ) -> Result<(), String> {
        if stream::restore(component, |stream| unsafe {
            self.component.setState(stream)
        }) != kResultOk
        {
            return Err("The VST3 component could not restore its saved state.".into());
        }
        if let Some(edit) = &self.controller {
            // Some controllers do not implement component-state synchronization.
            stream::restore(component, |stream| unsafe {
                edit.setComponentState(stream)
            });
            if let Some(controller) = controller
                && stream::restore(controller, |stream| unsafe { edit.setState(stream) })
                    != kResultOk
            {
                return Err("The VST3 controller could not restore its saved state.".into());
            }
        }
        Ok(())
    }

    fn poll(&self) {
        self._module.host.poll();
    }

    fn has_no_editor(&self) -> bool {
        self.controller.is_none()
    }

    fn embed_x11(
        self: Rc<Self>,
        _display: *mut c_void,
        parent: c_ulong,
    ) -> Result<Box<dyn NativeEditor>, EditorError> {
        if self.editor_open.get() {
            return Err("The VST3 editor is already open.".into());
        }
        unsafe {
            let controller = self.controller.as_ref().ok_or(EditorError::NoEditor)?;
            let view = ComPtr::from_raw(controller.createView(c"editor".as_ptr()))
                .ok_or("VST3 IEditController::createView returned no editor view.")?;
            let platform = kPlatformTypeX11EmbedWindowID;
            if view.isPlatformTypeSupported(platform) != kResultOk {
                return Err("The VST3 editor does not support X11 embedding.".into());
            }
            let frame = ComWrapper::new(Host::default());
            view.setFrame(frame.to_com_ptr::<IPlugFrame>().unwrap().as_ptr());
            let result = view.attached(parent as *mut c_void, platform);
            if result != kResultOk {
                view.setFrame(ptr::null_mut());
                return Err(EditorError::Open(format!(
                    "VST3 IPlugView::attached rejected the X11 parent window (result {result})."
                )));
            }
            self.editor_open.set(true);
            Ok(Box::new(Editor {
                view,
                frame,
                instance: self,
            }))
        }
    }
}

struct Editor {
    view: ComPtr<IPlugView>,
    frame: ComWrapper<Host>,
    instance: Rc<Instance>,
}

impl NativeEditor for Editor {
    fn size(&self) -> Option<(u32, u32)> {
        self.frame.size.get().or_else(|| unsafe {
            let mut rect = MaybeUninit::<ViewRect>::zeroed();
            if self.view.getSize(rect.as_mut_ptr()) != kResultOk {
                return None;
            }
            view_size(&rect.assume_init())
        })
    }

    fn set_scale(&self, scale: f64) -> bool {
        self.view
            .cast::<IPlugViewContentScaleSupport>()
            .is_some_and(|view| unsafe { view.setContentScaleFactor(scale as f32) == kResultOk })
    }

    fn poll(&self) {
        self.frame.poll();
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        unsafe {
            self.view.removed();
            self.view.setFrame(ptr::null_mut());
        }
        self.instance.editor_open.set(false);
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            if let Some((component, controller)) = self.connections.take() {
                controller.disconnect(component.as_ptr());
                component.disconnect(controller.as_ptr());
            }
            if let Some(controller) = &self.controller {
                controller.setComponentHandler(ptr::null_mut());
                if self.separate_controller {
                    controller.terminate();
                }
            }
            self.component.terminate();
        }
    }
}

type Timer = (Instant, Duration, ComPtr<ITimerHandler>);

#[derive(Default)]
struct Host {
    size: Cell<Option<(u32, u32)>>,
    handlers: RefCell<HashMap<(usize, i32), ComPtr<IEventHandler>>>,
    timers: RefCell<HashMap<usize, Timer>>,
}

impl Class for Host {
    type Interfaces = (IHostApplication, IPlugFrame, IRunLoop);
}

impl Host {
    fn poll(&self) {
        let registrations: Vec<_> = self.handlers.borrow().keys().copied().collect();
        for key @ (_, fd) in registrations {
            let handler = self.handlers.borrow().get(&key).cloned();
            if let Some(handler) = handler
                && ready_events(fd, libc::POLLIN) & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)
                    != 0
            {
                unsafe { handler.onFDIsSet(fd) };
            }
        }
        let now = Instant::now();
        let due: Vec<_> = self
            .timers
            .borrow()
            .iter()
            .filter_map(|(&key, (next, _, _))| (*next <= now).then_some(key))
            .collect();
        for key in due {
            let handler =
                self.timers
                    .borrow_mut()
                    .get_mut(&key)
                    .and_then(|(next, interval, handler)| {
                        if *next > now {
                            return None;
                        }
                        *next = now + *interval;
                        Some(handler.clone())
                    });
            if let Some(handler) = handler {
                unsafe { handler.onTimer() };
            }
        }
    }
}

impl IPlugFrameTrait for Host {
    unsafe fn resizeView(&self, view: *mut IPlugView, rect: *mut ViewRect) -> tresult {
        let Some((view, size)) =
            (unsafe { ComRef::from_raw(view).zip(rect.as_ref().and_then(view_size)) })
        else {
            return kInvalidArgument;
        };
        if self.size.replace(Some(size)) != Some(size) {
            unsafe { view.onSize(rect) };
        }
        kResultOk
    }
}

impl IRunLoopTrait for Host {
    unsafe fn registerEventHandler(&self, handler: *mut IEventHandler, fd: i32) -> tresult {
        let Some(reference) = (unsafe { ComRef::from_raw(handler) }).filter(|_| fd >= 0) else {
            return kInvalidArgument;
        };
        self.handlers
            .borrow_mut()
            .insert((handler as usize, fd), reference.to_com_ptr());
        kResultOk
    }

    unsafe fn unregisterEventHandler(&self, handler: *mut IEventHandler) -> tresult {
        let mut handlers = self.handlers.borrow_mut();
        let previous_len = handlers.len();
        handlers.retain(|&(key, _), _| key != handler as usize);
        if handlers.len() < previous_len {
            kResultOk
        } else {
            kResultFalse
        }
    }

    unsafe fn registerTimer(&self, handler: *mut ITimerHandler, milliseconds: u64) -> tresult {
        let interval = Duration::from_millis(milliseconds.max(1));
        let Some((next, reference)) = Instant::now()
            .checked_add(interval)
            .zip(unsafe { ComRef::from_raw(handler) })
        else {
            return kInvalidArgument;
        };
        self.timers
            .borrow_mut()
            .insert(handler as usize, (next, interval, reference.to_com_ptr()));
        kResultOk
    }

    unsafe fn unregisterTimer(&self, handler: *mut ITimerHandler) -> tresult {
        let removed = self.timers.borrow_mut().remove(&(handler as usize));
        if removed.is_some() {
            kResultOk
        } else {
            kResultFalse
        }
    }
}

fn view_size(rect: &ViewRect) -> Option<(u32, u32)> {
    editor_size(
        i64::from(rect.right) - i64::from(rect.left),
        i64::from(rect.bottom) - i64::from(rect.top),
    )
}

impl IHostApplicationTrait for Host {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        let mut buffer = [0; 128];
        for (target, value) in buffer.iter_mut().zip("VSTVoice".encode_utf16()) {
            *target = value;
        }
        unsafe { name.write(buffer) };
        kResultOk
    }

    unsafe fn createInstance(
        &self,
        class: *mut TUID,
        iid: *mut TUID,
        object: *mut *mut c_void,
    ) -> tresult {
        unsafe { message::create_instance(class, iid, object) }
    }
}

fn utf16_buffer(buffer: &[u16]) -> Option<String> {
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    let text = String::from_utf16_lossy(&buffer[..end]);
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Write, pipe},
        os::fd::AsRawFd,
    };

    use super::*;

    #[derive(Default)]
    struct RecordingHandler {
        calls: RefCell<Vec<i32>>,
    }

    impl Class for RecordingHandler {
        type Interfaces = (IEventHandler,);
    }

    impl IEventHandlerTrait for RecordingHandler {
        unsafe fn onFDIsSet(&self, fd: i32) {
            self.calls.borrow_mut().push(fd);
        }
    }

    #[test]
    fn run_loop_dispatches_each_fd_until_handler_is_unregistered() {
        let host = Host::default();
        let recorder = ComWrapper::new(RecordingHandler::default());
        let handler = recorder.to_com_ptr::<IEventHandler>().unwrap();
        let (first, mut first_writer) = pipe().unwrap();
        let (second, mut second_writer) = pipe().unwrap();

        for fd in [first.as_raw_fd(), second.as_raw_fd()] {
            assert_eq!(
                unsafe { host.registerEventHandler(handler.as_ptr(), fd) },
                kResultOk
            );
        }
        first_writer.write_all(b"a").unwrap();
        host.poll();
        assert_eq!(recorder.calls.take(), [first.as_raw_fd()]);

        second_writer.write_all(b"b").unwrap();
        host.poll();
        let mut calls = recorder.calls.take();
        calls.sort_unstable();
        let mut expected = [first.as_raw_fd(), second.as_raw_fd()];
        expected.sort_unstable();
        assert_eq!(calls, expected);

        assert_eq!(
            unsafe { host.unregisterEventHandler(handler.as_ptr()) },
            kResultOk
        );
        host.poll();
        assert!(recorder.calls.borrow().is_empty());
        assert_eq!(
            unsafe { host.unregisterEventHandler(handler.as_ptr()) },
            kResultFalse
        );
    }
}
