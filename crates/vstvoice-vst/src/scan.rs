use std::{
    collections::HashSet,
    env,
    ffi::{CString, OsString, c_char, c_int},
    fs,
    io::{self, Read},
    os::{
        fd::OwnedFd,
        unix::{ffi::OsStrExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{PluginDescriptor, PluginFormat, PluginId, host};

const PROBE_ARG: &str = "--vstvoice-plugin-metadata";
const PROBE_PREFIX: &str = "\nVSTVoice metadata: ";

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Metadata {
    pub id: Option<PluginId>,
    pub name: Option<String>,
    pub vendor: Option<String>,
    pub version: Option<String>,
}

impl ScanReport {
    /// Read native metadata in a separate process so a broken plugin cannot stop the scan.
    pub fn read_native_metadata(&mut self, executable: &Path) {
        self.read_native_metadata_with_progress(executable, |_, _| {});
    }

    fn read_native_metadata_with_progress(
        &mut self,
        executable: &Path,
        mut progress: impl FnMut(usize, usize),
    ) {
        let mut plugins = Vec::new();
        let total = self.plugins.len();
        progress(0, total);
        for (index, plugin) in self.plugins.drain(..).enumerate() {
            let entries = (plugin.id.is_none() && !plugin.is_wine_bridge())
                .then(|| probe(executable, &plugin))
                .flatten();
            if let Some(entries) = entries {
                let mut seen = HashSet::new();
                plugins.extend(entries.into_iter().filter_map(|metadata| {
                    if !seen.insert(metadata.id.clone()) {
                        return None;
                    }
                    Some(PluginDescriptor {
                        id: metadata.id,
                        name: metadata.name.unwrap_or_else(|| plugin.name.clone()),
                        vendor: metadata.vendor.or_else(|| plugin.vendor.clone()),
                        version: metadata.version.or_else(|| plugin.version.clone()),
                        ..plugin.clone()
                    })
                }));
            } else {
                plugins.push(plugin);
            }
            progress(index + 1, total);
        }
        self.plugins = plugins;
        sort_plugins(&mut self.plugins);
    }
}

fn probe(executable: &Path, plugin: &PluginDescriptor) -> Option<Vec<Metadata>> {
    const MAX_OUTPUT: usize = 4 * 1024 * 1024;
    let (mut reader, writer) = UnixStream::pair().ok()?;
    reader.set_nonblocking(true).ok()?;
    let mut child = Command::new(executable)
        .args([PROBE_ARG, &plugin.format.to_string(), &plugin.name])
        .arg(&plugin.path)
        .stdin(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut output = Vec::new();
    loop {
        let status = child.try_wait();
        let remaining = MAX_OUTPUT - output.len();
        let read = (&mut reader)
            .take(remaining as u64)
            .read_to_end(&mut output);
        if output.len() == MAX_OUTPUT
            || read.is_err_and(|error| error.kind() != io::ErrorKind::WouldBlock)
        {
            break;
        }
        match status {
            Ok(Some(status)) if status.success() => {
                let output = String::from_utf8_lossy(&output);
                let (_, payload) = output.rsplit_once(PROBE_PREFIX)?;
                return serde_json::from_str(payload.lines().next()?).ok();
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// Handle the scanner's subprocess invocation before starting the application.
pub fn metadata_probe(mut args: impl Iterator<Item = OsString>) -> Option<bool> {
    if args.next()? != PROBE_ARG {
        return None;
    }
    let mut run = || -> Option<()> {
        let format = match args.next()?.to_str()? {
            "VST2" => PluginFormat::Vst2,
            "VST3" => PluginFormat::Vst3,
            "CLAP" => PluginFormat::Clap,
            _ => return None,
        };
        let descriptor = PluginDescriptor {
            format,
            id: None,
            name: args.next()?.into_string().ok()?,
            path: args.next()?.into(),
            vendor: None,
            version: None,
        };
        if descriptor.is_wine_bridge() {
            return None;
        }
        let metadata = host::metadata(&descriptor).ok()?;
        println!("{PROBE_PREFIX}{}", serde_json::to_string(&metadata).ok()?);
        Some(())
    };
    Some(run().is_some())
}

impl PluginDescriptor {
    pub fn is_wine_bridge(&self) -> bool {
        unsafe extern "C" {
            fn vstvoice_is_wine_bridge(path: *const c_char) -> c_int;
        }
        host::binary_path(self)
            .ok()
            .and_then(|path| CString::new(path.as_os_str().as_bytes()).ok())
            .is_some_and(|path| unsafe { vstvoice_is_wine_bridge(path.as_ptr()) != 0 })
    }
}

pub(super) fn vst2_entry(path: &Path) -> Option<&'static [u8]> {
    unsafe extern "C" {
        fn vstvoice_vst2_entry(path: *const c_char) -> c_int;
    }
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    match unsafe { vstvoice_vst2_entry(path.as_ptr()) } {
        1 => Some(b"VSTPluginMain\0"),
        2 => Some(b"main\0"),
        _ => None,
    }
}

pub fn default_directories() -> Vec<PathBuf> {
    let home = env::home_dir();
    let executable = env::current_exe().ok();
    let common = standard_directories(home.as_deref());
    let candidates = directory_candidates(home.as_deref(), executable.as_deref(), |name| {
        env::var_os(name)
    });
    let mut seen = HashSet::new();
    common
        .into_iter()
        .map(|path| path.canonicalize().unwrap_or(path))
        .chain(
            candidates
                .into_iter()
                .filter_map(|path| path.canonicalize().ok().filter(|path| path.is_dir())),
        )
        .filter(|path| seen.insert(path.clone()))
        .collect()
}

const PLUGIN_FOLDERS: [&str; 5] = ["clap", "vst3", "vst", "vst2", "lxvst"];

fn standard_directories(home: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = home {
        paths.extend(PLUGIN_FOLDERS.map(|name| home.join(format!(".{name}"))));
    }
    for base in [
        "/usr/lib",
        "/usr/lib64",
        "/usr/local/lib",
        "/usr/local/lib64",
    ] {
        paths.extend(PLUGIN_FOLDERS.map(|name| Path::new(base).join(name)));
    }
    paths
}

fn directory_candidates(
    home: Option<&Path>,
    executable: Option<&Path>,
    variable: impl Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    let plugin_folders = |base: &Path| PLUGIN_FOLDERS.map(|name| base.join(name));
    let mut candidates = Vec::new();
    if let Some(home) = home {
        candidates.extend(plugin_folders(&home.join(".local/lib")));
        candidates.extend(plugin_folders(&home.join(".local/lib64")));
        candidates.extend(plugin_folders(
            &home.join(".local/lib").join(linux_multiarch_directory()),
        ));
        candidates.extend(plugin_folders(&home.join(".nix-profile/lib")));
    }
    for base in [
        "/app/lib",
        "/app/extensions/Plugins",
        "/app/extensions/Plugins/LSP",
        "/run/current-system/sw/lib",
    ] {
        candidates.extend(plugin_folders(Path::new(base)));
    }
    let multiarch = linux_multiarch_directory();
    for base in ["/usr/lib", "/usr/local/lib"] {
        candidates.extend(plugin_folders(&Path::new(base).join(&multiarch)));
    }

    if let Some(directory) = executable.and_then(Path::parent) {
        candidates.push(directory.join("vst3"));
    }
    for name in [
        "CLAP_PATH",
        "VST_PATH",
        "VST2_PATH",
        "LXVST_PATH",
        "VST3_PATH",
    ] {
        if let Some(paths) = variable(name) {
            candidates.extend(env::split_paths(&paths).filter(|path| path.is_absolute()));
        }
    }
    candidates
}

fn linux_multiarch_directory() -> String {
    // Debian library tuples omit the Rust target's vendor and use different names for some CPUs.
    let (arch, abi) = match env::consts::ARCH {
        "x86" => ("i386", "gnu"),
        "x86_64" if cfg!(target_pointer_width = "32") => ("x86_64", "gnux32"),
        "arm" if cfg!(target_abi = "eabihf") => ("arm", "gnueabihf"),
        "arm" => ("arm", "gnueabi"),
        "powerpc64" if cfg!(target_endian = "little") => ("powerpc64le", "gnu"),
        "mips64" if cfg!(target_endian = "little") => ("mips64el", "gnuabi64"),
        "mips64" => ("mips64", "gnuabi64"),
        "mips" if cfg!(target_endian = "little") => ("mipsel", "gnu"),
        arch => (arch, "gnu"),
    };
    format!("{arch}-linux-{abi}")
}

#[derive(Debug)]
pub struct ScanIssue {
    pub path: PathBuf,
    pub error: io::Error,
}

#[derive(Debug, Default)]
pub struct ScanReport {
    pub plugins: Vec<PluginDescriptor>,
    pub issues: Vec<ScanIssue>,
    modules_by_folder: Vec<(PathBuf, HashSet<PathBuf>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanProgress {
    Folders { completed: usize, total: usize },
    Modules { completed: usize, total: usize },
}

pub fn scan_catalog(
    directories: &[PathBuf],
    executable: Option<&Path>,
    mut progress: impl FnMut(ScanProgress),
) -> ScanReport {
    let mut report = scan_directories_with_progress(directories, |completed, total| {
        progress(ScanProgress::Folders { completed, total });
    });
    if let Some(executable) = executable {
        report.read_native_metadata_with_progress(executable, |completed, total| {
            progress(ScanProgress::Modules { completed, total });
        });
    }
    report
}

impl ScanReport {
    pub fn plugin_folders(&self) -> Vec<PathBuf> {
        let plugins: HashSet<_> = self.plugins.iter().map(|plugin| &plugin.path).collect();
        self.modules_by_folder
            .iter()
            .filter(|(_, modules)| modules.iter().any(|module| plugins.contains(module)))
            .map(|(folder, _)| folder.clone())
            .collect()
    }
}

/// Discover candidates without loading or executing plugin binaries.
pub fn scan_directories(directories: &[PathBuf]) -> ScanReport {
    scan_directories_with_progress(directories, |_, _| {})
}

fn scan_directories_with_progress(
    directories: &[PathBuf],
    mut progress: impl FnMut(usize, usize),
) -> ScanReport {
    let mut report = ScanReport::default();
    let mut plugins = HashSet::new();

    let total = directories.len();
    progress(0, total);
    for (index, folder) in directories.iter().rev().enumerate() {
        let modules = scan_folder(folder, &mut plugins, &mut report);
        report.modules_by_folder.push((folder.clone(), modules));
        progress(index + 1, total);
    }
    report.modules_by_folder.reverse();
    sort_plugins(&mut report.plugins);
    report
}

fn scan_folder(
    folder: &Path,
    plugins: &mut HashSet<PathBuf>,
    report: &mut ScanReport,
) -> HashSet<PathBuf> {
    let mut visited = HashSet::new();
    let mut modules = HashSet::new();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let result = directory.canonicalize().and_then(|path| {
            if visited.insert(path.clone()) {
                fs::read_dir(path).map(Some)
            } else {
                Ok(None)
            }
        });
        match result {
            Ok(Some(entries)) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => {
                            if let Some(module) =
                                inspect(&entry.path(), &mut pending, plugins, report)
                            {
                                modules.insert(module);
                            }
                        }
                        Err(error) => report.issues.push(ScanIssue {
                            path: directory.clone(),
                            error,
                        }),
                    }
                }
            }
            Ok(None) => {}
            Err(error) => report.issues.push(ScanIssue {
                path: directory,
                error,
            }),
        }
    }

    modules
}

fn sort_plugins(plugins: &mut [PluginDescriptor]) {
    plugins.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.path.cmp(&right.path))
    });
}

fn inspect(
    path: &Path,
    pending: &mut Vec<PathBuf>,
    plugins: &mut HashSet<PathBuf>,
    report: &mut ScanReport,
) -> Option<PathBuf> {
    let metadata = match path.metadata() {
        Ok(metadata) => metadata,
        Err(error) => {
            report.issues.push(ScanIssue {
                path: path.to_path_buf(),
                error,
            });
            return None;
        }
    };

    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    let format = match extension.as_str() {
        "vst" | "vst2" if metadata.is_file() || metadata.is_dir() => Some(PluginFormat::Vst2),
        "so" if metadata.is_file() => Some(PluginFormat::Vst2),
        "vst3" if metadata.is_file() || metadata.is_dir() => Some(PluginFormat::Vst3),
        "clap" if metadata.is_file() || metadata.is_dir() => Some(PluginFormat::Clap),
        _ => None,
    };

    if let Some(format) = format {
        match path.canonicalize() {
            Ok(canonical) if !plugins.contains(&canonical) => {
                let plugin = describe(path, canonical.clone(), format);
                if format != PluginFormat::Vst2
                    || host::binary_path(&plugin)
                        .ok()
                        .and_then(|path| vst2_entry(&path))
                        .is_some()
                {
                    report.plugins.push(plugin);
                    plugins.insert(canonical.clone());
                    return Some(canonical);
                }
            }
            Ok(canonical) => return Some(canonical),
            Err(error) => report.issues.push(ScanIssue {
                path: path.to_path_buf(),
                error,
            }),
        }
    } else if metadata.is_dir() {
        pending.push(path.to_path_buf());
    }
    None
}

fn describe(path: &Path, canonical: PathBuf, format: PluginFormat) -> PluginDescriptor {
    let metadata = (format == PluginFormat::Vst3)
        .then(|| read_vst3_info(&canonical))
        .flatten();

    let field = |value: &serde_json::Value, key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.is_empty() && !text.contains('\0'))
            .map(str::to_owned)
    };

    PluginDescriptor {
        id: None,
        name: metadata
            .as_ref()
            .and_then(|value| field(value, "Name"))
            .unwrap_or_else(|| {
                path.file_stem()
                    .unwrap_or(path.as_os_str())
                    .to_string_lossy()
                    .into()
            }),
        vendor: metadata
            .as_ref()
            .and_then(|value| value.get("Factory Info"))
            .and_then(|factory| field(factory, "Vendor")),
        version: metadata.as_ref().and_then(|value| field(value, "Version")),
        path: canonical,
        format,
    }
}

fn read_vst3_info(bundle: &Path) -> Option<serde_json::Value> {
    const MAX_INFO_BYTES: u64 = 1024 * 1024;
    let path = bundle.join("Contents/Resources/moduleinfo.json");
    let metadata = path.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_INFO_BYTES {
        return None;
    }

    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_INFO_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_INFO_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        time::SystemTime,
    };

    struct TestDirectory(PathBuf);

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn compile_library(path: &Path, source: &str, soname: Option<&str>) {
        use std::io::Write;

        let mut compiler = Command::new("cc")
            .args(soname.map(|name| format!("-Wl,-soname,{name}")))
            .args(["-shared", "-fPIC", "-x", "c", "-", "-o"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        compiler
            .stdin
            .take()
            .unwrap()
            .write_all(source.as_bytes())
            .unwrap();
        assert!(compiler.wait().unwrap().success());
    }

    #[test]
    fn searches_linux_plugin_locations_and_absolute_environment_paths() {
        let home = Some(Path::new("/home/user"));
        let mut candidates = standard_directories(home);
        candidates.extend(directory_candidates(
            home,
            Some(Path::new("/opt/VSTVoice/vstvoice")),
            |name| Some(format!("relative/{name}:/plugins/{name}:/more/{name}:").into()),
        ));

        for path in [
            "/home/user/.clap",
            "/home/user/.local/lib/vst2",
            "/home/user/.local/lib64/clap",
            "/home/user/.nix-profile/lib/vst3",
            "/usr/lib/vst",
            "/usr/lib64/vst3",
            "/usr/local/lib/lxvst",
            "/usr/local/lib64/clap",
            "/app/extensions/Plugins/vst3",
            "/app/extensions/Plugins/LSP/clap",
            "/app/lib/clap",
            "/run/current-system/sw/lib/vst3",
            "/opt/VSTVoice/vst3",
            "/plugins/CLAP_PATH",
            "/plugins/VST_PATH",
            "/plugins/VST2_PATH",
            "/plugins/LXVST_PATH",
            "/plugins/VST3_PATH",
            "/more/VST_PATH",
        ] {
            assert!(candidates.contains(&PathBuf::from(path)), "{path}");
        }
        let multiarch = linux_multiarch_directory();
        assert!(candidates.contains(&Path::new("/usr/lib").join(&multiarch).join("vst3")));
        assert!(
            candidates.contains(
                &Path::new("/home/user/.local/lib")
                    .join(multiarch)
                    .join("vst3")
            )
        );
        assert!(candidates.iter().all(|path| path.is_absolute()));
    }

    #[test]
    fn discovers_formats_without_entering_bundles_or_following_cycles() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        let root = TestDirectory(std::env::temp_dir().join(format!(
            "vstvoice-scan-{}-{}",
            std::process::id(),
            unique.as_nanos()
        )));
        let bundle = root.0.join("Effect.vst3/Contents/Resources");
        fs::create_dir_all(&bundle).unwrap();
        fs::write(
            bundle.join("moduleinfo.json"),
            r#"{"Name":"Studio Effect","Version":"1.0","Factory Info":{"Vendor":"Studio"}}"#,
        )
        .unwrap();
        let export = "void VSTPluginMain(void) {}";
        compile_library(&bundle.join("internal.so"), export, None);
        compile_library(&root.0.join("voice.so"), export, None);
        compile_library(
            &root.0.join("legacy.so"),
            "int main(void) { return 0; }",
            None,
        );
        compile_library(
            &root.0.join("libgstvoice.so"),
            "void gst_plugin_voice_get_desc(void) {}",
            None,
        );
        compile_library(
            &root.0.join("hidden.so"),
            "__attribute__((visibility(\"hidden\"))) void VSTPluginMain(void) {}",
            None,
        );
        fs::write(root.0.join("invalid.so"), b"VSTPluginMain").unwrap();
        fs::write(root.0.join("voice.clap"), []).unwrap();
        symlink(&root.0, root.0.join("cycle")).unwrap();

        let report = scan_directories(&[root.0.clone(), root.0.join("cycle")]);

        assert!(report.issues.is_empty());
        assert_eq!(report.plugins.len(), 4);
        let vst3 = report
            .plugins
            .iter()
            .find(|item| item.format == PluginFormat::Vst3)
            .unwrap();
        assert_eq!(vst3.name, "Studio Effect");
        assert_eq!(vst3.vendor.as_deref(), Some("Studio"));
        let vst2: Vec<_> = report
            .plugins
            .iter()
            .filter(|item| item.format == PluginFormat::Vst2)
            .map(|item| item.name.as_str())
            .collect();
        assert_eq!(vst2, ["legacy", "voice"]);
        assert!(
            report
                .plugins
                .iter()
                .any(|item| item.format == PluginFormat::Clap)
        );
    }

    #[test]
    fn reports_only_search_folders_with_catalog_plugins() {
        let root = TestDirectory(
            std::env::temp_dir().join(format!("vstvoice-folders-{}", std::process::id())),
        );
        let vst2 = root.0.join(".vst");
        let vst3 = root.0.join(".vst3");
        let nested = vst3.join("vendor");
        let empty = root.0.join(".vst2");
        let external = root.0.join("external");
        for directory in [&vst2, &nested, &empty, &external] {
            fs::create_dir_all(directory).unwrap();
        }
        compile_library(
            &external.join("voice.so"),
            "void VSTPluginMain(void) {}",
            None,
        );
        symlink(external.join("voice.so"), vst2.join("voice.so")).unwrap();
        fs::create_dir(nested.join("Effect.vst3")).unwrap();
        fs::write(empty.join("readme.txt"), []).unwrap();
        symlink(&vst3, nested.join("cycle")).unwrap();

        let folders = [vst2, empty, vst3, nested];
        let mut report = scan_directories(&folders);

        assert!(report.issues.is_empty());
        assert_eq!(report.plugins.len(), 2);
        assert_eq!(
            report.plugin_folders(),
            [0, 2, 3].map(|index| folders[index].clone())
        );

        report
            .plugins
            .retain(|plugin| plugin.format == PluginFormat::Vst2);
        assert_eq!(report.plugin_folders(), [folders[0].clone()]);
    }

    #[test]
    fn discovers_renamed_wine_wrappers_without_probing_them() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        let root = TestDirectory(std::env::temp_dir().join(format!(
            "vstvoice-bridges-{}-{}",
            std::process::id(),
            unique.as_nanos()
        )));
        fs::create_dir(&root.0).unwrap();
        let export = "void VSTPluginMain(void) {}";
        compile_library(&root.0.join("Linux Effect.so"), export, None);
        compile_library(
            &root.0.join("Windows Effect.so"),
            export,
            Some("libyabridge-chainloader-vst2.so"),
        );

        let probe = root.0.join("probe");
        fs::write(
            &probe,
            "#!/bin/sh\nprintf '\\nVSTVoice metadata: [{\"name\":\"Probed %s\"}]\\n' \"$3\"\n",
        )
        .unwrap();
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o700)).unwrap();
        let mut updates = Vec::new();
        let report = scan_catalog(std::slice::from_ref(&root.0), Some(&probe), |update| {
            updates.push(update);
        });
        assert_eq!(
            updates,
            [
                ScanProgress::Folders {
                    completed: 0,
                    total: 1
                },
                ScanProgress::Folders {
                    completed: 1,
                    total: 1
                },
                ScanProgress::Modules {
                    completed: 0,
                    total: 2
                },
                ScanProgress::Modules {
                    completed: 1,
                    total: 2
                },
                ScanProgress::Modules {
                    completed: 2,
                    total: 2
                },
            ]
        );
        let [native, bridge] = report.plugins.as_slice() else {
            panic!("expected both effects in the catalog");
        };
        assert_eq!(native.name, "Probed Linux Effect");
        assert_eq!(bridge.name, "Windows Effect");
        assert!(bridge.is_wine_bridge());
        assert!(!native.is_wine_bridge());
    }

    #[test]
    fn enumerates_vst2_shell_and_restores_state_for_the_selected_effect() {
        let unique = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap();
        let root = TestDirectory(std::env::temp_dir().join(format!(
            "vstvoice-shell-{}-{}",
            std::process::id(),
            unique.as_nanos()
        )));
        let bundle = root.0.join("effects.vst");
        fs::create_dir_all(&bundle).unwrap();
        compile_library(
            &bundle.join("effects.so"),
            r#"
                #include <stdint.h>
                #include <string.h>

                typedef struct Effect Effect;
                typedef intptr_t (*Dispatch)(Effect *, int32_t, int32_t, intptr_t, void *, float);
                typedef void (*Process)(Effect *, const float **, float **, int32_t);
                struct Effect {
                    int32_t magic;
                    Dispatch dispatch;
                    void (*process)(void);
                    void (*set)(Effect *, int32_t, float);
                    float (*get)(Effect *, int32_t);
                    int32_t programs, params, inputs, outputs, flags;
                    intptr_t reserved[2];
                    int32_t delay, qualities[2];
                    float ratio;
                    void *object, *user;
                    int32_t id;
                    int32_t version;
                    Process process_replacing;
                    void (*process_double)(void);
                    char future[56];
                };

                static int next;
                static float gain;
                static int configured;

                static float get_gain(Effect *effect, int32_t index) { return gain; }
                static void set_gain(Effect *effect, int32_t index, float value) { gain = value; }

                static intptr_t dispatch(Effect *effect, int32_t op, int32_t index,
                                         intptr_t value, void *data, float opt) {
                    switch (op) {
                        case 0: gain = 0.5f; configured = 0; return 1;
                        case 8: strcpy(data, "Gain"); return 1;
                        case 10: configured = opt > 0; return 1;
                        case 23:
                            if (index != 1) return 0;
                            *(void **)data = &gain;
                            return sizeof(gain);
                        case 24:
                            if (!configured || index != 1 || value != sizeof(gain)) return -1;
                            memcpy(&gain, data, sizeof(gain));
                            return 0;
                        case 35: return effect->id == 0 ? 10 : 1;
                        case 45:
                            if (effect->id != 0)
                                strcpy(data, effect->id == 101 ? "Mono Effect" : "Stereo Effect");
                            return 1;
                        case 47: strcpy(data, "Fixture VST"); return 1;
                        case 70:
                            if (++next > 2) return 0;
                            strcpy(data, next == 1 ? "Mono Effect" : "Stereo Effect");
                            return 100 + next;
                        default: return 0;
                    }
                }

                static void process(Effect *effect, const float **inputs, float **outputs,
                                    int32_t frames) {
                    for (int32_t i = 0; i < frames; ++i) {
                        outputs[0][i] = 4 * gain * inputs[0][i];
                        outputs[1][i] = 8 * gain * inputs[1][i];
                    }
                }

                Effect *VSTPluginMain(Dispatch host) {
                    static Effect shell = { .magic = 0x56737450, .dispatch = dispatch };
                    static Effect mono = { .magic = 0x56737450, .dispatch = dispatch, .id = 101 };
                    static Effect stereo = {
                        .magic = 0x56737450, .dispatch = dispatch, .id = 102,
                        .inputs = 2, .outputs = 2, .flags = 16 | 32, .process_replacing = process,
                        .params = 1, .get = get_gain, .set = set_gain,
                    };
                    intptr_t id = host(0, 2, 0, 0, 0, 0);
                    return id == 101 ? &mono : id == 102 ? &stereo : &shell;
                }
            "#,
            None,
        );

        let report = scan_directories(std::slice::from_ref(&root.0));
        let [shell] = report.plugins.as_slice() else {
            panic!("expected one VST2 shell candidate");
        };
        let entries = host::metadata(shell).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name.as_deref(), Some("Mono Effect"));
        assert_eq!(entries[1].name.as_deref(), Some("Stereo Effect"));
        assert_eq!(entries[1].vendor.as_deref(), Some("Fixture VST"));
        let mut loader = crate::PluginLoader::default();
        let stereo = PluginDescriptor {
            id: entries[1].id.clone(),
            ..shell.clone()
        };
        let instance = loader.load(&stereo).unwrap();
        assert_eq!(instance.name(), Some("Stereo Effect"));
        let mut endpoint = instance.processor(48_000, 2).unwrap();
        let mut samples = [0.25, -0.125, 0.125];
        thread::scope(|worker| {
            worker
                .spawn(|| endpoint.process(&mut samples))
                .join()
                .unwrap();
        });
        assert_eq!(samples, [0.75, -0.375, 0.375]);

        let gain = instance.parameters().remove(0);
        assert!(instance.set_value(&gain, 0.25));
        let state = instance.capture_state().unwrap().unwrap();
        assert!(matches!(state, crate::PluginState::Native { .. }));
        let state = serde_json::to_string(&state).unwrap();
        drop(instance);
        let mut samples = [0.125];
        endpoint.process(&mut samples);
        assert_eq!(samples, [0.125]);

        let state = serde_json::from_str(&state).unwrap();
        let restored = loader.load(&stereo).unwrap();
        assert_eq!(restored.value(&gain), Some(0.5));
        let mut endpoint = restored
            .processor_with_state(48_000, 2, Some(&state))
            .unwrap();
        assert_eq!(restored.value(&gain), Some(0.25));
        let mut samples = [0.25];
        endpoint.process(&mut samples);
        assert_eq!(samples, [0.375]);
    }
}
