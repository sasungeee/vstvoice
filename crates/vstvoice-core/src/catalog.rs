use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use vstvoice_vst::{PluginDescriptor, ScanProgress, ScanReport, scan_catalog};

use crate::settings::write_atomic;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CatalogRequest {
    Startup,
    Refresh,
}

#[derive(Deserialize, Serialize)]
pub struct PluginCatalog {
    directories: Vec<PathBuf>,
    missing_directories: Vec<PathBuf>,
    pub populated_folders: Vec<PathBuf>,
    pub plugins: Vec<PluginDescriptor>,
    pub warning: Option<String>,
}

impl PluginCatalog {
    pub fn load(
        directories: Vec<PathBuf>,
        request: CatalogRequest,
        executable: Option<&Path>,
        progress: impl FnMut(ScanProgress),
    ) -> Self {
        let cache = env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::home_dir().map(|path| path.join(".cache")))
            .map(|path| path.join("VSTVoice/plugin-catalog-v1.json"));
        Self::load_with(cache.as_deref(), directories, request, |folders| {
            scan_catalog(folders, executable, progress)
        })
    }

    fn load_with(
        cache: Option<&Path>,
        directories: Vec<PathBuf>,
        request: CatalogRequest,
        scan: impl FnOnce(&[PathBuf]) -> ScanReport,
    ) -> Self {
        // Keep explicitly configured folders in the key even while a drive is offline.
        let missing_directories: Vec<_> = directories
            .iter()
            .filter(|path| !path.is_dir())
            .cloned()
            .collect();
        if request == CatalogRequest::Startup
            && let Some(bytes) = cache.and_then(|path| fs::read(path).ok())
            && let Ok(catalog) = serde_json::from_slice::<Self>(&bytes)
            && catalog.directories == directories
            && catalog.missing_directories == missing_directories
        {
            return catalog;
        }

        let report = scan(&directories);
        let warning = report.issues.first().map(|issue| {
            let mut message = format!("Could not scan {}. {}", issue.path.display(), issue.error);
            if report.issues.len() > 1 {
                message.push_str(&format!(" ({} more)", report.issues.len() - 1));
            }
            message
        });
        let mut catalog = Self {
            directories,
            missing_directories,
            populated_folders: report.plugin_folders(),
            plugins: report.plugins,
            warning,
        };
        if let Some(path) = cache
            && let Err(error) = serde_json::to_vec(&catalog)
                .map_err(io::Error::other)
                .and_then(|bytes| write_atomic(path, &bytes, false))
        {
            let message = catalog.warning.get_or_insert_with(String::new);
            if !message.is_empty() {
                message.push(' ');
            }
            message.push_str(&format!("Could not save the plugin catalog. {error}"));
        }
        catalog
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vstvoice_vst::scan_directories;

    #[test]
    fn startup_reuses_the_catalog_until_folders_change_or_refresh_is_requested() {
        let root = env::temp_dir().join(format!("vstvoice-catalog-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let cache = root.join("catalog.json");
        let effects = root.join("effects");
        fs::create_dir(&effects).unwrap();
        let folders = vec![effects.clone()];
        let load =
            |dirs, request| PluginCatalog::load_with(Some(&cache), dirs, request, scan_directories);

        assert!(
            load(folders.clone(), CatalogRequest::Startup)
                .plugins
                .is_empty()
        );
        fs::write(effects.join("Effect.clap"), []).unwrap();
        let cached = PluginCatalog::load_with(
            Some(&cache),
            folders.clone(),
            CatalogRequest::Startup,
            |_| panic!("unexpected startup scan"),
        );
        assert!(cached.plugins.is_empty());
        let refreshed = load(folders.clone(), CatalogRequest::Refresh);
        assert_eq!(refreshed.plugins.len(), 1);
        let cached = PluginCatalog::load_with(
            Some(&cache),
            folders.clone(),
            CatalogRequest::Startup,
            |_| panic!("unexpected startup scan"),
        );
        assert_eq!(cached.plugins, refreshed.plugins);
        assert_eq!(cached.populated_folders, folders);

        assert!(load(vec![], CatalogRequest::Startup).plugins.is_empty());
        assert_eq!(
            load(folders.clone(), CatalogRequest::Startup).plugins.len(),
            1
        );
        let offline = root.join("offline");
        fs::rename(&effects, &offline).unwrap();
        let disconnected = load(folders.clone(), CatalogRequest::Startup);
        assert!(disconnected.plugins.is_empty());
        assert!(disconnected.warning.is_some());
        fs::rename(offline, &effects).unwrap();
        assert_eq!(
            load(folders.clone(), CatalogRequest::Startup).plugins.len(),
            1
        );

        fs::write(&cache, b"{").unwrap();
        assert_eq!(load(folders, CatalogRequest::Startup).plugins.len(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
