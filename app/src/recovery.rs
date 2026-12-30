//! Autosave for crash recovery. Every few minutes, documents with unsaved changes are written as projects
//! to the user's local app-data folder. A clean exit deletes them; after a crash they're offered back.

use brightwork_core::Document;
use std::fs::File;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Held (locked) for as long as this copy of Brightwork runs, so other copies can tell it's alive
/// and don't offer its autosaves as "recovered".
static SESSION: OnceLock<Option<File>> = OnceLock::new();

fn session_lock(pid: u32) -> PathBuf {
    dir().join(format!("session-{pid}.lock"))
}

pub fn start_session() {
    SESSION.get_or_init(|| {
        std::fs::create_dir_all(dir()).ok()?;
        let f = File::create(session_lock(std::process::id())).ok()?;
        f.try_lock().ok()?;
        Some(f)
    });
}

/// Is the copy of Brightwork with this process id still running?
fn alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    match File::options().write(true).open(session_lock(pid)) {
        Ok(f) => match f.try_lock() {
            Ok(()) => {
                let _ = f.unlock();
                drop(f);
                let _ = std::fs::remove_file(session_lock(pid));
                false
            }
            Err(_) => true,
        },
        Err(_) => false,
    }
}

pub fn dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    };
    base.unwrap_or_else(std::env::temp_dir).join("Brightwork").join("recovery")
}

/// Write one document's recovery copy (call from a worker thread).
pub fn save(slot: u64, name: &str, doc: &Document) -> Result<(), String> {
    let d = dir();
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    let safe: String = name.chars().map(|c| if c.is_alphanumeric() || c == ' ' || c == '-' { c } else { '_' }).take(60).collect();
    // remove older copies of the same slot first (the name may have changed)
    forget(slot);
    let path = d.join(format!("{}-{slot:x}-{safe}.{}", std::process::id(), brightwork_core::io::PROJECT_EXT));
    brightwork_core::io::save_project(doc, &path).map_err(|e| e.to_string())
}

/// Delete the recovery copy of one document (it was saved or closed).
pub fn forget(slot: u64) {
    let prefix = format!("{}-{slot:x}-", std::process::id());
    if let Ok(entries) = std::fs::read_dir(dir()) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Recovery copies left by a session that didn't close cleanly: (display name, path).
pub fn leftovers() -> Vec<(String, PathBuf)> {
    let mut out = vec![];
    if let Ok(entries) = std::fs::read_dir(dir()) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(&format!(".{}", brightwork_core::io::PROJECT_EXT)) {
                let mut parts = stem.splitn(3, '-');
                let (Some(pid), Some(_slot), Some(shown)) = (parts.next(), parts.next(), parts.next()) else { continue };
                let Ok(pid) = pid.parse::<u32>() else { continue };
                if !alive(pid) {
                    out.push((shown.to_string(), e.path()));
                }
            }
        }
    }
    out
}

/// Leaving normally: delete this session's autosaves (the user already chose to save or discard).
pub fn clear_on_clean_exit() {
    let mine = format!("{}-", std::process::id());
    if let Ok(entries) = std::fs::read_dir(dir()) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(&mine) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let _ = std::fs::remove_file(session_lock(std::process::id()));
}
