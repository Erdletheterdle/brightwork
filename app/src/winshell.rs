//! Windows: tell Explorer about Brightwork, for this user only (no admin rights needed).
//!
//! - `.bwork` projects open in Brightwork on double-click and show its icon.
//! - Pictures (PNG, JPEG, WebP, …) list Brightwork under "Open with"; whatever app already opens
//!   them by default stays the default.
//!
//! Brightwork registers itself each time it starts, so the entries follow the program if it moves.
//! `Brightwork.exe --unregister` takes everything out again.

/// Picture types Brightwork offers to open ("Open with").
pub const PICTURES: [&str; 12] = ["png", "jpg", "jpeg", "webp", "tif", "tiff", "bmp", "gif", "tga", "ico", "qoi", "jfif"];

const PROJECT: &str = "Brightwork.Project";
const PICTURE: &str = "Brightwork.Image";

/// One registry value under HKEY_CURRENT_USER\Software\Classes: (key, value name or "" for the
/// key's default, text).
pub type Entry = (String, String, String);

/// Everything to write for Brightwork at `exe`.
pub fn entries(exe: &str) -> Vec<Entry> {
    let open = format!("\"{exe}\" \"%1\"");
    let icon = format!("\"{exe}\",0");
    let exe_name = file_name(exe);
    let e = |k: &str, n: &str, v: &str| (k.to_string(), n.to_string(), v.to_string());
    let mut out = vec![
        e(PROJECT, "", "Brightwork project"),
        e(&format!("{PROJECT}\\DefaultIcon"), "", &icon),
        e(&format!("{PROJECT}\\shell\\open\\command"), "", &open),
        e(".bwork", "", PROJECT),
        e(".bwork\\OpenWithProgids", PROJECT, ""),
        e(PICTURE, "", "Picture"),
        e(&format!("{PICTURE}\\shell\\open"), "FriendlyAppName", "Brightwork"),
        e(&format!("{PICTURE}\\shell\\open\\command"), "", &open),
        e(&format!("Applications\\{exe_name}"), "FriendlyAppName", "Brightwork"),
        e(&format!("Applications\\{exe_name}\\DefaultIcon"), "", &icon),
        e(&format!("Applications\\{exe_name}\\shell\\open\\command"), "", &open),
        e(&format!("Applications\\{exe_name}\\SupportedTypes"), ".bwork", ""),
    ];
    for ext in PICTURES {
        out.push(e(&format!(".{ext}\\OpenWithProgids"), PICTURE, ""));
        out.push(e(&format!("Applications\\{exe_name}\\SupportedTypes"), &format!(".{ext}"), ""));
    }
    out
}

/// The last part of a Windows path (either slash).
fn file_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().filter(|n| !n.is_empty()).unwrap_or("Brightwork.exe").to_string()
}

/// Should this copy register? Only the real program (not a copy staged as Brightwork-new.exe or a
/// test build), so the entries never point at a file that's about to go away.
pub fn is_main_copy(exe: &std::path::Path) -> bool {
    let name = file_name(&exe.to_string_lossy());
    name.rsplit_once('.').map_or(name.as_str(), |(stem, _)| stem).eq_ignore_ascii_case("brightwork")
}

#[cfg(windows)]
mod sys {
    use std::ffi::c_void;
    type Hkey = isize;
    // HKEY_CURRENT_USER is (HKEY)(LONG)0x80000001, sign-extended
    pub const HKCU: Hkey = 0x8000_0001u32 as i32 as isize;
    pub const REG_SZ: u32 = 1;
    pub const RRF_RT_REG_SZ: u32 = 0x2;
    #[link(name = "advapi32")]
    unsafe extern "system" {
        pub fn RegSetKeyValueW(key: Hkey, sub: *const u16, name: *const u16, kind: u32, data: *const c_void, len: u32) -> i32;
        pub fn RegGetValueW(key: Hkey, sub: *const u16, name: *const u16, flags: u32, kind: *mut u32, data: *mut c_void, len: *mut u32) -> i32;
        pub fn RegDeleteTreeW(key: Hkey, sub: *const u16) -> i32;
        pub fn RegDeleteKeyValueW(key: Hkey, sub: *const u16, name: *const u16) -> i32;
    }
    #[link(name = "shell32")]
    unsafe extern "system" {
        pub fn SHChangeNotify(event: i32, flags: u32, a: *const c_void, b: *const c_void);
    }
    pub const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;

    pub fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
}

#[cfg(windows)]
fn classes(key: &str) -> Vec<u16> {
    sys::wide(&format!("Software\\Classes\\{key}"))
}

#[cfg(windows)]
fn read(key: &str, name: &str) -> Option<String> {
    let (k, n) = (classes(key), sys::wide(name));
    let mut buf = vec![0u16; 2048];
    let mut len = (buf.len() * 2) as u32;
    let np = if name.is_empty() { std::ptr::null() } else { n.as_ptr() };
    // SAFETY: valid, NUL-terminated strings and a buffer whose size in bytes is passed in `len`
    let r = unsafe { sys::RegGetValueW(sys::HKCU, k.as_ptr(), np, sys::RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len) };
    if r != 0 {
        return None;
    }
    let chars = (len as usize / 2).saturating_sub(1);
    Some(String::from_utf16_lossy(&buf[..chars.min(buf.len())]))
}

#[cfg(windows)]
fn write(key: &str, name: &str, value: &str) -> bool {
    let (k, n, v) = (classes(key), sys::wide(name), sys::wide(value));
    let np = if name.is_empty() { std::ptr::null() } else { n.as_ptr() };
    // SAFETY: valid, NUL-terminated strings; the data length includes the terminating NUL
    unsafe { sys::RegSetKeyValueW(sys::HKCU, k.as_ptr(), np, sys::REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32) == 0 }
}

/// Write any entries that are missing or out of date. Returns how many changed.
#[cfg(windows)]
pub fn register(exe: &std::path::Path) -> Result<usize, String> {
    let exe_s = exe.to_string_lossy();
    let mut changed = 0;
    for (k, n, v) in entries(&exe_s) {
        if read(&k, &n).as_deref() == Some(v.as_str()) {
            continue;
        }
        // (.bwork's default belongs to us; but don't fight another program that took it over since)
        if k == ".bwork" && n.is_empty() && read(&k, &n).is_some_and(|cur| !cur.is_empty() && cur != PROJECT) {
            continue;
        }
        if !write(&k, &n, &v) {
            return Err(format!("couldn't write HKCU\\Software\\Classes\\{k}"));
        }
        changed += 1;
    }
    if changed > 0 {
        // SAFETY: documented call with no item pointers
        unsafe { sys::SHChangeNotify(sys::SHCNE_ASSOCCHANGED, 0, std::ptr::null(), std::ptr::null()) };
    }
    Ok(changed)
}

/// Take Brightwork's entries out again.
#[cfg(windows)]
pub fn unregister(exe: &std::path::Path) {
    let exe_s = exe.to_string_lossy();
    for (k, n, _) in entries(&exe_s) {
        if k.ends_with("OpenWithProgids") {
            let (kw, nw) = (classes(&k), sys::wide(&n));
            // SAFETY: valid, NUL-terminated strings
            unsafe { sys::RegDeleteKeyValueW(sys::HKCU, kw.as_ptr(), nw.as_ptr()) };
        }
    }
    let exe_name = file_name(&exe_s);
    let mut trees = vec![PROJECT.to_string(), PICTURE.to_string(), format!("Applications\\{exe_name}")];
    if read(".bwork", "").as_deref() == Some(PROJECT) {
        trees.push(".bwork".into());
    }
    for t in trees {
        let kw = classes(&t);
        // SAFETY: valid, NUL-terminated string
        unsafe { sys::RegDeleteTreeW(sys::HKCU, kw.as_ptr()) };
    }
    // SAFETY: as above
    unsafe { sys::SHChangeNotify(sys::SHCNE_ASSOCCHANGED, 0, std::ptr::null(), std::ptr::null()) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_point_at_the_program() {
        let e = entries("C:\\Users\\me\\Brightwork\\Brightwork.exe");
        let get = |k: &str, n: &str| e.iter().find(|(a, b, _)| a == k && b == n).map(|x| x.2.clone());
        assert_eq!(get("Brightwork.Project\\shell\\open\\command", "").unwrap(), "\"C:\\Users\\me\\Brightwork\\Brightwork.exe\" \"%1\"");
        assert_eq!(get(".bwork", "").unwrap(), "Brightwork.Project");
        assert!(get(".jpg\\OpenWithProgids", "Brightwork.Image").is_some());
        assert!(get("Applications\\Brightwork.exe\\SupportedTypes", ".webp").is_some());
        // pictures are only offered, never taken over
        assert!(get(".jpg", "").is_none());
        assert!(is_main_copy(std::path::Path::new("C:\\x\\Brightwork.exe")));
        assert!(!is_main_copy(std::path::Path::new("C:\\x\\Brightwork-new.exe")));
    }
}
