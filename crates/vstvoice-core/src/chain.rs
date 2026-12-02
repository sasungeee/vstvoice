use std::sync::{Arc, Mutex};

use vstvoice_vst::{EditorParent, Parameter, PluginDescriptor, PluginError, PluginSlot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotId(u64);

#[derive(Debug, Clone)]
pub struct SlotView {
    pub id: SlotId,
    pub plugin: PluginDescriptor,
    pub bypassed: bool,
    pub parameters: Vec<Parameter>,
}

#[derive(Default)]
struct Chain {
    next_id: u64,
    slots: Vec<(SlotId, PluginSlot)>,
}

#[derive(Clone, Default)]
pub struct PluginChain(Arc<Mutex<Chain>>);

impl PluginChain {
    pub fn add(&self, plugin: PluginSlot) -> SlotId {
        let mut chain = self.0.lock().unwrap();
        let id = SlotId(chain.next_id);
        chain.next_id += 1;
        chain.slots.push((id, plugin));
        id
    }

    pub fn remove(&self, id: SlotId) {
        let mut chain = self.0.lock().unwrap();
        if let Some(index) = chain.slots.iter().position(|(slot_id, _)| *slot_id == id) {
            let slot = chain.slots.remove(index);
            drop(chain);
            drop(slot);
        }
    }

    pub fn move_slot(&self, id: SlotId, destination: usize) -> bool {
        let mut chain = self.0.lock().unwrap();
        let Some(source) = chain.slots.iter().position(|(slot, _)| *slot == id) else {
            return false;
        };
        if destination >= chain.slots.len() || destination == source {
            return false;
        }
        let slot = chain.slots.remove(source);
        chain.slots.insert(destination, slot);
        true
    }

    pub fn replace(&self, id: SlotId, plugin: PluginSlot) {
        let previous = self.with_slot(id, |slot| std::mem::replace(slot, plugin));
        drop(previous);
    }

    pub fn slots(&self) -> Vec<SlotView> {
        self.0
            .lock()
            .unwrap()
            .slots
            .iter()
            .map(|(id, slot)| SlotView {
                id: *id,
                plugin: slot.descriptor().clone(),
                bypassed: slot.is_bypassed(),
                parameters: slot.parameters().to_vec(),
            })
            .collect()
    }

    pub fn set_bypassed(&self, id: SlotId, bypassed: bool) {
        self.with_slot(id, |slot| slot.set_bypassed(bypassed));
    }

    pub fn set_parameter(&self, id: SlotId, parameter: u32, value: f32) -> Result<(), PluginError> {
        self.with_slot(id, |slot| {
            slot.set_parameter(parameter, value.clamp(0.0, 1.0))
        })
        .unwrap_or(Err(PluginError::UnknownParameter))
    }

    pub fn open_editor(&self, id: SlotId, parent: EditorParent) -> Result<(), PluginError> {
        self.with_slot(id, |slot| slot.open_editor(parent))
            .unwrap_or(Err(PluginError::EditorUnavailable))
    }

    pub fn close_editor(&self, id: SlotId) {
        self.with_slot(id, PluginSlot::close_editor);
    }

    fn with_slot<R>(&self, id: SlotId, f: impl FnOnce(&mut PluginSlot) -> R) -> Option<R> {
        self.0
            .lock()
            .unwrap()
            .slots
            .iter_mut()
            .find(|(slot_id, _)| *slot_id == id)
            .map(|(_, slot)| f(slot))
    }

    pub(crate) fn process(&self, samples: &mut [f32]) {
        // Pass through this block when a control update owns the chain.
        if let Ok(mut chain) = self.0.try_lock() {
            for (_, slot) in &mut chain.slots {
                slot.process(samples);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vstvoice_vst::{PluginFormat, PluginProcessor};

    struct AddOne;

    impl PluginProcessor for AddOne {
        fn process(&mut self, samples: &mut [f32]) {
            samples.iter_mut().for_each(|sample| *sample += 1.0);
        }
    }

    struct Double;

    impl PluginProcessor for Double {
        fn process(&mut self, samples: &mut [f32]) {
            samples.iter_mut().for_each(|sample| *sample *= 2.0);
        }
    }

    #[test]
    fn bypasses_and_reenables_a_slot_in_place() {
        let chain = PluginChain::default();
        let plugin = PluginDescriptor {
            id: None,
            path: "test.clap".into(),
            format: PluginFormat::Clap,
            name: "Test".into(),
            vendor: None,
            version: None,
        };
        let first = chain.add(PluginSlot::new(plugin.clone(), Box::new(AddOne)));
        let second = chain.add(PluginSlot::new(plugin, Box::new(Double)));

        let mut samples = [0.0];
        chain.process(&mut samples);
        assert_eq!(samples, [2.0]);

        chain.set_bypassed(second, true);
        let mut samples = [0.0];
        chain.process(&mut samples);
        assert_eq!(samples, [1.0]);
        let slots = chain.slots();
        assert_eq!(
            slots.iter().map(|slot| slot.id).collect::<Vec<_>>(),
            [first, second]
        );
        assert!(!slots[0].bypassed);
        assert!(slots[1].bypassed);

        chain.set_bypassed(second, false);
        let mut samples = [0.0];
        chain.process(&mut samples);
        assert_eq!(samples, [2.0]);

        chain.remove(second);
        assert_eq!(chain.slots().len(), 1);
    }

    #[test]
    fn moves_existing_slots_and_processes_in_the_new_order() {
        let chain = PluginChain::default();
        let plugin = PluginDescriptor {
            id: None,
            path: "test.clap".into(),
            format: PluginFormat::Clap,
            name: "Test".into(),
            vendor: None,
            version: None,
        };
        let first = chain.add(PluginSlot::new(plugin.clone(), Box::new(AddOne)));
        let second = chain.add(PluginSlot::new(plugin, Box::new(Double)));
        assert!(chain.move_slot(first, 1));
        assert!(!chain.move_slot(second, 0));
        assert!(!chain.move_slot(second, 2));

        let mut samples = [0.0];
        chain.process(&mut samples);
        assert_eq!(samples, [1.0]);
        assert_eq!(
            chain.slots().iter().map(|slot| slot.id).collect::<Vec<_>>(),
            [second, first]
        );

        chain.set_bypassed(first, true);
        assert!(chain.move_slot(first, 0));
        assert!(chain.slots()[0].bypassed);
    }
}
