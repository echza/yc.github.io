//! List row object wrapping a found file.

use gtk::glib::{self, prelude::*, subclass::prelude::*};
use salvor_core::model::FoundFile;
use std::cell::{Cell, OnceCell};

mod imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::FileItem)]
    pub struct FileItem {
        #[property(get, set)]
        selected: Cell<bool>,
        pub file: OnceCell<FoundFile>,
        /// Lower-case path for searching.
        pub key: OnceCell<String>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FileItem {
        const NAME: &'static str = "SalvorFileItem";
        type Type = super::FileItem;
    }

    #[glib::derived_properties]
    impl ObjectImpl for FileItem {}
}

glib::wrapper! {
    pub struct FileItem(ObjectSubclass<imp::FileItem>);
}

impl FileItem {
    pub fn new(file: FoundFile, selected: bool) -> Self {
        let o: Self = glib::Object::new();
        o.set_selected(selected);
        let _ = o.imp().key.set(file.full_path().to_lowercase());
        let _ = o.imp().file.set(file);
        o
    }

    pub fn file(&self) -> &FoundFile {
        self.imp().file.get().expect("set in new")
    }

    pub fn key(&self) -> &str {
        self.imp().key.get().expect("set in new")
    }
}
