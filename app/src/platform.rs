//! What differs between desktop (Windows, macOS, Linux) and Android: file pickers, the clipboard,
//! where files are kept, and error pop-ups. Android has no native file dialog we can call from here,
//! so it gets an in-app browser (see dialogs::Dialog::Browse) and fixed save folders.

use image::RgbaImage;
use std::path::PathBuf;

#[cfg(not(target_os = "android"))]
mod imp {
    use super::*;

    pub const HAS_FILE_DIALOGS: bool = true;

    pub fn pick_open(dir: Option<&PathBuf>, exts: &[&str]) -> Vec<PathBuf> {
        let mut d = rfd::FileDialog::new().add_filter("Pictures and projects", exts).add_filter("All files", &["*"]);
        if let Some(dir) = dir {
            d = d.set_directory(dir);
        }
        d.pick_files().unwrap_or_default()
    }

    pub fn pick_save(dir: Option<&PathBuf>, name: &str, filters: &[(&str, &[&str])]) -> Option<PathBuf> {
        let mut d = rfd::FileDialog::new().set_file_name(name);
        for (label, exts) in filters {
            d = d.add_filter(*label, exts);
        }
        if let Some(dir) = dir {
            d = d.set_directory(dir);
        }
        d.save_file()
    }

    pub fn copy_image(img: RgbaImage) -> Result<(), String> {
        let data = arboard::ImageData { width: img.width() as usize, height: img.height() as usize, bytes: img.into_raw().into() };
        arboard::Clipboard::new().and_then(|mut c| c.set_image(data)).map_err(|e| e.to_string())
    }

    pub fn paste_image() -> Option<RgbaImage> {
        let i = arboard::Clipboard::new().and_then(|mut c| c.get_image()).ok()?;
        RgbaImage::from_raw(i.width as u32, i.height as u32, i.bytes.into_owned())
    }

    pub fn fatal_message(title: &str, text: &str) {
        rfd::MessageDialog::new().set_level(rfd::MessageLevel::Error).set_title(title).set_description(text).show();
    }

    pub fn data_dir() -> Option<PathBuf> {
        if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
        } else if cfg!(target_os = "macos") {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
        } else {
            std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        }
    }

    pub fn request_photo_access() {}
}

#[cfg(target_os = "android")]
mod imp {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    pub const HAS_FILE_DIALOGS: bool = false;

    /// The app's private storage, set at start-up from the activity.
    pub static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
    static CLIPBOARD: Mutex<Option<RgbaImage>> = Mutex::new(None);

    pub fn pick_open(_dir: Option<&PathBuf>, _exts: &[&str]) -> Vec<PathBuf> {
        vec![]
    }

    /// Exported pictures go to Pictures/Brightwork (they show up in the Gallery); projects to Documents/Brightwork.
    pub fn pick_save(_dir: Option<&PathBuf>, name: &str, _filters: &[(&str, &[&str])]) -> Option<PathBuf> {
        let is_project = name.ends_with(&format!(".{}", brightwork_core::io::PROJECT_EXT));
        let dir = PathBuf::from(if is_project { "/storage/emulated/0/Documents/Brightwork" } else { "/storage/emulated/0/Pictures/Brightwork" });
        std::fs::create_dir_all(&dir).ok()?;
        // don't overwrite: name (2).png, name (3).png …
        let p = dir.join(name);
        if !p.exists() {
            return Some(p);
        }
        let stem = p.file_stem()?.to_string_lossy().to_string();
        let ext = p.extension().map(|e| e.to_string_lossy().to_string()).unwrap_or_default();
        (2..1000).map(|i| dir.join(format!("{stem} ({i}).{ext}"))).find(|p| !p.exists())
    }

    pub fn copy_image(img: RgbaImage) -> Result<(), String> {
        *CLIPBOARD.lock().unwrap() = Some(img);
        Ok(())
    }

    pub fn paste_image() -> Option<RgbaImage> {
        CLIPBOARD.lock().unwrap().clone()
    }

    pub fn fatal_message(title: &str, text: &str) {
        eprintln!("{title}: {text}");
    }

    pub fn data_dir() -> Option<PathBuf> {
        DATA_DIR.get().cloned()
    }

    /// The running activity, for permission requests.
    pub static APP: OnceLock<android_activity::AndroidApp> = OnceLock::new();

    /// Ask Android for permission to read the user's photos (the system shows its own prompt).
    pub fn request_photo_access() {
        let Some(app) = APP.get() else { return };
        let r = (|| -> jni::errors::Result<()> {
            let vm = unsafe { jni::JavaVM::from_raw(app.vm_as_ptr() as *mut _)? };
            let mut env = vm.attach_current_thread()?;
            let activity = unsafe { jni::objects::JObject::from_raw(app.activity_as_ptr() as jni::sys::jobject) };
            let perms = env.new_object_array(2, "java/lang/String", jni::objects::JObject::null())?;
            for (i, p) in ["android.permission.READ_MEDIA_IMAGES", "android.permission.READ_EXTERNAL_STORAGE"].iter().enumerate() {
                let s = env.new_string(p)?;
                env.set_object_array_element(&perms, i as i32, s)?;
            }
            env.call_method(&activity, "requestPermissions", "([Ljava/lang/String;I)V", &[(&perms).into(), 1.into()])?;
            Ok(())
        })();
        if let Err(e) = r {
            eprintln!("permission request failed: {e}");
        }
    }
}

pub use imp::*;

/// Folders the in-app browser offers as shortcuts (Android).
pub fn browse_places() -> Vec<(&'static str, PathBuf)> {
    let root = PathBuf::from("/storage/emulated/0");
    [("Camera", "DCIM/Camera"), ("Screenshots", "DCIM/Screenshots"), ("Pictures", "Pictures"), ("Downloads", "Download"), ("Brightwork projects", "Documents/Brightwork"), ("Phone storage", "")]
        .into_iter()
        .map(|(n, p)| (n, root.join(p)))
        .collect()
}
