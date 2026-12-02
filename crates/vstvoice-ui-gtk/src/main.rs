mod adwaita;
mod editor;
mod model;
mod options;
mod reorder;
mod spectrum;
mod window;
mod x11;

fn main() -> gtk::glib::ExitCode {
    if let Some(success) = vstvoice_vst::metadata_probe(std::env::args_os().skip(1)) {
        return if success {
            gtk::glib::ExitCode::SUCCESS
        } else {
            gtk::glib::ExitCode::FAILURE
        };
    }
    adwaita::run()
}
