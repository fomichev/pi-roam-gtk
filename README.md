# pi-roam-gtk

Native GNOME/GTK4 + libadwaita + WebKitGTK 6.0 desktop wrapper for [Pi Roam](https://earendil.com/).

## Behavior

- **Local Pi (default)**:
  - Discovers `pi-roam` from `PATH` or `mise` shims (or `--pi-roam-bin <path>` / `PI_ROAM_BIN`).
  - If the Pi instance (`default`, or `--pi <name>`) is **already running**, attaches directly to it (using the owner sign-in URL from `pi-roam start`) and leaves it running on quit.
  - If it is **not running**, starts it via `pi-roam start` and stops it cleanly via `pi-roam stop` when the window is closed.
- **Remote Pi**:
  - Open **Menu → Settings…** (`Ctrl+,`) or pass `--url <url>` to connect to a remote Pi (reverse proxy, tunnel, or Radius URL).
  - For first-time sign-in on a remote Pi, paste a one-time Sign-in Link from **Your settings → Sign-ins and security → Sign in another device** (or an owner link from `pi-roam` on the remote host). Pi Roam stores the session in WebKit’s persistent storage, and `pi-roam-gtk` saves only the base URL in `$XDG_CONFIG_HOME/pi-roam-gtk/config.json` (never the one-time token).
- Persists WebKit cookies/storage under `$XDG_DATA_HOME/pi-roam-gtk/webkit`.
- Opens external links in the default browser and forwards web notifications to GNOME notifications.

## Build & Install

### Dependencies

- Rust toolchain (`rustc` / `cargo`)
- GTK 4, libadwaita 1, WebKitGTK 6.0 development headers:
  - **Fedora**: `sudo dnf install gtk4-devel libadwaita-devel webkitgtk6.0-devel`
  - **Debian/Ubuntu**: `sudo apt install libgtk-4-dev libadwaita-1-dev libwebkitgtk-6.0-dev`
  - **Arch**: `sudo pacman -S gtk4 libadwaita webkitgtk-6.0`

### Install

```bash
./install.sh
```

This builds the release binary and installs:
- `~/.local/bin/pi-roam-gtk`
- `~/.local/share/applications/com.earendil.PiRoam.desktop`
- `~/.local/share/icons/hicolor/scalable/apps/com.earendil.PiRoam.svg`

## Shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+,` | Settings (Connection, Appearance, Site Permissions) |
| `Alt+F` | Toggle title bar (persisted across restarts) |
| `F11` | Toggle fullscreen |
| `Ctrl+R` / `F5` | Reload |
| `Alt+Left` / `Alt+Right` | Back / Forward |
| `Ctrl++` / `Ctrl+-` / `Ctrl+0` | Zoom in / out / reset |
| `Ctrl+Shift+I` / `F12` | Web Inspector |
| `Ctrl+Q` | Quit |
