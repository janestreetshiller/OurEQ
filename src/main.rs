mod audio;
mod dsp;
mod ui;

use audio::AudioEngine;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn main() -> eframe::Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.iter().any(|argument| argument == "--toggle") {
        if let Err(error) = audio::ask_running_instance("toggle") {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if arguments.iter().any(|argument| argument == "--restore") {
        let device = audio::force_restore();
        println!("output restored to {device}");
        return Ok(());
    }
    if arguments.iter().any(|argument| argument == "--quit") {
        if let Err(error) = audio::ask_running_instance("quit") {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let hidden = arguments.iter().any(|argument| argument == "--hidden");

    audio::install_cleanup();
    audio::recover_output();
    let mut settings = audio::load_session()
        .map(|session| session.settings)
        .unwrap_or_default();
    settings.bypass = false;
    let (engine, error) = match AudioEngine::start(settings) {
        Ok(engine) => (Some(engine), None),
        Err(message) => (None, Some(message)),
    };

    let viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([560.0, 664.0])
        .with_min_inner_size([520.0, 600.0])
        .with_title("OurEQ")
        .with_app_id("oureq")
        .with_decorations(false)
        .with_resizable(true)
        .with_visible(!hidden);
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    let (toggle, quit) = control();
    eframe::run_native(
        "OurEQ",
        options,
        Box::new(move |cc| {
            ui::install_fonts(&cc.egui_ctx);
            ui::theme(&cc.egui_ctx);
            let mut app = ui::OurEq::new(engine, settings, error);
            app.bind_control(Arc::clone(&toggle));
            app.bind_quit(Arc::clone(&quit));
            Ok(Box::new(app))
        }),
    )
}

fn control() -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    let toggle = Arc::new(AtomicBool::new(false));
    let quit = Arc::new(AtomicBool::new(false));
    let path = audio::control_socket_path();
    let _ = std::fs::remove_file(&path);
    let Ok(listener) = UnixListener::bind(&path) else {
        return (toggle, quit);
    };
    let toggle_thread = Arc::clone(&toggle);
    let quit_thread = Arc::clone(&quit);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut message = String::new();
            let _ = stream.read_to_string(&mut message);
            match message.trim() {
                "toggle" => toggle_thread.store(true, Ordering::Relaxed),
                "quit" => {
                    quit_thread.store(true, Ordering::Relaxed);
                    break;
                }
                _ => {}
            }
        }
    });
    (toggle, quit)
}
