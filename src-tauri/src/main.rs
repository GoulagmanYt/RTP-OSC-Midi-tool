// OSCMidi is a GUI application in every build profile. This also keeps the
// private `--vst-probe` mode, which reuses this executable, from allocating a
// console window during bridge start or VST changes.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use ::tauri::{Emitter, Manager};
use osc_midi_bridge::{
    plugin_probe,
    tauri::{commands::*, state::AppState, window::handle_window_event},
    types,
};

fn main() {
    if let Some(exit_code) = plugin_probe::probe_cli_exit_code() {
        if exit_code == 0 {
            return;
        }
        std::process::exit(exit_code);
    }
    let _timer_guard = osc_midi_bridge::audio::windows_tuning::enable_high_resolution_timer();
    let _tuning_diagnostics =
        osc_midi_bridge::audio::windows_tuning::start_audio_tuning_diagnostics();
    osc_midi_bridge::audio::windows_tuning::reapply_process_priority_on_focus_loss();
    #[cfg(feature = "latency-diagnostics")]
    let _latency_trace = osc_midi_bridge::latency_trace::start_file_recorder();
    std::panic::set_hook(Box::new(|info| {
        let msg = match info.payload().downcast_ref::<&str>() {
            Some(s) => *s,
            None => match info.payload().downcast_ref::<String>() {
                Some(s) => &s[..],
                None => "Box<Any>",
            },
        };
        let location = info
            .location()
            .map(|l| format!("file '{}' at line {}", l.file(), l.line()))
            .unwrap_or("unknown location".into());
        let err_msg = format!("PANIC: '{}' at {}", msg, location);
        eprintln!("{}", err_msg);
        let panic_path = osc_midi_bridge::app_paths::config_dir()
            .map(|dir| dir.join("panic.log"))
            .unwrap_or_else(|| std::path::PathBuf::from("panic.log"));
        if let Some(parent) = panic_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        const MAX_PANIC_LOG_BYTES: u64 = 5 * 1024 * 1024;
        if !osc_midi_bridge::config::has_reparse_point_or_symlink(&panic_path).unwrap_or(true) {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::fs::OpenOptionsExt;
                opts.custom_flags(0x0020_0000);
            }
            if let Ok(mut file) = opts.open(&panic_path) {
                if osc_midi_bridge::config::verify_handle_not_reparse(&file).is_ok()
                    && file
                        .metadata()
                        .map(|meta| meta.len() <= MAX_PANIC_LOG_BYTES)
                        .unwrap_or(false)
                {
                    use std::io::Write;
                    let _ = writeln!(
                        file,
                        "[{}] {}",
                        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                        err_msg
                    );
                }
            }
        }
    }));

    env_logger::init();

    if let Err(error) = run_app() {
        log::error!("Fatal application error: {error}");
        eprintln!("Fatal application error: {error}");
        std::process::exit(1);
    }
}

fn run_app() -> Result<(), Box<dyn std::error::Error>> {
    ::tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::new())
        .on_window_event(|window, event| {
            #[cfg(target_os = "windows")]
            {
                handle_window_event(event, window);
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = (window, event);
            }
        })
        .invoke_handler(::tauri::generate_handler![
            get_config,
            save_config,
            list_midi_inputs,
            list_midi_outputs,
            start_bridge,
            stop_bridge,
            panic_midi,
            get_status,
            restart_rtp,
            preflight_check,
            refresh_rtp_sessions,
            get_rtp_participants,
            ping_audio,
            reload_vst,
            reset_config_defaults,
            export_config,
            export_diagnostics,
            import_config,
            get_app_paths,
            open_app_dir,
            clear_log_file,
            list_audio_backends,
            list_audio_devices,
            list_vst_plugins,
            refresh_vst_plugins,
            retest_vst_plugin,
            open_vst_folder,
            list_vst_parameters,
            set_vst_parameter,
            open_vst_ui,
            close_vst_ui,
            set_master_gain,
            set_audio_limiter,
            set_vst_eq,
            send_test_midi,
            run_automated_stress_test
        ])
        .setup(|app| {
            let window = app.get_webview_window("main").ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "main webview window was not created",
                )
            })?;

            #[cfg(target_os = "windows")]
            {
                window.set_decorations(false)?;
                window.set_always_on_top(false)?;
                window.set_resizable(true)?;
                window.set_title("")?;
                let _ =
                    osc_midi_bridge::tauri::window::setup_main_window(&window.as_ref().window());
                osc_midi_bridge::audio::windows_tuning::reapply_process_priority_on_focus_loss();
            }
            // UI readiness is telemetry only and must not prevent startup if no listener exists yet.
            window
                .emit("log:entry", types::LogEvent::new("info", "Interface ready"))
                .ok();
            Ok(())
        })
        .build(::tauri::generate_context!())?
        .run({
            let exiting = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let finished = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            move |app, event| {
                if let ::tauri::RunEvent::ExitRequested { api, .. } = event {
                    use std::sync::atomic::Ordering;
                    if finished.load(Ordering::Acquire) {
                        return;
                    }
                    api.prevent_exit();
                    if !exiting.swap(true, Ordering::AcqRel) {
                        let app = app.clone();
                        let finished = finished.clone();
                        ::tauri::async_runtime::spawn(async move {
                            let app_for_stop = app.clone();
                            let shutdown = tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                ::tauri::async_runtime::spawn(async move {
                                    let state = app_for_stop.state::<AppState>();
                                    state.rtp_discovery.stop();
                                    if let Err(error) =
                                        osc_midi_bridge::application::services::stop_bridge(
                                            &app_for_stop,
                                            &state,
                                        )
                                        .await
                                    {
                                        log::error!("Shutdown failed: {error}");
                                    }
                                }),
                            )
                            .await;
                            match shutdown {
                                Ok(Err(join_err)) => {
                                    log::error!("Shutdown task panicked: {join_err}")
                                }
                                Err(_) => log::warn!("Timed out waiting for bridge shutdown"),
                                Ok(Ok(())) => {}
                            }
                            finished.store(true, Ordering::Release);
                            app.exit(0);
                        });
                    }
                }
            }
        });
    Ok(())
}
