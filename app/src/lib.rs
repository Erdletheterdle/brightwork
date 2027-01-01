//! Brightwork: a layered photo editor. Runs on Windows, macOS and Linux (`main.rs`) and Android (`android_main`).

mod app;
mod canvas;
mod dialogs;
mod display;
mod freetransform;
mod icons;
#[cfg_attr(target_os = "android", allow(dead_code))]
mod instance;
mod jobs;
mod panels;
mod pen;
mod platform;
mod recovery;
mod selftest;
mod shot;
mod strokes;
mod tools;
mod winshell;

#[cfg(not(target_os = "android"))]
use std::process::ExitCode;

/// Desktop entry point (called from main.rs).
#[cfg(not(target_os = "android"))]
pub fn desktop_main() -> ExitCode {
    main_inner()
}


#[cfg(not(target_os = "android"))]
fn main_inner() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--selftest") {
        let out = args.get(1).cloned().unwrap_or_else(|| "brightwork-selftest.txt".into());
        return selftest::run(std::path::Path::new(&out));
    }
    #[cfg(windows)]
    if let Some(flag @ ("--register" | "--unregister")) = args.first().map(String::as_str) {
        // (Windows) add or take out the file-type entries, then quit
        let Ok(exe) = std::env::current_exe() else { return ExitCode::FAILURE };
        if flag == "--unregister" {
            winshell::unregister(&exe);
            return ExitCode::SUCCESS;
        }
        return match winshell::register(&exe) {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }
    let files: Vec<std::path::PathBuf> = args.iter().filter(|a| !a.starts_with("--")).map(Into::into).collect();
    let scripted = std::env::var_os("BRIGHTWORK_SHOT").is_some();
    // already running? it opens the files as new tabs, and this copy is done
    if !scripted && instance::hand_off(&files) {
        return ExitCode::SUCCESS;
    }
    install_panic_hook();
    recovery::start_session();
    #[cfg(windows)]
    if !scripted {
        // keep Explorer's "Open with" and .bwork entries pointing at this program
        if let Ok(exe) = std::env::current_exe() {
            if winshell::is_main_copy(&exe) {
                std::thread::spawn(move || {
                    let _ = winshell::register(&exe);
                });
            }
        }
    }

    let icon = icons::app_icon();
    let viewport = eframe::egui::ViewportBuilder::default()
        .with_title("Brightwork")
        .with_inner_size([1400.0, 900.0])
        .with_min_inner_size([640.0, 480.0])
        .with_drag_and_drop(true)
        .with_icon(icon);
    let make = |renderer| eframe::NativeOptions { viewport: viewport.clone(), renderer, ..Default::default() };
    let start = |renderer, files: Vec<std::path::PathBuf>| {
        eframe::run_native(
            "Brightwork",
            make(renderer),
            Box::new(move |cc| {
                let mut app = app::App::new(cc, files);
                app.incoming = instance::listen(cc.egui_ctx.clone());
                Ok(Box::new(app))
            }),
        )
    };
    // The GPU renderer is fastest; some older or virtual machines can't start it, so fall back to OpenGL.
    if let Err(first) = start(eframe::Renderer::Wgpu, files.clone()) {
        if let Err(second) = start(eframe::Renderer::Glow, files) {
            platform::fatal_message(
                "Brightwork can't start",
                &format!("Brightwork couldn't open its window. Your graphics driver may be too old.\n\nDirectX/Vulkan: {first}\nOpenGL: {second}"),
            );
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
            platform::fatal_message(
                "Brightwork hit a problem",
                &format!("Brightwork has to close. Work saved in the last few minutes will be offered back next time it starts.\n\nDetails were written to {}", log.display()),
            );
        }
    }));
}

/// Android entry point: the activity starts here.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(android: android_activity::AndroidApp) {
    if let Some(p) = android.internal_data_path() {
        let _ = platform::DATA_DIR.set(p);
    }
    let _ = platform::APP.set(android.clone());
    install_panic_hook();
    recovery::start_session();
    // ask for photo access up front so the browser can list the camera roll
    platform::request_photo_access();
    let options = eframe::NativeOptions {
        android_app: Some(android),
        renderer: eframe::Renderer::Glow,
        persistence_path: platform::data_dir().map(|d| d.join("brightwork.ron")),
        ..Default::default()
    };
    let _ = eframe::run_native("Brightwork", options, Box::new(|cc| Ok(Box::new(app::App::new(cc, vec![])))));
}
