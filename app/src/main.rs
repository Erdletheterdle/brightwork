#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Brightwork: a layered photo editor.

mod app;
mod canvas;
mod dialogs;
mod display;
mod freetransform;
mod icons;
mod jobs;
mod panels;
mod recovery;
mod selftest;
mod shot;
mod strokes;
mod tools;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--selftest") {
        let out = args.get(1).cloned().unwrap_or_else(|| "brightwork-selftest.txt".into());
        return selftest::run(std::path::Path::new(&out));
    }
    install_panic_hook();
    recovery::start_session();
    let files: Vec<std::path::PathBuf> = args.iter().filter(|a| !a.starts_with("--")).map(Into::into).collect();

    let icon = icons::app_icon();
    let viewport = eframe::egui::ViewportBuilder::default()
        .with_title("Brightwork")
        .with_inner_size([1400.0, 900.0])
        .with_min_inner_size([640.0, 480.0])
        .with_drag_and_drop(true)
        .with_icon(icon);
    let make = |renderer| eframe::NativeOptions { viewport: viewport.clone(), renderer, ..Default::default() };
    let start = |renderer, files: Vec<std::path::PathBuf>| {
        eframe::run_native("Brightwork", make(renderer), Box::new(move |cc| Ok(Box::new(app::App::new(cc, files)))))
    };
    // The GPU renderer is fastest; some older or virtual machines can't start it, so fall back to OpenGL.
    if let Err(first) = start(eframe::Renderer::Wgpu, files.clone()) {
        if let Err(second) = start(eframe::Renderer::Glow, files) {
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Brightwork can't start")
                .set_description(format!(
                    "Brightwork couldn't open its window. Your graphics driver may be too old.\n\nDirectX/Vulkan: {first}\nOpenGL: {second}"
                ))
                .show();
            return ExitCode::FAILURE;
        }
    }
    recovery::clear_on_clean_exit();
    ExitCode::SUCCESS
}

/// On a crash: write what happened next to the recovery files and tell the user their work was autosaved.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let bt = std::backtrace::Backtrace::force_capture();
        let text = format!("{info}\n\n{bt}");
        let log = recovery::dir().join("crash.log");
        let _ = std::fs::create_dir_all(recovery::dir());
        let _ = std::fs::write(&log, &text);
        default(info);
        // A panic on a worker thread is caught and reported by the job system; only the UI thread is fatal.
        if std::thread::current().name() == Some("main") {
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("Brightwork hit a problem")
                .set_description(format!(
                    "Brightwork has to close. Work saved in the last few minutes will be offered back next time it starts.\n\nDetails were written to {}",
                    log.display()
                ))
                .show();
        }
    }));
}
