use relm4::gtk;

pub mod icon_names {
    #![allow(dead_code)]
    #![allow(unused_imports)]
    include!(concat!(env!("OUT_DIR"), "/icon_names.rs"));
}

/// The folder under `RESOURCE_PREFIX` where the build script's
/// `relm4_icons_build::bundle_icons` puts every icon.
const ICON_FOLDER: &str = "scalable/actions";

/// Register the bundled icons with GTK. Call it once GTK has a display
/// and before the first widget asks for an icon.
pub fn register() {
    relm4_icons::initialize_icons(icon_names::GRESOURCE_BYTES, icon_names::RESOURCE_PREFIX);

    // Under the prefix, GTK only looks in the folders named by the first
    // hicolor `index.theme` on its search path. One that leaves out
    // `scalable/actions` hides every bundled icon, and the toolbar shows
    // missing-image glyphs. Icons at the top of a resource path are found
    // by name whatever that index lists, so add the folder as a path of
    // its own as well.
    if let Some(display) = gtk::gdk::Display::default() {
        let folder = format!("{}/{ICON_FOLDER}/", icon_names::RESOURCE_PREFIX);
        gtk::IconTheme::for_display(&display).add_resource_path(&folder);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use relm4::gtk::{gio, glib};

    /// `register` relies on the bundle's layout, which the build crate
    /// chooses. If that ever moves, this fails instead of the icons
    /// quietly going missing again on the systems the extra path is for.
    #[test]
    fn bundled_icons_live_in_the_folder_register_adds() {
        let bytes = glib::Bytes::from_static(icon_names::GRESOURCE_BYTES);
        let bundle = gio::Resource::from_data(&bytes).expect("load the icon bundle");
        let folder = format!("{}/{ICON_FOLDER}", icon_names::RESOURCE_PREFIX);
        let icons = bundle
            .enumerate_children(&folder, gio::ResourceLookupFlags::NONE)
            .expect("list the icon folder");

        assert!(
            icons.iter().any(|icon| icon == "pen-regular-symbolic.svg"),
            "{folder} holds the toolbar icons"
        );
    }
}
