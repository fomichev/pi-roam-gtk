use serde::Deserialize;
use std::env;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Deserialize)]
pub struct PiListOutput {
    pub pis: Vec<PiInfo>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiInfo {
    pub name: String,
    pub state: String,
    pub port: Option<u16>,
    #[allow(dead_code)]
    pub data_dir: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PiRoamCli {
    pub bin: PathBuf,
    pub pi_name: String,
    pub path_env: String,
}

impl PiRoamCli {
    pub fn discover(pi_name: String, explicit_bin: Option<PathBuf>) -> Result<Self, String> {
        let path_env = build_path_env();

        if let Some(bin) = explicit_bin {
            if is_executable(&bin) {
                return Ok(Self {
                    bin,
                    pi_name,
                    path_env,
                });
            }
            return Err(format!(
                "Specified pi-roam binary is not executable: {}",
                bin.display()
            ));
        }

        if let Ok(env_bin) = env::var("PI_ROAM_BIN") {
            let p = PathBuf::from(&env_bin);
            if is_executable(&p) {
                return Ok(Self {
                    bin: p,
                    pi_name,
                    path_env,
                });
            }
        }

        // Search enriched PATH
        for dir in env::split_paths(&path_env) {
            let candidate = dir.join("pi-roam");
            if is_executable(&candidate) {
                return Ok(Self {
                    bin: candidate,
                    pi_name,
                    path_env,
                });
            }
        }

        // Fallback to mise install layout directly
        if let Some(home) = home_dir() {
            let candidates = [
                home.join(".local/share/mise/shims/pi-roam"),
                home.join(
                    ".local/share/mise/installs/npm-earendil-works-pi-roam/latest/node_modules/.bin/pi-roam",
                ),
            ];
            for candidate in candidates {
                if is_executable(&candidate) {
                    return Ok(Self {
                        bin: candidate,
                        pi_name,
                        path_env,
                    });
                }
            }
        }

        Err(
            "Could not find the `pi-roam` executable. Ensure it is in PATH, installed via mise, or pass `--pi-roam-bin <path>`."
                .to_string(),
        )
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.bin);
        cmd.env("PATH", &self.path_env);
        cmd
    }

    /// Query `pi-roam list --json` and return the entry for `self.pi_name` if present.
    pub fn query_state(&self) -> Result<Option<PiInfo>, String> {
        let output = self
            .command()
            .args(["list", "--json"])
            .output()
            .map_err(|e| format!("Failed to run `{} list --json`: {e}", self.bin.display()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(format!(
                "`pi-roam list --json` failed (exit {:?}): {}{}",
                output.status.code(),
                stderr.trim(),
                if stderr.trim().is_empty() {
                    stdout.trim()
                } else {
                    ""
                }
            ));
        }

        let parsed: PiListOutput = serde_json::from_slice(&output.stdout).map_err(|e| {
            format!(
                "Failed to parse `pi-roam list --json` output: {e}\nRaw: {}",
                String::from_utf8_lossy(&output.stdout)
            )
        })?;

        Ok(parsed.pis.into_iter().find(|p| p.name == self.pi_name))
    }

    /// Run `pi-roam start --pi <name>` (which starts the Pi if stopped, or is a no-op if running)
    /// and return `(port, initial_url)` where `initial_url` includes the owner sign-in link if printed.
    pub fn start_or_get_url(&self) -> Result<(u16, String), String> {
        let output = self
            .command()
            .args(["start", "--pi", &self.pi_name])
            .output()
            .map_err(|e| format!("Failed to run `{} start`: {e}", self.bin.display()))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        if !output.status.success() {
            return Err(format!(
                "`pi-roam start --pi {}` failed (exit {:?}):\n{}\n{}",
                self.pi_name,
                output.status.code(),
                stdout.trim(),
                stderr.trim()
            ));
        }

        let info = self.query_state()?.ok_or_else(|| {
            format!(
                "`pi-roam start` succeeded, but Pi '{}' was not found in `pi-roam list --json`.",
                self.pi_name
            )
        })?;

        if info.state != "running" {
            return Err(format!(
                "Pi '{}' is in state '{}' after start.",
                self.pi_name, info.state
            ));
        }

        let port = info.port.ok_or_else(|| {
            format!(
                "Pi '{}' is running, but no port was reported.",
                self.pi_name
            )
        })?;

        // Extract owner sign-in URL from stdout if present (e.g. `Open http://127.0.0.1:8799/_pi-roam/sign-in/owner/#...`)
        let url = extract_http_url(&stdout).unwrap_or_else(|| format!("http://127.0.0.1:{port}/"));

        // Wait briefly for the TCP socket to accept connections
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if TcpStream::connect_timeout(
                &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                Duration::from_millis(200),
            )
            .is_ok()
            {
                return Ok((port, url));
            }
            thread::sleep(Duration::from_millis(100));
        }

        Err(format!(
            "Pi '{}' started on port {port}, but did not accept TCP connections in time.",
            self.pi_name
        ))
    }

    /// Stop the Pi cleanly via `pi-roam stop --pi <name>`.
    pub fn stop(&self) -> Result<(), String> {
        let output = self
            .command()
            .args(["stop", "--pi", &self.pi_name])
            .output()
            .map_err(|e| format!("Failed to run `{} stop`: {e}", self.bin.display()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(format!(
                "`pi-roam stop --pi {}` failed (exit {:?}): {}{}",
                self.pi_name,
                output.status.code(),
                stderr.trim(),
                stdout.trim()
            ));
        }

        Ok(())
    }
}

fn extract_http_url(text: &str) -> Option<String> {
    for word in text.split_whitespace() {
        if word.starts_with("http://") || word.starts_with("https://") {
            return Some(word.trim_end_matches(&['.', ',', ';', ')'][..]).to_string());
        }
    }
    None
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn build_path_env() -> String {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(home) = home_dir() {
        for rel in [
            ".local/share/mise/shims",
            ".local/bin",
            ".cargo/bin",
        ] {
            let p = home.join(rel);
            if p.is_dir() {
                paths.push(p);
            }
        }
    }
    if let Some(existing) = env::var_os("PATH") {
        for p in env::split_paths(&existing) {
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    env::join_paths(paths)
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}
