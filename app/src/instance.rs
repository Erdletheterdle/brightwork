//! One Brightwork at a time: opening a file while Brightwork is already running (double-clicking
//! it in Explorer, "Open with") sends it to the running window as a new tab instead of starting a
//! second copy.
//!
//! The running copy listens on a loopback-only port and writes the port plus a random key to
//! `instance.port` in its data folder; a new copy with files to open connects, sends the key and
//! the paths, and quits. A stale file (a crash) just fails to connect, and the new copy starts.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

use eframe::egui;

static FILE_OVERRIDE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Use another port file (the self-test does, so it can't disturb a Brightwork that's open).
pub fn use_port_file(p: PathBuf) {
    *FILE_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
}

fn port_file() -> Option<PathBuf> {
    if let Some(p) = FILE_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return Some(p);
    }
    Some(crate::platform::data_dir()?.join("Brightwork").join("instance.port"))
}

/// A running Brightwork took the files: this copy should quit. False: start normally.
pub fn hand_off(files: &[PathBuf]) -> bool {
    if files.is_empty() {
        return false;
    }
    let Some(info) = port_file().and_then(|p| std::fs::read_to_string(p).ok()) else { return false };
    let mut it = info.split_whitespace();
    let (Some(port), Some(key)) = (it.next().and_then(|p| p.parse::<u16>().ok()), it.next()) else { return false };
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(400)) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let mut msg = format!("{key}\n");
    for f in files {
        // send full paths: the running copy has its own working folder
        // (absolute, not canonicalize: on Windows that adds a \\?\ prefix that would show in titles)
        let full = std::path::absolute(f).unwrap_or_else(|_| f.clone());
        msg += &format!("{}\n", full.display());
    }
    msg += "\n";
    if s.write_all(msg.as_bytes()).is_err() {
        return false;
    }
    // wait for "ok", so a copy that's shutting down doesn't swallow the files
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply).is_ok() && reply.trim() == "ok"
}

/// Start listening for files from later copies. They arrive on the returned channel.
pub fn listen(ctx: egui::Context) -> Option<Receiver<PathBuf>> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
    let port = listener.local_addr().ok()?.port();
    let key = random_key();
    let file = port_file()?;
    std::fs::create_dir_all(file.parent()?).ok()?;
    std::fs::write(&file, format!("{port} {key}\n")).ok()?;
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("open-files".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                let Ok(mut reply) = stream.try_clone() else { continue };
                let mut lines = BufReader::new(stream).lines();
                if lines.next().and_then(Result::ok).as_deref() != Some(key.as_str()) {
                    continue; // not one of ours
                }
                let mut got = false;
                for line in lines.map_while(Result::ok).take_while(|l| !l.is_empty()).take(64) {
                    got |= tx.send(PathBuf::from(line)).is_ok();
                }
                let _ = reply.write_all(if got { b"ok\n" } else { b"no\n" });
                if got {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    ctx.request_repaint();
                }
            }
        })
        .ok()?;
    Some(rx)
}

fn random_key() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut out = String::new();
    for i in 0..2u64 {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(i);
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        h.write_u32(std::process::id());
        out += &format!("{:016x}", h.finish());
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn keys_differ() {
        assert_ne!(super::random_key(), super::random_key());
        assert_eq!(super::random_key().len(), 32);
    }
}
