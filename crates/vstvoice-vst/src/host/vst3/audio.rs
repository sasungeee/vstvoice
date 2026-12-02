use std::{cell::Cell, mem::MaybeUninit, ptr, sync::Mutex};

use ::vst3::{
    Class, ComPtr, ComWrapper,
    Steinberg::{
        Vst::{
            AudioBusBuffers, AudioBusBuffers__type0,
            BusDirections_::{kInput, kOutput},
            BusInfo,
            BusTypes_::kMain,
            IAudioProcessor, IAudioProcessorTrait, IComponent, IComponentHandler,
            IComponentHandlerTrait, IComponentTrait, IParamValueQueue, IParamValueQueueTrait,
            IParameterChanges, IParameterChangesTrait,
            MediaTypes_::kAudio,
            ParamID, ProcessData,
            ProcessModes_::kRealtime,
            ProcessSetup,
            SymbolicSampleSizes_::kSample32,
        },
        kInvalidArgument, kNotImplemented, kResultFalse, kResultOk, tresult,
    },
};

use crate::{PluginProcessor, host::audio::Buses};

const MAX_PENDING_EDITS: usize = 1024;

pub(super) struct Processor {
    processor: ComPtr<IAudioProcessor>,
    component: ComPtr<IComponent>,
    input: Buses,
    output: Buses,
    inputs: Vec<AudioBusBuffers>,
    outputs: Vec<AudioBusBuffers>,
    edits: ComWrapper<ParameterEdits>,
    changes: ComWrapper<ParameterChanges>,
}

// The endpoint serializes calls and the VST3 processor borrows the COM parameter queues
// for one block. The owning instance deactivates and drops this object on the main thread.
unsafe impl Send for Processor {}

impl Processor {
    pub fn new(
        component: ComPtr<IComponent>,
        edits: ComWrapper<ParameterEdits>,
        rate: u32,
        max_frames: usize,
    ) -> Result<Self, String> {
        let processor = component
            .cast::<IAudioProcessor>()
            .ok_or("The VST3 component has no audio processor.")?;
        unsafe {
            if processor.canProcessSampleSize(kSample32 as i32) != kResultOk {
                return Err("The VST3 plugin does not support single-precision processing.".into());
            }
            let (input, inputs) = audio_buses(&component, kInput as i32, max_frames)?;
            let (output, outputs) = audio_buses(&component, kOutput as i32, max_frames)?;
            let mut setup = ProcessSetup {
                processMode: kRealtime as i32,
                symbolicSampleSize: kSample32 as i32,
                maxSamplesPerBlock: max_frames as i32,
                sampleRate: rate.into(),
            };
            if processor.setupProcessing(&mut setup) != kResultOk
                || component.setActive(1) != kResultOk
            {
                return Err("The VST3 plugin could not activate audio processing.".into());
            }
            let start = processor.setProcessing(1);
            if start != kResultOk && start != kNotImplemented {
                component.setActive(0);
                return Err("The VST3 plugin could not start audio processing.".into());
            }
            let changes = ComWrapper::new(ParameterChanges {
                queues: (0..MAX_PENDING_EDITS)
                    .map(|_| ComWrapper::new(ParameterQueue::default()))
                    .collect(),
                count: Cell::new(0),
            });
            Ok(Self {
                processor,
                component,
                input,
                output,
                inputs,
                outputs,
                edits,
                changes,
            })
        }
    }

    fn process_data(&self, frames: i32) -> ProcessData {
        self.changes.count.set(0);
        if let Ok(mut edits) = self.edits.pending.try_lock() {
            self.changes.count.set(edits.len());
            for (queue, edit) in self.changes.queues.iter().zip(edits.drain(..)) {
                queue.point.set(edit);
            }
        }
        ProcessData {
            processMode: kRealtime as i32,
            symbolicSampleSize: kSample32 as i32,
            numSamples: frames,
            numInputs: 0,
            numOutputs: 0,
            inputs: ptr::null_mut(),
            outputs: ptr::null_mut(),
            inputParameterChanges: self
                .changes
                .as_com_ref::<IParameterChanges>()
                .unwrap()
                .as_ptr(),
            outputParameterChanges: ptr::null_mut(),
            inputEvents: ptr::null_mut(),
            outputEvents: ptr::null_mut(),
            processContext: ptr::null_mut(),
        }
    }
}

fn audio_buses(
    component: &ComPtr<IComponent>,
    direction: i32,
    max_frames: usize,
) -> Result<(Buses, Vec<AudioBusBuffers>), String> {
    let count = unsafe { component.getBusCount(kAudio as i32, direction) };
    if !(1..=256).contains(&count) {
        return Err("The VST3 plugin requires an audio input and output.".into());
    }
    let mut main = None;
    let mut layout = Vec::new();
    for index in 0..count {
        let mut info = MaybeUninit::<BusInfo>::zeroed();
        if unsafe { component.getBusInfo(kAudio as i32, direction, index, info.as_mut_ptr()) }
            != kResultOk
        {
            return Err("The VST3 plugin could not describe an audio bus.".into());
        }
        let info = unsafe { info.assume_init() };
        if info.busType == kMain as i32 {
            main.get_or_insert(index);
        }
        layout.push(info.channelCount as usize);
    }
    let main = main.unwrap_or(0);
    let buses = Buses::new(&layout, main as usize, max_frames)?;
    for index in 0..count {
        let result = unsafe {
            component.activateBus(kAudio as i32, direction, index, u8::from(index == main))
        };
        if index == main && result != kResultOk && result != kNotImplemented {
            return Err("The VST3 plugin could not activate its main audio bus.".into());
        }
    }
    let empty = AudioBusBuffers {
        numChannels: 0,
        silenceFlags: 0,
        __field0: AudioBusBuffers__type0 {
            channelBuffers32: ptr::null_mut(),
        },
    };
    Ok((buses, vec![empty; count as usize]))
}

impl Processor {
    fn process_block(&mut self, samples: &mut [f32]) -> tresult {
        self.input.prepare_input(samples);
        self.output.clear(samples.len());
        for (buffer, (count, channels)) in self
            .inputs
            .iter_mut()
            .zip(self.input.buffers())
            .chain(self.outputs.iter_mut().zip(self.output.buffers()))
        {
            buffer.numChannels = count as i32;
            buffer.silenceFlags = 0;
            buffer.__field0 = AudioBusBuffers__type0 {
                channelBuffers32: channels,
            };
        }
        let mut data = self.process_data(samples.len() as i32);
        data.numInputs = self.inputs.len() as i32;
        data.numOutputs = self.outputs.len() as i32;
        data.inputs = self.inputs.as_mut_ptr();
        data.outputs = self.outputs.as_mut_ptr();
        let result = unsafe { self.processor.process(&mut data) };
        if result == kResultOk {
            self.output.copy_output(samples);
        }
        result
    }
}

impl PluginProcessor for Processor {
    fn process(&mut self, samples: &mut [f32]) {
        self.process_block(samples);
    }

    fn flush_parameters(&mut self) -> Result<(), String> {
        if self.edits.pending.lock().unwrap().is_empty() {
            return Ok(());
        }
        // LSP VST3 ignores edits in calls without audio buffers.
        if self.process_block(&mut [0.0]) == kResultOk {
            return Ok(());
        }
        let count = self.changes.count.get();
        let mut pending = self.edits.pending.lock().unwrap();
        for (id, value) in self.changes.queues[..count]
            .iter()
            .map(|queue| queue.point.get())
        {
            if pending.len() < MAX_PENDING_EDITS && !pending.iter().any(|(key, _)| *key == id) {
                pending.push((id, value));
            }
        }
        Err("The VST3 plugin could not apply pending parameter changes.".into())
    }
}

impl Drop for Processor {
    fn drop(&mut self) {
        unsafe {
            self.processor.setProcessing(0);
            self.component.setActive(0);
        }
    }
}

#[derive(Default)]
pub(super) struct ParameterEdits {
    pending: Mutex<Vec<(ParamID, f64)>>,
}

impl ParameterEdits {
    pub fn push(&self, id: ParamID, value: f64) -> bool {
        if !value.is_finite() {
            return false;
        }
        let mut pending = self.pending.lock().unwrap();
        if let Some((_, last)) = pending.iter_mut().find(|(target, _)| *target == id) {
            *last = value;
        } else if pending.len() < MAX_PENDING_EDITS {
            pending.push((id, value));
        } else {
            return false;
        }
        true
    }
}

impl Class for ParameterEdits {
    type Interfaces = (IComponentHandler,);
}

impl IComponentHandlerTrait for ParameterEdits {
    unsafe fn beginEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }
    unsafe fn performEdit(&self, id: ParamID, value: f64) -> tresult {
        if self.push(id, value) {
            kResultOk
        } else {
            kResultFalse
        }
    }
    unsafe fn endEdit(&self, _id: ParamID) -> tresult {
        kResultOk
    }
    unsafe fn restartComponent(&self, _flags: i32) -> tresult {
        kNotImplemented
    }
}

struct ParameterChanges {
    queues: Vec<ComWrapper<ParameterQueue>>,
    count: Cell<usize>,
}

impl Class for ParameterChanges {
    type Interfaces = (IParameterChanges,);
}

impl IParameterChangesTrait for ParameterChanges {
    unsafe fn getParameterCount(&self) -> i32 {
        self.count.get() as i32
    }

    unsafe fn getParameterData(&self, index: i32) -> *mut IParamValueQueue {
        if (index as usize) < self.count.get() {
            self.queues[index as usize]
                .as_com_ref::<IParamValueQueue>()
                .unwrap()
                .as_ptr()
        } else {
            ptr::null_mut()
        }
    }

    unsafe fn addParameterData(
        &self,
        _id: *const ParamID,
        _index: *mut i32,
    ) -> *mut IParamValueQueue {
        ptr::null_mut()
    }
}

#[derive(Default)]
struct ParameterQueue {
    point: Cell<(ParamID, f64)>,
}

impl Class for ParameterQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for ParameterQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        self.point.get().0
    }
    unsafe fn getPointCount(&self) -> i32 {
        1
    }

    unsafe fn getPoint(&self, index: i32, offset: *mut i32, value: *mut f64) -> tresult {
        if index != 0 || offset.is_null() || value.is_null() {
            return kInvalidArgument;
        }
        unsafe {
            offset.write(0);
            value.write(self.point.get().1);
        }
        kResultOk
    }

    unsafe fn addPoint(&self, _offset: i32, _value: f64, _index: *mut i32) -> tresult {
        kNotImplemented
    }
}
