fn main() {
    println!("cargo:rerun-if-changed=src/native.c");
    let pipewire = pkg_config::Config::new()
        .atleast_version("0.3.65")
        .probe("libpipewire-0.3")
        .expect("PipeWire development files are required");

    cc::Build::new()
        .file("src/native.c")
        .includes(pipewire.include_paths)
        .flag_if_supported("-std=gnu11")
        .compile("vstvoice_pipewire");
}
