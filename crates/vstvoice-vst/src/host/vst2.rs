use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ffi::{c_ulong, c_void},
    path::Path,
    ptr,
    rc::Rc,
    slice,
};

use libloading::Library;
use vst::{
    api::{
        AEffect, DispatcherProc, GetParameterProc, HostCallbackProc, PluginFlags, ProcessProc,
        SetParameterProc, consts::VST_MAGIC,
    },
    host::OpCode as HostOp,
    plugin::{Category, OpCode},
};

use super::{
    Controls, EditorError, NativeEditor, ParameterControl, audio::Buses, c_buffer, editor_size,
    native_state,
};
use crate::{
    PluginId, PluginProcessor, PluginState,
    scan::{Metadata, vst2_entry},
    state::MAX_STATE_BYTES,
};

thread_local! {
    static OPEN_EDITORS: RefCell<HashMap<*mut AEffect, Option<(u32, u32)>>> = RefCell::default();
    static CURRENT_ID: Cell<i32> = const { Cell::new(0) };
}

pub(super) struct Instance {
    effect: *mut AEffect,
    dispatch: DispatcherProc,
    get: Option<GetParameterProc>,
    set: Option<SetParameterProc>,
    name: Option<String>,
    _library: Library,
}

impl Instance {
    pub(super) fn load(path: &Path, id: i32) -> Result<Self, String> {
        let symbol = vst2_entry(path).ok_or("The library has no VST2 entry point.")?;
        // The instance owns the library until after effClose. Calls stay on the host main thread.
        unsafe {
            let library = Library::new(path).map_err(|error| error.to_string())?;
            type Main = unsafe extern "C" fn(HostCallbackProc) -> *mut AEffect;
            let entry = library
                .get::<Main>(symbol)
                .map_err(|_| "The library has no VST2 entry point.")?;
            let effect = CURRENT_ID.with(|current| {
                let previous = current.replace(id);
                let effect = entry(host_callback);
                current.set(previous);
                effect
            });
            if effect.is_null() || (*effect).magic != VST_MAGIC {
                return Err("The library did not create a VST2 effect.".into());
            }
            // Optional C function pointers may be null, including on parameterless plugins.
            let dispatch = ptr::addr_of!((*effect).dispatcher)
                .cast::<Option<DispatcherProc>>()
                .read()
                .ok_or("The VST2 effect has no dispatcher.")?;
            let get = ptr::addr_of!((*effect).getParameter)
                .cast::<Option<GetParameterProc>>()
                .read();
            let set = ptr::addr_of!((*effect).setParameter)
                .cast::<Option<SetParameterProc>>()
                .read();
            dispatch(
                effect,
                OpCode::Initialize as i32,
                0,
                0,
                ptr::null_mut(),
                0.0,
            );
            let mut instance = Self {
                effect,
                dispatch,
                get,
                set,
                name: None,
                _library: library,
            };
            instance.name = instance
                .text(OpCode::GetEffectName, 0)
                .or_else(|| instance.text(OpCode::GetProductName, 0));
            if id != 0 && (*effect).uniqueId != id {
                return Err("The VST2 shell could not create the selected effect.".into());
            }
            Ok(instance)
        }
    }

    pub(super) fn metadata(&self) -> Vec<Metadata> {
        let vendor = self.text(OpCode::GetVendorName, 0);
        if self.dispatch(OpCode::GetCategory, 0, ptr::null_mut()) != Category::Shell as isize {
            return vec![Metadata {
                name: self.name.clone(),
                vendor,
                ..Metadata::default()
            }];
        }
        let mut entries = Vec::new();
        for _ in 0..65536 {
            let mut buffer = [0; 256];
            let id =
                self.dispatch(OpCode::ShellGetNextPlugin, 0, buffer.as_mut_ptr().cast()) as i32;
            if id == 0 {
                break;
            }
            if let Some(name) = c_buffer(&buffer) {
                entries.push(Metadata {
                    id: Some(PluginId::Vst2(id)),
                    name: Some(name),
                    vendor: vendor.clone(),
                    version: None,
                });
            }
        }
        entries
    }

    fn dispatch(&self, opcode: OpCode, value: isize, data: *mut c_void) -> isize {
        (self.dispatch)(self.effect, opcode as i32, 0, value, data, 0.0)
    }

    fn editor_rect(&self) -> Option<(u32, u32)> {
        let mut rect = ptr::null::<[i16; 4]>();
        self.dispatch(OpCode::EditorGetRect, 0, ptr::from_mut(&mut rect).cast());
        let &[top, left, bottom, right] = unsafe { rect.as_ref()? };
        editor_size(
            i64::from(right) - i64::from(left),
            i64::from(bottom) - i64::from(top),
        )
    }

    fn text(&self, opcode: OpCode, index: u32) -> Option<String> {
        let mut buffer = [0; 256];
        (self.dispatch)(
            self.effect,
            opcode as i32,
            index as i32,
            0,
            buffer.as_mut_ptr().cast(),
            0.0,
        );
        c_buffer(&buffer)
    }
}

impl Controls for Instance {
    fn prepare_audio(
        &self,
        rate: u32,
        max_frames: usize,
    ) -> Result<Box<dyn PluginProcessor>, String> {
        let (inputs, outputs, flags, replacing) = unsafe {
            let effect = self.effect;
            (
                (*effect).numInputs as usize,
                (*effect).numOutputs as usize,
                (*effect).flags,
                ptr::addr_of!((*effect).processReplacing)
                    .cast::<Option<ProcessProc>>()
                    .read(),
            )
        };
        let process = replacing
            .filter(|_| flags & PluginFlags::CAN_REPLACING.bits() != 0)
            .ok_or("The VST2 effect does not support single-precision processing.")?;
        let input = Buses::new(&[inputs], 0, max_frames)?;
        let output = Buses::new(&[outputs], 0, max_frames)?;
        (self.dispatch)(
            self.effect,
            OpCode::SetSampleRate as i32,
            0,
            0,
            ptr::null_mut(),
            rate as f32,
        );
        self.dispatch(OpCode::SetBlockSize, max_frames as isize, ptr::null_mut());
        self.dispatch(OpCode::StateChanged, 1, ptr::null_mut());
        self.dispatch(OpCode::StartProcess, 0, ptr::null_mut());
        Ok(Box::new(Processor {
            effect: self.effect,
            dispatch: self.dispatch,
            process,
            input,
            output,
        }))
    }

    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn parameters(&self) -> Vec<ParameterControl> {
        if self.get.is_none() {
            return Vec::new();
        }
        let count = unsafe { (*self.effect).numParams }.clamp(0, 65536) as u32;
        (0..count)
            .map(|id| ParameterControl {
                name: self
                    .text(OpCode::GetParameterName, id)
                    .unwrap_or_else(|| format!("Parameter {}", id + 1)),
                id,
                min: 0.0,
                max: 1.0,
                step: 0.001,
                writable: self.set.is_some(),
            })
            .collect()
    }

    fn value(&self, id: u32) -> Option<f64> {
        Some(f64::from(self.get?(self.effect, id as i32)))
    }

    fn display_value(&self, id: u32, _value: f64) -> Option<String> {
        let mut text = self.text(OpCode::GetParameterDisplay, id)?;
        if let Some(unit) = self.text(OpCode::GetParameterLabel, id) {
            text.push(' ');
            text.push_str(&unit);
        }
        Some(text)
    }

    fn set_value(&self, id: u32, value: f64) -> bool {
        let Some(set) = self.set else { return false };
        set(self.effect, id as i32, value as f32);
        true
    }

    fn capture_native_state(&self) -> Result<Option<PluginState>, String> {
        if unsafe { (*self.effect).flags } & PluginFlags::PROGRAM_CHUNKS.bits() == 0 {
            return Ok(None);
        }
        let mut data = ptr::null::<u8>();
        let size = (self.dispatch)(
            self.effect,
            OpCode::GetData as i32,
            1,
            0,
            ptr::from_mut(&mut data).cast(),
            0.0,
        );
        match size {
            0 => Ok(None),
            size if size > 0 && size as usize <= MAX_STATE_BYTES && !data.is_null() => {
                // The chunk is owned by the plugin and can be invalidated by its next call.
                let bytes = unsafe { slice::from_raw_parts(data, size as usize) }.to_vec();
                Ok(Some(native_state(bytes, None)))
            }
            _ => Err("The VST2 plugin returned an invalid state chunk.".into()),
        }
    }

    fn restore_native_state(
        &self,
        component: &[u8],
        _controller: Option<&[u8]>,
    ) -> Result<(), String> {
        if unsafe { (*self.effect).flags } & PluginFlags::PROGRAM_CHUNKS.bits() == 0 {
            return Err("The VST2 plugin no longer supports state chunks.".into());
        }
        let mut chunk = component.to_vec();
        let result = (self.dispatch)(
            self.effect,
            OpCode::SetData as i32,
            1,
            chunk.len() as isize,
            chunk.as_mut_ptr().cast(),
            0.0,
        );
        // Some VST2 effects return zero after applying the chunk.
        if result < 0 {
            return Err("The VST2 plugin could not restore its state chunk.".into());
        }
        Ok(())
    }

    fn current_program(&self) -> Option<i32> {
        let program = self.dispatch(OpCode::GetCurrentPresetNum, 0, ptr::null_mut());
        (0..unsafe { (*self.effect).numPrograms } as isize)
            .contains(&program)
            .then_some(program as i32)
    }

    fn set_program(&self, program: i32) {
        if (0..unsafe { (*self.effect).numPrograms }).contains(&program) {
            self.dispatch(OpCode::ChangePreset, program as isize, ptr::null_mut());
        }
    }

    fn poll(&self) {
        if OPEN_EDITORS.with(|editors| editors.borrow().contains_key(&self.effect)) {
            self.dispatch(OpCode::EditorIdle, 0, ptr::null_mut());
        }
    }

    fn has_no_editor(&self) -> bool {
        (unsafe { (*self.effect).flags } & PluginFlags::HAS_EDITOR.bits()) == 0
    }

    fn embed_x11(
        self: Rc<Self>,
        display: *mut c_void,
        parent: c_ulong,
    ) -> Result<Box<dyn NativeEditor>, EditorError> {
        if self.has_no_editor() {
            return Err(EditorError::NoEditor);
        }
        OPEN_EDITORS.with(|editors| {
            let mut editors = editors.borrow_mut();
            if editors.contains_key(&self.effect) {
                return Err(EditorError::from("The VST2 editor is already open."));
            }
            editors.insert(self.effect, None);
            Ok(())
        })?;
        let mut editor = Editor {
            instance: self,
            initial_size: None,
            open_reported: false,
        };
        let instance = &editor.instance;
        let before = instance.editor_rect();
        // Linux VST2 uses the X11 Window ID in ptr and may also use Display* in value.
        let opened = instance.dispatch(OpCode::EditorOpen, display as isize, parent as *mut c_void);
        let after = instance.editor_rect();
        // Some editors return zero even when they create their X11 child. The frontend checks
        // the actual child window after giving the plugin time to process its GUI events.
        editor.initial_size = after.or(before);
        editor.open_reported = opened != 0;
        Ok(Box::new(editor))
    }
}

struct Processor {
    effect: *mut AEffect,
    dispatch: DispatcherProc,
    process: ProcessProc,
    input: Buses,
    output: Buses,
}

// The main-thread instance owns AEffect and stays alive until the serialized processing
// callbacks have stopped and this processor has been dropped on the main thread.
unsafe impl Send for Processor {}

impl PluginProcessor for Processor {
    fn process(&mut self, samples: &mut [f32]) {
        self.input.prepare_input(samples);
        self.output.clear(samples.len());
        let (_, inputs) = self.input.buffers().next().unwrap();
        let (_, outputs) = self.output.buffers().next().unwrap();
        (self.process)(
            self.effect,
            inputs.cast_const().cast(),
            outputs,
            samples.len() as i32,
        );
        self.output.copy_output(samples);
    }
}

impl Drop for Processor {
    fn drop(&mut self) {
        (self.dispatch)(
            self.effect,
            OpCode::StopProcess as i32,
            0,
            0,
            ptr::null_mut(),
            0.0,
        );
        (self.dispatch)(
            self.effect,
            OpCode::StateChanged as i32,
            0,
            0,
            ptr::null_mut(),
            0.0,
        );
    }
}

struct Editor {
    instance: Rc<Instance>,
    initial_size: Option<(u32, u32)>,
    open_reported: bool,
}

impl NativeEditor for Editor {
    fn attachment_error(&self) -> &'static str {
        if self.open_reported {
            "VST2 effEditOpen succeeded, but the editor did not map an X11 child window."
        } else {
            "VST2 effEditOpen returned zero and the editor did not map an X11 child window."
        }
    }

    fn size(&self) -> Option<(u32, u32)> {
        OPEN_EDITORS
            .with(|editors| {
                editors
                    .borrow()
                    .get(&self.instance.effect)
                    .copied()
                    .flatten()
            })
            .or(self.initial_size)
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        OPEN_EDITORS.with(|editors| editors.borrow_mut().remove(&self.instance.effect));
        self.instance
            .dispatch(OpCode::EditorClose, 0, ptr::null_mut());
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        (self.dispatch)(
            self.effect,
            OpCode::Shutdown as i32,
            0,
            0,
            ptr::null_mut(),
            0.0,
        );
    }
}

extern "C" fn host_callback(
    effect: *mut AEffect,
    opcode: i32,
    index: i32,
    value: isize,
    ptr: *mut c_void,
    _opt: f32,
) -> isize {
    match HostOp::try_from(opcode) {
        Ok(HostOp::Version) => 2400,
        Ok(HostOp::CurrentId) => CURRENT_ID.with(|id| id.get() as isize),
        Ok(HostOp::GetSampleRate) => 48000,
        Ok(HostOp::GetBlockSize) => 1024,
        Ok(HostOp::SizeWindow) => OPEN_EDITORS.with(|editors| {
            match (
                editors.borrow_mut().get_mut(&effect),
                editor_size(i64::from(index), value as i64),
            ) {
                (Some(size), Some(requested)) => {
                    *size = Some(requested);
                    1
                }
                _ => 0,
            }
        }),
        Ok(HostOp::CanDo) if !ptr.is_null() => {
            let feature = unsafe { std::ffi::CStr::from_ptr(ptr.cast()) };
            isize::from(feature == c"sizeWindow" || feature == c"shellCategory")
        }
        _ => 0,
    }
}
