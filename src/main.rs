mod config;
mod controller;
mod demo;
mod launch_agent;
mod media;
mod mic_monitor;
mod status_bar;
mod ui;
mod volume;
mod window_anchor;

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::theme::ThemeMode;
use gpui_kit::*;

use crate::controller::{AutopauseService, UiSnapshot};
use crate::demo::{DemoAppearance, DemoOptions, Launch};
use crate::status_bar::{StatusBarCommand, StatusBarIcon, StatusItemAnchor};
use crate::ui::{
    AppCallback, AutopausePopover, POPOVER_WIDTH, PopoverBackend, PopoverConfig,
    WindowCloseCallback, apply_theme, estimated_popover_height, sync_theme_to_appearance,
};

gpui_kit::actions!(autopause, [Quit]);

/// Global runtime state owned by GPUI's App on the main thread.
struct AppRuntime {
    service: Arc<AutopauseService>,
    status_bar: Option<StatusBarIcon>,
    popover: Option<(AnyWindowHandle, Entity<AutopausePopover>)>,
    last_blur_dismiss: Option<Instant>,
    last_snapshot_seq: u64,
}

impl Global for AppRuntime {}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    match demo::parse_args(std::env::args().skip(1)) {
        Ok(Launch::MenuBar) => run_menu_bar_app(),
        Ok(Launch::Demo(options)) => run_demo(options),
        Err(message) => {
            eprintln!("autopause: {message}\n\n{}", demo::USAGE);
            std::process::exit(2);
        }
    }
}

/// The normal launch: a menu-bar accessory app with the audio service running.
fn run_menu_bar_app() {
    let service = AutopauseService::start();
    let quit_service = Arc::clone(&service);

    gpui_kit::application()
        .with_quit_mode(QuitMode::Explicit)
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            // Run as a pure macOS menu bar utility (no Dock icon, no Cmd+Tab entry).
            cx.set_activation_policy(ActivationPolicy::Accessory);
            gpui_kit::init(cx);
            sync_theme_to_appearance(cx.window_appearance(), cx);

            cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
            cx.on_action(|_: &Quit, cx| quit_app(cx));

            cx.on_app_quit({
                let quit_service = Arc::clone(&quit_service);
                move |_cx| {
                    let svc = Arc::clone(&quit_service);
                    async move {
                        svc.shutdown_and_restore();
                    }
                }
            })
            .detach();

            let (cmd_tx, cmd_rx) = async_channel::unbounded::<StatusBarCommand>();
            let status_bar = StatusBarIcon::new(move |cmd| {
                let _ = cmd_tx.try_send(cmd);
            });

            let initial = service.snapshot();
            if let Some(ref icon) = status_bar {
                icon.update(&initial);
            } else {
                log::error!("Failed to create macOS NSStatusItem");
            }

            cx.set_global(AppRuntime {
                service: Arc::clone(&service),
                status_bar,
                popover: None,
                last_blur_dismiss: None,
                last_snapshot_seq: initial.seq,
            });

            // Forward native status bar clicks/menu commands onto GPUI's main loop.
            cx.spawn(async move |cx| {
                while let Ok(cmd) = cmd_rx.recv().await {
                    let _ = cx.update(|cx| handle_status_bar_command(cmd, cx));
                }
            })
            .detach();

            // Forward background CoreAudio mic & state updates onto GPUI's main loop,
            // coalescing any queued burst so we always apply only the newest snapshot.
            let (snap_tx, snap_rx) = async_channel::unbounded::<UiSnapshot>();
            service.subscribe(move |snapshot| {
                let _ = snap_tx.try_send(snapshot.clone());
            });
            cx.spawn(async move |cx| {
                while let Ok(mut snapshot) = snap_rx.recv().await {
                    while let Ok(newer) = snap_rx.try_recv() {
                        if newer.seq >= snapshot.seq {
                            snapshot = newer;
                        }
                    }
                    let _ = cx.update(|cx| apply_snapshot_on_main_thread(snapshot, cx));
                }
            })
            .detach();
        });
}

/// `--demo`: shows the popover with sample data. The audio service does not start,
/// and the popover stays open when it loses focus, so it can be captured.
fn run_demo(options: DemoOptions) {
    let screenshot_path = options.screenshot_path.clone();

    gpui_kit::application()
        .with_quit_mode(QuitMode::Explicit)
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            cx.set_activation_policy(ActivationPolicy::Accessory);
            gpui_kit::init(cx);

            cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
            cx.on_action(|_: &Quit, cx| cx.quit());

            let snapshot = options.scene.snapshot();
            let popover_size = size(px(POPOVER_WIDTH), px(estimated_popover_height(&snapshot)));
            let bounds = Bounds::centered(None, popover_size, cx);

            let quit: AppCallback = Arc::new(|cx: &mut App| cx.quit());
            let escape_quit: WindowCloseCallback = Arc::new(|_, cx: &mut App| cx.quit());
            let config = PopoverConfig {
                backend: PopoverBackend::Demo,
                snapshot,
                held_volume_pct: options.scene.held_volume_pct(),
                follow_system_appearance: options.appearance.is_none(),
                on_quit: quit,
                on_blur_dismiss: None,
                on_escape_close: escape_quit,
            };

            let opened = gpui_kit::open_window(
                popover_window_options(bounds, None),
                cx,
                move |window, cx| {
                    match options.appearance {
                        Some(DemoAppearance::Light) => apply_theme(ThemeMode::Light, cx),
                        Some(DemoAppearance::Dark) => apply_theme(ThemeMode::Dark, cx),
                        None => sync_theme_to_appearance(window.appearance(), cx),
                    }
                    cx.new(|cx| AutopausePopover::new(config, window, cx))
                },
            );
            match opened {
                Ok((handle, _)) => {
                    cx.activate(true);
                    if let Some(path) = screenshot_path {
                        capture_demo_screenshot(handle, path, cx);
                    }
                }
                Err(err) => {
                    log::error!("Failed to open Autopause demo window: {err}");
                    cx.quit();
                }
            }
        });
}

#[cfg(feature = "screenshot")]
fn capture_demo_screenshot(handle: AnyWindowHandle, path: String, cx: &mut App) {
    cx.spawn(async move |cx| {
        // Let the first frame measure & fit the panel height and settle the 160ms level spring.
        cx.background_executor()
            .timer(Duration::from_millis(450))
            .await;
        let _ = cx.update(|cx| {
            let result = handle.update(cx, |_, window, _| window.render_to_image());
            match result {
                Ok(Ok(img)) => {
                    if let Some(parent) = std::path::Path::new(&path).parent() {
                        if !parent.as_os_str().is_empty() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                    }
                    if let Err(err) = img.save(&path) {
                        eprintln!("autopause: failed to save screenshot to {path}: {err}");
                        std::process::exit(1);
                    }
                    println!("Saved screenshot ({}x{}) to {path}", img.width(), img.height());
                }
                Ok(Err(err)) => {
                    eprintln!("autopause: render_to_image failed: {err}");
                    std::process::exit(1);
                }
                Err(err) => {
                    eprintln!("autopause: window unavailable for screenshot: {err}");
                    std::process::exit(1);
                }
            }
            cx.quit();
        });
    })
    .detach();
}

#[cfg(not(feature = "screenshot"))]
fn capture_demo_screenshot(_handle: AnyWindowHandle, _path: String, cx: &mut App) {
    eprintln!("autopause: --screenshot requires building with `--features screenshot`");
    cx.quit();
    std::process::exit(2);
}

/// A borderless, transparent pop-up window. The popover paints its own rounded panel.
fn popover_window_options(bounds: Bounds<Pixels>, display_id: Option<DisplayId>) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: None,
        focus: true,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        display_id,
        window_background: WindowBackgroundAppearance::Transparent,
        ..Default::default()
    }
}

fn handle_status_bar_command(cmd: StatusBarCommand, cx: &mut App) {
    match cmd {
        StatusBarCommand::TogglePopover(anchor) => toggle_popover(anchor, cx),
        StatusBarCommand::OpenPopover(anchor) => open_or_focus_popover(anchor, cx),
        StatusBarCommand::ClosePopover => {
            close_popover(cx);
        }
        StatusBarCommand::ToggleEnabled => {
            let service = Arc::clone(&cx.global::<AppRuntime>().service);
            service.toggle_enabled();
        }
        StatusBarCommand::ToggleLaunchAtLogin => {
            let service = Arc::clone(&cx.global::<AppRuntime>().service);
            service.toggle_launch_at_login();
        }
        StatusBarCommand::SetMode(mode) => {
            let service = Arc::clone(&cx.global::<AppRuntime>().service);
            service.set_mode(mode);
        }
        StatusBarCommand::Quit => quit_app(cx),
    }
}

fn toggle_popover(anchor: Option<StatusItemAnchor>, cx: &mut App) {
    if close_popover(cx) {
        return;
    }

    // If clicking the status bar icon just caused a focus-loss dismissal < 180 ms ago,
    // treat this click as closing the popover rather than immediately re-opening it.
    if let Some(dismissed_at) = cx.global::<AppRuntime>().last_blur_dismiss {
        if dismissed_at.elapsed() < Duration::from_millis(180) {
            cx.global_mut::<AppRuntime>().last_blur_dismiss = None;
            return;
        }
    }

    open_or_focus_popover(anchor, cx);
}

fn close_popover(cx: &mut App) -> bool {
    let (service, existing) = {
        let runtime = cx.global_mut::<AppRuntime>();
        (Arc::clone(&runtime.service), runtime.popover.take())
    };
    if let Some((handle, _)) = existing {
        service.flush_config();
        return handle
            .update(cx, |_, window, _| {
                window.remove_window();
            })
            .is_ok();
    }
    false
}

fn open_or_focus_popover(anchor: Option<StatusItemAnchor>, cx: &mut App) {
    if let Some((handle, _)) = cx.global::<AppRuntime>().popover {
        let ok = handle
            .update(cx, |_, window, cx| {
                window.activate_window();
                cx.activate(true);
            })
            .is_ok();
        if ok {
            return;
        }
        cx.global_mut::<AppRuntime>().popover = None;
    }

    let (service, fallback_anchor) = {
        let runtime = cx.global::<AppRuntime>();
        (
            Arc::clone(&runtime.service),
            runtime
                .status_bar
                .as_ref()
                .and_then(StatusBarIcon::current_anchor),
        )
    };
    let anchor = anchor.or(fallback_anchor);
    let snapshot = service.snapshot();
    let held_volume_pct = snapshot.held_volume_pct;
    // The first frame sets the measured height. This guess places the window.
    let height = estimated_popover_height(&snapshot);
    let popover_size = size(px(POPOVER_WIDTH), px(height));

    let (display_id, bounds) = if let Some(anchor) = anchor {
        let max_x = (anchor.screen_width - POPOVER_WIDTH - 8.0).max(8.0);
        let max_y = (anchor.screen_height - height - 8.0).max(24.0);
        let x = (anchor.center_x - POPOVER_WIDTH * 0.5).clamp(8.0, max_x);
        let y = (anchor.bottom_y + 6.0).min(max_y);
        let display_id = anchor.cg_display_id.map(|id| DisplayId::from(id as u64));
        (display_id, Bounds::new(point(px(x), px(y)), popover_size))
    } else {
        (None, Bounds::centered(None, popover_size, cx))
    };

    let options = popover_window_options(bounds, display_id);

    let on_quit: AppCallback = Arc::new(|cx| quit_app(cx));
    let on_blur_dismiss: WindowCloseCallback = Arc::new(|closing_handle, cx| {
        if cx.has_global::<AppRuntime>() {
            let runtime = cx.global_mut::<AppRuntime>();
            if runtime.popover.as_ref().map(|(h, _)| *h) == Some(closing_handle) {
                runtime.popover = None;
                runtime.last_blur_dismiss = Some(Instant::now());
            }
        }
    });
    let on_escape_close: WindowCloseCallback = Arc::new(|closing_handle, cx| {
        if cx.has_global::<AppRuntime>() {
            let runtime = cx.global_mut::<AppRuntime>();
            if runtime.popover.as_ref().map(|(h, _)| *h) == Some(closing_handle) {
                runtime.popover = None;
                runtime.last_blur_dismiss = None;
            }
        }
    });

    let config = PopoverConfig {
        backend: PopoverBackend::Service(Arc::clone(&service)),
        snapshot,
        held_volume_pct,
        follow_system_appearance: true,
        on_quit,
        on_blur_dismiss: Some(on_blur_dismiss),
        on_escape_close,
    };

    match gpui_kit::open_window(options, cx, move |window, cx| {
        sync_theme_to_appearance(window.appearance(), cx);
        cx.new(|cx| AutopausePopover::new(config, window, cx))
    }) {
        Ok((handle, view)) => {
            cx.global_mut::<AppRuntime>().popover = Some((handle, view));
            cx.activate(true);
        }
        Err(err) => {
            log::error!("Failed to open Autopause popover window: {err}");
        }
    }
}

fn apply_snapshot_on_main_thread(snapshot: UiSnapshot, cx: &mut App) {
    if !cx.has_global::<AppRuntime>() {
        return;
    }

    {
        let runtime = cx.global_mut::<AppRuntime>();
        if snapshot.seq > 0 && snapshot.seq < runtime.last_snapshot_seq {
            return;
        }
        runtime.last_snapshot_seq = snapshot.seq;
    }

    if let Some(ref icon) = cx.global::<AppRuntime>().status_bar {
        icon.update(&snapshot);
    }

    let popover = cx.global::<AppRuntime>().popover.clone();
    if let Some((handle, view)) = popover {
        let updated = handle.update(cx, |_, window, cx| {
            view.update(cx, |popover, cx| {
                popover.apply_snapshot(snapshot, window, cx);
            });
        });
        if updated.is_err() {
            cx.global_mut::<AppRuntime>().popover = None;
        }
    }
}

fn quit_app(cx: &mut App) {
    if cx.has_global::<AppRuntime>() {
        cx.global::<AppRuntime>().service.shutdown_and_restore();
    }
    cx.quit();
}
