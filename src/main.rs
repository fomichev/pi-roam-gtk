mod config;
mod server;

use config::{
    Mode, clear_permissions, grant_permissions, is_permission_allowed, load_config,
    normalize_remote_url, origin_of, revoke_permission, save_config, saved_permission_count,
};
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;
use libadwaita::prelude::*;
use server::PiRoamCli;
use std::cell::RefCell;
use std::env;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::SystemTime;
use webkit6::prelude::*;

const APP_ID: &str = "com.earendil.PiRoam";

#[derive(Debug, Clone)]
struct CliArgs {
    pi_name: String,
    pi_roam_bin: Option<PathBuf>,
    url: Option<String>,
    adopt_local: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BinStamp {
    dev: u64,
    ino: u64,
    modified: Option<SystemTime>,
}

fn read_bin_stamp(path: &std::path::Path) -> Option<BinStamp> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || (meta.mode() & 0o111 == 0) {
        return None;
    }
    Some(BinStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        modified: meta.modified().ok(),
    })
}

fn parse_args() -> CliArgs {
    let mut pi_name = "default".to_string();
    let mut pi_roam_bin = None;
    let mut url = None;
    let mut adopt_local = false;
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
            "--url" => {
                if let Some(val) = args.next() {
                    url = Some(val);
                } else {
                    eprintln!("Error: --url requires a value");
                    std::process::exit(2);
                }
            }
            "--adopt-local" => {
                adopt_local = true;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: pi-roam-gtk [--pi <name>] [--pi-roam-bin <path>] [--url <url>]\n\n\
                     Options:\n\
                       --pi <name>           Local Pi instance name (default: \"default\")\n\
                       --pi-roam-bin <path>  Path to the pi-roam executable\n\
                       --url <url>           Open a remote Pi URL or one-time sign-in link directly\n\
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
        url,
        adopt_local,
    }
}

#[derive(Debug, Clone)]
enum ConnectTarget {
    Local,
    Remote(String),
}

#[derive(Debug, Default)]
struct Lifecycle {
    cli: Option<PiRoamCli>,
    starting: bool,
    started_by_us: bool,
    stopping: bool,
    close_requested: bool,
    restart_requested: bool,
    active_origin: Option<String>,
    pending_load_gen: Option<u64>,
    next_load_gen: u64,
    last_target: Option<ConnectTarget>,
}

enum StartupEvent {
    Ready { url: String },
    Failed(String),
    CancelledAndStopped,
}

fn legacy_hide_titlebar_flag_path() -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let data_home = env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{home}/.local/share"));
    PathBuf::from(format!("{data_home}/pi-roam-gtk/hide-titlebar"))
}

fn load_hide_titlebar() -> bool {
    let cfg = load_config();
    cfg.hide_titlebar
        .unwrap_or_else(|| legacy_hide_titlebar_flag_path().exists())
}

fn save_hide_titlebar(hide: bool) {
    let mut cfg = load_config();
    cfg.hide_titlebar = Some(hide);
    save_config(&cfg);
    let _ = std::fs::remove_file(legacy_hide_titlebar_flag_path());
}

fn save_window_geometry(win: &adw::ApplicationWindow) {
    let mut cfg = load_config();
    cfg.fullscreen = win.is_fullscreen();
    cfg.maximized = win.is_maximized();
    if !win.is_fullscreen() && !win.is_maximized() {
        let (w, h) = win.default_size();
        let w = if w > 0 { w } else { win.width() };
        let h = if h > 0 { h } else { win.height() };
        if w >= 200 && h >= 200 {
            cfg.window_width = Some(w);
            cfg.window_height = Some(h);
        }
    }
    save_config(&cfg);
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

fn is_allowed_uri(uri: &str, active_origin: Option<&str>) -> bool {
    let Some(active) = active_origin else {
        return false;
    };
    let Some(target) = origin_of(uri) else {
        return false;
    };
    if target.eq_ignore_ascii_case(active) {
        return true;
    }
    // Treat localhost / 127.0.0.1 / [::1] on the same port as equivalent
    if let (Some(a_port), Some(t_port)) = (loopback_port(active), loopback_port(&target)) {
        return a_port == t_port;
    }
    false
}

fn loopback_port(origin: &str) -> Option<&str> {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))?;
    for host in ["127.0.0.1:", "localhost:", "[::1]:"] {
        if let Some(port) = rest.strip_prefix(host) {
            return Some(port);
        }
    }
    None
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
        .enable_webaudio(true)
        .enable_webrtc(true)
        .media_playback_requires_user_gesture(false)
        .build();

    let website_policies = webkit6::WebsitePolicies::builder()
        .autoplay(webkit6::AutoplayPolicy::Allow)
        .build();

    let webview = webkit6::WebView::builder()
        .network_session(&network_session)
        .settings(&settings)
        .website_policies(&website_policies)
        .hexpand(true)
        .vexpand(true)
        .build();

    if let Some(zoom) = load_config().zoom_level {
        webview.set_zoom_level(zoom.clamp(0.5, 3.0));
    }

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
                                let active_origin = lifecycle
                                    .lock()
                                    .ok()
                                    .and_then(|s| s.active_origin.clone());
                                let is_external = (uri_str.starts_with("http://")
                                    || uri_str.starts_with("https://"))
                                    && !is_allowed_uri(uri_str, active_origin.as_deref());

                                if is_external {
                                    // Server/JS redirects (e.g. OAuth/SSO) stay in the WebView;
                                    // explicit link clicks & new-window actions open externally.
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
                    let active_origin = lifecycle
                        .lock()
                        .ok()
                        .and_then(|s| s.active_origin.clone());
                    if is_allowed_uri(uri_str, active_origin.as_deref()) {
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

    // Handle permission requests:
    // - Notifications & Clipboard: auto-allowed for the active Pi Roam origin.
    // - Microphone / Camera / Screen Sharing / Device List / Location: prompt with
    //   Deny / Allow Once / Always Allow (persisted per origin in config.json).
    // - Everything else: denied by default.
    {
        let lifecycle = lifecycle.clone();
        let window = window.clone();
        webview.connect_permission_request(move |wv, request| {
            let current_origin = wv.uri().and_then(|u| origin_of(u.as_str()));
            let is_trusted_origin = wv
                .uri()
                .map(|u| {
                    let active = lifecycle
                        .lock()
                        .ok()
                        .and_then(|s| s.active_origin.clone());
                    is_allowed_uri(u.as_str(), active.as_deref())
                })
                .unwrap_or(false);

            if is_trusted_origin
                && (request.is::<webkit6::NotificationPermissionRequest>()
                    || request.is::<webkit6::ClipboardPermissionRequest>())
            {
                request.allow();
                return true;
            }

            let Some(origin) = current_origin else {
                request.deny();
                return true;
            };

            let (keys, labels): (Vec<&'static str>, Vec<&'static str>) =
                if let Some(um) = request.downcast_ref::<webkit6::UserMediaPermissionRequest>() {
                    let mut k = Vec::new();
                    let mut l = Vec::new();
                    if webkit6::functions::user_media_permission_is_for_audio_device(um) {
                        k.push("microphone");
                        l.push("microphone");
                    }
                    if webkit6::functions::user_media_permission_is_for_video_device(um) {
                        k.push("camera");
                        l.push("camera");
                    }
                    if webkit6::functions::user_media_permission_is_for_display_device(um) {
                        k.push("display");
                        l.push("screen sharing");
                    }
                    if k.is_empty() {
                        k.push("media");
                        l.push("media devices");
                    }
                    (k, l)
                } else if request.is::<webkit6::DeviceInfoPermissionRequest>() {
                    // If mic or camera is already Always Allowed, don't nag again for device labels
                    if is_permission_allowed(&origin, &["microphone"])
                        || is_permission_allowed(&origin, &["camera"])
                    {
                        request.allow();
                        return true;
                    }
                    (vec!["device-info"], vec!["audio/video device list"])
                } else if request.is::<webkit6::GeolocationPermissionRequest>() {
                    (vec!["location"], vec!["location"])
                } else {
                    request.deny();
                    return true;
                };

            if is_permission_allowed(&origin, &keys) {
                request.allow();
                return true;
            }

            let what = match labels.as_slice() {
                [a] => (*a).to_string(),
                [a, b] => format!("{a} and {b}"),
                many => {
                    let last = many.last().copied().unwrap_or("");
                    format!("{}, and {last}", many[..many.len() - 1].join(", "))
                }
            };
            let title_what = {
                let mut chars = what.chars();
                match chars.next() {
                    Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
                    None => what.clone(),
                }
            };

            let alert = adw::AlertDialog::builder()
                .heading(format!("Allow {title_what} Access?"))
                .body(format!("{origin} is requesting access to your {what}."))
                .default_response("once")
                .close_response("deny")
                .build();
            alert.add_responses(&[
                ("deny", "Deny"),
                ("once", "Allow Once"),
                ("always", "Always Allow"),
            ]);
            alert.set_response_appearance("always", adw::ResponseAppearance::Suggested);

            let req = request.clone();
            alert.connect_response(None, move |_dlg, response| match response {
                "always" => {
                    grant_permissions(&origin, &keys);
                    req.allow();
                }
                "once" => {
                    req.allow();
                }
                _ => {
                    req.deny();
                }
            });

            alert.present(Some(&window));
            true
        });
    }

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

#[derive(Clone)]
struct UiHandles {
    app: adw::Application,
    window: adw::ApplicationWindow,
    toolbar_view: adw::ToolbarView,
    stack: gtk4::Stack,
    loading_page: adw::StatusPage,
    cancel_btn: gtk4::Button,
    error_page: adw::StatusPage,
    webview: webkit6::WebView,
    reload_btn: gtk4::Button,
    cli_args: CliArgs,
    lifecycle: Arc<Mutex<Lifecycle>>,
}

fn display_url_without_secret(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

fn show_error(ui: &UiHandles, icon: &str, title: &str, description: &str) {
    ui.error_page.set_icon_name(Some(icon));
    ui.error_page.set_title(title);
    ui.error_page.set_description(Some(description));
    ui.stack.set_visible_child_name("error");
}

fn stop_owned_local_in_background(lifecycle: &Arc<Mutex<Lifecycle>>) {
    let cli_to_stop = {
        let mut s = lifecycle.lock().unwrap();
        if s.started_by_us && !s.stopping {
            s.started_by_us = false;
            s.cli.clone()
        } else {
            None
        }
    };
    if let Some(cli) = cli_to_stop {
        thread::spawn(move || {
            if let Err(err) = cli.stop() {
                eprintln!("Warning: failed to stop local pi-roam: {err}");
            }
        });
    }
}

fn connect_remote(ui: &UiHandles, raw_url: &str) {
    match normalize_remote_url(raw_url) {
        Ok((load_url, _saved_base)) => {
            stop_owned_local_in_background(&ui.lifecycle);

            let load_gen = {
                let mut s = ui.lifecycle.lock().unwrap();
                s.next_load_gen += 1;
                let g = s.next_load_gen;
                s.pending_load_gen = Some(g);
                s.active_origin = origin_of(&load_url);
                s.last_target = Some(ConnectTarget::Remote(load_url.clone()));
                g
            };

            let display_url = display_url_without_secret(&load_url).to_string();
            ui.loading_page.set_title("Connecting to Pi Roam…");
            ui.loading_page
                .set_description(Some(&format!("Connecting to {display_url}")));
            ui.cancel_btn.set_visible(true);
            ui.reload_btn.set_sensitive(false);
            ui.stack.set_visible_child_name("loading");

            ui.webview.load_uri(&load_url);

            // 15-second connection timeout so unreachable hosts don't hang silently
            let ui_timeout = ui.clone();
            glib::timeout_add_seconds_local_once(15, move || {
                let timed_out = {
                    let mut s = ui_timeout.lifecycle.lock().unwrap();
                    if s.pending_load_gen == Some(load_gen) {
                        s.pending_load_gen = None;
                        true
                    } else {
                        false
                    }
                };
                if timed_out {
                    ui_timeout.webview.stop_loading();
                    show_error(
                        &ui_timeout,
                        "network-offline-symbolic",
                        "Connection Timed Out",
                        &format!(
                            "Could not reach {display_url} within 15 seconds.\n\
                             Check that the remote Pi Roam instance is running and reachable."
                        ),
                    );
                }
            });
        }
        Err(err) => {
            show_error(&ui, "dialog-error-symbolic", "Invalid Remote URL", &err);
        }
    }
}

fn connect_local(ui: &UiHandles) {
    {
        let mut state = ui.lifecycle.lock().unwrap();
        if state.starting {
            return;
        }
        state.starting = true;
        state.pending_load_gen = None;
        state.last_target = Some(ConnectTarget::Local);
    }

    ui.webview.stop_loading();
    ui.loading_page.set_title("Starting Pi Roam…");
    ui.loading_page
        .set_description(Some(&format!("Launching Pi '{}' locally", ui.cli_args.pi_name)));
    ui.cancel_btn.set_visible(false);
    ui.reload_btn.set_sensitive(false);
    ui.stack.set_visible_child_name("loading");

    let (tx, rx) = std::sync::mpsc::channel::<StartupEvent>();
    {
        let lifecycle = ui.lifecycle.clone();
        let cli_args = ui.cli_args.clone();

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
                        s.active_origin = Some(format!("http://127.0.0.1:{port}"));
                        if !was_running {
                            if s.close_requested {
                                s.stopping = true;
                                true
                            } else {
                                s.started_by_us = true;
                                false
                            }
                        } else if cli_args.adopt_local {
                            s.started_by_us = true;
                            false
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

    let rx = Rc::new(RefCell::new(rx));
    let ui = ui.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(50), move || {
        match rx.borrow().try_recv() {
            Ok(StartupEvent::Ready { url }) => {
                ui.webview.load_uri(&url);
                ui.reload_btn.set_sensitive(true);
                ui.stack.set_visible_child_name("web");
                glib::ControlFlow::Break
            }
            Ok(StartupEvent::Failed(err)) => {
                ui.error_page.set_icon_name(Some("dialog-error-symbolic"));
                ui.error_page.set_title("Failed to Start Pi Roam");
                ui.error_page.set_description(Some(&err));
                ui.stack.set_visible_child_name("error");
                glib::ControlFlow::Break
            }
            Ok(StartupEvent::CancelledAndStopped) => {
                ui.app.quit();
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
        }
    });
}

fn set_and_save_zoom(wv: &webkit6::WebView, zoom: f64) {
    let clamped = ((zoom.clamp(0.5, 3.0)) * 100.0).round() / 100.0;
    wv.set_zoom_level(clamped);
    let mut cfg = load_config();
    cfg.zoom_level = Some(clamped);
    save_config(&cfg);
}

fn show_settings_dialog(ui: &UiHandles) {
    let cfg = load_config();

    let dialog = adw::PreferencesDialog::builder()
        .title("Settings")
        .content_width(540)
        .content_height(560)
        .build();

    // ── Page 1: Connection & Appearance ──────────────────────────────────────
    let conn_page = adw::PreferencesPage::builder()
        .title("Connection")
        .icon_name("network-server-symbolic")
        .build();

    let instance_group = adw::PreferencesGroup::builder()
        .title("Pi Roam Instance")
        .description(
            "Connect to this machine's local Pi or a remote Pi URL. \
             For first-time remote sign-in, paste a one-time Sign-in Link \
             from Your settings → Sign-ins and security → Sign in another device \
             (only the base URL is saved; one-time tokens are never written to disk).",
        )
        .build();

    let local_check = gtk4::CheckButton::new();
    let remote_check = gtk4::CheckButton::builder().group(&local_check).build();

    let local_row = adw::ActionRow::builder()
        .title("Local Pi")
        .subtitle(format!(
            "Auto-start or attach to local Pi '{}'",
            ui.cli_args.pi_name
        ))
        .activatable_widget(&local_check)
        .build();
    local_row.add_prefix(&local_check);

    let remote_row = adw::ActionRow::builder()
        .title("Remote URL")
        .subtitle("Connect to a Pi over HTTPS, reverse proxy, tunnel, or Radius")
        .activatable_widget(&remote_check)
        .build();
    remote_row.add_prefix(&remote_check);

    let url_entry = adw::EntryRow::builder()
        .title("Remote URL or Sign-in Link")
        .text(cfg.remote_url.as_deref().unwrap_or(""))
        .show_apply_button(false)
        .build();

    match cfg.mode {
        Mode::Local => {
            local_check.set_active(true);
            url_entry.set_sensitive(false);
        }
        Mode::Remote => {
            remote_check.set_active(true);
            url_entry.set_sensitive(true);
        }
    }

    {
        let url_entry = url_entry.clone();
        remote_check.connect_toggled(move |btn| {
            url_entry.set_sensitive(btn.is_active());
            if btn.is_active() {
                url_entry.grab_focus();
            }
        });
    }

    let error_label = gtk4::Label::builder()
        .halign(gtk4::Align::Start)
        .wrap(true)
        .visible(false)
        .margin_top(6)
        .build();
    error_label.add_css_class("error");

    let connect_btn = gtk4::Button::builder()
        .label("Connect")
        .valign(gtk4::Align::Center)
        .build();
    connect_btn.add_css_class("suggested-action");

    let apply_row = adw::ActionRow::builder()
        .title("Apply Connection")
        .subtitle("Switch to the selected Pi instance")
        .build();
    apply_row.add_suffix(&connect_btn);

    instance_group.add(&local_row);
    instance_group.add(&remote_row);
    instance_group.add(&url_entry);
    instance_group.add(&apply_row);
    instance_group.add(&error_label);
    conn_page.add(&instance_group);

    // Appearance group
    let appearance_group = adw::PreferencesGroup::builder()
        .title("Appearance")
        .build();

    let hide_tb_switch = adw::SwitchRow::builder()
        .title("Hide Title Bar")
        .subtitle("Toggle anytime with Alt+F")
        .active(!ui.toolbar_view.reveals_top_bars())
        .build();
    {
        let tv = ui.toolbar_view.clone();
        hide_tb_switch.connect_active_notify(move |sw| {
            let hide = sw.is_active();
            tv.set_reveal_top_bars(!hide);
            save_hide_titlebar(hide);
        });
    }

    let zoom_pct_label = gtk4::Label::new(Some(&format!(
        "{}%",
        (ui.webview.zoom_level() * 100.0).round() as i32
    )));
    zoom_pct_label.set_width_chars(5);

    let zoom_out_btn = gtk4::Button::builder()
        .icon_name("zoom-out-symbolic")
        .valign(gtk4::Align::Center)
        .tooltip_text("Zoom Out (Ctrl+-)")
        .build();
    let zoom_in_btn = gtk4::Button::builder()
        .icon_name("zoom-in-symbolic")
        .valign(gtk4::Align::Center)
        .tooltip_text("Zoom In (Ctrl++)")
        .build();
    let zoom_reset_btn = gtk4::Button::builder()
        .label("Reset")
        .valign(gtk4::Align::Center)
        .tooltip_text("Reset Zoom (Ctrl+0)")
        .build();

    let zoom_controls = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(6)
        .valign(gtk4::Align::Center)
        .build();
    zoom_controls.append(&zoom_out_btn);
    zoom_controls.append(&zoom_pct_label);
    zoom_controls.append(&zoom_in_btn);
    zoom_controls.append(&zoom_reset_btn);

    {
        let wv = ui.webview.clone();
        let lbl = zoom_pct_label.clone();
        zoom_out_btn.connect_clicked(move |_| {
            set_and_save_zoom(&wv, wv.zoom_level() - 0.1);
            lbl.set_text(&format!("{}%", (wv.zoom_level() * 100.0).round() as i32));
        });
    }
    {
        let wv = ui.webview.clone();
        let lbl = zoom_pct_label.clone();
        zoom_in_btn.connect_clicked(move |_| {
            set_and_save_zoom(&wv, wv.zoom_level() + 0.1);
            lbl.set_text(&format!("{}%", (wv.zoom_level() * 100.0).round() as i32));
        });
    }
    {
        let wv = ui.webview.clone();
        let lbl = zoom_pct_label.clone();
        zoom_reset_btn.connect_clicked(move |_| {
            set_and_save_zoom(&wv, 1.0);
            lbl.set_text("100%");
        });
    }

    let zoom_row = adw::ActionRow::builder()
        .title("Zoom Level")
        .subtitle("Persisted across restarts")
        .build();
    zoom_row.add_suffix(&zoom_controls);

    appearance_group.add(&hide_tb_switch);
    appearance_group.add(&zoom_row);
    conn_page.add(&appearance_group);

    dialog.add(&conn_page);

    // ── Page 2: Permissions ──────────────────────────────────────────────────
    let perms_page = adw::PreferencesPage::builder()
        .title("Permissions")
        .icon_name("security-high-symbolic")
        .build();

    let current_origin = ui
        .webview
        .uri()
        .and_then(|u| origin_of(u.as_str()))
        .or_else(|| {
            ui.lifecycle
                .lock()
                .ok()
                .and_then(|s| s.active_origin.clone())
        });

    let site_group = adw::PreferencesGroup::builder()
        .title("Site Permissions")
        .description(match &current_origin {
            Some(origin) => format!(
                "Always-allow permissions for {origin}. \
                 Disabled permissions will prompt when requested. \
                 Notifications and clipboard are always allowed."
            ),
            None => "Connect to a Pi instance to configure per-site permissions.".to_string(),
        })
        .build();

    let mut switch_rows: Vec<(adw::SwitchRow, &'static str)> = Vec::new();
    let perm_defs: &[(&'static str, &str, &str)] = &[
        ("microphone", "Microphone", "Allow voice input without prompting"),
        ("camera", "Camera", "Allow video input without prompting"),
        ("display", "Screen Sharing", "Allow screen capture without prompting"),
        (
            "device-info",
            "Audio/Video Device List",
            "Allow enumerating microphone and speaker names",
        ),
        ("location", "Location", "Allow geolocation access without prompting"),
    ];

    for &(key, title, subtitle) in perm_defs {
        let active = current_origin
            .as_deref()
            .map(|o| is_permission_allowed(o, &[key]))
            .unwrap_or(false);
        let row = adw::SwitchRow::builder()
            .title(title)
            .subtitle(subtitle)
            .active(active)
            .sensitive(current_origin.is_some())
            .build();
        if let Some(origin) = current_origin.clone() {
            row.connect_active_notify(move |sw| {
                if sw.is_active() {
                    grant_permissions(&origin, &[key]);
                } else {
                    revoke_permission(&origin, key);
                }
            });
        }
        site_group.add(&row);
        switch_rows.push((row, key));
    }
    perms_page.add(&site_group);

    let reset_group = adw::PreferencesGroup::new();
    let perm_count = saved_permission_count();
    let reset_perms_btn = gtk4::Button::builder()
        .label("Reset All")
        .valign(gtk4::Align::Center)
        .sensitive(perm_count > 0)
        .build();
    reset_perms_btn.add_css_class("destructive-action");

    let reset_row = adw::ActionRow::builder()
        .title("Reset Saved Permissions")
        .subtitle(if perm_count == 0 {
            "No saved permissions across Pi instances".to_string()
        } else {
            format!("{perm_count} saved permission(s) across all Pi instances")
        })
        .build();
    reset_row.add_suffix(&reset_perms_btn);
    {
        let reset_row = reset_row.clone();
        let switch_rows = switch_rows.clone();
        reset_perms_btn.connect_clicked(move |btn| {
            clear_permissions();
            for (row, _) in &switch_rows {
                row.set_active(false);
            }
            btn.set_sensitive(false);
            reset_row.set_subtitle("No saved permissions across Pi instances");
        });
    }
    reset_group.add(&reset_row);
    perms_page.add(&reset_group);

    dialog.add(&perms_page);

    // Wire Connect action
    let apply_connection = {
        let ui = ui.clone();
        let dialog = dialog.clone();
        let remote_check = remote_check.clone();
        let url_entry = url_entry.clone();
        let error_label = error_label.clone();

        move || {
            if remote_check.is_active() {
                let raw = url_entry.text().to_string();
                match normalize_remote_url(&raw) {
                    Ok((load_url, saved_base)) => {
                        error_label.set_visible(false);
                        let mut next = load_config();
                        next.mode = Mode::Remote;
                        next.remote_url = Some(saved_base);
                        save_config(&next);
                        dialog.close();
                        connect_remote(&ui, &load_url);
                    }
                    Err(err) => {
                        error_label.set_text(&err);
                        error_label.set_visible(true);
                    }
                }
            } else {
                error_label.set_visible(false);
                let mut next = load_config();
                next.mode = Mode::Local;
                save_config(&next);
                dialog.close();
                connect_local(&ui);
            }
        }
    };

    {
        let apply = apply_connection.clone();
        connect_btn.connect_clicked(move |_| apply());
    }
    {
        let apply = apply_connection.clone();
        url_entry.connect_entry_activated(move |_| apply());
    }

    dialog.present(Some(&ui.window));
}

fn build_ui(
    app: &adw::Application,
    cli_args: CliArgs,
    lifecycle: Arc<Mutex<Lifecycle>>,
    exe_watch: Option<(PathBuf, BinStamp)>,
) {
    // If already open, just present the existing window
    if let Some(existing) = app.active_window() {
        existing.present();
        return;
    }

    let initial_cfg = load_config();
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Pi Roam")
        .default_width(initial_cfg.window_width.unwrap_or(1400))
        .default_height(initial_cfg.window_height.unwrap_or(900))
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
    let settings_section = gio::Menu::new();
    settings_section.append(Some("Settings…"), Some("win.settings"));
    menu.append_section(None, &settings_section);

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

    // Loading page (spinner + Cancel / Connection buttons for remote connects)
    let spinner = adw::Spinner::new();
    spinner.set_width_request(36);
    spinner.set_height_request(36);

    let cancel_btn = gtk4::Button::builder()
        .label("Cancel")
        .visible(false)
        .build();
    cancel_btn.add_css_class("pill");

    let loading_conn_btn = gtk4::Button::builder().label("Settings…").build();
    loading_conn_btn.add_css_class("pill");

    let loading_actions = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(12)
        .halign(gtk4::Align::Center)
        .build();
    loading_actions.append(&cancel_btn);
    loading_actions.append(&loading_conn_btn);

    let loading_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(20)
        .halign(gtk4::Align::Center)
        .build();
    loading_box.append(&spinner);
    loading_box.append(&loading_actions);

    let loading_page = adw::StatusPage::builder()
        .title("Starting Pi Roam…")
        .description(format!("Launching Pi '{}' locally", cli_args.pi_name))
        .child(&loading_box)
        .build();

    // Error page with Retry + Connection Settings + Quit buttons
    let error_actions = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(12)
        .halign(gtk4::Align::Center)
        .build();

    let retry_btn = gtk4::Button::builder().label("Retry").build();
    retry_btn.add_css_class("pill");
    retry_btn.add_css_class("suggested-action");

    let conn_btn = gtk4::Button::builder().label("Settings…").build();
    conn_btn.add_css_class("pill");

    let quit_btn = gtk4::Button::builder().label("Quit").build();
    quit_btn.add_css_class("pill");
    {
        let window = window.clone();
        quit_btn.connect_clicked(move |_| window.close());
    }

    error_actions.append(&retry_btn);
    error_actions.append(&conn_btn);
    error_actions.append(&quit_btn);

    let error_page = adw::StatusPage::builder()
        .icon_name("dialog-warning-symbolic")
        .title("Unable to Connect")
        .child(&error_actions)
        .build();

    // Stack
    let stack = gtk4::Stack::new();
    stack.set_transition_type(gtk4::StackTransitionType::Crossfade);
    stack.set_vexpand(true);
    stack.add_named(&loading_page, Some("loading"));
    stack.add_named(&error_page, Some("error"));
    stack.add_named(&webview, Some("web"));
    stack.set_visible_child_name("loading");

    // Slim update banner (placed above stack so it shows even when title bar is hidden)
    let update_banner = adw::Banner::builder()
        .title("A new version of Pi Roam has been installed")
        .button_label("Restart")
        .revealed(false)
        .build();
    {
        let app = app.clone();
        let window = window.clone();
        let lifecycle = lifecycle.clone();
        update_banner.connect_button_clicked(move |_| {
            save_window_geometry(&window);
            if let Ok(mut s) = lifecycle.lock() {
                s.restart_requested = true;
            }
            app.quit();
        });
    }

    let content_box = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    content_box.append(&update_banner);
    content_box.append(&stack);

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_reveal_top_bars(!load_hide_titlebar() && !initial_cfg.fullscreen);
    toolbar_view.set_content(Some(&content_box));
    window.set_content(Some(&toolbar_view));

    // Watch our own executable for in-place updates (e.g. `./install.sh`)
    if let Some((exe_path, initial_stamp)) = exe_watch {
        let banner = update_banner.clone();
        glib::timeout_add_seconds_local(2, move || {
            if let Some(current) = read_bin_stamp(&exe_path) {
                if current != initial_stamp {
                    banner.set_revealed(true);
                    return glib::ControlFlow::Break;
                }
            }
            glib::ControlFlow::Continue
        });
    }

    let ui = UiHandles {
        app: app.clone(),
        window: window.clone(),
        toolbar_view: toolbar_view.clone(),
        stack: stack.clone(),
        loading_page: loading_page.clone(),
        cancel_btn: cancel_btn.clone(),
        error_page: error_page.clone(),
        webview: webview.clone(),
        reload_btn: reload_btn.clone(),
        cli_args: cli_args.clone(),
        lifecycle: lifecycle.clone(),
    };

    // Wire Cancel, Retry, and Connection buttons
    {
        let ui = ui.clone();
        cancel_btn.connect_clicked(move |_| {
            let target_desc = {
                let mut s = ui.lifecycle.lock().unwrap();
                s.pending_load_gen = None;
                match &s.last_target {
                    Some(ConnectTarget::Remote(u)) => {
                        format!("Cancelled connecting to {}.", display_url_without_secret(u))
                    }
                    _ => "Connection cancelled.".to_string(),
                }
            };
            ui.webview.stop_loading();
            show_error(
                &ui,
                "process-stop-symbolic",
                "Connection Cancelled",
                &target_desc,
            );
        });
    }
    {
        let ui = ui.clone();
        loading_conn_btn.connect_clicked(move |_| show_settings_dialog(&ui));
    }
    {
        let ui = ui.clone();
        retry_btn.connect_clicked(move |_| {
            let target = ui.lifecycle.lock().ok().and_then(|s| s.last_target.clone());
            match target {
                Some(ConnectTarget::Remote(url)) => connect_remote(&ui, &url),
                _ => connect_local(&ui),
            }
        });
    }
    {
        let ui = ui.clone();
        conn_btn.connect_clicked(move |_| show_settings_dialog(&ui));
    }

    // Track WebView load completion & failures so remote connects show progress/errors cleanly
    {
        let ui = ui.clone();
        webview.connect_load_changed(move |_wv, event| {
            if matches!(
                event,
                webkit6::LoadEvent::Committed | webkit6::LoadEvent::Finished
            ) {
                let was_pending = {
                    let mut s = ui.lifecycle.lock().unwrap();
                    s.pending_load_gen.take().is_some()
                };
                if was_pending {
                    ui.reload_btn.set_sensitive(true);
                    ui.stack.set_visible_child_name("web");
                }
            }
        });
    }
    {
        let ui = ui.clone();
        webview.connect_load_failed(move |_wv, _event, failing_uri, error| {
            // Ignore deliberate cancellations and external-link policy handoffs
            if error.matches(webkit6::NetworkError::Cancelled)
                || error.matches(webkit6::PolicyError::FrameLoadInterruptedByPolicyChange)
            {
                return false;
            }

            if let Ok(mut s) = ui.lifecycle.lock() {
                s.pending_load_gen = None;
            }

            let display_uri = display_url_without_secret(failing_uri);
            show_error(
                &ui,
                "network-offline-symbolic",
                "Could Not Connect",
                &format!("Failed to load {display_uri}:\n{error}"),
            );
            true
        });
    }

    // Window actions & keyboard shortcuts
    {
        let ui = ui.clone();
        let act = gio::SimpleAction::new("settings", None);
        act.connect_activate(move |_, _| show_settings_dialog(&ui));
        window.add_action(&act);
    }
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
            let fs = win.is_fullscreen();
            let mut cfg = load_config();
            cfg.fullscreen = fs;
            save_config(&cfg);
            if fs {
                tv.set_reveal_top_bars(false);
            } else {
                tv.set_reveal_top_bars(!load_hide_titlebar());
            }
        });
    }
    {
        window.connect_maximized_notify(move |win| {
            let mut cfg = load_config();
            cfg.maximized = win.is_maximized();
            save_config(&cfg);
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
            set_and_save_zoom(&wv, wv.zoom_level() + 0.1);
        });
        window.add_action(&act);
    }
    {
        let wv = webview.clone();
        let act = gio::SimpleAction::new("zoom-out", None);
        act.connect_activate(move |_, _| {
            set_and_save_zoom(&wv, wv.zoom_level() - 0.1);
        });
        window.add_action(&act);
    }
    {
        let wv = webview.clone();
        let act = gio::SimpleAction::new("zoom-reset", None);
        act.connect_activate(move |_, _| set_and_save_zoom(&wv, 1.0));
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

    app.set_accels_for_action("win.settings", &["<Primary>comma"]);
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
            save_window_geometry(win);
            let mut state = lifecycle.lock().unwrap();

            if state.restart_requested {
                // Keep pi-roam alive across self-restart
                return glib::Propagation::Proceed;
            }

            if state.stopping {
                return glib::Propagation::Stop;
            }

            if state.starting {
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

    if initial_cfg.fullscreen {
        window.set_fullscreened(true);
    } else if initial_cfg.maximized {
        window.set_maximized(true);
    }
    window.present();

    // Decide initial connection target: CLI `--url` overrides saved config
    if let Some(ref url) = cli_args.url {
        connect_remote(&ui, url);
    } else {
        let cfg = load_config();
        match cfg.mode {
            Mode::Remote => {
                if let Some(ref remote_url) = cfg.remote_url {
                    connect_remote(&ui, remote_url);
                } else {
                    connect_local(&ui);
                }
            }
            Mode::Local => {
                connect_local(&ui);
            }
        }
    }
}

fn main() -> glib::ExitCode {
    let raw_args: Vec<String> = env::args().collect();
    let cli_args = parse_args();
    let lifecycle = Arc::new(Mutex::new(Lifecycle::default()));

    let exe_path = env::current_exe().ok();
    let exe_watch = exe_path
        .as_ref()
        .and_then(|p| read_bin_stamp(p).map(|stamp| (p.clone(), stamp)));

    let app = adw::Application::builder()
        .application_id(APP_ID)
        .build();

    {
        let cli_args = cli_args.clone();
        let lifecycle = lifecycle.clone();
        let exe_watch = exe_watch.clone();
        app.connect_activate(move |app| {
            build_ui(
                app,
                cli_args.clone(),
                lifecycle.clone(),
                exe_watch.clone(),
            );
        });
    }

    let argv0 = raw_args
        .first()
        .cloned()
        .unwrap_or_else(|| "pi-roam-gtk".to_string());
    let exit_code = app.run_with_args(&[&argv0]);

    // If user clicked Restart on the update banner, exec the newly installed binary
    let (restart, pass_adopt) = lifecycle
        .lock()
        .map(|s| (s.restart_requested, s.started_by_us))
        .unwrap_or((false, false));

    if restart {
        if let Some(ref exe) = exe_path {
            let mut cmd = Command::new(exe);
            for arg in raw_args.iter().skip(1) {
                if arg != "--adopt-local" {
                    cmd.arg(arg);
                }
            }
            if pass_adopt {
                cmd.arg("--adopt-local");
            }
            let err = cmd.exec();
            eprintln!("Failed to re-exec {}: {err}", exe.display());
        }
        return exit_code;
    }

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
