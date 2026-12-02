fn main() {
    println!("cargo:rerun-if-changed=src/elf.c");
    let elf = pkg_config::Config::new()
        .probe("libelf")
        .expect("libelf development files are required");
    cc::Build::new()
        .file("src/elf.c")
        .includes(elf.include_paths)
        .compile("vstvoice_elf");
}
