//! Something the user can switch off, remembered in a file of its own.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

pub struct Switch {
    file: PathBuf,
    on: AtomicBool,
}

impl Switch {
    /// On until the user switches it off.
    pub fn load(file: PathBuf) -> Self {
        let off = std::fs::read_to_string(&file).is_ok_and(|text| text.trim() == "off");
        Switch { file, on: AtomicBool::new(!off) }
    }

    pub fn is_on(&self) -> bool {
        self.on.load(SeqCst)
    }

    pub fn set(&self, on: bool) {
        self.on.store(on, SeqCst);
        let _ = std::fs::write(&self.file, if on { "on" } else { "off" });
    }
}
