# VSTVoice

VSTVoice is a Linux desktop application for routing live voice through a plugin chain. It captures a PipeWire microphone, exposes the result as **VSTVoice Microphone**, and can monitor the same signal on a selected output device. The libadwaita interface shows the output level and spectrum, the effect chain, and the selected slot on one screen.

VSTVoice discovers VST2, VST3, and CLAP plugins and processes microphone audio through active slots in chain order. The host feeds the mono microphone into each channel of a plugin's main input and averages the main output back to mono. Native editors that support X11 embedding are shown on X11 and XWayland. VSTVoice scales large editors to fit the panel, including fixed-size editors on displays with XComposite and XRender support. If an embedded editor is unavailable, select a parameter to edit it with the host controls. Both editors apply changes to the same plugin instance that processes audio.

## Requirements

- Linux with PipeWire **0.3.65+** and a running session manager such as WirePlumber
- GTK **4.10+** and libadwaita **1.5+**, including development files
- GTK's X11 backend, libX11, libXcomposite, libXrender, libXdamage, and libelf, including development files
- Rust **1.98.0** via rustup, a C compiler, and pkg-config

On Arch Linux with rustup already installed, install the system packages with this command.

```sh
sudo pacman -S --needed base-devel pkgconf gtk4 libadwaita libx11 libxcomposite libxrender libxdamage libelf pipewire wireplumber
```

Run the following commands from the repository root. Rustup selects the toolchain in `rust-toolchain.toml`, and Cargo uses the dependency versions in `Cargo.lock`.

```sh
cargo build --release --workspace --locked
cargo run --release --locked -p vstvoice-ui-gtk
```

The Rust workspace crates and C bridges are linked into the executable. The desktop binary links dynamically to system GTK, libadwaita, X11, XComposite, XRender, XDamage, libelf, and PipeWire libraries.

## Flatpak

Build from the repository root with Flatpak and Flatpak Builder 1.4 or later. The manifest uses GNOME 50 and the Freedesktop 25.08 Rust SDK extension. Flatpak Builder downloads the Cargo sources listed in `flatpak/cargo-sources.json` before compiling with `cargo build --locked --offline`.

```sh
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
flatpak install --user flathub org.freedesktop.LinuxAudio.Plugins.LSP//25.08
mkdir -p target/flatpak
flatpak-builder --user --install-deps-from=flathub --force-clean \
  --state-dir=target/flatpak/state --repo=target/flatpak/repo --install \
  target/flatpak/build flatpak/io.github.sasungeee.vstvoice.json
flatpak run io.github.sasungeee.vstvoice
```

To export and install a standalone bundle, run these commands from the repository root after building.

```sh
flatpak build-bundle --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
  target/flatpak/repo target/flatpak/vstvoice.flatpak io.github.sasungeee.vstvoice
flatpak install --user --bundle target/flatpak/vstvoice.flatpak
```

When the app and `org.freedesktop.LinuxAudio.Plugins.LSP//25.08` are available from the same Flatpak repository, installing VSTVoice also installs the extension. Local builds and single-file bundle installs need the extension installed separately in the same Flatpak installation. Its VST2, VST3, and CLAP effects appear in the plugin catalog.

The Flatpak uses the same display order as the native executable. It tries X11 first, including XWayland in a Wayland session, so plugin editors appear inside the main window. To prefer a native Wayland main window, quit VSTVoice and relaunch it with:

```sh
flatpak run --env=GDK_BACKEND=wayland,x11 io.github.sasungeee.vstvoice
```

In this mode, select a plugin and click **Open Plugin Editor** to open it in a separate XWayland window. The main window provides parameter controls when XWayland is unavailable.

The host must run PipeWire and a session manager such as WirePlumber. VSTVoice uses the PipeWire socket for capture, playback, and the virtual microphone. The sandbox can read the standard user-local plugin directories and stores app settings in `~/.var/app/io.github.sasungeee.vstvoice/config/VSTVoice/`. Use the native build for plugin bridges that depend on a host Wine installation.

Regenerate `flatpak/cargo-sources.json` after changing `Cargo.lock`. See the [Flatpak Cargo generator](https://github.com/flatpak/flatpak-builder-tools/tree/master/cargo).

```sh
python3 /path/to/flatpak-cargo-generator.py Cargo.lock -o flatpak/cargo-sources.json
```

The manifest builds the local checkout. The ID `io.github.sasungeee.vstvoice` corresponds to the `sasungeee/vstvoice` repository on GitHub. For a future Flathub submission, publish a stable source release there and add the homepage and screenshot URLs to the AppStream metadata. The [Flathub requirements](https://docs.flathub.org/docs/for-app-authors/requirements#generative-ai-policy) require a separately human-authored submission manifest and disclosure of AI-generated material included in the submission.

## Use

1. Open **Options** to select the microphone, playback device, and audio buffer. **System Default** lets the PipeWire session manager choose the device. **Audio buffer** requests a PipeWire quantum of 128, 256 (default), 512, or 1024 frames at 48 kHz. Smaller buffers request lower latency, and larger buffers leave more time for plugins to finish processing. PipeWire negotiates the actual quantum with the rest of the graph. The virtual microphone and monitor each buffer one extra output block at startup and after an underrun to absorb variations in callback timing. At the default quantum, that adds about 5.3 ms. During playback each output limits its queued audio using the actual capture and playback block sizes. It corrects small clock differences and skips stale audio after a stall.
2. On first launch, VSTVoice scans the [plugin search directories](#plugin-search-directories) in the background and caches the catalog. Later launches reuse it while the folder list and folder availability stay the same. A missing or unreadable cache triggers a new scan. Adding or removing a folder in **Options** saves the change for the next launch. Click **Refresh Plugin Catalog** to apply folder changes immediately or pick up plugins installed or removed inside an existing folder. **+** opens the last catalog.
3. Use **+** beside **Plugin chain** to browse plugins or search by name, format, or vendor. The chain processes plugins from top to bottom. Drag a row to its new position or use the up and down arrows to move the selected plugin. Uncheck a plugin to bypass it, and check it again to resume processing with the same instance and parameters. Select a slot to edit the plugin or see its format and path in the right-hand panel. Press **Delete** while the chain has keyboard focus, or click **Remove Plugin** next to the name, then confirm the removal.
4. Choose **VSTVoice Microphone** as the microphone in another application. Use **Listen** to start playback on your chosen output and **Stop Listening** to end playback. VSTVoice resumes your last monitoring choice at startup. Stopping local playback leaves the virtual microphone available.

VSTVoice lists Windows plugins installed through yabridge or vstbridge using file and bundle metadata. Wine starts when you add or enable one of these effects, or when an enabled effect is restored at startup. Press **Esc** to dismiss the plugin catalog, Options, or the active chooser.

The **Peak** bar turns yellow from −18 dBFS and holds red briefly when the output reaches 0 dBFS or higher.

The application opens the microphone while it runs so it can feed the virtual source and spectrum. VSTVoice saves audio settings, plugin folders, and the ordered plugin chain with each slot's enabled flag and plugin settings in `~/.config/VSTVoice/settings.json`. VSTVoice saves plugin state when you leave a slot or close the main window. Periodic state saving runs while capture is idle because querying some plugins can interrupt processing. If a plugin has no native state support, VSTVoice saves its writable parameters. If `XDG_CONFIG_HOME` is set to an absolute path, VSTVoice uses that directory in place of `~/.config`. On first launch with the new path, VSTVoice copies any existing settings from the lowercase `vstvoice` directory if the new settings file is absent.

The plugin catalog is stored separately in `$XDG_CACHE_HOME/VSTVoice/plugin-catalog-v1.json`. The cache directory defaults to `~/.cache`.

## Plugin search directories

VSTVoice searches existing `~/.clap`, `~/.vst3`, `~/.vst`, `~/.vst2`, and `~/.lxvst` directories. It also looks for `clap`, `vst3`, `vst`, `vst2`, and `lxvst` subdirectories in these locations.

| Installation | Parent directories |
| --- | --- |
| User-local | `~/.local/lib`, `~/.local/lib64`, `~/.local/lib/<tuple>` |
| System | `/usr/lib`, `/usr/lib64`, `/usr/local/lib`, `/usr/local/lib64` |
| Debian-style multiarch | `/usr/lib/<tuple>`, `/usr/local/lib/<tuple>` for the host architecture, such as `x86_64-linux-gnu` |
| Flatpak | `/app/lib`, `/app/extensions/Plugins`, `/app/extensions/Plugins/LSP` |
| Nix | `~/.nix-profile/lib`, `/run/current-system/sw/lib` |

VSTVoice also checks for a `vst3` directory next to its executable. To extend the search, set `CLAP_PATH`, `VST_PATH`, `VST2_PATH`, `LXVST_PATH`, or `VST3_PATH` to a colon-separated list of absolute directories. The scanner searches each existing directory recursively and scans symlink aliases only once.

**Options → Plugin folders** always shows folders you add with **Add Folder**. By default, it also shows automatic search folders where VSTVoice finds a VST2, VST3, or CLAP plugin. Enable **Show all search folders** to see the standard hidden folders in your home directory and the system plugin paths even before they exist, along with any other detected search folders. Automatic folders are scanned once they exist.

## Workspace

| Crate | Responsibility |
| --- | --- |
| `crates/vstvoice-core` | Plugin chain, audio processing, spectrum analysis, and settings |
| `crates/vstvoice-pipewire` | Direct PipeWire device discovery, microphone capture, virtual source, and monitoring |
| `crates/vstvoice-ui-gtk` | libadwaita window, spectrum display, slot controls, and modal settings |
| `crates/vstvoice-vst` | Plugin discovery, metadata, native loading, and parameter access |

Rust sources are in each crate's `src/` directory. Unit tests live beside their implementations. The GTK stylesheet is in `crates/vstvoice-ui-gtk/src/style.css`. Audio streams run outside the GTK event loop, and the C bridge uses the native [PipeWire stream API](https://docs.pipewire.org/page_streams.html).

## Checks

Run the checks from the repository root.

```sh
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
git diff --check
git diff --cached --check
```

Run a focused test with `cargo test --locked -p vstvoice-core reports_the_level_and_frequency_of_a_sine_wave`.

## Contributors

sasungeee maintains VSTVoice. OpenAI Codex co-authored the VST3 event handling fix for embedded editors in v0.1.5.

## License

VSTVoice is distributed under the [BSD 3-Clause License](LICENSE).
