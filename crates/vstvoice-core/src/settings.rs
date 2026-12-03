use std::{
    env, fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};
use vstvoice_vst::{PluginDescriptor, PluginState};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ConfiguredPlugin {
    pub plugin: PluginDescriptor,
    #[serde(default)]
    pub bypassed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<PluginState>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub enum AudioBuffer {
    Frames128,
    #[default]
    Frames256,
    Frames512,
    Frames1024,
}

impl AudioBuffer {
    pub const ALL: [Self; 4] = [
        Self::Frames128,
        Self::Frames256,
        Self::Frames512,
        Self::Frames1024,
    ];

    pub fn frames(self) -> u32 {
        match self {
            Self::Frames128 => 128,
            Self::Frames256 => 256,
            Self::Frames512 => 512,
            Self::Frames1024 => 1024,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct Settings {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub listening: bool,
    pub audio_buffer: AudioBuffer,
    pub show_all_plugin_folders: bool,
    pub plugin_directories: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub excluded_default_plugin_directories: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugin_chain: Vec<ConfiguredPlugin>,
}

impl Settings {
    pub fn plugin_scan_directories(&self) -> Vec<PathBuf> {
        let mut defaults = vstvoice_vst::default_directories();
        defaults.retain(|path| path.is_dir());
        self.merge_plugin_directories(defaults)
    }

    pub fn visible_plugin_directories(&self, populated: &[PathBuf]) -> Vec<PathBuf> {
        self.filter_plugin_directories(
            self.merge_plugin_directories(vstvoice_vst::default_directories()),
            populated,
        )
    }

    fn filter_plugin_directories(
        &self,
        mut directories: Vec<PathBuf>,
        populated: &[PathBuf],
    ) -> Vec<PathBuf> {
        if !self.show_all_plugin_folders {
            directories
                .retain(|path| self.plugin_directories.contains(path) || populated.contains(path));
        }
        directories
    }

    fn merge_plugin_directories(&self, mut defaults: Vec<PathBuf>) -> Vec<PathBuf> {
        defaults.retain(|path| !self.excluded_default_plugin_directories.contains(path));
        for path in &self.plugin_directories {
            if !defaults.contains(path) {
                defaults.push(path.clone());
            }
        }
        defaults
    }

    pub fn add_plugin_directory(&mut self, path: PathBuf) {
        self.excluded_default_plugin_directories
            .retain(|excluded| excluded != &path);
        if !self.plugin_directories.contains(&path) {
            self.plugin_directories.push(path);
        }
    }

    pub fn remove_plugin_directory(&mut self, path: &Path) {
        self.plugin_directories.retain(|folder| folder != path);
        if !self
            .excluded_default_plugin_directories
            .iter()
            .any(|folder| folder == path)
            && vstvoice_vst::default_directories()
                .iter()
                .any(|folder| folder == path)
        {
            self.excluded_default_plugin_directories
                .push(path.to_owned());
        }
    }
}

pub struct SettingsStore {
    path: PathBuf,
    legacy_path: PathBuf,
}

impl SettingsStore {
    pub fn for_user() -> io::Result<Self> {
        let config_home = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::home_dir().map(|path| path.join(".config")))
            .ok_or_else(|| io::Error::other("Could not find a user configuration directory"))?;

        Ok(Self::in_config_home(&config_home))
    }

    fn in_config_home(config_home: &Path) -> Self {
        Self {
            path: config_home.join("VSTVoice/settings.json"),
            legacy_path: config_home.join("vstvoice/settings.json"),
        }
    }

    /// Returns the loaded settings and any error encountered while copying legacy settings.
    pub fn load(&self) -> io::Result<(Settings, Option<io::Error>)> {
        fn read(path: &Path) -> io::Result<Settings> {
            serde_json::from_slice(&fs::read(path)?).map_err(io::Error::other)
        }

        match read(&self.path) {
            Ok(settings) => return Ok((settings, None)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let settings = match read(&self.legacy_path) {
            Ok(settings) => settings,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((Settings::default(), None));
            }
            Err(error) => return Err(error),
        };
        match self.write(&settings, true) {
            Ok(()) => Ok((settings, None)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                read(&self.path).map(|settings| (settings, None))
            }
            Err(error) => Ok((settings, Some(error))),
        }
    }

    pub fn save(&self, settings: &Settings) -> io::Result<()> {
        self.write(settings, false)
    }

    fn write(&self, settings: &Settings, create_only: bool) -> io::Result<()> {
        let mut bytes = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
        bytes.push(b'\n');
        write_atomic(&self.path, &bytes, create_only)
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8], create_only: bool) -> io::Result<()> {
    static TEMP_ID: AtomicU64 = AtomicU64::new(0);

    let directory = path.parent().unwrap();
    fs::create_dir_all(directory)?;
    let temporary = directory.join(format!(
        ".vstvoice.{}.{}.tmp",
        std::process::id(),
        TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;

    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        if create_only {
            fs::hard_link(&temporary, path)
        } else {
            fs::rename(&temporary, path)
        }
    })();
    if create_only || result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use vstvoice_vst::{PluginFormat, PluginId};

    struct TestConfig(PathBuf);

    impl TestConfig {
        fn new() -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let path = env::temp_dir().join(format!(
                "vstvoice-config-{}-{}",
                std::process::id(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestConfig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn merges_default_folders_with_legacy_settings_and_remembers_exclusions() {
        let defaults = vec![
            PathBuf::from("/default/clap"),
            PathBuf::from("/default/vst3"),
        ];
        let mut settings: Settings =
            serde_json::from_str(r#"{"plugin_directories":["/custom/plugins","/default/vst3"]}"#)
                .unwrap();
        assert_eq!(
            settings.merge_plugin_directories(defaults.clone()),
            ["/default/clap", "/default/vst3", "/custom/plugins"].map(PathBuf::from)
        );
        settings
            .excluded_default_plugin_directories
            .push(defaults[0].clone());
        let saved = serde_json::to_string(&settings).unwrap();
        let reloaded: Settings = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            reloaded.merge_plugin_directories(defaults),
            ["/default/vst3", "/custom/plugins"].map(PathBuf::from)
        );
    }

    #[test]
    fn keeps_empty_manually_added_folders_visible_and_remembers_the_filter() {
        let [populated, empty, manual] =
            ["/default/vst3", "/default/clap", "/custom/plugins"].map(PathBuf::from);
        let defaults = vec![populated.clone(), empty.clone()];
        let populated_folders = std::slice::from_ref(&populated);
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        settings.add_plugin_directory(manual.clone());
        let visible = |settings: &Settings| {
            settings.filter_plugin_directories(
                settings.merge_plugin_directories(defaults.clone()),
                populated_folders,
            )
        };
        assert_eq!(visible(&settings), [populated.clone(), manual.clone()]);

        settings.show_all_plugin_folders = true;
        let saved = serde_json::to_string(&settings).unwrap();
        let mut reloaded: Settings = serde_json::from_str(&saved).unwrap();
        assert_eq!(
            visible(&reloaded),
            [populated.clone(), empty.clone(), manual.clone()]
        );

        reloaded.add_plugin_directory(empty.clone());
        reloaded.remove_plugin_directory(&manual);
        reloaded.show_all_plugin_folders = false;
        assert_eq!(visible(&reloaded), [populated, empty]);
    }

    #[test]
    fn copies_legacy_settings_and_prefers_the_new_location_on_subsequent_loads() {
        let config = TestConfig::new();
        let store = SettingsStore::in_config_home(&config.0);
        let legacy = r#"{"input_device":"original-mic","plugin_directories":["/effects"]}"#;
        fs::create_dir(store.legacy_path.parent().unwrap()).unwrap();
        fs::write(&store.legacy_path, legacy).unwrap();

        let (mut settings, migration_error) = store.load().unwrap();
        assert!(migration_error.is_none());
        assert_eq!(settings.input_device.as_deref(), Some("original-mic"));
        assert!(!settings.listening);
        assert_eq!(settings.audio_buffer, AudioBuffer::Frames256);
        assert_eq!(settings.plugin_directories, [PathBuf::from("/effects")]);
        let migrated = fs::read(config.0.join("VSTVoice/settings.json")).unwrap();
        assert_eq!(
            serde_json::from_slice::<Settings>(&migrated).unwrap(),
            settings
        );

        settings.input_device = Some("new-mic".into());
        settings.listening = true;
        settings.audio_buffer = AudioBuffer::Frames128;
        store.save(&settings).unwrap();
        let (reloaded, migration_error) = store.load().unwrap();
        assert!(migration_error.is_none());
        assert_eq!(reloaded, settings);
        assert_eq!(fs::read_to_string(&store.legacy_path).unwrap(), legacy);
    }

    #[test]
    fn saves_chain_order_bypass_and_settings_for_individual_instances() {
        let config = TestConfig::new();
        let store = SettingsStore::in_config_home(&config.0);
        let plugin = PluginDescriptor {
            path: "/effects/test.clap".into(),
            format: PluginFormat::Clap,
            id: Some(PluginId::Clap("test.effect".into())),
            name: "Test Effect".into(),
            vendor: None,
            version: None,
        };
        let settings = Settings {
            plugin_chain: vec![
                ConfiguredPlugin {
                    plugin: plugin.clone(),
                    bypassed: true,
                    state: Some(PluginState::Parameters {
                        program: None,
                        values: vec![(7, 0.75)],
                    }),
                },
                ConfiguredPlugin {
                    plugin,
                    bypassed: false,
                    state: None,
                },
            ],
            ..Settings::default()
        };

        store.save(&settings).unwrap();
        let (reloaded, migration_error) = store.load().unwrap();
        assert!(migration_error.is_none());
        assert_eq!(reloaded, settings);
    }
}
