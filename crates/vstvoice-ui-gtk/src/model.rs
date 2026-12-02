use std::{
    cell::{Cell, RefCell},
    io,
    path::PathBuf,
    rc::Rc,
    sync::mpsc::{self, Receiver, Sender, TryRecvError},
    thread,
};

use vstvoice_core::{
    ConfiguredPlugin, MAX_BLOCK_FRAMES, Meter, PluginChain, SAMPLE_RATE, Settings, SettingsStore,
    SlotId,
};
use vstvoice_pipewire::{AudioService, Routing};
use vstvoice_vst::{
    PluginDescriptor, PluginInstance, PluginLoader, PluginSlot, ScanProgress, ScanReport,
    scan_catalog,
};

enum SlotInstance {
    Deferred,
    Loaded(Rc<PluginInstance>),
    Failed(String),
}

struct ScanJob {
    revision: u64,
    folders: Vec<PathBuf>,
}

pub enum ScanUpdate {
    Progress(ScanProgress),
    Finished(ScanReport),
    Failed,
}

pub struct Model {
    pub chain: PluginChain,
    pub meter: Meter,
    pub audio: AudioService,
    pub settings: RefCell<Settings>,
    pub config_message: RefCell<Option<String>>,
    store: Option<SettingsStore>,
    request: Sender<ScanJob>,
    response: Receiver<(u64, ScanUpdate)>,
    revision: Cell<u64>,
    scan_pending: Cell<bool>,
    plugin_folders: RefCell<Option<Vec<PathBuf>>>,
    plugin_loader: RefCell<PluginLoader>,
    plugins: RefCell<Vec<(SlotId, SlotInstance)>>,
    settings_save_pending: Cell<bool>,
}

impl Model {
    pub fn new() -> Self {
        let (store, settings, config_message) = match SettingsStore::for_user() {
            Ok(store) => match store.load() {
                Ok((settings, migration_error)) => (
                    Some(store),
                    settings,
                    migration_error.map(|error| format!("Could not migrate settings. {error}")),
                ),
                Err(error) => (
                    Some(store),
                    Settings::default(),
                    Some(format!("Could not read settings. {error}")),
                ),
            },
            Err(error) => (None, Settings::default(), Some(error.to_string())),
        };

        let (request, jobs) = mpsc::channel::<ScanJob>();
        let (results, response) = mpsc::channel();
        thread::spawn(move || {
            let executable = std::env::current_exe().ok();
            while let Ok(job) = jobs.recv() {
                let job = jobs.try_iter().last().unwrap_or(job);
                let report = scan_catalog(&job.folders, executable.as_deref(), |progress| {
                    let _ = results.send((job.revision, ScanUpdate::Progress(progress)));
                });
                if results
                    .send((job.revision, ScanUpdate::Finished(report)))
                    .is_err()
                {
                    break;
                }
            }
        });

        let chain = PluginChain::default();
        let mut plugin_loader = PluginLoader::default();
        let plugins = settings
            .plugin_chain
            .iter()
            .map(|slot| load_slot(&chain, &mut plugin_loader, slot))
            .collect();
        let meter = Meter::default();
        let audio = AudioService::start(chain.clone(), meter.clone(), routing(&settings));

        Self {
            chain,
            meter,
            audio,
            store,
            settings: RefCell::new(settings),
            config_message: RefCell::new(config_message),
            request,
            response,
            revision: Cell::new(0),
            scan_pending: Cell::new(false),
            plugin_folders: RefCell::new(None),
            plugin_loader: RefCell::new(plugin_loader),
            plugins: RefCell::new(plugins),
            settings_save_pending: Cell::new(false),
        }
    }

    pub fn scan(&self) {
        let revision = self.revision.get() + 1;
        self.revision.set(revision);
        self.scan_pending.set(true);
        let _ = self.request.send(ScanJob {
            revision,
            folders: self.settings.borrow().plugin_scan_directories(),
        });
    }

    pub fn scan_update(&self) -> Option<ScanUpdate> {
        if !self.scan_pending.get() {
            return None;
        }
        let mut latest = None;
        loop {
            match self.response.try_recv() {
                Ok((revision, update)) if revision == self.revision.get() => match update {
                    ScanUpdate::Finished(report) => {
                        self.scan_pending.set(false);
                        self.plugin_folders.replace(Some(report.plugin_folders()));
                        return Some(ScanUpdate::Finished(report));
                    }
                    update => latest = Some(update),
                },
                Ok(_) => {}
                Err(TryRecvError::Empty) => return latest,
                Err(TryRecvError::Disconnected) => {
                    self.scan_pending.set(false);
                    return Some(ScanUpdate::Failed);
                }
            }
        }
    }

    pub fn plugin_folders(&self) -> Option<Vec<PathBuf>> {
        self.plugin_folders.borrow().clone()
    }

    pub fn is_scanning(&self) -> bool {
        self.scan_pending.get()
    }

    pub fn save(&self, change: impl FnOnce(&mut Settings)) -> io::Result<bool> {
        let old = self.settings.borrow();
        let mut current = old.clone();
        change(&mut current);
        if current == *old {
            return Ok(false);
        }
        self.write_settings(&current)?;
        let folders_changed = current.plugin_directories != old.plugin_directories
            || current.excluded_default_plugin_directories
                != old.excluded_default_plugin_directories;
        let routes_changed = current.input_device != old.input_device
            || current.output_device != old.output_device
            || current.audio_buffer != old.audio_buffer;
        drop(old);
        if routes_changed {
            self.audio.configure(routing(&current));
        }
        self.settings.replace(current);
        if folders_changed {
            self.scan();
        }
        Ok(true)
    }

    pub fn add_plugin(&self, descriptor: PluginDescriptor) -> SlotId {
        let configured = ConfiguredPlugin {
            plugin: descriptor,
            bypassed: false,
            state: None,
        };
        let (id, instance) = load_slot(
            &self.chain,
            &mut self.plugin_loader.borrow_mut(),
            &configured,
        );
        self.plugins.borrow_mut().push((id, instance));
        let mut settings = self.settings.borrow_mut();
        settings.plugin_chain.push(configured);
        self.save_session_settings(&settings);
        id
    }

    pub fn set_plugin_enabled(&self, slot: SlotId, enabled: bool) -> bool {
        let Some(index) = self.plugin_index(slot) else {
            return false;
        };
        let mut settings = self.settings.borrow_mut();
        let configured = &mut settings.plugin_chain[index];
        configured.bypassed = !enabled;
        let needs_load =
            enabled && matches!(self.plugins.borrow()[index].1, SlotInstance::Deferred);
        if needs_load {
            let (plugin, instance) = create_slot(&mut self.plugin_loader.borrow_mut(), configured);
            self.chain.replace(slot, plugin);
            self.plugins.borrow_mut()[index].1 = instance;
        } else {
            self.chain.set_bypassed(slot, !enabled);
        }
        self.save_session_settings(&settings);
        needs_load
    }

    pub fn plugin_instance(&self, slot: SlotId) -> Result<Rc<PluginInstance>, String> {
        let Some(index) = self.plugin_index(slot) else {
            return Err("The selected plugin slot is unavailable.".into());
        };
        match &self.plugins.borrow()[index].1 {
            SlotInstance::Deferred => Err("Enable this Windows plugin to load it.".into()),
            SlotInstance::Loaded(instance) => Ok(instance.clone()),
            SlotInstance::Failed(error) => Err(error.clone()),
        }
    }

    pub fn loaded_plugin(&self, slot: SlotId) -> Option<Rc<PluginInstance>> {
        self.plugin_instance(slot).ok()
    }

    pub fn remove_plugin(&self, slot: SlotId) {
        let Some(index) = self.plugin_index(slot) else {
            return;
        };
        self.chain.remove(slot);
        let (_, instance) = self.plugins.borrow_mut().remove(index);
        drop(instance);
        let mut settings = self.settings.borrow_mut();
        settings.plugin_chain.remove(index);
        self.save_session_settings(&settings);
    }

    pub fn move_plugin(&self, slot: SlotId, destination: usize) -> bool {
        let Some(source) = self.plugin_index(slot) else {
            return false;
        };
        if !self.chain.move_slot(slot, destination) {
            return false;
        }
        let mut plugins = self.plugins.borrow_mut();
        let instance = plugins.remove(source);
        plugins.insert(destination, instance);
        let mut settings = self.settings.borrow_mut();
        let configured = settings.plugin_chain.remove(source);
        settings.plugin_chain.insert(destination, configured);
        self.save_session_settings(&settings);
        true
    }

    fn plugin_index(&self, slot: SlotId) -> Option<usize> {
        self.plugins.borrow().iter().position(|(id, _)| *id == slot)
    }

    pub fn save_plugin_states(&self, selected: Option<SlotId>) {
        if self.store.is_none() {
            return;
        }
        let mut settings = self.settings.borrow_mut();
        let plugins = self.plugins.borrow();
        let mut changed = self.settings_save_pending.get();
        let mut capture_error = None;
        for ((id, instance), configured) in plugins.iter().zip(&mut settings.plugin_chain) {
            if selected.is_some_and(|slot| slot != *id) {
                continue;
            }
            let SlotInstance::Loaded(instance) = instance else {
                continue;
            };
            match instance.capture_state() {
                Ok(Some(state)) if configured.state.as_ref() != Some(&state) => {
                    configured.state = Some(state);
                    changed = true;
                }
                Err(error) => {
                    capture_error.get_or_insert_with(|| {
                        format!(
                            "Could not save {} settings. {error}",
                            configured.plugin.name
                        )
                    });
                }
                _ => {}
            }
        }
        if changed {
            self.save_session_settings(&settings);
        }
        if !self.settings_save_pending.get()
            && let Some(error) = capture_error
        {
            self.config_message.replace(Some(error));
        }
    }

    fn save_session_settings(&self, settings: &Settings) {
        let result = self.write_settings(settings);
        self.settings_save_pending.set(result.is_err());
        if let Err(error) = result {
            self.config_message
                .replace(Some(format!("Could not save settings. {error}")));
        }
    }

    fn write_settings(&self, settings: &Settings) -> io::Result<()> {
        if let Some(store) = &self.store {
            store.save(settings)?;
            self.settings_save_pending.set(false);
            self.config_message.borrow_mut().take();
        }
        Ok(())
    }

    pub fn poll_plugins(&self) {
        for (_, instance) in self.plugins.borrow().iter() {
            if let SlotInstance::Loaded(instance) = instance {
                instance.poll();
            }
        }
    }

    pub fn toggle_listening(&self) {
        let mut settings = self.settings.borrow_mut();
        settings.listening = !settings.listening;
        self.audio.configure(routing(&settings));
        self.save_session_settings(&settings);
    }
}

fn load_slot(
    chain: &PluginChain,
    loader: &mut PluginLoader,
    configured: &ConfiguredPlugin,
) -> (SlotId, SlotInstance) {
    let (slot, instance) = create_slot(loader, configured);
    (chain.add(slot), instance)
}

fn create_slot(
    loader: &mut PluginLoader,
    configured: &ConfiguredPlugin,
) -> (PluginSlot, SlotInstance) {
    let plugin = &configured.plugin;
    let (mut slot, instance) = if configured.bypassed && plugin.is_wine_bridge() {
        (
            PluginSlot::placeholder(plugin.clone()),
            SlotInstance::Deferred,
        )
    } else {
        match loader.load(plugin).and_then(|instance| {
            let processor = instance.processor_with_state(
                SAMPLE_RATE,
                MAX_BLOCK_FRAMES,
                configured.state.as_ref(),
            )?;
            Ok((instance, processor))
        }) {
            Ok((instance, processor)) => (
                PluginSlot::new(plugin.clone(), processor),
                SlotInstance::Loaded(Rc::new(instance)),
            ),
            Err(error) => (
                PluginSlot::placeholder(plugin.clone()),
                SlotInstance::Failed(error),
            ),
        }
    };
    slot.set_bypassed(configured.bypassed);
    (slot, instance)
}

fn routing(settings: &Settings) -> Routing {
    Routing {
        input: settings.input_device.clone(),
        output: settings.output_device.clone(),
        listening: settings.listening,
        audio_buffer: settings.audio_buffer,
    }
}
