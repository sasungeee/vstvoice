fn main() {
    pkg_config::Config::new()
        .atleast_version("1.5")
        .probe("libadwaita-1")
        .expect("libadwaita development files are required");

    println!("cargo:rerun-if-changed=src/x11.c");
    let gtk = pkg_config::Config::new()
        .probe("gtk4-x11")
        .expect("GTK X11 development files are required");
    let x11 = pkg_config::Config::new()
        .probe("x11")
        .expect("X11 development files are required");
    let composite = pkg_config::Config::new()
        .probe("xcomposite")
        .expect("XComposite development files are required");
    let render = pkg_config::Config::new()
        .probe("xrender")
        .expect("XRender development files are required");
    let damage = pkg_config::Config::new()
        .probe("xdamage")
        .expect("XDamage development files are required");
    cc::Build::new()
        .file("src/x11.c")
        .includes(gtk.include_paths)
        .includes(x11.include_paths)
        .includes(composite.include_paths)
        .includes(render.include_paths)
        .includes(damage.include_paths)
        .compile("vstvoice_x11");
}
