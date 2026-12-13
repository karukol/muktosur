//! Spike C (Phase 0): a GTK4 ColumnView backed by 50,000 dummy rows.
//! Confirms virtualised scrolling is smooth before we commit to the
//! ListStore-of-TrackObject playlist model.
//!
//! Build (needs libgtk-4-dev):
//!   cargo run -p muktosur-app --features gui --bin spike_gtk_columns

#[cfg(feature = "gui")]
fn main() {
    use gtk4::prelude::*;

    let app = gtk4::Application::builder()
        .application_id("io.github.muktosur.SpikeColumns")
        .build();

    app.connect_activate(|app| {
        // gtk4::StringObject is a genuine GObject (unlike std::String),
        // which is what gio::ListStore requires.
        let store = gtk4::gio::ListStore::new::<gtk4::StringObject>();
        for i in 0..50_000 {
            store.append(&gtk4::StringObject::new(&format!(
                "Track {i:05} — dummy row"
            )));
        }

        let factory = gtk4::SignalListItemFactory::new();
        // SignalListItemFactory signals pass &Object; downcast to ListItem.
        factory.connect_setup(|_, item| {
            let item = item
                .downcast_ref::<gtk4::ListItem>()
                .expect("setup: expected GtkListItem");
            let label = gtk4::Label::new(None);
            item.set_child(Some(&label));
        });
        factory.connect_bind(|_, item| {
            let item = item
                .downcast_ref::<gtk4::ListItem>()
                .expect("bind: expected GtkListItem");
            if let Some(label) = item.child().and_downcast::<gtk4::Label>() {
                if let Some(obj) = item.item() {
                    if let Ok(s) = obj.downcast::<gtk4::StringObject>() {
                        label.set_text(&s.string());
                    }
                }
            }
        });

        let column = gtk4::ColumnViewColumn::new(Some("Track"), Some(factory));
        // ColumnView takes a SelectionModel, not a bare ListModel.
        let selection = gtk4::SingleSelection::new(Some(store));
        let view = gtk4::ColumnView::new(Some(selection));
        view.append_column(&column);

        let scrolled = gtk4::ScrolledWindow::builder()
            .child(&view)
            .hexpand(true)
            .vexpand(true)
            .build();

        let window = gtk4::ApplicationWindow::builder()
            .application(app)
            .title("Muktosur spike — 50k rows")
            .default_width(640)
            .default_height(480)
            .child(&scrolled)
            .build();
        window.present();
    });

    app.run();
}

#[cfg(not(feature = "gui"))]
fn main() {
    println!("spike_gtk_columns needs --features gui and libgtk-4-dev installed:");
    println!("  sudo apt install -y libgtk-4-dev");
    println!("  cargo run -p muktosur-app --features gui --bin spike_gtk_columns");
}
