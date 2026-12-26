mod server;

use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use server::PiRoamCli;
use std::cell::RefCell;
use std::env;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread;
use webkit6::prelude::*;

const APP_ID: &str = "com.earendil.PiRoam";

#[derive(Debug, Clone)]
struct CliArgs {
    pi_name: String,
    pi_roam_bin: Option<PathBuf>,
}

fn parse_args() -> CliArgs {
    let mut pi_name = "default".to_string();
    let mut pi_roam_bin = None;
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pi" => {
                if let Some(val) = args.next() {
                    pi_name = val;
                } else {
                    eprintln!("Error: --pi requires a value");
                    std::process::exit(2);
                }
            }
            "--pi-roam-bin" => {
                if let Some(val) = args.next() {
                    pi_roam_bin = Some(PathBuf::from(val));
                } else {
                    eprintln!("Error: --pi-roam-bin requires a value");
                    std::process::exit(2);
                }
            }
            "-h" | "--help" => {
                println!(
                    "Usage: pi-roam-gtk [--pi <name>] [--pi-roam-bin <path>]\n\n\
                     Options:\n\
                       --pi <name>           Pi instance name (default: \"default\")\n\
                       --pi-roam-bin <path>  Path to the pi-roam executable\n\
                       -h, --help            Show this help message"
                );
                std::process::exit(0);
            }
            other => {
                eprintln!("Unknown argument: {other} (try --help)");
                std::process::exit(2);
            }
        }
    }

    CliArgs {
        pi_name,
        pi_roam_bin,
    }
}

#[derive(Debug, Default)]
struct Lifecycle {
    cli: Option<PiRoamCli>,
    starting: bool,
    started_by_us: bool,
    stopping: bool,
    close_requested: bool,
    port: Option<u16>,
}

enum StartupEvent {
    Ready { url: String },
    Failed(String),
    CancelledAndStopped,
}

fn hide_titlebar_flag_path() -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let data_home = env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{home}/.local/share"));
    PathBuf::from(format!("{data_home}/pi-roam-gtk/hide-titlebar"))
}

fn load_hide_titlebar() -> bool {
    hide_titlebar_flag_path().exists()
}

fn save_hide_titlebar(hide: bool) {
    let path = hide_titlebar_flag_path();
    if hide {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, b"1\n");
    } else {
        let _ = std::fs::remove_file(&path);
    }
}

fn webkit_dirs() -> (String, String) {
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let data_home = env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{home}/.local/share"));
    let cache_home = env::var("XDG_CACHE_HOME").unwrap_or_else(|_| format!("{home}/.cache"));

    let data_dir = format!("{data_home}/pi-roam-gtk/webkit");
    let cache_dir = format!("{cache_home}/pi-roam-gtk/webkit");
    let _ = std::fs::create_dir_all(&data_dir);
    let _ = std::fs::create_dir_all(&cache_dir);
    (data_dir, cache_dir)
}

fn is_local_pi_url(uri: &str, port: Option<u16>) -> bool {
    let Some(port) = port else {
        return false;
    };
    let prefixes = [
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
        format!("http://[::1]:{port}"),
    ];
    prefixes.iter().any(|p| {
        uri == p || uri.starts_with(&format!("{p}/")) || uri.starts_with(&format!("{p}?"))
    })
}

fn open_external_uri(window: &adw::ApplicationWindow, uri: &str) {
    if uri.starts_with("http://") || uri.starts_with("https://") || uri.starts_with("mailto:") {
        let launcher = gtk4::UriLauncher::new(uri);
        launcher.launch(Some(window), gio::Cancellable::NONE, |res| {
            if let Err(err) = res {
                eprintln!("Failed to open external URI: {err}");
            }
        });
    }
}

fn build_webview(
    app: &adw::Application,
    window: &adw::ApplicationWindow,
    lifecycle: &Arc<Mutex<Lifecycle>>,
) -> webkit6::WebView {
    let (data_dir, cache_dir) = webkit_dirs();
    let network_session = webkit6::NetworkSession::new(Some(&data_dir), Some(&cache_dir));

    let settings = webkit6::Settings::builder()
        .enable_developer_extras(true)
        .javascript_can_access_clipboard(true)
        .enable_smooth_scrolling(true)
        .enable_webgl(true)
        .enable_media_stream(true)
        .build();

    let webview = webkit6::WebView::builder()
        .network_session(&network_session)
        .settings(&settings)
        .hexpand(true)
        .vexpand(true)
        .build();

    // Handle external links in decide-policy
    {
        let window = window.clone();
        let lifecycle = lifecycle.clone();
        webview.connect_decide_policy(move |_wv, decision, decision_type| {
            if matches!(
                decision_type,
                webkit6::PolicyDecisionType::NewWindowAction
                    | webkit6::PolicyDecisionType::NavigationAction
            ) {
                if let Some(nav_decision) =
                    decision.downcast_ref::<webkit6::NavigationPolicyDecision>()
                {
                    if let Some(action) = nav_decision.navigation_action() {
                        if let Some(req) = action.request() {
                            if let Some(uri) = req.uri() {
                                let uri_str = uri.as_str();
                                let port = lifecycle.lock().ok().and_then(|s| s.port);
                                let is_external = (uri_str.starts_with("http://")
                                    || uri_str.starts_with("https://"))
                                    && !is_local_pi_url(uri_str, port);

                                if is_external {
                                    // For NewWindowAction always open externally; for regular link clicks too
                                    if decision_type == webkit6::PolicyDecisionType::NewWindowAction
                                        || action.navigation_type()
                                            == webkit6::NavigationType::LinkClicked
                                    {
                                        decision.ignore();
                                        open_external_uri(&window, uri_str);
                                        return true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            false
        });
    }

    // Handle window.open / target="_blank"
    {
        let window = window.clone();
        let lifecycle = lifecycle.clone();
        webview.connect_create(move |wv, action| {
            if let Some(req) = action.request() {
                if let Some(uri) = req.uri() {
                    let uri_str = uri.as_str();
                    let port = lifecycle.lock().ok().and_then(|s| s.port);
                    if is_local_pi_url(uri_str, port) {
                        wv.load_uri(uri_str);
                    } else {
                        open_external_uri(&window, uri_str);
                    }
                }
            }
            None
        });
    }

    // Forward web notifications to GNOME notifications
    {
        let app = app.clone();
        webview.connect_show_notification(move |_wv, notification| {
            let title = notification
                .title()
                .map(|s| s.to_string())
                .unwrap_or_else(|| "Pi Roam".to_string());
            let gio_notif = gio::Notification::new(&title);
            if let Some(body) = notification.body() {
                gio_notif.set_body(Some(body.as_str()));
            }
            let id = format!("pi-roam-{}", notification.id());
            app.send_notification(Some(&id), &gio_notif);
            true
        });
    }

    // Allow notifications / clipboard / media for local Pi Roam
    webview.connect_permission_request(|_wv, request| {
        if request.is::<webkit6::NotificationPermissionRequest>()
            || request.is::<webkit6::ClipboardPermissionRequest>()
            || request.is::<webkit6::UserMediaPermissionRequest>()
        {
            request.allow();
            return true;
        }
        false
    });

    // Sync page title to window title
    {
        let window = window.clone();
        webview.connect_title_notify(move |wv| {
            if let Some(title) = wv.title() {
                if !title.is_empty() {
                    window.set_title(Some(title.as_str()));
                    return;
                }
            }
            window.set_title(Some("Pi Roam"));
        });
    }

    webview
}

fn build_ui(app: &adw::Application, cli_args: CliArgs, lifecycle: Arc<Mutex<Lifecycle>>) {
    // If already open, just present the existing window
    if let Some(existing) = app.active_window() {
        existing.present();
        return;
    }

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Pi Roam")
        .default_width(1400)
        .default_height(900)
        .build();

    let webview = build_webview(app, &window, &lifecycle);

    // HeaderBar
    let header = adw::HeaderBar::new();

    let back_btn = gtk4::Button::builder()
        .icon_name("go-previous-symbolic")
        .tooltip_text("Back (Alt+Left)")
        .sensitive(false)
        .build();
    let fwd_btn = gtk4::Button::builder()
        .icon_name("go-next-symbolic")
        .tooltip_text("Forward (Alt+Right)")
        .sensitive(false)
        .build();
    let reload_btn = gtk4::Button::builder()
        .icon_name("view-refresh-symbolic")
        .tooltip_text("Reload (Ctrl+R)")
        .sensitive(false)
        .build();

    let nav_box = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
    nav_box.add_css_class("linked");
    nav_box.append(&back_btn);
    nav_box.append(&fwd_btn);

    header.pack_start(&nav_box);
    header.pack_start(&reload_btn);

    // Menu button
    let menu = gio::Menu::new();
    let view_section = gio::Menu::new();
    view_section.append(Some("Toggle Title Bar"), Some("win.toggle-titlebar"));
    view_section.append(Some("Fullscreen"), Some("win.fullscreen"));
    view_section.append(Some("Zoom In"), Some("win.zoom-in"));
    view_section.append(Some("Zoom Out"), Some("win.zoom-out"));
    view_section.append(Some("Reset Zoom"), Some("win.zoom-reset"));
    menu.append_section(None, &view_section);

    let tools_section = gio::Menu::new();
    tools_section.append(Some("Open in Default Browser"), Some("win.open-browser"));
    tools_section.append(Some("Web Inspector"), Some("win.inspector"));
    menu.append_section(None, &tools_section);

    let app_section = gio::Menu::new();
    app_section.append(Some("Quit"), Some("win.quit"));
    menu.append_section(None, &app_section);

    let menu_btn = gtk4::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .tooltip_text("Menu")
        .build();
    header.pack_end(&menu_btn);

    // Wire navigation buttons
    {
        let wv = webview.clone();
        back_btn.connect_clicked(move |_| wv.go_back());
    }
    {
        let wv = webview.clone();
        fwd_btn.connect_clicked(move |_| wv.go_forward());
    }
    {
        let wv = webview.clone();
        reload_btn.connect_clicked(move |_| wv.reload());
    }
    {
        let back_btn = back_btn.clone();
        let fwd_btn = fwd_btn.clone();
        webview.connect_load_changed(move |wv, _| {
            back_btn.set_sensitive(wv.can_go_back());
            fwd_btn.set_sensitive(wv.can_go_forward());
        });
    }

    // Loading page
    let spinner = adw::Spinner::new();
    spinner.set_width_request(36);
    spinner.set_height_request(36);

    let loading_page = adw::StatusPage::builder()
        .title("Starting Pi Roam…")
        .description(format!("Launching Pi '{}' locally", cli_args.pi_name))
        .child(&spinner)
        .build();

    // Error / Already-Running page
    let quit_btn = gtk4::Button::builder()
        .label("Quit")
        .halign(gtk4::Align::Center)
        .build();
    quit_btn.add_css_class("pill");
    quit_btn.add_css_class("suggested-action");
    {
        let window = window.clone();
        quit_btn.connect_clicked(move |_| window.close());
    }

    let error_page = adw::StatusPage::builder()
        .icon_name("dialog-warning-symbolic")
        .title("Unable to Start Pi Roam")
        .child(&quit_btn)
        .build();

    // Stack
    let stack = gtk4::Stack::new();
    stack.set_transition_type(gtk4::StackTransitionType::Crossfade);
    stack.add_named(&loading_page, Some("loading"));
    stack.add_named(&error_page, Some("error"));
    stack.add_named(&webview, Some("web"));
    stack.set_visible_child_name("loading");

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_reveal_top_bars(!load_hide_titlebar());
    toolbar_view.set_content(Some(&stack));
    window.set_content(Some(&toolbar_view));

    // Window actions & keyboard shortcuts
    {
        let tv = toolbar_view.clone();
        let act = gio::SimpleAction::new("toggle-titlebar", None);
        act.connect_activate(move |_, _| {
            let reveal = !tv.reveals_top_bars();
            tv.set_reveal_top_bars(reveal);
            save_hide_titlebar(!reveal);
        });
        window.add_action(&act);
    }
    {
        let window_ref = window.clone();
        let act = gio::SimpleAction::new("fullscreen", None);
        act.connect_activate(move |_, _| {
            window_ref.set_fullscreened(!window_ref.is_fullscreen());
        });
        window.add_action(&act);
    }
    {
        let tv = toolbar_view.clone();
        window.connect_fullscreened_notify(move |win| {
            if win.is_fullscreen() {
                tv.set_reveal_top_bars(false);
            } else {
                tv.set_reveal_top_bars(!load_hide_titlebar());
            }
        });
    }
    {
        let wv = webview.clone();
        let act = gio::SimpleAction::new("reload", None);
        act.connect_activate(move |_, _| wv.reload());
        window.add_action(&act);
    }
    {
        let wv = webview.clone();
        let act = gio::SimpleAction::new("back", None);
        act.connect_activate(move |_, _| wv.go_back());
        window.add_action(&act);
    }
    {
        let wv = webview.clone();
        let act = gio::SimpleAction::new("forward", None);
        act.connect_activate(move |_, _| wv.go_forward());
        window.add_action(&act);
    }
    {
        let wv = webview.clone();
        let act = gio::SimpleAction::new("zoom-in", None);
        act.connect_activate(move |_, _| {
            let z = (wv.zoom_level() + 0.1).min(3.0);
            wv.set_zoom_level(z);
        });
        window.add_action(&act);
    }
    {
        let wv = webview.clone();
        let act = gio::SimpleAction::new("zoom-out", None);
        act.connect_activate(move |_, _| {
            let z = (wv.zoom_level() - 0.1).max(0.5);
            wv.set_zoom_level(z);
        });
        window.add_action(&act);
    }
    {
        let wv = webview.clone();
        let act = gio::SimpleAction::new("zoom-reset", None);
        act.connect_activate(move |_, _| wv.set_zoom_level(1.0));
        window.add_action(&act);
    }
    {
        let wv = webview.clone();
        let act = gio::SimpleAction::new("inspector", None);
        act.connect_activate(move |_, _| {
            if let Some(inspector) = wv.inspector() {
                inspector.show();
            }
        });
        window.add_action(&act);
    }
    {
        let window_ref = window.clone();
        let wv = webview.clone();
        let act = gio::SimpleAction::new("open-browser", None);
        act.connect_activate(move |_, _| {
            if let Some(uri) = wv.uri() {
                open_external_uri(&window_ref, uri.as_str());
            }
        });
        window.add_action(&act);
    }
    {
        let window_ref = window.clone();
        let act = gio::SimpleAction::new("quit", None);
        act.connect_activate(move |_, _| window_ref.close());
        window.add_action(&act);
    }

    app.set_accels_for_action("win.quit", &["<Primary>q"]);
    app.set_accels_for_action("win.toggle-titlebar", &["<Alt>f"]);
    app.set_accels_for_action("win.fullscreen", &["F11"]);
    app.set_accels_for_action("win.reload", &["<Primary>r", "F5"]);
    app.set_accels_for_action("win.zoom-in", &["<Primary>plus", "<Primary>equal"]);
    app.set_accels_for_action("win.zoom-out", &["<Primary>minus"]);
    app.set_accels_for_action("win.zoom-reset", &["<Primary>0"]);
    app.set_accels_for_action("win.inspector", &["<Primary><Shift>i", "F12"]);
    app.set_accels_for_action("win.back", &["<Alt>Left"]);
    app.set_accels_for_action("win.forward", &["<Alt>Right"]);

    // Close handler: stop pi-roam if we started it
    {
        let app = app.clone();
        let lifecycle = lifecycle.clone();
        let stack = stack.clone();
        let loading_page = loading_page.clone();

        window.connect_close_request(move |win| {
            let mut state = lifecycle.lock().unwrap();

            if state.stopping {
                // Already stopping in background; wait for it to finish
                return glib::Propagation::Stop;
            }

            if state.starting {
                // Startup is still in progress; signal worker to stop it once done
                state.close_requested = true;
                loading_page.set_title("Stopping Pi Roam…");
                loading_page.set_description(Some("Finishing startup before shutting down"));
                stack.set_visible_child_name("loading");
                return glib::Propagation::Stop;
            }

            if state.started_by_us {
                state.stopping = true;
                let cli = state.cli.clone();
                drop(state);

                // Hide immediately so closing feels responsive, then stop pi-roam cleanly
                win.set_visible(false);

                let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
                thread::spawn(move || {
                    let res = match cli {
                        Some(cli) => cli.stop(),
                        None => Ok(()),
                    };
                    let _ = tx.send(res);
                });

                let app = app.clone();
                let lifecycle = lifecycle.clone();
                glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
                    match rx.try_recv() {
                        Ok(res) => {
                            if let Err(err) = res {
                                eprintln!("Warning: failed to stop pi-roam cleanly: {err}");
                            }
                            if let Ok(mut s) = lifecycle.lock() {
                                s.started_by_us = false;
                                s.stopping = false;
                            }
                            app.quit();
                            glib::ControlFlow::Break
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            app.quit();
                            glib::ControlFlow::Break
                        }
                    }
                });

                return glib::Propagation::Stop;
            }

            glib::Propagation::Proceed
        });
    }

    // Handle SIGINT (2) and SIGTERM (15) cleanly through the window close handler
    for sig in [2, 15] {
        let win_weak = window.downgrade();
        glib_unix::unix_signal_add_local(sig, move || {
            if let Some(win) = win_weak.upgrade() {
                win.close();
            }
            glib::ControlFlow::Break
        });
    }

    window.present();

    // Launch startup check + pi-roam start in background thread
    {
        let mut state = lifecycle.lock().unwrap();
        state.starting = true;
    }

    let (tx, rx) = std::sync::mpsc::channel::<StartupEvent>();
    {
        let lifecycle = lifecycle.clone();
        let cli_args = cli_args.clone();

        thread::spawn(move || {
            let cli = match PiRoamCli::discover(cli_args.pi_name.clone(), cli_args.pi_roam_bin) {
                Ok(c) => c,
                Err(e) => {
                    if let Ok(mut s) = lifecycle.lock() {
                        s.starting = false;
                    }
                    let _ = tx.send(StartupEvent::Failed(e));
                    return;
                }
            };

            if let Ok(mut s) = lifecycle.lock() {
                s.cli = Some(cli.clone());
            }

            // 1. Check whether pi-roam was already running before we launched
            let was_running = match cli.query_state() {
                Ok(Some(info)) if info.state == "running" => true,
                Ok(_) => false,
                Err(e) => {
                    if let Ok(mut s) = lifecycle.lock() {
                        s.starting = false;
                    }
                    let _ = tx.send(StartupEvent::Failed(e));
                    return;
                }
            };

            // 2. Run `pi-roam start` (starts if stopped, or returns the owner sign-in URL if running)
            match cli.start_or_get_url() {
                Ok((port, url)) => {
                    let should_stop = {
                        let mut s = lifecycle.lock().unwrap();
                        s.starting = false;
                        s.port = Some(port);
                        if !was_running {
                            if s.close_requested {
                                s.stopping = true;
                                true
                            } else {
                                s.started_by_us = true;
                                false
                            }
                        } else {
                            false
                        }
                    };

                    if should_stop {
                        let _ = cli.stop();
                        let _ = tx.send(StartupEvent::CancelledAndStopped);
                    } else {
                        let _ = tx.send(StartupEvent::Ready { url });
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = lifecycle.lock() {
                        s.starting = false;
                    }
                    let _ = tx.send(StartupEvent::Failed(e));
                }
            }
        });
    }

    // Poll startup channel on the GTK main thread
    let rx = Rc::new(RefCell::new(rx));
    {
        let app = app.clone();
        let stack = stack.clone();
        let error_page = error_page.clone();
        let webview = webview.clone();
        let reload_btn = reload_btn.clone();

        glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
            let msg = rx.borrow().try_recv();
            match msg {
                Ok(StartupEvent::Ready { url }) => {
                    webview.load_uri(&url);
                    reload_btn.set_sensitive(true);
                    stack.set_visible_child_name("web");
                    glib::ControlFlow::Break
                }
                Ok(StartupEvent::Failed(err)) => {
                    error_page.set_icon_name(Some("dialog-error-symbolic"));
                    error_page.set_title("Failed to Start Pi Roam");
                    error_page.set_description(Some(&err));
                    stack.set_visible_child_name("error");
                    glib::ControlFlow::Break
                }
                Ok(StartupEvent::CancelledAndStopped) => {
                    app.quit();
                    glib::ControlFlow::Break
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            }
        });
    }
}

fn main() -> glib::ExitCode {
    let cli_args = parse_args();
    let lifecycle = Arc::new(Mutex::new(Lifecycle::default()));

    let app = adw::Application::builder()
        .application_id(APP_ID)
        .build();

    {
        let cli_args = cli_args.clone();
        let lifecycle = lifecycle.clone();
        app.connect_activate(move |app| {
            build_ui(app, cli_args.clone(), lifecycle.clone());
        });
    }

    let argv0 = env::args()
        .next()
        .unwrap_or_else(|| "pi-roam-gtk".to_string());
    let exit_code = app.run_with_args(&[&argv0]);

    // Safety net: if we exited abnormally while still owning pi-roam, stop it now
    if let Ok(mut s) = lifecycle.lock() {
        if s.started_by_us && !s.stopping {
            s.started_by_us = false;
            if let Some(cli) = s.cli.take() {
                let _ = cli.stop();
            }
        }
    }

    exit_code
}
