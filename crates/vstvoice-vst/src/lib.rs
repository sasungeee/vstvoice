//! Format-neutral discovery, processor slots, and plugin editor contracts.

mod host;
mod scan;
mod state;

pub use host::{EditorError, NativeEditor, ParameterControl, PluginInstance, PluginLoader};
pub use scan::{
    ScanIssue, ScanProgress, ScanReport, default_directories, metadata_probe, scan_catalog,
    scan_directories,
};
pub use state::PluginState;

use std::{fmt, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub enum PluginFormat {
    Vst2,
    Vst3,
    Clap,
}

impl fmt::Display for PluginFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Vst2 => "VST2",
            Self::Vst3 => "VST3",
            Self::Clap => "CLAP",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct PluginDescriptor {
    pub path: PathBuf,
    pub format: PluginFormat,
    pub id: Option<PluginId>,
    pub name: String,
    pub vendor: Option<String>,
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Deserialize, serde::Serialize)]
pub enum PluginId {
    Vst2(i32),
    Vst3([u8; 16]),
    Clap(String),
}

#[derive(Debug, Clone)]
pub struct Parameter {
    pub id: u32,
    pub name: String,
    pub value: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorParent {
    X11(u64),
    Floating,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginError {
    UnknownParameter,
    EditorUnavailable,
}

pub trait PluginEditor: Send {
    fn open(&mut self, parent: EditorParent) -> Result<(), PluginError>;
    fn close(&mut self);
}

pub trait PluginProcessor: Send {
    /// Process mono f32 PCM in place. Implementations should avoid blocking and allocating.
    fn process(&mut self, samples: &mut [f32]);

    fn flush_parameters(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn parameters(&self) -> &[Parameter] {
        &[]
    }

    /// Set a normalized parameter in the range 0.0 to 1.0.
    fn set_parameter(&mut self, _id: u32, _value: f32) -> Result<(), PluginError> {
        Err(PluginError::UnknownParameter)
    }

    fn editor(&mut self) -> Option<&mut dyn PluginEditor> {
        None
    }
}

pub struct PluginSlot {
    descriptor: PluginDescriptor,
    bypassed: bool,
    processor: Box<dyn PluginProcessor>,
}

impl PluginSlot {
    pub fn new(descriptor: PluginDescriptor, processor: Box<dyn PluginProcessor>) -> Self {
        Self {
            descriptor,
            bypassed: false,
            processor,
        }
    }

    pub fn placeholder(descriptor: PluginDescriptor) -> Self {
        Self::new(descriptor, Box::new(Passthrough))
    }

    pub fn descriptor(&self) -> &PluginDescriptor {
        &self.descriptor
    }

    pub fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    pub fn set_bypassed(&mut self, bypassed: bool) {
        self.bypassed = bypassed;
    }

    pub fn parameters(&self) -> &[Parameter] {
        self.processor.parameters()
    }

    pub fn set_parameter(&mut self, id: u32, value: f32) -> Result<(), PluginError> {
        self.processor.set_parameter(id, value)
    }

    pub fn open_editor(&mut self, parent: EditorParent) -> Result<(), PluginError> {
        self.processor
            .editor()
            .ok_or(PluginError::EditorUnavailable)?
            .open(parent)
    }

    pub fn close_editor(&mut self) {
        if let Some(editor) = self.processor.editor() {
            editor.close();
        }
    }

    pub fn process(&mut self, samples: &mut [f32]) {
        if !self.bypassed {
            self.processor.process(samples);
        }
    }
}

impl Drop for PluginSlot {
    fn drop(&mut self) {
        self.close_editor();
    }
}

struct Passthrough;

impl PluginProcessor for Passthrough {
    fn process(&mut self, _samples: &mut [f32]) {}
}
