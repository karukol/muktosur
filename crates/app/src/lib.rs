//! Muktosur application: GTK4 interface, MPRIS, settings persistence.

pub mod config;

#[cfg(feature = "gui")]
pub mod track_object;

#[cfg(feature = "gui")]
mod library_node;

#[cfg(feature = "gui")]
mod gui;

#[cfg(feature = "gui")]
mod mpris;

pub fn run() {
    #[cfg(feature = "gui")]
    gui::run();
    #[cfg(not(feature = "gui"))]
    println!(
        "Muktosur Phase 0 stub. Install dev headers and build with --features gui:\n  \
         sudo apt install -y libgtk-4-dev\n  \
         cargo run -p muktosur-app --features gui"
    );
}
